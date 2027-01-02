use std::{
    collections::HashMap,
    io::{self, BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use roxmltree::Document;
use serde::Serialize;

const TOKEN_HEADER: &str = "__RequestVerificationToken";
const MAX_BODY_BYTES: usize = 64 * 1024;
const LOCAL_MAX: u32 = 500;
const SIM_MAX: u32 = 50;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct VirtualSms {
    pub index: u32,
    pub sender: String,
    pub date: String,
    pub content: String,
    pub unread: bool,
}

#[derive(Debug, Default, Clone, Serialize, PartialEq, Eq)]
pub struct RequestCounters {
    pub ses_tok_info: u64,
    pub status: u64,
    pub sms_count: u64,
    pub sms_list: u64,
}

pub struct HilinkInbox {
    messages: Vec<VirtualSms>,
    next_index: u32,
    sessions: HashMap<String, String>,
    session_seq: u64,
    token_seq: u64,
    counters: RequestCounters,
}

impl Default for HilinkInbox {
    fn default() -> Self {
        Self {
            messages: Vec::new(),
            next_index: 1,
            sessions: HashMap::new(),
            session_seq: 0,
            token_seq: 0,
            counters: RequestCounters::default(),
        }
    }
}

impl HilinkInbox {
    pub fn inject(&mut self, sender: String, content: String, date: String) -> VirtualSms {
        let index = self.next_index;
        self.next_index = self.next_index.checked_add(1).expect("SMS index overflow");
        let sms = VirtualSms {
            index,
            sender,
            date,
            content,
            unread: true,
        };
        self.messages.push(sms.clone());
        sms
    }

    pub fn reset(&mut self) -> usize {
        // Сохраняем возрастающий next_index, чтобы новая SMS после сброса
        // не совпала по идентичности с ранее увиденными записями сервиса.
        let cleared = self.messages.len();
        self.messages.clear();
        cleared
    }

    pub fn counts(&self) -> (usize, usize, u32) {
        let total = self.messages.len();
        let unread = self.messages.iter().filter(|sms| sms.unread).count();
        (total, unread, self.next_index)
    }

    pub fn counters(&self) -> RequestCounters {
        self.counters.clone()
    }

    fn issue_session(&mut self) -> (String, String) {
        self.session_seq += 1;
        self.token_seq += 1;
        let cookie = format!("SessionID=stand_session_{}", self.session_seq);
        let token = format!("stand_token_{}", self.token_seq);
        self.sessions.insert(cookie.clone(), token.clone());
        (cookie, token)
    }

    fn check_and_rotate(
        &mut self,
        cookie: Option<&str>,
        token: Option<&str>,
        rotate: bool,
    ) -> Option<String> {
        let cookie = cookie?.trim();
        let token = token?.trim();
        let expected = self.sessions.get_mut(cookie)?;
        if expected != token {
            return None;
        }
        if rotate {
            self.token_seq += 1;
            let next = format!("stand_token_{}", self.token_seq);
            *expected = next.clone();
            Some(next)
        } else {
            Some(expected.clone())
        }
    }

    fn list_page(&self, page_index: usize, read_count: usize) -> Vec<&VirtualSms> {
        if page_index == 0 || read_count == 0 {
            return Vec::new();
        }
        let start = (page_index - 1).saturating_mul(read_count);
        self.messages
            .iter()
            .rev()
            .skip(start)
            .take(read_count)
            .collect()
    }
}

pub fn xml_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            // По XML 1.0 голый CR нормализуется парсером в LF; числовая ссылка сохраняет байты.
            '\r' => out.push_str("&#xD;"),
            '\t'
            | '\n'
            | '\u{20}'..='\u{D7FF}'
            | '\u{E000}'..='\u{FFFD}'
            | '\u{10000}'..='\u{10FFFF}' => {
                out.push(ch);
            }
            // Остальные управляющие символы запрещены в XML 1.0 и ломают разбор всего sms-list.
            _ => {}
        }
    }
    out
}

