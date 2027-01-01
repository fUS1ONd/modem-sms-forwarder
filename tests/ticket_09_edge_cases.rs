#![forbid(unsafe_code)]
#![cfg(unix)]

use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};
use rustls::{
    ServerConfig, ServerConnection, StreamOwned,
    pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer},
};
use serde_json::Value;
use std::{
    collections::VecDeque,
    fs,
    io::{self, BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Child, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

const BIN: &str = env!("CARGO_BIN_EXE_modem-sms-forwarder");
const TIMEOUT: Duration = Duration::from_secs(8);
const TEST_TOKEN: &str = "987654321:MARKER_bot_secret_token";
const TEST_CHAT_ID: i64 = 777_888_999;

struct TlsFixture {
    ca_pem: String,
    server_config: Arc<ServerConfig>,
}

fn tls_fixture(san: &str) -> TlsFixture {
    let ca_key = KeyPair::generate().unwrap();
    let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca_cert = ca_params.self_signed(&ca_key).unwrap();
    let issuer = Issuer::new(ca_params, ca_key);

    let leaf_key = KeyPair::generate().unwrap();
    let leaf_params = CertificateParams::new(vec![san.to_owned()]).unwrap();
    let leaf_cert = leaf_params.signed_by(&leaf_key, &issuer).unwrap();
    let leaf_der = CertificateDer::from(leaf_cert.der().to_vec());
    let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(leaf_key.serialize_der()));

    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let server_config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![leaf_der], key_der)
        .unwrap();

    TlsFixture {
        ca_pem: ca_cert.pem(),
        server_config: Arc::new(server_config),
    }
}

fn read_http_request<S: Read>(stream: S) -> io::Result<(BufReader<S>, String, String)> {
    let mut reader = BufReader::new(stream);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line)? == 0 {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "empty"));
    }
    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line)?;
        if line == "\r\n" || line == "\n" || line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':')
            && k.eq_ignore_ascii_case("content-length")
        {
            content_length = v.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0u8; content_length];
    reader.read_exact(&mut body)?;
    Ok((
        reader,
        request_line.trim().to_owned(),
        String::from_utf8(body).unwrap(),
    ))
}

