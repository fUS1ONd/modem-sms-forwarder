use std::{
    ffi::OsString,
    fs::{self, OpenOptions},
    io::Read,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use serde_json::json;

use super::{
    generator::{self, Format},
    stand::{
        CONTROL_SOCKET_NAME, ControlRequest, ControlResponse, STAND_LOG_NAME, STAND_PID_NAME,
        StandInstance, StandMode, StartOptions, cleanup_state_dir, create_private_dir,
        default_state_dir, read_pid_file, send_control_request, signal_pid, wait_for_pid_exit,
        write_private_file,
    },
};

const USAGE: &str = "\
Использование: hilink_stand <команда> [параметры]

Команды:
  start     Запустить виртуальный HiLink и штатный modem-sms-forwarder
  inject    Подать произвольное SMS через --stdin или --file <PATH>
  generate  Сгенерировать синтетические SMS (по умолчанию подаёт в стенд)
  messages  Показать перехваченные sendMessage (только локальный режим)
  status    Показать состояние стенда и счётчики запросов HiLink
  reset     Очистить виртуальный ящик (и локальные перехваты Telegram)
  stop      Остановить сервис и стенд, удалить каталог состояния";

fn take_value(args: &[OsString], idx: &mut usize, flag: &str) -> Result<OsString, String> {
    *idx += 1;
    args.get(*idx)
        .cloned()
        .ok_or_else(|| format!("Отсутствует значение для параметра {flag}"))
}

fn take_utf8(args: &[OsString], idx: &mut usize, flag: &str) -> Result<String, String> {
    take_value(args, idx, flag)?
        .into_string()
        .map_err(|_| format!("Параметр {flag} должен быть корректной строкой UTF-8"))
}

fn find_default_binary() -> PathBuf {
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        for candidate in [
            dir.join("modem-sms-forwarder"),
            dir.parent()
                .map(|p| p.join("modem-sms-forwarder"))
                .unwrap_or_default(),
        ] {
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    let debug = PathBuf::from("target/debug/modem-sms-forwarder");
    if debug.is_file() {
        return debug;
    }
    let release = PathBuf::from("target/release/modem-sms-forwarder");
    if release.is_file() {
        return release;
    }
    debug
}

struct ParsedStart {
    options: StartOptions,
    foreground: bool,
}

fn parse_start_args(args: &[OsString]) -> Result<ParsedStart, String> {
    let mut state_dir = default_state_dir();
    let mut binary_path = find_default_binary();
    let mut chat_id: Option<i64> = None;
    let mut sim_suffix = "0012".to_owned();
    let mut fast_interval_secs = 1u32;
    let mut timezone = "Europe/Moscow".to_owned();
    let mut log_level = "info".to_owned();
    let mut real_telegram = false;
    let mut socks5_proxy: Option<String> = None;
    let mut secrets_file: Option<PathBuf> = None;
    let mut foreground = false;

    let mut i = 0;
    while i < args.len() {
        let arg = args[i].to_str().unwrap_or("");
        match arg {
            "--state-dir" => state_dir = PathBuf::from(take_value(args, &mut i, arg)?),
            "--bin" => binary_path = PathBuf::from(take_value(args, &mut i, arg)?),
            "--chat-id" => {
                let raw = take_utf8(args, &mut i, arg)?;
                chat_id = Some(
                    raw.parse::<i64>()
                        .map_err(|_| "Параметр --chat-id должен быть целым числом")?,
                );
            }
            "--sim-suffix" => sim_suffix = take_utf8(args, &mut i, arg)?,
            "--fast-interval-secs" => {
                let raw = take_utf8(args, &mut i, arg)?;
                fast_interval_secs = raw
                    .parse::<u32>()
                    .map_err(|_| "Параметр --fast-interval-secs должен быть целым числом")?;
            }
            "--timezone" => timezone = take_utf8(args, &mut i, arg)?,
            "--log-level" => log_level = take_utf8(args, &mut i, arg)?,
            "--real-telegram" => real_telegram = true,
            "--socks5-proxy" => socks5_proxy = Some(take_utf8(args, &mut i, arg)?),
            "--secrets-file" => secrets_file = Some(PathBuf::from(take_value(args, &mut i, arg)?)),
            "--foreground" => foreground = true,
            _ => return Err(format!("Неизвестный параметр команды start: {arg}")),
        }
        i += 1;
    }

    let (mode, resolved_chat_id) = if real_telegram {
        let resolved_chat_id =
            chat_id.ok_or("Режим --real-telegram требует явного указания --chat-id <ID>")?;
        let proxy = socks5_proxy.ok_or(
            "Режим --real-telegram требует явного указания --socks5-proxy <socks5h://хост:порт>",
        )?;
        let secrets = secrets_file
            .ok_or("Режим --real-telegram требует явного указания --secrets-file <PATH>")?;
        (
            StandMode::RealTelegram {
                socks5_proxy: proxy,
                secrets_file: secrets,
            },
            resolved_chat_id,
        )
    } else {
        if socks5_proxy.is_some() || secrets_file.is_some() {
            return Err(
                "Параметры --socks5-proxy и --secrets-file допустимы только вместе с --real-telegram"
                    .into(),
            );
        }
        (StandMode::Local, chat_id.unwrap_or(42))
    };

    let options = StartOptions {
        state_dir,
        binary_path,
        chat_id: resolved_chat_id,
        sim_suffix,
        fast_interval_secs,
        timezone,
        log_level,
        mode,
    };
    options.validate()?;
    Ok(ParsedStart {
        options,
        foreground,
    })
}

fn unwrap_ok(resp: ControlResponse) -> Result<serde_json::Value, String> {
    match resp {
        ControlResponse::Ok { data } => Ok(data),
        ControlResponse::Error { message } => Err(message),
    }
}

fn cmd_start(args: &[OsString]) -> Result<String, String> {
    let parsed = parse_start_args(args)?;
    let opts = parsed.options;

    if opts.state_dir.join(CONTROL_SOCKET_NAME).exists()
        && send_control_request(&opts.state_dir, &ControlRequest::Status).is_ok()
    {
        return Err(format!(
            "Стенд уже запущен в каталоге {}. Остановите его командой stop",
            opts.state_dir.display()
        ));
    }

    if parsed.foreground {
        let mut stand = StandInstance::start(&opts)?;
        let status = stand.status();
        let output =
            serde_json::to_string_pretty(&status).map_err(|_| "Не удалось сериализовать статус")?;
        stand.wait_until_stopped();
        stand.stop();
        return Ok(output);
    }

    create_private_dir(&opts.state_dir)?;
    let daemon_log_path = opts.state_dir.join(STAND_LOG_NAME);
    let daemon_log = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&daemon_log_path)
        .map_err(|_| "Не удалось создать журнал стенда")?;
    let _ = fs::set_permissions(&daemon_log_path, fs::Permissions::from_mode(0o600));

    let exe =
        std::env::current_exe().map_err(|_| "Не удалось определить путь к исполняемому файлу")?;
    let mut cmd = Command::new(exe);
    cmd.arg("_daemon")
        .arg("--state-dir")
        .arg(&opts.state_dir)
        .arg("--bin")
        .arg(&opts.binary_path)
        .arg("--chat-id")
        .arg(opts.chat_id.to_string())
        .arg("--sim-suffix")
        .arg(&opts.sim_suffix)
        .arg("--fast-interval-secs")
        .arg(opts.fast_interval_secs.to_string())
        .arg("--timezone")
        .arg(&opts.timezone)
        .arg("--log-level")
        .arg(&opts.log_level)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(daemon_log));
    if let StandMode::RealTelegram {
        socks5_proxy,
        secrets_file,
    } = &opts.mode
    {
        cmd.arg("--real-telegram")
            .arg("--socks5-proxy")
            .arg(socks5_proxy)
            .arg("--secrets-file")
            .arg(secrets_file);
    }

    let mut daemon = cmd
        .spawn()
        .map_err(|_| "Не удалось запустить фоновый процесс стенда")?;
    let pid_path = opts.state_dir.join(STAND_PID_NAME);
    write_private_file(&pid_path, format!("{}\n", daemon.id()).as_bytes())?;

    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if let Ok(Some(_)) = daemon.try_wait() {
            let reason = fs::read_to_string(&daemon_log_path)
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "фоновый процесс стенда завершился до готовности".into());
            let _ = cleanup_state_dir(&opts.state_dir);
            return Err(format!("Не удалось запустить стенд: {reason}"));
        }
        if let Ok(ControlResponse::Ok { data }) =
            send_control_request(&opts.state_dir, &ControlRequest::Status)
        {
            return serde_json::to_string_pretty(&data)
                .map_err(|_| "Не удалось сериализовать статус".into());
        }
        thread::sleep(Duration::from_millis(50));
    }
    let _ = daemon.kill();
    let _ = daemon.wait();
    let _ = cleanup_state_dir(&opts.state_dir);
    Err("Таймаут ожидания готовности локального стенда".into())
}

