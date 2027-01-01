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

fn read_http_request<S: Read>(stream: S) -> io::Result<BufReader<S>> {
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
    Ok(reader)
}

fn spawn_https_telegram(
    server_config: Arc<ServerConfig>,
    responses: Vec<(u16, &'static str)>,
) -> (u16, Arc<AtomicBool>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop);
    let mut queue = VecDeque::from(responses);

    let handle = thread::spawn(move || {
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
                    let Ok(mut reader) = read_http_request(&mut tls) else {
                        continue;
                    };
                    let (status, body) = queue.pop_front().unwrap_or((200, r#"{"ok":true}"#));
                    let reason = if status == 200 { "OK" } else { "Error" };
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
                    let _ = client.write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 0]);
                    let mut c_in = client.try_clone().unwrap();
                    let mut u_out = upstream.try_clone().unwrap();
                    let pump = thread::spawn(move || {
                        let _ = io::copy(&mut c_in, &mut u_out);
                        let _ = u_out.shutdown(std::net::Shutdown::Write);
                    });
                    let _ = io::copy(&mut upstream, &mut client);
                    let _ = client.shutdown(std::net::Shutdown::Write);
                    let _ = pump.join();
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

fn setup_workspace(modem_addr: &str, proxy_port: u16, ca_pem: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let config = include_str!("../config.example.toml")
        .replace("modem.invalid", modem_addr)
        .replace("proxy.invalid:1080", &format!("127.0.0.1:{proxy_port}"))
        .replace("chat_id = 42", &format!("chat_id = {TEST_CHAT_ID}"));
    fs::write(dir.path().join("config.toml"), config).unwrap();
    fs::write(dir.path().join("ca.pem"), ca_pem).unwrap();
    let keys = dir.path().join("keys");
    fs::write(&keys, format!("TELEGRAM_BOT_TOKEN={TEST_TOKEN}")).unwrap();
    fs::set_permissions(keys, fs::Permissions::from_mode(0o600)).unwrap();
    dir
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
                assert!(!line.contains("MARKER_"), "утечка в логе: {line}");
                assert!(
                    !line.contains(&TEST_CHAT_ID.to_string()),
                    "утечка chat_id: {line}"
                );
                tx.send(serde_json::from_str(&line).unwrap()).unwrap();
            }
        });
        let svc = Self { child, events };
        assert_eq!(svc.event("startup")["config"], "ok");
        svc
    }

    fn event(&self, expected: &str) -> Value {
        let ev = self.events.recv_timeout(TIMEOUT).unwrap();
        assert_eq!(ev["event"], expected, "неожиданное событие: {ev}");
        ev
    }

    fn stop(mut self) {
        assert!(
            Command::new("kill")
                .args(["-TERM", &self.child.id().to_string()])
                .status()
                .unwrap()
                .success()
        );
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let ev = self
                .events
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap();
            if ev["event"] == "shutdown" {
                assert_eq!(ev["reason"], "signal");
                break;
            }
        }
        assert!(self.child.wait().unwrap().success());
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn accept_modem(listener: &TcpListener, label: &str) -> TcpStream {
    let deadline = Instant::now() + TIMEOUT;
    let stream = loop {
        match listener.accept() {
            Ok((s, _)) => break s,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(5));
            }
            Err(e) => panic!("нет запроса к модему ({label}): {e}"),
        }
    };
    stream.set_nonblocking(false).unwrap();
    stream.set_read_timeout(Some(TIMEOUT)).unwrap();
    read_http_request(stream).unwrap().into_inner()
}

fn respond_modem(mut stream: TcpStream, body: &str) {
    let resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(resp.as_bytes()).unwrap();
    stream.flush().unwrap();
}

fn modem_session(listener: &TcpListener) {
    let stream = accept_modem(listener, "session");
    respond_modem(
        stream,
        "<response><SesInfo>SessionID=MARKER_cookie</SesInfo><TokInfo>MARKER_token</TokInfo></response>",
    );
}

fn modem_status(listener: &TcpListener) {
    respond_modem(accept_modem(listener, "status"), "<response/>");
}

fn modem_count(listener: &TcpListener, total: usize) {
    let stream = accept_modem(listener, "count");
    respond_modem(
        stream,
        &format!("<response><LocalInbox>{total}</LocalInbox></response>"),
    );
}

