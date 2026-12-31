#![forbid(unsafe_code)]

use modem_sms_forwarder::{Config, Secrets};
use serde_json::json;

pub fn failure(reason: &'static str) -> String {
    json!({"event":"shutdown","version":env!("CARGO_PKG_VERSION"),"level":"error","reason":reason})
        .to_string()
}

pub fn install_panic_handler() {
    // Стандартный обработчик может вывести в журнал аргументы запроса.
    std::panic::set_hook(Box::new(|_| {
        use std::io::Write;
        let _ = writeln!(std::io::stderr(), "{}", failure("panic"));
        std::process::exit(1);
    }));
}

pub fn run(config: Config, secrets: Secrets) -> Result<(), String> {
    let log_stop = !matches!(config.logging.level.as_str(), "warn" | "error");
    let (poll, deliver) = modem_sms_forwarder::forwarding::tasks(config, secrets);
    supervise(poll, deliver, log_stop)
}

fn supervise(
    poll: impl FnOnce() + Send + 'static,
    deliver: impl FnOnce() + Send + 'static,
    log_stop: bool,
) -> Result<(), String> {
    use std::{sync::mpsc, thread};
    #[cfg(unix)]
    let stopped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    #[cfg(unix)]
    for signal in [signal_hook::consts::SIGINT, signal_hook::consts::SIGTERM] {
        signal_hook::flag::register(signal, stopped.clone())
            .map_err(|_| failure("signal_handler"))?;
    }
    let (tx, rx) = mpsc::channel();
    let poll_failed = tx.clone();
    thread::spawn(move || {
        poll();
        let _ = poll_failed.send("poller");
    });
    thread::spawn(move || {
        deliver();
        let _ = tx.send("delivery");
    });
    loop {
        match rx.recv_timeout(std::time::Duration::from_millis(100)) {
            Ok(task) => return Err(failure(task)),
            Err(mpsc::RecvTimeoutError::Disconnected) => return Err(failure("tasks")),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        #[cfg(unix)]
        if stopped.load(std::sync::atomic::Ordering::Relaxed) {
            if log_stop {
                eprintln!(
                    "{}",
                    json!({"event":"shutdown","version":env!("CARGO_PKG_VERSION"),"level":"info","reason":"signal"})
                );
            }
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{process::Command, thread};
    #[test]
    fn task_failure_stops_process_while_peer_is_blocked() {
        const MODE: &str = "FORWARDER_TEST_TASK_FAILURE";
        if let Ok(mode) = std::env::var(MODE) {
            install_panic_handler();
            let crash = mode.ends_with("panic");
            let task = move || {
                if crash {
                    panic!("MARKER_private")
                }
            };
            let parked = || thread::park_timeout(std::time::Duration::from_secs(10));
            let result = if mode.starts_with("poller") {
                supervise(task, parked, false)
            } else {
                supervise(parked, task, false)
            };
            if let Err(message) = result {
                eprintln!("{message}");
                std::process::exit(1);
            }
            return;
        }
        for mode in ["poller", "delivery", "poller_panic", "delivery_panic"] {
            let start = std::time::Instant::now();
            let out = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "service::tests::task_failure_stops_process_while_peer_is_blocked",
                    "--nocapture",
                ])
                .env(MODE, mode)
                .output()
                .unwrap();
            assert!(start.elapsed() < std::time::Duration::from_secs(3));
            assert_eq!(out.status.code(), Some(1));
            let stderr = String::from_utf8(out.stderr).unwrap();
            assert!(!stderr.contains("MARKER"));
            let event: serde_json::Value = serde_json::from_str(&stderr).unwrap();
            assert_eq!(event["event"], "shutdown");
            assert_eq!(
                event["reason"],
                if mode.ends_with("panic") {
                    "panic"
                } else {
                    mode
                }
            );
        }
    }
}
