#![forbid(unsafe_code)]

use roxmltree::{Document, Node};
use std::time::Duration;
use ureq::{
    Agent,
    tls::{RootCerts, TlsConfig, TlsProvider},
};

const TOKEN: &str = "__RequestVerificationToken";
const SESSION: &str = "/api/webserver/SesTokInfo";
const STATUS: &str = "/api/monitoring/status";
#[derive(Clone, Copy)]
enum Error {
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
    fn code(self) -> &'static str {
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

struct Client<'a> {
    agent: Agent,
    sleep: &'a mut dyn FnMut(Duration),
    retries_left: u8,
    base: &'a str,
    cookie: String,
    token: String,
}

fn field<'a>(root: Node<'a, '_>, name: &str) -> Result<&'a str> {
    root.children()
        .find(|n| n.has_tag_name(name))
        .and_then(|n| n.text())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or(Error::InvalidResponse)
}

fn number(root: Node<'_, '_>, name: &str) -> Result<u32> {
    field(root, name)?
        .parse()
        .map_err(|_| Error::InvalidResponse)
}

fn optional(root: Node<'_, '_>, name: &str) -> String {
    number(root, name).map_or_else(|_| "unknown".into(), |n| n.to_string())
}

impl Client<'_> {
    fn request<T>(
        &mut self,
        path: &str,
        body: Option<&str>,
        parse: impl Fn(Node<'_, '_>) -> Result<T>,
    ) -> Result<T> {
        loop {
            match self.once(path, body, &parse) {
                Err(Error::Session) if self.retries_left > 0 => {
                    self.retries_left -= 1;
                    (self.sleep)(Duration::from_secs(1));
                    if path != SESSION {
                        self.session()?;
                    }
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

    fn list(&mut self, limit: u32) -> Result<u32> {
        let xml = format!(
            "<request><PageIndex>1</PageIndex><ReadCount>{limit}</ReadCount><BoxType>1</BoxType><SortType>0</SortType><Ascending>0</Ascending><UnreadPreferred>0</UnreadPreferred></request>"
        );
        self.request("/api/sms/sms-list", Some(&xml), |root| {
            let count = number(root, "Count")?;
            let messages = root
                .children()
                .find(|n| n.has_tag_name("Messages"))
                .ok_or(Error::InvalidResponse)?;
            if count > limit
                || messages
                    .children()
                    .filter(|n| n.has_tag_name("Message"))
                    .count()
                    != count as usize
            {
                return Err(Error::InvalidResponse);
            }
            Ok(count)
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
    let agent = Agent::config_builder()
        .proxy(None)
        .http_status_as_error(false)
        .max_redirects(0)
        .timeout_connect(Some(connect))
        .timeout_global(Some(request))
        .tls_config(
            TlsConfig::builder()
                .provider(TlsProvider::NativeTls)
                .root_certs(RootCerts::PlatformVerifier)
                .build(),
        )
        .build()
        .new_agent();
    let mut client = Client {
        agent,
        sleep: &mut sleep,
        retries_left: 2,
        base: base.trim_end_matches('/'),
        cookie: String::new(),
        token: String::new(),
    };
    client.session()?;
    let [inbox, unread, max, sim, sim_unread, sim_max] =
        client.request("/api/sms/sms-count", None, |root| {
            Ok([
                number(root, "LocalInbox")?.to_string(),
                optional(root, "LocalUnread"),
                optional(root, "LocalMax"),
                optional(root, "SimInbox"),
                optional(root, "SimUnread"),
                optional(root, "SimMax"),
            ])
        })?;
    let latest = client.list(1)?;
    let page = client.list(50)?;
    let (sim_status, service_status) = client
        .request(STATUS, None, |root| {
            Ok((optional(root, "SimStatus"), optional(root, "ServiceStatus")))
        })
        .or_else(|e| match e {
            Error::Unsupported => Ok(("unknown".to_owned(), "unknown".to_owned())),
            _ => Err(e),
        })?;
    Ok(format!(
        "local_inbox={inbox} local_unread={unread} local_max={max} sim_inbox={sim} sim_unread={sim_unread} sim_max={sim_max} latest={latest} page={page} sim_status={sim_status} service_status={service_status}"
    ))
}