fn modem_list(listener: &TcpListener, rows: &[String]) {
    let stream = accept_modem(listener, "list");
    let body = format!(
        "<response><Count>{}</Count><Messages>{}</Messages></response>",
        rows.len(),
        rows.concat()
    );
    respond_modem(stream, &body);
}

fn sms_xml(index: usize, status: u8, from: &str, text: &str) -> String {
    format!(
        "<Message><Index>{index}</Index><Phone>MARKER_{from}</Phone><Smstat>{status}</Smstat><Content>MARKER_{text}</Content><Date>2026-02-28 11:22:33</Date></Message>"
    )
}

/// Класс 2 (инвариант состояния инцидента):
/// Если SMS #1 столкнулась с отказом канала (502), а затем канал восстановился,
/// но SMS #1 получила постоянный отказ (400 message is too long) и предупреждение
/// об отклонении успешно доставлено (200 OK), инцидент доставки уже завершён.
/// Он не должен «протекать» в простой и приписывать время простоя следующей SMS #2.
#[test]
fn outage_closed_when_channel_recovers_on_rejected_sms_and_ok_warning() {
    let tls = tls_fixture("api.telegram.org");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let (tg_port, tg_stop, tg_handle) = spawn_https_telegram(
        tls.server_config,
        vec![
            (502, "MARKER_gateway_down"),
            (
                400,
                r#"{"ok":false,"error_code":400,"description":"Bad Request: message is too long"}"#,
            ),
            (200, r#"{"ok":true}"#),
            (200, r#"{"ok":true}"#),
            (200, r#"{"ok":true}"#),
        ],
    );
    let (proxy_port, proxy_stop, proxy_handle) = spawn_socks5_proxy(tg_port);
    let dir = setup_workspace(
        &listener.local_addr().unwrap().to_string(),
        proxy_port,
        &tls.ca_pem,
    );

    let service = Service::start(dir.path());
    modem_session(&listener);
    let first = sms_xml(1, 0, "a", "too_long");
    modem_count(&listener, 1);
    modem_list(&listener, std::slice::from_ref(&first));
    modem_status(&listener);
    assert_eq!(service.event("sync")["queue_depth"], 1);

    let err = service.event("delivery");
    assert_eq!(err["error"], "channel_unavailable");

    modem_list(&listener, std::slice::from_ref(&first));
    modem_count(&listener, 1);
    modem_status(&listener);

    let rejected = service.event("delivery");
    assert_eq!(rejected["result"], "rejected");
    let warning = service.event("delivery");
    assert_eq!(warning["type"], "rejection_warning");
    assert_eq!(warning["result"], "ok");

    // Пауза простоя при полностью исправном канале.
    for _ in 0..2 {
        modem_list(&listener, std::slice::from_ref(&first));
        modem_count(&listener, 1);
        modem_status(&listener);
    }

    let second = sms_xml(2, 0, "a", "later_ok");
    let rows = [second.clone(), first];
    modem_list(&listener, std::slice::from_ref(&second));
    modem_count(&listener, 2);
    modem_list(&listener, &rows);
    modem_status(&listener);

    let mut events_after_second = Vec::new();
    let mut saw_second_ok = false;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        match service.events.recv_timeout(Duration::from_millis(200)) {
            Ok(ev) => {
                if ev["event"] == "delivery" && ev["type"] == "sms" && ev["result"] == "ok" {
                    saw_second_ok = true;
                }
                events_after_second.push(ev);
            }
            Err(mpsc::RecvTimeoutError::Timeout) if saw_second_ok => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(e) => panic!("ошибка чтения событий: {e}"),
        }
    }
    assert!(saw_second_ok, "вторая SMS должна быть доставлена");

    let stale_recovery = events_after_second
        .iter()
        .find(|ev| ev["event"] == "recovery" && ev["duration_ms"].as_u64().unwrap_or(0) >= 2500);

    service.stop();
    proxy_stop.store(true, Ordering::Release);
    tg_stop.store(true, Ordering::Release);
    proxy_handle.join().unwrap();
    tg_handle.join().unwrap();

    assert!(
        stale_recovery.is_none(),
        "инцидент не закрылся после восстановления канала на отклонённой SMS и утёк в следующую SMS: {events_after_second:?}"
    );
}
