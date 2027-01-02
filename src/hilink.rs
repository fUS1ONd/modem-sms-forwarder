#![forbid(unsafe_code)]

use roxmltree::{Document, Node};
use std::time::Duration;
use ureq::Agent;

pub(crate) const PAGE_SIZE: usize = 50;
const TOKEN: &str = "__RequestVerificationToken";
const SESSION: &str = "/api/webserver/SesTokInfo";
const STATUS: &str = "/api/monitoring/status";
#[derive(Clone, Copy)]
pub(crate) enum Error {
    Timeout,
    Http,
    InvalidXml,
    InvalidResponse,
    Session,
    Hilink,
    Unsupported,
}

type Result<T> = std::result::Result<T, Error>;

impl Error {
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::Timeout => "timeout",
            Self::Http => "http",
            Self::InvalidXml => "invalid_xml",
            Self::InvalidResponse => "invalid_response",
            Self::Session => "session",
            Self::Hilink | Self::Unsupported => "hilink",
        }
    }
}

pub(crate) struct Client<'a> {
    agent: Agent,
    session_retry: Option<&'a mut dyn FnMut(Duration)>,
    retries_left: u8,
    base: &'a str,
    cookie: String,
    token: String,
}

#[derive(Default)]
pub(crate) struct Status {
    pub sim: Option<u32>,
    pub service: Option<u32>,
}

pub(crate) struct Counts {
    pub local: u32,
    pub local_unread: Option<u32>,
    pub local_max: Option<u32>,
    pub sim: Option<u32>,
    pub sim_unread: Option<u32>,
    pub sim_max: Option<u32>,
}

#[derive(Default)]
pub(crate) struct Scan {
    pub pages: usize,
    pub records: usize,
}

#[derive(PartialEq)]
pub(crate) struct Sms {
    pub index: u32,
    pub sender: String,
    pub date: String,
    pub content: String,
    pub unread: bool,
    pub sms_type: Option<u32>,
}

impl Sms {
    pub(crate) fn is_multipart(&self) -> bool {
        self.sms_type == Some(2)
    }
}

fn unique<'a, 'i>(root: Node<'a, 'i>, name: &str) -> Result<Option<Node<'a, 'i>>> {
    let mut matches = root.children().filter(|n| n.has_tag_name(name));
    let first = matches.next();
    if matches.next().is_some() {
        return Err(Error::InvalidResponse);
    }
    Ok(first)
}

fn field<'a>(root: Node<'a, '_>, name: &str) -> Result<&'a str> {
    let node = unique(root, name)?.ok_or(Error::InvalidResponse)?;
    if node.children().count() != 1 {
        return Err(Error::InvalidResponse);
    }
    node.text()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or(Error::InvalidResponse)
}

fn raw(node: Node<'_, '_>) -> Result<String> {
    if node.children().any(|n| n.is_element()) {
        return Err(Error::InvalidResponse);
    }
    Ok(node
        .children()
        .filter(Node::is_text)
        .filter_map(|n| n.text())
        .collect())
}

fn parse_sms(node: Node<'_, '_>) -> Result<Sms> {
    let required = |key| raw(unique(node, key)?.ok_or(Error::InvalidResponse)?);
    let sender = required("Phone")?;
    if sender.trim().is_empty() {
        return Err(Error::InvalidResponse);
    }
    Ok(Sms {
        index: number(node, "Index")?,
        sender,
        date: unique(node, "Date")?
            .map(raw)
            .transpose()?
            .unwrap_or_default(),
        content: required("Content")?,
        unread: number(node, "Smstat")? == 0,
        sms_type: unique(node, "SmsType")?
            .map(raw)
            .transpose()?
            .and_then(|s| s.trim().parse().ok()),
    })
}

