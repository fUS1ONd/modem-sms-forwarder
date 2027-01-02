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
const TIMEOUT: Duration = Duration::from_secs(5);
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

struct CapturedRequest {
    request_line: String,
    token: Option<String>,
    body: String,
}

fn read_http_request<S: Read>(stream: S) -> io::Result<(BufReader<S>, CapturedRequest)> {
    let mut reader = BufReader::new(stream);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line)? == 0 {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "empty"));
    }
    let mut content_length = 0usize;
    let mut token = None;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line)?;
        if line == "\r\n" || line == "\n" || line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("__RequestVerificationToken")
        {
            token = Some(value.trim().to_owned());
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
        CapturedRequest {
            request_line: request_line.trim().to_owned(),
            token,
            body: String::from_utf8_lossy(&body).into_owned(),
        },
    ))
}

fn spawn_https_telegram(
    server_config: Arc<ServerConfig>,
    responses: Vec<(u16, &'static str)>,
) -> (
    u16,
    Arc<AtomicBool>,
    thread::JoinHandle<Vec<CapturedRequest>>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop);
    let mut queue = VecDeque::from(responses);

    let handle = thread::spawn(move || {
        let mut captured = Vec::new();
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
                    let Ok((mut reader, req)) = read_http_request(&mut tls) else {
                        continue;
                    };
                    captured.push(req);
                    let (status, body) = queue.pop_front().unwrap_or((200, r#"{"ok":true}"#));
                    let reason = if status == 200 { "OK" } else { "Bad Request" };
                    let resp = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = reader.get_mut().write_all(resp.as_bytes());
                    let _ = reader.get_mut().flush();
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
        captured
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
                    let mut head = [0u8; 2];
                    if client.read_exact(&mut head).is_err() || head[0] != 5 {
                        continue;
                    }
                    let mut methods = vec![0u8; head[1] as usize];
                    if client.read_exact(&mut methods).is_err() {
                        continue;
                    }
                    let _ = client.write_all(&[5, 0]);
                    let mut req = [0u8; 4];
                    if client.read_exact(&mut req).is_err() || req[0] != 5 || req[1] != 1 {
                        continue;
                    }
                    match req[3] {
                        3 => {
                            let mut dlen = [0u8; 1];
                            if client.read_exact(&mut dlen).is_err() {
                                continue;
                            }
                            let mut dname = vec![0u8; dlen[0] as usize];
                            if client.read_exact(&mut dname).is_err() {
                                continue;
                            }
                        }
                        1 => {
                            let mut ip = [0u8; 4];
                            let _ = client.read_exact(&mut ip);
                        }
                        4 => {
                            let mut ip = [0u8; 16];
                            let _ = client.read_exact(&mut ip);
                        }
                        _ => continue,
                    }
                    let mut pbuf = [0u8; 2];
                    if client.read_exact(&mut pbuf).is_err() {
                        continue;
                    }
                    let Ok(mut upstream) = TcpStream::connect(("127.0.0.1", target_port)) else {
                        let _ = client.write_all(&[5, 5, 0, 1, 0, 0, 0, 0, 0, 0]);
                        continue;
                    };
                    let _ = client.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]);
                    let mut c_read = client.try_clone().unwrap();
                    let mut u_write = upstream.try_clone().unwrap();
                    let t = thread::spawn(move || {
                        let _ = io::copy(&mut c_read, &mut u_write);
                        let _ = u_write.shutdown(std::net::Shutdown::Write);
                    });
                    let _ = io::copy(&mut upstream, &mut client);
                    let _ = client.shutdown(std::net::Shutdown::Write);
                    let _ = t.join();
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
            .args(["run", "--config", "config.toml", "--secrets-file", "keys"])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stderr = child.stderr.take().unwrap();
        let (tx, events) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stderr).lines() {
                let line = line.unwrap();
                assert!(!line.contains("MARKER_"));
                assert!(!line.contains(&TEST_CHAT_ID.to_string()));
                assert!(!line.contains("://"));
                tx.send(serde_json::from_str(&line).unwrap()).unwrap();
            }
        });
        let service = Self { child, events };
        let startup = service.event("startup");
        assert_eq!(startup["config"], "ok");
        service
    }

    fn event(&self, name: &str) -> Value {
        let event = self.events.recv_timeout(TIMEOUT).unwrap();
        assert_eq!(event["event"], name, "{event}");
        event
    }

    fn stop(mut self) {
        assert!(
            Command::new("kill")
                .args(["-TERM", &self.child.id().to_string()])
                .status()
                .unwrap()
                .success()
        );
        assert_eq!(self.event("shutdown")["reason"], "signal");
        assert!(self.child.wait().unwrap().success());
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn accept_modem(listener: &TcpListener, label: &str) -> (TcpStream, CapturedRequest) {
    let deadline = Instant::now() + TIMEOUT;
    let stream = loop {
        match listener.accept() {
            Ok((s, _)) => break s,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(5))
            }
            Err(e) => panic!("не получен запрос {label}: {e}"),
        }
    };
    stream.set_nonblocking(false).unwrap();
    stream.set_read_timeout(Some(TIMEOUT)).unwrap();
    let (reader, req) = read_http_request(stream).unwrap();
    (reader.into_inner(), req)
}

