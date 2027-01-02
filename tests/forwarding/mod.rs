#![forbid(unsafe_code)]

use super::*;
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    process::{Child, Command, Stdio},
    sync::mpsc,
    time::Instant,
};

const TIMEOUT: Duration = Duration::from_secs(5);

struct Service {
    child: Child,
    events: mpsc::Receiver<Value>,
}

impl Service {
    fn start(dir: &std::path::Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_modem-sms-forwarder"))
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
                assert_no_leaks(&line);
                for marker in [
                    "<response",
                    "0012",
                    "https:",
                    "http:",
                    "chat_id",
                    "SessionID",
                    "0042",
                    "004281",
                    "012345",
                    "123456",
                    "Скопировать",
                    "copy_text",
                ] {
                    assert!(!line.contains(marker));
                }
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

    fn next_event_within(&self, name: &str, timeout: Duration) -> Value {
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let event = self.events.recv_timeout(remaining).unwrap();
            if event["event"] == name {
                return event;
            }
            assert!(
                matches!(event["event"].as_str(), Some("sync" | "state" | "poll")),
                "unexpected event while waiting for {name}: {event}"
            );
        }
    }

    fn delivered(&self) {
        let event = self.event("delivery");
        assert_eq!(event["result"], "ok");
        assert!(event["delivery_latency_ms"].is_number());
        assert!(event["queue_depth"].is_number());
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

fn modem(listener: &TcpListener, route: &str, response: &str) {
    modem_page(listener, route, 1, response)
}

fn modem_page(listener: &TcpListener, route: &str, index: usize, response: &str) {
    let deadline = Instant::now() + TIMEOUT;
    let mut stream = loop {
        match listener.accept() {
            Ok((s, _)) => break s,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(5))
            }
            Err(e) => panic!("missing {route}: {e}"),
        }
    };
    stream.set_nonblocking(false).unwrap();
    stream.set_read_timeout(Some(TIMEOUT)).unwrap();
    let (_, req) = read_http_request(&stream).unwrap();
    match route {
        "session" => assert_eq!(req.request_line, "GET /api/webserver/SesTokInfo HTTP/1.1"),
        "status" => assert_eq!(req.request_line, "GET /api/monitoring/status HTTP/1.1"),
        "count" => assert_eq!(req.request_line, "GET /api/sms/sms-count HTTP/1.1"),
        count => {
            assert_eq!(req.request_line, "POST /api/sms/sms-list HTTP/1.1");
            assert!(req.body.contains(&format!(
                "<PageIndex>{index}</PageIndex><ReadCount>{count}</ReadCount>"
            )));
            assert!(req.body.contains("<BoxType>1</BoxType><SortType>0</SortType><Ascending>0</Ascending><UnreadPreferred>0</UnreadPreferred>"));
        }
    }
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{response}",
        response.len()
    )
    .unwrap();
}

fn sms(index: u32, status: u8, from: &str, text: &str) -> String {
    format!(
        "<Message><Index>{index}</Index><Phone>MARKER_{from}</Phone><Smstat>{status}</Smstat><Content>MARKER_{text}</Content><Date>2025-01-02 03:04:05</Date></Message>"
    )
}

fn page(messages: &[String]) -> String {
    format!(
        "<response><Count>{}</Count><Messages>{}</Messages></response>",
        messages.len(),
        messages.concat()
    )
}

#[test]
fn one_page_forwarding_through_proxy_survives_restart() {
    let tls = tls_fixture("api.telegram.org");
    let (release, gate) = mpsc::channel();
    let (port, tg_stop, tg_handle) = spawn_telegram_with_gate(
        tls.server_config,
        ServerBehavior::Respond {
            status: 200,
            body: r#"{"ok":true}"#,
        },
        Some(gate),
    );
    let (proxy, proxy_stop, proxy_handle) = spawn_socks5_proxy(ProxyMode::Forward {
        target_port: port,
        expected_auth: None,
        reject_auth: false,
    });
    let (listener, dir) = workspace(proxy, &tls.ca_pem, "Europe/Moscow");
    let session = || {
        modem(
            &listener,
            "session",
            "<response><SesInfo>SessionID=MARKER_cookie</SesInfo><TokInfo>MARKER_token</TokInfo></response>",
        )
    };
    let count = || {
        modem(
            &listener,
            "count",
            "<response><LocalInbox>4</LocalInbox></response>",
        )
    };
    let full = |items: &[String]| {
        count();
        modem(&listener, "50", &page(items));
    };
    let latest = |item: &str| modem(&listener, "1", &page(&[item.into()]));
    let service = Service::start(dir.path());
    session();
    full(&[sms(9, 0, "a", "partial")]);
    let failed = service.event("sync");
    assert_eq!(failed["result"], "error");
    assert_eq!(failed["queue_depth"], 0);
    assert_eq!(service.event("state")["state"], "invalid_response");
    let mut items = [
        sms(4, 1, "a", "read"),
        sms(3, 0, "spam", "skip"),
        sms(2, 0, "a", "second"),
        sms(1, 0, "a", "first"),
    ];
    full(&items);
    modem(&listener, "status", "<response/>");
    let sync = service.event("sync");
    assert_eq!(sync["excluded"], 1);
    assert_eq!(sync["records"], 4);
    assert_eq!(sync["queue_depth"], 2);
    assert_eq!(service.event("state")["state"], "healthy");
    assert!(sync["duration_ms"].is_number());
    // Telegram ещё не подтвердил первую SMS. Опрос должен пополнить очередь.
    items[0] = sms(8, 1, "a", "during");
    items[1] = sms(10, 0, "spam", "also_skip");
    latest(&items[0]);
    full(&items);
    modem(&listener, "status", "<response/>");
    let sync = service.event("sync");
    assert_eq!(sync["queue_depth"], 3);
    assert_eq!(sync["excluded"], 1);
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 3);
    release.send(()).unwrap();
    service.delivered();
    service.delivered();
    service.delivered();

    items[0] = sms(8, 0, "a", "during");
    latest(&items[0]);
    count();
    modem(&listener, "status", "<response/>");
    let appeared = Instant::now();
    items.rotate_right(1);
    items[0] = sms(5, 1, "a", "fast");
    latest(&items[0]);
    full(&items);
    modem(&listener, "status", "<response/>");
    assert_eq!(service.event("sync")["new"], 1);
    service.delivered();
    let elapsed = appeared.elapsed();
    eprintln!("API → Telegram: {} ms", elapsed.as_millis());
    assert!(elapsed < Duration::from_secs(3));

    items = [
        sms(7, 0, "a", "same"),
        sms(6, 1, "a", "same"),
        sms(5, 1, "a", "changed"),
        sms(4, 0, "a", "read"),
    ];
    latest(&items[0]);
    full(&items);
    modem(&listener, "status", "<response/>");
    assert_eq!(service.event("sync")["queue_depth"], 3);
    for _ in 0..3 {
        service.delivered();
    }
    service.stop();

    let service = Service::start(dir.path());
    session();
    full(&items);
    modem(&listener, "status", "<response/>");
    assert_eq!(service.event("sync")["queue_depth"], 2);
    service.delivered();
    service.delivered();
    service.stop();

    proxy_stop.store(true, Ordering::Release);
    tg_stop.store(true, Ordering::Release);
    let observations = proxy_handle.join().unwrap();
    let requests = tg_handle.join().unwrap();
    assert_eq!(observations.len(), 9);
    assert!(
        observations
            .iter()
            .all(|o| o.domain.as_deref() == Some("api.telegram.org") && o.port == Some(443))
    );
    let mut bodies = Vec::new();
    for req in requests {
        let body: Value = serde_json::from_str(&req.body).unwrap();
        assert_eq!(body["chat_id"], TEST_CHAT_ID);
        assert!(body.get("parse_mode").is_none());
        assert_eq!(body["link_preview_options"]["is_disabled"], true);
        let text = body["text"].as_str().unwrap();
        assert!(text.contains("MARKER_a, SIM 0012, "));
        bodies.push(
            text.split_once("\n\n")
                .unwrap()
                .0
                .strip_prefix("MARKER_")
                .unwrap()
                .to_owned(),
        );
    }
    assert_eq!(
        bodies,
        [
            "first", "second", "during", "fast", "changed", "same", "same", "read", "same"
        ]
    );
}