fn parse_page<T>(
    root: Node<'_, '_>,
    limit: u32,
    parse: impl Fn(Node<'_, '_>) -> Result<T>,
) -> Result<Vec<T>> {
    let count = number(root, "Count")?;
    let messages = unique(root, "Messages")?.ok_or(Error::InvalidResponse)?;
    if count > limit
        || messages.children().filter(Node::is_element).count() != count as usize
        || messages
            .children()
            .any(|node| node.is_text() && !node.text().unwrap_or_default().trim().is_empty())
    {
        return Err(Error::InvalidResponse);
    }
    messages
        .children()
        .filter(Node::is_element)
        .map(|node| {
            if !node.has_tag_name("Message") {
                return Err(Error::InvalidResponse);
            }
            parse(node)
        })
        .collect()
}

fn number(root: Node<'_, '_>, name: &str) -> Result<u32> {
    field(root, name)?
        .parse()
        .map_err(|_| Error::InvalidResponse)
}

fn optional(value: Option<u32>) -> String {
    value.map_or_else(|| "unknown".into(), |n| n.to_string())
}

impl<'a> Client<'a> {
    pub(crate) fn new(
        base: &'a str,
        connect: Duration,
        request: Duration,
        session_retry: Option<&'a mut dyn FnMut(Duration)>,
    ) -> Self {
        let agent = Agent::config_builder()
            .proxy(None)
            .http_status_as_error(false)
            .max_redirects(0)
            .timeout_connect(Some(connect))
            .timeout_global(Some(request))
            .tls_config(crate::tls::system_tls_config())
            .build()
            .new_agent();
        Self {
            agent,
            retries_left: if session_retry.is_some() { 2 } else { 0 },
            session_retry,
            base: base.trim_end_matches('/'),
            cookie: String::new(),
            token: String::new(),
        }
    }

    fn begin_read(&mut self) -> Result<()> {
        if self.cookie.is_empty() {
            self.session()?;
        }
        Ok(())
    }

    pub(crate) fn latest(&mut self) -> Result<Option<Sms>> {
        self.begin_read()?;
        Ok(self.list(1, 1, parse_sms)?.pop())
    }

    pub(crate) fn counts(&mut self) -> Result<Counts> {
        self.begin_read()?;
        self.request("/api/sms/sms-count", None, |root| {
            Ok(Counts {
                local: number(root, "LocalInbox")?,
                local_unread: number(root, "LocalUnread").ok(),
                local_max: number(root, "LocalMax").ok(),
                sim: number(root, "SimInbox").ok(),
                sim_unread: number(root, "SimUnread").ok(),
                sim_max: number(root, "SimMax").ok(),
            })
        })
    }

    pub(crate) fn status(&mut self) -> Result<Status> {
        self.request(STATUS, None, |root| {
            Ok(Status {
                sim: number(root, "SimStatus").ok(),
                service: number(root, "ServiceStatus").ok(),
            })
        })
        .or_else(|error| match error {
            Error::Unsupported => Ok(Status::default()),
            _ => Err(error),
        })
    }

    pub(crate) fn snapshot(
        &mut self,
        total: u32,
        scan: &mut Scan,
        boundary: Option<crate::sms::Identity>,
    ) -> Result<Vec<Sms>> {
        let mut rows = Vec::new();
        let mut indices = std::collections::HashSet::new();
        loop {
            let page = self.list(scan.pages + 1, PAGE_SIZE as u32, parse_sms)?;
            scan.pages += 1;
            scan.records += page.len();
            if page.len() != PAGE_SIZE.min(total as usize - rows.len())
                || page.iter().any(|sms| !indices.insert(sms.index))
            {
                return Err(Error::InvalidResponse);
            }
            let end = page.len() < PAGE_SIZE
                || boundary.is_some_and(|id| page.iter().any(|sms| sms.identity() == id));
            rows.extend(page);
            if end {
                break;
            }
        }
        // Сдвиг может сохранить и общий счётчик, и уникальность индексов.
        if scan.pages > 1 {
            for i in 0..scan.pages {
                let check = self.list(i + 1, PAGE_SIZE as u32, parse_sms)?;
                if check != rows[i * PAGE_SIZE..rows.len().min((i + 1) * PAGE_SIZE)] {
                    return Err(Error::InvalidResponse);
                }
            }
        }
        Ok(rows)
    }

