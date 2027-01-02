use super::*;
use std::cell::Cell;

const OFFLINE: &str = "503 Service Unavailable\nMARK_device";

fn scenario(responses: &[&str], seconds: &[u64]) -> Vec<(u64, String)> {
    let (sent, requests) = modem::simulate(responses, |base| {
        let shared = Shared {
            config: Config::parse(include_str!("../config.example.toml")).unwrap(),
            depth: AtomicUsize::new(0),
        };
        let modem = hilink::Client::new(base, Duration::from_secs(1), Duration::from_secs(1), None);
        let (tx, rx) = mpsc::channel();
        let start = Instant::now();
        let now = Cell::new(start);
        let mut ticks = seconds.iter().copied().peekable();
        let mut sent = Vec::new();
        poll(
            &shared,
            tx,
            modem,
            || now.get(),
            Timestamp::now,
            |_| {
                let at = ticks.next().unwrap();
                let (batch, pending) = mpsc::channel();
                for item in rx.try_iter() {
                    batch.send(item).unwrap();
                }
                drop(batch);
                deliver(
                    &shared,
                    pending,
                    &mut tests::send_only(|text, _markup| {
                        sent.push((at, text.to_owned()));
                        Ok(())
                    }),
                    || now.get(),
                    |_| panic!("unexpected retry"),
                );
                if let Some(&next) = ticks.peek() {
                    now.set(start + Duration::from_secs(next));
                }
                ticks.peek().is_some()
            },
        );
        sent
    });
    assert_eq!(requests.len(), responses.len());
    for req in requests {
        assert!(matches!(
            req.line.as_str(),
            "GET /api/webserver/SesTokInfo HTTP/1.1"
                | "GET /api/sms/sms-count HTTP/1.1"
                | "GET /api/monitoring/status HTTP/1.1"
                | "POST /api/sms/sms-list HTTP/1.1"
        ));
    }
    sent
}

#[test]
fn offline_at_start_warns_once_at_120_seconds() {
    let sent = scenario(&[OFFLINE; 5], &[0, 60, 119, 120, 240]);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].0, 120);
    assert!(sent[0].1.contains("Модем не отвечает"));
}

const SESSION: &str =
    "<response><SesInfo>MARK_session</SesInfo><TokInfo>MARK_token</TokInfo></response>";
const EMPTY: &str = "<response><LocalInbox>0</LocalInbox></response>";
const PAGE: &str = "<response><Count>0</Count><Messages/></response>";
const PARTIAL: &str = "<response><Count>0</Count></response>";

#[test]
fn short_failure_is_silent_and_partial_snapshot_does_not_confirm_recovery() {
    let sent = scenario(
        &[
            OFFLINE, SESSION, EMPTY, PAGE, OK, OFFLINE, EMPTY, PARTIAL, EMPTY, PARTIAL, EMPTY,
            PAGE, OK, PAGE, EMPTY, OK,
        ],
        &[0, 119, 120, 240, 250, 260, 261],
    );
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0].0, 240);
    assert!(sent[0].1.contains("повреждён"));
    assert_eq!(sent[1].0, 260);
    assert!(sent[1].1.contains("восстановлен") && sent[1].1.contains("2 мин 20 с"));
}

const OK: &str = "<response><SimStatus>1</SimStatus><ServiceStatus>2</ServiceStatus><ConnectionStatus>902</ConnectionStatus></response>";
const UNKNOWN: &str = "<response><ConnectionStatus>902</ConnectionStatus></response>";