fn cmd_daemon(args: &[OsString]) -> Result<String, String> {
    let parsed = parse_start_args(args)?;
    let mut stand = StandInstance::start(&parsed.options)?;
    stand.wait_until_stopped();
    stand.stop();
    Ok(String::new())
}

fn cmd_inject(args: &[OsString], stdin: &mut impl Read) -> Result<String, String> {
    let mut state_dir = default_state_dir();
    let mut sender = "ExampleBank".to_owned();
    let mut date: Option<String> = None;
    let mut use_stdin = false;
    let mut file_path: Option<PathBuf> = None;

    let mut i = 0;
    while i < args.len() {
        let arg = args[i].to_str().unwrap_or("");
        match arg {
            "--state-dir" => state_dir = PathBuf::from(take_value(args, &mut i, arg)?),
            "--sender" => sender = take_utf8(args, &mut i, arg)?,
            "--date" => date = Some(take_utf8(args, &mut i, arg)?),
            "--stdin" => use_stdin = true,
            "--file" => file_path = Some(PathBuf::from(take_value(args, &mut i, arg)?)),
            _ => return Err(format!("Неизвестный параметр команды inject: {arg}")),
        }
        i += 1;
    }

    if use_stdin == file_path.is_some() {
        return Err("Укажите ровно один источник текста SMS: --stdin или --file <PATH>".into());
    }
    if sender.trim().is_empty() {
        return Err("Параметр --sender не должен быть пустым".into());
    }

    let content = if use_stdin {
        let mut buf = String::new();
        stdin
            .read_to_string(&mut buf)
            .map_err(|_| "Не удалось прочитать текст SMS из stdin как UTF-8")?;
        buf
    } else {
        let path = file_path.expect("checked above");
        fs::read_to_string(&path)
            .map_err(|_| format!("Не удалось прочитать файл {} как UTF-8", path.display()))?
    };

    let data = unwrap_ok(send_control_request(
        &state_dir,
        &ControlRequest::Inject {
            sender,
            content,
            date,
        },
    )?)?;
    serde_json::to_string_pretty(&data).map_err(|_| "Не удалось сериализовать ответ".into())
}

