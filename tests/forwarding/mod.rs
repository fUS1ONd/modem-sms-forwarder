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
        assert!(text.contains("MARKER_a") && text.contains("0012") && text.contains("МСК"));
        bodies.push(text.split_once("\n\nMARKER_").unwrap().1.to_owned());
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
                .ends_with(&format!("\n\nMARKER_{body}"))
        );
    }
    for (req, prefix) in requests[1..9].iter().zip(expected) {
        let body: Value = serde_json::from_str(&req.body).unwrap();
        assert_eq!(body["chat_id"], TEST_CHAT_ID);
        let text = body["text"].as_str().unwrap();
        assert!(text.starts_with(prefix) && text.ends_with("Asia/Tokyo"));
        assert!(!text.contains("MARKER"));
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
        assert!(text.contains(expected) && text.contains("UTC") && !text.contains("MARKER"));
    }
}
