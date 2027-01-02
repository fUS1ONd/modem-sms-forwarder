use modem_sms_forwarder::{
    Secrets, Telegram,
    telegram::{DeliveryError, TEST_MESSAGE, send_test_with},
};
use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};
use rustls::{
    ServerConfig, ServerConnection, StreamOwned,
    pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer},
};
use serde_json::Value;
use std::{
    io::{self, BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};
use ureq::tls::Certificate;

const TEST_DOMAIN: &str = "telegram.test.invalid";
const TEST_TOKEN: &str = "987654321:MARKER_bot_secret_token";
const TEST_CHAT_ID: i64 = 777_888_999;
const TEST_USER: &str = "MARKER_proxy_user";
const TEST_PASS: &str = "MARKER_proxy_pass";

const ALL_MARKERS: &[&str] = &[
    TEST_TOKEN,
    "987654321",
    "777888999",
    TEST_USER,
    TEST_PASS,
    TEST_DOMAIN,
    "127.0.0.1",
    "MARKER_",
    "sendMessage",
    "Authorization",
    "description",
];

struct TlsFixture {
    ca_pem: String,
    ca_der: Vec<u8>,
    server_config: Arc<ServerConfig>,
}

fn tls_fixture(san: &str) -> TlsFixture {
    let ca_key = KeyPair::generate().unwrap();
    let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca_cert = ca_params.self_signed(&ca_key).unwrap();
    let ca_der = ca_cert.der().to_vec();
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
        ca_der,
        server_config: Arc::new(server_config),
    }
}

#[derive(Debug)]
struct CapturedRequest {
    request_line: String,
    headers: String,
    body: String,
}

#[derive(Debug)]
struct ProxyObservation {
    atyp: Option<u8>,
    domain: Option<String>,
    port: Option<u16>,
    auth_method: Option<u8>,
    auth_user: Option<String>,
    auth_pass: Option<String>,
}

enum ProxyMode {
    Forward {
        target_port: u16,
        expected_auth: Option<(&'static str, &'static str)>,
        reject_auth: bool,
    },
    DropAfterGreeting,
}

enum ServerBehavior {
    Respond { status: u16, body: &'static str },
    DropAfterRequest,
    HangAfterRequest,
}

fn read_http_request<S: Read>(stream: S) -> io::Result<(BufReader<S>, CapturedRequest)> {
    let mut reader = BufReader::new(stream);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line)? == 0 {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "empty"));
    }
    let mut headers = String::new();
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
        headers.push_str(&line);
    }
    let mut body = vec![0u8; content_length];
    reader.read_exact(&mut body)?;
    Ok((
        reader,
        CapturedRequest {
            request_line: request_line.trim().to_owned(),
            headers,
            body: String::from_utf8_lossy(&body).into_owned(),
        },
    ))
}

fn spawn_https_telegram(
    server_config: Arc<ServerConfig>,
    behavior: ServerBehavior,
) -> (
    u16,
    Arc<AtomicBool>,
    thread::JoinHandle<Vec<CapturedRequest>>,
) {
    spawn_telegram_with_gate(server_config, behavior, None)
}

