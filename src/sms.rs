#![forbid(unsafe_code)]

use crate::{
    Filters,
    hilink::Sms,
    sms_codes::{self, MessageMarkup},
};
use jiff::{Timestamp, civil::DateTime, tz::TimeZone};
use ring::digest::{Context, SHA256};
use std::time::Instant;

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
    pub markup: Option<MessageMarkup>,
    pub detected: Instant,
    received: Option<Timestamp>,
}

pub(crate) struct Formatter<'a> {
    zone: TimeZone,
    label: &'static str,
    suffix: &'a str,
}

impl<'a> Formatter<'a> {
    pub fn new(config: &'a crate::Config) -> Option<Self> {
        let (name, data) = jiff_tzdb::get(&config.formatting.timezone)?;
        Some(Self {
            zone: TimeZone::tzif(name, data).ok()?,
            label: if name == "Europe/Moscow" {
                "МСК"
            } else {
                name
            },
            suffix: &config.modem.sim_suffix,
        })
    }

    pub fn time(&self, timestamp: Timestamp) -> String {
        let local = timestamp.to_zoned(self.zone.clone());
        format!("{} {}", local.strftime("%d.%m.%Y %H:%M:%S"), self.label)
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
        let time = self.time(received.unwrap_or(now));
        let header = format!("{} · SIM {}\n{prefix}{time}\n\n", sms.sender, self.suffix);
        let extraction = sms_codes::extract(&sms.content);
        let text = format!("{header}{}", sms.content);
        let markup = sms_codes::build_markup(&text, header.len(), &sms.content, &extraction);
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
        assert!(
            live.pending[0]
                .text
                .contains("обнаружено 01.03.2026 13:00:01 МСК")
        );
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
            format!("Sender · SIM 0012\n28.02.2026 11:22:33 МСК\n\n{body}")
        );
        assert!(message("2026-02-28T11:22:33Z").contains("14:22:33 МСК"));
        for date in [
            "",
            "broken",
            "1970-01-01 03:00:00",
            "2026-02-30 12:00:00",
            "2026-03-02 12:00:00",
        ] {
            assert!(message(date).contains("обнаружено 01.03.2026 13:00:00 МСК"));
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
        assert!(no_code.markup.is_none());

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
            "Код 999999 🚀 · SIM 0012\n28.02.2026 11:22:33 МСК\n\n🔑 Ваш код: 0042. Повтор: 0042. OTP: 123456"
        );
        let markup = with_code.markup.expect("должно быть оформление кодов");
        assert_eq!(markup.copy_buttons, vec!["0042", "123456"]);
        let units: Vec<u16> = with_code.text.encode_utf16().collect();
        let recovered: Vec<String> = markup
            .entities
            .iter()
            .map(|e| String::from_utf16(&units[e.offset..e.offset + e.length]).unwrap())
            .collect();
        assert_eq!(recovered, vec!["0042", "0042", "123456"]);
    }
}
