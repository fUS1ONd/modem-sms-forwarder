#![forbid(unsafe_code)]

use crate::{
    Filters,
    hilink::Sms,
    sms_codes,
    telegram::{EntityKind, OutgoingMarkup, TextEntity, entity_for_byte_range},
};
use jiff::{Timestamp, civil::DateTime, tz::TimeZone};
use ring::digest::{Context, SHA256};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

const MULTIPART_WATCH_WINDOW: Duration = Duration::from_secs(5);
const INITIAL_MULTIPART_FRESH_SECS: i64 = 60;

pub(crate) type MessageSlot = Arc<OnceLock<i64>>;

fn hash_fields(fields: &[&str]) -> [u8; 32] {
    let mut digest = Context::new(&SHA256);
    for field in fields {
        digest.update(&(field.len() as u64).to_be_bytes());
        digest.update(field.as_bytes());
    }
    digest.finish().as_ref().try_into().unwrap()
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct Identity(u32, [u8; 32]);

impl Sms {
    pub fn identity(&self) -> Identity {
        Identity(
            self.index,
            hash_fields(&[&self.sender, &self.date, &self.content]),
        )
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
    pub message_slot: Option<MessageSlot>,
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

    fn notification(
        &self,
        sms: Sms,
        now: Timestamp,
        detected: Instant,
        message_slot: Option<MessageSlot>,
    ) -> Notification {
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
            message_slot,
            detected,
            received,
        }
    }
}

struct TrackedMultipart {
    sender_date_hash: [u8; 32],
    content_len: usize,
    content_hash: [u8; 32],
    slot: Option<MessageSlot>,
}

impl TrackedMultipart {
    fn new(sms: &Sms, slot: Option<MessageSlot>) -> Self {
        Self {
            sender_date_hash: hash_fields(&[&sms.sender, &sms.date]),
            content_len: sms.content.len(),
            content_hash: hash_fields(&[&sms.content]),
            slot,
        }
    }

    fn try_grow(&mut self, sms: &Sms) -> bool {
        if self.sender_date_hash != hash_fields(&[&sms.sender, &sms.date])
            || sms.content.len() <= self.content_len
            || !sms
                .content
                .get(..self.content_len)
                .is_some_and(|prefix| hash_fields(&[prefix]) == self.content_hash)
        {
            return false;
        }
        self.content_len = sms.content.len();
        self.content_hash = hash_fields(&[&sms.content]);
        true
    }
}

#[derive(Default)]
pub(crate) struct Inbox {
    seen: HashSet<Identity>,
    multipart: HashMap<u32, TrackedMultipart>,
    watch_until: Option<Instant>,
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

    pub fn is_watching_multipart(&self, now: Instant) -> bool {
        !self.multipart.is_empty() && self.watch_until.is_some_and(|until| now < until)
    }

    pub fn accept(
        &mut self,
        page: Vec<Sms>,
        complete_snapshot: bool,
        filters: &Filters,
        format: &Formatter<'_>,
        now: Timestamp,
        detected: Instant,
    ) -> Batch {
        // Подтверждённое исчезновение записи освобождает индекс, чтобы новая SMS не склеилась со старой.
        if complete_snapshot && !self.multipart.is_empty() {
            let present: HashSet<u32> = page.iter().map(|sms| sms.index).collect();
            self.multipart.retain(|idx, _| present.contains(idx));
            if self.multipart.is_empty() {
                self.watch_until = None;
            }
        }
        self.latest = page.first().map(Sms::identity);
        let mut batch = Batch::default();
        for sms in page.into_iter().rev() {
            if !self.seen.insert(sms.identity()) {
                continue;
            }
            batch.new += 1;
            let is_multipart =
                sms.is_multipart() && !sms.date.trim().is_empty() && !sms.content.is_empty();
            if is_multipart
                && let Some(entry) = self.multipart.get_mut(&sms.index)
                && entry.try_grow(&sms)
            {
                if filters.excludes(&sms.sender) {
                    batch.excluded += 1;
                } else if let Some(slot) = &entry.slot {
                    self.watch_until = Some(detected + MULTIPART_WATCH_WINDOW);
                    batch.pending.push(format.notification(
                        sms,
                        now,
                        detected,
                        Some(Arc::clone(slot)),
                    ));
                }
                continue;
            }
            self.multipart.remove(&sms.index);
            let excluded = filters.excludes(&sms.sender);
            let deliver = !excluded && (self.initialized || sms.unread);
            if excluded {
                batch.excluded += 1;
            }
            let slot = if is_multipart {
                let slot = deliver.then(|| Arc::new(OnceLock::new()));
                // Подавленные и старые составные записи на старте не должны запускать полные снимки.
                if deliver
                    && (self.initialized
                        || format.received(&sms.date, now).is_none_or(|ts| {
                            now.as_second().saturating_sub(ts.as_second())
                                <= INITIAL_MULTIPART_FRESH_SECS
                        }))
                {
                    self.watch_until = Some(detected + MULTIPART_WATCH_WINDOW);
                }
                self.multipart
                    .insert(sms.index, TrackedMultipart::new(&sms, slot.clone()));
                slot
            } else {
                None
            };
            if deliver {
                batch
                    .pending
                    .push(format.notification(sms, now, detected, slot));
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
            sms_type: None,
        }
    }

    #[test]
    fn empty_snapshot_still_starts_live_delivery() {
        let config = crate::Config::parse(include_str!("../config.example.toml")).unwrap();
        let format = Formatter::new(&config).unwrap();
        let mut inbox = Inbox::default();
        let mut detected = Instant::now();
        let mut now: Timestamp = "2026-03-01T10:00:00Z".parse().unwrap();
        let empty = inbox.accept(vec![], true, &config.filters, &format, now, detected);
        assert!(empty.pending.is_empty());
        assert!(!inbox.changed(None));
        let interval = std::time::Duration::from_secs(1);
        detected += interval;
        now += interval;
        let mut read = sms(1, "Sender", "", "new");
        read.unread = false;
        assert!(inbox.changed(Some(&read)));
        let live = inbox.accept(vec![read], true, &config.filters, &format, now, detected);
        assert_eq!(live.pending.len(), 1);
        assert_eq!(live.pending[0].detected, detected);
        assert!(live.pending[0].text.contains("обнаружено 01.03 13:00"));
        let unread = sms(1, "Sender", "", "new");
        assert!(!inbox.changed(Some(&unread)));
        assert!(
            inbox
                .accept(vec![unread], true, &config.filters, &format, now, detected)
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
            let batch = inbox.accept(page, true, &config.filters, &format, now, detected);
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
                .notification(sms(1, "Sender", date, body), now, Instant::now(), None)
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
            None,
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
            None,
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

    fn multipart(index: u32, sender: &str, date: &str, content: &str, unread: bool) -> Sms {
        Sms {
            index,
            sender: sender.into(),
            date: date.into(),
            content: content.into(),
            unread,
            sms_type: Some(2),
        }
    }

    struct TestInbox {
        config: crate::Config,
        inbox: Inbox,
        start: Instant,
        now: Timestamp,
    }

    impl TestInbox {
        fn new(excluded: &[&str]) -> Self {
            let mut config = crate::Config::parse(include_str!("../config.example.toml")).unwrap();
            config
                .filters
                .excluded_senders
                .extend(excluded.iter().map(|s| (*s).into()));
            Self {
                config,
                inbox: Inbox::default(),
                start: Instant::now(),
                now: "2026-03-01T10:00:00Z".parse().unwrap(),
            }
        }

        fn live() -> Self {
            let mut test = Self::new(&[]);
            test.accept(vec![], true, 0);
            test
        }

        fn accept(&mut self, page: Vec<Sms>, complete: bool, offset_secs: u64) -> Batch {
            let format = Formatter::new(&self.config).unwrap();
            let offset = Duration::from_secs(offset_secs);
            self.inbox.accept(
                page,
                complete,
                &self.config.filters,
                &format,
                self.now + offset,
                self.start + offset,
            )
        }

        fn watching(&self, offset_secs: u64) -> bool {
            self.inbox
                .is_watching_multipart(self.start + Duration::from_secs(offset_secs))
        }
    }

    fn slot_id(batch: &Batch) -> Option<i64> {
        batch.pending[0]
            .message_slot
            .as_ref()
            .and_then(|s| s.get().copied())
    }

    #[test]
    fn multipart_growth_shares_slot_and_extends_watch_window() {
        let mut t = TestInbox::live();
        let part1 = "а".repeat(67);
        let part2 = format!("{part1}{}", "б".repeat(67));
        let part3 = format!("{part2}{}", "в".repeat(67));
        let part4 = format!("{part3}конец!");

        let b1 = t.accept(
            vec![multipart(10, "Shop", "2026-03-01 13:00:00", &part1, true)],
            true,
            0,
        );
        assert_eq!(b1.pending.len(), 1);
        b1.pending[0]
            .message_slot
            .as_ref()
            .unwrap()
            .set(777)
            .unwrap();
        assert!(t.watching(4) && !t.watching(5));

        for (offset, text) in [(2, &part2), (6, &part3), (30, &part4)] {
            let batch = t.accept(
                vec![multipart(10, "Shop", "2026-03-01 13:00:00", text, true)],
                offset != 30,
                offset,
            );
            assert_eq!(
                (batch.new, batch.pending.len(), slot_id(&batch)),
                (1, 1, Some(777))
            );
            assert!(t.watching(offset + 4) && !t.watching(offset + 5));
        }
    }

    #[test]
    fn multipart_slot_resets_on_reuse_removal_and_edge_inputs() {
        let mut t = TestInbox::live();
        let b0 = t.accept(
            vec![multipart(5, "Bank", "2026-03-01 13:00:00", "Начало", true)],
            true,
            0,
        );
        b0.pending[0]
            .message_slot
            .as_ref()
            .unwrap()
            .set(10)
            .unwrap();

        // Неполный снимок без записи не сбрасывает слот; подтверждённое исчезновение сбрасывает.
        t.accept(vec![], false, 0);
        let cont = t.accept(
            vec![multipart(
                5,
                "Bank",
                "2026-03-01 13:00:00",
                "Начало и хвост",
                true,
            )],
            false,
            1,
        );
        assert_eq!(slot_id(&cont), Some(10));

        t.accept(vec![], true, 1);
        assert!(!t.watching(2));
        let reused = t.accept(
            vec![multipart(
                5,
                "Bank",
                "2026-03-01 13:00:00",
                "Начало и хвост плюс новое",
                true,
            )],
            true,
            2,
        );
        assert_eq!(slot_id(&reused), None);
        reused.pending[0]
            .message_slot
            .as_ref()
            .unwrap()
            .set(20)
            .unwrap();

        // Другой текст (не префикс), дата, отправитель и SmsType=1 сбрасывают старый слот (M3).
        let replacements = [
            multipart(5, "Bank", "2026-03-01 13:00:00", "Другой текст", true),
            multipart(
                5,
                "Bank",
                "2026-03-01 13:00:01",
                "Другой текст и хвост",
                true,
            ),
            multipart(
                5,
                "Other",
                "2026-03-01 13:00:01",
                "Другой текст и хвост 2",
                true,
            ),
            Sms {
                index: 5,
                sender: "Other".into(),
                date: "2026-03-01 13:00:01".into(),
                content: "Обычная".into(),
                unread: true,
                sms_type: Some(1),
            },
            // Возврат SmsType=2 с прежним префиксом после SmsType=1 обязан получить новый пустой слот.
            multipart(
                5,
                "Other",
                "2026-03-01 13:00:01",
                "Другой текст и хвост 2 и 3",
                true,
            ),
        ];
        for (i, candidate) in replacements.into_iter().enumerate() {
            let expected_slot = candidate.is_multipart();
            let b = t.accept(vec![candidate], true, 3 + i as u64);
            assert_eq!(b.pending.len(), 1);
            assert_eq!(b.pending[0].message_slot.is_some(), expected_slot);
            assert_eq!(slot_id(&b), None);
            if let Some(slot) = &b.pending[0].message_slot {
                slot.set(21 + i as i64).unwrap();
            }
        }

        // M2: пробельная Date не считается составной; M3: невалидная граница UTF-8 (2 байта внутри 4-байтового 🚀) не паникует.
        let mut t2 = TestInbox::live();
        let ws1 = t2.accept(vec![multipart(11, "W", "   \t ", "Пробел", true)], true, 0);
        assert!(ws1.pending[0].message_slot.is_none() && !t2.watching(0));
        let ws2 = t2.accept(
            vec![multipart(11, "W", "   \t ", "Пробел и хвост", true)],
            true,
            1,
        );
        assert!(ws2.pending[0].message_slot.is_none());

        let u1 = t2.accept(
            vec![multipart(12, "U", "2026-03-01 13:00:00", "а", true)],
            true,
            2,
        );
        u1.pending[0]
            .message_slot
            .as_ref()
            .unwrap()
            .set(30)
            .unwrap();
        let u2 = t2.accept(
            vec![multipart(12, "U", "2026-03-01 13:00:00", "🚀", true)],
            true,
            3,
        );
        assert_eq!(slot_id(&u2), None);
        u2.pending[0]
            .message_slot
            .as_ref()
            .unwrap()
            .set(31)
            .unwrap();
        let u3 = t2.accept(
            vec![multipart(12, "U", "2026-03-01 13:00:00", "🚀 финал", true)],
            true,
            4,
        );
        assert_eq!(slot_id(&u3), Some(31));

        // M9: пустой Content при SmsType=2 никогда не взводит окно watch_until.
        let mut t3 = TestInbox::live();
        let empty = t3.accept(
            vec![multipart(40, "E", "2026-03-01 13:00:00", "", true)],
            true,
            0,
        );
        assert_eq!(empty.pending.len(), 1);
        assert!(empty.pending[0].message_slot.is_none() && !t3.watching(0));
    }

    #[test]
    fn multipart_initial_sync_and_suppressed_watch_policy() {
        // Старая непрочитанная SmsType=2 на старте не включает 5 с окно, но отслеживает поздний рост.
        let mut old = TestInbox::new(&[]);
        let b0 = old.accept(
            vec![
                multipart(2, "Shop", "2026-03-01 12:58:00", "старая часть", true),
                multipart(1, "Shop", "2026-03-01 12:58:00", "прочитанная", false),
            ],
            true,
            0,
        );
        assert!(!old.watching(0));
        assert_eq!(b0.pending.len(), 1);
        b0.pending[0]
            .message_slot
            .as_ref()
            .unwrap()
            .set(55)
            .unwrap();

        let grown = old.accept(
            vec![
                multipart(
                    2,
                    "Shop",
                    "2026-03-01 12:58:00",
                    "старая часть и хвост",
                    false,
                ),
                multipart(
                    1,
                    "Shop",
                    "2026-03-01 12:58:00",
                    "прочитанная и хвост",
                    false,
                ),
            ],
            true,
            2,
        );
        assert_eq!((grown.pending.len(), slot_id(&grown)), (1, Some(55)));
        assert!(old.watching(6));

        // Свежая (<= 60 с) непрочитанная SmsType=2 на старте сразу включает 5 с окно.
        let mut fresh = TestInbox::new(&[]);
        fresh.accept(
            vec![multipart(
                3,
                "Shop",
                "2026-03-01 12:59:30",
                "свежая часть",
                true,
            )],
            true,
            0,
        );
        assert!(fresh.watching(4) && !fresh.watching(5));

        // Прочитанные на старте и исключённые отправители никогда не включают и не продлевают окно.
        let mut muted = TestInbox::new(&["Muted"]);
        let init = muted.accept(
            vec![
                multipart(3, "Shop", "2026-03-01 12:59:45", "свежая", false),
                multipart(2, "Shop", "1970-01-01 03:00:00", "эпоха", false),
                multipart(1, "Shop", "broken", "битая", false),
            ],
            true,
            0,
        );
        assert!(init.pending.is_empty() && !muted.watching(0));

        let excl = muted.accept(
            vec![multipart(4, "MUTED", "2026-03-01 13:00:01", "спам", true)],
            false,
            1,
        );
        assert!(excl.pending.is_empty() && excl.excluded == 1 && !muted.watching(1));

        let grown_muted = muted.accept(
            vec![
                multipart(4, "MUTED", "2026-03-01 13:00:01", "спам и хвост", true),
                multipart(3, "Shop", "2026-03-01 12:59:45", "свежая и хвост", false),
                multipart(2, "Shop", "1970-01-01 03:00:00", "эпоха и хвост", false),
                multipart(1, "Shop", "broken", "битая и хвост", false),
            ],
            true,
            2,
        );
        assert!(grown_muted.pending.is_empty() && grown_muted.excluded == 1 && !muted.watching(2));
    }

    #[test]
    fn prop_multipart_growth_markup_utf16_and_button_invariants() {
        let mut state = 0x5EED_CAFE_BABE_1234u64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let fragments = [
            "Привет ",
            "🚀🔥",
            "\u{200F}RTL ",
            "Код: 0042",
            "81",
            " OTP: 123456 ",
            "G-987654 ",
            "Карта *4321 ",
            "Сумма 1500 ₽. ",
            "Повтор: 004281 ",
            "\n@example.invalid #123456",
            "999999999999",
        ];
        let senders = ["Bank", "Код 999999 🚀", "Магазин", "\u{200F}Sender"];
        for _ in 0..250 {
            let sender = senders[next() as usize % senders.len()];
            let mut body = String::new();
            for _ in 0..(2 + next() as usize % 4) {
                body.push_str(fragments[next() as usize % fragments.len()]);
                let full_text = format!("{body}\n\n{sender}, SIM 0012, 01.03 12:00");
                let extraction = sms_codes::extract(&body);
                let markup = sms_codes::build_markup(&full_text, 0, &body, &extraction);
                if extraction.matches.is_empty() {
                    assert!(markup.is_none());
                    continue;
                }
                let markup = markup.unwrap();
                let units: Vec<u16> = full_text.encode_utf16().collect();
                let body_utf16 = body.encode_utf16().count();
                let mut prev_end = 0;
                for (entity, m) in markup.entities.iter().zip(&extraction.matches) {
                    assert!(entity.length > 0 && entity.offset >= prev_end);
                    assert!(entity.offset + entity.length <= body_utf16);
                    let got =
                        String::from_utf16(&units[entity.offset..entity.offset + entity.length])
                            .unwrap();
                    assert_eq!(Some(got.as_str()), m.slice(&body));
                    prev_end = entity.offset + entity.length;
                }
                let mut seen = HashSet::new();
                let expected: Vec<&str> = extraction
                    .matches
                    .iter()
                    .filter(|m| seen.insert(m.copy_value.as_str()))
                    .map(|m| m.copy_value.as_str())
                    .collect();
                assert_eq!(markup.copy_buttons, expected);
            }
        }
    }
}
