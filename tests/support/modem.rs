use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    thread,
};

pub struct Request {
    pub line: String,
    pub headers: String,
    pub body: String,
}

pub fn simulate<T>(responses: &[&str], run: impl FnOnce(&str) -> T) -> (T, Vec<Request>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    thread::scope(|scope| {
        let server = scope.spawn(|| {
            let mut stalled = Vec::new();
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
                if xml == "STALL" {
                    stalled.push(stream);
                    continue;
                }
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
