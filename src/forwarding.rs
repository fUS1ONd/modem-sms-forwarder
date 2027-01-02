#![forbid(unsafe_code)]

use crate::{
    Config, Secrets, hilink,
    sms::{Formatter, Inbox, MessageSlot, Notification},
    telegram::{self, DeliveryError, EditOutcome, MessageId, OutgoingMarkup, service_notice},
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

enum AttemptOutcome {
    Delivered,
    Skipped(&'static str),
}

trait TelegramTransport {
    fn send(
        &mut self,
        text: &str,
        markup: Option<&OutgoingMarkup>,
    ) -> Result<Option<MessageId>, DeliveryError>;

    fn edit(
        &mut self,
        message_id: MessageId,
        text: &str,
        markup: Option<&OutgoingMarkup>,
    ) -> Result<EditOutcome, DeliveryError>;
}

impl TelegramTransport for telegram::Client {
    fn send(
        &mut self,
        text: &str,
        markup: Option<&OutgoingMarkup>,
    ) -> Result<Option<MessageId>, DeliveryError> {
        self.send_with_markup(text, markup)
    }

    fn edit(
        &mut self,
        message_id: MessageId,
        text: &str,
        markup: Option<&OutgoingMarkup>,
    ) -> Result<EditOutcome, DeliveryError> {
        self.edit_with_markup(message_id, text, markup)
    }
}

impl Outgoing {
    fn attempt(
        &self,
        format: &Formatter,
        transport: &mut impl TelegramTransport,
    ) -> Option<(&'static str, Result<AttemptOutcome, DeliveryError>)> {
        match self {
            Self::Sms(item) => {
                if let Some(message_id) = item.message_slot.as_ref().and_then(MessageSlot::get) {
                    let result = match transport.edit(message_id, &item.text, item.markup.as_ref())
                    {
                        Ok(EditOutcome::Edited) => Ok(AttemptOutcome::Delivered),
                        Ok(EditOutcome::TargetUnavailable) => {
                            Ok(AttemptOutcome::Skipped("edit_target_unavailable"))
                        }
                        Err(err) => Err(err),
                    };
                    Some(("sms_edit", result))
                } else {
                    let result = transport
                        .send(&item.text, item.markup.as_ref())
                        .map(|maybe_id| {
                            if let (Some(slot), Some(id)) = (&item.message_slot, maybe_id) {
                                slot.set(id);
                            }
                            AttemptOutcome::Delivered
                        });
                    Some(("sms", result))
                }
            }
            Self::Notice { kind, text, markup } => Some((
                kind,
                transport
                    .send(text, markup.as_ref())
                    .map(|_| AttemptOutcome::Delivered),
            )),
            Self::Outage(notice) => {
                let (kind, text, markup) = notice.message(format)?;
                let result = transport
                    .send(&text, Some(&markup))
                    .map(|_| AttemptOutcome::Delivered);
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
            deliver(&shared, rx, &mut client, Instant::now, thread::sleep)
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
                let complete_snapshot = full || watch || records == counts.local as usize;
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
    transport: &mut impl TelegramTransport,
    sleep: &mut impl FnMut(Duration),
    text: &str,
    markup: Option<&OutgoingMarkup>,
    mut event: Value,
) {
    // Сводка и предупреждение об отклонении не открывают новый инцидент, но лимит действует и для следующей SMS.
    let result = transport.send(text, markup);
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
    transport: &mut impl TelegramTransport,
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
        while let Some((kind, result)) = outgoing.attempt(&format, transport) {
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
                        Ok(AttemptOutcome::Delivered) => {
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
                        Ok(AttemptOutcome::Skipped(reason)) => {
                            drop(outgoing);
                            shared.log(
                                "warn",
                                json!({
                                    "event": "delivery", "type": kind, "result": "skipped",
                                    "reason": reason, "attempt": attempt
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
                                    transport,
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
                            transport,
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

    struct SendOnly<F>(F);

    pub(super) fn send_only<F>(f: F) -> impl TelegramTransport
    where
        F: FnMut(&str, Option<&OutgoingMarkup>) -> Result<(), DeliveryError>,
    {
        SendOnly(f)
    }

    impl<F> TelegramTransport for SendOnly<F>
    where
        F: FnMut(&str, Option<&OutgoingMarkup>) -> Result<(), DeliveryError>,
    {
        fn send(
            &mut self,
            text: &str,
            markup: Option<&OutgoingMarkup>,
        ) -> Result<Option<MessageId>, DeliveryError> {
            (self.0)(text, markup).map(|()| None)
        }

        fn edit(
            &mut self,
            _message_id: MessageId,
            _text: &str,
            _markup: Option<&OutgoingMarkup>,
        ) -> Result<EditOutcome, DeliveryError> {
            panic!("неожиданный вызов editMessageText")
        }
    }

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
            &mut send_only(|text, markup| {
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
            }),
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
            &mut send_only(|text, _markup| {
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
            }),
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

    fn run_poll(
        fast_interval_secs: u32,
        full_sync_interval_secs: u32,
        responses: &[&str],
        steps: usize,
        mut on_wait: impl FnMut(Duration, usize),
    ) -> (Vec<Notification>, Vec<modem::Request>) {
        let mut observed = 0;
        modem::simulate(responses, |url| {
            let mut config = Config::parse(include_str!("../config.example.toml")).unwrap();
            config.polling.fast_interval_secs = fast_interval_secs;
            config.polling.full_sync_interval_secs = full_sync_interval_secs;
            config.monitoring.outage_alert_delay_secs = 300;
            let shared = Shared {
                config,
                depth: AtomicUsize::new(0),
            };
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
            rx.into_iter()
                .map(|item| match item {
                    Outgoing::Sms(sms) => sms,
                    Outgoing::Notice { .. } | Outgoing::Outage(_) => {
                        panic!("неожиданное уведомление")
                    }
                })
                .collect()
        })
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
                &mut tests::send_only(|text, _markup| {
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
                }),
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

    enum FakeReply {
        Sent(Option<MessageId>),
        Edited(EditOutcome),
    }

    struct FakeTransport<F>(F);

    impl<F> TelegramTransport for FakeTransport<F>
    where
        F: FnMut(Option<MessageId>, &str) -> Result<FakeReply, DeliveryError>,
    {
        fn send(
            &mut self,
            text: &str,
            _markup: Option<&OutgoingMarkup>,
        ) -> Result<Option<MessageId>, DeliveryError> {
            match (self.0)(None, text)? {
                FakeReply::Sent(id) => Ok(id),
                FakeReply::Edited(_) => panic!("ожидался FakeReply::Sent"),
            }
        }

        fn edit(
            &mut self,
            message_id: MessageId,
            text: &str,
            _markup: Option<&OutgoingMarkup>,
        ) -> Result<EditOutcome, DeliveryError> {
            match (self.0)(Some(message_id), text)? {
                FakeReply::Edited(outcome) => Ok(outcome),
                FakeReply::Sent(_) => panic!("ожидался FakeReply::Edited"),
            }
        }
    }

    fn fake_transport<F>(f: F) -> impl TelegramTransport
    where
        F: FnMut(Option<MessageId>, &str) -> Result<FakeReply, DeliveryError>,
    {
        FakeTransport(f)
    }

    fn sms_typed(index: u32, status: u8, date: &str, content: &str, sms_type: u32) -> String {
        format!(
            "<Message><Index>{index}</Index><Phone>example</Phone><Smstat>{status}</Smstat><Date>{date}</Date><Content>{content}</Content><SmsType>{sms_type}</SmsType></Message>"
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

        // На тиках 2..6 действует 5-секундное окно полного снимка без latest(),
        // поэтому рост нижней записи SmsType=2 под новой SmsType=1 обнаруживается сразу.
        // На тике 7 (14 с) окно истекло — возврат к ReadCount=1; на тике 8 (16 с)
        // полная сверка находит позднее продолжение и редактирует исходный message_id.
        let (items, requests) = run_poll(
            2,
            16,
            &[
                // Тик 0 (0 с): initial пустой.
                SESSION,
                &count(0),
                &empty,
                STATUS,
                // Тик 1 (2 с): пришла 1-я часть SmsType=2.
                &s1,
                &count(1),
                &s1,
                STATUS,
                // Тик 2 (4 с): watch активен — сразу sms-count + полный снимок (без ReadCount=1).
                &count(1),
                &s2,
                STATUS,
                // Тик 3 (6 с): watch активен — поверх пришла обычная SmsType=1.
                &count(2),
                &s2_under_single,
                STATUS,
                // Тик 4 (8 с): watch активен — нижняя выросла до 3-й части при неизменном верхе.
                &count(2),
                &s3_under_single,
                STATUS,
                // Тик 5 (10 с): watch активен — без изменений.
                &count(2),
                &s3_under_single,
                STATUS,
                // Тик 6 (12 с): watch активен — без изменений.
                &count(2),
                &s3_under_single,
                STATUS,
                // Тик 7 (14 с): watch истёк — возврат к ReadCount=1.
                &page(&[sms_typed(11, 0, "2026-03-01 13:00:02", "обычная", 1)]),
                &count(2),
                STATUS,
                // Тик 8 (16 с): полная сверка находит позднюю 4-ю часть.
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

        let shared = Shared {
            config: Config::parse(include_str!("../config.example.toml")).unwrap(),
            depth: AtomicUsize::new(items.len()),
        };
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
            &mut fake_transport(|target, text| {
                let body = text.split_once("\n\n").unwrap().0;
                if let Some(id) = target {
                    ops.push(("edit", id.get(), body.chars().count()));
                    Ok(FakeReply::Edited(EditOutcome::Edited))
                } else {
                    let id = next_id;
                    next_id += 1;
                    ops.push(("send", id, body.chars().count()));
                    Ok(FakeReply::Sent(MessageId::new(id)))
                }
            }),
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
    fn multipart_versions_queued_during_outage_send_then_edit_in_order() {
        let config = Config::parse(include_str!("../config.example.toml")).unwrap();
        let format = Formatter::new(&config).unwrap();
        let mut inbox = Inbox::default();
        let now: Timestamp = "2026-03-01T10:00:00Z".parse().unwrap();
        let t0 = Instant::now();
        inbox.accept(vec![], true, &config.filters, &format, now, t0);
        let p1 = "а".repeat(67);
        let p2 = format!("{p1}продолжение");
        let b1 = inbox.accept(
            vec![hilink::Sms {
                index: 1,
                sender: "Sender".into(),
                date: "2026-03-01 13:00:00".into(),
                content: p1,
                unread: true,
                sms_type: Some(2),
            }],
            true,
            &config.filters,
            &format,
            now,
            t0,
        );
        let b2 = inbox.accept(
            vec![hilink::Sms {
                index: 1,
                sender: "Sender".into(),
                date: "2026-03-01 13:00:00".into(),
                content: p2,
                unread: true,
                sms_type: Some(2),
            }],
            true,
            &config.filters,
            &format,
            now + Duration::from_secs(2),
            t0 + Duration::from_secs(2),
        );
        let shared = Shared {
            config,
            depth: AtomicUsize::new(2),
        };
        let (tx, rx) = mpsc::channel();
        for item in b1.pending.into_iter().chain(b2.pending) {
            tx.send(Outgoing::Sms(item)).unwrap();
        }
        drop(tx);
        let clock = Cell::new(t0 + Duration::from_secs(2));
        let mut ops = Vec::new();
        let mut sends = 0;
        deliver(
            &shared,
            rx,
            &mut fake_transport(|target, text| {
                if let Some(id) = target {
                    assert!(text.contains("продолжение"));
                    ops.push(("edit".to_owned(), id.get()));
                    Ok(FakeReply::Edited(EditOutcome::Edited))
                } else {
                    sends += 1;
                    if sends == 1 {
                        return Err(DeliveryError::ChannelUnavailable);
                    }
                    if text.contains("восстановлена") {
                        ops.push(("summary".to_owned(), 0));
                        Ok(FakeReply::Sent(MessageId::new(999)))
                    } else {
                        ops.push(("send".to_owned(), 77));
                        Ok(FakeReply::Sent(MessageId::new(77)))
                    }
                }
            }),
            || clock.get(),
            |d| clock.set(clock.get() + d),
        );
        assert_eq!(
            ops,
            vec![
                ("send".to_owned(), 77),
                ("summary".to_owned(), 0),
                ("edit".to_owned(), 77),
            ]
        );
        assert_eq!(shared.depth.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn edit_response_lost_then_not_modified_and_target_unavailable_do_not_block() {
        let config = Config::parse(include_str!("../config.example.toml")).unwrap();
        let format = Formatter::new(&config).unwrap();
        let mut inbox = Inbox::default();
        let now: Timestamp = "2026-03-01T10:00:00Z".parse().unwrap();
        let t0 = Instant::now();
        inbox.accept(vec![], true, &config.filters, &format, now, t0);
        let p1 = "а".repeat(67);
        let p2 = format!("{p1}часть2");
        let p3 = format!("{p2}часть3");
        let mut pending = Vec::new();
        for (i, text) in [p1, p2, p3].into_iter().enumerate() {
            pending.extend(
                inbox
                    .accept(
                        vec![hilink::Sms {
                            index: 1,
                            sender: "Sender".into(),
                            date: "2026-03-01 13:00:00".into(),
                            content: text,
                            unread: true,
                            sms_type: Some(2),
                        }],
                        true,
                        &config.filters,
                        &format,
                        now + Duration::from_secs(i as u64),
                        t0 + Duration::from_secs(i as u64),
                    )
                    .pending,
            );
        }
        pending.extend(
            inbox
                .accept(
                    vec![hilink::Sms {
                        index: 2,
                        sender: "Sender".into(),
                        date: "2026-03-01 13:00:05".into(),
                        content: "следующая".into(),
                        unread: true,
                        sms_type: Some(1),
                    }],
                    false,
                    &config.filters,
                    &format,
                    now + Duration::from_secs(5),
                    t0 + Duration::from_secs(5),
                )
                .pending,
        );
        let shared = Shared {
            config,
            depth: AtomicUsize::new(pending.len()),
        };
        let (tx, rx) = mpsc::channel();
        for item in pending {
            tx.send(Outgoing::Sms(item)).unwrap();
        }
        drop(tx);
        let clock = Cell::new(t0 + Duration::from_secs(5));
        let mut edits = 0;
        let mut sends = Vec::new();
        deliver(
            &shared,
            rx,
            &mut fake_transport(|target, text| {
                if let Some(id) = target {
                    assert_eq!(id.get(), 500);
                    edits += 1;
                    let outcome = match edits {
                        1 => return Err(DeliveryError::ResponseLost),
                        2 => EditOutcome::Edited,
                        _ => EditOutcome::TargetUnavailable,
                    };
                    Ok(FakeReply::Edited(outcome))
                } else {
                    sends.push(text.lines().next().unwrap().to_owned());
                    Ok(FakeReply::Sent(MessageId::new(500)))
                }
            }),
            || clock.get(),
            |d| clock.set(clock.get() + d),
        );
        assert_eq!(edits, 3);
        assert_eq!(sends.len(), 3);
        assert!(sends[1].contains("восстановлена"));
        assert_eq!(sends[2], "следующая");
        assert_eq!(shared.depth.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn edit_target_unavailable_closes_active_outage_without_warning() {
        let config = Config::parse(include_str!("../config.example.toml")).unwrap();
        let format = Formatter::new(&config).unwrap();
        let mut inbox = Inbox::default();
        let now: Timestamp = "2026-03-01T10:00:00Z".parse().unwrap();
        let t0 = Instant::now();
        inbox.accept(vec![], true, &config.filters, &format, now, t0);
        let mut pending = Vec::new();
        for (i, content) in ["начало", "начало и хвост"].into_iter().enumerate() {
            pending.extend(
                inbox
                    .accept(
                        vec![hilink::Sms {
                            index: 1,
                            sender: "Sender".into(),
                            date: "2026-03-01 13:00:00".into(),
                            content: content.into(),
                            unread: true,
                            sms_type: Some(2),
                        }],
                        true,
                        &config.filters,
                        &format,
                        now + Duration::from_secs(i as u64),
                        t0 + Duration::from_secs(i as u64),
                    )
                    .pending,
            );
        }
        pending.extend(
            inbox
                .accept(
                    vec![hilink::Sms {
                        index: 2,
                        sender: "Sender".into(),
                        date: "2026-03-01 13:00:03".into(),
                        content: "следующая".into(),
                        unread: true,
                        sms_type: Some(1),
                    }],
                    false,
                    &config.filters,
                    &format,
                    now + Duration::from_secs(3),
                    t0 + Duration::from_secs(3),
                )
                .pending,
        );
        let shared = Shared {
            config,
            depth: AtomicUsize::new(pending.len()),
        };
        let (tx, rx) = mpsc::channel();
        for item in pending {
            tx.send(Outgoing::Sms(item)).unwrap();
        }
        drop(tx);
        let clock = Cell::new(t0 + Duration::from_secs(3));
        let mut edits = 0;
        let mut sends = Vec::new();
        deliver(
            &shared,
            rx,
            &mut fake_transport(|target, text| {
                if let Some(id) = target {
                    assert_eq!(id.get(), 601);
                    edits += 1;
                    if edits == 1 {
                        return Err(DeliveryError::ChannelUnavailable);
                    }
                    Ok(FakeReply::Edited(EditOutcome::TargetUnavailable))
                } else {
                    sends.push(text.lines().next().unwrap().to_owned());
                    Ok(FakeReply::Sent(MessageId::new(601)))
                }
            }),
            || clock.get(),
            |d| clock.set(clock.get() + d),
        );
        assert_eq!(edits, 2);
        assert_eq!(sends.len(), 3);
        assert_eq!(sends[0], "начало");
        assert!(sends[1].contains("восстановлена"));
        assert!(!sends.iter().any(|line| line.contains("отклонил SMS")));
        assert_eq!(sends[2], "следующая");
        assert_eq!(shared.depth.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn edit_request_rejected_isolates_and_warns_without_blocking() {
        let config = Config::parse(include_str!("../config.example.toml")).unwrap();
        let format = Formatter::new(&config).unwrap();
        let mut inbox = Inbox::default();
        let now: Timestamp = "2026-03-01T10:00:00Z".parse().unwrap();
        let t0 = Instant::now();
        inbox.accept(vec![], true, &config.filters, &format, now, t0);
        let mut pending = Vec::new();
        for (i, content) in ["начало", "начало и слишком длинный хвост"]
            .into_iter()
            .enumerate()
        {
            pending.extend(
                inbox
                    .accept(
                        vec![hilink::Sms {
                            index: 1,
                            sender: "Sender".into(),
                            date: "2026-03-01 13:00:00".into(),
                            content: content.into(),
                            unread: true,
                            sms_type: Some(2),
                        }],
                        true,
                        &config.filters,
                        &format,
                        now + Duration::from_secs(i as u64),
                        t0 + Duration::from_secs(i as u64),
                    )
                    .pending,
            );
        }
        pending.extend(
            inbox
                .accept(
                    vec![hilink::Sms {
                        index: 2,
                        sender: "Sender".into(),
                        date: "2026-03-01 13:00:03".into(),
                        content: "следующая".into(),
                        unread: true,
                        sms_type: Some(1),
                    }],
                    false,
                    &config.filters,
                    &format,
                    now + Duration::from_secs(3),
                    t0 + Duration::from_secs(3),
                )
                .pending,
        );
        let shared = Shared {
            config,
            depth: AtomicUsize::new(pending.len()),
        };
        let (tx, rx) = mpsc::channel();
        for item in pending {
            tx.send(Outgoing::Sms(item)).unwrap();
        }
        drop(tx);
        let clock = Cell::new(t0 + Duration::from_secs(3));
        let mut edits = 0;
        let mut sends = Vec::new();
        deliver(
            &shared,
            rx,
            &mut fake_transport(|target, text| {
                if let Some(id) = target {
                    assert_eq!(id.get(), 701);
                    edits += 1;
                    Err(DeliveryError::RequestRejected)
                } else {
                    sends.push(text.lines().next().unwrap().to_owned());
                    Ok(FakeReply::Sent(MessageId::new(701)))
                }
            }),
            || clock.get(),
            |d| clock.set(clock.get() + d),
        );
        assert_eq!(edits, 1);
        assert_eq!(sends.len(), 3);
        assert_eq!(sends[0], "начало");
        assert!(sends[1].contains("Telegram отклонил SMS"));
        assert_eq!(sends[2], "следующая");
        assert_eq!(shared.depth.load(Ordering::Relaxed), 0);
    }
}

#[cfg(test)]
#[path = "outage_tests.rs"]
mod outage_tests;
