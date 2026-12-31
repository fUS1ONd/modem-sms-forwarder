use modem_sms_forwarder::hilink::check_with;
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    process::Command,
    thread,
    time::Duration,
};

const SESSION: &str =
    "<response><SesInfo>SessionID=MARK_cookie</SesInfo><TokInfo>MARK_first</TokInfo></response>";
const COUNTS: &str = "<response><LocalInbox>0</LocalInbox><LocalUnread>0</LocalUnread><LocalMax>100</LocalMax><SimInbox>2</SimInbox><SimUnread>1</SimUnread><SimMax>20</SimMax></response>";
const EMPTY: &str = "<response><Count>0</Count><Messages/></response>";
const STATUS: &str = "<response><SimStatus>1</SimStatus><ServiceStatus>2</ServiceStatus><ConnectionStatus>901</ConnectionStatus></response>";

struct Request {
    line: String,
    headers: String,
    body: String,
}

fn simulate<T>(responses: &[&str], run: impl FnOnce(&str) -> T) -> (T, Vec<Request>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    thread::scope(|scope| {
        let server = scope.spawn(|| {
            let mut requests = Vec::new();
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut reader = BufReader::new(&stream);
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 {
                    break;
                }
                let mut headers = String::new();
                let mut length = 0;
                for header in reader.by_ref().lines() {
                    let header = header.unwrap();
                    if header.is_empty() {
                        break;
                    }
                    let (key, value) = header.split_once(':').unwrap();
                    if key.eq_ignore_ascii_case("content-length") {
                        length = value.trim().parse().unwrap();
                    }
                    headers.push_str(&format!("{}: {}\n", key.to_ascii_lowercase(), value.trim()));
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                let xml = responses[requests.len()];
                requests.push(Request {
                    line: line.trim().to_owned(),
                    headers,
                    body: String::from_utf8(body).unwrap(),
                });
                let (status, xml) = xml.split_once('\n').unwrap_or(("200 OK", xml));
                let size = xml.len();
                let index = requests.len();
                write!(
                    stream,
                    "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {size}\r\n\
                     __RequestVerificationToken: MARK_next{index}#MARK_unused\r\n\r\n{xml}"
                )
                .unwrap();
            }
            requests
        });
        let result = run(&format!("http://{addr}"));
        drop(TcpStream::connect(addr).unwrap());
        (result, server.join().unwrap())
    })
}

fn cli(url: &str) -> (bool, String) {
    let dir = tempfile::tempdir().unwrap();
    let config = include_str!("../config.example.toml").replace("http://modem.invalid", url);
    fs::write(dir.path().join("config.toml"), config).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_modem-sms-forwarder"));
    cmd.current_dir(dir.path()).env_clear();
    for var in [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
    ] {
        cmd.env(var, "http://127.0.0.1:1");
    }
    let out = cmd
        .args(["check-modem", "--config", "config.toml"])
        .output()
        .unwrap();
    let text = String::from_utf8([out.stdout, out.stderr].concat()).unwrap();
    for marker in ["MARK_", "0012", "127.0.0.1", "<response>", url] {
        assert!(!text.contains(marker));
    }
    (out.status.success(), text)
}

#[test]
fn empty_inbox_direct_without_secrets_or_mutations() {
    let ((ok, text), req) = simulate(&[SESSION, COUNTS, EMPTY, EMPTY, STATUS], |url| {
        cli(&format!("{url}/"))
    });
    assert!(ok, "{text}");
    assert!(text.contains(
        "local_inbox=0 local_unread=0 local_max=100 sim_inbox=2 sim_unread=1 sim_max=20"
    ));
    assert!(text.contains("latest=0 page=0 sim_status=1 service_status=2 duration_ms="));
    assert_eq!(
        req.iter().map(|r| r.line.as_str()).collect::<Vec<_>>(),
        [
            "GET /api/webserver/SesTokInfo HTTP/1.1",
            "GET /api/sms/sms-count HTTP/1.1",
            "POST /api/sms/sms-list HTTP/1.1",
            "POST /api/sms/sms-list HTTP/1.1",
            "GET /api/monitoring/status HTTP/1.1",
        ]
    );
    for (r, token) in req[1..]
        .iter()
        .zip(["MARK_first", "MARK_first", "MARK_next3", "MARK_next4"])
    {
        assert!(r.headers.contains("cookie: SessionID=MARK_cookie\n"));
        assert!(
            r.headers
                .contains(&format!("__requestverificationtoken: {token}\n"))
        );
    }
    for (r, count) in req[2..4].iter().zip([1, 50]) {
        let doc = roxmltree::Document::parse(&r.body).unwrap();
        let root = doc.root_element();
        assert!(root.has_tag_name("request"));
        for (name, value) in [
            ("PageIndex", 1),
            ("ReadCount", count),
            ("BoxType", 1),
            ("SortType", 0),
            ("Ascending", 0),
            ("UnreadPreferred", 0),
        ] {
            assert_eq!(
                root.children()
                    .find(|n| n.has_tag_name(name))
                    .unwrap()
                    .text()
                    .unwrap(),
                value.to_string()
            );
        }
    }
}

