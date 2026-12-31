#![forbid(unsafe_code)]

use crate::{
    Config, Secrets, hilink,
    sms::{Formatter, Inbox, Notification},
    telegram::{self, DeliveryError},
};
use serde_json::{Value, json};
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

struct Shared {
    config: Config,
    depth: AtomicUsize,
}

impl Shared {
    fn log(&self, level: &str, mut event: Value) {
        let enabled = match self.config.logging.level.as_str() {
            "error" => level == "error",
            "warn" => matches!(level, "error" | "warn"),
            "info" => level != "debug",
            _ => true,
        };
        if enabled {
            event["level"] = level.into();
            event["queue_depth"] = self.depth.load(Ordering::Relaxed).into();
            eprintln!("{event}");
        }
    }
}

pub fn tasks(config: Config, secrets: Secrets) -> (impl FnOnce(), impl FnOnce()) {
    let (tx, rx) = mpsc::channel();
    let shared = Arc::new(Shared {
        config,
        depth: AtomicUsize::new(0),
    });
    shared.log(
        "info",
        json!({"event":"startup","version":env!("CARGO_PKG_VERSION"),"config":"ok"}),
    );
    let poller = shared.clone();
    (
        move || poll(&poller, tx, thread::sleep),
        move || {
            let Ok(mut client) = telegram::Client::new(&shared.config.telegram, &secrets) else {
                return;
            };
            deliver(&shared, rx, |text| client.send(text), thread::sleep)
        },
    )
}

fn poll(shared: &Shared, tx: mpsc::Sender<Notification>, sleep: impl Fn(Duration)) {
    let config = &shared.config;
    let Some(format) = Formatter::new(config) else {
        return;
    };
    let interval = Duration::from_secs(config.polling.fast_interval_secs.into());
    let mut session_sleep = &sleep;
    let mut modem = hilink::Client::new(
        &config.modem.base_url,
        Duration::from_secs(2),
        Duration::from_secs(5),
        &mut session_sleep,
    );
    let mut inbox = Inbox::default();
    let mut failures = 0u64;
    let mut last_error = None;
    loop {
        let start = Instant::now();
        let initial = !inbox.initialized;
        let result = if initial || failures > 0 {
            modem.inbox(true).map(|page| Some((page, Instant::now())))
        } else {
            modem.inbox(false).and_then(|latest| {
                if !inbox.changed(latest.first()) {
                    return Ok(None);
                }
                let detected = Instant::now();
                modem.inbox(true).map(|page| Some((page, detected)))
            })
        };
        let duration = start.elapsed().as_millis();
        match result {
            Ok(Some((page, detected))) => {
                let records = page.len();
                let batch = inbox.accept(page, &config.filters, &format, detected);
                shared
                    .depth
                    .fetch_add(batch.pending.len(), Ordering::Relaxed);
                shared.log(
                    "info",
                    json!({
                        "event": "sync", "initial": initial, "duration_ms": duration,
                        "result": "ok", "pages": 1, "records": records, "new": batch.new,
                        "excluded": batch.excluded, "failures": failures
                    }),
                );
                failures = 0;
                last_error = None;
                for item in batch.pending {
                    if tx.send(item).is_err() {
                        return;
                    }
                }
            }
            Ok(None) => shared.log(
                "debug",
                json!({"event": "poll", "result": "unchanged", "duration_ms": duration}),
            ),
            Err(error) => {
                failures = failures.saturating_add(1);
                if last_error != Some(error.code()) || failures.is_power_of_two() {
                    shared.log(
                        "warn",
                        json!({
                            "event": "sync", "initial": initial, "duration_ms": duration,
                            "result": "error", "error": error.code(), "failures": failures,
                            "pages": 0, "records": 0, "new": 0, "excluded": 0
                        }),
                    );
                }
                last_error = Some(error.code());
            }
        }
        sleep(if failures > 0 {
            interval
        } else {
            interval.saturating_sub(start.elapsed())
        });
    }
}