fn workspace(proxy: u16, ca: &str, zone: &str) -> (TcpListener, tempfile::TempDir) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let config = include_str!("../../config.example.toml")
        .replace("modem.invalid", &listener.local_addr().unwrap().to_string())
        .replace("proxy.invalid:1080", &format!("127.0.0.1:{proxy}"))
        .replace("chat_id = 42", &format!("chat_id = {TEST_CHAT_ID}"))
        .replace(
            "excluded_senders = []",
            "excluded_senders = ['MARKER_SPAM']",
        );
    fs::write(
        dir.path().join("config.toml"),
        config.replace("Europe/Moscow", zone),
    )
    .unwrap();
    fs::write(dir.path().join("ca.pem"), ca).unwrap();
    let keys = dir.path().join("keys");
    fs::write(&keys, format!("TELEGRAM_BOT_TOKEN={TEST_TOKEN}")).unwrap();
    fs::set_permissions(keys, fs::Permissions::from_mode(0o600)).unwrap();

    (listener, dir)
}

#[test]
fn memory_alerts_follow_counts_even_with_unchanged_latest_sms() {
    let tls = tls_fixture("api.telegram.org");
    let (port, tg_stop, tg_handle) = spawn_telegram_with_gate(
        tls.server_config,
        ServerBehavior::Respond {
            status: 200,
            body: r#"{"ok":true}"#,
        },
        None,
    );
    let (proxy, proxy_stop, proxy_handle) = spawn_socks5_proxy(ProxyMode::Forward {
        target_port: port,
        expected_auth: None,
        reject_auth: false,
    });
    let (listener, dir) = workspace(proxy, &tls.ca_pem, "Asia/Tokyo");
    let service = Service::start(dir.path());
    modem(
        &listener,
        "session",
        "<response><SesInfo>MARKER_session</SesInfo><TokInfo>MARKER_token</TokInfo></response>",
    );
    let counts = |used, max, sim, unread, capacity| {
        modem(
            &listener,
            "count",
            &format!(
                "<response><LocalInbox>{used}</LocalInbox><LocalMax>{max}</LocalMax><SimInbox>{sim}</SimInbox><SimUnread>{unread}</SimUnread><SimMax>{capacity}</SimMax></response>"
            ),
        );
    };
    counts(89, "100", "8", "1", "10");
    let mut rows: Vec<_> = (1..=89).rev().map(|i| sms(i, 0, "spam", "skip")).collect();
    rows[88] = sms(1, 0, "a", "first");
    for _ in 0..2 {
        modem(&listener, "50", &page(&rows[..50]));
        modem_page(&listener, "50", 2, &page(&rows[50..]));
    }
    modem(&listener, "status", "<response/>");
    assert_eq!(service.event("sync")["excluded"], 88);
    service.delivered();
    let latest = || modem(&listener, "1", &page(&rows[..1]));
    let poll = |used, max, sim, unread, capacity| {
        latest();
        counts(used, max, sim, unread, capacity);
        modem(&listener, "status", "<response/>");
    };
    let transition = |component: &str, threshold: u8, reached: bool| {
        let event = service.event("memory");
        assert_eq!(event["component"], component);
        assert_eq!(event["threshold"], threshold);
        assert_eq!(event["reached"], reached);
    };
    let sent = |kind: &str| {
        let event = service.event("delivery");
        assert_eq!(event["type"], kind);
        assert_eq!(event["result"], "ok");
    };
    poll(90, "100", "8", "1", "10");
    transition("local", 90, true);
    sent("memory");
    poll(99, "100", "8", "1", "10");
    poll(100, "100", "8", "1", "10");
    transition("local", 100, true);
    sent("memory");
    poll(100, "100", "8", "1", "10");
    poll(1, "0", "bad", "-1", "0");
    latest();
    modem(
        &listener,
        "count",
        "<response><LocalInbox>1</LocalInbox><LocalMax>bad</LocalMax></response>",
    );
    modem(&listener, "status", "<response/>");
    poll(8, "9", "8", "1", "10");
    transition("local", 90, false);
    transition("local", 100, false);
    poll(10, "11", "8", "1", "10");
    transition("local", 90, true);
    sent("memory");
    poll(10, "11", "8", "2", "10");
    service.event("sim_growth");
    sent("sim_growth");
    poll(10, "11", "9", "2", "10");
    service.event("sim_growth");
    transition("sim", 90, true);
    sent("sim_growth");
    sent("memory");
    poll(10, "11", "10", "3", "10");
    service.event("sim_growth");
    transition("sim", 100, true);
    sent("sim_growth");
    sent("memory");
    let mut changed = vec![sms(90, 0, "a", "second")];
    modem(&listener, "1", &page(&changed));
    counts(11, "12", "10", "3", "10");
    changed.extend_from_slice(&rows[..10]);
    modem(&listener, "50", &page(&changed));
    modem(&listener, "status", "<response/>");
    assert_eq!(service.event("sync")["new"], 1);
    service.delivered();
    service.stop();
    proxy_stop.store(true, Ordering::Release);
    tg_stop.store(true, Ordering::Release);
    let routes = proxy_handle.join().unwrap();
    let requests = tg_handle.join().unwrap();
    assert_eq!(routes.len(), 10);
    assert!(
        routes
            .iter()
            .all(|r| r.domain.as_deref() == Some("api.telegram.org") && r.port == Some(443))
    );
    let expected = [
        "Память модема: 90%",
        "Память модема: 100%",
        "Память модема: 90%",
        "Новые SMS в памяти SIM",
        "Новые SMS в памяти SIM",
        "Память SIM: 90%",
        "Новые SMS в памяти SIM",
        "Память SIM: 100%",
    ];
    assert_eq!(requests.len(), expected.len() + 2);
    for (request, body) in [(&requests[0], "first"), (&requests[9], "second")] {
        let payload: Value = serde_json::from_str(&request.body).unwrap();
        assert_eq!(payload["chat_id"], TEST_CHAT_ID);
        assert!(
            payload["text"]
                .as_str()
                .unwrap()
                .starts_with(&format!("MARKER_{body}\n\n"))
        );
    }
    for (req, prefix) in requests[1..9].iter().zip(expected) {
        let body: Value = serde_json::from_str(&req.body).unwrap();
        assert_eq!(body["chat_id"], TEST_CHAT_ID);
        let text = body["text"].as_str().unwrap();
        assert!(text.starts_with(prefix) && text.ends_with("(SIM 0012)"));
        assert!(!text.contains("MARKER"));
        assert_service_blockquote(&body);
    }
}

