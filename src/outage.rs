use crate::{
    Monitoring,
    hilink::{Error, Status},
    sms::Formatter,
    telegram::{OutgoingMarkup, service_notice},
};
use jiff::Timestamp;
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

#[derive(Default)]
pub(crate) struct Monitor {
    active: Option<Incident>,
    sim_fault: bool,
    network_fault: bool,
}

struct Incident {
    start: Instant,
    notice: Notice,
    alert_at: Option<Instant>,
}

#[derive(Clone)]
pub(crate) struct Notice(Arc<Mutex<Report>>);

struct Report {
    at: Timestamp,
    reason: Cause,
    end: Option<(Timestamp, Duration)>,
    resolved: Option<Kind>,
}

#[derive(Clone, Copy)]
pub(crate) enum Kind {
    Warning,
    Recovery,
    Summary,
}

impl Kind {
    pub fn code(self) -> &'static str {
        match self {
            Self::Warning => "outage_warning",
            Self::Recovery => "outage_recovery",
            Self::Summary => "outage_summary",
        }
    }
}

impl Notice {
    // Оба события ссылаются на один инцидент. Повтор после восстановления
    // заменяет тревогу сводкой, а второе событие после сводки пропускается.
    pub fn message(&self, format: &Formatter) -> Option<(Kind, String, OutgoingMarkup)> {
        let report = self.0.lock().unwrap();
        let reason = report.reason.description();
        match (report.resolved, report.end) {
            (None, None) => {
                let tail = format!(
                    "SIM {}, с {}",
                    format.suffix(),
                    format.short_time(report.at)
                );
                let (text, markup) = service_notice(reason, None, Some(&tail));
                Some((Kind::Warning, text, markup))
            }
            (None, Some((at, duration))) => {
                let plain = format!("{reason},");
                let tail = format!(
                    "{} ({})",
                    format.interval(report.at, at),
                    Formatter::duration(duration)
                );
                let (text, markup) =
                    service_notice("Сбой приёма завершён", Some(&plain), Some(&tail));
                Some((Kind::Summary, text, markup))
            }
            (Some(Kind::Warning), Some((_, duration))) => {
                let tail = format!("Сбой длился {}", Formatter::duration(duration));
                let (text, markup) = service_notice("Приём SMS восстановлен", None, Some(&tail));
                Some((Kind::Recovery, text, markup))
            }
            _ => None,
        }
    }

    pub fn finish(&self, kind: Kind, accepted: bool) {
        if accepted || !matches!(kind, Kind::Warning) {
            self.0.lock().unwrap().resolved = Some(kind);
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Cause {
    Modem,
    Api,
    Invalid,
    Sim,
    Network,
}

impl Cause {
    fn description(self) -> &'static str {
        match self {
            Self::Modem => "Модем не отвечает",
            Self::Api => "SMS API недоступен",
            Self::Invalid => "Ответ модема повреждён или неполон",
            Self::Sim => "SIM недоступна",
            Self::Network => "Нет обслуживания в мобильной сети",
        }
    }

    fn component(self) -> &'static str {
        match self {
            Self::Modem => "modem",
            Self::Api | Self::Invalid => "sms_api",
            Self::Sim => "sim",
            Self::Network => "network",
        }
    }

    fn code(self) -> &'static str {
        match self {
            Self::Modem => "unreachable",
            Self::Api => "api_unavailable",
            Self::Invalid => "invalid_response",
            Self::Sim => "sim_unavailable",
            Self::Network => "no_service",
        }
    }
}

impl Monitor {
    fn reason(&mut self, status: Result<Status, Error>) -> Option<Cause> {
        match status {
            Err(Error::Timeout | Error::Http) => Some(Cause::Modem),
            Err(Error::Session | Error::Hilink | Error::Unsupported) => Some(Cause::Api),
            Err(Error::InvalidXml | Error::InvalidResponse) => Some(Cause::Invalid),
            Ok(status) => {
                // Пропуск поля не доказывает ни отказ, ни восстановление.
                if let Some(sim) = status.sim {
                    self.sim_fault = sim != 1;
                }
                if let Some(service) = status.service {
                    self.network_fault = service != 2;
                }
                if self.sim_fault {
                    Some(Cause::Sim)
                } else if self.network_fault {
                    Some(Cause::Network)
                } else {
                    None
                }
            }
        }
    }

    pub fn next_delay(&self, now: Instant, poll_delay: Duration) -> Duration {
        match self.active.as_ref().and_then(|incident| incident.alert_at) {
            Some(deadline) => poll_delay.min(deadline.saturating_duration_since(now)),
            None => poll_delay,
        }
    }

    pub fn observe(
        &mut self,
        status: Result<Status, Error>,
        now: Instant,
        at: Timestamp,
        config: &Monitoring,
        log: impl FnOnce(&str, serde_json::Value),
    ) -> Option<Notice> {
        let delay = Duration::from_secs(config.outage_alert_delay_secs.into());
        let current = self.reason(status);
        let (previous, started_at, duration) = match &self.active {
            Some(incident) => {
                let duration = now.duration_since(incident.start);
                let mut report = incident.notice.0.lock().unwrap();
                let previous = report.reason;
                match current {
                    Some(cause) => report.reason = cause,
                    None => report.end = Some((at, duration)),
                }
                (Some(previous), report.at, duration)
            }
            None => (None, at, Duration::ZERO),
        };
        if current != previous
            && let Some(cause) = current.or(previous)
        {
            log(
                if current.is_some() { "warn" } else { "info" },
                serde_json::json!({
                    "event": "state", "component": cause.component(),
                    "previous": previous.map_or("healthy", Cause::code),
                    "state": current.map_or("healthy", Cause::code),
                    "started_at": format!("{started_at:.3}"), "duration_ms": duration.as_millis()
                }),
            );
        }
        let Some(reason) = current else {
            let incident = self.active.take()?;
            return (duration >= delay).then_some(incident.notice);
        };
        let incident = self.active.get_or_insert_with(|| Incident {
            start: now,
            notice: Notice(Arc::new(Mutex::new(Report {
                at,
                reason,
                end: None,
                resolved: None,
            }))),
            alert_at: Some(now + delay),
        });
        if now < incident.alert_at? {
            return None;
        }
        incident.alert_at = None;
        Some(incident.notice.clone())
    }
}