pub struct HilinkServer {
    port: u16,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl HilinkServer {
    pub fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for HilinkServer {
    fn drop(&mut self) {
        self.stop();
    }
}

pub fn spawn_hilink(inbox: Arc<Mutex<HilinkInbox>>) -> io::Result<HilinkServer> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    listener.set_nonblocking(true)?;
    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop);

    let handle = thread::spawn(move || {
        while !stop_flag.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((stream, _)) => {
                    if stop_flag.load(Ordering::Acquire) {
                        break;
                    }
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                    let _ = handle_connection(stream, &inbox);
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    Ok(HilinkServer {
        port,
        stop,
        handle: Some(handle),
    })
}

struct ParsedRequest {
    method: String,
    path: String,
    cookie: Option<String>,
    token: Option<String>,
    body: String,
}

fn read_request(stream: &TcpStream) -> io::Result<ParsedRequest> {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "empty"));
    }
    let mut parts = line.split_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing method"))?
        .to_owned();
    let target = parts
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing target"))?;
    let path = target.split('?').next().unwrap_or(target).to_owned();

    let mut content_length = 0usize;
    let mut cookie = None;
    let mut token = None;
    loop {
        let mut header = String::new();
        reader.read_line(&mut header)?;
        if header == "\r\n" || header == "\n" || header.is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':') {
            let value = value.trim();
            if name.eq_ignore_ascii_case("content-length") {
                content_length = value.parse().unwrap_or(0);
            } else if name.eq_ignore_ascii_case("cookie") {
                cookie = Some(value.to_owned());
            } else if name.eq_ignore_ascii_case(TOKEN_HEADER) {
                token = Some(value.to_owned());
            }
        }
    }
    if content_length > MAX_BODY_BYTES {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "body too large"));
    }
    let mut body = vec![0u8; content_length];
    reader.read_exact(&mut body)?;
    let body = String::from_utf8(body)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid utf8"))?;
    Ok(ParsedRequest {
        method,
        path,
        cookie,
        token,
        body,
    })
}

fn write_xml(
    stream: &mut TcpStream,
    status: &str,
    xml: &str,
    rotated_token: Option<&str>,
) -> io::Result<()> {
    let mut headers = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/xml; charset=UTF-8\r\nContent-Length: {}\r\nConnection: close\r\n",
        xml.len()
    );
    if let Some(token) = rotated_token {
        headers.push_str(&format!("{TOKEN_HEADER}: {token}#stand\r\n"));
    }
    headers.push_str("\r\n");
    stream.write_all(headers.as_bytes())?;
    stream.write_all(xml.as_bytes())?;
    stream.flush()
}

fn session_error() -> &'static str {
    "<?xml version=\"1.0\" encoding=\"UTF-8\"?><error><code>125003</code><message/></error>"
}

fn parse_list_request(xml: &str) -> Option<(usize, usize, u32)> {
    let doc = Document::parse(xml).ok()?;
    let root = doc.root_element();
    if !root.has_tag_name("request") {
        return None;
    }
    let num = |tag: &str| {
        root.children()
            .find(|n| n.has_tag_name(tag))
            .and_then(|n| n.text())
            .and_then(|s| s.trim().parse::<u32>().ok())
    };
    let page_index = num("PageIndex")? as usize;
    let read_count = num("ReadCount")? as usize;
    let box_type = num("BoxType")?;
    Some((page_index, read_count, box_type))
}

