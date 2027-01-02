#![forbid(unsafe_code)]

use crate::{
    Config, Secrets, hilink,
    sms::{Formatter, Inbox, Notification},
    telegram::{self, DeliveryError, DeliveryOutcome, OutgoingMarkup, service_notice},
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
        send: &mut impl FnMut(
            Option<i64>,
            &str,
            Option<&OutgoingMarkup>,
        ) -> Result<DeliveryOutcome, DeliveryError>,
    ) -> Option<(&'static str, Result<DeliveryOutcome, DeliveryError>)> {
        match self {
            Self::Sms(item) => {
                let target = item.message_slot.as_ref().and_then(|s| s.get().copied());
                let kind = if target.is_some() { "sms_edit" } else { "sms" };
                let result = send(target, &item.text, item.markup.as_ref());
                if let (Some(slot), Ok(DeliveryOutcome::Sent(Some(id)))) =
                    (&item.message_slot, &result)
                {
                    let _ = slot.set(*id);
                }
                Some((kind, result))
            }
            Self::Notice { kind, text, markup } => Some((kind, send(None, text, markup.as_ref()))),
            Self::Outage(notice) => {
                let (kind, text, markup) = notice.message(format)?;
                let result = send(None, &text, Some(&markup));
                if matches!(result, Ok(_) | Err(DeliveryError::RequestRejected)) {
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
    #[cfg(test)]
    events: std::sync::Mutex<Vec<Value>>,
}

impl Shared {
    fn new(config: Config, depth: usize) -> Self {
        Self {
            config,
            depth: AtomicUsize::new(depth),
            #[cfg(test)]
            events: std::sync::Mutex::new(Vec::new()),
        }
    }

    fn log(&self, level: &str, mut event: Value) {
        if self.config.logging.allows(level) {
            event["level"] = level.into();
            // Для recovery важна глубина при восстановлении, пока отправка сводки ещё не задержала очередь.
            if event["queue_depth"].is_null() {
                event["queue_depth"] = self.depth.load(Ordering::Relaxed).into();
            }
            #[cfg(test)]
            self.events.lock().unwrap().push(event.clone());
            eprintln!("{event}");
        }
    }
}

pub fn tasks(config: Config, secrets: Secrets) -> (impl FnOnce(), impl FnOnce()) {
    let (tx, rx) = mpsc::channel();
    let shared = Arc::new(Shared::new(config, 0));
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
                |id, text, markup| client.deliver(id, text, markup),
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
        let watch = inbox.is_watching_multipart(start);
        let result = (|| {
            let changed = full || watch || inbox.changed(modem.latest()?.as_ref());
            let detected = (wall(), clock());
            let counts = modem.counts()?;
            if !changed {
                return Ok((counts, None));
            }
            let boundary = if full || watch { None } else { inbox.latest() };
            let page = modem.snapshot(counts.local, &mut scan, boundary)?;
            let (now, detected) = if full || watch {
                (wall(), clock())
            } else {
                detected
            };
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
                let complete_snapshot = full
                    || watch
                    || (records == counts.local as usize
                        && (records == 0 || !records.is_multiple_of(hilink::PAGE_SIZE)));
                let batch = inbox.accept(
                    page,
                    complete_snapshot,
                    &config.filters,
                    &format,
                    now,
                    detected,
                );
                shared
                    .depth
                    .fetch_add(batch.pending.len(), Ordering::Relaxed);
                if !full && watch && batch.new == 0 {
                    shared.log(
                        "debug",
                        json!({"event": "poll", "result": "unchanged", "duration_ms": duration}),
                    );
                } else {
                    shared.log(
                        "info",
                        json!({
                            "event": "sync", "initial": initial, "duration_ms": duration,
                            "result": "ok", "pages": scan.pages, "records": records, "new": batch.new,
                            "excluded": batch.excluded, "failures": failures
                        }),
                    );
                }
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
    send: &mut impl FnMut(
        Option<i64>,
        &str,
        Option<&OutgoingMarkup>,
    ) -> Result<DeliveryOutcome, DeliveryError>,
    sleep: &mut impl FnMut(Duration),
    text: &str,
    markup: Option<&OutgoingMarkup>,
    mut event: Value,
) {
    // Сводка и предупреждение об отклонении не открывают новый инцидент, но лимит действует и для следующей SMS.
    let result = send(None, text, markup);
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
    mut send: impl FnMut(
        Option<i64>,
        &str,
        Option<&OutgoingMarkup>,
    ) -> Result<DeliveryOutcome, DeliveryError>,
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
                result @ (Ok(_) | Err(DeliveryError::RequestRejected)) => {
                    let confirmed = clock();
                    let depth = match &outgoing {
                        Outgoing::Sms(_) => shared.depth.fetch_sub(1, Ordering::Relaxed) - 1,
                        _ => shared.depth.load(Ordering::Relaxed),
                    };
                    let recovery = outage.take().map(|start| confirmed.duration_since(start));
                    let is_report = matches!(outgoing, Outgoing::Outage(_));
                    match result {
                        Ok(DeliveryOutcome::Sent(_) | DeliveryOutcome::Edited) => {
                            let mut event = json!({
                                "event": "delivery", "type": kind, "result": "ok", "attempt": attempt
                            });
                            if let Outgoing::Sms(item) = &outgoing {
                                event["delivery_latency_ms"] =
                                    json!(confirmed.duration_since(item.detected).as_millis());
                            }
                            drop(outgoing);
                            shared.log("info", event);
                        }
                        Ok(DeliveryOutcome::TargetUnavailable) => {
                            drop(outgoing);
                            shared.log(
                                "warn",
                                json!({
                                    "event": "delivery", "type": kind, "result": "skipped",
                                    "reason": "edit_target_unavailable", "attempt": attempt
                                }),
                            );
                        }
                        Err(_) => {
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
        let shared = Shared::new(
            Config::parse(include_str!("../config.example.toml")).unwrap(),
            0,
        );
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
            |target, text, markup| {
                assert!(target.is_none());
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
                    _ => Ok(DeliveryOutcome::Sent(None)),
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
                sms_type: None,
            })
            .collect();
        let now = "2026-03-01T10:00:00Z".parse().unwrap();
        let mut batch = inbox
            .accept(page, true, &config.filters, &format, now, Instant::now())
            .pending
            .into_iter();
        let mut shared = Shared::new(config, 1);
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
            |target, text, _markup| {
                assert!(target.is_none());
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
                    _ => Ok(DeliveryOutcome::Sent(None)),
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

    fn run_poll_events(
        fast_interval_secs: u32,
        full_sync_interval_secs: u32,
        debug_logs: bool,
        responses: &[&str],
        steps: usize,
        mut on_wait: impl FnMut(Duration, usize),
    ) -> (Vec<Notification>, Vec<modem::Request>, Vec<Value>) {
        let mut observed = 0;
        let ((items, events), requests) = modem::simulate(responses, |url| {
            let mut config = Config::parse(include_str!("../config.example.toml")).unwrap();
            config.polling.fast_interval_secs = fast_interval_secs;
            config.polling.full_sync_interval_secs = full_sync_interval_secs;
            config.monitoring.outage_alert_delay_secs = 300;
            if debug_logs {
                config.logging.level = "debug".into();
            }
            let shared = Shared::new(config, 0);
            let (tx, rx) = mpsc::channel();
            let clock = Cell::new(Instant::now());
            let base_wall: Timestamp = "2026-03-01T10:00:00Z".parse().unwrap();
            let start = clock.get();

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
                || base_wall + clock.get().duration_since(start),
                |delay| {
                    on_wait(delay, shared.depth.load(Ordering::Relaxed));
                    observed += 1;
                    clock.set(clock.get() + delay);
                    observed < steps
                },
            );
            let items = rx
                .into_iter()
                .map(|item| match item {
                    Outgoing::Sms(sms) => sms,
                    Outgoing::Notice { .. } | Outgoing::Outage(_) => {
                        panic!("неожиданное уведомление")
                    }
                })
                .collect();
            let events = shared.events.into_inner().unwrap();
            (items, events)
        });
        (items, requests, events)
    }

    fn run_poll(
        fast_interval_secs: u32,
        full_sync_interval_secs: u32,
        responses: &[&str],
        steps: usize,
        on_wait: impl FnMut(Duration, usize),
    ) -> (Vec<Notification>, Vec<modem::Request>) {
        let (items, requests, _) = run_poll_events(
            fast_interval_secs,
            full_sync_interval_secs,
            false,
            responses,
            steps,
            on_wait,
        );
        (items, requests)
    }

    fn run(responses: &[&str], depths: &[usize]) -> (Vec<Notification>, Vec<modem::Request>) {
        let mut observations = Vec::new();
        let result = run_poll(60, 300, responses, depths.len(), |delay, depth| {
            observations.push((delay, depth));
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
            let shared = Shared::new(
                Config::parse(include_str!("../config.example.toml")).unwrap(),
                items.len(),
            );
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
                |target, text, _markup| {
                    assert!(target.is_none());
                    if let Some((body, _)) = text.split_once("\n\n") {
                        messages.push(body.to_owned());
                        if retry && messages.len() == 1 {
                            return Err(DeliveryError::ResponseLost);
                        }
                    } else {
                        summaries += 1;
                        assert!(text.contains("восстановлена") && text.contains("Пауза 1 с"));
                    }
                    Ok(DeliveryOutcome::Sent(None))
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

    fn sms_typed(index: u32, status: u8, date: &str, content: &str, sms_type: u32) -> String {
        format!(
            "<Message><Index>{index}</Index><Phone>example</Phone><Smstat>{status}</Smstat><Date>{date}</Date><Content>{content}</Content><SmsType>{sms_type}</SmsType></Message>"
        )
    }

    fn same_slot(a: &Notification, b: &Notification) -> bool {
        Arc::ptr_eq(
            a.message_slot.as_ref().unwrap(),
            b.message_slot.as_ref().unwrap(),
        )
    }

    #[test]
    fn multipart_poll_and_deliver_edits_single_telegram_message() {
        let p1 = "а".repeat(67);
        let p2 = format!("{p1}{}", "б".repeat(67));
        let p3 = format!("{p2}{}", "в".repeat(67));
        let p4 = format!("{p3}финал");
        let empty = page(&[]);
        let s1 = page(&[sms_typed(10, 0, "2026-03-01 13:00:00", &p1, 2)]);
        let s2 = page(&[sms_typed(10, 0, "2026-03-01 13:00:00", &p2, 2)]);
        let single = sms_typed(11, 0, "2026-03-01 13:00:02", "обычная", 1);
        let s2_under_single = page(&[
            single.clone(),
            sms_typed(10, 0, "2026-03-01 13:00:00", &p2, 2),
        ]);
        let s3_under_single = page(&[
            single.clone(),
            sms_typed(10, 0, "2026-03-01 13:00:00", &p3, 2),
        ]);
        let s4_under_single = page(&[single, sms_typed(10, 0, "2026-03-01 13:00:00", &p4, 2)]);

        // На тиках 2..6 действует 5-секундное окно полного снимка без latest();
        // на тике 7 (14 с) возврат к ReadCount=1; на тике 8 (16 с) полная сверка находит 4-ю часть.
        let (items, requests) = run_poll(
            2,
            16,
            &[
                SESSION,
                &count(0),
                &empty,
                STATUS,
                &s1,
                &count(1),
                &s1,
                STATUS,
                &count(1),
                &s2,
                STATUS,
                &count(2),
                &s2_under_single,
                STATUS,
                &count(2),
                &s3_under_single,
                STATUS,
                &count(2),
                &s3_under_single,
                STATUS,
                &count(2),
                &s3_under_single,
                STATUS,
                &page(&[sms_typed(11, 0, "2026-03-01 13:00:02", "обычная", 1)]),
                &count(2),
                STATUS,
                &count(2),
                &s4_under_single,
                STATUS,
            ],
            9,
            |_, _| {},
        );
        assert_eq!(requests.len(), 29);
        assert!(requests[8].line.contains("sms-count"));
        assert!(requests[9].body.contains("<ReadCount>50</ReadCount>"));
        assert!(requests[23].body.contains("<ReadCount>1</ReadCount>"));
        assert!(requests[26].line.contains("sms-count"));
        assert!(requests[27].body.contains("<ReadCount>50</ReadCount>"));
        assert_eq!(items.len(), 5);

        let shared = Shared::new(
            Config::parse(include_str!("../config.example.toml")).unwrap(),
            items.len(),
        );
        let (tx, rx) = mpsc::channel();
        let clock = Cell::new(items.last().unwrap().detected);
        for item in items {
            tx.send(Outgoing::Sms(item)).unwrap();
        }
        drop(tx);
        let mut ops = Vec::new();
        let mut next_id = 101i64;
        deliver(
            &shared,
            rx,
            |target, text, _| {
                let len = text.split_once("\n\n").unwrap().0.chars().count();
                if let Some(id) = target {
                    ops.push(("edit", id, len));
                    Ok(DeliveryOutcome::Edited)
                } else {
                    let id = next_id;
                    next_id += 1;
                    ops.push(("send", id, len));
                    Ok(DeliveryOutcome::Sent(Some(id)))
                }
            },
            || clock.get(),
            |d| clock.set(clock.get() + d),
        );
        assert_eq!(
            ops,
            vec![
                ("send", 101, 67),
                ("edit", 101, 134),
                ("send", 102, 7),
                ("edit", 101, 201),
                ("edit", 101, 206),
            ]
        );
        assert_eq!(shared.depth.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn complete_snapshot_respects_page_size_boundary_and_full_sync() {
        let old_read = |i| sms_typed(i, 1, "2025-01-01 10:00:00", &format!("old-{i}"), 1);
        let mp = |text| sms_typed(1, 0, "2025-01-01 10:00:00", text, 2);

        // Bug-1: при !full && !watch и counts.local == 50 fast poll не сбрасывает слот index=1,
        // а следующий full sync на 50 записях подтверждает удаление и освобождает индекс.
        let mut init50: Vec<_> = (2..=50).rev().map(old_read).collect();
        init50.push(mp("Начало"));
        let top51 = sms_typed(51, 0, "2026-03-01 13:00:00", "верхняя-51", 1);
        let mut shift50 = vec![top51.clone()];
        shift50.extend((2..=50).rev().map(old_read));
        let p50_init = page(&init50);
        let p50_shift = page(&shift50);
        let p1_top51 = page(&[top51]);
        let p2_grown = page(&[mp("Начало + хвост")]);
        let reused = mp("Начало + хвост + новое");
        let p1_reused = page(std::slice::from_ref(&reused));
        let mut page_reused = vec![reused];
        page_reused.extend(shift50[..49].iter().cloned());
        let p50_reused = page(&page_reused);

        let empty = page(&[]);
        let (items, _) = run_poll(
            10,
            20,
            &[
                SESSION,
                &count(50),
                &p50_init,
                &empty,
                &p50_init,
                &empty,
                STATUS,
                &p1_top51,
                &count(50),
                &p50_shift,
                STATUS,
                &count(51),
                &p50_shift,
                &p2_grown,
                &p50_shift,
                &p2_grown,
                STATUS,
                &p1_top51,
                &count(51),
                STATUS,
                &count(50),
                &p50_shift,
                &empty,
                &p50_shift,
                &empty,
                STATUS,
                &p1_reused,
                &count(51),
                &p50_reused,
                STATUS,
            ],
            6,
            |_, _| {},
        );
        assert_eq!(items.len(), 4);
        assert!(same_slot(&items[0], &items[2]));
        assert!(!same_slot(&items[0], &items[3]));

        // Некратное 50 (49 записей) и пустой ящик (0 записей) на fast poll подтверждают удаление.
        let mut init49: Vec<_> = (2..=49).rev().map(old_read).collect();
        init49.push(mp("Начало"));
        let top50 = sms_typed(50, 0, "2026-03-01 13:00:00", "верхняя-50", 1);
        let mut repl49 = vec![top50.clone()];
        repl49.extend((2..=49).rev().map(old_read));
        let mut with50 = vec![mp("Начало + новое")];
        with50.extend(repl49.iter().cloned());
        let (items49, _) = run_poll(
            10,
            300,
            &[
                SESSION,
                &count(49),
                &page(&init49),
                STATUS,
                &page(&[top50]),
                &count(49),
                &page(&repl49),
                STATUS,
                &page(&[mp("Начало + новое")]),
                &count(50),
                &page(&with50),
                STATUS,
            ],
            3,
            |_, _| {},
        );
        assert_eq!(items49.len(), 3);
        assert!(!same_slot(&items49[0], &items49[2]));

        let (items0, _) = run_poll(
            10,
            300,
            &[
                SESSION,
                &count(1),
                &page(&[mp("Начало")]),
                STATUS,
                &page(&[]),
                &count(0),
                &page(&[]),
                STATUS,
                &page(&[mp("Начало + новое")]),
                &count(1),
                &page(&[mp("Начало + новое")]),
                STATUS,
            ],
            3,
            |_, _| {},
        );
        assert_eq!(items0.len(), 2);
        assert!(!same_slot(&items0[0], &items0[1]));

        // M4: частичный fast-снимок > 50 записей (50 из 52) не сбрасывает слот на 2-й странице.
        let init51_p1 = page(&(2..=51).rev().map(old_read).collect::<Vec<_>>());
        let init51_p2 = page(&[mp("Начало")]);
        let top52 = sms_typed(52, 0, "2026-03-01 13:00:00", "верхняя-52", 1);
        let mut fast52 = vec![top52.clone()];
        fast52.extend((3..=51).rev().map(old_read));
        let fast52_p1 = page(&fast52);
        let full52_p2 = page(&[old_read(2), mp("Начало + стр2")]);
        let (items52, reqs52) = run_poll(
            10,
            20,
            &[
                SESSION,
                &count(51),
                &init51_p1,
                &init51_p2,
                &init51_p1,
                &init51_p2,
                STATUS,
                &page(&[top52]),
                &count(52),
                &fast52_p1,
                STATUS,
                &count(52),
                &fast52_p1,
                &full52_p2,
                &fast52_p1,
                &full52_p2,
                STATUS,
            ],
            3,
            |_, _| {},
        );
        assert_eq!(reqs52.len(), 17);
        assert_eq!(items52.len(), 3);
        assert!(same_slot(&items52[0], &items52[2]));
    }

    #[test]
    fn periodic_full_sync_during_active_watch_logs_info_sync() {
        let empty = page(&[]);
        let s1 = page(&[sms_typed(30, 0, "2026-03-01 13:00:00", "часть 1", 2)]);
        // Тик 0 (0 с): initial; тик 1 (2 с): свежая SmsType=2 взводит watch до 7 с;
        // тик 2 (4 с): full && watch && new == 0 -> info `sync`;
        // тик 3 (6 с): !full && watch && new == 0 -> debug `poll`.
        let (_, _, events) = run_poll_events(
            2,
            4,
            true,
            &[
                SESSION,
                &count(0),
                &empty,
                STATUS,
                &s1,
                &count(1),
                &s1,
                STATUS,
                &count(1),
                &s1,
                STATUS,
                &count(1),
                &s1,
                STATUS,
            ],
            4,
            |_, _| {},
        );
        assert_eq!(events.len(), 4);
        assert_eq!(
            (
                events[2]["event"].as_str(),
                events[2]["level"].as_str(),
                events[2]["new"].as_u64()
            ),
            (Some("sync"), Some("info"), Some(0))
        );
        assert_eq!(
            (
                events[3]["event"].as_str(),
                events[3]["level"].as_str(),
                events[3]["result"].as_str()
            ),
            (Some("poll"), Some("debug"), Some("unchanged"))
        );
    }

    fn deliver_multipart(
        versions: &[&str],
        extra_sms: Option<&str>,
        send: impl FnMut(
            Option<i64>,
            &str,
            Option<&OutgoingMarkup>,
        ) -> Result<DeliveryOutcome, DeliveryError>,
    ) {
        let config = Config::parse(include_str!("../config.example.toml")).unwrap();
        let format = Formatter::new(&config).unwrap();
        let mut inbox = Inbox::default();
        let now: Timestamp = "2026-03-01T10:00:00Z".parse().unwrap();
        let t0 = Instant::now();
        inbox.accept(vec![], true, &config.filters, &format, now, t0);
        let mut pending = Vec::new();
        for (i, content) in versions.iter().enumerate() {
            let off = Duration::from_secs(i as u64);
            pending.extend(
                inbox
                    .accept(
                        vec![hilink::Sms {
                            index: 1,
                            sender: "Sender".into(),
                            date: "2026-03-01 13:00:00".into(),
                            content: (*content).into(),
                            unread: true,
                            sms_type: Some(2),
                        }],
                        true,
                        &config.filters,
                        &format,
                        now + off,
                        t0 + off,
                    )
                    .pending,
            );
        }
        if let Some(content) = extra_sms {
            let off = Duration::from_secs(versions.len() as u64 + 1);
            pending.extend(
                inbox
                    .accept(
                        vec![hilink::Sms {
                            index: 2,
                            sender: "Sender".into(),
                            date: "2026-03-01 13:00:05".into(),
                            content: content.into(),
                            unread: true,
                            sms_type: Some(1),
                        }],
                        false,
                        &config.filters,
                        &format,
                        now + off,
                        t0 + off,
                    )
                    .pending,
            );
        }
        let shared = Shared::new(config, pending.len());
        let (tx, rx) = mpsc::channel();
        let clock = Cell::new(pending.last().unwrap().detected);
        for item in pending {
            tx.send(Outgoing::Sms(item)).unwrap();
        }
        drop(tx);
        deliver(
            &shared,
            rx,
            send,
            || clock.get(),
            |d| clock.set(clock.get() + d),
        );
        assert_eq!(shared.depth.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn multipart_versions_queued_during_outage_send_then_edit_in_order() {
        let p1 = "а".repeat(67);
        let p2 = format!("{p1}продолжение");
        let mut ops = Vec::new();
        let mut sends = 0;
        deliver_multipart(&[&p1, &p2], None, |target, text, _| {
            if let Some(id) = target {
                assert!(text.contains("продолжение"));
                ops.push(("edit", id));
                Ok(DeliveryOutcome::Edited)
            } else {
                sends += 1;
                if sends == 1 {
                    return Err(DeliveryError::ChannelUnavailable);
                }
                if text.contains("восстановлена") {
                    ops.push(("summary", 0));
                    Ok(DeliveryOutcome::Sent(Some(999)))
                } else {
                    ops.push(("send", 77));
                    Ok(DeliveryOutcome::Sent(Some(77)))
                }
            }
        });
        assert_eq!(ops, vec![("send", 77), ("summary", 0), ("edit", 77)]);
    }

    #[test]
    fn edit_response_lost_then_not_modified_and_target_unavailable_do_not_block() {
        let p1 = "а".repeat(67);
        let p2 = format!("{p1}часть2");
        let p3 = format!("{p2}часть3");
        let (mut edits, mut sends) = (0, Vec::new());
        deliver_multipart(
            &[&p1, &p2, &p3],
            Some("следующая"),
            |target, text, _| {
                if let Some(id) = target {
                    assert_eq!(id, 500);
                    edits += 1;
                    match edits {
                        1 => Err(DeliveryError::ResponseLost),
                        2 => Ok(DeliveryOutcome::Edited),
                        _ => Ok(DeliveryOutcome::TargetUnavailable),
                    }
                } else {
                    sends.push(text.lines().next().unwrap().to_owned());
                    Ok(DeliveryOutcome::Sent(Some(500)))
                }
            },
        );
        assert_eq!(edits, 3);
        assert_eq!(sends.len(), 3);
        assert!(sends[1].contains("восстановлена"));
        assert_eq!(sends[2], "следующая");
    }

    #[test]
    fn edit_target_unavailable_closes_active_outage_without_warning() {
        let (mut edits, mut sends) = (0, Vec::new());
        deliver_multipart(
            &["начало", "начало и хвост"],
            Some("следующая"),
            |target, text, _| {
                if let Some(id) = target {
                    assert_eq!(id, 601);
                    edits += 1;
                    if edits == 1 {
                        return Err(DeliveryError::ChannelUnavailable);
                    }
                    Ok(DeliveryOutcome::TargetUnavailable)
                } else {
                    sends.push(text.lines().next().unwrap().to_owned());
                    Ok(DeliveryOutcome::Sent(Some(601)))
                }
            },
        );
        assert_eq!(edits, 2);
        assert_eq!(sends.len(), 3);
        assert_eq!(sends[0], "начало");
        assert!(sends[1].contains("восстановлена"));
        assert!(!sends.iter().any(|line| line.contains("отклонил SMS")));
        assert_eq!(sends[2], "следующая");
    }

    #[test]
    fn edit_request_rejected_isolates_and_warns_without_blocking() {
        let (mut edits, mut sends) = (0, Vec::new());
        deliver_multipart(
            &["начало", "начало и слишком длинный хвост"],
            Some("следующая"),
            |target, text, _| {
                if let Some(id) = target {
                    assert_eq!(id, 701);
                    edits += 1;
                    Err(DeliveryError::RequestRejected)
                } else {
                    sends.push(text.lines().next().unwrap().to_owned());
                    Ok(DeliveryOutcome::Sent(Some(701)))
                }
            },
        );
        assert_eq!(edits, 1);
        assert_eq!(sends.len(), 3);
        assert_eq!(sends[0], "начало");
        assert!(sends[1].contains("Telegram отклонил SMS"));
        assert_eq!(sends[2], "следующая");
    }
}

#[cfg(test)]
#[path = "outage_tests.rs"]
mod outage_tests;
