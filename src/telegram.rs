#![forbid(unsafe_code)]

use crate::{Secrets, Telegram, sms_codes::MessageMarkup, tls};
use serde::{Deserialize, Serialize};
use std::{
    fmt,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use ureq::{
    Agent, Proxy, ProxyProtocol,
    http::Uri,
    tls::Certificate,
    unversioned::{
        resolver::{DefaultResolver, ResolvedSocketAddrs, Resolver},
        transport::{
            Buffers, ConnectionDetails, Connector, NextTimeout, RustlsConnector, SocksConnector,
            Transport,
        },
    },
};

pub const DEFAULT_API_BASE: &str = "https://api.telegram.org";
pub const TEST_MESSAGE: &str =
    "Тестовое сообщение от modem-sms-forwarder. Доставка через Telegram настроена.";

const MAX_RESPONSE_BYTES: u64 = 1024 * 1024;
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const COPY_BUTTON_ICON_CUSTOM_EMOJI_ID: &str = "6021445064096486884";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryError {
    RequestRejected,
    ChannelUnavailable,
    RateLimited { retry_after: Option<u64> },
    ResponseLost,
}

impl DeliveryError {
    pub fn code(self) -> &'static str {
        match self {
            Self::RequestRejected => "request_rejected",
            Self::ChannelUnavailable => "channel_unavailable",
            Self::RateLimited { .. } => "rate_limited",
            Self::ResponseLost => "response_lost",
        }
    }
}

impl fmt::Display for DeliveryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

#[derive(Serialize)]
struct SendMessagePayload<'a> {
    chat_id: i64,
    text: &'a str,
    link_preview_options: LinkPreviewOptions,
    #[serde(skip_serializing_if = "Option::is_none")]
    entities: Option<Vec<MessageEntityPayload>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reply_markup: Option<ReplyMarkupPayload>,
}

#[derive(Serialize)]
struct MessageEntityPayload {
    #[serde(rename = "type")]
    kind: &'static str,
    offset: usize,
    length: usize,
}

#[derive(Serialize)]
struct ReplyMarkupPayload {
    inline_keyboard: Vec<[InlineKeyboardButtonPayload; 1]>,
}

#[derive(Serialize)]
struct InlineKeyboardButtonPayload {
    text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    icon_custom_emoji_id: Option<&'static str>,
    copy_text: CopyTextButtonPayload,
}

#[derive(Serialize)]
struct CopyTextButtonPayload {
    text: String,
}

#[derive(Serialize)]
struct LinkPreviewOptions {
    is_disabled: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MarkupMode {
    WithIcon,
    WithoutIcon,
    PlainText,
}

enum SendAttemptError {
    ButtonIconRejected,
    MarkupRejected,
    Delivery(DeliveryError),
}

#[derive(Deserialize)]
struct TelegramResponse {
    ok: bool,
    #[serde(default)]
    error_code: Option<u16>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    parameters: Option<ResponseParameters>,
}

#[derive(Deserialize)]
struct ResponseParameters {
    #[serde(default)]
    retry_after: Option<u64>,
}

#[derive(Debug)]
struct ProxyOnlyResolver {
    allowed_host: String,
    allowed_port: u16,
    inner: DefaultResolver,
}

impl Resolver for ProxyOnlyResolver {
    fn resolve(
        &self,
        uri: &Uri,
        config: &ureq::config::Config,
        timeout: NextTimeout,
    ) -> Result<ResolvedSocketAddrs, ureq::Error> {
        let same_scheme = uri
            .scheme_str()
            .is_some_and(|s| s.eq_ignore_ascii_case("socks5h"));
        let same_host = uri.authority().is_some_and(|a| {
            a.host()
                .trim_matches(['[', ']'])
                .eq_ignore_ascii_case(&self.allowed_host)
        });
        let same_port =
            uri.authority().and_then(|a| a.port_u16()).unwrap_or(1080) == self.allowed_port;
        if !(same_scheme && same_host && same_port) {
            return Err(ureq::Error::HostNotFound);
        }
        self.inner.resolve(uri, config, timeout)
    }
}

#[derive(Debug)]
struct SentTrackerConnector<C> {
    inner: C,
    sent: Arc<AtomicBool>,
}

impl<In: Transport, C: Connector<In>> Connector<In> for SentTrackerConnector<C> {
    type Out = SentTrackerTransport<C::Out>;

