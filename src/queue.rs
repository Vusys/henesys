use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub pid: u32,
    pub slots: u32,
    pub priority: bool,
    pub arrival_ns: u128,
    pub since: u64,
    pub label: String,
    pub cwd: String,
    /// Admitted ahead of an older waiter. Defaulted so entries from older henesys still parse.
    #[serde(default)]
    pub backfilled: bool,
}

#[derive(Debug, PartialEq)]
pub enum Decision {
    /// `backfilled` when the job starts ahead of an older waiter that does not fit.
    Admit {
        backfilled: bool,
    },
    Wait {
        position: usize,
        busy: u32,
    },
}

pub fn clamp(weight: u32, budget: u32) -> u32 {
    weight.min(budget)
}

pub fn sort_waiters(waiters: &mut [Entry]) {
    waiters.sort_by(|a, b| {
        b.priority
            .cmp(&a.priority)
            .then(a.arrival_ns.cmp(&b.arrival_ns))
            .then(a.pid.cmp(&b.pid))
    });
}

pub fn busy(holders: &[Entry]) -> u32 {
    holders.iter().map(|h| h.slots).sum()
}

// A waiter that has waited `cap` seconds without fitting is starving: nobody behind it may start
// until it does, so the slots it needs drain free.
fn starving(w: &Entry, now: u64, cap: u64) -> bool {
    now.saturating_sub(w.since) >= cap
}

// Every process runs this on the same snapshot under the mutex, so all agree on who starts.
//
// Walks the line ahead of me with the free slots: a waiter that fits keeps its slots (it starts
// on its next poll), and one that does not is passed (backfill) unless it is starving, or it is
// priority and I am not. `cap` 0 turns backfill off: only the head starts.
// waiters must already be sorted with sort_waiters and include me.
pub fn decide(
    budget: u32,
    holders: &[Entry],
    waiters: &[Entry],
    me: &Entry,
    now: u64,
    cap: u64,
) -> Decision {
    let busy = busy(holders);
    // A missing me is a bug; it must wait, even when the line is empty.
    let Some(i) = waiters
        .iter()
        .position(|w| w.pid == me.pid && w.arrival_ns == me.arrival_ns)
    else {
        return Decision::Wait {
            position: waiters.len() + 1,
            busy,
        };
    };
    let wait = Decision::Wait {
        position: i + 1,
        busy,
    };
    if cap == 0 && i > 0 {
        return wait;
    }
    let mut free = budget.saturating_sub(busy);
    let mut passed = false;
    for w in &waiters[..i] {
        if w.slots <= free {
            free -= w.slots;
        } else if starving(w, now, cap) || (w.priority && !me.priority) {
            return wait;
        } else {
            passed = true;
        }
    }
    if me.slots <= free {
        Decision::Admit { backfilled: passed }
    } else {
        wait
    }
}

