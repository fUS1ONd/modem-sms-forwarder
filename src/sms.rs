#![forbid(unsafe_code)]

use crate::{
    Filters,
    hilink::Sms,
    sms_codes,
    telegram::{EntityKind, OutgoingMarkup, TextEntity, entity_for_byte_range},
};
use jiff::{Timestamp, civil::DateTime, tz::TimeZone};
use ring::digest::{Context, SHA256};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct Identity(u32, [u8; 32]);

impl Sms {
    pub fn identity(&self) -> Identity {
        let mut digest = Context::new(&SHA256);
        for field in [&self.sender, &self.date, &self.content] {
            digest.update(&(field.len() as u64).to_be_bytes());
            digest.update(field.as_bytes());
        }
        Identity(self.index, digest.finish().as_ref().try_into().unwrap())
    }
}

impl Filters {
    pub(crate) fn excludes(&self, sender: &str) -> bool {
        let sender = sender.to_lowercase();
        self.excluded_senders
            .iter()
            .any(|name| name.to_lowercase() == sender)
    }
}

pub(crate) struct Notification {
    pub sender: String,
    pub text: String,
    pub markup: Option<OutgoingMarkup>,
    pub detected: Instant,
    received: Option<Timestamp>,
}

pub(crate) struct Formatter<'a> {
    zone: TimeZone,
    suffix: &'a str,
}

impl<'a> Formatter<'a> {
    pub fn new(config: &'a crate::Config) -> Option<Self> {
        let (name, data) = jiff_tzdb::get(&config.formatting.timezone)?;
        Some(Self {
            zone: TimeZone::tzif(name, data).ok()?,
            suffix: &config.modem.sim_suffix,
        })
    }

    pub fn suffix(&self) -> &str {
        self.suffix
    }

    pub fn short_datetime(&self, timestamp: Timestamp) -> String {
        let local = timestamp.to_zoned(self.zone.clone());
        local.strftime("%d.%m %H:%M").to_string()
    }

    pub fn short_time(&self, timestamp: Timestamp) -> String {
        let local = timestamp.to_zoned(self.zone.clone());
        local.strftime("%H:%M").to_string()
    }

    pub fn interval(&self, start: Timestamp, end: Timestamp) -> String {
        let z_start = start.to_zoned(self.zone.clone());
        let z_end = end.to_zoned(self.zone.clone());
        if z_start.date() == z_end.date() {
            format!("{}–{}", z_start.strftime("%H:%M"), z_end.strftime("%H:%M"))
        } else {
            format!(
                "{}–{}",
                z_start.strftime("%d.%m %H:%M"),
                z_end.strftime("%d.%m %H:%M")
            )
        }
    }

    pub fn duration(duration: Duration) -> String {
        let secs = duration.as_secs();
        if secs < 60 {
            return format!("{secs} с");
        }
        if secs < 3600 {
            let mins = secs / 60;
            let rem = secs % 60;
            return if rem == 0 {
                format!("{mins} мин")
            } else {
                format!("{mins} мин {rem} с")
            };
        }
        if secs < 86_400 {
            let hours = secs / 3600;
            let mins = (secs % 3600) / 60;
            return if mins == 0 {
                format!("{hours} ч")
            } else {
                format!("{hours} ч {mins} мин")
            };
        }
        let days = secs / 86_400;
        let hours = (secs % 86_400) / 3600;
        if hours == 0 {
            format!("{days} д")
        } else {
            format!("{days} д {hours} ч")
        }
    }

    fn received(&self, date: &str, now: Timestamp) -> Option<Timestamp> {
        // Без смещения часы модема считаем местными. При переводе часов время может быть неоднозначным.
        let date = date.trim();
        let timestamp = date.parse::<Timestamp>().ok().or_else(|| {
            let local = DateTime::strptime("%Y-%m-%d %H:%M:%S", date).ok()?;
            self.zone.to_ambiguous_timestamp(local).unambiguous().ok()
        })?;
        (timestamp.as_second() <= now.as_second() + 300
            && timestamp.to_zoned(self.zone.clone()).year() >= 2000)
            .then_some(timestamp)
    }

