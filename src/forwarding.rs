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
        move || {
            // При потере сессии повторяем весь обход после паузы.
            let modem = hilink::Client::new(
                &poller.config.modem.base_url,
                Duration::from_secs(2),
                Duration::from_secs(5),
                None,
            );
            poll(&poller, tx, modem, Instant::now, |delay| {
                thread::sleep(delay);
                true
            })
        },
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

fn poll(
    shared: &Shared,
    tx: mpsc::Sender<Notification>,
    mut modem: hilink::Client<'_>,
    clock: impl Fn() -> Instant,
    mut wait: impl FnMut(Duration) -> bool,
) {
    let config = &shared.config;
    let Some(format) = Formatter::new(config) else {
        return;
    };
    let mut full_deadline = clock();
    let mut inbox = Inbox::default();
    let mut failures = 0u64;
    let mut last_error = None;
    loop {
        let start = clock();
        let mut scan = hilink::Scan::default();
        let initial = !inbox.initialized;
        let full = initial || failures > 0 || start >= full_deadline;
        let result = if full {
            modem
                .snapshot(&mut scan, None)
                .map(|page| Some((page, Timestamp::now(), clock())))
        } else {
            modem.latest().and_then(|latest| {
                if !inbox.changed(latest.as_ref()) {
                    return Ok(None);
                }
                let now = Timestamp::now();
                let detected = clock();
                modem
                    .snapshot(&mut scan, inbox.latest())
                    .map(|page| Some((page, now, detected)))
            })
        };
        let duration = clock().duration_since(start).as_millis();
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
        let delay = if failures > 0 {
            Duration::from_secs(config.polling.fast_interval_secs.into())
        } else {
            config
                .polling
                .next_poll(start, full_deadline)
                .saturating_duration_since(clock())
        };
        if !wait(delay) {
            return;
        }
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

#[cfg(test)]
#[path = "../tests/support/modem.rs"]
mod modem;

#[cfg(test)]
mod poll_tests {
    use super::*;
    use std::cell::Cell;

    const SESSION: &str =
        "<response><SesInfo>MARK_session</SesInfo><TokInfo>MARK_token</TokInfo></response>";

    fn count(n: usize) -> String {
        format!("<response><LocalInbox>{n}</LocalInbox></response>")
    }

    fn sms(i: usize, status: u8) -> String {
        format!(
            "<Message><Index>{i}</Index><Phone>example</Phone><Smstat>{status}</Smstat><Content>item-{i}</Content></Message>"
        )
    }

    fn page(rows: &[String]) -> String {
        format!(
            "<response><Count>{}</Count><Messages>{}</Messages></response>",
            rows.len(),
            rows.concat()
        )
    }

    fn run(responses: &[&str], depths: &[usize]) -> (Vec<Notification>, Vec<modem::Request>) {
        let mut observations = Vec::new();
        let result = modem::simulate(responses, |url| {
            let mut config = Config::parse(include_str!("../config.example.toml")).unwrap();
            config.polling.fast_interval_secs = 60;
            let shared = Shared {
                config,
                depth: AtomicUsize::new(0),
            };
            let (tx, rx) = mpsc::channel();
            let clock = Cell::new(Instant::now());

            let client = hilink::Client::new(
                url,
                Duration::from_secs(1),
                Duration::from_millis(500),
                None,
            );
            poll(
                &shared,
                tx,
                client,
                || clock.get(),
                |delay| {
                    observations.push((delay, shared.depth.load(Ordering::Relaxed)));
                    clock.set(clock.get() + delay);
                    observations.len() < depths.len()
                },
            );
            rx.into_iter().collect()
        });
        assert_eq!(observations.len(), depths.len());
        for (observed, depth) in observations.into_iter().zip(depths) {
            assert_eq!(observed, (Duration::from_secs(60), *depth));
        }
        result
    }

    #[test]
    fn fast_catchup_at_120s_keeps_full_sync_at_300s() {
        let old = page(&[sms(1, 1)]);
        let head = page(&[sms(2, 1)]);
        let caught = page(&[sms(2, 1), sms(1, 1)]);
        let full = page(&[sms(2, 1), sms(3, 1), sms(1, 1)]);
        let (items, requests) = run(
            &[
                SESSION,
                &count(1),
                &old,
                &old,
                &head,
                &count(2),
                &caught,
                &head,
                &head,
                &count(3),
                &full,
            ],
            &[0, 0, 1, 1, 1, 2],
        );
        assert_eq!(requests.len(), 11);
        for i in [3, 4, 7, 8] {
            assert!(requests[i].body.contains("<ReadCount>1</ReadCount>"));
        }
        assert!(requests[9].line.contains("sms-count"));
        assert!(requests[10].body.contains("<ReadCount>50</ReadCount>"));
        assert!(requests[10].headers.contains("MARK_next9"));
        assert!(items[0].text.ends_with("item-2"));
        assert!(items[1].text.ends_with("item-3"));
    }

    #[test]
    fn failed_catchup_preserves_pending_and_read_history_until_full_recovery() {
        let known = page(&[sms(2, 1), sms(1, 0)]);
        let head = page(&[sms(52, 1)]);
        let first = page(&(3..=52).rev().map(|i| sms(i, 1)).collect::<Vec<_>>());
        let shifted = page(&(4..=53).rev().map(|i| sms(i, 1)).collect::<Vec<_>>());
        let recovered = page(&[sms(52, 1), sms(2, 1), sms(1, 0)]);
        let (items, requests) = run(
            &[
                SESSION,
                &count(2),
                &known,
                &head,
                &count(52),
                &first,
                &known,
                &shifted,
                &count(52),
                &first,
                "<response><Count>2</Count>",
                &count(52),
                &first,
                "<error><code>125002</code></error>",
                SESSION,
                &count(52),
                &first,
                "STALL",
                &count(3),
                &recovered,
            ],
            &[1, 1, 1, 1, 1, 2],
        );
        assert_eq!(requests.len(), 20);
        assert!(requests[3].body.contains("<ReadCount>1</ReadCount>"));
        for i in [6, 10, 13, 17] {
            assert!(requests[i].body.contains("<PageIndex>2</PageIndex>"));
        }
        assert!(requests[7].body.contains("<PageIndex>1</PageIndex>"));
        assert!(requests[14].line.contains("SesTokInfo"));
        assert_eq!(items.len(), 2);
        assert!(items[0].text.ends_with("item-1"));
        assert!(items[1].text.ends_with("item-52"));
    }

    #[test]
    fn short_second_page_cannot_finish_initialization() {
        let first = page(&(3..=52).rev().map(|i| sms(i, 0)).collect::<Vec<_>>());
        let short = page(&[sms(2, 0)]);
        let valid = page(&[sms(2, 1), sms(1, 0)]);
        let (items, requests) = run(
            &[SESSION, &count(52), &first, &short, &count(2), &valid],
            &[0, 1],
        );
        assert!(requests[4].line.contains("sms-count"));
        assert_eq!(items.len(), 1);
        assert!(items[0].text.ends_with("item-1"));
    }

    #[test]
    fn chronology_spans_pages_unless_any_date_is_unreliable() {
        for unreliable in [false, true] {
            let rows: Vec<_> = (1..=51)
                .rev()
                .map(|i| {
                    let date = match i {
                        1 => "2025-01-03 00:00:00",
                        51 => "2025-01-01 00:00:00",
                        20 if unreliable => "unknown",
                        _ => "2025-01-02 00:00:00",
                    };
                    sms(i, 0).replace("</Message>", &format!("<Date>{date}</Date></Message>"))
                })
                .collect();
            let first = page(&rows[..50]);
            let second = page(&rows[50..]);
            let (items, _) = run(
                &[SESSION, &count(51), &first, &second, &first, &second],
                &[51],
            );
            let mut expected: Vec<_> = (1..=51).collect();
            if !unreliable {
                expected.swap(0, 50);
            }
            assert_eq!(items.len(), 51);
            for (item, index) in items.iter().zip(expected) {
                assert!(item.text.ends_with(&format!("item-{index}")));
            }
        }
    }
}
