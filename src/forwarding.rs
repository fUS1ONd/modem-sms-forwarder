#![forbid(unsafe_code)]

use crate::{
    Config, Secrets, hilink,
    sms::{Formatter, Inbox, Notification},
    telegram::{self, DeliveryError, OutgoingMarkup, service_notice},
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

enum Outgoing {
    Sms(Notification),
    Outage(crate::outage::Notice),
    Notice {
        kind: &'static str,
        text: String,
        markup: Option<OutgoingMarkup>,
    },
}

impl Outgoing {
    fn attempt(
        &self,
        format: &Formatter,
        send: &mut impl FnMut(&str, Option<&OutgoingMarkup>) -> Result<(), DeliveryError>,
    ) -> Option<(&'static str, Result<(), DeliveryError>)> {
        match self {
            Self::Sms(item) => Some(("sms", send(&item.text, item.markup.as_ref()))),
            Self::Notice { kind, text, markup } => Some((kind, send(text, markup.as_ref()))),
            Self::Outage(notice) => {
                let (kind, text, markup) = notice.message(format)?;
                let result = send(&text, Some(&markup));
                if matches!(result, Ok(()) | Err(DeliveryError::RequestRejected)) {
                    notice.finish(kind, result.is_ok());
                }
                Some((kind.code(), result))
            }
        }
    }
}

struct Shared {
    config: Config,
    depth: AtomicUsize,
}

impl Shared {
    fn log(&self, level: &str, mut event: Value) {
        if self.config.logging.allows(level) {
            event["level"] = level.into();
            // Для recovery важна глубина при восстановлении, пока отправка сводки ещё не задержала очередь.
            if event["queue_depth"].is_null() {
                event["queue_depth"] = self.depth.load(Ordering::Relaxed).into();
            }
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
            poll(&poller, tx, modem, Instant::now, Timestamp::now, |delay| {
                thread::sleep(delay);
                true
            })
        },
        move || {
            let Ok(mut client) = telegram::Client::new(&shared.config.telegram, &secrets) else {
                return;
            };
            deliver(
                &shared,
                rx,
                |text, markup| client.send_with_markup(text, markup),
                Instant::now,
                thread::sleep,
            )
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
    tx: mpsc::Sender<Outgoing>,
    mut modem: hilink::Client<'_>,
    clock: impl Fn() -> Instant,
    wall: impl Fn() -> Timestamp,
    mut wait: impl FnMut(Duration) -> bool,
) {
    let config = &shared.config;
    let Some(format) = Formatter::new(config) else {
        return;
    };
    let mut full_deadline = clock();
    let mut inbox = Inbox::default();
    let mut memory = crate::memory::Monitor::default();
    let mut failures = 0u64;
    let mut last_error = None;
    let mut outage = crate::outage::Monitor::default();
    loop {
        let start = clock();
        let mut scan = hilink::Scan::default();
        let initial = !inbox.initialized;
        let full = initial || start >= full_deadline;
        let result = (|| {
            let changed = full || inbox.changed(modem.latest()?.as_ref());
            let detected = (wall(), clock());
            let counts = modem.counts()?;
            if !changed {
                return Ok((counts, None));
            }
            let boundary = if full { None } else { inbox.latest() };
            let page = modem.snapshot(counts.local, &mut scan, boundary)?;
            let (now, detected) = if full { (wall(), clock()) } else { detected };
            Ok::<_, hilink::Error>((counts, Some((page, now, detected))))
        })();
        let duration = clock().duration_since(start).as_millis();
        let error = result.as_ref().err().copied();
        let counts = match result {
            Ok((counts, Some((page, now, detected)))) => {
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
                    if tx.send(Outgoing::Sms(item)).is_err() {
                        return;
                    }
                }
                Some(counts)
            }
            Ok((counts, None)) => {
                shared.log(
                    "debug",
                    json!({"event": "poll", "result": "unchanged", "duration_ms": duration}),
                );
                Some(counts)
            }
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
                None
            }
        };
        if let Some(counts) = counts {
            let notices = memory.observe(counts, &config.monitoring, |event| {
                shared.log("info", event)
            });
            let sim_tail = format!("(SIM {})", format.suffix());
            for (kind, title, action) in notices {
                let (text, markup) = service_notice(&title, Some(action), Some(&sim_tail));
                if tx
                    .send(Outgoing::Notice {
                        kind,
                        text,
                        markup: Some(markup),
                    })
                    .is_err()
                {
                    return;
                }
            }
        }
        let status = match error {
            Some(error) => Err(error),
            None => modem.status(),
        };
        let failed = status.is_err();
        if let Some(notice) = outage.observe(
            status,
            clock(),
            wall(),
            &config.monitoring,
            |level, event| shared.log(level, event),
        ) && tx.send(Outgoing::Outage(notice)).is_err()
        {
            return;
        }
        let delay = if failed {
            full_deadline = start;
            Duration::from_secs(config.polling.fast_interval_secs.into())
        } else {
            config
                .polling
                .next_poll(start, full_deadline)
                .saturating_duration_since(clock())
        };
        if !wait(outage.next_delay(clock(), delay)) {
            return;
        }
    }
}

fn notice(
    shared: &Shared,
    send: &mut impl FnMut(&str, Option<&OutgoingMarkup>) -> Result<(), DeliveryError>,
    sleep: &mut impl FnMut(Duration),
    text: &str,
    markup: Option<&OutgoingMarkup>,
    mut event: Value,
) {
    // Сводка и предупреждение об отклонении не открывают новый инцидент, но лимит действует и для следующей SMS.
    let result = send(text, markup);
    event["attempt"] = 1.into();
    event["result"] = if result.is_ok() { "ok" } else { "error" }.into();
    if let Err(error) = result {
        event["error"] = error.code().into();
    }
    let delay = match result {
        Err(DeliveryError::RateLimited { retry_after }) => retry_after.unwrap_or(1).max(1),
        _ => 0,
    };
    if delay > 0 {
        event["retry_delay_ms"] = delay.saturating_mul(1000).into();
    }
    shared.log(if result.is_ok() { "info" } else { "warn" }, event);
    if delay > 0 {
        sleep(Duration::from_secs(delay));
    }
}

fn deliver(
    shared: &Shared,
    rx: mpsc::Receiver<Outgoing>,
    mut send: impl FnMut(&str, Option<&OutgoingMarkup>) -> Result<(), DeliveryError>,
    clock: impl Fn() -> Instant,
    mut sleep: impl FnMut(Duration),
) {
    let Some(format) = Formatter::new(&shared.config) else {
        return;
    };
    // Храним отклонённые SMS отдельно до остановки, чтобы они не блокировали очередь и не попали на диск.
    let mut rejected = Vec::new();
    let mut outage = None;
    for outgoing in rx {
        if let Outgoing::Sms(item) = &outgoing
            && shared.config.filters.excludes(&item.sender)
        {
            shared.depth.fetch_sub(1, Ordering::Relaxed);
            continue;
        }
        let mut attempt = 0u32;
        let mut last_failure = None;
        while let Some((kind, result)) = outgoing.attempt(&format, &mut send) {
            attempt = attempt.saturating_add(1);
            match result {
                result @ (Ok(()) | Err(DeliveryError::RequestRejected)) => {
                    let confirmed = clock();
                    let depth = match &outgoing {
                        Outgoing::Sms(_) => shared.depth.fetch_sub(1, Ordering::Relaxed) - 1,
                        _ => shared.depth.load(Ordering::Relaxed),
                    };
                    let recovery = outage.take().map(|start| confirmed.duration_since(start));
                    let is_report = matches!(outgoing, Outgoing::Outage(_));
                    if result.is_ok() {
                        let mut event = json!({
                            "event": "delivery", "type": kind, "result": "ok", "attempt": attempt
                        });
                        if let Outgoing::Sms(item) = &outgoing {
                            event["delivery_latency_ms"] =
                                json!(confirmed.duration_since(item.detected).as_millis());
                        }
                        drop(outgoing);
                        shared.log("info", event);
                    } else {
                        let event = json!({
                            "event": "delivery", "type": kind, "result": "rejected",
                            "attempt": attempt, "error": DeliveryError::RequestRejected.code()
                        });
                        if let Outgoing::Sms(item) = outgoing {
                            shared.log("error", event);
                            rejected.push(item);
                            let sim_tail = format!("(SIM {})", format.suffix());
                            let (warning, warning_markup) = service_notice(
                                "Telegram отклонил SMS",
                                Some("Прочтите её в ящике модема"),
                                Some(&sim_tail),
                            );
                            notice(
                                shared,
                                &mut send,
                                &mut sleep,
                                &warning,
                                Some(&warning_markup),
                                json!({
                                    "event":"delivery", "type":"rejection_warning"
                                }),
                            );
                        } else {
                            shared.log("warn", event);
                        }
                    }
                    if let Some(duration) = recovery {
                        if is_report {
                            // Повтор служебной отправки уже сообщает актуальный исход инцидента.
                            shared.log(
                                "info",
                                json!({
                                    "event":"recovery", "component":"delivery", "type":kind,
                                    "duration_ms":duration.as_millis(), "queue_depth":depth,
                                    "result": if result.is_ok() { "ok" } else { "rejected" }
                                }),
                            );
                            break;
                        }
                        let tail = format!("Пауза {}", Formatter::duration(duration));
                        let (summary, summary_markup) =
                            service_notice("Доставка в Telegram восстановлена", None, Some(&tail));
                        notice(
                            shared,
                            &mut send,
                            &mut sleep,
                            &summary,
                            Some(&summary_markup),
                            json!({
                                "event":"recovery", "type":"delivery_summary",
                                "duration_ms":duration.as_millis(),
                                "queue_depth":depth
                            }),
                        );
                    }
                    break;
                }
                Err(error) => {
                    let failed = clock();
                    let start = *outage.get_or_insert(failed);
                    let backoff = (1u64 << (attempt - 1).min(6)).min(60);
                    let delay = match error {
                        DeliveryError::RateLimited {
                            retry_after: Some(seconds),
                        } => backoff.max(seconds),
                        _ => backoff,
                    };
                    if last_failure != Some((error, delay)) || attempt.is_power_of_two() {
                        shared.log(
                            "warn",
                            json!({
                                "event": "delivery", "type": kind, "result": "error",
                                "attempt": attempt, "error": error.code(),
                                "duration_ms":failed.duration_since(start).as_millis(),
                                "retry_delay_ms": delay.saturating_mul(1000)
                            }),
                        );
                    }
                    last_failure = Some((error, delay));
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
    fn rejected_notice_closes_outage_without_recursive_warning() {
        let shared = Shared {
            config: Config::parse(include_str!("../config.example.toml")).unwrap(),
            depth: AtomicUsize::new(0),
        };
        let (tx, rx) = mpsc::channel();
        for text in ["first", "second"] {
            tx.send(Outgoing::Notice {
                kind: "memory",
                text: text.into(),
                markup: None,
            })
            .unwrap();
        }
        drop(tx);
        let now = std::cell::Cell::new(Instant::now());
        let mut sent = Vec::new();
        deliver(
            &shared,
            rx,
            |text, markup| {
                if text.contains("восстановлена") {
                    assert!(markup.is_some());
                } else {
                    assert!(markup.is_none());
                }
                sent.push(text.to_owned());
                match sent.len() {
                    1 => Err(DeliveryError::ChannelUnavailable),
                    2 => Err(DeliveryError::ResponseLost),
                    3 => Err(DeliveryError::RequestRejected),
                    _ => Ok(()),
                }
            },
            || now.get(),
            |delay| now.set(now.get() + delay),
        );
        assert_eq!(sent.len(), 5);
        assert_eq!(sent[..3], ["first"; 3]);
        assert!(sent[3].contains("восстановлена") && sent[3].contains("Пауза 3 с"));
        assert_eq!(sent[4], "second");
        assert_eq!(shared.depth.load(Ordering::Relaxed), 0);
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
        tx.send(Outgoing::Sms(batch.next().unwrap())).unwrap();
        let mut tx = Some(tx);
        let mut attempts = Vec::new();
        let mut waits = Vec::new();
        let clock = std::cell::Cell::new(Instant::now());
        deliver(
            &shared,
            rx,
            |text, _markup| {
                let line = if text.contains("восстановлена") {
                    text.lines().last()
                } else {
                    text.lines().next()
                };
                attempts.push(line.unwrap().to_owned());
                match attempts.len() {
                    1 => Err(DeliveryError::ChannelUnavailable),
                    2 => Err(DeliveryError::ResponseLost),
                    3 => Err(DeliveryError::RateLimited {
                        retry_after: Some(90),
                    }),
                    4..=8 => Err(DeliveryError::ChannelUnavailable),
                    10 => Err(DeliveryError::ResponseLost),
                    _ => Ok(()),
                }
            },
            || clock.get(),
            |delay| {
                clock.set(clock.get() + delay);
                waits.push(delay.as_secs());
                if let Some(tx) = tx.take() {
                    shared.depth.fetch_add(2, Ordering::Relaxed);
                    for item in batch.by_ref() {
                        tx.send(Outgoing::Sms(item)).unwrap();
                    }
                }
            },
        );
        assert_eq!(attempts[..9], ["first"; 9]);
        assert!(attempts[9].contains("Пауза 4 мин 29 с"));
        assert_eq!(attempts[10..], ["second"]);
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

    const STATUS: &str = "404 Not Found\n";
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
            config.monitoring.outage_alert_delay_secs = 300;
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
                Timestamp::now,
                |delay| {
                    observations.push((delay, shared.depth.load(Ordering::Relaxed)));
                    clock.set(clock.get() + delay);
                    observations.len() < depths.len()
                },
            );
            rx.into_iter()
                .map(|item| match item {
                    Outgoing::Sms(sms) => sms,
                    Outgoing::Notice { .. } | Outgoing::Outage(_) => {
                        panic!("неожиданное уведомление")
                    }
                })
                .collect()
        });
        assert_eq!(observations.len(), depths.len());
        for (observed, depth) in observations.into_iter().zip(depths) {
            assert_eq!(observed, (Duration::from_secs(60), *depth));
        }
        result
    }

    #[test]
    fn lost_response_preserves_read_and_removed_sms_only_until_restart() {
        let initial = page(&[sms(1, 0)]);
        let latest = page(&[sms(3, 0)]);
        let changed = page(&[sms(3, 0), sms(2, 1)]);
        let (pending, _) = run(
            &[
                SESSION,
                &count(1),
                &initial,
                STATUS,
                &latest,
                &count(2),
                &changed,
                STATUS,
                &latest,
                &count(2),
                STATUS,
            ],
            &[1, 3, 3],
        );
        let (restarted, _) = run(&[SESSION, &count(2), &changed, STATUS], &[1]);
        for (items, expected) in [
            (pending, vec!["item-1", "item-1", "item-2", "item-3"]),
            (restarted, vec!["item-3"]),
        ] {
            let shared = Shared {
                config: Config::parse(include_str!("../config.example.toml")).unwrap(),
                depth: AtomicUsize::new(items.len()),
            };
            let (tx, rx) = mpsc::channel();
            let clock = Cell::new(items.last().unwrap().detected);
            let retry = items.len() > 1;
            for item in items {
                tx.send(Outgoing::Sms(item)).unwrap();
            }
            drop(tx);
            let mut messages = Vec::new();
            let mut summaries = 0;
            deliver(
                &shared,
                rx,
                |text, _markup| {
                    if let Some((body, _)) = text.split_once("\n\n") {
                        messages.push(body.to_owned());
                        if retry && messages.len() == 1 {
                            return Err(DeliveryError::ResponseLost);
                        }
                    } else {
                        summaries += 1;
                        assert!(text.contains("восстановлена") && text.contains("Пауза 1 с"));
                    }
                    Ok(())
                },
                || clock.get(),
                |delay| clock.set(clock.get() + delay),
            );
            assert_eq!(messages, expected);
            assert_eq!(summaries, usize::from(retry));
        }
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
                STATUS,
                &old,
                &count(1),
                STATUS,
                &head,
                &count(2),
                &caught,
                STATUS,
                &head,
                &count(2),
                STATUS,
                &head,
                &count(2),
                STATUS,
                &count(3),
                &full,
                STATUS,
            ],
            &[0, 0, 1, 1, 1, 2],
        );
        assert_eq!(requests.len(), 20);
        for i in [3, 6, 10, 13, 16, 19] {
            assert!(requests[i].line.contains("monitoring/status"));
        }
        for i in [4, 7, 11, 14] {
            assert!(requests[i].body.contains("<ReadCount>1</ReadCount>"));
        }
        for i in [1, 5, 8, 12, 15, 17] {
            assert!(requests[i].line.contains("sms-count"));
        }
        assert!(requests[18].body.contains("<ReadCount>50</ReadCount>"));
        assert!(requests[18].headers.contains("MARK_next15"));
        assert!(items[0].text.starts_with("item-2\n\n"));
        assert!(items[1].text.starts_with("item-3\n\n"));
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
                STATUS,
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
                STATUS,
            ],
            &[1, 1, 1, 1, 1, 2],
        );
        assert_eq!(requests.len(), 22);
        assert!(requests[4].body.contains("<ReadCount>1</ReadCount>"));
        for i in [7, 11, 14, 18] {
            assert!(requests[i].body.contains("<PageIndex>2</PageIndex>"));
        }
        assert!(requests[8].body.contains("<PageIndex>1</PageIndex>"));
        assert!(requests[15].line.contains("SesTokInfo"));
        assert_eq!(items.len(), 2);
        assert!(items[0].text.starts_with("item-1\n\n"));
        assert!(items[1].text.starts_with("item-52\n\n"));
    }

    #[test]
    fn short_second_page_cannot_finish_initialization() {
        let first = page(&(3..=52).rev().map(|i| sms(i, 0)).collect::<Vec<_>>());
        let short = page(&[sms(2, 0)]);
        let valid = page(&[sms(2, 1), sms(1, 0)]);
        let (items, requests) = run(
            &[
                SESSION,
                &count(52),
                &first,
                &short,
                &count(2),
                &valid,
                STATUS,
            ],
            &[0, 1],
        );
        assert!(requests[4].line.contains("sms-count"));
        assert_eq!(items.len(), 1);
        assert!(items[0].text.starts_with("item-1\n\n"));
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
                &[
                    SESSION,
                    &count(51),
                    &first,
                    &second,
                    &first,
                    &second,
                    STATUS,
                ],
                &[51],
            );
            let mut expected: Vec<_> = (1..=51).collect();
            if !unreliable {
                expected.swap(0, 50);
            }
            assert_eq!(items.len(), 51);
            for (item, index) in items.iter().zip(expected) {
                assert!(item.text.starts_with(&format!("item-{index}\n\n")));
            }
        }
    }
}

#[cfg(test)]
#[path = "outage_tests.rs"]
mod outage_tests;