fn respond_modem(mut stream: TcpStream, status: u16, body: &str) {
    let reason = if status == 200 {
        "OK"
    } else {
        "Internal Server Error"
    };
    write!(
        stream,
        "HTTP/1.1 {status} {reason}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
}

fn modem_session(listener: &TcpListener) {
    let (stream, req) = accept_modem(listener, "session");
    assert_eq!(req.request_line, "GET /api/webserver/SesTokInfo HTTP/1.1");
    respond_modem(
        stream,
        200,
        "<response><SesInfo>SessionID=MARKER_cookie</SesInfo><TokInfo>MARKER_token</TokInfo></response>",
    );
}

fn modem_status(listener: &TcpListener) {
    let (stream, req) = accept_modem(listener, "status");
    assert_eq!(req.request_line, "GET /api/monitoring/status HTTP/1.1");
    respond_modem(stream, 200, "<response/>");
}

fn modem_count(listener: &TcpListener, total: usize) {
    let (stream, req) = accept_modem(listener, "count");
    assert_eq!(req.request_line, "GET /api/sms/sms-count HTTP/1.1");
    respond_modem(
        stream,
        200,
        &format!("<response><LocalInbox>{total}</LocalInbox></response>"),
    );
}

fn modem_list(listener: &TcpListener, expected_count: u32, messages: &[String]) {
    modem_page(listener, 1, expected_count, messages);
}

fn modem_page(listener: &TcpListener, page: usize, expected_count: u32, messages: &[String]) {
    let (stream, req) = accept_modem(listener, "list");
    assert!(req.body.contains(&format!("<PageIndex>{page}</PageIndex>")));
    assert!(req.body.contains("<BoxType>1</BoxType><SortType>0</SortType><Ascending>0</Ascending><UnreadPreferred>0</UnreadPreferred>"));
    assert_eq!(req.request_line, "POST /api/sms/sms-list HTTP/1.1");
    assert!(
        req.body
            .contains(&format!("<ReadCount>{expected_count}</ReadCount>")),
        "ожидался ReadCount={expected_count}, получено: {}",
        req.body
    );
    let body = format!(
        "<response><Count>{}</Count><Messages>{}</Messages></response>",
        messages.len(),
        messages.concat()
    );
    if page > 1 {
        assert_eq!(req.token, Some(format!("MARKER_page{}", page - 1)));
    }
    let mut stream = stream;
    write!(stream, "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n__RequestVerificationToken: MARKER_page{page}#unused\r\n\r\n{body}", body.len()).unwrap();
}

fn sms_xml(index: u32, status: u8, sender: &str, date: &str, content: &str) -> String {
    format!(
        "<Message><Index>{index}</Index><Phone>MARKER_{sender}</Phone><Smstat>{status}</Smstat><Date>{date}</Date><Content>MARKER_{content}</Content></Message>"
    )
}

fn setup_workspace(
    modem_addr: &str,
    proxy_port: u16,
    timezone: &str,
    ca_pem: &str,
) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let config = include_str!("../config.example.toml")
        .replace("modem.invalid", modem_addr)
        .replace("proxy.invalid:1080", &format!("127.0.0.1:{proxy_port}"))
        .replace("chat_id = 42", &format!("chat_id = {TEST_CHAT_ID}"))
        .replace("Europe/Moscow", timezone);
    fs::write(dir.path().join("config.toml"), config).unwrap();
    fs::write(dir.path().join("ca.pem"), ca_pem).unwrap();
    let keys = dir.path().join("keys");
    fs::write(&keys, format!("TELEGRAM_BOT_TOKEN={TEST_TOKEN}")).unwrap();
    fs::set_permissions(keys, fs::Permissions::from_mode(0o600)).unwrap();
    dir
}

