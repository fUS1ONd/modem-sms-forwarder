use std::{
    fs::{self, File, OpenOptions},
    io::{self, BufRead, BufReader, Read, Write},
    net::Shutdown,
    os::unix::{
        fs::{OpenOptionsExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::{
    hilink::{HilinkInbox, HilinkServer, RequestCounters, spawn_hilink},
    socks5::{Socks5Observation, Socks5Server, spawn_socks5},
    telegram::{
        CapturedMessage, TELEGRAM_HOST, TelegramBox, TelegramServer, generate_tls_fixture,
        spawn_telegram,
    },
};

pub const LOCAL_SYNTHETIC_TOKEN: &str = "100000001:stand_synthetic_token_only";
pub const CONTROL_SOCKET_NAME: &str = "control.sock";
pub const CONFIG_FILE_NAME: &str = "config.toml";
pub const SECRETS_FILE_NAME: &str = "secrets.env";
pub const CA_FILE_NAME: &str = "ca.pem";
pub const FORWARDER_LOG_NAME: &str = "forwarder.stderr.log";
pub const STAND_PID_NAME: &str = "stand.pid";
pub const STAND_LOG_NAME: &str = "stand.stderr.log";
const MAX_CONTROL_LINE_BYTES: usize = 256 * 1024;
const CONTROL_IO_TIMEOUT: Duration = Duration::from_secs(30);
const STOP_GRACE_TIMEOUT: Duration = Duration::from_secs(5);
const ALLOWED_LOG_LEVELS: &[&str] = &["error", "warn", "info", "debug", "trace"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StandMode {
    Local,
    RealTelegram {
        socks5_proxy: String,
        secrets_file: PathBuf,
    },
}

#[derive(Debug, Clone)]
pub struct StartOptions {
    pub state_dir: PathBuf,
    pub binary_path: PathBuf,
    pub chat_id: i64,
    pub sim_suffix: String,
    pub fast_interval_secs: u32,
    pub timezone: String,
    pub log_level: String,
    pub mode: StandMode,
}

impl StartOptions {
    pub fn validate(&self) -> Result<(), String> {
        if self.chat_id <= 0 {
            return Err("Параметр --chat-id должен быть положительным числом".into());
        }
        if self.sim_suffix.len() != 4 || !self.sim_suffix.bytes().all(|b| b.is_ascii_digit()) {
            return Err("Параметр --sim-suffix требует четыре цифры ASCII".into());
        }
        if !(1..=60).contains(&self.fast_interval_secs) {
            return Err("Параметр --fast-interval-secs должен быть в диапазоне 1..=60".into());
        }
        if jiff_tzdb::get(&self.timezone).is_none() {
            return Err("Параметр --timezone требует корректный часовой пояс IANA".into());
        }
        if !ALLOWED_LOG_LEVELS.contains(&self.log_level.as_str()) {
            return Err("Параметр --log-level допускает error, warn, info, debug или trace".into());
        }
        if !self.binary_path.is_file() {
            return Err(format!(
                "Бинарник сервиса не найден: {}. Соберите его или передайте --bin <PATH>",
                self.binary_path.display()
            ));
        }
        let socket_path = self.state_dir.join(CONTROL_SOCKET_NAME);
        if socket_path.as_os_str().len() >= 100 {
            return Err(
                "Путь --state-dir слишком длинный для Unix-сокета управления (укажите каталог короче)"
                    .into(),
            );
        }
        if let StandMode::RealTelegram {
            socks5_proxy,
            secrets_file,
        } = &self.mode
        {
            validate_socks5h_proxy(socks5_proxy)?;
            modem_sms_forwarder::Secrets::load(secrets_file)?;
        }
        Ok(())
    }
}

pub fn validate_socks5h_proxy(raw: &str) -> Result<(), String> {
    let Some(rest) = raw.strip_prefix("socks5h://") else {
        return Err(
            "Режим --real-telegram требует --socks5-proxy со схемой socks5h://хост:порт".into(),
        );
    };
    let authority = rest.strip_suffix('/').unwrap_or(rest);
    if authority.is_empty()
        || authority.contains('/')
        || authority.contains('@')
        || authority.ends_with(':')
        || raw.contains(['?', '#', '\\'])
        || raw.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(
            "Параметр --socks5-proxy требует socks5h://хост:порт без реквизитов, пути и параметров"
                .into(),
        );
    }
    let parsed = url::Url::parse(raw).map_err(|_| "Некорректный URL в --socks5-proxy")?;
    let valid_host = parsed
        .host_str()
        .is_some_and(|host| url::Host::parse(host).is_ok());
    let valid_port = parsed.port().is_some_and(|port| port != 0);
    if !valid_host || !valid_port {
        return Err("Параметр --socks5-proxy требует явный порт и корректный хост".into());
    }
    Ok(())
}

pub fn default_state_dir() -> PathBuf {
    if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR")
        && !runtime.is_empty()
    {
        let candidate = PathBuf::from(runtime).join("msf-hilink-stand");
        if candidate.join(CONTROL_SOCKET_NAME).as_os_str().len() < 100 {
            return candidate;
        }
    }
    std::env::temp_dir().join("msf-hilink-stand")
}

pub fn create_private_dir(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(format!(
                    "Каталог состояния не является обычным каталогом: {}",
                    path.display()
                ));
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            fs::create_dir_all(path)
                .map_err(|_| format!("Не удалось создать каталог состояния: {}", path.display()))?;
        }
        Err(_) => {
            return Err(format!(
                "Не удалось проверить каталог состояния: {}",
                path.display()
            ));
        }
    }
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
        .map_err(|_| format!("Не удалось установить права 0700 на {}", path.display()))
}

pub fn write_private_file(path: &Path, contents: &[u8]) -> Result<(), String> {
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .map_err(|_| format!("Не удалось записать файл {}", path.display()))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
        .map_err(|_| format!("Не удалось установить права 0600 на {}", path.display()))?;
    file.write_all(contents)
        .map_err(|_| format!("Ошибка записи в {}", path.display()))
}

pub fn current_utc_timestamp() -> String {
    Timestamp::now().strftime("%Y-%m-%dT%H:%M:%SZ").to_string()
}

pub fn terminate_child(child: &mut Child, timeout: Duration) {
    let pid = child.id();
    if matches!(child.try_wait(), Ok(Some(_))) {
        return;
    }
    let _ = Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();

    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if matches!(child.try_wait(), Ok(Some(_))) {
            return;
        }
        thread::sleep(Duration::from_millis(25));
    }
    let _ = child.kill();
    let _ = child.wait();
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum ControlRequest {
    Status,
    Inject {
        sender: String,
        content: String,
        date: Option<String>,
    },
    Messages {
        #[serde(default)]
        wait: Option<usize>,
        #[serde(default)]
        timeout_ms: u64,
    },
    Reset,
    Stop,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatusSnapshot {
    pub mode: String,
    pub state_dir: String,
    pub hilink_url: String,
    pub socks5_proxy: String,
    pub inbox_count: usize,
    pub unread_count: usize,
    pub next_index: u32,
    pub hilink_requests: RequestCountersSnapshot,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub captured_messages: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub socks5_requests: Option<usize>,
    pub forwarder_pid: u32,
    pub forwarder_running: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RequestCountersSnapshot {
    pub ses_tok_info: u64,
    pub status: u64,
    pub sms_count: u64,
    pub sms_list: u64,
}

impl From<RequestCounters> for RequestCountersSnapshot {
    fn from(value: RequestCounters) -> Self {
        Self {
            ses_tok_info: value.ses_tok_info,
            status: value.status,
            sms_count: value.sms_count,
            sms_list: value.sms_list,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ControlResponse {
    Ok { data: serde_json::Value },
    Error { message: String },
}

pub fn send_control_request(
    state_dir: &Path,
    request: &ControlRequest,
) -> Result<ControlResponse, String> {
    let socket_path = state_dir.join(CONTROL_SOCKET_NAME);
    let mut stream = UnixStream::connect(&socket_path).map_err(|_| {
        format!(
            "Стенд не запущен (не найден сокет управления {})",
            socket_path.display()
        )
    })?;
    let _ = stream.set_read_timeout(Some(CONTROL_IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(CONTROL_IO_TIMEOUT));
    let mut line =
        serde_json::to_string(request).map_err(|_| "Не удалось сериализовать команду")?;
    line.push('\n');
    stream
        .write_all(line.as_bytes())
        .and_then(|()| stream.flush())
        .map_err(|_| "Не удалось отправить команду стенду")?;
    let _ = stream.shutdown(Shutdown::Write);

    let mut reader = BufReader::new(stream.take(MAX_CONTROL_LINE_BYTES as u64));
    let mut resp_line = String::new();
    reader
        .read_line(&mut resp_line)
        .map_err(|_| "Не удалось прочитать ответ стенда")?;
    if resp_line.is_empty() {
        return Err("Стенд закрыл соединение без ответа".into());
    }
    serde_json::from_str(&resp_line).map_err(|_| "Некорректный JSON в ответе стенда".into())
}

struct SharedState {
    mode: String,
    state_dir: PathBuf,
    hilink_url: String,
    socks5_proxy: String,
    inbox: Arc<Mutex<HilinkInbox>>,
    outbox: Option<Arc<TelegramBox>>,
    socks5_obs: Option<Arc<Mutex<Vec<Socks5Observation>>>>,
    forwarder: Mutex<Child>,
    stop_flag: Arc<AtomicBool>,
}

impl SharedState {
    fn status(&self) -> StatusSnapshot {
        let (inbox_count, unread_count, next_index, counters) = {
            let inbox = self.inbox.lock().unwrap_or_else(|e| e.into_inner());
            let (t, u, n) = inbox.counts();
            (t, u, n, inbox.counters())
        };
        let (forwarder_pid, forwarder_running) = {
            let mut child = self.forwarder.lock().unwrap_or_else(|e| e.into_inner());
            let running = matches!(child.try_wait(), Ok(None));
            (child.id(), running)
        };
        let captured_messages = self.outbox.as_ref().map(|b| b.count());
        let socks5_requests = self
            .socks5_obs
            .as_ref()
            .map(|o| o.lock().unwrap_or_else(|e| e.into_inner()).len());
        StatusSnapshot {
            mode: self.mode.clone(),
            state_dir: self.state_dir.display().to_string(),
            hilink_url: self.hilink_url.clone(),
            socks5_proxy: self.socks5_proxy.clone(),
            inbox_count,
            unread_count,
            next_index,
            hilink_requests: counters.into(),
            captured_messages,
            socks5_requests,
            forwarder_pid,
            forwarder_running,
        }
    }

    fn handle_request(&self, req: ControlRequest) -> ControlResponse {
        match req {
            ControlRequest::Status => ControlResponse::Ok {
                data: serde_json::to_value(self.status()).unwrap_or(serde_json::Value::Null),
            },
            ControlRequest::Inject {
                sender,
                content,
                date,
            } => {
                if sender.trim().is_empty() {
                    return ControlResponse::Error {
                        message: "Параметр --sender не должен быть пустым".into(),
                    };
                }
                let date = date.unwrap_or_else(current_utc_timestamp);
                let sms = self
                    .inbox
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .inject(sender, content, date);
                // Возвращаем только метаданные, не дублируя текст SMS в журнале стенда.
                ControlResponse::Ok {
                    data: json!({
                        "index": sms.index,
                        "sender": sms.sender,
                        "date": sms.date,
                        "bytes": sms.content.len(),
                        "unread": sms.unread,
                    }),
                }
            }
            ControlRequest::Messages { wait, timeout_ms } => {
                let Some(outbox) = &self.outbox else {
                    return ControlResponse::Error {
                        message: "Локальный перехват Telegram отключён в режиме --real-telegram"
                            .into(),
                    };
                };
                let messages: Vec<CapturedMessage> = match wait {
                    Some(min_count) => {
                        let timeout = Duration::from_millis(timeout_ms.max(100));
                        outbox.wait_for(min_count, timeout)
                    }
                    None => outbox.snapshot(),
                };
                let socks5_requests = self
                    .socks5_obs
                    .as_ref()
                    .map(|obs| obs.lock().unwrap_or_else(|e| e.into_inner()).clone())
                    .unwrap_or_default();
                ControlResponse::Ok {
                    data: json!({
                        "count": messages.len(),
                        "messages": messages,
                        "socks5_requests": socks5_requests,
                    }),
                }
            }
            ControlRequest::Reset => {
                let cleared_inbox = self.inbox.lock().unwrap_or_else(|e| e.into_inner()).reset();
                let cleared_messages = self.outbox.as_ref().map(|b| b.clear());
                ControlResponse::Ok {
                    data: json!({
                        "cleared_inbox": cleared_inbox,
                        "cleared_messages": cleared_messages,
                        "local_outbox_enabled": self.outbox.is_some(),
                    }),
                }
            }
            ControlRequest::Stop => {
                self.stop_flag.store(true, Ordering::Release);
                ControlResponse::Ok {
                    data: json!({ "stopping": true }),
                }
            }
        }
    }
}

pub struct StandInstance {
    shared: Arc<SharedState>,
    hilink: HilinkServer,
    socks5: Option<Socks5Server>,
    telegram: Option<TelegramServer>,
    control_handle: Option<JoinHandle<()>>,
    socket_path: PathBuf,
    stopped: bool,
}

impl StandInstance {
    pub fn start(options: &StartOptions) -> Result<Self, String> {
        options.validate()?;
        create_private_dir(&options.state_dir)?;

        let socket_path = options.state_dir.join(CONTROL_SOCKET_NAME);
        if socket_path.exists() {
            let _ = fs::remove_file(&socket_path);
        }

        let inbox = Arc::new(Mutex::new(HilinkInbox::default()));
        let hilink = spawn_hilink(Arc::clone(&inbox))
            .map_err(|_| "Не удалось запустить локальный имитатор HiLink")?;
        let hilink_url = hilink.base_url();

        let (mode_name, socks5_proxy, secrets_path, ca_path, outbox, socks5_obs, socks5, telegram) =
            match &options.mode {
                StandMode::Local => {
                    let tls = generate_tls_fixture(TELEGRAM_HOST)?;
                    let outbox = Arc::new(TelegramBox::default());
                    let telegram = spawn_telegram(tls.server_config, Arc::clone(&outbox))
                        .map_err(|_| "Не удалось запустить локальный имитатор Telegram")?;
                    let socks5_obs = Arc::new(Mutex::new(Vec::new()));
                    let socks5 =
                        spawn_socks5(TELEGRAM_HOST, 443, telegram.port(), Arc::clone(&socks5_obs))
                            .map_err(|_| "Не удалось запустить локальный SOCKS5h-прокси")?;

                    let secrets_path = options.state_dir.join(SECRETS_FILE_NAME);
                    write_private_file(
                        &secrets_path,
                        format!("TELEGRAM_BOT_TOKEN={LOCAL_SYNTHETIC_TOKEN}\n").as_bytes(),
                    )?;
                    let ca_path = options.state_dir.join(CA_FILE_NAME);
                    write_private_file(&ca_path, tls.ca_pem.as_bytes())?;

                    let proxy_url = socks5.proxy_url();
                    (
                        "local".to_owned(),
                        proxy_url,
                        secrets_path,
                        Some(ca_path),
                        Some(outbox),
                        Some(socks5_obs),
                        Some(socks5),
                        Some(telegram),
                    )
                }
                StandMode::RealTelegram {
                    socks5_proxy,
                    secrets_file,
                } => (
                    "real_telegram".to_owned(),
                    socks5_proxy.clone(),
                    secrets_file.clone(),
                    None,
                    None,
                    None,
                    None,
                    None,
                ),
            };

        let config_path = options.state_dir.join(CONFIG_FILE_NAME);
        let config_toml = format!(
            "[modem]\nbase_url = \"{hilink_url}\"\nsim_suffix = \"{}\"\n\n[telegram]\nchat_id = {}\nsocks5_proxy = \"{socks5_proxy}\"\n\n[formatting]\ntimezone = \"{}\"\n\n[polling]\nfast_interval_secs = {}\nfull_sync_interval_secs = 300\n\n[logging]\nlevel = \"{}\"\n",
            options.sim_suffix,
            options.chat_id,
            options.timezone,
            options.fast_interval_secs,
            options.log_level,
        );
        // Проверяем сгенерированную конфигурацию штатным парсером сервиса.
        modem_sms_forwarder::Config::parse(&config_toml)?;
        write_private_file(&config_path, config_toml.as_bytes())?;

        let log_path = options.state_dir.join(FORWARDER_LOG_NAME);
        let log_file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&log_path)
            .map_err(|_| "Не удалось открыть журнал сервиса")?;
        let _ = fs::set_permissions(&log_path, fs::Permissions::from_mode(0o600));

        let mut cmd = Command::new(&options.binary_path);
        cmd.arg("run")
            .arg("--config")
            .arg(&config_path)
            .arg("--secrets-file")
            .arg(&secrets_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(log_file));
        if let Some(ca_path) = &ca_path {
            cmd.env("SSL_CERT_FILE", ca_path);
        }
        let mut child = cmd
            .spawn()
            .map_err(|_| "Не удалось запустить бинарник modem-sms-forwarder")?;

        let listener = match UnixListener::bind(&socket_path) {
            Ok(listener) => listener,
            Err(_) => {
                terminate_child(&mut child, STOP_GRACE_TIMEOUT);
                return Err("Не удалось создать локальный сокет управления".into());
            }
        };
        if fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600)).is_err() {
            drop(listener);
            let _ = fs::remove_file(&socket_path);
            terminate_child(&mut child, STOP_GRACE_TIMEOUT);
            return Err("Не удалось установить права 0600 на сокет управления".into());
        }
        if listener.set_nonblocking(true).is_err() {
            drop(listener);
            let _ = fs::remove_file(&socket_path);
            terminate_child(&mut child, STOP_GRACE_TIMEOUT);
            return Err("Не удалось настроить сокет управления".into());
        }

        let stop_flag = Arc::new(AtomicBool::new(false));
        let shared = Arc::new(SharedState {
            mode: mode_name,
            state_dir: options.state_dir.clone(),
            hilink_url,
            socks5_proxy,
            inbox,
            outbox,
            socks5_obs,
            forwarder: Mutex::new(child),
            stop_flag: Arc::clone(&stop_flag),
        });

        let control_shared = Arc::clone(&shared);
        let control_handle = thread::spawn(move || {
            while !stop_flag.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let state = Arc::clone(&control_shared);
                        thread::spawn(move || handle_control_connection(stream, &state));
                    }
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(15));
                    }
                    Err(_) => break,
                }
            }
        });

        Ok(Self {
            shared,
            hilink,
            socks5,
            telegram,
            control_handle: Some(control_handle),
            socket_path,
            stopped: false,
        })
    }

    pub fn wait_until_stopped(&self) {
        while !self.shared.stop_flag.load(Ordering::Acquire) {
            if !self.shared.status().forwarder_running {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
    }

    pub fn stop(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;
        self.shared.stop_flag.store(true, Ordering::Release);
        let _ = UnixStream::connect(&self.socket_path);
        if let Some(handle) = self.control_handle.take() {
            let _ = handle.join();
        }
        {
            let mut child = self
                .shared
                .forwarder
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            terminate_child(&mut child, STOP_GRACE_TIMEOUT);
        }
        if let Some(socks5) = &mut self.socks5 {
            socks5.stop();
        }
        if let Some(telegram) = &mut self.telegram {
            telegram.stop();
        }
        self.hilink.stop();
        let _ = fs::remove_file(&self.socket_path);
    }
}

impl Drop for StandInstance {
    fn drop(&mut self) {
        self.stop();
    }
}

fn handle_control_connection(mut stream: UnixStream, state: &Arc<SharedState>) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(CONTROL_IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(CONTROL_IO_TIMEOUT));

    let Ok(cloned) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(cloned.take(MAX_CONTROL_LINE_BYTES as u64));
    let mut line = String::new();
    let response = match reader.read_line(&mut line) {
        Ok(0) => return,
        Ok(_) => match serde_json::from_str::<ControlRequest>(&line) {
            Ok(req) => state.handle_request(req),
            Err(_) => ControlResponse::Error {
                message: "Некорректный формат команды управления".into(),
            },
        },
        Err(_) => ControlResponse::Error {
            message: "Не удалось прочитать команду управления".into(),
        },
    };
    if let Ok(mut out) = serde_json::to_string(&response) {
        out.push('\n');
        let _ = stream.write_all(out.as_bytes());
        let _ = stream.flush();
    }
}

pub fn cleanup_state_dir(state_dir: &Path) -> Result<(), String> {
    if !state_dir.exists() {
        return Ok(());
    }
    let meta = fs::symlink_metadata(state_dir)
        .map_err(|_| format!("Не удалось проверить каталог {}", state_dir.display()))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(format!(
            "Отказ удалять не-каталог состояния: {}",
            state_dir.display()
        ));
    }
    fs::remove_dir_all(state_dir).map_err(|_| {
        format!(
            "Не удалось удалить каталог состояния {}",
            state_dir.display()
        )
    })
}

pub fn wait_for_pid_exit(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let alive = Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !alive {
            return true;
        }
        thread::sleep(Duration::from_millis(25));
    }
    false
}

pub fn signal_pid(pid: u32, signal: &str) {
    let _ = Command::new("kill")
        .args([signal, &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

pub fn read_pid_file(path: &Path) -> Option<u32> {
    let content = File::open(path).ok()?;
    let mut text = String::new();
    let _ = BufReader::new(content).read_line(&mut text);
    text.trim().parse().ok()
}