fn handle_connection(mut stream: TcpStream, inbox: &Arc<Mutex<HilinkInbox>>) -> io::Result<()> {
    let req = read_request(&stream)?;
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/api/webserver/SesTokInfo") => {
            let (cookie, token) = {
                let mut state = inbox.lock().unwrap_or_else(|e| e.into_inner());
                state.counters.ses_tok_info += 1;
                state.issue_session()
            };
            let xml = format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?><response><SesInfo>{}</SesInfo><TokInfo>{}</TokInfo></response>",
                xml_escape(&cookie),
                xml_escape(&token)
            );
            write_xml(&mut stream, "200 OK", &xml, None)
        }
        ("GET", "/api/monitoring/status") => {
            let authorized = {
                let mut state = inbox.lock().unwrap_or_else(|e| e.into_inner());
                state.counters.status += 1;
                state
                    .check_and_rotate(req.cookie.as_deref(), req.token.as_deref(), false)
                    .is_some()
            };
            if !authorized {
                return write_xml(&mut stream, "200 OK", session_error(), None);
            }
            let xml = "<?xml version=\"1.0\" encoding=\"UTF-8\"?><response><SimStatus>1</SimStatus><ServiceStatus>2</ServiceStatus></response>";
            write_xml(&mut stream, "200 OK", xml, None)
        }
        ("GET", "/api/sms/sms-count") => {
            let counts = {
                let mut state = inbox.lock().unwrap_or_else(|e| e.into_inner());
                state.counters.sms_count += 1;
                if state
                    .check_and_rotate(req.cookie.as_deref(), req.token.as_deref(), false)
                    .is_none()
                {
                    None
                } else {
                    Some(state.counts())
                }
            };
            let Some((total, unread, _)) = counts else {
                return write_xml(&mut stream, "200 OK", session_error(), None);
            };
            let xml = format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?><response><LocalUnread>{unread}</LocalUnread><LocalInbox>{total}</LocalInbox><LocalOutbox>0</LocalOutbox><LocalDraft>0</LocalDraft><LocalDeleted>0</LocalDeleted><SimUnread>0</SimUnread><SimInbox>0</SimInbox><SimOutbox>0</SimOutbox><SimDraft>0</SimDraft><NewMsg>0</NewMsg><LocalMax>{LOCAL_MAX}</LocalMax><SimMax>{SIM_MAX}</SimMax></response>"
            );
            write_xml(&mut stream, "200 OK", &xml, None)
        }
        ("POST", "/api/sms/sms-list") => {
            let Some((page_index, read_count, box_type)) = parse_list_request(&req.body) else {
                return write_xml(
                    &mut stream,
                    "200 OK",
                    "<?xml version=\"1.0\" encoding=\"UTF-8\"?><error><code>100005</code><message/></error>",
                    None,
                );
            };
            if box_type != 1 || page_index == 0 || read_count == 0 {
                return write_xml(
                    &mut stream,
                    "200 OK",
                    "<?xml version=\"1.0\" encoding=\"UTF-8\"?><error><code>100005</code><message/></error>",
                    None,
                );
            }
            let result = {
                let mut state = inbox.lock().unwrap_or_else(|e| e.into_inner());
                state.counters.sms_list += 1;
                let Some(next_token) =
                    state.check_and_rotate(req.cookie.as_deref(), req.token.as_deref(), true)
                else {
                    return write_xml(&mut stream, "200 OK", session_error(), None);
                };
                let rows = state.list_page(page_index, read_count);
                let mut items = String::new();
                for sms in &rows {
                    let stat = u8::from(!sms.unread);
                    items.push_str(&format!(
                        "<Message><Smstat>{stat}</Smstat><Index>{}</Index><Phone>{}</Phone><Content>{}</Content><Date>{}</Date><Sca></Sca><Priority>0</Priority><SmsType>1</SmsType></Message>",
                        sms.index,
                        xml_escape(&sms.sender),
                        xml_escape(&sms.content),
                        xml_escape(&sms.date),
                    ));
                }
                let xml = format!(
                    "<?xml version=\"1.0\" encoding=\"UTF-8\"?><response><Count>{}</Count><Messages>{items}</Messages></response>",
                    rows.len()
                );
                (xml, next_token)
            };
            write_xml(&mut stream, "200 OK", &result.0, Some(&result.1))
        }
        _ => write_xml(
            &mut stream,
            "404 Not Found",
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><error><code>100002</code><message/></error>",
            None,
        ),
    }
}