/// The index of the waiter backfill is paused for, if any: the first one that is starving and
/// does not fit, with someone behind it that is held back. Same walk as `decide`.
pub fn paused_for(
    budget: u32,
    holders: &[Entry],
    waiters: &[Entry],
    now: u64,
    cap: u64,
) -> Option<usize> {
    if cap == 0 {
        return None;
    }
    let mut free = budget.saturating_sub(busy(holders));
    for (i, w) in waiters.iter().enumerate() {
        if w.slots <= free {
            free -= w.slots;
        } else if starving(w, now, cap) {
            return (i + 1 < waiters.len()).then_some(i);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(pid: u32, slots: u32, priority: bool, arrival_ns: u128) -> Entry {
        Entry {
            pid,
            slots,
            priority,
            arrival_ns,
            since: 0,
            label: String::new(),
            cwd: String::new(),
            backfilled: false,
        }
    }

    const ADMIT: Decision = Decision::Admit { backfilled: false };
    const BACKFILL: Decision = Decision::Admit { backfilled: true };

    // Backfill off: the 1.0.0-rc.2 rules.
    fn strict(budget: u32, holders: &[Entry], waiters: &[Entry], me: &Entry) -> Decision {
        decide(budget, holders, waiters, me, 0, 0)
    }

    // An entry that has waited `waited` seconds at now = 1000.
    fn waited(pid: u32, slots: u32, priority: bool, waited: u64) -> Entry {
        let mut e = entry(pid, slots, priority, u128::from(pid));
        e.since = 1000 - waited;
        e
    }

    const NOW: u64 = 1000;
    const CAP: u64 = 120;

    #[test]
    fn small_job_backfills_past_blocked_head() {
        // The measured case: 5 slots, 3 busy, a 3-slot head, small jobs behind it.
        let holder = entry(9, 3, false, 0);
        let head = waited(1, 3, false, 30);
        let a = waited(2, 1, false, 20);
        let b = waited(3, 1, false, 10);
        let c = waited(4, 1, false, 5);
        let line = [head.clone(), a.clone(), b.clone(), c.clone()];
        let h = std::slice::from_ref(&holder);
        let d = |me: &Entry| decide(5, h, &line, me, NOW, CAP);
        assert_eq!(d(&a), BACKFILL);
        assert_eq!(d(&b), BACKFILL);
        // Two free slots: a and b keep theirs, so c waits.
        assert_eq!(
            d(&c),
            Decision::Wait {
                position: 4,
                busy: 3
            }
        );
        assert_eq!(
            d(&head),
            Decision::Wait {
                position: 1,
                busy: 3
            }
        );
        assert_eq!(paused_for(5, h, &line, NOW, CAP), None);
    }

    #[test]
    fn starving_head_pauses_backfill() {
        let holder = entry(9, 3, false, 0);
        let head = waited(1, 3, false, CAP);
        let small = waited(2, 1, false, 1);
        let line = [head.clone(), small.clone()];
        let h = std::slice::from_ref(&holder);
        assert_eq!(
            decide(5, h, &line, &small, NOW, CAP),
            Decision::Wait {
                position: 2,
                busy: 3
            }
        );
        assert_eq!(paused_for(5, h, &line, NOW, CAP), Some(0));
        // One second short of the cap, it still backfills.
        let head = waited(1, 3, false, CAP - 1);
        let line = [head, small.clone()];
        assert_eq!(decide(5, h, &line, &small, NOW, CAP), BACKFILL);
        // Once the holder ends, the head fits and starts.
        assert_eq!(decide(5, &[], &line, &line[0], NOW, CAP), ADMIT);
    }

    #[test]
    fn starving_head_alone_is_not_reported_paused() {
        let holder = entry(9, 3, false, 0);
        let head = waited(1, 3, false, CAP);
        assert_eq!(paused_for(5, &[holder], &[head], NOW, CAP), None);
    }

    #[test]
    fn normal_job_never_passes_a_priority_waiter() {
        let holder = entry(9, 3, false, 0);
        let prio = waited(1, 3, true, 1);
        let normal = waited(2, 1, false, 1);
        let line = [prio.clone(), normal.clone()];
        assert_eq!(
            decide(5, std::slice::from_ref(&holder), &line, &normal, NOW, CAP),
            Decision::Wait {
                position: 2,
                busy: 3
            }
        );
        // A smaller priority job may pass a bigger priority one.
        let prio_small = waited(3, 1, true, 1);
        let mut line = [prio.clone(), normal, prio_small.clone()];
        sort_waiters(&mut line);
        assert_eq!(decide(5, &[holder], &line, &prio_small, NOW, CAP), BACKFILL);
    }

    #[test]
    fn ahead_waiter_that_fits_keeps_its_slots() {
        // 2 free: the head fits and is owed them, so the job behind gets none.
        let holder = entry(9, 3, false, 0);
        let head = waited(1, 2, false, 1);
        let me = waited(2, 1, false, 1);
        let line = [head, me.clone()];
        assert_eq!(
            decide(5, &[holder], &line, &me, NOW, CAP),
            Decision::Wait {
                position: 2,
                busy: 3
            }
        );
    }

    #[test]
    fn job_too_big_for_the_gap_does_not_backfill() {
        let holder = entry(9, 3, false, 0);
        let head = waited(1, 3, false, 1);
        let me = waited(2, 3, false, 1);
        let line = [head, me.clone()];
        assert_eq!(
            decide(5, &[holder], &line, &me, NOW, CAP),
            Decision::Wait {
                position: 2,
                busy: 3
            }
        );
    }

    #[test]
    fn cap_zero_is_strict_fifo() {
        let holder = entry(9, 3, false, 0);
        let head = waited(1, 3, false, 1);
        let me = waited(2, 1, false, 1);
        let line = [head, me.clone()];
        assert_eq!(
            decide(5, std::slice::from_ref(&holder), &line, &me, NOW, 0),
            Decision::Wait {
                position: 2,
                busy: 3
            }
        );
        assert_eq!(paused_for(5, &[holder], &line, NOW, 0), None);
    }

    #[test]
    fn many_waiters_never_overcommit() {
        // Admit greedily, one decision at a time as the processes would, and check the budget holds.
        let budget = 6;
        let mut holders = vec![entry(100, 4, false, 0)];
        let mut line: Vec<Entry> = (1..=40)
            .map(|i| waited(i, 1 + i % 4, i % 7 == 0, u64::from(i % 200)))
            .collect();
        sort_waiters(&mut line);
        for _round in 0..3 {
            for me in line.clone() {
                if let Decision::Admit { .. } = decide(budget, &holders, &line, &me, NOW, CAP) {
                    line.retain(|w| w.pid != me.pid);
                    holders.push(me);
                    assert!(busy(&holders) <= budget);
                }
            }
        }
        assert_eq!(busy(&holders), budget);
    }

    #[test]
    fn alone_with_no_holders_admits() {
        let me = entry(1, 2, false, 10);
        assert_eq!(strict(3, &[], std::slice::from_ref(&me), &me), ADMIT);
    }

    #[test]
    fn full_budget_waits_with_busy() {
        let holder = entry(9, 3, false, 1);
        let me = entry(1, 1, false, 10);
        assert_eq!(
            strict(3, &[holder], std::slice::from_ref(&me), &me),
            Decision::Wait {
                position: 1,
                busy: 3
            }
        );
    }

    #[test]
    fn second_in_line_waits_even_with_free_slots() {
        let head = entry(2, 1, false, 5);
        let me = entry(1, 1, false, 10);
        let waiters = [head, me.clone()];
        assert_eq!(
            strict(3, &[], &waiters, &me),
            Decision::Wait {
                position: 2,
                busy: 0
            }
        );
    }

    #[test]
    fn strict_head_of_line_no_backfill() {
        let holder = entry(9, 1, false, 1);
        let big = entry(2, 3, false, 5);
        let me = entry(1, 1, false, 10);
        let waiters = [big, me.clone()];
        assert_eq!(
            strict(3, &[holder], &waiters, &me),
            Decision::Wait {
                position: 2,
                busy: 1
            }
        );
    }

    #[test]
    fn later_priority_sorts_before_earlier_normal() {
        let normal = entry(1, 1, false, 5);
        let prio = entry(2, 1, true, 10);
        let mut waiters = [normal.clone(), prio.clone()];
        sort_waiters(&mut waiters);
        assert_eq!(waiters, [prio.clone(), normal.clone()]);
        assert_eq!(strict(3, &[], &waiters, &prio), ADMIT);
        assert_eq!(
            strict(3, &[], &waiters, &normal),
            Decision::Wait {
                position: 2,
                busy: 0
            }
        );
    }

    #[test]
    fn priority_waiters_keep_arrival_order() {
        let first = entry(1, 1, true, 5);
        let second = entry(2, 1, true, 10);
        let mut waiters = [second.clone(), first.clone()];
        sort_waiters(&mut waiters);
        assert_eq!(waiters, [first, second]);
    }

    #[test]
    fn equal_arrival_falls_back_to_pid() {
        let high = entry(7, 1, false, 5);
        let low = entry(3, 1, false, 5);
        let mut waiters = [high.clone(), low.clone()];
        sort_waiters(&mut waiters);
        assert_eq!(waiters, [low, high]);
    }

    #[test]
    fn clamp_limits_weight_to_budget() {
        assert_eq!(clamp(5, 3), 3);
        assert_eq!(clamp(2, 3), 2);
    }

    #[test]
    fn busy_over_budget_makes_head_wait() {
        let holder = entry(9, 4, false, 1);
        let me = entry(1, 1, false, 10);
        assert_eq!(
            strict(3, &[holder], std::slice::from_ref(&me), &me),
            Decision::Wait {
                position: 1,
                busy: 4
            }
        );
    }

    #[test]
    fn missing_me_waits_past_the_end() {
        let other = entry(2, 1, false, 5);
        let me = entry(1, 1, false, 10);
        assert_eq!(
            strict(3, &[], std::slice::from_ref(&other), &me),
            Decision::Wait {
                position: 2,
                busy: 0
            }
        );
    }

    #[test]
    fn missing_me_with_empty_line_waits() {
        let me = entry(1, 1, false, 10);
        assert_eq!(
            strict(3, &[], &[], &me),
            Decision::Wait {
                position: 1,
                busy: 0
            }
        );
    }
}