    fn request<T>(
        &mut self,
        path: &str,
        body: Option<&str>,
        parse: impl Fn(Node<'_, '_>) -> Result<T>,
    ) -> Result<T> {
        loop {
            match self.once(path, body, &parse) {
                Err(Error::Session)
                    if self.retries_left > 0
                        && let Some(sleep) = &mut self.session_retry =>
                {
                    self.retries_left -= 1;
                    sleep(Duration::from_secs(1));
                    if path != SESSION {
                        self.session()?;
                    }
                }
                Err(Error::Session) => {
                    self.cookie.clear();
                    self.token.clear();
                    return Err(Error::Session);
                }
                result => return result,
            }
        }
    }

    fn once<T>(
        &mut self,
        path: &str,
        body: Option<&str>,
        parse: impl Fn(Node<'_, '_>) -> Result<T>,
    ) -> Result<T> {
        let url = format!("{}{path}", self.base);
        let mut response = match body {
            Some(xml) => self
                .agent
                .post(&url)
                .header("Cookie", &self.cookie)
                .header(TOKEN, &self.token)
                .header("Content-Type", "text/xml; charset=UTF-8")
                .send(xml),
            None if path == SESSION => self.agent.get(&url).call(),
            None => self
                .agent
                .get(&url)
                .header("Cookie", &self.cookie)
                .header(TOKEN, &self.token)
                .call(),
        }
        .map_err(http_error)?;
        let status = response.status();
        if path == STATUS && matches!(status.as_u16(), 404 | 501) {
            return Err(Error::Unsupported);
        }
        // Только POST меняет токен сессии. После # прошивка передаёт служебный хвост.
        if body.is_some()
            && let Some(token) = response.headers().get(TOKEN).and_then(|h| h.to_str().ok())
            && let Some(prefix) = token
                .split('#')
                .next()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        {
            self.token = prefix.to_owned();
        }
        let bytes = response
            .body_mut()
            .with_config()
            .limit(2 * 1024 * 1024)
            .read_to_vec()
            .map_err(http_error)?;
        let malformed = if status.is_success() {
            Error::InvalidXml
        } else {
            Error::Http
        };
        let xml = std::str::from_utf8(&bytes).map_err(|_| malformed)?;
        let doc = Document::parse(xml).map_err(|_| malformed)?;
        let root = doc.root_element();
        if root.has_tag_name("error") {
            return Err(match field(root, "code")? {
                // При отказе токена или сессии нужно заново получить оба значения.
                "125002" | "125003" => Error::Session,
                // Прошивка может не поддерживать мониторинг, но SMS API обязателен.
                "100002" if path == STATUS => Error::Unsupported,
                _ => Error::Hilink,
            });
        }
        if !status.is_success() {
            return Err(Error::Http);
        }
        if !root.has_tag_name("response") {
            return Err(Error::InvalidResponse);
        }
        parse(root)
    }

    fn session(&mut self) -> Result<()> {
        (self.cookie, self.token) = self.request(SESSION, None, |root| {
            Ok((
                field(root, "SesInfo")?.to_owned(),
                field(root, "TokInfo")?.to_owned(),
            ))
        })?;
        Ok(())
    }

    fn list<T>(
        &mut self,
        page: usize,
        limit: u32,
        parse: impl Fn(Node<'_, '_>) -> Result<T>,
    ) -> Result<Vec<T>> {
        let xml = format!(
            "<request><PageIndex>{page}</PageIndex><ReadCount>{limit}</ReadCount><BoxType>1</BoxType><SortType>0</SortType><Ascending>0</Ascending><UnreadPreferred>0</UnreadPreferred></request>"
        );
        self.request("/api/sms/sms-list", Some(&xml), |root| {
            parse_page(root, limit, &parse)
        })
    }
}

