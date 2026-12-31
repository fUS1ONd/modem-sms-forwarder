#![forbid(unsafe_code)]

use crate::{
    Config, Secrets, hilink,
    sms::{Formatter, Inbox, Notification},
    telegram::{self, DeliveryError},
};
use jiff::Timestamp;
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
        if self.config.logging.allows(level) {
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

impl crate::Polling {
    fn full_deadline(&self, start: Instant) -> Instant {
        start + Duration::from_secs(self.full_sync_interval_secs.into())
    }

    fn next_poll(&self, start: Instant, full: Instant) -> Instant {
        full.min(start + Duration::from_secs(self.fast_interval_secs.into()))
    }
}

fn poll(shared: &Shared, tx: mpsc::Sender<Notification>, sleep: impl Fn(Duration)) {
    let config = &shared.config;
    let Some(format) = Formatter::new(config) else {
        return;
    };
    let mut full_deadline = Instant::now();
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
        let mut scan = hilink::Scan::default();
        let initial = !inbox.initialized;
        let full = initial || failures > 0 || start >= full_deadline;
        let result = if full {
            modem
                .snapshot(&mut scan, None)
                .map(|page| Some((page, Timestamp::now(), Instant::now())))
        } else {
            modem.latest().and_then(|latest| {
                if !inbox.changed(latest.as_ref()) {
                    return Ok(None);
                }
                let now = Timestamp::now();
                let detected = Instant::now();
                modem
                    .snapshot(&mut scan, inbox.latest)
                    .map(|page| Some((page, now, detected)))
            })
        };
        let duration = start.elapsed().as_millis();
        match result {
            Ok(Some((page, now, detected))) => {
                if full {
                    full_deadline = config.polling.full_deadline(start);
                }
                let records = page.len();
                let batch = inbox.accept(page, &config.filters, &format, now, detected);
                shared
                    .depth
                    .fetch_add(batch.pending.len(), Ordering::Relaxed);
                shared.log(
                    "info",
                    json!({
                        "event": "sync", "initial": initial, "duration_ms": duration,
                        "result": "ok", "pages": scan.pages, "records": records, "new": batch.new,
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
                            "pages": scan.pages, "records": scan.records, "new": 0, "excluded": 0
                        }),
                    );
                }
                last_error = Some(error.code());
            }
        }
        sleep(if failures > 0 {
            Duration::from_secs(config.polling.fast_interval_secs.into())
        } else {
            config
                .polling
                .next_poll(start, full_deadline)
                .saturating_duration_since(Instant::now())
        });
    }
}

fn deliver(
    shared: &Shared,
    rx: mpsc::Receiver<Notification>,
    mut send: impl FnMut(&str) -> Result<(), DeliveryError>,
    mut sleep: impl FnMut(Duration),
) {
    for item in rx {
        if shared.config.filters.excludes(&item.sender) {
            shared.depth.fetch_sub(1, Ordering::Relaxed);
            continue;
        }
        let mut attempt = 0u32;
        loop {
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
                    shared.depth.fetch_sub(1, Ordering::Relaxed);
                    shared.log(
                        "error",
                        json!({
                            "event": "delivery", "type": "sms", "result": "rejected",
                            "attempt": attempt, "error": DeliveryError::RequestRejected.code()
                        }),
                    );
                    drop(item);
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
    fn fast_poll_does_not_postpone_full_sync() {
        let mut polling = crate::Polling::default();
        let start = Instant::now();
        let deadline = polling.full_deadline(start);
        assert_eq!(deadline - start, Duration::from_secs(300));
        polling.fast_interval_secs = 7;
        let mut now = start;
        for _ in 0..42 {
            now = polling.next_poll(now, deadline);
        }
        assert_eq!(now - start, Duration::from_secs(294));
        assert_eq!(polling.next_poll(now, deadline), deadline);
    }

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
        let now = "2026-03-01T10:00:00Z".parse().unwrap();
        let mut batch = inbox
            .accept(page, &config.filters, &format, now, Instant::now())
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