    fn notification(&self, sms: Sms, now: Timestamp, detected: Instant) -> Notification {
        let received = self.received(&sms.date, now);
        let prefix = if received.is_some() {
            ""
        } else {
            "обнаружено "
        };
        let time = self.short_datetime(received.unwrap_or(now));
        let meta = format!("SIM {}, {prefix}{time}", self.suffix);
        let footer_start = sms.content.len() + 2;
        let (text, sender_range, meta_start) = if sms.sender.is_empty() {
            (format!("{}\n\n{meta}", sms.content), None, footer_start)
        } else {
            let sender_end = footer_start + sms.sender.len();
            let meta_start = sender_end + 2;
            (
                format!("{}\n\n{}, {meta}", sms.content, sms.sender),
                Some((footer_start, sender_end)),
                meta_start,
            )
        };

        let extraction = sms_codes::extract(&sms.content);
        let code_markup = sms_codes::build_markup(&text, 0, &sms.content, &extraction);
        let mut entities = Vec::new();
        let mut copy_buttons = Vec::new();
        if let Some(cm) = code_markup {
            entities.extend(cm.entities.into_iter().map(|e| TextEntity {
                kind: EntityKind::Code,
                offset: e.offset,
                length: e.length,
            }));
            copy_buttons = cm.copy_buttons;
        }
        if let Some((start, end)) = sender_range
            && let Some(e) = entity_for_byte_range(&text, EntityKind::Bold, start, end)
        {
            entities.push(e);
        }
        if let Some(e) = entity_for_byte_range(&text, EntityKind::Italic, meta_start, text.len()) {
            entities.push(e);
        }
        let markup = (!entities.is_empty() || !copy_buttons.is_empty()).then_some(OutgoingMarkup {
            entities,
            copy_buttons,
        });
        Notification {
            sender: sms.sender,
            text,
            markup,
            detected,
            received,
        }
    }
}

#[derive(Default)]
pub(crate) struct Inbox {
    seen: std::collections::HashSet<Identity>,
    latest: Option<Identity>,
    pub initialized: bool,
}

#[derive(Default)]
pub(crate) struct Batch {
    pub pending: Vec<Notification>,
    pub new: usize,
    pub excluded: usize,
}

impl Inbox {
    pub fn latest(&self) -> Option<Identity> {
        self.latest
    }

    pub fn changed(&self, latest: Option<&Sms>) -> bool {
        latest.map(Sms::identity) != self.latest
    }

