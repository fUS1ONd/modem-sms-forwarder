#![forbid(unsafe_code)]

#[path = "../examples/hilink_stand/mod.rs"]
mod hilink_stand;

use std::{
    ffi::OsString,
    fs,
    io::{Cursor, Read, Write},
    net::TcpStream,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use hilink_stand::{
    cli::run_with_stdin,
    hilink::{HilinkInbox, spawn_hilink},
    socks5::{Socks5Observation, spawn_socks5},
    stand::{StandMode, StartOptions},
    telegram::{TELEGRAM_HOST, TelegramBox, generate_tls_fixture, redact_bot_path, spawn_telegram},
};
use roxmltree::Document;
use rustls::{
    ClientConfig, ClientConnection, RootCertStore, StreamOwned,
    pki_types::{ServerName, pem::PemObject},
};

fn args(items: &[&str]) -> Vec<OsString> {
    items.iter().map(OsString::from).collect()
}

fn temp_state_dir(prefix: &str) -> PathBuf {
    tempfile::Builder::new()
        .prefix(prefix)
        .tempdir()
        .unwrap()
        .keep()
}

fn http_raw(port: u16, raw_request: &str) -> String {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream.write_all(raw_request.as_bytes()).unwrap();
    stream.flush().unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    response
}

fn split_http_response(raw: &str) -> (&str, &str) {
    raw.split_once("\r\n\r\n")
        .expect("HTTP response must contain header/body separator")
}

fn extract_tag(xml: &str, tag: &str) -> String {
    let doc = Document::parse(xml).unwrap();
    doc.descendants()
        .find(|n| n.has_tag_name(tag))
        .and_then(|n| n.text())
        .unwrap_or_default()
        .to_owned()
}

fn extract_header(headers: &str, name: &str) -> Option<String> {
    headers.lines().skip(1).find_map(|line| {
        let (k, v) = line.split_once(':')?;
        k.eq_ignore_ascii_case(name).then(|| v.trim().to_owned())
    })
}

fn tls_raw_request(port: u16, ca_pem: &str, raw_request: &str) -> String {
    let mut roots = RootCertStore::empty();
    let mut pem_reader = Cursor::new(ca_pem.as_bytes());
    let certs = rustls::pki_types::CertificateDer::pem_reader_iter(&mut pem_reader)
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    for cert in certs {
        roots.add(cert).unwrap();
    }
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let server_name = ServerName::try_from(TELEGRAM_HOST).unwrap();
    let conn = ClientConnection::new(Arc::new(config), server_name).unwrap();
    let tcp = TcpStream::connect(("127.0.0.1", port)).unwrap();
    tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut tls = StreamOwned::new(conn, tcp);
    tls.write_all(raw_request.as_bytes()).unwrap();
    tls.flush().unwrap();
    let mut response = String::new();
    let _ = tls.read_to_string(&mut response);
    response
}

// ============================================================================
// Красные catching-тесты (реальные тихие дефекты)
// ============================================================================

#[test]
fn hilink_sms_list_stays_valid_xml_when_content_has_xml10_control_chars() {
    let inbox = Arc::new(Mutex::new(HilinkInbox::default()));
    inbox.lock().unwrap().inject(
        "ExampleBank".into(),
        "Код:\x07 123456\x00\x0B\x0C\x1F".into(),
        "2026-06-15T10:00:00Z".into(),
    );
    let mut server = spawn_hilink(Arc::clone(&inbox)).unwrap();
    let port: u16 = server
        .base_url()
        .rsplit(':')
        .next()
        .unwrap()
        .parse()
        .unwrap();

    let ses_resp = http_raw(
        port,
        "GET /api/webserver/SesTokInfo HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
    );
    let (_, ses_body) = split_http_response(&ses_resp);
    let cookie = extract_tag(ses_body, "SesInfo");
    let token = extract_tag(ses_body, "TokInfo");

    let list_body =
        "<request><PageIndex>1</PageIndex><ReadCount>50</ReadCount><BoxType>1</BoxType></request>";
    let list_req = format!(
        "POST /api/sms/sms-list HTTP/1.1\r\nHost: 127.0.0.1\r\nCookie: {cookie}\r\n__RequestVerificationToken: {token}\r\nContent-Length: {}\r\n\r\n{list_body}",
        list_body.len()
    );
    let list_resp = http_raw(port, &list_req);
    let (_, list_xml) = split_http_response(&list_resp);
    server.stop();

    Document::parse(list_xml)
        .expect("sms-list produced invalid XML 1.0 that wedges modem-sms-forwarder");
}

#[test]
fn telegram_redact_bot_path_never_leaks_token_on_malformed_or_absolute_targets() {
    let secret = "123456789:SUPER_SECRET_BOT_TOKEN";
    let targets = [
        format!("/bot{secret}/sendMessage"),
        format!("/bot{secret}/sendMessage?chat_id=1"),
        format!("/bot{secret}"),
        format!("/bot{secret}?chat_id=1"),
        format!("https://api.telegram.org/bot{secret}/sendMessage"),
        format!("/BOT{secret}/sendMessage"),
    ];
    for target in targets {
        let redacted = redact_bot_path(&target);
        assert!(
            !redacted.contains("SUPER_SECRET_BOT_TOKEN"),
            "redact_bot_path leaked bot token for target {target:?}: got {redacted:?}"
        );
    }
}

#[test]
fn telegram_mock_does_not_silently_accept_chunked_request_as_empty_body() {
    let tls = generate_tls_fixture(TELEGRAM_HOST).unwrap();
    let outbox = Arc::new(TelegramBox::default());
    let mut server = spawn_telegram(tls.server_config, Arc::clone(&outbox)).unwrap();

    let json_body = r#"{"chat_id":42,"text":"hello chunked"}"#;
    let chunked_req = format!(
        "POST /bot100:secret/sendMessage HTTP/1.1\r\nHost: api.telegram.org\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{json_body}\r\n0\r\n\r\n",
        json_body.len()
    );
    let resp = tls_raw_request(server.port(), &tls.ca_pem, &chunked_req);
    let msgs = outbox.snapshot();
    server.stop();

    if resp.starts_with("HTTP/1.1 200") {
        assert_eq!(msgs.len(), 1);
        assert_eq!(
            msgs[0].text.as_deref(),
            Some("hello chunked"),
            "telegram mock returned 200 OK on chunked request while silently dropping the body"
        );
    }
}

#[test]
fn telegram_mock_does_not_silently_accept_invalid_content_length_as_empty_200() {
    let tls = generate_tls_fixture(TELEGRAM_HOST).unwrap();
    let outbox = Arc::new(TelegramBox::default());
    let mut server = spawn_telegram(tls.server_config, Arc::clone(&outbox)).unwrap();

    let bad_req = "POST /bot100:secret/sendMessage HTTP/1.1\r\nHost: api.telegram.org\r\nContent-Length: invalid\r\n\r\n{\"chat_id\":42,\"text\":\"lost\"}";
    let resp = tls_raw_request(server.port(), &tls.ca_pem, bad_req);
    server.stop();

    assert!(
        !resp.starts_with("HTTP/1.1 200"),
        "telegram mock returned 200 OK on invalid Content-Length, silently losing the payload: {resp}"
    );
}

#[test]
fn cli_stop_must_not_delete_unrelated_directory_without_stand_artifacts() {
    let unrelated_dir = temp_state_dir("msf-unrelated-");
    let user_file = unrelated_dir.join("important-user-file.txt");
    fs::write(&user_file, "do not delete me").unwrap();

    let mut empty = Cursor::new(b"" as &[u8]);
    let _ = run_with_stdin(
        &args(&["stop", "--state-dir", unrelated_dir.to_str().unwrap()]),
        &mut empty,
    );

    let still_exists = user_file.is_file();
    let _ = fs::remove_dir_all(&unrelated_dir);
    assert!(
        still_exists,
        "hilink_stand stop wiped an unrelated directory that did not belong to a stand"
    );
}

// ============================================================================
// Минимальные тесты, убивающие выживших мутантов M1..M7
// ============================================================================

#[test]
fn hilink_token_validation_and_rotation_rejects_wrong_and_stale_tokens() {
    let inbox = Arc::new(Mutex::new(HilinkInbox::default()));
    let mut server = spawn_hilink(Arc::clone(&inbox)).unwrap();
    let port: u16 = server
        .base_url()
        .rsplit(':')
        .next()
        .unwrap()
        .parse()
        .unwrap();

    let ses_resp = http_raw(
        port,
        "GET /api/webserver/SesTokInfo HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
    );
    let (_, ses_body) = split_http_response(&ses_resp);
    let cookie = extract_tag(ses_body, "SesInfo");
    let token1 = extract_tag(ses_body, "TokInfo");

    // Убивает M1: неверный токен должен отклоняться кодом 125003.
    let bad_tok_req = format!(
        "GET /api/sms/sms-count HTTP/1.1\r\nHost: 127.0.0.1\r\nCookie: {cookie}\r\n__RequestVerificationToken: wrong_token\r\n\r\n"
    );
    assert!(
        split_http_response(&http_raw(port, &bad_tok_req))
            .1
            .contains("<code>125003</code>")
    );

    // Убивает M2: POST sms-list ротирует токен, повторный запрос со старым токеном даёт 125003.
    let list_body =
        "<request><PageIndex>1</PageIndex><ReadCount>50</ReadCount><BoxType>1</BoxType></request>";
    let list_req = format!(
        "POST /api/sms/sms-list HTTP/1.1\r\nHost: 127.0.0.1\r\nCookie: {cookie}\r\n__RequestVerificationToken: {token1}\r\nContent-Length: {}\r\n\r\n{list_body}",
        list_body.len()
    );
    let resp1 = http_raw(port, &list_req);
    let (hdr1, _) = split_http_response(&resp1);
    let rotated = extract_header(hdr1, "__RequestVerificationToken")
        .expect("POST sms-list must return rotated token");
    assert_ne!(rotated.split('#').next().unwrap(), token1);
    assert!(
        split_http_response(&http_raw(port, &list_req))
            .1
            .contains("<code>125003</code>")
    );

    server.stop();
}

#[test]
fn hilink_sms_list_paginates_second_page_without_repeating_first() {
    let inbox = Arc::new(Mutex::new(HilinkInbox::default()));
    {
        let mut guard = inbox.lock().unwrap();
        guard.inject("S1".into(), "first".into(), "2026-06-15T10:00:01Z".into());
        guard.inject("S2".into(), "second".into(), "2026-06-15T10:00:02Z".into());
        guard.inject("S3".into(), "third".into(), "2026-06-15T10:00:03Z".into());
    }
    let mut server = spawn_hilink(Arc::clone(&inbox)).unwrap();
    let port: u16 = server
        .base_url()
        .rsplit(':')
        .next()
        .unwrap()
        .parse()
        .unwrap();

    let ses_resp = http_raw(
        port,
        "GET /api/webserver/SesTokInfo HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
    );
    let (_, ses_body) = split_http_response(&ses_resp);
    let cookie = extract_tag(ses_body, "SesInfo");
    let token = extract_tag(ses_body, "TokInfo");

    // Убивает M3: PageIndex=2 при ReadCount=2 должен вернуть 1 самую старую запись (Index=1).
    let list_body =
        "<request><PageIndex>2</PageIndex><ReadCount>2</ReadCount><BoxType>1</BoxType></request>";
    let list_req = format!(
        "POST /api/sms/sms-list HTTP/1.1\r\nHost: 127.0.0.1\r\nCookie: {cookie}\r\n__RequestVerificationToken: {token}\r\nContent-Length: {}\r\n\r\n{list_body}",
        list_body.len()
    );
    let resp = http_raw(port, &list_req);
    let (_, body) = split_http_response(&resp);
    server.stop();

    assert_eq!(extract_tag(body, "Count"), "1");
    assert_eq!(extract_tag(body, "Index"), "1");
    assert_eq!(extract_tag(body, "Content"), "first");
}

#[test]
fn socks5_rejects_disallowed_domain_port_and_ip_atyp() {
    let obs = Arc::new(Mutex::new(Vec::<Socks5Observation>::new()));
    let mut socks = spawn_socks5(TELEGRAM_HOST, 443, 1, Arc::clone(&obs)).unwrap();
    let port: u16 = socks
        .proxy_url()
        .rsplit(':')
        .next()
        .unwrap()
        .parse()
        .unwrap();

    // Убивает M4: посторонний домен, неверный порт и IPv4 должны отклоняться с кодом 0x02.
    let mut cases: Vec<Vec<u8>> = Vec::new();
    let td = b"api.telegram.org.";
    let mut req_td = vec![5, 1, 0, 3, td.len() as u8];
    req_td.extend_from_slice(td);
    req_td.extend_from_slice(&443u16.to_be_bytes());
    cases.push(req_td);

    let dom = b"api.telegram.org";
    let mut req_port = vec![5, 1, 0, 3, dom.len() as u8];
    req_port.extend_from_slice(dom);
    req_port.extend_from_slice(&80u16.to_be_bytes());
    cases.push(req_port);

    cases.push(vec![5, 1, 0, 1, 149, 154, 167, 220, 0x01, 0xbb]);

    for req in cases {
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        s.write_all(&[5, 1, 0]).unwrap();
        let mut auth = [0u8; 2];
        s.read_exact(&mut auth).unwrap();
        assert_eq!(auth, [5, 0]);
        s.write_all(&req).unwrap();
        let mut rep = [0u8; 10];
        s.read_exact(&mut rep).unwrap();
        assert_eq!(rep[1], 2);
    }

    let recorded = obs.lock().unwrap().clone();
    assert_eq!(recorded.len(), 3);
    assert!(recorded.iter().all(|o| !o.allowed));
    socks.stop();
}

#[test]
fn start_options_validate_rejects_zero_chat_id_zero_interval_and_long_socket_path() {
    let base = StartOptions {
        state_dir: PathBuf::from("/tmp/s"),
        binary_path: PathBuf::from(env!("CARGO_BIN_EXE_modem-sms-forwarder")),
        chat_id: 42,
        sim_suffix: "0012".into(),
        fast_interval_secs: 1,
        timezone: "Europe/Moscow".into(),
        log_level: "info".into(),
        mode: StandMode::Local,
    };
    assert!(base.validate().is_ok());

    // Убивает M5: chat_id == 0 должен отклоняться.
    let mut bad_chat = base.clone();
    bad_chat.chat_id = 0;
    assert!(bad_chat.validate().is_err());

    // Убивает M6: fast_interval_secs == 0 должен отклоняться.
    let mut bad_interval = base.clone();
    bad_interval.fast_interval_secs = 0;
    assert!(bad_interval.validate().is_err());

    // Убивает M7: слишком длинный путь до control.sock (>= 100 байт) должен отклоняться.
    let mut long_dir = base;
    long_dir.state_dir = PathBuf::from(format!("/tmp/{}", "a".repeat(95)));
    assert!(long_dir.validate().is_err());
}