#[test]
fn radio_failure_keeps_forwarding_until_explicit_recovery() {
    for (status, reason) in [
        (
            "<response><SimStatus>255</SimStatus><ServiceStatus>0</ServiceStatus></response>",
            "SIM",
        ),
        ("<response><SimStatus>0</SimStatus></response>", "SIM"),
        (
            "<response><SimStatus>1</SimStatus><ServiceStatus>1</ServiceStatus></response>",
            "сети",
        ),
    ] {
        let item = "<response><Count>1</Count><Messages><Message><Index>7</Index><Phone>example</Phone><Smstat>1</Smstat><Content>item</Content></Message></Messages></response>";
        let count = "<response><LocalInbox>1</LocalInbox></response>";
        let sent = scenario(
            &[
                SESSION, EMPTY, PAGE, status, item, count, item, status, item, count, status, item,
                count, UNKNOWN, item, count, OK,
            ],
            &[0, 10, 120, 130, 140],
        );
        assert_eq!(sent.len(), 3);
        assert!(sent[0].1.starts_with("item\n\n"));
        assert_eq!(sent[1].0, 120);
        assert!(sent[1].1.contains(reason));
        assert_eq!(sent[2].0, 140);
        assert!(sent[2].1.contains("2 мин 20 с"));
    }
}

#[test]
fn retry_reflects_which_side_recovered_first() {
    for modem_first in [true, false] {
        let (sent, _) = modem::simulate(&[OFFLINE, OFFLINE, SESSION, EMPTY, PAGE, OK], |base| {
            let mut config = Config::parse(include_str!("../config.example.toml")).unwrap();
            config.formatting.timezone = "Asia/Tokyo".into();
            let shared = Shared {
                config,
                depth: AtomicUsize::new(0),
            };
            let (tx, rx) = mpsc::channel();
            let (release, resume) = mpsc::sync_channel(0);
            let start = Instant::now();
            let mut sent = Vec::new();
            thread::scope(|scope| {
                let shared = &shared;
                scope.spawn(move || {
                    let modem = hilink::Client::new(
                        base,
                        Duration::from_secs(1),
                        Duration::from_secs(1),
                        None,
                    );
                    let seconds = Cell::new(0);
                    poll(
                        shared,
                        tx,
                        modem,
                        || start + Duration::from_secs(seconds.get()),
                        || Timestamp::from_second(seconds.get() as i64).unwrap(),
                        |_| {
                            match seconds.get() {
                                0 => seconds.set(120),
                                120 => {
                                    resume.recv_timeout(Duration::from_secs(5)).unwrap();
                                    seconds.set(150);
                                }
                                _ => {
                                    if modem_first {
                                        resume.recv_timeout(Duration::from_secs(5)).unwrap();
                                    }
                                    return false;
                                }
                            }
                            true
                        },
                    );
                });
                let mut first = true;
                deliver(
                    shared,
                    rx,
                    &mut tests::send_only(|text, _markup| {
                        if std::mem::take(&mut first) {
                            assert!(text.contains("Модем не отвечает"));
                            return Err(DeliveryError::ChannelUnavailable);
                        }
                        sent.push(text.to_owned());
                        if !modem_first && sent.len() == 1 {
                            release.send(()).unwrap();
                        }
                        Ok(())
                    }),
                    Instant::now,
                    |delay| {
                        assert_eq!(delay, Duration::from_secs(1));
                        if modem_first {
                            release.send(()).unwrap();
                            release.send(()).unwrap();
                        }
                    },
                );
            });
            sent
        });
        if modem_first {
            assert_eq!(sent.len(), 1, "{sent:?}");
            assert!(sent[0].contains("Сбой приёма завершён"));
            assert!(sent[0].contains("09:00–09:02"));
        } else {
            assert_eq!(sent.len(), 2, "{sent:?}");
            assert!(sent[0].contains("Модем не отвечает"));
            assert!(sent[0].contains("09:00"));
            assert!(sent[1].contains("восстановлен"));
        }
        assert!(sent.last().unwrap().contains("2 мин 30 с"));
    }
}

#[test]
fn empty_inbox_and_optional_monitoring_never_require_an_internet_session() {
    for status in [
        OK,
        UNKNOWN,
        "<response><SimStatus>1</SimStatus></response>",
        "<response><ServiceStatus>2</ServiceStatus></response>",
        "404 Not Found\n",
        "501 Not Implemented\n",
        "<error><code>100002</code></error>",
    ] {
        let sent = scenario(
            &[
                SESSION, EMPTY, PAGE, status, PAGE, EMPTY, status, PAGE, EMPTY, OK,
            ],
            &[0, 120, 121],
        );
        assert!(sent.is_empty());
    }
}

