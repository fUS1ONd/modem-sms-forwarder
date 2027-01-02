#![forbid(unsafe_code)]

use crate::{Secrets, Telegram, tls};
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
pub const TEST_MESSAGE: &str = "Доставка настроена\nmodem-sms-forwarder";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EntityKind {
    Code,
    Bold,
    Italic,
    Blockquote,
}

impl EntityKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Code => "code",
            Self::Bold => "bold",
            Self::Italic => "italic",
            Self::Blockquote => "blockquote",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TextEntity {
    pub kind: EntityKind,
    pub offset: usize,
    pub length: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct OutgoingMarkup {
    pub entities: Vec<TextEntity>,
    pub copy_buttons: Vec<String>,
}

pub(crate) fn entity_for_byte_range(
    text: &str,
    kind: EntityKind,
    byte_start: usize,
    byte_end: usize,
) -> Option<TextEntity> {
    let prefix = text.get(..byte_start)?;
    let slice = text.get(byte_start..byte_end)?;
    let length = slice.encode_utf16().count();
    if length == 0 {
        return None;
    }
    Some(TextEntity {
        kind,
        offset: prefix.encode_utf16().count(),
        length,
    })
}

/// Собирает служебное уведомление в нативной цитате (`blockquote`) с жирным заголовком
/// и опциональным курсивным пояснением. Работает через UTF-16 `entities` без `parse_mode`.
pub(crate) fn service_notice(
    title: &str,
    detail_plain: Option<&str>,
    detail_italic: Option<&str>,
) -> (String, OutgoingMarkup) {
    let mut text = String::from(title);
    let mut italic_range = None;
    match (detail_plain, detail_italic) {
        (Some(plain), Some(italic)) => {
            text.push('\n');
            text.push_str(plain);
            text.push(' ');
            let start = text.len();
            text.push_str(italic);
            italic_range = Some((start, text.len()));
        }
        (Some(plain), None) => {
            text.push('\n');
            text.push_str(plain);
        }
        (None, Some(italic)) => {
            text.push('\n');
            let start = text.len();
            text.push_str(italic);
            italic_range = Some((start, text.len()));
        }
        (None, None) => {}
    }

    let mut entities = Vec::with_capacity(3);
    if let Some(e) = entity_for_byte_range(&text, EntityKind::Blockquote, 0, text.len()) {
        entities.push(e);
    }
    if let Some(e) = entity_for_byte_range(&text, EntityKind::Bold, 0, title.len()) {
        entities.push(e);
    }
    if let Some((start, end)) = italic_range
        && let Some(e) = entity_for_byte_range(&text, EntityKind::Italic, start, end)
    {
        entities.push(e);
    }

    (
        text,
        OutgoingMarkup {
            entities,
            copy_buttons: Vec::new(),
        },
    )
}

const MAX_RESPONSE_BYTES: u64 = 1024 * 1024;
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryError {
    RequestRejected,
    ChannelUnavailable,
    RateLimited { retry_after: Option<u64> },
    ResponseLost,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EditOutcome {
    Edited,
    TargetUnavailable,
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
struct EditMessageTextPayload<'a> {
    chat_id: i64,
    message_id: i64,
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
    inline_keyboard: Vec<Vec<InlineKeyboardButtonPayload>>,
}

#[derive(Serialize)]
struct InlineKeyboardButtonPayload {
    text: String,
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
pub(crate) struct MessageId(i64);

impl MessageId {
    pub(crate) fn new(raw: i64) -> Option<Self> {
        (raw > 0).then_some(Self(raw))
    }

    pub(crate) fn get(self) -> i64 {
        self.0
    }
}

enum AttemptError {
    MarkupRejected,
    Delivery(DeliveryError),
}

#[derive(Deserialize)]
struct TelegramResponse {
    ok: bool,
    #[serde(default)]
    result: Option<serde_json::Value>,
    #[serde(default)]
    error_code: Option<u16>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    parameters: Option<ResponseParameters>,
}

fn extract_message_id(resp: &TelegramResponse) -> Option<MessageId> {
    resp.result
        .as_ref()
        .and_then(|v| v.get("message_id"))
        .and_then(serde_json::Value::as_i64)
        .and_then(MessageId::new)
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

fn is_edit_not_modified(description: &str) -> bool {
    let lower = description.to_ascii_lowercase();
    ["message is not modified", "message_not_modified"]
        .iter()
        .any(|needle| lower.contains(needle))
}

fn is_edit_target_unavailable(description: &str) -> bool {
    let lower = description.to_ascii_lowercase();
    [
        "message to edit not found",
        "message can't be edited",
        "message cannot be edited",
        "message_id_invalid",
        "message_not_editable",
        "message identifier is not specified",
        "message_id_empty",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn classify_send_attempt(
    status: u16,
    body: &[u8],
    allow_markup_fallback: bool,
) -> Result<Option<MessageId>, AttemptError> {
    if allow_markup_fallback && status == 400 {
        let parsed: Option<TelegramResponse> = serde_json::from_slice(body).ok();
        if let Some(resp) = parsed
            && !resp.ok
            && resp.error_code == Some(400)
            && resp.description.as_deref().is_some_and(is_markup_rejection)
        {
            return Err(AttemptError::MarkupRejected);
        }
    }
    classify_response(status, body).map_err(AttemptError::Delivery)
}

fn classify_edit_attempt(
    status: u16,
    body: &[u8],
    allow_markup_fallback: bool,
) -> Result<EditOutcome, AttemptError> {
    let parsed: Option<TelegramResponse> = serde_json::from_slice(body).ok();
    if status == 400
        && let Some(resp) = parsed.as_ref()
        && !resp.ok
        && resp.error_code == Some(400)
        && let Some(desc) = resp.description.as_deref()
    {
        // Порядок критичен: ответ "message is not modified" часто содержит "reply markup".
        if is_edit_not_modified(desc) {
            return Ok(EditOutcome::Edited);
        }
        if is_edit_target_unavailable(desc) {
            return Ok(EditOutcome::TargetUnavailable);
        }
        if allow_markup_fallback && is_markup_rejection(desc) {
            return Err(AttemptError::MarkupRejected);
        }
        return Err(AttemptError::Delivery(classify_error_payload(
            400,
            Some(resp),
        )));
    }
    classify_response(status, body)
        .map(|_| EditOutcome::Edited)
        .map_err(AttemptError::Delivery)
}

fn with_markup_fallback<T>(
    first: Result<T, AttemptError>,
    fallback: impl FnOnce() -> Result<T, AttemptError>,
) -> Result<T, DeliveryError> {
    match first {
        Ok(value) => Ok(value),
        // Единственный переход к обычному тексту без entities и reply_markup.
        Err(AttemptError::MarkupRejected) => match fallback() {
            Ok(value) => Ok(value),
            Err(AttemptError::Delivery(err)) => Err(err),
            Err(AttemptError::MarkupRejected) => Err(DeliveryError::RequestRejected),
        },
        Err(AttemptError::Delivery(err)) => Err(err),
    }
}

fn copy_button_columns(buttons: &[String]) -> usize {
    if buttons.len() <= 1 {
        return 1;
    }
    if buttons.len() == 3 && buttons.iter().all(|b| b.chars().count() <= 6) {
        return 3;
    }
    2
}

fn build_markup_fields(
    markup: Option<&OutgoingMarkup>,
) -> (
    Option<Vec<MessageEntityPayload>>,
    Option<ReplyMarkupPayload>,
) {
    let Some(markup) = markup else {
        return (None, None);
    };
    let entities = (!markup.entities.is_empty()).then(|| {
        markup
            .entities
            .iter()
            .map(|entity| MessageEntityPayload {
                kind: entity.kind.as_str(),
                offset: entity.offset,
                length: entity.length,
            })
            .collect()
    });
    let reply_markup = (!markup.copy_buttons.is_empty()).then(|| {
        let cols = copy_button_columns(&markup.copy_buttons);
        let inline_keyboard = markup
            .copy_buttons
            .chunks(cols)
            .map(|row| {
                row.iter()
                    .map(|value| InlineKeyboardButtonPayload {
                        text: value.clone(),
                        copy_text: CopyTextButtonPayload {
                            text: value.clone(),
                        },
                    })
                    .collect()
            })
            .collect();
        ReplyMarkupPayload { inline_keyboard }
    });
    (entities, reply_markup)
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

fn classify_response(status: u16, body: &[u8]) -> Result<Option<MessageId>, DeliveryError> {
    let parsed: Option<TelegramResponse> = serde_json::from_slice(body).ok();
    match status {
        200 => match parsed {
            Some(resp) if resp.ok => Ok(extract_message_id(&resp)),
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
    let (text, markup) = service_notice("Доставка настроена", None, Some("modem-sms-forwarder"));
    debug_assert_eq!(text, TEST_MESSAGE);
    Client::with(
        config,
        secrets,
        api_base,
        root_certs,
        connect_timeout,
        request_timeout,
    )?
    .send_with_markup(&text, Some(&markup))
    .map(|_| ())
}

pub(crate) struct Client {
    agent: Agent,
    send_url: String,
    edit_url: String,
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

        let token = secrets.telegram_bot_token.expose();
        let send_url = format!("{api_base}/bot{token}/sendMessage");
        let edit_url = format!("{api_base}/bot{token}/editMessageText");
        Ok(Self {
            agent,
            send_url,
            edit_url,
            sent,
            chat_id: config.chat_id,
        })
    }

    pub fn send_with_markup(
        &mut self,
        text: &str,
        markup: Option<&OutgoingMarkup>,
    ) -> Result<Option<MessageId>, DeliveryError> {
        with_markup_fallback(self.send_once(text, markup), || self.send_once(text, None))
    }

    pub fn edit_with_markup(
        &mut self,
        message_id: MessageId,
        text: &str,
        markup: Option<&OutgoingMarkup>,
    ) -> Result<EditOutcome, DeliveryError> {
        with_markup_fallback(self.edit_once(message_id, text, markup), || {
            self.edit_once(message_id, text, None)
        })
    }

    fn build_edit_payload<'a>(
        chat_id: i64,
        message_id: MessageId,
        text: &'a str,
        markup: Option<&OutgoingMarkup>,
    ) -> (EditMessageTextPayload<'a>, bool) {
        let (entities, reply_markup) = build_markup_fields(markup);
        let allow_markup_fallback = markup.is_some();
        // В Telegram пропуск reply_markup в editMessageText оставляет старые кнопки на сообщении.
        let reply_markup = if markup.is_some() {
            reply_markup.or_else(|| {
                Some(ReplyMarkupPayload {
                    inline_keyboard: Vec::new(),
                })
            })
        } else {
            None
        };
        (
            EditMessageTextPayload {
                chat_id,
                message_id: message_id.get(),
                text,
                link_preview_options: LinkPreviewOptions { is_disabled: true },
                entities,
                reply_markup,
            },
            allow_markup_fallback,
        )
    }

    fn send_once(
        &mut self,
        text: &str,
        markup: Option<&OutgoingMarkup>,
    ) -> Result<Option<MessageId>, AttemptError> {
        let (entities, reply_markup) = build_markup_fields(markup);
        let allow_markup_fallback = entities.is_some() || reply_markup.is_some();
        let payload = SendMessagePayload {
            chat_id: self.chat_id,
            text,
            link_preview_options: LinkPreviewOptions { is_disabled: true },
            entities,
            reply_markup,
        };
        let body = match serde_json::to_string(&payload) {
            Ok(body) => body,
            Err(_) if allow_markup_fallback => {
                return self.send_once(text, None);
            }
            Err(_) => return Err(AttemptError::Delivery(DeliveryError::RequestRejected)),
        };
        let (status, bytes) = self.post_json(&self.send_url, &body)?;
        classify_send_attempt(status, &bytes, allow_markup_fallback)
    }

    fn edit_once(
        &mut self,
        message_id: MessageId,
        text: &str,
        markup: Option<&OutgoingMarkup>,
    ) -> Result<EditOutcome, AttemptError> {
        let (payload, allow_markup_fallback) =
            Self::build_edit_payload(self.chat_id, message_id, text, markup);
        let body = match serde_json::to_string(&payload) {
            Ok(body) => body,
            Err(_) if allow_markup_fallback => {
                return self.edit_once(message_id, text, None);
            }
            Err(_) => return Err(AttemptError::Delivery(DeliveryError::RequestRejected)),
        };
        let (status, bytes) = self.post_json(&self.edit_url, &body)?;
        classify_edit_attempt(status, &bytes, allow_markup_fallback)
    }

    fn post_json(&self, url: &str, body: &str) -> Result<(u16, Vec<u8>), AttemptError> {
        self.sent.store(false, Ordering::Release);
        let mut response = self
            .agent
            .post(url)
            .header("Content-Type", "application/json")
            .send(body)
            .map_err(|_| {
                AttemptError::Delivery(if self.sent.load(Ordering::Acquire) {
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
            .map_err(|_| AttemptError::Delivery(DeliveryError::ResponseLost))?;
        Ok((status, bytes))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn classifies_http_400_markup_rejection_only_when_fallback_allowed() {
        let entity_err =
            br#"{"ok":false,"error_code":400,"description":"Bad Request: ENTITY_BOUNDS_INVALID"}"#;
        let copy_err = br#"{"ok":false,"error_code":400,"description":"Bad Request: BUTTON_COPY_TEXT_INVALID"}"#;
        let chat_err =
            br#"{"ok":false,"error_code":400,"description":"Bad Request: chat not found"}"#;
        let missing_desc = br#"{"ok":false,"error_code":400}"#;

        assert!(matches!(
            classify_send_attempt(400, entity_err, true),
            Err(AttemptError::MarkupRejected)
        ));
        assert!(matches!(
            classify_send_attempt(400, copy_err, true),
            Err(AttemptError::MarkupRejected)
        ));
        assert!(matches!(
            classify_send_attempt(400, entity_err, false),
            Err(AttemptError::Delivery(DeliveryError::ChannelUnavailable))
        ));
        assert!(matches!(
            classify_send_attempt(400, chat_err, true),
            Err(AttemptError::Delivery(DeliveryError::ChannelUnavailable))
        ));
        assert!(matches!(
            classify_send_attempt(400, missing_desc, true),
            Err(AttemptError::Delivery(DeliveryError::ResponseLost))
        ));
        assert!(matches!(
            classify_send_attempt(200, entity_err, true),
            Err(AttemptError::Delivery(DeliveryError::ChannelUnavailable))
        ));
        assert!(matches!(
            classify_send_attempt(
                429,
                br#"{"ok":false,"error_code":429,"parameters":{"retry_after":5}}"#,
                true
            ),
            Err(AttemptError::Delivery(DeliveryError::RateLimited {
                retry_after: Some(5)
            }))
        ));
        assert!(matches!(
            classify_send_attempt(502, b"bad gateway", true),
            Err(AttemptError::Delivery(DeliveryError::ChannelUnavailable))
        ));
    }

    fn assert_fallback_resets_sent_flag(
        error_desc: &'static str,
        call: impl FnOnce(&mut Client, &OutgoingMarkup) -> DeliveryError,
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

        let tg_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let tg_port = tg_listener.local_addr().unwrap().port();
        let tg_handle = thread::spawn(move || {
            let (stream, _) = tg_listener.accept().unwrap();
            let conn = rustls::ServerConnection::new(server_cfg).unwrap();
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
            let resp_body =
                format!(r#"{{"ok":false,"error_code":400,"description":"{error_desc}"}}"#);
            let resp = format!(
                "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                resp_body.len()
            );
            reader.get_mut().write_all(resp.as_bytes()).unwrap();
            reader.get_mut().flush().unwrap();
        });

        // Прокси пропускает 1-е соединение и обрывает 2-е до отправки HTTP-байтов.
        let proxy_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy_port = proxy_listener.local_addr().unwrap().port();
        let proxy_handle = thread::spawn(move || {
            for attempt in 0..2 {
                let (mut client, _) = proxy_listener.accept().unwrap();
                let mut head = [0u8; 2];
                client.read_exact(&mut head).unwrap();
                let mut methods = vec![0u8; head[1] as usize];
                client.read_exact(&mut methods).unwrap();
                if attempt == 1 {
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
        let mut client = Client::with(
            &cfg,
            &secrets,
            &format!("https://telegram.test.invalid:{tg_port}"),
            vec![Certificate::from_der(&ca_der).to_owned()],
            Duration::from_secs(2),
            Duration::from_secs(2),
        )
        .unwrap();
        let markup = OutgoingMarkup {
            entities: vec![TextEntity {
                kind: EntityKind::Code,
                offset: 5,
                length: 6,
            }],
            copy_buttons: vec!["012345".into()],
        };
        let err = call(&mut client, &markup);
        proxy_handle.join().unwrap();
        tg_handle.join().unwrap();
        assert_eq!(err, DeliveryError::ChannelUnavailable);
    }

    #[test]
    fn fallback_resets_sent_flag_before_second_attempt() {
        assert_fallback_resets_sent_flag("Bad Request: ENTITY_BOUNDS_INVALID", |client, markup| {
            client
                .send_with_markup("Код: 012345", Some(markup))
                .unwrap_err()
        });
    }

    #[test]
    fn groups_copy_buttons_into_compact_rows_without_prefix() {
        let (_, rm_one) = build_markup_fields(Some(&OutgoingMarkup {
            entities: Vec::new(),
            copy_buttons: vec!["012345".into()],
        }));
        let kb_one = rm_one.unwrap().inline_keyboard;
        assert_eq!(kb_one.len(), 1);
        assert_eq!(kb_one[0].len(), 1);
        assert_eq!(kb_one[0][0].text, "012345");
        assert_eq!(kb_one[0][0].copy_text.text, "012345");

        let (_, rm_two) = build_markup_fields(Some(&OutgoingMarkup {
            entities: Vec::new(),
            copy_buttons: vec!["0042".into(), "123456".into()],
        }));
        let kb_two = rm_two.unwrap().inline_keyboard;
        assert_eq!(kb_two.len(), 1);
        assert_eq!(kb_two[0].len(), 2);

        let (_, rm_three_short) = build_markup_fields(Some(&OutgoingMarkup {
            entities: Vec::new(),
            copy_buttons: vec!["0042".into(), "Ab12Cd".into(), "ab12cd".into()],
        }));
        let kb_three_short = rm_three_short.unwrap().inline_keyboard;
        assert_eq!(kb_three_short.len(), 1);
        assert_eq!(kb_three_short[0].len(), 3);

        let (_, rm_three_long) = build_markup_fields(Some(&OutgoingMarkup {
            entities: Vec::new(),
            copy_buttons: vec!["0042".into(), "12345678".into(), "A7b9X2k4P9".into()],
        }));
        let kb_three_long = rm_three_long.unwrap().inline_keyboard;
        assert_eq!(kb_three_long.len(), 2);
        assert_eq!(kb_three_long[0].len(), 2);
        assert_eq!(kb_three_long[1].len(), 1);
    }

    #[test]
    fn extracts_positive_message_id_from_send_response() {
        assert_eq!(
            classify_send_attempt(200, br#"{"ok":true,"result":{"message_id":42}}"#, true).ok(),
            Some(MessageId::new(42))
        );
        for body in [
            br#"{"ok":true}"#.as_slice(),
            br#"{"ok":true,"result":true}"#.as_slice(),
            br#"{"ok":true,"result":{"message_id":0}}"#.as_slice(),
            br#"{"ok":true,"result":{"message_id":-5}}"#.as_slice(),
        ] {
            assert_eq!(classify_send_attempt(200, body, true).ok(), Some(None));
        }
    }

    #[test]
    fn classifies_edit_attempts_with_safe_priority() {
        assert!(matches!(
            classify_edit_attempt(200, br#"{"ok":true,"result":{"message_id":7}}"#, true),
            Ok(EditOutcome::Edited)
        ));
        assert!(matches!(
            classify_edit_attempt(200, br#"{"ok":true,"result":true}"#, true),
            Ok(EditOutcome::Edited)
        ));
        // Критично: описание "message is not modified" содержит "reply markup" и не должно уходить в fallback.
        let not_modified = br#"{"ok":false,"error_code":400,"description":"Bad Request: message is not modified: specified new message content and reply markup are exactly the same as a current content and reply markup of the message"}"#;
        assert!(matches!(
            classify_edit_attempt(400, not_modified, true),
            Ok(EditOutcome::Edited)
        ));
        for desc in [
            "Bad Request: message to edit not found",
            "Bad Request: message can't be edited",
            "Bad Request: message cannot be edited",
            "Bad Request: MESSAGE_ID_INVALID",
            "Bad Request: MESSAGE_NOT_EDITABLE",
            "Bad Request: message identifier is not specified",
            "Bad Request: MESSAGE_ID_EMPTY",
        ] {
            let body = format!(r#"{{"ok":false,"error_code":400,"description":"{desc}"}}"#);
            assert!(
                matches!(
                    classify_edit_attempt(400, body.as_bytes(), true),
                    Ok(EditOutcome::TargetUnavailable)
                ),
                "unexpected result for {desc}"
            );
        }
        let entity_err =
            br#"{"ok":false,"error_code":400,"description":"Bad Request: ENTITY_BOUNDS_INVALID"}"#;
        let copy_err = br#"{"ok":false,"error_code":400,"description":"Bad Request: BUTTON_COPY_TEXT_INVALID"}"#;
        assert!(matches!(
            classify_edit_attempt(400, entity_err, true),
            Err(AttemptError::MarkupRejected)
        ));
        assert!(matches!(
            classify_edit_attempt(400, copy_err, true),
            Err(AttemptError::MarkupRejected)
        ));
        assert!(matches!(
            classify_edit_attempt(400, entity_err, false),
            Err(AttemptError::Delivery(DeliveryError::ChannelUnavailable))
        ));
        assert!(matches!(
            classify_edit_attempt(
                400,
                br#"{"ok":false,"error_code":400,"description":"Bad Request: MESSAGE IS TOO LONG"}"#,
                false
            ),
            Err(AttemptError::Delivery(DeliveryError::RequestRejected))
        ));
        assert!(matches!(
            classify_edit_attempt(
                400,
                br#"{"ok":false,"error_code":400,"description":"Bad Request: chat not found"}"#,
                true
            ),
            Err(AttemptError::Delivery(DeliveryError::ChannelUnavailable))
        ));
        assert!(matches!(
            classify_edit_attempt(400, br#"{"ok":false,"error_code":400}"#, true),
            Err(AttemptError::Delivery(DeliveryError::ResponseLost))
        ));
        assert!(matches!(
            classify_edit_attempt(
                429,
                br#"{"ok":false,"error_code":429,"parameters":{"retry_after":3}}"#,
                true
            ),
            Err(AttemptError::Delivery(DeliveryError::RateLimited {
                retry_after: Some(3)
            }))
        ));
        assert!(matches!(
            classify_edit_attempt(502, b"bad gateway", true),
            Err(AttemptError::Delivery(DeliveryError::ChannelUnavailable))
        ));
    }

    #[test]
    fn edit_payload_explicitly_clears_reply_markup_except_on_fallback() {
        let message_id = MessageId::new(99).unwrap();
        let with_entities_only = OutgoingMarkup {
            entities: vec![TextEntity {
                kind: EntityKind::Bold,
                offset: 0,
                length: 4,
            }],
            copy_buttons: Vec::new(),
        };
        let (payload_clear, fallback_clear) =
            Client::build_edit_payload(42, message_id, "Текст", Some(&with_entities_only));
        assert!(fallback_clear);
        let json_clear = serde_json::to_value(payload_clear).unwrap();
        assert_eq!(json_clear["chat_id"], 42);
        assert_eq!(json_clear["message_id"], 99);
        assert_eq!(
            json_clear["reply_markup"]["inline_keyboard"],
            serde_json::json!([])
        );

        let with_buttons = OutgoingMarkup {
            entities: Vec::new(),
            copy_buttons: vec!["012345".into()],
        };
        let (payload_btn, _) =
            Client::build_edit_payload(42, message_id, "012345", Some(&with_buttons));
        let json_btn = serde_json::to_value(payload_btn).unwrap();
        assert_eq!(
            json_btn["reply_markup"]["inline_keyboard"][0][0]["copy_text"]["text"],
            "012345"
        );

        let (payload_plain, fallback_plain) =
            Client::build_edit_payload(42, message_id, "Текст", None);
        assert!(!fallback_plain);
        let json_plain = serde_json::to_value(payload_plain).unwrap();
        assert!(json_plain.get("entities").is_none());
        assert!(json_plain.get("reply_markup").is_none());
    }

    #[test]
    fn edit_fallback_resets_sent_flag_before_second_attempt() {
        assert_fallback_resets_sent_flag(
            "Bad Request: BUTTON_COPY_TEXT_INVALID",
            |client, markup| {
                client
                    .edit_with_markup(MessageId::new(77).unwrap(), "Код: 012345", Some(markup))
                    .unwrap_err()
            },
        );
    }
}