#[test]
fn sim_transitions_are_logged_and_reported_through_socks() {
    let tls = tls_fixture("api.telegram.org");
    let (port, tg_stop, tg_handle) = spawn_telegram_with_gate(
        tls.server_config,
        ServerBehavior::Respond {
            status: 200,
            body: r#"{"ok":true}"#,
        },
        None,
    );
    let (proxy, proxy_stop, proxy_handle) = spawn_socks5_proxy(ProxyMode::Forward {
        target_port: port,
        expected_auth: None,
        reject_auth: false,
    });
    let (listener, dir) = workspace(proxy, &tls.ca_pem, "UTC");
    let path = dir.path().join("config.toml");
    let config = fs::read_to_string(&path).unwrap().replace(
        "outage_alert_delay_secs = 120",
        "outage_alert_delay_secs = 1",
    );
    fs::write(path, config).unwrap();
    let service = Service::start(dir.path());
    modem(
        &listener,
        "session",
        "<response><SesInfo>MARKER_session</SesInfo><TokInfo>MARKER_token</TokInfo></response>",
    );
    let count = || {
        modem(
            &listener,
            "count",
            "<response><LocalInbox>0</LocalInbox></response>",
        )
    };
    let fault = "<response><SimStatus>0</SimStatus><Extra>MARKER_raw</Extra></response>";
    count();
    modem(&listener, "50", &page(&[]));
    assert_eq!(service.event("sync")["result"], "ok");
    modem(&listener, "status", fault);
    let start = service.event("state");
    assert_eq!(start["component"], "sim");
    assert_eq!(start["previous"], "healthy");
    assert_eq!(start["state"], "sim_unavailable");
    assert!(start["started_at"].is_string());
    assert_eq!(start["duration_ms"], 0);
    let poll = |status| {
        modem(&listener, "1", &page(&[]));
        count();
        modem(&listener, "status", status);
    };
    assert!(matches!(
        service.events.recv_timeout(Duration::from_secs(1)),
        Err(mpsc::RecvTimeoutError::Timeout)
    ));
    poll(fault);
    assert_eq!(service.event("delivery")["type"], "outage_warning");
    poll("<response><SimStatus>1</SimStatus></response>");
    let end = service.event("state");
    assert_eq!(end["component"], "sim");
    assert_eq!(end["previous"], "sim_unavailable");
    assert_eq!(end["state"], "healthy");
    assert_eq!(end["started_at"], start["started_at"]);
    assert!(end["duration_ms"].as_u64().unwrap() >= 1000);
    assert_eq!(service.event("delivery")["type"], "outage_recovery");
    service.stop();
    proxy_stop.store(true, Ordering::Release);
    tg_stop.store(true, Ordering::Release);
    let routes = proxy_handle.join().unwrap();
    assert_eq!(routes.len(), 2);
    assert!(
        routes
            .iter()
            .all(|r| r.domain.as_deref() == Some("api.telegram.org") && r.port == Some(443))
    );
    let requests = tg_handle.join().unwrap();
    assert_eq!(requests.len(), 2);
    for (req, expected) in requests.iter().zip(["SIM", "восстановлен"]) {
        let payload: Value = serde_json::from_str(&req.body).unwrap();
        let text = payload["text"].as_str().unwrap();
        assert!(text.contains(expected) && !text.contains("MARKER"));
        assert_service_blockquote(&payload);
    }
}