fn spawn_https_telegram(
    server_config: Arc<ServerConfig>,
    responses: Vec<(u16, &'static str)>,
) -> (u16, Arc<AtomicBool>, thread::JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop);
    let mut queue = VecDeque::from(responses);

    let handle = thread::spawn(move || {
        let mut received = Vec::new();
        while !stop_flag.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                    let Ok(conn) = ServerConnection::new(Arc::clone(&server_config)) else {
                        continue;
                    };
                    let mut tls = StreamOwned::new(conn, stream);
                    let Ok((mut reader, _line, body)) = read_http_request(&mut tls) else {
                        continue;
                    };
                    let (status, resp_body) = queue.pop_front().unwrap_or((200, r#"{"ok":true}"#));
                    if status == 200 {
                        let json: Value = serde_json::from_str(&body).unwrap();
                        received.push(json["text"].as_str().unwrap().to_owned());
                    }
                    let reason = if status == 200 { "OK" } else { "Error" };
                    let resp = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                        resp_body.len()
                    );
                    let _ = reader.get_mut().write_all(resp.as_bytes());
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
        received
    });
    (port, stop, handle)
}

fn spawn_socks5_proxy(target_port: u16) -> (u16, Arc<AtomicBool>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop);

    let handle = thread::spawn(move || {
        while !stop_flag.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((mut client, _)) => {
                    let _ = client.set_nonblocking(false);
                    let _ = client.set_read_timeout(Some(Duration::from_secs(2)));
                    let _ = client.set_write_timeout(Some(Duration::from_secs(2)));
                    thread::spawn(move || {
                        let mut head = [0u8; 2];
                        if client.read_exact(&mut head).is_err() || head[0] != 0x05 {
                            return;
                        }
                        let mut methods = vec![0u8; head[1] as usize];
                        if client.read_exact(&mut methods).is_err() {
                            return;
                        }
                        if client.write_all(&[0x05, 0x00]).is_err() {
                            return;
                        }
                        let mut req = [0u8; 4];
                        if client.read_exact(&mut req).is_err() || req[0] != 0x05 || req[1] != 0x01
                        {
                            return;
                        }
                        match req[3] {
                            0x01 => {
                                let mut buf = [0u8; 4];
                                if client.read_exact(&mut buf).is_err() {
                                    return;
                                }
                            }
                            0x03 => {
                                let mut len = [0u8; 1];
                                if client.read_exact(&mut len).is_err() {
                                    return;
                                }
                                let mut dom = vec![0u8; len[0] as usize];
                                if client.read_exact(&mut dom).is_err() {
                                    return;
                                }
                            }
                            _ => return,
                        }
                        let mut port_buf = [0u8; 2];
                        if client.read_exact(&mut port_buf).is_err() {
                            return;
                        }
                        let Ok(mut upstream) = TcpStream::connect(("127.0.0.1", target_port))
                        else {
                            return;
                        };
                        let _ = upstream.set_read_timeout(Some(Duration::from_secs(2)));
                        let _ = upstream.set_write_timeout(Some(Duration::from_secs(2)));
                        if client
                            .write_all(&[0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, 0, 0])
                            .is_err()
                        {
                            return;
                        }
                        let Ok(mut c_read) = client.try_clone() else {
                            return;
                        };
                        let Ok(mut u_write) = upstream.try_clone() else {
                            return;
                        };
                        let t1 = thread::spawn(move || {
                            let _ = io::copy(&mut c_read, &mut u_write);
                            let _ = u_write.shutdown(std::net::Shutdown::Write);
                        });
                        let _ = io::copy(&mut upstream, &mut client);
                        let _ = client.shutdown(std::net::Shutdown::Write);
                        let _ = t1.join();
                    });
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });
    (port, stop, handle)
}

struct Service {
    child: Child,
    events: mpsc::Receiver<Value>,
}

impl Service {
    fn start(dir: &Path) -> Self {
        let mut child = Command::new(BIN)
            .current_dir(dir)
            .env_clear()
            .env("SSL_CERT_FILE", "ca.pem")
            .env("ALL_PROXY", "http://127.0.0.1:1")
            .args(["run", "--secrets-file", "keys", "--config", "config.toml"])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stderr = child.stderr.take().unwrap();
        let (tx, events) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stderr).lines() {
                let line = line.unwrap();
                if let Ok(v) = serde_json::from_str::<Value>(&line) {
                    let _ = tx.send(v);
                }
            }
        });
        let svc = Self { child, events };
        let startup = svc.event("startup");
        assert_eq!(startup["config"], "ok");
        svc
    }

    fn event(&self, name: &str) -> Value {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let event = self
                .events
                .recv_timeout(left)
                .unwrap_or_else(|e| panic!("timeout waiting for event {name}: {e}"));
            if event["event"] == name {
                return event;
            }
        }
    }

    fn stop(mut self) {
        let _ = Command::new("kill")
            .args(["-TERM", &self.child.id().to_string()])
            .status();
        let _ = self.child.wait();
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn workspace(proxy: u16, ca: &str) -> (TcpListener, tempfile::TempDir) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let config = include_str!("../config.example.toml")
        .replace("modem.invalid", &listener.local_addr().unwrap().to_string())
        .replace("proxy.invalid:1080", &format!("127.0.0.1:{proxy}"))
        .replace("chat_id = 42", &format!("chat_id = {TEST_CHAT_ID}"));
    fs::write(dir.path().join("config.toml"), config).unwrap();
    fs::write(dir.path().join("ca.pem"), ca).unwrap();
    let keys = dir.path().join("keys");
    fs::write(&keys, format!("TELEGRAM_BOT_TOKEN={TEST_TOKEN}")).unwrap();
    fs::set_permissions(keys, fs::Permissions::from_mode(0o600)).unwrap();
    (listener, dir)
}