    fn connect(
        &self,
        details: &ConnectionDetails,
        chained: Option<In>,
    ) -> Result<Option<Self::Out>, ureq::Error> {
        let Some(transport) = self.inner.connect(details, chained)? else {
            return Ok(None);
        };
        Ok(Some(SentTrackerTransport {
            inner: transport,
            sent: Arc::clone(&self.sent),
        }))
    }
}

#[derive(Debug)]
struct SentTrackerTransport<T> {
    inner: T,
    sent: Arc<AtomicBool>,
}

impl<T: Transport> Transport for SentTrackerTransport<T> {
    fn buffers(&mut self) -> &mut dyn Buffers {
        self.inner.buffers()
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), ureq::Error> {
        // Фиксируем факт отправки до записи: при обрыве или таймауте после этого
        // результат считается неопределённым (response_lost), а не отказом до отправки.
        if amount > 0 {
            self.sent.store(true, Ordering::Release);
        }
        self.inner.transmit_output(amount, timeout)
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, ureq::Error> {
        self.inner.await_input(timeout)
    }

    fn is_open(&mut self) -> bool {
        self.inner.is_open()
    }

    fn is_tls(&self) -> bool {
        self.inner.is_tls()
    }
}

fn parse_proxy(
    config: &Telegram,
    secrets: &Secrets,
) -> Result<(Proxy, String, u16), DeliveryError> {
    if !crate::is_valid_socks5_proxy_url(&config.socks5_proxy) {
        return Err(DeliveryError::ChannelUnavailable);
    }
    let parsed =
        url::Url::parse(&config.socks5_proxy).map_err(|_| DeliveryError::ChannelUnavailable)?;
    let host = parsed.host_str().ok_or(DeliveryError::ChannelUnavailable)?;
    let port = parsed.port().ok_or(DeliveryError::ChannelUnavailable)?;
    let mut builder = Proxy::builder(ProxyProtocol::Socks5h)
        .host(host)
        .port(port)
        .resolve_target(false);
    if let Some(creds) = &secrets.proxy_credentials {
        builder = builder
            .username(creds.username.expose())
            .password(creds.password.expose());
    }
    let proxy = builder
        .build()
        .map_err(|_| DeliveryError::ChannelUnavailable)?;
    let allowed_host = host.trim_matches(['[', ']']).to_owned();
    Ok((proxy, allowed_host, port))
}

fn is_valid_api_base(raw: &str) -> bool {
    raw.starts_with("https://")
        && url::Url::parse(raw)
            .ok()
            .is_some_and(|u| u.has_host() && u.query().is_none() && u.fragment().is_none())
}

fn is_message_rejection(description: &str) -> bool {
    let lower = description.to_ascii_lowercase();
    [
        "message is too long",
        "message_too_long",
        "message text is empty",
        "message must be non-empty",
        "message_text_invalid",
        "can't parse entities",
        "text must be encoded in utf-8",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn is_button_icon_rejection(description: &str) -> bool {
    let lower = description.to_ascii_lowercase();
    [
        "icon_custom_emoji_id",
        "custom_emoji",
        "custom emoji",
        "button_icon",
        "button icon",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn is_markup_rejection(description: &str) -> bool {
    let lower = description.to_ascii_lowercase();
    if [
        "can't parse entities",
        "reply_markup",
        "reply markup",
        "inline_keyboard",
        "inline keyboard",
        "copy_text",
        "copy text",
        "parse_mode",
        "parse mode",
        "button_",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
    {
        return true;
    }
    lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|word| {
            matches!(
                word,
                "entity" | "entities" | "button" | "buttons" | "keyboard" | "markup"
            )
        })
}

fn has_markup(markup: Option<&MessageMarkup>) -> bool {
    markup.is_some_and(|m| !m.entities.is_empty() && !m.copy_buttons.is_empty())
}

fn classify_send_attempt(
    status: u16,
    body: &[u8],
    mode: MarkupMode,
) -> Result<(), SendAttemptError> {
    if mode != MarkupMode::PlainText && status == 400 {
        let parsed: Option<TelegramResponse> = serde_json::from_slice(body).ok();
        if let Some(resp) = parsed
            && !resp.ok
            && resp.error_code == Some(400)
            && let Some(description) = resp.description.as_deref()
        {
            // Проверяем отказ по иконке до общей проверки разметки: ошибки вида BUTTON_ICON_*
            // содержат префикс button_ и иначе сразу сбросили бы всю разметку и кнопки.
            if mode == MarkupMode::WithIcon && is_button_icon_rejection(description) {
                return Err(SendAttemptError::ButtonIconRejected);
            }
            if is_markup_rejection(description) {
                return Err(SendAttemptError::MarkupRejected);
            }
        }
    }
    classify_response(status, body).map_err(SendAttemptError::Delivery)
}

fn build_markup_fields(
    markup: Option<&MessageMarkup>,
    include_button_icon: bool,
) -> (
    Option<Vec<MessageEntityPayload>>,
    Option<ReplyMarkupPayload>,
) {
    let Some(markup) = markup else {
        return (None, None);
    };
    if markup.entities.is_empty() || markup.copy_buttons.is_empty() {
        return (None, None);
    }
    let entities = markup
        .entities
        .iter()
        .map(|entity| MessageEntityPayload {
            kind: "code",
            offset: entity.offset,
            length: entity.length,
        })
        .collect();
    let inline_keyboard = markup
        .copy_buttons
        .iter()
        .map(|value| {
            [InlineKeyboardButtonPayload {
                text: format!("Скопировать {value}"),
                icon_custom_emoji_id: include_button_icon
                    .then_some(COPY_BUTTON_ICON_CUSTOM_EMOJI_ID),
                copy_text: CopyTextButtonPayload {
                    text: value.clone(),
                },
            }]
        })
        .collect();
    (Some(entities), Some(ReplyMarkupPayload { inline_keyboard }))
}

fn classify_error_payload(code: u16, parsed: Option<&TelegramResponse>) -> DeliveryError {
    match code {
        429 => DeliveryError::RateLimited {
            retry_after: parsed
                .and_then(|r| r.parameters.as_ref())
                .and_then(|p| p.retry_after),
        },
        401 | 403 | 404 | 500..=599 => DeliveryError::ChannelUnavailable,
        400 => match parsed {
            // Неизвестный отказ может относиться ко всему чату.
            Some(resp) if !resp.ok && resp.error_code == Some(400) => {
                match resp.description.as_deref() {
                    Some(description) if is_message_rejection(description) => {
                        DeliveryError::RequestRejected
                    }
                    Some(_) => DeliveryError::ChannelUnavailable,
                    None => DeliveryError::ResponseLost,
                }
            }
            _ => DeliveryError::ResponseLost,
        },
        408 => DeliveryError::ResponseLost,
        _ => DeliveryError::ChannelUnavailable,
    }
}

fn classify_response(status: u16, body: &[u8]) -> Result<(), DeliveryError> {
    let parsed: Option<TelegramResponse> = serde_json::from_slice(body).ok();
    match status {
        200 => match parsed {
            Some(resp) if resp.ok => Ok(()),
            Some(resp) => match resp.error_code {
                Some(code) => Err(classify_error_payload(code, Some(&resp))),
                None => Err(DeliveryError::ResponseLost),
            },
            None => Err(DeliveryError::ResponseLost),
        },
        201..=299 => Err(DeliveryError::ResponseLost),
        other => Err(classify_error_payload(other, parsed.as_ref())),
    }
}

pub fn send_test(config: &Telegram, secrets: &Secrets) -> Result<(), DeliveryError> {
    send_test_with(
        config,
        secrets,
        DEFAULT_API_BASE,
        tls::system_roots(),
        DEFAULT_CONNECT_TIMEOUT,
        DEFAULT_REQUEST_TIMEOUT,
    )
}

pub fn send_test_with(
    config: &Telegram,
    secrets: &Secrets,
    api_base: &str,
    root_certs: Vec<Certificate<'static>>,
    connect_timeout: Duration,
    request_timeout: Duration,
) -> Result<(), DeliveryError> {
    Client::with(
        config,
        secrets,
        api_base,
        root_certs,
        connect_timeout,
        request_timeout,
    )?
    .send(TEST_MESSAGE)
}

pub(crate) struct Client {
    agent: Agent,
    url: String,
    sent: Arc<AtomicBool>,
    chat_id: i64,
}

impl Client {
    pub fn new(config: &Telegram, secrets: &Secrets) -> Result<Self, DeliveryError> {
        Self::with(
            config,
            secrets,
            DEFAULT_API_BASE,
            tls::system_roots(),
            DEFAULT_CONNECT_TIMEOUT,
            DEFAULT_REQUEST_TIMEOUT,
        )
    }

    fn with(
        config: &Telegram,
        secrets: &Secrets,
        api_base: &str,
        root_certs: Vec<Certificate<'static>>,
        connect_timeout: Duration,
        request_timeout: Duration,
    ) -> Result<Self, DeliveryError> {
        let api_base = api_base.trim_end_matches('/');
        if config.chat_id <= 0 || !is_valid_api_base(api_base) {
            return Err(DeliveryError::ChannelUnavailable);
        }
        let (proxy, allowed_host, allowed_port) = parse_proxy(config, secrets)?;
        let sent = Arc::new(AtomicBool::new(false));
        let agent_config = Agent::config_builder()
            .proxy(Some(proxy))
            .https_only(true)
            .http_status_as_error(false)
            .max_redirects(0)
            .timeout_connect(Some(connect_timeout))
            .timeout_global(Some(request_timeout))
            .tls_config(tls::rustls_config(root_certs))
            .build();
        let connector =
            ().chain(SocksConnector::default())
                .chain(SentTrackerConnector {
                    inner: RustlsConnector::default(),
                    sent: Arc::clone(&sent),
                });
        let resolver = ProxyOnlyResolver {
            allowed_host,
            allowed_port,
            inner: DefaultResolver::default(),
        };
        let agent = Agent::with_parts(agent_config, connector, resolver);

        let url = format!(
            "{api_base}/bot{}/sendMessage",
            secrets.telegram_bot_token.expose()
        );
        Ok(Self {
            agent,
            url,
            sent,
            chat_id: config.chat_id,
        })
    }

    pub fn send(&mut self, text: &str) -> Result<(), DeliveryError> {
        self.send_with_markup(text, None)
    }

    pub fn send_with_markup(
        &mut self,
        text: &str,
        markup: Option<&MessageMarkup>,
    ) -> Result<(), DeliveryError> {
        let mut mode = if has_markup(markup) {
            MarkupMode::WithIcon
        } else {
            MarkupMode::PlainText
        };
        // Строго монотонный переход без зацикливания: WithIcon -> WithoutIcon -> PlainText.
        loop {
            match self.send_once(text, markup, mode) {
                Ok(()) => return Ok(()),
                Err(SendAttemptError::ButtonIconRejected) => match mode {
                    MarkupMode::WithIcon => mode = MarkupMode::WithoutIcon,
                    MarkupMode::WithoutIcon => mode = MarkupMode::PlainText,
                    MarkupMode::PlainText => return Err(DeliveryError::ChannelUnavailable),
                },
                Err(SendAttemptError::MarkupRejected) => match mode {
                    MarkupMode::WithIcon | MarkupMode::WithoutIcon => mode = MarkupMode::PlainText,
                    MarkupMode::PlainText => return Err(DeliveryError::ChannelUnavailable),
                },
                Err(SendAttemptError::Delivery(err)) => return Err(err),
            }
        }
    }

    fn send_once(
        &mut self,
        text: &str,
        markup: Option<&MessageMarkup>,
        mode: MarkupMode,
    ) -> Result<(), SendAttemptError> {
        self.sent.store(false, Ordering::Release);
        let (effective_mode, entities, reply_markup) = if mode == MarkupMode::PlainText {
            (MarkupMode::PlainText, None, None)
        } else {
            let fields = build_markup_fields(markup, mode == MarkupMode::WithIcon);
            if fields.0.is_some() || fields.1.is_some() {
                (mode, fields.0, fields.1)
            } else {
                (MarkupMode::PlainText, None, None)
            }
        };
        let payload = SendMessagePayload {
            chat_id: self.chat_id,
            text,
            link_preview_options: LinkPreviewOptions { is_disabled: true },
            entities,
            reply_markup,
        };
        let body = match serde_json::to_string(&payload) {
            Ok(body) => body,
            Err(_) if effective_mode != MarkupMode::PlainText => {
                return Err(SendAttemptError::MarkupRejected);
            }
            Err(_) => return Err(SendAttemptError::Delivery(DeliveryError::RequestRejected)),
        };

        let mut response = self
            .agent
            .post(&self.url)
            .header("Content-Type", "application/json")
            .send(&body)
            .map_err(|_| {
                SendAttemptError::Delivery(if self.sent.load(Ordering::Acquire) {
                    DeliveryError::ResponseLost
                } else {
                    DeliveryError::ChannelUnavailable
                })
            })?;
        let status = response.status().as_u16();
        let bytes = response
            .body_mut()
            .with_config()
            .limit(MAX_RESPONSE_BYTES)
            .read_to_vec()
            .map_err(|_| SendAttemptError::Delivery(DeliveryError::ResponseLost))?;
        classify_send_attempt(status, &bytes, effective_mode)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_button_icon_rejections_without_false_positives() {
        for desc in [
            "Bad Request: BUTTON_ICON_CUSTOM_EMOJI_INVALID",
            "Bad Request: BUTTON_ICON_INVALID",
            "Bad Request: icon_custom_emoji_id is invalid",
            "Bad Request: invalid icon_custom_emoji field",
            "Bad Request: custom_emoji_id is not allowed",
            "Bad Request: custom emoji identifier is invalid",
            "Bad Request: button icon is not supported",
        ] {
            assert!(
                is_button_icon_rejection(desc),
                "expected button icon rejection: {desc}"
            );
        }
        for desc in [
            "Bad Request: ENTITY_BOUNDS_INVALID",
            "Bad Request: BUTTON_COPY_TEXT_INVALID",
            "Bad Request: invalid copy_text field",
            "Bad Request: can't parse entities",
            "Bad Request: reply_markup is invalid",
            "Bad Request: inline keyboard button text is empty",
            "Bad Request: chat not found",
            "Bad Request: PEER_ID_INVALID",
            "Bad Request: MESSAGE IS TOO LONG",
            "Bad Request: message text is empty",
            "Forbidden: bot was blocked by the user",
        ] {
            assert!(
                !is_button_icon_rejection(desc),
                "unexpected button icon rejection: {desc}"
            );
        }
    }

    #[test]
    fn recognizes_markup_and_keyboard_rejections_without_false_positives() {
        for desc in [
            "Bad Request: can't parse entities: Can't find end of the entity",
            "Bad Request: ENTITY_BOUNDS_INVALID",
            "Bad Request: message entities invalid",
            "Bad Request: reply_markup is invalid",
            "Bad Request: can't parse reply keyboard markup JSON object",
            "Bad Request: inline_keyboard must be an array",
            "Bad Request: inline keyboard button text is empty",
            "Bad Request: BUTTON_COPY_TEXT_INVALID",
            "Bad Request: invalid copy_text field",
        ] {
            assert!(
                is_markup_rejection(desc),
                "expected markup rejection: {desc}"
            );
        }
        for desc in [
            "Bad Request: chat not found",
            "Bad Request: PEER_ID_INVALID",
            "Bad Request: MESSAGE IS TOO LONG",
            "Bad Request: message text is empty",
            "Bad Request: identity verification failed",
            "Forbidden: bot was blocked by the user",
        ] {
            assert!(
                !is_markup_rejection(desc),
                "unexpected markup rejection: {desc}"
            );
        }
    }

    #[test]
    fn classifies_http_400_icon_and_markup_rejections_by_mode() {
        let icon_err = br#"{"ok":false,"error_code":400,"description":"Bad Request: BUTTON_ICON_CUSTOM_EMOJI_INVALID"}"#;
        let bare_icon_err = br#"{"ok":false,"error_code":400,"description":"Bad Request: icon_custom_emoji_id is invalid"}"#;
        let entity_err =
            br#"{"ok":false,"error_code":400,"description":"Bad Request: ENTITY_BOUNDS_INVALID"}"#;
        let copy_err = br#"{"ok":false,"error_code":400,"description":"Bad Request: BUTTON_COPY_TEXT_INVALID"}"#;
        let chat_err =
            br#"{"ok":false,"error_code":400,"description":"Bad Request: chat not found"}"#;
        let missing_desc = br#"{"ok":false,"error_code":400}"#;

        // С иконкой ошибка иконки (даже с префиксом BUTTON_ICON_) классифицируется раньше MarkupRejected.
        assert!(matches!(
            classify_send_attempt(400, icon_err, MarkupMode::WithIcon),
            Err(SendAttemptError::ButtonIconRejected)
        ));
        assert!(matches!(
            classify_send_attempt(400, bare_icon_err, MarkupMode::WithIcon),
            Err(SendAttemptError::ButtonIconRejected)
        ));
        // Без иконки повторная ошибка иконки не запускает новый повтор с разметкой.
        assert!(matches!(
            classify_send_attempt(400, icon_err, MarkupMode::WithoutIcon),
            Err(SendAttemptError::MarkupRejected)
        ));
        assert!(matches!(
            classify_send_attempt(400, bare_icon_err, MarkupMode::WithoutIcon),
            Err(SendAttemptError::Delivery(
                DeliveryError::ChannelUnavailable
            ))
        ));
        assert!(matches!(
            classify_send_attempt(400, icon_err, MarkupMode::PlainText),
            Err(SendAttemptError::Delivery(
                DeliveryError::ChannelUnavailable
            ))
        ));
        assert!(matches!(
            classify_send_attempt(400, entity_err, MarkupMode::WithIcon),
            Err(SendAttemptError::MarkupRejected)
        ));
        assert!(matches!(
            classify_send_attempt(400, entity_err, MarkupMode::WithoutIcon),
            Err(SendAttemptError::MarkupRejected)
        ));
        assert!(matches!(
            classify_send_attempt(400, copy_err, MarkupMode::WithIcon),
            Err(SendAttemptError::MarkupRejected)
        ));
        assert!(matches!(
            classify_send_attempt(400, entity_err, MarkupMode::PlainText),
            Err(SendAttemptError::Delivery(
                DeliveryError::ChannelUnavailable
            ))
        ));
        assert!(matches!(
            classify_send_attempt(400, chat_err, MarkupMode::WithIcon),
            Err(SendAttemptError::Delivery(
                DeliveryError::ChannelUnavailable
            ))
        ));
        assert!(matches!(
            classify_send_attempt(400, missing_desc, MarkupMode::WithIcon),
            Err(SendAttemptError::Delivery(DeliveryError::ResponseLost))
        ));
        assert!(matches!(
            classify_send_attempt(200, entity_err, MarkupMode::WithIcon),
            Err(SendAttemptError::Delivery(
                DeliveryError::ChannelUnavailable
            ))
        ));
        assert!(matches!(
            classify_send_attempt(
                429,
                br#"{"ok":false,"error_code":429,"parameters":{"retry_after":5}}"#,
                MarkupMode::WithIcon
            ),
            Err(SendAttemptError::Delivery(DeliveryError::RateLimited {
                retry_after: Some(5)
            }))
        ));
        assert!(matches!(
            classify_send_attempt(502, b"bad gateway", MarkupMode::WithIcon),
            Err(SendAttemptError::Delivery(
                DeliveryError::ChannelUnavailable
            ))
        ));
    }

    fn spawn_scripted_client_fixture(
        responses: Vec<(u16, &'static str)>,
        drop_proxy_on_attempt: Option<usize>,
    ) -> (
        Client,
        std::thread::JoinHandle<Vec<serde_json::Value>>,
        std::thread::JoinHandle<()>,
    ) {
        use std::{
            io::{BufRead, BufReader, Read, Write},
            net::{TcpListener, TcpStream},
            thread,
        };

        let ca_key = rcgen::KeyPair::generate().unwrap();
        let mut ca_params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let ca_cert = ca_params.self_signed(&ca_key).unwrap();
        let ca_der = ca_cert.der().to_vec();
        let issuer = rcgen::Issuer::new(ca_params, ca_key);
        let leaf_key = rcgen::KeyPair::generate().unwrap();
        let leaf_params =
            rcgen::CertificateParams::new(vec!["telegram.test.invalid".to_owned()]).unwrap();
        let leaf_cert = leaf_params.signed_by(&leaf_key, &issuer).unwrap();
        let leaf_der = rustls::pki_types::CertificateDer::from(leaf_cert.der().to_vec());
        let key_der = rustls::pki_types::PrivateKeyDer::Pkcs8(
            rustls::pki_types::PrivatePkcs8KeyDer::from(leaf_key.serialize_der()),
        );
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let server_cfg = Arc::new(
            rustls::ServerConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(vec![leaf_der], key_der)
                .unwrap(),
        );

        let total_connections = responses.len() + usize::from(drop_proxy_on_attempt.is_some());
        let tg_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let tg_port = tg_listener.local_addr().unwrap().port();
        let tg_handle = thread::spawn(move || {
            let mut captured = Vec::new();
            for (status, resp_body) in responses {
                let (stream, _) = tg_listener.accept().unwrap();
                let conn = rustls::ServerConnection::new(Arc::clone(&server_cfg)).unwrap();
                let mut tls = rustls::StreamOwned::new(conn, stream);
                let mut reader = BufReader::new(&mut tls);
                let mut content_len = 0usize;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" || line.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':')
                        && k.eq_ignore_ascii_case("content-length")
                    {
                        content_len = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0u8; content_len];
                reader.read_exact(&mut body).unwrap();
                captured.push(serde_json::from_slice(&body).unwrap());
                let resp = format!(
                    "HTTP/1.1 {status} Status\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                    resp_body.len()
                );
                reader.get_mut().write_all(resp.as_bytes()).unwrap();
                reader.get_mut().flush().unwrap();
            }
            captured
        });

        let proxy_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy_port = proxy_listener.local_addr().unwrap().port();
        let proxy_handle = thread::spawn(move || {
            for attempt in 0..total_connections {
                let (mut client, _) = proxy_listener.accept().unwrap();
                let mut head = [0u8; 2];
                client.read_exact(&mut head).unwrap();
                let mut methods = vec![0u8; head[1] as usize];
                client.read_exact(&mut methods).unwrap();
                if drop_proxy_on_attempt == Some(attempt) {
                    drop(client);
                    break;
                }
                client.write_all(&[5, 0]).unwrap();
                let mut req = [0u8; 4];
                client.read_exact(&mut req).unwrap();
                let mut dlen = [0u8; 1];
                client.read_exact(&mut dlen).unwrap();
                let mut dname = vec![0u8; dlen[0] as usize];
                client.read_exact(&mut dname).unwrap();
                let mut pbuf = [0u8; 2];
                client.read_exact(&mut pbuf).unwrap();
                let mut upstream = TcpStream::connect(("127.0.0.1", tg_port)).unwrap();
                client.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).unwrap();
                let mut c_read = client.try_clone().unwrap();
                let mut u_write = upstream.try_clone().unwrap();
                let t = thread::spawn(move || {
                    let _ = std::io::copy(&mut c_read, &mut u_write);
                    let _ = u_write.shutdown(std::net::Shutdown::Write);
                });
                let _ = std::io::copy(&mut upstream, &mut client);
                let _ = client.shutdown(std::net::Shutdown::Write);
                let _ = t.join();
            }
        });

        let cfg = Telegram {
            chat_id: 42,
            socks5_proxy: format!("socks5h://127.0.0.1:{proxy_port}"),
        };
        let secrets = Secrets::parse("TELEGRAM_BOT_TOKEN=123:marker_tok").unwrap();
        let client = Client::with(
            &cfg,
            &secrets,
            &format!("https://telegram.test.invalid:{tg_port}"),
            vec![Certificate::from_der(&ca_der).to_owned()],
            Duration::from_secs(2),
            Duration::from_secs(2),
        )
        .unwrap();
        (client, tg_handle, proxy_handle)
    }

    fn sample_markup() -> MessageMarkup {
        MessageMarkup {
            entities: vec![crate::sms_codes::CodeEntity {
                offset: 5,
                length: 6,
            }],
            copy_buttons: vec!["012345".into()],
        }
    }

    #[test]
    fn send_with_markup_falls_back_icon_then_plain_without_looping() {
        let (mut client, tg_handle, proxy_handle) = spawn_scripted_client_fixture(
            vec![
                (
                    400,
                    r#"{"ok":false,"error_code":400,"description":"Bad Request: BUTTON_ICON_CUSTOM_EMOJI_INVALID"}"#,
                ),
                (
                    400,
                    r#"{"ok":false,"error_code":400,"description":"Bad Request: ENTITY_BOUNDS_INVALID"}"#,
                ),
                (
                    400,
                    r#"{"ok":false,"error_code":400,"description":"Bad Request: BUTTON_ICON_INVALID"}"#,
                ),
            ],
            None,
        );
        let err = client
            .send_with_markup("Код: 012345", Some(&sample_markup()))
            .unwrap_err();
        let captured = tg_handle.join().unwrap();
        proxy_handle.join().unwrap();

        assert_eq!(err, DeliveryError::ChannelUnavailable);
        assert_eq!(captured.len(), 3);
        let first_btn = &captured[0]["reply_markup"]["inline_keyboard"][0][0];
        assert_eq!(first_btn["text"], "Скопировать 012345");
        assert_eq!(
            first_btn["icon_custom_emoji_id"],
            COPY_BUTTON_ICON_CUSTOM_EMOJI_ID
        );
        let second_btn = &captured[1]["reply_markup"]["inline_keyboard"][0][0];
        assert_eq!(second_btn["text"], "Скопировать 012345");
        assert!(second_btn.get("icon_custom_emoji_id").is_none());
        assert_eq!(second_btn["copy_text"]["text"], "012345");
        assert!(captured[1].get("entities").is_some());
        assert!(captured[2].get("entities").is_none());
        assert!(captured[2].get("reply_markup").is_none());
    }

    #[test]
    fn fallback_resets_sent_flag_before_second_attempt() {
        for (first_error, expect_icon_on_first) in [
            (
                r#"{"ok":false,"error_code":400,"description":"Bad Request: ENTITY_BOUNDS_INVALID"}"#,
                true,
            ),
            (
                r#"{"ok":false,"error_code":400,"description":"Bad Request: icon_custom_emoji_id is invalid"}"#,
                true,
            ),
        ] {
            let (mut client, tg_handle, proxy_handle) =
                spawn_scripted_client_fixture(vec![(400, first_error)], Some(1));
            let err = client
                .send_with_markup("Код: 012345", Some(&sample_markup()))
                .unwrap_err();
            let captured = tg_handle.join().unwrap();
            proxy_handle.join().unwrap();
            assert_eq!(err, DeliveryError::ChannelUnavailable);
            assert_eq!(captured.len(), 1);
            let btn = &captured[0]["reply_markup"]["inline_keyboard"][0][0];
            assert_eq!(btn["text"], "Скопировать 012345");
            assert_eq!(
                btn.get("icon_custom_emoji_id").is_some(),
                expect_icon_on_first
            );
        }
    }
}