#[test]
fn populated_pages_and_optional_fields() {
    let message =
        "<Message><Index>1</Index><Phone>MARK_sender</Phone><Content>MARK_text</Content></Message>";
    let page = |n| {
        format!(
            "<response><Count>{n}</Count><Messages>{}</Messages></response>",
            message.repeat(n)
        )
    };
    for status in [
        "404 Not Found\nMARK_raw",
        "501 Not Implemented\nMARK_raw",
        "<response><SimStatus/><ServiceStatus>MARK_private</ServiceStatus></response>",
        "<error><code>100002</code></error>",
    ] {
        let ((ok, text), _) = simulate(
            &[
                SESSION,
                "<response><LocalInbox>50</LocalInbox></response>",
                &page(1),
                &page(50),
                status,
            ],
            cli,
        );
        assert!(ok, "{text}");
        assert!(text.contains("local_inbox=50 local_unread=unknown local_max=unknown sim_inbox=unknown sim_unread=unknown sim_max=unknown latest=1 page=50 sim_status=unknown service_status=unknown"));
    }
}

#[test]
fn invalid_responses_never_mean_empty() {
    for xml in [
        "<response>MARK_raw",
        "<error><code>MARK_error</code></error>",
        "<response/>",
        "<response><Count>1</Count><Messages/></response>",
        "<response><Count>0</Count><Messages><Message/></Messages></response>",
    ] {
        let ((ok, text), requests) = simulate(&[SESSION, COUNTS, xml, EMPTY, STATUS], cli);
        assert!(!ok && text.contains("modem=error reason=") && !text.contains("page="));
        assert_eq!(requests.len(), 3);
    }
}

#[test]
fn refreshes_expired_session_and_limits_retries() {
    let second = "<response><SesInfo>SessionID=MARK_new</SesInfo><TokInfo>MARK_newtoken</TokInfo></response>";
    let expired = "<error><code>125002</code></error>";
    let invalid = "403 Forbidden\n<error><code>125003</code></error>";
    for last in [EMPTY, expired] {
        let mut delays = Vec::new();
        let (result, req) = simulate(
            &[
                SESSION, COUNTS, expired, second, invalid, second, last, EMPTY, STATUS,
            ],
            |url| {
                check_with(
                    url,
                    Duration::from_secs(1),
                    Duration::from_secs(2),
                    |delay| delays.push(delay),
                )
            },
        );
        assert_eq!(delays, [Duration::from_secs(1), Duration::from_secs(1)]);
        assert_eq!(req.len(), if last == EMPTY { 9 } else { 7 });
        for i in [3, 5] {
            assert_eq!(req[i].line, "GET /api/webserver/SesTokInfo HTTP/1.1");
            assert_eq!(req[i + 1].body, req[2].body);
            assert!(req[i + 1].headers.contains("cookie: SessionID=MARK_new\n"));
            assert!(
                req[i + 1]
                    .headers
                    .contains("__requestverificationtoken: MARK_newtoken\n")
            );
        }
        if last == EMPTY {
            assert!(result.is_ok());
        } else {
            assert_eq!(result.unwrap_err(), "session");
        }
    }
}

#[test]
fn stalled_modem_times_out() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    assert_eq!(
        check_with(
            &url,
            Duration::from_millis(100),
            Duration::from_millis(150),
            |_| panic!()
        )
        .unwrap_err(),
        "timeout"
    );
}

#[test]
fn http_failure_overrides_valid_xml() {
    let failed = format!("500 Error\n{EMPTY}");
    let ((ok, text), requests) = simulate(&[SESSION, COUNTS, &failed, EMPTY, STATUS], cli);
    assert!(!ok && text.contains("reason=http"));
    assert_eq!(requests.len(), 3);
}

#[test]
fn unsupported_sms_count_is_a_modem_error() {
    let ((ok, text), _) = simulate(
        &[
            SESSION,
            "<error><code>100002</code></error>",
            EMPTY,
            EMPTY,
            STATUS,
        ],
        cli,
    );
    assert!(!ok && text.contains("reason=hilink "));
}

#[test]
fn matching_message_count_cannot_exceed_requested_limit() {
    let two = "<response><Count>2</Count><Messages><Message/><Message/></Messages></response>";
    let ((ok, text), _) = simulate(&[SESSION, COUNTS, two, EMPTY, STATUS], cli);
    assert!(!ok && text.contains("reason=invalid_response "));
}