fn modem_serve(listener: &TcpListener, expected_path: &str, response: &str) {
    let deadline = Instant::now() + TIMEOUT;
    let mut stream = loop {
        match listener.accept() {
            Ok((s, _)) => break s,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(5));
            }
            Err(e) => panic!("missing {expected_path}: {e}"),
        }
    };
    stream.set_nonblocking(false).unwrap();
    stream.set_read_timeout(Some(TIMEOUT)).unwrap();
    let (_, line, _body) = read_http_request(&stream).unwrap();
    assert!(
        line.contains(expected_path),
        "expected {expected_path}, got {line}"
    );
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{response}",
        response.len()
    )
    .unwrap();
}

const SESSION: &str = "<response><SesInfo>SessionID=MARKER_cookie</SesInfo><TokInfo>MARKER_token</TokInfo></response>";
const EMPTY_PAGE: &str = "<response><Count>0</Count><Messages></Messages></response>";

#[test]
fn memory_and_sim_alerts_are_not_silently_dropped_on_transient_telegram_rate_limit() {
    let tls = tls_fixture("api.telegram.org");
    // Первый запрос (уведомление о приросте SIM) получает временный 429,
    // все последующие запросы успешны.
    let (tg_port, tg_stop, tg_handle) = spawn_https_telegram(
        tls.server_config,
        vec![
            (
                429,
                r#"{"ok":false,"error_code":429,"description":"Too Many Requests","parameters":{"retry_after":1}}"#,
            ),
            (200, r#"{"ok":true}"#),
        ],
    );
    let (proxy_port, proxy_stop, proxy_handle) = spawn_socks5_proxy(tg_port);
    let (listener, dir) = workspace(proxy_port, &tls.ca_pem);
    let service = Service::start(dir.path());

    // Старт: 0/100, SIM 0/10.
    modem_serve(&listener, "/api/webserver/SesTokInfo", SESSION);
    modem_serve(
        &listener,
        "/api/sms/sms-count",
        "<response><LocalInbox>0</LocalInbox><LocalMax>100</LocalMax><SimInbox>0</SimInbox><SimUnread>0</SimUnread><SimMax>10</SimMax></response>",
    );
    modem_serve(&listener, "/api/sms/sms-list", EMPTY_PAGE);
    modem_serve(&listener, "/api/monitoring/status", "<response/>");
    let _ = service.event("sync");

    // Быстрый опрос: SIM достигает 90% (9/10) — возникают уведомления о приросте SIM и 90% памяти SIM.
    // Первое натыкается на временный 429 от Telegram; через 1 секунду Telegram здоров,
    // но уведомление не должно исчезнуть бесследно.
    modem_serve(&listener, "/api/sms/sms-list", EMPTY_PAGE);
    modem_serve(
        &listener,
        "/api/sms/sms-count",
        "<response><LocalInbox>0</LocalInbox><LocalMax>100</LocalMax><SimInbox>9</SimInbox><SimUnread>0</SimUnread><SimMax>10</SimMax></response>",
    );

    modem_serve(&listener, "/api/monitoring/status", "<response/>");
    let first_delivery = service.event("delivery");
    assert_eq!(first_delivery["type"], "sim_growth");

    for _ in 0..2 {
        modem_serve(&listener, "/api/sms/sms-list", EMPTY_PAGE);
        modem_serve(
            &listener,
            "/api/sms/sms-count",
            "<response><LocalInbox>0</LocalInbox><LocalMax>100</LocalMax><SimInbox>9</SimInbox><SimUnread>0</SimUnread><SimMax>10</SimMax></response>",
        );
        modem_serve(&listener, "/api/monitoring/status", "<response/>");
    }

    service.stop();
    proxy_stop.store(true, Ordering::Release);
    tg_stop.store(true, Ordering::Release);
    proxy_handle.join().unwrap();
    let delivered = tg_handle.join().unwrap();

    // Оба уведомления (прирост SIM и 90% памяти SIM) должны дойти после временного 429,
    // а не быть тихо отброшены навсегда.
    assert!(
        delivered
            .iter()
            .any(|t| t.starts_with("Новые SMS в памяти SIM")),
        "уведомление о приросте SIM было тихо потеряно после 429: {delivered:?}"
    );
    assert!(
        delivered.iter().any(|t| t.starts_with("Память SIM: 90%")),
        "уведомление о 90% памяти SIM было тихо потеряно после 429: {delivered:?}"
    );
}