#[test]
fn repeated_session_error_after_refresh_identifies_sms_api() {
    let expired = "<error><code>125002</code></error>";
    let denied = "<error><code>100003</code></error>";
    let sent = scenario(
        &[
            SESSION, expired, SESSION, expired, SESSION, denied, EMPTY, PAGE, OK,
        ],
        &[0, 120, 121, 122],
    );
    assert_eq!(sent.len(), 2);
    assert!(sent[0].1.contains("SMS API"));
    assert!(sent[1].1.contains("2 мин 2 с"));
}

#[test]
fn a_long_poll_interval_does_not_postpone_the_alert() {
    let (waits, _) = modem::simulate(&[OFFLINE; 3], |base| {
        let mut config = Config::parse(include_str!("../config.example.toml")).unwrap();
        config.polling.fast_interval_secs = 55;
        let shared = Shared {
            config,
            depth: AtomicUsize::new(0),
        };
        let (tx, _rx) = mpsc::channel();
        let now = Cell::new(Instant::now());
        let mut waits = Vec::new();
        let modem = hilink::Client::new(base, Duration::from_secs(1), Duration::from_secs(1), None);
        poll(
            &shared,
            tx,
            modem,
            || now.get(),
            Timestamp::now,
            |delay| {
                now.set(now.get() + delay);
                waits.push(delay.as_secs());
                waits.len() < 3
            },
        );
        waits
    });
    assert_eq!(waits, [55, 55, 10]);
}

#[test]
fn queued_incidents_collapse_independently_without_reordering_sms() {
    let count = "<response><LocalInbox>1</LocalInbox></response>";
    let first = "<response><Count>1</Count><Messages><Message><Index>7</Index><Phone>example</Phone><Smstat>0</Smstat><Content>first</Content></Message></Messages></response>";
    let second = first
        .replace("first", "second")
        .replace("<Smstat>0", "<Smstat>1");
    let (sent, _) = modem::simulate(
        &[
            SESSION, count, first, OK, OFFLINE, OFFLINE, count, &second, OK, OFFLINE, OFFLINE,
            count, &second, OK,
        ],
        |base| {
            let shared = Shared {
                config: Config::parse(include_str!("../config.example.toml")).unwrap(),
                depth: AtomicUsize::new(0),
            };
            let (tx, rx) = mpsc::channel();
            let start = Instant::now();
            let now = Cell::new(start);
            let mut steps = [1, 121, 160, 161, 281, 300].into_iter();
            let modem =
                hilink::Client::new(base, Duration::from_secs(1), Duration::from_secs(1), None);
            poll(
                &shared,
                tx,
                modem,
                || now.get(),
                Timestamp::now,
                |_| {
                    let Some(next) = steps.next() else {
                        return false;
                    };
                    now.set(start + Duration::from_secs(next));
                    true
                },
            );
            let mut sent = Vec::new();
            deliver(
                &shared,
                rx,
                &mut tests::send_only(|text, _markup| {
                    sent.push(text.to_owned());
                    Ok(())
                }),
                || now.get(),
                |_| panic!("unexpected retry"),
            );
            sent
        },
    );
    assert_eq!(sent.len(), 4);
    assert!(sent[0].starts_with("first\n\n"));
    assert!(sent[1].contains("Сбой приёма завершён") && sent[1].contains("2 мин 39 с"));
    assert!(sent[2].starts_with("second\n\n"));
    assert!(sent[3].contains("Сбой приёма завершён") && sent[3].contains("2 мин 19 с"));
}

#[test]
fn losing_modem_during_status_read_also_forces_a_complete_snapshot() {
    let count = "<response><LocalInbox>1</LocalInbox></response>";
    let recovered = "<response><Count>1</Count><Messages><Message><Index>7</Index><Phone>example</Phone><Smstat>1</Smstat><Content>recovered</Content></Message></Messages></response>";
    let sent = scenario(
        &[SESSION, EMPTY, PAGE, OFFLINE, count, recovered, OK],
        &[0, 1],
    );
    assert_eq!(sent.len(), 1);
    assert!(sent[0].1.starts_with("recovered\n\n"));
}