fn spawn_telegram_with_gate(
    server_config: Arc<ServerConfig>,
    behavior: ServerBehavior,
    gate: Option<std::sync::mpsc::Receiver<()>>,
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
                    if captured.len() == 1
                        && let Some(gate) = &gate
                    {
                        gate.recv_timeout(Duration::from_secs(5)).unwrap();
                    }
                    match behavior {
                        ServerBehavior::Respond { status, body } => {
                            let reason = match status {
                                200 => "OK",
                                400 => "Bad Request",
                                401 => "Unauthorized",
                                403 => "Forbidden",
                                404 => "Not Found",
                                408 => "Request Timeout",
                                429 => "Too Many Requests",
                                500 => "Internal Server Error",
                                502 => "Bad Gateway",
                                _ => "Status",
                            };
                            let resp = format!(
                                "HTTP/1.1 {status} {reason}\r\n\
                                 Content-Type: application/json\r\n\
                                 X-Secret-Header: MARKER_resp_header\r\n\
                                 Content-Length: {}\r\n\
                                 Connection: close\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = reader.get_mut().write_all(resp.as_bytes());
                            let _ = reader.get_mut().flush();
                        }
                        ServerBehavior::DropAfterRequest => {
                            drop(reader);
                        }
                        ServerBehavior::HangAfterRequest => {
                            let _ = reader
                                .get_mut()
                                .sock
                                .set_read_timeout(Some(Duration::from_secs(2)));
                            thread::sleep(Duration::from_millis(600));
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

fn spawn_socks5_proxy(
    mode: ProxyMode,
) -> (
    u16,
    Arc<AtomicBool>,
    thread::JoinHandle<Vec<ProxyObservation>>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop);

    let handle = thread::spawn(move || {
        let mut observations = Vec::new();
        while !stop_flag.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((mut client, _)) => {
                    let _ = client.set_nonblocking(false);
                    let _ = client.set_read_timeout(Some(Duration::from_secs(2)));
                    let _ = client.set_write_timeout(Some(Duration::from_secs(2)));
                    let mut obs = ProxyObservation {
                        atyp: None,
                        domain: None,
                        port: None,
                        auth_method: None,
                        auth_user: None,
                        auth_pass: None,
                    };
                    let mut head = [0u8; 2];
                    if client.read_exact(&mut head).is_err() || head[0] != 5 {
                        observations.push(obs);
                        continue;
                    }
                    let mut methods = vec![0u8; head[1] as usize];
                    if client.read_exact(&mut methods).is_err() {
                        observations.push(obs);
                        continue;
                    }
                    match mode {
                        ProxyMode::DropAfterGreeting => {
                            observations.push(obs);
                            continue;
                        }
                        ProxyMode::Forward {
                            target_port,
                            expected_auth,
                            reject_auth,
                        } => {
                            if let Some((exp_user, exp_pass)) = expected_auth {
                                if !methods.contains(&2) {
                                    let _ = client.write_all(&[5, 0xff]);
                                    observations.push(obs);
                                    continue;
                                }
                                obs.auth_method = Some(2);
                                let _ = client.write_all(&[5, 2]);
                                let mut auth_hdr = [0u8; 2];
                                if client.read_exact(&mut auth_hdr).is_err() || auth_hdr[0] != 1 {
                                    observations.push(obs);
                                    continue;
                                }
                                let mut user = vec![0u8; auth_hdr[1] as usize];
                                if client.read_exact(&mut user).is_err() {
                                    observations.push(obs);
                                    continue;
                                }
                                let mut plen = [0u8; 1];
                                if client.read_exact(&mut plen).is_err() {
                                    observations.push(obs);
                                    continue;
                                }
                                let mut pass = vec![0u8; plen[0] as usize];
                                if client.read_exact(&mut pass).is_err() {
                                    observations.push(obs);
                                    continue;
                                }
                                let user_str = String::from_utf8_lossy(&user).into_owned();
                                let pass_str = String::from_utf8_lossy(&pass).into_owned();
                                obs.auth_user = Some(user_str.clone());
                                obs.auth_pass = Some(pass_str.clone());
                                if reject_auth || user_str != exp_user || pass_str != exp_pass {
                                    let _ = client.write_all(&[1, 1]);
                                    observations.push(obs);
                                    continue;
                                }
                                let _ = client.write_all(&[1, 0]);
                            } else {
                                obs.auth_method = Some(0);
                                let _ = client.write_all(&[5, 0]);
                            }

                            let mut req = [0u8; 4];
                            if client.read_exact(&mut req).is_err() || req[0] != 5 || req[1] != 1 {
                                observations.push(obs);
                                continue;
                            }
                            obs.atyp = Some(req[3]);
                            match req[3] {
                                3 => {
                                    let mut dlen = [0u8; 1];
                                    if client.read_exact(&mut dlen).is_err() {
                                        observations.push(obs);
                                        continue;
                                    }
                                    let mut dname = vec![0u8; dlen[0] as usize];
                                    if client.read_exact(&mut dname).is_err() {
                                        observations.push(obs);
                                        continue;
                                    }
                                    obs.domain = Some(String::from_utf8_lossy(&dname).into_owned());
                                }
                                1 => {
                                    let mut ip = [0u8; 4];
                                    let _ = client.read_exact(&mut ip);
                                }
                                4 => {
                                    let mut ip = [0u8; 16];
                                    let _ = client.read_exact(&mut ip);
                                }
                                _ => {
                                    observations.push(obs);
                                    continue;
                                }
                            }
                            let mut pbuf = [0u8; 2];
                            if client.read_exact(&mut pbuf).is_err() {
                                observations.push(obs);
                                continue;
                            }
                            obs.port = Some(u16::from_be_bytes(pbuf));
                            observations.push(obs);

                            let Ok(mut upstream) = TcpStream::connect(("127.0.0.1", target_port))
                            else {
                                let _ = client.write_all(&[5, 5, 0, 1, 0, 0, 0, 0, 0, 0]);
                                continue;
                            };
                            let _ = client.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]);
                            let _ = client.set_nodelay(true);
                            let _ = upstream.set_nodelay(true);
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
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
        observations
    });

    (port, stop, handle)
}

fn make_secrets(with_proxy_auth: bool) -> Secrets {
    let raw = if with_proxy_auth {
        format!(
            "TELEGRAM_BOT_TOKEN={TEST_TOKEN}\nSOCKS5_USERNAME={TEST_USER}\nSOCKS5_PASSWORD={TEST_PASS}\n"
        )
    } else {
        format!("TELEGRAM_BOT_TOKEN={TEST_TOKEN}\n")
    };
    Secrets::parse(&raw).unwrap()
}

fn assert_no_leaks(text: &str) {
    for marker in ALL_MARKERS {
        assert!(
            !text.contains(marker),
            "обнаружена утечка '{marker}' в: {text}"
        );
    }
}

#[test]
fn sends_neutral_test_message_via_socks5h_domain_with_auth() {
    let tls = tls_fixture(TEST_DOMAIN);
    let (tg_port, tg_stop, tg_handle) = spawn_https_telegram(
        tls.server_config,
        ServerBehavior::Respond {
            status: 200,
            body: r#"{"ok":true,"result":{"message_id":1}}"#,
        },
    );
    let (proxy_port, proxy_stop, proxy_handle) = spawn_socks5_proxy(ProxyMode::Forward {
        target_port: tg_port,
        expected_auth: Some((TEST_USER, TEST_PASS)),
        reject_auth: false,
    });

    let cfg = Telegram {
        chat_id: TEST_CHAT_ID,
        socks5_proxy: format!("socks5h://127.0.0.1:{proxy_port}"),
    };
    let secrets = make_secrets(true);
    let roots = vec![Certificate::from_der(&tls.ca_der).to_owned()];

    let result = send_test_with(
        &cfg,
        &secrets,
        &format!("https://{TEST_DOMAIN}:{tg_port}"),
        roots,
        Duration::from_secs(2),
        Duration::from_secs(3),
    );
    proxy_stop.store(true, Ordering::Release);
    tg_stop.store(true, Ordering::Release);
    let obs = proxy_handle.join().unwrap();
    let reqs = tg_handle.join().unwrap();

    assert_eq!(result, Ok(()));
    assert_eq!(obs.len(), 1);
    assert_eq!(obs[0].atyp, Some(3), "SOCKS5 обязан передавать ATYP=0x03");
    assert_eq!(obs[0].domain.as_deref(), Some(TEST_DOMAIN));
    assert_eq!(obs[0].port, Some(tg_port));
    assert_eq!(obs[0].auth_method, Some(2));
    assert_eq!(obs[0].auth_user.as_deref(), Some(TEST_USER));
    assert_eq!(obs[0].auth_pass.as_deref(), Some(TEST_PASS));

    assert_eq!(
        reqs.len(),
        1,
        "должен быть ровно один запрос (без getUpdates)"
    );
    assert_eq!(
        reqs[0].request_line,
        format!("POST /bot{TEST_TOKEN}/sendMessage HTTP/1.1")
    );
    assert!(
        reqs[0]
            .headers
            .to_ascii_lowercase()
            .contains("content-type: application/json")
    );
    let body: Value = serde_json::from_str(&reqs[0].body).unwrap();
    assert_eq!(body["chat_id"], TEST_CHAT_ID);
    assert_eq!(body["text"], TEST_MESSAGE);
    assert_eq!(body["link_preview_options"]["is_disabled"], true);
    assert!(body.get("parse_mode").is_none());
    assert!(body.get("reply_markup").is_none());
    let units: Vec<u16> = TEST_MESSAGE.encode_utf16().collect();
    let entities: Vec<(&str, String)> = body["entities"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            let offset = e["offset"].as_u64().unwrap() as usize;
            let length = e["length"].as_u64().unwrap() as usize;
            (
                e["type"].as_str().unwrap(),
                String::from_utf16(&units[offset..offset + length]).unwrap(),
            )
        })
        .collect();
    assert_eq!(
        entities,
        vec![
            ("blockquote", TEST_MESSAGE.to_owned()),
            ("bold", "Доставка настроена".to_owned()),
            ("italic", "modem-sms-forwarder".to_owned()),
        ]
    );
}

#[test]
fn rejects_proxy_drop_auth_failure_and_untrusted_tls_as_channel_unavailable() {
    let tls = tls_fixture(TEST_DOMAIN);
    let (tg_port, tg_stop, tg_handle) = spawn_https_telegram(
        Arc::clone(&tls.server_config),
        ServerBehavior::Respond {
            status: 200,
            body: r#"{"ok":true}"#,
        },
    );

    // 1. Обрыв прокси после приветствия.
    let (drop_port, drop_stop, drop_handle) = spawn_socks5_proxy(ProxyMode::DropAfterGreeting);
    let cfg = Telegram {
        chat_id: TEST_CHAT_ID,
        socks5_proxy: format!("socks5h://127.0.0.1:{drop_port}"),
    };
    let err = send_test_with(
        &cfg,
        &make_secrets(false),
        &format!("https://{TEST_DOMAIN}:{tg_port}"),
        vec![Certificate::from_der(&tls.ca_der).to_owned()],
        Duration::from_secs(2),
        Duration::from_secs(2),
    )
    .unwrap_err();
    drop_stop.store(true, Ordering::Release);
    let _ = drop_handle.join().unwrap();
    assert_eq!(err, DeliveryError::ChannelUnavailable);
    assert_no_leaks(&err.to_string());

    // 2. Отказ аутентификации RFC 1929.
    let (auth_port, auth_stop, auth_handle) = spawn_socks5_proxy(ProxyMode::Forward {
        target_port: tg_port,
        expected_auth: Some((TEST_USER, TEST_PASS)),
        reject_auth: true,
    });
    let cfg = Telegram {
        chat_id: TEST_CHAT_ID,
        socks5_proxy: format!("socks5h://127.0.0.1:{auth_port}"),
    };
    let err = send_test_with(
        &cfg,
        &make_secrets(true),
        &format!("https://{TEST_DOMAIN}:{tg_port}"),
        vec![Certificate::from_der(&tls.ca_der).to_owned()],
        Duration::from_secs(2),
        Duration::from_secs(2),
    )
    .unwrap_err();
    auth_stop.store(true, Ordering::Release);
    let _ = auth_handle.join().unwrap();
    assert_eq!(err, DeliveryError::ChannelUnavailable);
    assert_no_leaks(&err.to_string());

    // 3. Недоверенный сертификат (пустое хранилище корней) и несовпадение SAN.
    let wrong_san = tls_fixture("other.test.invalid");
    let (wrong_port, wrong_stop, wrong_handle) = spawn_https_telegram(
        wrong_san.server_config,
        ServerBehavior::Respond {
            status: 200,
            body: r#"{"ok":true}"#,
        },
    );
    for (target, roots) in [
        (tg_port, Vec::new()),
        (
            wrong_port,
            vec![Certificate::from_der(&wrong_san.ca_der).to_owned()],
        ),
    ] {
        let (ok_proxy_port, ok_proxy_stop, ok_proxy_handle) =
            spawn_socks5_proxy(ProxyMode::Forward {
                target_port: target,
                expected_auth: None,
                reject_auth: false,
            });
        let cfg = Telegram {
            chat_id: TEST_CHAT_ID,
            socks5_proxy: format!("socks5h://127.0.0.1:{ok_proxy_port}"),
        };
        let err = send_test_with(
            &cfg,
            &make_secrets(false),
            &format!("https://{TEST_DOMAIN}:{target}"),
            roots,
            Duration::from_secs(2),
            Duration::from_secs(2),
        )
        .unwrap_err();
        ok_proxy_stop.store(true, Ordering::Release);
        let obs = ok_proxy_handle.join().unwrap();
        assert_eq!(obs[0].atyp, Some(3));
        assert_eq!(obs[0].auth_method, Some(0));
        assert!(obs[0].auth_user.is_none());
        assert_eq!(err, DeliveryError::ChannelUnavailable);
        assert_no_leaks(&err.to_string());
    }
    wrong_stop.store(true, Ordering::Release);
    assert!(wrong_handle.join().unwrap().is_empty());

    // 4. Недоступный порт прокси не приводит к прямому подключению к Telegram.
    let closed_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let closed_port = closed_listener.local_addr().unwrap().port();
    drop(closed_listener);
    let cfg = Telegram {
        chat_id: TEST_CHAT_ID,
        socks5_proxy: format!("socks5h://127.0.0.1:{closed_port}"),
    };
    let err = send_test_with(
        &cfg,
        &make_secrets(false),
        &format!("https://127.0.0.1:{tg_port}"),
        vec![Certificate::from_der(&tls.ca_der).to_owned()],
        Duration::from_secs(1),
        Duration::from_secs(2),
    )
    .unwrap_err();
    assert_eq!(err, DeliveryError::ChannelUnavailable);

    // 5. Небезопасная схема API (http://) и socks5:// без remote DNS отклоняются до соединения.
    for (proxy_url, api_url) in [
        (
            format!("socks5h://127.0.0.1:{closed_port}"),
            format!("http://{TEST_DOMAIN}:{tg_port}"),
        ),
        (
            format!("socks5://127.0.0.1:{closed_port}"),
            format!("https://{TEST_DOMAIN}:{tg_port}"),
        ),
    ] {
        let cfg = Telegram {
            chat_id: TEST_CHAT_ID,
            socks5_proxy: proxy_url,
        };
        let err = send_test_with(
            &cfg,
            &make_secrets(false),
            &api_url,
            vec![Certificate::from_der(&tls.ca_der).to_owned()],
            Duration::from_secs(1),
            Duration::from_secs(2),
        )
        .unwrap_err();
        assert_eq!(err, DeliveryError::ChannelUnavailable);
    }

    tg_stop.store(true, Ordering::Release);
    assert!(
        tg_handle.join().unwrap().is_empty(),
        "Telegram не должен получать прямых запросов при сбое прокси или TLS"
    );
}

#[test]
fn does_not_follow_redirects_and_reports_channel_unavailable() {
    let tls = tls_fixture(TEST_DOMAIN);
    let (tg_port, tg_stop, tg_handle) = spawn_https_telegram(
        tls.server_config,
        ServerBehavior::Respond {
            status: 302,
            body: r#"{"ok":false,"description":"redirect"}"#,
        },
    );
    let (proxy_port, proxy_stop, proxy_handle) = spawn_socks5_proxy(ProxyMode::Forward {
        target_port: tg_port,
        expected_auth: None,
        reject_auth: false,
    });
    let cfg = Telegram {
        chat_id: TEST_CHAT_ID,
        socks5_proxy: format!("socks5h://127.0.0.1:{proxy_port}"),
    };
    let err = send_test_with(
        &cfg,
        &make_secrets(false),
        &format!("https://{TEST_DOMAIN}:{tg_port}"),
        vec![Certificate::from_der(&tls.ca_der).to_owned()],
        Duration::from_secs(2),
        Duration::from_secs(2),
    )
    .unwrap_err();
    proxy_stop.store(true, Ordering::Release);
    tg_stop.store(true, Ordering::Release);
    let _ = proxy_handle.join().unwrap();
    let reqs = tg_handle.join().unwrap();
    assert_eq!(reqs.len(), 1);
    assert_eq!(err, DeliveryError::ChannelUnavailable);
    assert_no_leaks(&err.to_string());
}

#[test]
fn classifies_telegram_http_and_post_send_errors() {
    let tls = tls_fixture(TEST_DOMAIN);
    let cases = [
        (
            ServerBehavior::Respond {
                status: 400,
                body: r#"{"ok":false,"error_code":400,"description":"Bad Request: MESSAGE IS TOO LONG"}"#,
            },
            DeliveryError::RequestRejected,
        ),
        (
            ServerBehavior::Respond {
                status: 400,
                body: r#"{"ok":false,"error_code":400,"description":"Bad Request: PEER_ID_INVALID"}"#,
            },
            DeliveryError::ChannelUnavailable,
        ),
        (
            ServerBehavior::Respond {
                status: 400,
                body: r#"{"ok":false,"error_code":400}"#,
            },
            DeliveryError::ResponseLost,
        ),
        (
            ServerBehavior::Respond {
                status: 400,
                body: r#"{"ok":false,"error_code":400,"description":"Bad Request: MARKER_message_text_invalid"}"#,
            },
            DeliveryError::RequestRejected,
        ),
        (
            ServerBehavior::Respond {
                status: 400,
                body: r#"{"ok":false,"error_code":400,"description":"Bad Request: chat not found MARKER_secret"}"#,
            },
            DeliveryError::ChannelUnavailable,
        ),
        (
            ServerBehavior::Respond {
                status: 400,
                body: r#"{"ok":false,"error_code":400,"description":"Forbidden: bot was blocked by the user"}"#,
            },
            DeliveryError::ChannelUnavailable,
        ),
        (
            ServerBehavior::Respond {
                status: 400,
                body: r#"{"ok":true}"#,
            },
            DeliveryError::ResponseLost,
        ),
        (
            ServerBehavior::Respond {
                status: 400,
                body: "MARKER_not_json",
            },
            DeliveryError::ResponseLost,
        ),
        (
            ServerBehavior::Respond {
                status: 401,
                body: r#"{"ok":false,"error_code":401,"description":"Unauthorized MARKER_tok"}"#,
            },
            DeliveryError::ChannelUnavailable,
        ),
        (
            ServerBehavior::Respond {
                status: 403,
                body: r#"{"ok":false,"error_code":403,"description":"Forbidden MARKER_blk"}"#,
            },
            DeliveryError::ChannelUnavailable,
        ),
        (
            ServerBehavior::Respond {
                status: 404,
                body: r#"{"ok":false,"error_code":404,"description":"Not Found MARKER_nf"}"#,
            },
            DeliveryError::ChannelUnavailable,
        ),
        (
            ServerBehavior::Respond {
                status: 502,
                body: "MARKER_bad_gateway",
            },
            DeliveryError::ChannelUnavailable,
        ),
        (
            ServerBehavior::Respond {
                status: 429,
                body: r#"{"ok":false,"error_code":429,"description":"Too Many Requests","parameters":{"retry_after":42}}"#,
            },
            DeliveryError::RateLimited {
                retry_after: Some(42),
            },
        ),
        (
            ServerBehavior::Respond {
                status: 429,
                body: r#"{"ok":false,"error_code":429}"#,
            },
            DeliveryError::RateLimited { retry_after: None },
        ),
        (
            ServerBehavior::Respond {
                status: 200,
                body: r#"{"ok":false,"error_code":400,"description":"Bad Request: message is too long"}"#,
            },
            DeliveryError::RequestRejected,
        ),
        (
            ServerBehavior::Respond {
                status: 200,
                body: r#"{"ok":true,"truncated"#,
            },
            DeliveryError::ResponseLost,
        ),
        (
            ServerBehavior::DropAfterRequest,
            DeliveryError::ResponseLost,
        ),
        (
            ServerBehavior::HangAfterRequest,
            DeliveryError::ResponseLost,
        ),
    ];

    for (behavior, expected) in cases {
        let (tg_port, tg_stop, tg_handle) =
            spawn_https_telegram(Arc::clone(&tls.server_config), behavior);
        let (proxy_port, proxy_stop, proxy_handle) = spawn_socks5_proxy(ProxyMode::Forward {
            target_port: tg_port,
            expected_auth: None,
            reject_auth: false,
        });
        let cfg = Telegram {
            chat_id: TEST_CHAT_ID,
            socks5_proxy: format!("socks5h://127.0.0.1:{proxy_port}"),
        };
        let err = send_test_with(
            &cfg,
            &make_secrets(false),
            &format!("https://{TEST_DOMAIN}:{tg_port}"),
            vec![Certificate::from_der(&tls.ca_der).to_owned()],
            Duration::from_secs(2),
            Duration::from_millis(300),
        )
        .unwrap_err();
        proxy_stop.store(true, Ordering::Release);
        tg_stop.store(true, Ordering::Release);
        let _ = proxy_handle.join().unwrap();
        let reqs = tg_handle.join().unwrap();
        assert_eq!(reqs.len(), 1);
        assert_eq!(err, expected);
        assert_no_leaks(&err.to_string());
        assert_no_leaks(&format!("{err:?}"));
    }
}

#[cfg(unix)]
#[path = "forwarding/mod.rs"]
mod forwarding;