fn spawn_scripted_telegram(
    server_config: Arc<ServerConfig>,
    responses: Vec<ServerBehavior>,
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

    let handle = thread::spawn(move || {
        let mut captured = Vec::new();
        let mut script = responses.into_iter();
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
                    let behavior = script.next().unwrap_or(ServerBehavior::Respond {
                        status: 200,
                        body: r#"{"ok":true}"#,
                    });
                    match behavior {
                        ServerBehavior::Respond { status, body } => {
                            let reason = match status {
                                200 => "OK",
                                400 => "Bad Request",
                                429 => "Too Many Requests",
                                502 => "Bad Gateway",
                                _ => "Status",
                            };
                            let resp = format!(
                                "HTTP/1.1 {status} {reason}\r\n\
                                 Content-Type: application/json\r\n\
                                 Content-Length: {}\r\n\
                                 Connection: close\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = reader.get_mut().write_all(resp.as_bytes());
                            let _ = reader.get_mut().flush();
                        }
                        ServerBehavior::DropAfterRequest => drop(reader),
                        ServerBehavior::HangAfterRequest => {
                            let _ = reader
                                .get_mut()
                                .sock
                                .set_read_timeout(Some(Duration::from_secs(2)));
                            let deadline = Instant::now() + Duration::from_secs(12);
                            while Instant::now() < deadline && !stop_flag.load(Ordering::Acquire) {
                                thread::sleep(Duration::from_millis(50));
                            }
                            drop(reader);
                        }
                    }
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

fn recover_entities_by_type(payload: &Value, kind: &str) -> Vec<String> {
    let text = payload["text"].as_str().unwrap();
    let units: Vec<u16> = text.encode_utf16().collect();
    payload
        .get("entities")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|entity| entity["type"] == kind)
        .map(|entity| {
            let offset = entity["offset"].as_u64().unwrap() as usize;
            let length = entity["length"].as_u64().unwrap() as usize;
            String::from_utf16(&units[offset..offset + length]).unwrap()
        })
        .collect()
}

fn recover_utf16_entities(payload: &Value) -> Vec<String> {
    recover_entities_by_type(payload, "code")
}

fn assert_service_blockquote(payload: &Value) {
    assert!(payload.get("parse_mode").is_none());
    assert!(payload.get("reply_markup").is_none());
    assert_eq!(payload["link_preview_options"]["is_disabled"], true);
    let text = payload["text"].as_str().unwrap();
    assert_eq!(
        recover_entities_by_type(payload, "code"),
        Vec::<String>::new()
    );
    assert_eq!(recover_entities_by_type(payload, "blockquote"), [text]);
    assert_eq!(
        recover_entities_by_type(payload, "bold"),
        [text.lines().next().unwrap()]
    );
}

fn assert_copy_buttons(payload: &Value, expected: &[&str]) {
    let keyboard = payload["reply_markup"]["inline_keyboard"]
        .as_array()
        .unwrap();
    let cols = if expected.len() <= 1 {
        1
    } else if expected.len() == 3 && expected.iter().all(|b| b.chars().count() <= 6) {
        3
    } else {
        2
    };
    let expected_rows: Vec<&[&str]> = expected.chunks(cols).collect();
    assert_eq!(keyboard.len(), expected_rows.len());
    for (row, &expected_row) in keyboard.iter().zip(&expected_rows) {
        let row = row.as_array().unwrap();
        assert_eq!(row.len(), expected_row.len());
        for (button, &value) in row.iter().zip(expected_row) {
            assert_eq!(button["text"], value);
            assert_eq!(button["copy_text"]["text"], value);
            assert!(button.get("callback_data").is_none());
        }
    }
}

fn run_single_sms_scenario(
    sender: &str,
    content: &str,
    responses: Vec<ServerBehavior>,
    expected_outcome: impl FnOnce(&Service),
) -> (Vec<ProxyObservation>, Vec<CapturedRequest>) {
    let tls = tls_fixture("api.telegram.org");
    let (port, tg_stop, tg_handle) = spawn_scripted_telegram(tls.server_config, responses);
    let (proxy, proxy_stop, proxy_handle) = spawn_socks5_proxy(ProxyMode::Forward {
        target_port: port,
        expected_auth: None,
        reject_auth: false,
    });
    let (listener, dir) = workspace(proxy, &tls.ca_pem, "Europe/Moscow");
    let config_path = dir.path().join("config.toml");
    let config = fs::read_to_string(&config_path)
        .unwrap()
        .replace("fast_interval_secs = 1", "fast_interval_secs = 60");
    fs::write(config_path, config).unwrap();
    let service = Service::start(dir.path());
    modem(
        &listener,
        "session",
        "<response><SesInfo>MARKER_session</SesInfo><TokInfo>MARKER_token</TokInfo></response>",
    );
    let item = format!(
        "<Message><Index>1</Index><Phone>{sender}</Phone><Smstat>0</Smstat><Content>{content}</Content><Date>2026-03-01 12:00:00</Date></Message>"
    );
    modem(
        &listener,
        "count",
        "<response><LocalInbox>1</LocalInbox></response>",
    );
    modem(&listener, "50", &page(&[item]));
    modem(&listener, "status", "<response/>");
    assert_eq!(service.event("sync")["new"], 1);
    expected_outcome(&service);
    service.stop();
    proxy_stop.store(true, Ordering::Release);
    tg_stop.store(true, Ordering::Release);
    (proxy_handle.join().unwrap(), tg_handle.join().unwrap())
}

#[test]
fn forwards_digital_codes_with_utf16_entities_copy_buttons_and_no_leaks() {
    let content = "🔑 Карта *4321. Сумма 1500 ₽. Код: 0042. OTP: 123456. Повтор кода: 0042";
    let (routes, requests) = run_single_sms_scenario(
        "Bank 🚀 999999",
        content,
        vec![ServerBehavior::Respond {
            status: 200,
            body: r#"{"ok":true}"#,
        }],
        |service| service.delivered(),
    );
    assert_eq!(routes.len(), 1);
    assert!(routes.iter().all(|r| r.atyp == Some(3)
        && r.domain.as_deref() == Some("api.telegram.org")
        && r.port == Some(443)));
    assert_eq!(requests.len(), 1);
    let payload: Value = serde_json::from_str(&requests[0].body).unwrap();
    assert!(payload.get("parse_mode").is_none());
    assert_eq!(payload["link_preview_options"]["is_disabled"], true);
    assert_eq!(
        payload["text"].as_str().unwrap(),
        format!("{content}\n\nBank 🚀 999999, SIM 0012, 01.03 12:00")
    );
    assert_eq!(recover_utf16_entities(&payload), ["0042", "123456", "0042"]);
    assert_eq!(
        recover_entities_by_type(&payload, "bold"),
        ["Bank 🚀 999999"]
    );
    assert_eq!(
        recover_entities_by_type(&payload, "italic"),
        ["SIM 0012, 01.03 12:00"]
    );
    assert_copy_buttons(&payload, &["0042", "123456"]);

    // Убеждаемся, что без совпадений нет code-выделений и reply_markup, остаётся только типографика подписи.
    let (_, plain_requests) = run_single_sms_scenario(
        "Код 888888",
        "Баланс карты *4321 составляет 15420,50 ₽.",
        vec![ServerBehavior::Respond {
            status: 200,
            body: r#"{"ok":true}"#,
        }],
        |service| service.delivered(),
    );
    assert_eq!(plain_requests.len(), 1);
    let plain_payload: Value = serde_json::from_str(&plain_requests[0].body).unwrap();
    assert!(plain_payload.get("parse_mode").is_none());
    assert!(plain_payload.get("reply_markup").is_none());
    assert!(recover_utf16_entities(&plain_payload).is_empty());
    assert_eq!(
        recover_entities_by_type(&plain_payload, "bold"),
        ["Код 888888"]
    );
    assert_eq!(
        recover_entities_by_type(&plain_payload, "italic"),
        ["SIM 0012, 01.03 12:00"]
    );
    assert_eq!(plain_payload["link_preview_options"]["is_disabled"], true);
}

#[test]
fn falls_back_once_on_explicit_markup_and_keyboard_errors() {
    for error_body in [
        r#"{"ok":false,"error_code":400,"description":"Bad Request: ENTITY_BOUNDS_INVALID"}"#,
        r#"{"ok":false,"error_code":400,"description":"Bad Request: BUTTON_COPY_TEXT_INVALID"}"#,
    ] {
        let (_, requests) = run_single_sms_scenario(
            "MARKER_bank",
            "MARKER_Ваш код: 012345",
            vec![
                ServerBehavior::Respond {
                    status: 400,
                    body: error_body,
                },
                ServerBehavior::Respond {
                    status: 200,
                    body: r#"{"ok":true}"#,
                },
            ],
            |service| service.delivered(),
        );
        assert_eq!(requests.len(), 2);
        let first: Value = serde_json::from_str(&requests[0].body).unwrap();
        let second: Value = serde_json::from_str(&requests[1].body).unwrap();
        assert_eq!(recover_utf16_entities(&first), ["012345"]);
        assert_copy_buttons(&first, &["012345"]);
        assert_eq!(first["text"], second["text"]);
        assert!(second.get("entities").is_none());
        assert!(second.get("reply_markup").is_none());
        assert!(second.get("parse_mode").is_none());
        assert_eq!(second["link_preview_options"]["is_disabled"], true);
    }

    // Отказ повторной попытки без оформления не вызывает цикл и отправляет предупреждение без разметки.
    let (_, failed_requests) = run_single_sms_scenario(
        "MARKER_bank",
        "MARKER_Ваш код: 012345",
        vec![
            ServerBehavior::Respond {
                status: 400,
                body: r#"{"ok":false,"error_code":400,"description":"Bad Request: can't parse entities"}"#,
            },
            ServerBehavior::Respond {
                status: 400,
                body: r#"{"ok":false,"error_code":400,"description":"Bad Request: MESSAGE IS TOO LONG"}"#,
            },
            ServerBehavior::Respond {
                status: 200,
                body: r#"{"ok":true}"#,
            },
        ],
        |service| {
            let rejected = service.event("delivery");
            assert_eq!(rejected["result"], "rejected");
            assert_eq!(rejected["attempt"], 1);
            let warning = service.event("delivery");
            assert_eq!(warning["type"], "rejection_warning");
            assert_eq!(warning["result"], "ok");
        },
    );
    assert_eq!(failed_requests.len(), 3);
    let warning: Value = serde_json::from_str(&failed_requests[2].body).unwrap();
    assert_service_blockquote(&warning);
    assert!(warning["text"].as_str().unwrap().contains("отклонил SMS"));

    // Отказ повторной попытки по reply_markup не зацикливает fallback и классифицируется как channel_unavailable.
    let (_, no_loop_requests) = run_single_sms_scenario(
        "MARKER_bank",
        "MARKER_Ваш код: 012345",
        vec![
            ServerBehavior::Respond {
                status: 400,
                body: r#"{"ok":false,"error_code":400,"description":"Bad Request: BUTTON_COPY_TEXT_INVALID"}"#,
            },
            ServerBehavior::Respond {
                status: 400,
                body: r#"{"ok":false,"error_code":400,"description":"Bad Request: reply_markup is invalid"}"#,
            },
            ServerBehavior::Respond {
                status: 200,
                body: r#"{"ok":true}"#,
            },
        ],
        |service| {
            let err = service.event("delivery");
            assert_eq!(err["result"], "error");
            assert_eq!(err["error"], "channel_unavailable");
            assert_eq!(err["attempt"], 1);
            let ok = service.event("delivery");
            assert_eq!(ok["result"], "ok");
            assert_eq!(ok["attempt"], 2);
            assert_eq!(service.event("recovery")["type"], "delivery_summary");
        },
    );
    assert_eq!(no_loop_requests.len(), 4);
    let fallback_plain: Value = serde_json::from_str(&no_loop_requests[1].body).unwrap();
    let retry_with_markup: Value = serde_json::from_str(&no_loop_requests[2].body).unwrap();
    assert!(fallback_plain.get("entities").is_none());
    assert!(fallback_plain.get("reply_markup").is_none());
    assert_eq!(recover_utf16_entities(&retry_with_markup), ["012345"]);
    assert_copy_buttons(&retry_with_markup, &["012345"]);
}

#[test]
fn does_not_strip_markup_on_rate_limit_server_error_unknown_400_or_lost_response() {
    for (first, expected_error) in [
        (
            ServerBehavior::Respond {
                status: 429,
                body: r#"{"ok":false,"error_code":429,"parameters":{"retry_after":1}}"#,
            },
            "rate_limited",
        ),
        (
            ServerBehavior::Respond {
                status: 502,
                body: "Bad Gateway",
            },
            "channel_unavailable",
        ),
        (
            ServerBehavior::Respond {
                status: 400,
                body: r#"{"ok":false,"error_code":400,"description":"Bad Request: chat not found"}"#,
            },
            "channel_unavailable",
        ),
        (ServerBehavior::DropAfterRequest, "response_lost"),
        (ServerBehavior::HangAfterRequest, "response_lost"),
    ] {
        let (_, requests) = run_single_sms_scenario(
            "MARKER_bank",
            "MARKER_Ваш код: 004281",
            vec![
                first,
                ServerBehavior::Respond {
                    status: 200,
                    body: r#"{"ok":true}"#,
                },
            ],
            |service| {
                let err = service.next_event_within("delivery", Duration::from_secs(15));
                assert_eq!(err["result"], "error");
                assert_eq!(err["error"], expected_error);
                assert_eq!(err["attempt"], 1);
                let ok = service.next_event_within("delivery", Duration::from_secs(15));
                assert_eq!(ok["result"], "ok");
                assert_eq!(ok["attempt"], 2);
                let summary = service.next_event_within("recovery", Duration::from_secs(5));
                assert_eq!(summary["type"], "delivery_summary");
            },
        );
        // Две попытки SMS + сводка восстановления; повторная попытка SMS сохраняет оформление.
        assert_eq!(requests.len(), 3, "error={expected_error}");
        let req1: Value = serde_json::from_str(&requests[0].body).unwrap();
        let req2: Value = serde_json::from_str(&requests[1].body).unwrap();
        let req3: Value = serde_json::from_str(&requests[2].body).unwrap();
        assert_eq!(recover_utf16_entities(&req1), ["004281"]);
        assert_eq!(recover_utf16_entities(&req2), ["004281"]);
        assert_copy_buttons(&req2, &["004281"]);
        assert_service_blockquote(&req3);
    }
}

#[test]
fn multipart_sms_updates_single_message_and_recomputes_markup_and_buttons() {
    let tls = tls_fixture("api.telegram.org");
    let (tg_port, tg_stop, tg_handle) = spawn_scripted_telegram(
        tls.server_config,
        vec![
            ServerBehavior::Respond {
                status: 200,
                body: r#"{"ok":true,"result":{"message_id":777}}"#,
            },
            ServerBehavior::Respond {
                status: 200,
                body: r#"{"ok":true,"result":{"message_id":777}}"#,
            },
            ServerBehavior::Respond {
                status: 200,
                body: r#"{"ok":true,"result":{"message_id":778}}"#,
            },
            ServerBehavior::Respond {
                status: 200,
                body: r#"{"ok":true,"result":{"message_id":778}}"#,
            },
        ],
    );
    let (proxy_port, proxy_stop, proxy_handle) = spawn_socks5_proxy(ProxyMode::Forward {
        target_port: tg_port,
        expected_auth: None,
        reject_auth: false,
    });
    let (listener, dir) = workspace(proxy_port, &tls.ca_pem, "Europe/Moscow");
    let service = Service::start(dir.path());
    modem(
        &listener,
        "session",
        "<response><SesInfo>MARKER_session</SesInfo><TokInfo>MARKER_token</TokInfo></response>",
    );
    let empty = page(&[]);
    modem(
        &listener,
        "count",
        "<response><LocalInbox>0</LocalInbox></response>",
    );
    modem(&listener, "50", &empty);
    modem(&listener, "status", "<response/>");
    assert_eq!(service.event("sync")["records"], 0);

    let part1 = format!("{} Ваш код", "а".repeat(59));
    assert_eq!(part1.chars().count(), 67);
    let part2 = format!("{part1}: 004281 🚀\nВторая строка https://example.invalid/info");
    let make = |index: u32, text: &str| {
        format!(
            "<Message><Index>{index}</Index><Phone>MARKER_shop</Phone><Smstat>0</Smstat><Content>{text}</Content><Date>2026-03-01 12:00:00</Date><SmsType>2</SmsType></Message>"
        )
    };

    // Опрос 1: пришла 1-я часть составной SMS без кода.
    modem(&listener, "1", &page(&[make(401, &part1)]));
    modem(
        &listener,
        "count",
        "<response><LocalInbox>1</LocalInbox></response>",
    );
    modem(&listener, "50", &page(&[make(401, &part1)]));
    modem(&listener, "status", "<response/>");
    assert_eq!(service.event("sync")["new"], 1);
    let d1 = service.event("delivery");
    assert_eq!(d1["type"], "sms");
    assert_eq!(d1["result"], "ok");

    // Опрос 2 (в течение 5 с окна): без ReadCount=1 сразу полный снимок с кодом.
    modem(
        &listener,
        "count",
        "<response><LocalInbox>1</LocalInbox></response>",
    );
    modem(&listener, "50", &page(&[make(401, &part2)]));
    modem(&listener, "status", "<response/>");
    assert_eq!(service.event("sync")["new"], 1);
    let d2 = service.event("delivery");
    assert_eq!(d2["type"], "sms_edit");
    assert_eq!(d2["result"], "ok");

    // Обратный случай: код на границе сегмента исчезает при доклейке -> явное снятие inline_keyboard.
    let drop_part1 = "Ваш код: 1234";
    let drop_part2 = "Ваш код: 1234567890123456789";
    modem(
        &listener,
        "count",
        "<response><LocalInbox>2</LocalInbox></response>",
    );
    modem(
        &listener,
        "50",
        &page(&[make(402, drop_part1), make(401, &part2)]),
    );
    modem(&listener, "status", "<response/>");
    assert_eq!(service.event("sync")["new"], 1);
    assert_eq!(service.event("delivery")["type"], "sms");

    modem(
        &listener,
        "count",
        "<response><LocalInbox>2</LocalInbox></response>",
    );
    modem(
        &listener,
        "50",
        &page(&[make(402, drop_part2), make(401, &part2)]),
    );
    modem(&listener, "status", "<response/>");
    assert_eq!(service.event("sync")["new"], 1);
    assert_eq!(service.event("delivery")["type"], "sms_edit");

    service.stop();
    proxy_stop.store(true, Ordering::Release);
    tg_stop.store(true, Ordering::Release);
    let routes = proxy_handle.join().unwrap();
    let requests = tg_handle.join().unwrap();
    assert_eq!(routes.len(), 4);
    assert_eq!(requests.len(), 4);
    assert_eq!(
        requests[0].request_line,
        format!("POST /bot{TEST_TOKEN}/sendMessage HTTP/1.1")
    );
    assert_eq!(
        requests[1].request_line,
        format!("POST /bot{TEST_TOKEN}/editMessageText HTTP/1.1")
    );
    assert_eq!(
        requests[2].request_line,
        format!("POST /bot{TEST_TOKEN}/sendMessage HTTP/1.1")
    );
    assert_eq!(
        requests[3].request_line,
        format!("POST /bot{TEST_TOKEN}/editMessageText HTTP/1.1")
    );
    let p1: Value = serde_json::from_str(&requests[0].body).unwrap();
    let p2: Value = serde_json::from_str(&requests[1].body).unwrap();
    assert!(p1.get("reply_markup").is_none());
    assert!(recover_utf16_entities(&p1).is_empty());
    assert_eq!(p2["message_id"], 777);
    assert_eq!(p2["chat_id"], TEST_CHAT_ID);
    assert!(p2["text"].as_str().unwrap().starts_with(&part2));
    assert_eq!(p2["link_preview_options"]["is_disabled"], true);
    assert!(p2.get("parse_mode").is_none());
    assert_eq!(recover_utf16_entities(&p2), ["004281"]);
    assert_eq!(recover_entities_by_type(&p2, "bold"), ["MARKER_shop"]);
    assert_eq!(
        recover_entities_by_type(&p2, "italic"),
        ["SIM 0012, 01.03 12:00"]
    );
    assert_copy_buttons(&p2, &["004281"]);

    let p3: Value = serde_json::from_str(&requests[2].body).unwrap();
    let p4: Value = serde_json::from_str(&requests[3].body).unwrap();
    assert_copy_buttons(&p3, &["1234"]);
    assert_eq!(p4["message_id"], 778);
    assert!(recover_utf16_entities(&p4).is_empty());
    assert_eq!(p4["reply_markup"]["inline_keyboard"], serde_json::json!([]));
}

#[test]
fn multipart_edit_markup_fallback_and_deleted_target_do_not_duplicate_or_block() {
    let tls = tls_fixture("api.telegram.org");
    let (tg_port, tg_stop, tg_handle) = spawn_scripted_telegram(
        tls.server_config,
        vec![
            // Первая SMS (index=501): sendMessage -> id=801.
            ServerBehavior::Respond {
                status: 200,
                body: r#"{"ok":true,"result":{"message_id":801}}"#,
            },
            // Рост #1 (index=501): editMessageText получает ошибку разметки -> fallback.
            ServerBehavior::Respond {
                status: 400,
                body: r#"{"ok":false,"error_code":400,"description":"Bad Request: BUTTON_COPY_TEXT_INVALID"}"#,
            },
            ServerBehavior::Respond {
                status: 200,
                body: r#"{"ok":true,"result":{"message_id":801}}"#,
            },
            // Рост #2 (index=501): сообщение удалено пользователем -> skipped без sendMessage.
            ServerBehavior::Respond {
                status: 400,
                body: r#"{"ok":false,"error_code":400,"description":"Bad Request: message to edit not found"}"#,
            },
            // Следующая SMS (index=502): доставляется штатно.
            ServerBehavior::Respond {
                status: 200,
                body: r#"{"ok":true,"result":{"message_id":802}}"#,
            },
        ],
    );
    let (proxy_port, proxy_stop, proxy_handle) = spawn_socks5_proxy(ProxyMode::Forward {
        target_port: tg_port,
        expected_auth: None,
        reject_auth: false,
    });
    let (listener, dir) = workspace(proxy_port, &tls.ca_pem, "Europe/Moscow");
    let service = Service::start(dir.path());
    modem(
        &listener,
        "session",
        "<response><SesInfo>MARKER_session</SesInfo><TokInfo>MARKER_token</TokInfo></response>",
    );
    modem(
        &listener,
        "count",
        "<response><LocalInbox>0</LocalInbox></response>",
    );
    modem(&listener, "50", &page(&[]));
    modem(&listener, "status", "<response/>");
    assert_eq!(service.event("sync")["records"], 0);

    let make = |index: u32, text: &str, sms_type: u32| {
        format!(
            "<Message><Index>{index}</Index><Phone>MARKER_bank</Phone><Smstat>0</Smstat><Content>{text}</Content><Date>2026-03-01 12:00:00</Date><SmsType>{sms_type}</SmsType></Message>"
        )
    };
    let v1 = "Начало длинного сообщения";
    let v2 = "Начало длинного сообщения. Код: 012345";
    let v3 = "Начало длинного сообщения. Код: 012345. Хвост";

    modem(&listener, "1", &page(&[make(501, v1, 2)]));
    modem(
        &listener,
        "count",
        "<response><LocalInbox>1</LocalInbox></response>",
    );
    modem(&listener, "50", &page(&[make(501, v1, 2)]));
    modem(&listener, "status", "<response/>");
    assert_eq!(service.event("sync")["new"], 1);
    assert_eq!(service.event("delivery")["type"], "sms");

    modem(
        &listener,
        "count",
        "<response><LocalInbox>1</LocalInbox></response>",
    );
    modem(&listener, "50", &page(&[make(501, v2, 2)]));
    modem(&listener, "status", "<response/>");
    assert_eq!(service.event("sync")["new"], 1);
    let edit_ok = service.event("delivery");
    assert_eq!(edit_ok["type"], "sms_edit");
    assert_eq!(edit_ok["result"], "ok");

    modem(
        &listener,
        "count",
        "<response><LocalInbox>1</LocalInbox></response>",
    );
    modem(&listener, "50", &page(&[make(501, v3, 2)]));
    modem(&listener, "status", "<response/>");
    assert_eq!(service.event("sync")["new"], 1);
    let edit_skipped = service.event("delivery");
    assert_eq!(edit_skipped["type"], "sms_edit");
    assert_eq!(edit_skipped["result"], "skipped");
    assert_eq!(edit_skipped["reason"], "edit_target_unavailable");
    assert_eq!(edit_skipped["queue_depth"], 0);

    modem(
        &listener,
        "count",
        "<response><LocalInbox>2</LocalInbox></response>",
    );
    modem(
        &listener,
        "50",
        &page(&[make(502, "следующая", 1), make(501, v3, 2)]),
    );
    modem(&listener, "status", "<response/>");
    assert_eq!(service.event("sync")["new"], 1);
    let next_sms = service.event("delivery");
    assert_eq!(next_sms["type"], "sms");
    assert_eq!(next_sms["result"], "ok");
    assert_eq!(next_sms["queue_depth"], 0);

    service.stop();
    proxy_stop.store(true, Ordering::Release);
    tg_stop.store(true, Ordering::Release);
    proxy_handle.join().unwrap();
    let requests = tg_handle.join().unwrap();
    assert_eq!(requests.len(), 5);
    assert!(requests[0].request_line.contains("/sendMessage "));
    assert!(requests[1].request_line.contains("/editMessageText "));
    assert!(requests[2].request_line.contains("/editMessageText "));
    assert!(requests[3].request_line.contains("/editMessageText "));
    assert!(requests[4].request_line.contains("/sendMessage "));
    let fallback: Value = serde_json::from_str(&requests[2].body).unwrap();
    assert_eq!(fallback["message_id"], 801);
    assert!(fallback.get("entities").is_none());
    assert!(fallback.get("reply_markup").is_none());
    let next_body: Value = serde_json::from_str(&requests[4].body).unwrap();
    assert!(
        next_body["text"]
            .as_str()
            .unwrap()
            .starts_with("следующая\n\n")
    );
}

#[test]
fn multipart_edit_response_lost_then_not_modified_recovers_without_fallback() {
    let tls = tls_fixture("api.telegram.org");
    let (tg_port, tg_stop, tg_handle) = spawn_scripted_telegram(
        tls.server_config,
        vec![
            ServerBehavior::Respond {
                status: 200,
                body: r#"{"ok":true,"result":{"message_id":901}}"#,
            },
            ServerBehavior::DropAfterRequest,
            ServerBehavior::Respond {
                status: 400,
                body: r#"{"ok":false,"error_code":400,"description":"Bad Request: message is not modified: specified new message content and reply markup are exactly the same as a current content and reply markup of the message"}"#,
            },
            ServerBehavior::Respond {
                status: 200,
                body: r#"{"ok":true}"#,
            },
        ],
    );
    let (proxy_port, proxy_stop, proxy_handle) = spawn_socks5_proxy(ProxyMode::Forward {
        target_port: tg_port,
        expected_auth: None,
        reject_auth: false,
    });
    let (listener, dir) = workspace(proxy_port, &tls.ca_pem, "Europe/Moscow");
    let service = Service::start(dir.path());
    modem(
        &listener,
        "session",
        "<response><SesInfo>MARKER_session</SesInfo><TokInfo>MARKER_token</TokInfo></response>",
    );
    modem(
        &listener,
        "count",
        "<response><LocalInbox>0</LocalInbox></response>",
    );
    modem(&listener, "50", &page(&[]));
    modem(&listener, "status", "<response/>");
    assert_eq!(service.event("sync")["records"], 0);

    let make = |text: &str| {
        format!(
            "<Message><Index>601</Index><Phone>MARKER_bank</Phone><Smstat>0</Smstat><Content>{text}</Content><Date>2026-03-01 12:00:00</Date><SmsType>2</SmsType></Message>"
        )
    };
    let v1 = "Начало составного сообщения";
    let v2 = "Начало составного сообщения. Код: 004281";

    modem(&listener, "1", &page(&[make(v1)]));
    modem(
        &listener,
        "count",
        "<response><LocalInbox>1</LocalInbox></response>",
    );
    modem(&listener, "50", &page(&[make(v1)]));
    modem(&listener, "status", "<response/>");
    assert_eq!(service.event("sync")["new"], 1);
    assert_eq!(service.event("delivery")["type"], "sms");

    modem(
        &listener,
        "count",
        "<response><LocalInbox>1</LocalInbox></response>",
    );
    modem(&listener, "50", &page(&[make(v2)]));
    modem(&listener, "status", "<response/>");
    assert_eq!(service.event("sync")["new"], 1);

    let edit_err = service.next_event_within("delivery", Duration::from_secs(5));
    assert_eq!(edit_err["type"], "sms_edit");
    assert_eq!(edit_err["result"], "error");
    assert_eq!(edit_err["error"], "response_lost");
    assert_eq!(edit_err["attempt"], 1);

    let edit_ok = service.next_event_within("delivery", Duration::from_secs(5));
    assert_eq!(edit_ok["type"], "sms_edit");
    assert_eq!(edit_ok["result"], "ok");
    assert_eq!(edit_ok["attempt"], 2);
    assert_eq!(edit_ok["queue_depth"], 0);

    let recovery = service.next_event_within("recovery", Duration::from_secs(5));
    assert_eq!(recovery["type"], "delivery_summary");

    service.stop();
    proxy_stop.store(true, Ordering::Release);
    tg_stop.store(true, Ordering::Release);
    proxy_handle.join().unwrap();
    let requests = tg_handle.join().unwrap();
    assert_eq!(requests.len(), 4);
    assert!(requests[0].request_line.contains("/sendMessage "));
    assert!(requests[1].request_line.contains("/editMessageText "));
    assert!(requests[2].request_line.contains("/editMessageText "));
    assert!(requests[3].request_line.contains("/sendMessage "));
    let edit1: Value = serde_json::from_str(&requests[1].body).unwrap();
    let edit2: Value = serde_json::from_str(&requests[2].body).unwrap();
    assert_eq!(edit1["message_id"], 901);
    assert_eq!(edit2["message_id"], 901);
    assert_eq!(recover_utf16_entities(&edit1), ["004281"]);
    assert_eq!(recover_utf16_entities(&edit2), ["004281"]);
    assert_copy_buttons(&edit2, &["004281"]);
    let summary: Value = serde_json::from_str(&requests[3].body).unwrap();
    assert_service_blockquote(&summary);
}