#[test]
fn run_redacts_unknown_toml_key_in_startup_error_json() {
    let dir = tempfile::tempdir().unwrap();
    let bad_config = include_str!("../config.example.toml")
        .replace("chat_id = 42", "chat_id = 42\nMARKER_secret_key = 1");
    fs::write(dir.path().join("config.toml"), bad_config).unwrap();
    let keys = dir.path().join("keys");
    fs::write(&keys, format!("TELEGRAM_BOT_TOKEN={TEST_TOKEN}")).unwrap();
    fs::set_permissions(keys, fs::Permissions::from_mode(0o600)).unwrap();

    let out = Command::new(BIN)
        .current_dir(dir.path())
        .env_clear()
        .args(["run", "--config", "config.toml", "--secrets-file", "keys"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(
        !stderr.contains("MARKER_secret_key"),
        "утечка ключа: {stderr}"
    );
    let events: Vec<Value> = stderr
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(events[0]["event"], "startup");
    assert_eq!(events[0]["error"], "Неизвестный параметр TOML");
    assert_eq!(events.last().unwrap()["reason"], "configuration");
}

#[test]
fn snapshot_rejects_duplicate_indices_and_excess_records_without_completing_init() {
    let tls = tls_fixture("api.telegram.org");
    let (tg_port, tg_stop, tg_handle) = spawn_https_telegram(tls.server_config, vec![]);
    let (proxy_port, proxy_stop, proxy_handle) = spawn_socks5_proxy(tg_port);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let dir = setup_workspace(
        &listener.local_addr().unwrap().to_string(),
        proxy_port,
        "Europe/Moscow",
        &tls.ca_pem,
    );

    let service = Service::start(dir.path());
    modem_session(&listener);

    // Попытка 1: дубликат Index в одном снимке должен отклонить инициализацию.
    modem_count(&listener, 2);
    modem_list(
        &listener,
        50,
        &[
            sms_xml(10, 0, "a", "2026-02-28 11:22:33", "dup1"),
            sms_xml(10, 0, "a", "2026-02-28 11:22:34", "dup2"),
        ],
    );
    let err1 = service.event("sync");
    assert_eq!(err1["result"], "error");
    assert_eq!(err1["error"], "invalid_response");
    assert_eq!(err1["initial"], true);
    assert_eq!(err1["queue_depth"], 0);
    assert_eq!(service.event("state")["state"], "invalid_response");

    // Попытка 2: записей больше, чем LocalInbox — несогласованный снимок.
    modem_count(&listener, 1);
    modem_list(
        &listener,
        50,
        &[
            sms_xml(11, 0, "a", "2026-02-28 11:22:35", "extra1"),
            sms_xml(10, 0, "a", "2026-02-28 11:22:34", "extra2"),
        ],
    );
    let err2 = service.event("sync");
    assert_eq!(err2["result"], "error");
    assert_eq!(err2["error"], "invalid_response");
    assert_eq!(err2["initial"], true);
    assert_eq!(err2["queue_depth"], 0);

    // Попытка 3: корректный снимок завершает инициализацию и доставляет SMS.
    modem_count(&listener, 1);
    modem_list(
        &listener,
        50,
        &[sms_xml(12, 0, "a", "2026-02-28 11:22:36", "valid")],
    );
    let ok = service.event("sync");
    assert_eq!(ok["result"], "ok");
    assert_eq!(ok["initial"], true);
    assert_eq!(ok["queue_depth"], 1);
    assert_eq!(service.event("delivery")["result"], "ok");
    modem_status(&listener);
    assert_eq!(service.event("state")["state"], "healthy");

    service.stop();
    proxy_stop.store(true, Ordering::Release);
    tg_stop.store(true, Ordering::Release);
    proxy_handle.join().unwrap();
    let reqs = tg_handle.join().unwrap();
    assert_eq!(reqs.len(), 1);
    let body: Value = serde_json::from_str(&reqs[0].body).unwrap();
    assert!(
        body["text"]
            .as_str()
            .unwrap()
            .starts_with("MARKER_valid\n\n")
    );
}

#[test]
fn non_moscow_timezone_uses_iana_label_and_recovery_forces_full_sync() {
    let tls = tls_fixture("api.telegram.org");
    let (tg_port, tg_stop, tg_handle) = spawn_https_telegram(tls.server_config, vec![]);
    let (proxy_port, proxy_stop, proxy_handle) = spawn_socks5_proxy(tg_port);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let dir = setup_workspace(
        &listener.local_addr().unwrap().to_string(),
        proxy_port,
        "UTC",
        &tls.ca_pem,
    );

    let service = Service::start(dir.path());
    modem_session(&listener);
    let first = sms_xml(1, 0, "a", "2026-02-28 11:22:33", "first");
    modem_count(&listener, 1);
    modem_list(&listener, 50, std::slice::from_ref(&first));
    modem_status(&listener);
    assert_eq!(service.event("sync")["result"], "ok");
    assert_eq!(service.event("delivery")["result"], "ok");

    // Быстрый опрос получает сбой модема, после чего восстановление обязано выполнить полную сверку.
    let (stream, req) = accept_modem(&listener, "fast_poll_fail");
    assert_eq!(req.request_line, "POST /api/sms/sms-list HTTP/1.1");
    assert!(req.body.contains("<ReadCount>1</ReadCount>"));
    respond_modem(stream, 500, "fail");
    assert_eq!(service.event("sync")["result"], "error");
    assert_eq!(service.event("state")["state"], "unreachable");

    // Новая SMS вставлена ниже верхней записи — её обнаружит только полная сверка при восстановлении.
    let hidden = sms_xml(2, 1, "a", "2026-02-28 11:20:00", "recovered");
    modem_count(&listener, 2);
    let rows = [first, hidden];
    modem_list(&listener, 50, &rows);
    let recovered = service.event("sync");
    assert_eq!(recovered["result"], "ok");
    assert_eq!(recovered["new"], 1);
    assert_eq!(service.event("delivery")["result"], "ok");
    modem_status(&listener);
    assert_eq!(service.event("state")["state"], "healthy");

    service.stop();
    let restarted = Service::start(dir.path());
    modem_session(&listener);
    modem_count(&listener, rows.len());
    modem_list(&listener, 50, &rows);
    modem_status(&listener);
    assert_eq!(restarted.event("sync")["queue_depth"], 1);
    assert_eq!(restarted.event("delivery")["result"], "ok");
    restarted.stop();

    proxy_stop.store(true, Ordering::Release);
    tg_stop.store(true, Ordering::Release);
    proxy_handle.join().unwrap();
    let reqs = tg_handle.join().unwrap();
    assert_eq!(reqs.len(), 3);
    assert!(reqs[2].body.contains("MARKER_first"));
    let first_text = serde_json::from_str::<Value>(&reqs[0].body).unwrap()["text"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        first_text.contains("SIM 0012, 28.02 11:22") && !first_text.contains("МСК"),
        "неожиданный формат даты: {first_text}"
    );
    let second_text = serde_json::from_str::<Value>(&reqs[1].body).unwrap()["text"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(second_text.starts_with("MARKER_recovered\n\n"));
}

#[test]
fn permanently_rejected_sms_is_isolated_so_following_sms_delivers() {
    let tls = tls_fixture("api.telegram.org");
    let (tg_port, tg_stop, tg_handle) = spawn_https_telegram(
        tls.server_config,
        vec![
            (
                400,
                r#"{"ok":false,"error_code":400,"description":"Bad Request: message is too long MARKER_bad_sms"}"#,
            ),
            (200, r#"{"ok":true}"#),
        ],
    );
    let (proxy_port, proxy_stop, proxy_handle) = spawn_socks5_proxy(tg_port);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let dir = setup_workspace(
        &listener.local_addr().unwrap().to_string(),
        proxy_port,
        "Europe/Moscow",
        &tls.ca_pem,
    );

    let service = Service::start(dir.path());
    modem_session(&listener);
    modem_count(&listener, 2);
    modem_list(
        &listener,
        50,
        &[
            sms_xml(2, 0, "a", "2026-02-28 11:22:34", "second"),
            sms_xml(1, 0, "a", "2026-02-28 11:22:33", "rejected"),
        ],
    );
    modem_status(&listener);
    assert_eq!(service.event("sync")["queue_depth"], 2);

    let rejected = service.event("delivery");
    assert_eq!(rejected["result"], "rejected");
    assert_eq!(rejected["error"], "request_rejected");
    assert_eq!(rejected["queue_depth"], 1);

    let warning = service.event("delivery");
    assert_eq!(warning["type"], "rejection_warning");
    assert_eq!(warning["result"], "ok");
    assert_eq!(warning["queue_depth"], 1);

    let delivered = service.event("delivery");
    assert_eq!(delivered["result"], "ok");
    assert_eq!(delivered["queue_depth"], 0);

    service.stop();
    proxy_stop.store(true, Ordering::Release);
    tg_stop.store(true, Ordering::Release);
    proxy_handle.join().unwrap();
    let reqs = tg_handle.join().unwrap();
    assert_eq!(reqs.len(), 3);
    let warning = serde_json::from_str::<Value>(&reqs[1].body).unwrap();
    let text = warning["text"].as_str().unwrap();
    assert!(text.contains("Telegram отклонил SMS") && text.contains("(SIM 0012)"));
    assert!(!text.contains("MARKER_"));
    let second_text = serde_json::from_str::<Value>(&reqs[2].body).unwrap()["text"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(second_text.starts_with("MARKER_second\n\n"));
}

fn sync_fixture() -> (
    TcpListener,
    tempfile::TempDir,
    impl FnOnce() -> Vec<CapturedRequest>,
) {
    scripted_fixture(vec![])
}

fn scripted_fixture(
    responses: Vec<(u16, &'static str)>,
) -> (
    TcpListener,
    tempfile::TempDir,
    impl FnOnce() -> Vec<CapturedRequest>,
) {
    let tls = tls_fixture("api.telegram.org");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let (tg_port, tg_stop, tg_handle) = spawn_https_telegram(tls.server_config, responses);
    let (proxy_port, proxy_stop, proxy_handle) = spawn_socks5_proxy(tg_port);
    let dir = setup_workspace(
        &listener.local_addr().unwrap().to_string(),
        proxy_port,
        "UTC",
        &tls.ca_pem,
    );
    (listener, dir, move || {
        proxy_stop.store(true, Ordering::Release);
        tg_stop.store(true, Ordering::Release);
        proxy_handle.join().unwrap();
        tg_handle.join().unwrap()
    })
}

#[test]
fn broken_proxy_is_not_probed_until_the_first_sms() {
    let proxy = TcpListener::bind("127.0.0.1:0").unwrap();
    proxy.set_nonblocking(true).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let dir = setup_workspace(
        &listener.local_addr().unwrap().to_string(),
        proxy.local_addr().unwrap().port(),
        "UTC",
        &tls_fixture("api.telegram.org").ca_pem,
    );
    let service = Service::start(dir.path());
    modem_session(&listener);
    modem_count(&listener, 0);
    modem_list(&listener, 50, &[]);
    modem_status(&listener);
    assert_eq!(service.event("sync")["queue_depth"], 0);
    modem_list(&listener, 1, &[]);
    modem_count(&listener, 0);
    let row = [sms_xml(1, 0, "a", "", "first")];
    modem_status(&listener);
    modem_list(&listener, 1, &row);
    modem_count(&listener, 1);
    assert_eq!(
        proxy.accept().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    modem_list(&listener, 50, &row);
    modem_status(&listener);
    assert_eq!(service.event("sync")["queue_depth"], 1);
    let deadline = Instant::now() + TIMEOUT;
    loop {
        match proxy.accept() {
            Ok((stream, _)) => {
                drop(stream);
                break;
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(5));
            }
            Err(e) => panic!("нет подключения к прокси: {e}"),
        }
    }
    let failure = service.event("delivery");
    assert_eq!(failure["error"], "channel_unavailable");
    assert_eq!(failure["attempt"], 1);
    assert_eq!(failure["duration_ms"], 0);
    assert_eq!(failure["queue_depth"], 1);
    service.stop();
}

#[test]
fn rate_limited_warning_delays_the_next_sms_without_repeating() {
    let (listener, dir, finish) = scripted_fixture(vec![
        (
            400,
            r#"{"ok":false,"error_code":400,"description":"Bad Request: message is too long"}"#,
        ),
        (
            429,
            r#"{"ok":false,"error_code":429,"parameters":{"retry_after":2}}"#,
        ),
    ]);
    let service = Service::start(dir.path());
    modem_session(&listener);
    let rows = [
        sms_xml(2, 0, "a", "", "second"),
        sms_xml(1, 0, "a", "", "first"),
    ];
    modem_count(&listener, 2);
    modem_list(&listener, 50, &rows);
    modem_status(&listener);
    assert_eq!(service.event("sync")["queue_depth"], 2);
    assert_eq!(service.event("delivery")["result"], "rejected");
    let warning = service.event("delivery");
    assert_eq!(warning["type"], "rejection_warning");
    assert_eq!(warning["error"], "rate_limited");
    assert_eq!(warning["retry_delay_ms"], 2000);
    let sent = service.event("delivery");
    assert_eq!(sent["type"], "sms");
    assert_eq!(sent["result"], "ok");
    assert!(sent["delivery_latency_ms"].as_u64().unwrap() >= 2000);
    service.stop();
    let requests = finish();
    assert_eq!(requests.len(), 3);
    assert!(requests[2].body.contains("MARKER_second"));
}

#[test]
fn restart_during_rate_limit_forgets_pending_read_and_removed_sms() {
    let (listener, dir, finish) = scripted_fixture(vec![(
        429,
        r#"{"ok":false,"error_code":429,"parameters":{"retry_after":90}}"#,
    )]);
    let service = Service::start(dir.path());
    modem_session(&listener);
    let unread = sms_xml(3, 0, "a", "", "available");
    modem_count(&listener, 3);
    modem_list(
        &listener,
        50,
        &[
            unread.clone(),
            sms_xml(2, 0, "a", "", "opened"),
            sms_xml(1, 0, "a", "", "removed"),
        ],
    );
    modem_status(&listener);
    assert_eq!(service.event("sync")["queue_depth"], 3);
    let failure = service.event("delivery");
    assert_eq!(failure["error"], "rate_limited");
    assert_eq!(failure["retry_delay_ms"], 90000);
    assert_eq!(failure["queue_depth"], 3);
    service.stop();

    let restarted = Service::start(dir.path());
    modem_session(&listener);
    modem_count(&listener, 2);
    modem_list(&listener, 50, &[unread, sms_xml(2, 1, "a", "", "opened")]);
    modem_status(&listener);
    assert_eq!(restarted.event("sync")["queue_depth"], 1);
    let sent = restarted.event("delivery");
    assert_eq!(sent["attempt"], 1);
    assert_eq!(sent["queue_depth"], 0);
    restarted.stop();
    let requests = finish();
    assert_eq!(requests.len(), 2);
    assert!(requests[0].body.contains("MARKER_removed"));
    assert!(requests[1].body.contains("MARKER_available"));
}

#[test]
fn retry_and_summary_use_the_proxy_without_reordering_sms() {
    for success in [true, false] {
        let summary_reply = if success {
            (200, r#"{"ok":true}"#)
        } else {
            (
                403,
                r#"{"ok":false,"error_code":403,"description":"MARKER_blocked"}"#,
            )
        };
        let (listener, dir, finish) = scripted_fixture(vec![
            (502, "MARKER_unavailable"),
            (200, r#"{"ok":true}"#),
            summary_reply,
        ]);
        let service = Service::start(dir.path());
        modem_session(&listener);
        let rows = [
            sms_xml(2, 0, "a", "", "second"),
            sms_xml(1, 0, "a", "", "first"),
        ];
        modem_count(&listener, 2);
        modem_list(&listener, 50, &rows);
        modem_status(&listener);
        assert_eq!(service.event("sync")["queue_depth"], 2);
        let failure = service.event("delivery");
        assert_eq!(failure["attempt"], 1);
        assert_eq!(failure["queue_depth"], 2);
        assert_eq!(failure["error"], "channel_unavailable");
        assert_eq!(failure["retry_delay_ms"], 1000);
        assert_eq!(failure["duration_ms"], 0);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 3);

        modem_list(&listener, 1, &rows[..1]);
        let confirmed = service.event("delivery");
        assert_eq!(confirmed["attempt"], 2);
        assert_eq!(confirmed["queue_depth"], 1);
        assert!(confirmed["delivery_latency_ms"].as_u64().unwrap() >= 1000);
        let recovery = service.event("recovery");
        if success {
            assert_eq!(recovery["result"], "ok");
        } else {
            assert_eq!(recovery["result"], "error");
            assert_eq!(recovery["error"], "channel_unavailable");
        }
        assert_eq!(recovery["queue_depth"], 1);
        let duration = recovery["duration_ms"].as_u64().unwrap();
        assert!(duration >= 1000);
        assert_eq!(service.event("delivery")["queue_depth"], 0);
        service.stop();
        let requests = finish();
        assert_eq!(requests.len(), 4);
        assert_eq!(requests[0].body, requests[1].body);
        assert!(requests[0].body.contains("MARKER_first"));
        let summary = &requests[2].body;
        assert!(
            summary.contains("Доставка в Telegram восстановлена")
                && summary.contains(&format!("Пауза {} с", duration / 1000))
        );
        assert!(!summary.contains("MARKER_"));
        assert!(requests[3].body.contains("MARKER_second"));
    }
}

fn scan(listener: &TcpListener, rows: &[String]) {
    for index in 0..=rows.len() / 50 {
        modem_page(
            listener,
            index + 1,
            50,
            &rows[index * 50..rows.len().min(index * 50 + 50)],
        );
    }
}

#[test]
fn startup_reads_to_the_short_page_and_includes_old_unread_sms() {
    let (listener, dir, finish) = sync_fixture();
    for total in [51, 0, 1, 49, 50, 150] {
        let rows: Vec<_> = (0..total)
            .rev()
            .map(|i| sms_xml(i, u8::from(i != 0), "test", "", "private"))
            .collect();
        let service = Service::start(dir.path());
        modem_session(&listener);
        modem_count(&listener, rows.len());
        scan(&listener, &rows);
        if total >= 50 {
            scan(&listener, &rows);
        }
        modem_status(&listener);
        let sync = service.event("sync");
        assert_eq!(sync["result"], "ok");
        assert_eq!(sync["records"], total);
        assert_eq!(sync["pages"], total / 50 + 1);
        assert_eq!(sync["queue_depth"], usize::from(total > 0));
        assert!(sync["duration_ms"].is_number());
        assert!(!sync.to_string().contains("MARKER"));
        if total > 0 {
            assert_eq!(service.event("delivery")["result"], "ok");
        }
        service.stop();
    }
    assert_eq!(finish().len(), 5);
}

#[test]
fn burst_stops_at_previous_head_and_delivers_across_pages_in_modem_order() {
    let (listener, dir, finish) = sync_fixture();
    let service = Service::start(dir.path());
    modem_session(&listener);
    let rows: Vec<_> = (1..=151)
        .rev()
        .map(|i| sms_xml(i, 1, "test", "2026-02-28 11:22:33", &i.to_string()))
        .collect();
    modem_count(&listener, 100);
    scan(&listener, &rows[51..]);
    scan(&listener, &rows[51..]);
    modem_status(&listener);
    assert_eq!(service.event("sync")["queue_depth"], 0);
    modem_list(&listener, 1, &rows[..1]);
    modem_count(&listener, 151);
    for _ in 0..2 {
        modem_page(&listener, 1, 50, &rows[..50]);
        modem_page(&listener, 2, 50, &rows[50..100]);
    }
    modem_status(&listener);
    let sync = service.event("sync");
    assert_eq!(sync["new"], 51);
    assert_eq!(sync["pages"], 2);
    // Пока Telegram принимает партию, модем продолжает отвечать на быстрый опрос.
    let mut remaining = 51;
    let mut deadline = Instant::now() + TIMEOUT;
    while remaining > 0 {
        match service.events.recv_timeout(Duration::from_millis(20)) {
            Ok(event) => {
                assert_eq!(event["event"], "delivery");
                assert_eq!(event["result"], "ok");
                remaining -= 1;
                deadline = Instant::now() + TIMEOUT;
            }
            Err(mpsc::RecvTimeoutError::Timeout) if Instant::now() < deadline => {}
            Err(error) => panic!("ожидание доставки: {error}"),
        }
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false).unwrap();
                stream.set_read_timeout(Some(TIMEOUT)).unwrap();
                let (reader, req) = read_http_request(stream).unwrap();
                if req.request_line == "GET /api/monitoring/status HTTP/1.1" {
                    respond_modem(reader.into_inner(), 200, "<response/>");
                    continue;
                }
                if req.request_line == "GET /api/sms/sms-count HTTP/1.1" {
                    respond_modem(
                        reader.into_inner(),
                        200,
                        "<response><LocalInbox>151</LocalInbox></response>",
                    );
                    continue;
                }
                assert!(req.body.contains("<ReadCount>1</ReadCount>"));
                respond_modem(
                    reader.into_inner(),
                    200,
                    &format!(
                        "<response><Count>1</Count><Messages>{}</Messages></response>",
                        rows[0]
                    ),
                );
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) => panic!("опрос модема: {error}"),
        }
    }
    service.stop();
    let requests = finish();
    assert_eq!(requests.len(), 51);
    for (i, request) in requests.iter().enumerate() {
        let body: Value = serde_json::from_str(&request.body).unwrap();
        assert!(
            body["text"]
                .as_str()
                .unwrap()
                .starts_with(&format!("MARKER_{}\n\n", i + 101))
        );
    }
}

#[test]
fn periodic_sync_finds_a_read_replacement_below_unchanged_head() {
    let (listener, dir, finish) = sync_fixture();
    let path = dir.path().join("config.toml");
    fs::write(
        &path,
        fs::read_to_string(&path).unwrap().replace(
            "full_sync_interval_secs = 300",
            "full_sync_interval_secs = 2",
        ),
    )
    .unwrap();
    let service = Service::start(dir.path());
    modem_session(&listener);
    for (text, depth) in [("before", 0), ("after", 1)] {
        if text == "after" {
            modem_list(&listener, 1, &[sms_xml(2, 1, "test", "", "head")]);
            modem_count(&listener, 2);
            modem_status(&listener);
        }
        modem_count(&listener, 2);
        modem_list(
            &listener,
            50,
            &[
                sms_xml(2, 1, "test", "", "head"),
                sms_xml(1, 1, "test", "", text),
            ],
        );
        modem_status(&listener);
        assert_eq!(service.event("sync")["queue_depth"], depth);
    }
    assert_eq!(service.event("delivery")["result"], "ok");
    service.stop();
    let requests = finish();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].body.contains("MARKER_after"));
}

#[test]
fn shifted_pages_truncated_xml_and_session_loss_never_commit_partial_startup() {
    let (listener, dir, finish) = sync_fixture();
    let service = Service::start(dir.path());
    modem_session(&listener);
    let mut rows: Vec<_> = (1..=51)
        .rev()
        .map(|i| sms_xml(i, u8::from(i != 51), "test", "", "old"))
        .collect();
    let first_page = |rows: &[String]| {
        modem_count(&listener, rows.len());
        modem_list(&listener, 50, &rows[..50]);
    };
    let failed = |error: &str| {
        let sync = service.event("sync");
        assert_eq!(sync["error"], error);
        assert_eq!(sync["initial"], true);
        assert_eq!(sync["queue_depth"], 0);
        assert_eq!(sync["new"], 0);
    };
    first_page(&rows);
    rows.remove(0);
    rows.push(sms_xml(52, 0, "test", "", "inserted"));
    modem_page(&listener, 2, 50, &rows[50..]);
    modem_list(&listener, 50, &rows[..50]);
    failed("invalid_response");
    assert_eq!(service.event("state")["state"], "invalid_response");

    first_page(&rows);
    modem_page(&listener, 2, 50, &[]);
    failed("invalid_response");

    for (body, error) in [
        ("<response><Count>1</Count>", "invalid_xml"),
        ("<error><code>125003</code></error>", "session"),
    ] {
        first_page(&rows);
        let (stream, req) = accept_modem(&listener, "broken page");
        assert!(req.body.contains("<PageIndex>2</PageIndex>"));
        respond_modem(stream, 200, body);
        failed(error);
    }
    assert_eq!(service.event("state")["state"], "api_unavailable");
    modem_session(&listener);
    modem_count(&listener, rows.len());
    scan(&listener, &rows);
    scan(&listener, &rows);
    let sync = service.event("sync");
    assert_eq!(sync["queue_depth"], 1);
    assert_eq!(sync["initial"], true);
    assert_eq!(service.event("delivery")["result"], "ok");
    modem_status(&listener);
    assert_eq!(service.event("state")["state"], "healthy");
    service.stop();
    let requests = finish();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].body.contains("MARKER_inserted"));
}