fn http_error(error: ureq::Error) -> Error {
    match error {
        ureq::Error::Timeout(_) => Error::Timeout,
        _ => Error::Http,
    }
}

pub fn check(base: &str) -> std::result::Result<String, &'static str> {
    check_with(
        base,
        Duration::from_secs(2),
        Duration::from_secs(5),
        std::thread::sleep,
    )
}

pub fn check_with(
    base: &str,
    connect: Duration,
    request: Duration,
    sleep: impl FnMut(Duration),
) -> std::result::Result<String, &'static str> {
    diagnose(base, connect, request, sleep).map_err(Error::code)
}

fn diagnose(
    base: &str,
    connect: Duration,
    request: Duration,
    mut sleep: impl FnMut(Duration),
) -> Result<String> {
    let mut client = Client::new(base, connect, request, Some(&mut sleep));
    let counts = client.counts()?;
    let inbox = counts.local;
    let unread = optional(counts.local_unread);
    let max = optional(counts.local_max);
    let sim = optional(counts.sim);
    let sim_unread = optional(counts.sim_unread);
    let sim_max = optional(counts.sim_max);
    let latest = client.list(1, 1, |_| Ok(()))?.len();
    let page = client.list(1, PAGE_SIZE as u32, |_| Ok(()))?.len();
    let status = client.status()?;
    let sim_status = optional(status.sim);
    let service_status = optional(status.service);
    Ok(format!(
        "local_inbox={inbox} local_unread={unread} local_max={max} sim_inbox={sim} sim_unread={sim_unread} sim_max={sim_max} latest={latest} page={page} sim_status={sim_status} service_status={service_status}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn complete_sms_or_invalid_response() {
        let xml = "<response><Count>1</Count><Messages><Message><Index>7</Index><Smstat>0</Smstat><Phone>Sender</Phone><Content>  &amp; 🚀
<![CDATA[<a>]]> </Content></Message></Messages></response>";
        let parse = |xml: &str| {
            let doc = Document::parse(xml).unwrap();
            parse_page(doc.root_element(), 50, parse_sms)
        };
        let sms = parse(xml).ok().unwrap().pop().unwrap();
        assert_eq!(sms.content, "  & 🚀\n<a> ");
        assert_eq!(sms.date, "");
        assert!(sms.unread);
        assert_eq!(sms.sms_type, None);
        for (raw_tag, expected) in [
            ("<SmsType>2</SmsType>", Some(2)),
            ("<SmsType> 2 </SmsType>", Some(2)),
            ("<SmsType>1</SmsType>", Some(1)),
            ("<SmsType/>", None),
            ("<SmsType>bad</SmsType>", None),
        ] {
            let with_type = xml.replace("</Message>", &format!("{raw_tag}</Message>"));
            let parsed = parse(&with_type).ok().unwrap().pop().unwrap();
            assert_eq!(parsed.sms_type, expected, "{raw_tag}");
        }
        assert!(
            parse(&xml.replace(
                "</Message>",
                "<SmsType>1</SmsType><SmsType>2</SmsType></Message>"
            ))
            .is_err()
        );
        assert!(
            parse(&xml.replace("</Message>", "<SmsType><x>2</x></SmsType></Message>")).is_err()
        );
        assert!(
            parse("<response><Count>0</Count><Messages>truncated</Messages></response>").is_err()
        );
        for bad in [
            xml.replace("<Smstat>0</Smstat>", ""),
            xml.replace("<Index>7", "<Index>bad"),
            xml.replace("Count>1", "Count>0"),
            xml.replace("Content>", "Missing>"),
            xml.replace("</Message>", "<Phone>dup</Phone></Message>"),
        ] {
            assert!(parse(&bad).is_err());
        }
    }
}
