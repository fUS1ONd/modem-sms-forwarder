use std::{
    io::{self, BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};
use rustls::{
    ServerConfig, ServerConnection, StreamOwned,
    pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub const TELEGRAM_HOST: &str = "api.telegram.org";
const MAX_BODY_BYTES: usize = 256 * 1024;

pub struct TlsFixture {
    pub ca_pem: String,
    pub server_config: Arc<ServerConfig>,
}

pub fn generate_tls_fixture(san: &str) -> Result<TlsFixture, String> {
    let ca_key = KeyPair::generate().map_err(|_| "Не удалось создать ключ CA")?;
    let mut ca_params =
        CertificateParams::new(Vec::<String>::new()).map_err(|_| "Неверные параметры CA")?;
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca_cert = ca_params
        .self_signed(&ca_key)
        .map_err(|_| "Не удалось подписать CA")?;
    let issuer = Issuer::new(ca_params, ca_key);

    let leaf_key = KeyPair::generate().map_err(|_| "Не удалось создать ключ сертификата")?;
    let leaf_params =
        CertificateParams::new(vec![san.to_owned()]).map_err(|_| "Неверные параметры SAN")?;
    let leaf_cert = leaf_params
        .signed_by(&leaf_key, &issuer)
        .map_err(|_| "Не удалось подписать сертификат Telegram")?;
    let leaf_der = CertificateDer::from(leaf_cert.der().to_vec());
    let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(leaf_key.serialize_der()));

    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let server_config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|_| "Не удалось выбрать версии TLS")?
        .with_no_client_auth()
        .with_single_cert(vec![leaf_der], key_der)
        .map_err(|_| "Не удалось собрать конфигурацию TLS")?;

    Ok(TlsFixture {
        ca_pem: ca_cert.pem(),
        server_config: Arc::new(server_config),
    })
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CapturedMessage {
    pub seq: u64,
    pub method: String,
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chat_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entities: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_markup: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link_preview_options: Option<Value>,
    pub payload: Value,
}

pub fn redact_bot_path(raw_target: &str) -> String {
    let without_query = raw_target.split(['?', '#']).next().unwrap_or(raw_target);
    let path = if let Some((_, rest)) = without_query.split_once("://") {
        rest.find('/').map_or("/", |idx| &rest[idx..])
    } else {
        without_query
    };
    if let Some(prefix) = path.get(..4)
        && prefix.eq_ignore_ascii_case("/bot")
    {
        let rest = &path[4..];
        return match rest.split_once('/') {
            Some((_, tail)) => format!("/bot<REDACTED>/{tail}"),
            None => "/bot<REDACTED>".to_owned(),
        };
    }
    path.to_owned()
}

struct BoxInner {
    next_seq: u64,
    messages: Vec<CapturedMessage>,
}

pub struct TelegramBox {
    inner: Mutex<BoxInner>,
    changed: Condvar,
}

impl Default for TelegramBox {
    fn default() -> Self {
        Self {
            inner: Mutex::new(BoxInner {
                next_seq: 1,
                messages: Vec::new(),
            }),
            changed: Condvar::new(),
        }
    }
}

impl TelegramBox {
    pub fn record(&self, method: &str, raw_target: &str, body: &[u8]) -> u64 {
        let payload: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let seq = inner.next_seq;
        inner.next_seq += 1;
        let msg = CapturedMessage {
            seq,
            method: method.to_owned(),
            path: redact_bot_path(raw_target),
            chat_id: payload.get("chat_id").and_then(Value::as_i64),
            text: payload
                .get("text")
                .and_then(Value::as_str)
                .map(str::to_owned),
            entities: payload.get("entities").cloned(),
            reply_markup: payload.get("reply_markup").cloned(),
            link_preview_options: payload.get("link_preview_options").cloned(),
            payload,
        };
        inner.messages.push(msg);
        self.changed.notify_all();
        seq
    }

    pub fn snapshot(&self) -> Vec<CapturedMessage> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.messages.clone()
    }

    pub fn count(&self) -> usize {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.messages.len()
    }

    pub fn wait_for(&self, min_count: usize, timeout: Duration) -> Vec<CapturedMessage> {
        let deadline = Instant::now() + timeout;
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        while inner.messages.len() < min_count {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            if remaining.is_zero() {
                break;
            }
            let (guard, _) = self
                .changed
                .wait_timeout(inner, remaining)
                .unwrap_or_else(|e| e.into_inner());
            inner = guard;
        }
        inner.messages.clone()
    }

    pub fn clear(&self) -> usize {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let cleared = inner.messages.len();
        inner.messages.clear();
        self.changed.notify_all();
        cleared
    }
}

pub struct TelegramServer {
    port: u16,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl TelegramServer {
    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for TelegramServer {
    fn drop(&mut self) {
        self.stop();
    }
}

pub fn spawn_telegram(
    server_config: Arc<ServerConfig>,
    outbox: Arc<TelegramBox>,
) -> io::Result<TelegramServer> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    listener.set_nonblocking(true)?;
    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop);