fn cmd_generate(args: &[OsString]) -> Result<String, String> {
    let mut state_dir = default_state_dir();
    let mut format = Format::Mixed;
    let mut count: Option<usize> = None;
    let mut seed: Option<u64> = None;
    let mut dry_run = false;

    let mut i = 0;
    while i < args.len() {
        let arg = args[i].to_str().unwrap_or("");
        match arg {
            "--state-dir" => state_dir = PathBuf::from(take_value(args, &mut i, arg)?),
            "--format" | "--kind" => {
                let raw = take_utf8(args, &mut i, arg)?;
                format = Format::parse(&raw)?;
            }
            "--count" => {
                let raw = take_utf8(args, &mut i, arg)?;
                count = Some(
                    raw.parse::<usize>()
                        .map_err(|_| "Параметр --count должен быть целым числом")?,
                );
            }
            "--seed" => {
                let raw = take_utf8(args, &mut i, arg)?;
                seed = Some(
                    raw.parse::<u64>()
                        .map_err(|_| "Параметр --seed должен быть беззнаковым целым числом")?,
                );
            }
            "--dry-run" => dry_run = true,
            _ => return Err(format!("Неизвестный параметр команды generate: {arg}")),
        }
        i += 1;
    }

    let seed = seed.unwrap_or_else(|| jiff::Timestamp::now().as_nanosecond().unsigned_abs() as u64);
    let items = generator::generate(format, count, seed)?;

    if dry_run {
        return serde_json::to_string_pretty(&json!({
            "seed": seed,
            "format": format.as_str(),
            "count": items.len(),
            "items": items,
        }))
        .map_err(|_| "Не удалось сериализовать результат".into());
    }

    let mut injected = Vec::with_capacity(items.len());
    for item in items {
        let data = unwrap_ok(send_control_request(
            &state_dir,
            &ControlRequest::Inject {
                sender: item.sender,
                content: item.content,
                date: None,
            },
        )?)?;
        injected.push(json!({
            "index": data["index"],
            "format": item.format,
            "sender": data["sender"],
            "bytes": data["bytes"],
        }));
    }

    serde_json::to_string_pretty(&json!({
        "seed": seed,
        "format": format.as_str(),
        "count": injected.len(),
        "items": injected,
    }))
    .map_err(|_| "Не удалось сериализовать результат".into())
}