fn deliver(
    shared: &Shared,
    rx: mpsc::Receiver<Notification>,
    mut send: impl FnMut(&str) -> Result<(), DeliveryError>,
    mut sleep: impl FnMut(Duration),
) {
    let mut rejected = Vec::new();
    for item in rx {
        let mut attempt = 0u32;
        loop {
            if shared.config.filters.excludes(&item.sender) {
                shared.depth.fetch_sub(1, Ordering::Relaxed);
                break;
            }
            attempt = attempt.saturating_add(1);
            match send(&item.text) {
                Ok(()) => {
                    let latency = item.detected.elapsed();
                    drop(item);
                    shared.depth.fetch_sub(1, Ordering::Relaxed);
                    shared.log(
                        "info",
                        json!({
                            "event": "delivery", "type": "sms", "result": "ok",
                            "attempt": attempt, "delivery_latency_ms": latency.as_millis()
                        }),
                    );
                    break;
                }
                Err(DeliveryError::RequestRejected) => {
                    rejected.push(item);
                    shared.depth.fetch_sub(1, Ordering::Relaxed);
                    shared.log(
                        "error",
                        json!({
                            "event": "delivery", "type": "sms", "result": "rejected",
                            "attempt": attempt, "error": DeliveryError::RequestRejected.code()
                        }),
                    );
                    break;
                }
                Err(error) => {
                    let backoff = (1u64 << (attempt - 1).min(6)).min(60);
                    let delay = match error {
                        DeliveryError::RateLimited {
                            retry_after: Some(seconds),
                        } => backoff.max(seconds),
                        _ => backoff,
                    };
                    shared.log(
                        "warn",
                        json!({
                            "event": "delivery", "type": "sms", "result": "error",
                            "attempt": attempt, "error": error.code(),
                            "retry_delay_ms": delay.saturating_mul(1000)
                        }),
                    );
                    sleep(Duration::from_secs(delay));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hilink::Sms;

    #[test]
    fn retries_hold_the_head_and_obey_rate_limit_while_queue_grows() {
        let config = Config::parse(include_str!("../config.example.toml")).unwrap();
        let mut inbox = Inbox::default();
        let format = Formatter::new(&config).unwrap();
        let page = ["excluded", "second", "first"]
            .into_iter()
            .enumerate()
            .map(|(i, name)| Sms {
                index: i as u32,
                sender: name.into(),
                content: name.into(),
                date: String::new(),
                unread: true,
            })
            .collect();
        let mut batch = inbox
            .accept(page, &config.filters, &format, Instant::now())
            .pending
            .into_iter();
        let mut shared = Shared {
            config,
            depth: AtomicUsize::new(1),
        };
        shared
            .config
            .filters
            .excluded_senders
            .push("EXCLUDED".into());
        let (tx, rx) = mpsc::channel();
        tx.send(batch.next().unwrap()).unwrap();
        let mut tx = Some(tx);
        let mut attempts = Vec::new();
        let mut waits = Vec::new();
        deliver(
            &shared,
            rx,
            |text| {
                attempts.push(text.lines().last().unwrap().to_owned());
                match attempts.len() {
                    1 => Err(DeliveryError::ChannelUnavailable),
                    2 => Err(DeliveryError::ResponseLost),
                    3 => Err(DeliveryError::RateLimited {
                        retry_after: Some(90),
                    }),
                    4..=8 => Err(DeliveryError::ChannelUnavailable),
                    _ => Ok(()),
                }
            },
            |delay| {
                waits.push(delay.as_secs());
                if let Some(tx) = tx.take() {
                    shared.depth.fetch_add(2, Ordering::Relaxed);
                    for item in batch.by_ref() {
                        tx.send(item).unwrap();
                    }
                }
            },
        );
        assert_eq!(attempts[..9], ["first"; 9]);
        assert_eq!(attempts[9..], ["second"]);
        assert_eq!(waits, [1, 2, 90, 8, 16, 32, 60, 60]);
        assert_eq!(shared.depth.load(Ordering::Relaxed), 0);
    }
}