    let handle = thread::spawn(move || {
        while !stop_flag.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((stream, _)) => {
                    if stop_flag.load(Ordering::Acquire) {
                        break;
                    }
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                    let Ok(conn) = ServerConnection::new(Arc::clone(&server_config)) else {
                        continue;
                    };
                    let tls = StreamOwned::new(conn, stream);
                    let _ = handle_tls_request(tls, &outbox);
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    Ok(TelegramServer {
        port,
        stop,
        handle: Some(handle),
    })
}

fn write_json_response(
    tls: &mut StreamOwned<ServerConnection, TcpStream>,
    status: &str,
    resp_body: &str,
) -> io::Result<()> {
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
        resp_body.len()
    );
    tls.write_all(response.as_bytes())?;
    tls.flush()
}

fn read_chunked_body<R: BufRead>(reader: &mut R) -> Result<Vec<u8>, (&'static str, &'static str)> {
    let mut body = Vec::new();
    loop {
        let mut size_line = String::new();
        if reader
            .read_line(&mut size_line)
            .map_err(|_| ("400 Bad Request", "Invalid chunked body"))?
            == 0
        {
            return Err(("400 Bad Request", "Unexpected EOF in chunked body"));
        }
        let trimmed = size_line.trim_end_matches(['\r', '\n']);
        let hex = trimmed.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(hex, 16)
            .map_err(|_| ("400 Bad Request", "Invalid chunk size"))?;
        if size == 0 {
            // Пропускаем возможные trailer-заголовки до пустой строки.
            loop {
                let mut trailer = String::new();
                if reader
                    .read_line(&mut trailer)
                    .map_err(|_| ("400 Bad Request", "Invalid chunk trailer"))?
                    == 0
                {
                    return Err(("400 Bad Request", "Missing chunk terminator"));
                }
                if trailer == "\r\n" || trailer == "\n" {
                    break;
                }
            }
            return Ok(body);
        }
        if body.len().saturating_add(size) > MAX_BODY_BYTES {
            return Err(("413 Payload Too Large", "Request body too large"));
        }
        let start = body.len();
        body.resize(start + size, 0);
        reader
            .read_exact(&mut body[start..])
            .map_err(|_| ("400 Bad Request", "Truncated chunk data"))?;
        let mut crlf = String::new();
        reader
            .read_line(&mut crlf)
            .map_err(|_| ("400 Bad Request", "Missing chunk CRLF"))?;
        if crlf != "\r\n" && crlf != "\n" {
            return Err(("400 Bad Request", "Invalid chunk terminator"));
        }
    }
}

fn handle_tls_request(
    stream: StreamOwned<ServerConnection, TcpStream>,
    outbox: &Arc<TelegramBox>,
) -> io::Result<()> {
    let mut reader = BufReader::new(stream);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line)? == 0 {
        return Ok(());
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");

    let mut content_length: Option<usize> = None;
    let mut transfer_encoding: Option<String> = None;
    let mut header_error: Option<(&'static str, &'static str)> = None;
    loop {
        let mut header = String::new();
        reader.read_line(&mut header)?;
        if header == "\r\n" || header == "\n" || header.is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':') {
            let value = value.trim();
            if name.eq_ignore_ascii_case("content-length") {
                if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
                    header_error = Some(("400 Bad Request", "Invalid Content-Length"));
                    continue;
                }
                match value.parse::<usize>() {
                    Ok(len) if content_length.is_none_or(|prev| prev == len) => {
                        content_length = Some(len);
                    }
                    Ok(_) => header_error = Some(("400 Bad Request", "Conflicting Content-Length")),
                    Err(_) => header_error = Some(("400 Bad Request", "Invalid Content-Length")),
                }
            } else if name.eq_ignore_ascii_case("transfer-encoding") {
                transfer_encoding = Some(value.to_ascii_lowercase());
            }
        }
    }

    if let Some((status, desc)) = header_error {
        let resp = json!({ "ok": false, "error_code": 400, "description": desc }).to_string();
        return write_json_response(reader.get_mut(), status, &resp);
    }

    let body = match (transfer_encoding.as_deref(), content_length) {
        (Some(_), Some(_)) => {
            let resp = json!({
                "ok": false,
                "error_code": 400,
                "description": "Conflicting Transfer-Encoding and Content-Length"
            })
            .to_string();
            return write_json_response(reader.get_mut(), "400 Bad Request", &resp);
        }
        (Some("chunked"), None) => match read_chunked_body(&mut reader) {
            Ok(bytes) => bytes,
            Err((status, desc)) => {
                let code = if status.starts_with("413") { 413 } else { 400 };
                let resp =
                    json!({ "ok": false, "error_code": code, "description": desc }).to_string();
                return write_json_response(reader.get_mut(), status, &resp);
            }
        },
        (Some(_), None) => {
            let resp = json!({
                "ok": false,
                "error_code": 400,
                "description": "Unsupported Transfer-Encoding"
            })
            .to_string();
            return write_json_response(reader.get_mut(), "400 Bad Request", &resp);
        }
        (None, Some(len)) => {
            if len > MAX_BODY_BYTES {
                let resp = json!({
                    "ok": false,
                    "error_code": 413,
                    "description": "Request body too large"
                })
                .to_string();
                return write_json_response(reader.get_mut(), "413 Payload Too Large", &resp);
            }
            let mut buf = vec![0u8; len];
            reader.read_exact(&mut buf)?;
            buf
        }
        (None, None) => Vec::new(),
    };

    let (status, resp_body) =
        if method == "POST" && redact_bot_path(target) == "/bot<REDACTED>/sendMessage" {
            let seq = outbox.record(method, target, &body);
            (
                "200 OK",
                json!({ "ok": true, "result": { "message_id": seq } }).to_string(),
            )
        } else {
            (
                "404 Not Found",
                json!({ "ok": false, "error_code": 404, "description": "Not Found" }).to_string(),
            )
        };

    write_json_response(reader.get_mut(), status, &resp_body)
}
