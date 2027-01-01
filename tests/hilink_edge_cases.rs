use modem_sms_forwarder::hilink::check_with;
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    thread,
    time::Duration,
};

const OK_SESSION: &str =
    "<response><SesInfo>SessionID=MARK_cookie</SesInfo><TokInfo>MARK_tok0</TokInfo></response>";
const OK_COUNTS: &str = "<response><LocalInbox>0</LocalInbox></response>";
const OK_EMPTY: &str = "<response><Count>0</Count><Messages/></response>";
const OK_STATUS: &str =
    "<response><SimStatus>1</SimStatus><ServiceStatus>2</ServiceStatus></response>";

struct RawResponse {
    header: Option<(&'static str, &'static str)>,
    body: &'static str,
}

impl RawResponse {
    fn xml(body: &'static str) -> Self {
        Self { header: None, body }
    }

    fn with_header(mut self, name: &'static str, value: &'static str) -> Self {
        self.header = Some((name, value));
        self
    }
}

fn serve<T>(
    responses: Vec<RawResponse>,
    run: impl FnOnce(&str) -> T,
) -> (T, Vec<Vec<(String, String)>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    thread::scope(|scope| {
        let server = scope.spawn(move || {
            let mut recorded = Vec::new();
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut reader = BufReader::new(&stream);
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 {
                    break;
                }
                let mut headers = Vec::new();
                let mut length = 0usize;
                for header in reader.by_ref().lines() {
                    let header = header.unwrap();
                    if header.is_empty() {
                        break;
                    }
                    let (k, v) = header.split_once(':').unwrap();
                    if k.eq_ignore_ascii_case("content-length") {
                        length = v.trim().parse().unwrap();
                    }
                    headers.push((k.to_ascii_lowercase(), v.trim().to_owned()));
                }
                let mut body = vec![0u8; length];
                reader.read_exact(&mut body).unwrap();
                let idx = recorded.len();
                recorded.push(headers);
                let resp = &responses[idx];
                let mut head = format!(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n",
                    resp.body.len()
                );
                if let Some((k, v)) = resp.header {
                    head.push_str(&format!("{k}: {v}\r\n"));
                }
                head.push_str("\r\n");
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(resp.body.as_bytes());
            }
            recorded
        });
        let res = run(&format!("http://{addr}"));
        let _ = TcpStream::connect(addr);
        (res, server.join().unwrap())
    })
}

#[test]
fn empty_token_before_hash_must_not_send_empty_header() {
    // Заголовок __RequestVerificationToken без непустого значения до '#' не должен
    // затирать активный токен пустой строкой и отправлять пустой токен в следующем запросе.
    for bad_header in ["#MARK_trailing", "   #MARK_trailing", "", "   "] {
        let (result, reqs) = serve(
            vec![
                RawResponse::xml(OK_SESSION),
                RawResponse::xml(OK_COUNTS),
                RawResponse::xml(OK_EMPTY).with_header("__RequestVerificationToken", bad_header),
                RawResponse::xml(OK_EMPTY),
                RawResponse::xml(OK_STATUS),
            ],
            |url| check_with(url, Duration::from_secs(1), Duration::from_secs(2), |_| {}),
        );
        assert!(result.is_ok());
        let sent = reqs[3]
            .iter()
            .find(|(k, _)| k == "__requestverificationtoken")
            .map(|(_, v)| v.as_str())
            .unwrap_or_default();
        assert_eq!(
            sent, "MARK_tok0",
            "заголовок {bad_header:?} затёр активный токен: в следующем POST отправлен пустой __RequestVerificationToken"
        );
    }
}