    pub fn accept(
        &mut self,
        page: Vec<Sms>,
        filters: &Filters,
        format: &Formatter<'_>,
        now: Timestamp,
        detected: Instant,
    ) -> Batch {
        self.latest = page.first().map(Sms::identity);
        let mut batch = Batch::default();
        for sms in page.into_iter().rev() {
            if !self.seen.insert(sms.identity()) {
                continue;
            }
            batch.new += 1;
            if filters.excludes(&sms.sender) {
                batch.excluded += 1;
            } else if self.initialized || sms.unread {
                batch.pending.push(format.notification(sms, now, detected));
            }
        }
        // При смешанных датах попарное сравнение с порядком модема было бы нетранзитивным.
        if batch.pending.iter().all(|n| n.received.is_some()) {
            batch.pending.sort_by_key(|n| n.received);
        }
        self.initialized = true;
        batch
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sms(index: u32, sender: &str, date: &str, content: &str) -> Sms {
        Sms {
            index,
            sender: sender.into(),
            date: date.into(),
            content: content.into(),
            unread: true,
        }
    }

    #[test]
    fn empty_snapshot_still_starts_live_delivery() {
        let config = crate::Config::parse(include_str!("../config.example.toml")).unwrap();
        let format = Formatter::new(&config).unwrap();
        let mut inbox = Inbox::default();
        let mut detected = Instant::now();
        let mut now: Timestamp = "2026-03-01T10:00:00Z".parse().unwrap();
        let empty = inbox.accept(vec![], &config.filters, &format, now, detected);
        assert!(empty.pending.is_empty());
        assert!(!inbox.changed(None));
        let interval = std::time::Duration::from_secs(1);
        detected += interval;
        now += interval;
        let mut read = sms(1, "Sender", "", "new");
        read.unread = false;
        assert!(inbox.changed(Some(&read)));
        let live = inbox.accept(vec![read], &config.filters, &format, now, detected);
        assert_eq!(live.pending.len(), 1);
        assert_eq!(live.pending[0].detected, detected);
        assert!(live.pending[0].text.contains("обнаружено 01.03 13:00"));
        let unread = sms(1, "Sender", "", "new");
        assert!(!inbox.changed(Some(&unread)));
        assert!(
            inbox
                .accept(vec![unread], &config.filters, &format, now, detected)
                .pending
                .is_empty()
        );
    }

    #[test]
    fn fifo_uses_stable_chronology_or_reverse_modem_order() {
        let config = crate::Config::parse(include_str!("../config.example.toml")).unwrap();
        let format = Formatter::new(&config).unwrap();
        let now = "2026-03-01T10:00:00Z".parse().unwrap();
        let detected = Instant::now();
        let order = |date| {
            let page = vec![
                sms(1, "A", "2024-01-01 10:00:00", ""),
                sms(2, "B", date, ""),
                sms(3, "C", "2024-01-01 11:00:00", ""),
            ];
            let mut inbox = Inbox::default();
            let batch = inbox.accept(page, &config.filters, &format, now, detected);
            batch
                .pending
                .into_iter()
                .map(|n| n.sender)
                .collect::<Vec<_>>()
        };
        assert_eq!(order("2024-01-01 10:00:00"), ["B", "A", "C"]);
        assert_eq!(order("bad"), ["C", "B", "A"]);
    }
    #[test]
    fn notification_preserves_text_and_labels_unreliable_dates() {
        let config = crate::Config::parse(include_str!("../config.example.toml")).unwrap();
        let format = Formatter::new(&config).unwrap();
        let now = "2026-03-01T10:00:00Z".parse().unwrap();
        let body = " 🚀 _x_ <b>&\nhttps://example.invalid/a?b=c ";
        let message = |date| {
            format
                .notification(sms(1, "Sender", date, body), now, Instant::now())
                .text
        };
        assert_eq!(
            message("2026-02-28 11:22:33"),
            format!("{body}\n\nSender, SIM 0012, 28.02 11:22")
        );
        assert!(message("2026-02-28T11:22:33Z").contains("28.02 14:22"));
        for date in [
            "",
            "broken",
            "1970-01-01 03:00:00",
            "2026-02-30 12:00:00",
            "2026-03-02 12:00:00",
        ] {
            assert!(message(date).contains("обнаружено 01.03 13:00"));
        }
    }

    #[test]
    fn identity_ignores_read_status_but_preserves_tuple_boundaries() {
        let mut original = sms(1, "AB", "C", "text");
        let key = original.identity();
        original.unread = false;
        assert!(original.identity() == key);
        for changed in [
            sms(2, "AB", "C", "text"),
            sms(1, "AB", "C", "other"),
            sms(1, "A", "BC", "text"),
            sms(1, "AB", "D", "text"),
            sms(1, "X", "C", "text"),
        ] {
            assert!(changed.identity() != key);
        }
        let filter = Filters {
            excluded_senders: vec!["Банк".into()],
        };
        assert!(filter.excludes("БАнК"));
        assert!(!filter.excludes("Банк+"));
        assert!(!filter.excludes(" Банк"));
    }

    #[test]
    fn extracts_codes_only_from_sms_body_never_from_header() {
        let config = crate::Config::parse(include_str!("../config.example.toml")).unwrap();
        let format = Formatter::new(&config).unwrap();
        let now = "2026-03-01T10:00:00Z".parse().unwrap();

        let no_code = format.notification(
            sms(
                1,
                "Код 999999",
                "2026-02-28 11:22:33",
                "Оплата 1500 ₽ выполнена",
            ),
            now,
            Instant::now(),
        );
        let no_code_markup = no_code.markup.expect("должна быть типографика подписи");
        assert!(no_code_markup.copy_buttons.is_empty());
        let no_code_units: Vec<u16> = no_code.text.encode_utf16().collect();
        let no_code_entities: Vec<(EntityKind, String)> = no_code_markup
            .entities
            .iter()
            .map(|e| {
                (
                    e.kind,
                    String::from_utf16(&no_code_units[e.offset..e.offset + e.length]).unwrap(),
                )
            })
            .collect();
        assert_eq!(
            no_code_entities,
            vec![
                (EntityKind::Bold, "Код 999999".into()),
                (EntityKind::Italic, "SIM 0012, 28.02 11:22".into()),
            ]
        );

        let with_code = format.notification(
            sms(
                2,
                "Код 999999 🚀",
                "2026-02-28 11:22:33",
                "🔑 Ваш код: 0042. Повтор: 0042. OTP: 123456",
            ),
            now,
            Instant::now(),
        );
        assert_eq!(
            with_code.text,
            "🔑 Ваш код: 0042. Повтор: 0042. OTP: 123456\n\nКод 999999 🚀, SIM 0012, 28.02 11:22"
        );
        let markup = with_code.markup.expect("должно быть оформление кодов");
        assert_eq!(markup.copy_buttons, vec!["0042", "123456"]);
        let units: Vec<u16> = with_code.text.encode_utf16().collect();
        let recovered: Vec<(EntityKind, String)> = markup
            .entities
            .iter()
            .map(|e| {
                (
                    e.kind,
                    String::from_utf16(&units[e.offset..e.offset + e.length]).unwrap(),
                )
            })
            .collect();
        assert_eq!(
            recovered,
            vec![
                (EntityKind::Code, "0042".into()),
                (EntityKind::Code, "0042".into()),
                (EntityKind::Code, "123456".into()),
                (EntityKind::Bold, "Код 999999 🚀".into()),
                (EntityKind::Italic, "SIM 0012, 28.02 11:22".into()),
            ]
        );
    }

    #[test]
    fn formats_human_readable_durations_and_intervals() {
        let config = crate::Config::parse(include_str!("../config.example.toml")).unwrap();
        let format = Formatter::new(&config).unwrap();
        assert_eq!(Formatter::duration(Duration::from_secs(0)), "0 с");
        assert_eq!(Formatter::duration(Duration::from_secs(59)), "59 с");
        assert_eq!(Formatter::duration(Duration::from_secs(60)), "1 мин");
        assert_eq!(Formatter::duration(Duration::from_secs(269)), "4 мин 29 с");
        assert_eq!(Formatter::duration(Duration::from_secs(376)), "6 мин 16 с");
        assert_eq!(Formatter::duration(Duration::from_secs(3600)), "1 ч");
        assert_eq!(Formatter::duration(Duration::from_secs(4320)), "1 ч 12 мин");
        assert_eq!(Formatter::duration(Duration::from_secs(86_400)), "1 д");
        assert_eq!(Formatter::duration(Duration::from_secs(90_000)), "1 д 1 ч");

        let t1: Timestamp = "2026-06-15T09:34:00Z".parse().unwrap();
        let t2: Timestamp = "2026-06-15T09:41:12Z".parse().unwrap();
        let t3: Timestamp = "2026-06-16T00:05:00Z".parse().unwrap();
        assert_eq!(format.interval(t1, t2), "12:34–12:41");
        assert_eq!(format.interval(t1, t3), "15.06 12:34–16.06 03:05");
    }
}