fn parse_state_dir_only(args: &[OsString], cmd_name: &str) -> Result<PathBuf, String> {
    let mut state_dir = default_state_dir();
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].to_str().unwrap_or("");
        match arg {
            "--state-dir" => state_dir = PathBuf::from(take_value(args, &mut i, arg)?),
            _ => return Err(format!("Неизвестный параметр команды {cmd_name}: {arg}")),
        }
        i += 1;
    }
    Ok(state_dir)
}

fn cmd_messages(args: &[OsString]) -> Result<String, String> {
    let mut state_dir = default_state_dir();
    let mut wait: Option<usize> = None;
    let mut timeout_ms: Option<u64> = None;

    let mut i = 0;
    while i < args.len() {
        let arg = args[i].to_str().unwrap_or("");
        match arg {
            "--state-dir" => state_dir = PathBuf::from(take_value(args, &mut i, arg)?),
            "--wait" => {
                let raw = take_utf8(args, &mut i, arg)?;
                wait = Some(
                    raw.parse::<usize>()
                        .map_err(|_| "Параметр --wait должен быть целым числом")?,
                );
            }
            "--timeout-ms" => {
                let raw = take_utf8(args, &mut i, arg)?;
                timeout_ms = Some(
                    raw.parse::<u64>()
                        .map_err(|_| "Параметр --timeout-ms должен быть целым числом")?,
                );
            }
            _ => return Err(format!("Неизвестный параметр команды messages: {arg}")),
        }
        i += 1;
    }

    let timeout_ms = timeout_ms.unwrap_or(if wait.is_some() { 10_000 } else { 0 });
    let data = unwrap_ok(send_control_request(
        &state_dir,
        &ControlRequest::Messages { wait, timeout_ms },
    )?)?;
    serde_json::to_string_pretty(&data).map_err(|_| "Не удалось сериализовать ответ".into())
}

fn cmd_status(args: &[OsString]) -> Result<String, String> {
    let state_dir = parse_state_dir_only(args, "status")?;
    let data = unwrap_ok(send_control_request(&state_dir, &ControlRequest::Status)?)?;
    serde_json::to_string_pretty(&data).map_err(|_| "Не удалось сериализовать статус".into())
}

fn cmd_reset(args: &[OsString]) -> Result<String, String> {
    let state_dir = parse_state_dir_only(args, "reset")?;
    let data = unwrap_ok(send_control_request(&state_dir, &ControlRequest::Reset)?)?;
    serde_json::to_string_pretty(&data).map_err(|_| "Не удалось сериализовать ответ".into())
}

fn cmd_stop(args: &[OsString]) -> Result<String, String> {
    let state_dir = parse_state_dir_only(args, "stop")?;
    if !Path::new(&state_dir).exists() {
        return Ok(json!({ "stopped": true, "already_stopped": true }).to_string());
    }

    let pid = read_pid_file(&state_dir.join(STAND_PID_NAME));
    let stop_sent = send_control_request(&state_dir, &ControlRequest::Stop).is_ok();
    if let Some(pid) = pid {
        if !stop_sent {
            signal_pid(pid, "-TERM");
        }
        if !wait_for_pid_exit(pid, Duration::from_secs(7)) {
            signal_pid(pid, "-KILL");
            let _ = wait_for_pid_exit(pid, Duration::from_secs(2));
        }
    }
    cleanup_state_dir(&state_dir)?;
    Ok(json!({
        "stopped": true,
        "state_dir": state_dir.display().to_string(),
    })
    .to_string())
}

pub fn run_with_stdin(args: &[OsString], stdin: &mut impl Read) -> Result<String, String> {
    let Some((cmd, rest)) = args.split_first() else {
        return Err(USAGE.into());
    };
    match cmd.to_str().unwrap_or("") {
        "--help" | "-h" | "help" => Ok(USAGE.into()),
        "start" => cmd_start(rest),
        "_daemon" => cmd_daemon(rest),
        "inject" => cmd_inject(rest, stdin),
        "generate" => cmd_generate(rest),
        "messages" => cmd_messages(rest),
        "status" => cmd_status(rest),
        "reset" => cmd_reset(rest),
        "stop" => cmd_stop(rest),
        other => Err(format!("Неизвестная команда: {other}\n\n{USAGE}")),
    }
}
