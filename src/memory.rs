#[derive(Default)]
struct Usage([bool; 2]);

impl Usage {
    fn update(&mut self, used: u32, max: Option<u32>, thresholds: [u8; 2]) -> Vec<(u8, bool)> {
        let Some(max) = max.filter(|&max| max > 0 && used <= max) else {
            return Vec::new();
        };
        let mut changes = Vec::new();
        for (active, threshold) in self.0.iter_mut().zip(thresholds) {
            let reached = u64::from(used) * 100 >= u64::from(max) * u64::from(threshold);
            if *active != reached {
                *active = reached;
                changes.push((threshold, reached));
            }
        }
        changes
    }
}

#[derive(Default)]
pub(crate) struct Monitor {
    local: Usage,
    sim: Usage,
    sim_inbox: Option<u32>,
    sim_unread: Option<u32>,
}

fn grew(previous: &mut Option<u32>, current: Option<u32>) -> bool {
    current.is_some_and(|n| previous.replace(n).is_some_and(|old| n > old))
}

impl Monitor {
    pub fn observe(
        &mut self,
        counts: crate::hilink::Counts,
        config: &crate::Monitoring,
        mut log: impl FnMut(serde_json::Value),
    ) -> Vec<(&'static str, String)> {
        let mut notices = Vec::new();
        let thresholds = [config.memory_warn_percent, config.memory_full_percent];
        // Нулевая ёмкость не позволяет оценить заполнение, но рост счётчиков всё ещё виден.
        let sim = counts
            .sim
            .filter(|&n| counts.sim_max.is_none_or(|max| max == 0 || n <= max));
        let unread = counts.sim_unread.filter(|&n| {
            sim.is_none_or(|total| n <= total)
                && counts.sim_max.is_none_or(|max| max == 0 || n <= max)
        });
        let inbox_grew = grew(&mut self.sim_inbox, sim);
        let unread_grew = grew(&mut self.sim_unread, unread);
        if inbox_grew || unread_grew {
            log(
                serde_json::json!({"event":"sim_growth","component":"sim","inbox_grew":inbox_grew,"unread_grew":unread_grew}),
            );
            notices.push((
                "sim_growth",
                "Новые SMS в памяти SIM. Проверьте их вручную.".to_owned(),
            ));
        }
        for (component, label, usage, used, max) in [
            (
                "local",
                "модема",
                &mut self.local,
                Some(counts.local),
                counts.local_max,
            ),
            ("sim", "SIM", &mut self.sim, sim, counts.sim_max),
        ] {
            let Some(used) = used else { continue };
            for (threshold, reached) in usage.update(used, max, thresholds) {
                log(
                    serde_json::json!({"event":"memory","component":component,"threshold":threshold,"previous_reached":!reached,"reached":reached}),
                );
                if reached {
                    notices.push((
                        "memory",
                        format!(
                            "Память {label}: {threshold}% или больше. Освободите место вручную."
                        ),
                    ));
                }
            }
        }
        notices
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jump_to_full_crosses_both_thresholds_after_invalid_sample() {
        let mut state = Usage::default();
        for used in [89, 101] {
            assert!(state.update(used, Some(100), [90, 100]).is_empty());
        }
        assert_eq!(
            state.update(100, Some(100), [90, 100]),
            [(90, true), (100, true)]
        );
    }

    #[test]
    fn sim_growth_ignores_impossible_unread_and_works_without_capacity() {
        let mut monitor = Monitor::default();
        let mut observe = |inbox, unread| {
            monitor.observe(
                crate::hilink::Counts {
                    local: 0,
                    local_unread: None,
                    local_max: None,
                    sim: Some(inbox),
                    sim_unread: Some(unread),
                    sim_max: Some(0),
                },
                &crate::Monitoring::default(),
                |_| {},
            )
        };
        assert!(observe(2, 1).is_empty());
        assert!(observe(2, 3).is_empty());
        assert!(matches!(observe(3, 1).as_slice(), [("sim_growth", _)]));
    }

    #[test]
    fn thresholds_rearm_independently_only_on_valid_samples() {
        let mut state = Usage::default();
        let thresholds = [90, 100];
        for (used, max, expected) in [
            (89, Some(100), vec![]),
            (90, Some(100), vec![(90, true)]),
            (99, Some(100), vec![]),
            (100, Some(100), vec![(100, true)]),
            (100, Some(100), vec![]),
            (0, None, vec![]),
            (0, Some(0), vec![]),
            (100, Some(99), vec![]),
            (99, Some(100), vec![(100, false)]),
            (100, Some(100), vec![(100, true)]),
            (8, Some(9), vec![(90, false), (100, false)]),
            (10, Some(11), vec![(90, true)]),
            (u32::MAX, Some(u32::MAX), vec![(100, true)]),
        ] {
            assert_eq!(state.update(used, max, thresholds), expected);
        }
        assert_eq!(
            Usage::default().update(2, Some(3), [66, 67]),
            vec![(66, true)]
        );
    }
}
