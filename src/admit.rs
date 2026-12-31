//! Unit `admit` (spec §Architecture 1, D8, D10, D11): the pure function
//! `(state, now, liveness) -> (pruned state, admitted tickets)`. No I/O.
//!
//! Every live waiter calls this under the state lock on each poll, so the
//! queue keeps moving with no muzzle alive between invocations (D16): the
//! pruning here is the only garbage collection there is.

use serde::{Deserialize, Serialize};

use crate::state::{Holder, Killed, ProcCpu, RunRecord, ScopeProbe, State, Waiter};

/// D10. Declaration order is queue order: `High` sorts first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Class {
    High,
    Normal,
}

/// What `admit` needs to know about processes, answered by `proc` in
/// production and by a table in tests.
pub trait Liveness {
    /// The process with this pid and start time is running. A recycled pid
    /// has a different start time and so counts as dead.
    fn alive(&self, pid: u32, start: u64) -> bool;
    /// The group has at least one live, non-zombie member.
    fn group_alive(&self, pgid: u32) -> bool;
    /// The systemd scope unit (`muzzle-….scope`) still has processes, as
    /// `probe` (recorded at spawn) says to look. Unanswerable is `true`:
    /// freeing slots a live container job uses is the worse error (D16a).
    fn scope_alive(&self, unit: &str, probe: Option<&ScopeProbe>) -> bool;
    /// G1: per-member CPU of the group, `None` when unreadable (EPERM).
    /// The default reads nothing, so only the TTL applies.
    fn group_cpu(&self, _pgid: u32) -> Option<Vec<crate::state::ProcCpu>> {
        None
    }
}

/// The holder's claim is still in use: its muzzle (or keeper) lives, its
/// group has members (D16), or, for a container run, its scope still holds
/// processes (D16a). A container job runs under conmon in its own session,
/// so a group kill leaves it running with only the scope to show for it.
pub fn holds(h: &Holder, live: &impl Liveness) -> bool {
    live.alive(h.pid, h.start)
        || h.pgid.is_some_and(|g| live.group_alive(g))
        || h.scope
            .as_deref()
            .is_some_and(|u| live.scope_alive(u, h.probe.as_ref()))
}

/// G1: the orphan thresholds, in seconds; `0` disables each.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdmitConfig {
    pub orphan_idle_s: u64,
    pub orphan_ttl: u64,
}

impl Default for AdmitConfig {
    fn default() -> Self {
        Self {
            orphan_idle_s: 120,
            orphan_ttl: 600,
        }
    }
}

/// Longest a poll leaves a stored `seen_ms` or CPU snapshot standing. Each
/// new one changes `state.json`, so without a window every waiter's 250 ms
/// poll would rewrite and fsync it. For `seen_ms`, half of `run::HEARTBEAT`,
/// so a pruned holder's run end is no less exact with waiters than without.
const POLL_WINDOW_MS: u64 = 1_000;

/// [`POLL_WINDOW_MS`], but at most a quarter of the G1 threshold (seconds)
/// that is measured from the stored value, so a stale one can't use the
/// threshold up. At 2 s or less, where that is only a poll or two, it is 0:
/// every poll stores. A disabled threshold (`0`) sets no bound.
fn poll_window_ms(threshold_s: u64) -> u64 {
    match threshold_s {
        0 => POLL_WINDOW_MS,
        1..=2 => 0,
        s => POLL_WINDOW_MS.min(s.saturating_mul(1000) / 4),
    }
}

impl AdmitConfig {
    /// How long an orphan's CPU snapshot stands before the next one.
    fn sample_window_ms(&self) -> u64 {
        poll_window_ms(self.orphan_idle_s)
    }

    /// How far a poll lets the stored `seen_ms` fall behind before it writes
    /// the file for that alone. A dead muzzle's TTL clock starts there.
    pub fn seen_window_ms(&self) -> u64 {
        poll_window_ms(self.orphan_ttl)
    }
}

/// G1: a keeper holds the entry, or muzzle itself died and only its
/// group or scope remains. A healthy foreground holder is never orphaned.
pub fn is_orphaned(h: &Holder, live: &impl Liveness) -> bool {
    h.kept || !live.alive(h.pid, h.start)
}

/// Most members one snapshot keeps, so `state.json` stays small.
const MAX_ORPHAN_PROCS: usize = 64;

/// G1 for one orphaned holder: advances its clocks and snapshot, and says
/// whether to prune it. Frees the claim only; nothing is signalled.
fn orphan_check(
    h: &mut Holder,
    now_ms: u64,
    live: &impl Liveness,
    cfg: AdmitConfig,
) -> Option<Killed> {
    let since = *h.orphan_since_ms.get_or_insert(if h.kept {
        now_ms
    } else {
        h.seen_ms.unwrap_or(now_ms).min(now_ms)
    });
    if cfg.orphan_ttl > 0 && now_ms.saturating_sub(since) >= cfg.orphan_ttl.saturating_mul(1000) {
        return Some(Killed::OrphanTtl);
    }
    let idle_due = |h: &Holder| {
        cfg.orphan_idle_s > 0
            && now_ms.saturating_sub(h.orphan_active_ms.unwrap_or(now_ms))
                >= cfg.orphan_idle_s.saturating_mul(1000)
    };
    // A fresh snapshot stands, except when it would release the claim: that
    // is only ever decided on CPU read in this very pass.
    let fresh = h.orphan_procs.is_some()
        && h.orphan_sample_ms
            .is_some_and(|t| now_ms.saturating_sub(t) < cfg.sample_window_ms());
    if fresh && !idle_due(h) {
        return None;
    }
    // No pgid or unreadable CPU: idle release can't fire, only the TTL.
    // An empty sample means no host member (a scope-only claim, D16a): the
    // container's CPU is invisible, so it counts as unreadable, not idle.
    let cur = h
        .pgid
        .and_then(|g| live.group_cpu(g))
        .filter(|c| !c.is_empty())?;
    let first = |h: &mut Holder, cur: Vec<ProcCpu>| {
        h.orphan_active_ms = Some(now_ms);
        h.orphan_sample_ms = Some(now_ms);
        h.orphan_procs = Some(cur.into_iter().take(MAX_ORPHAN_PROCS).collect());
    };
    match (h.orphan_sample_ms, h.orphan_procs.as_ref()) {
        (Some(prev_ms), Some(prev)) if cur.len() <= MAX_ORPHAN_PROCS => {
            let dt_ms = now_ms.saturating_sub(prev_ms);
            if dt_ms > 0 {
                // Per-member deltas, so a busy member exiting between polls
                // can't make a busy survivor look idle.
                let mut spawned = false;
                let mut dcpu = 0u64;
                for c in &cur {
                    match prev.iter().find(|p| (p.pid, p.start) == (c.pid, c.start)) {
                        Some(p) => dcpu = dcpu.saturating_add(c.cpu_ns.saturating_sub(p.cpu_ns)),
                        None => spawned = true,
                    }
                }
                // At least 1% of one core over the interval.
                let active = spawned || dcpu.saturating_mul(100) >= dt_ms.saturating_mul(1_000_000);
                if active {
                    h.orphan_active_ms = Some(now_ms);
                }
                h.orphan_sample_ms = Some(now_ms);
                h.orphan_procs = Some(cur);
            }
        }
        _ => first(h, cur),
    }
    idle_due(h).then_some(Killed::OrphanIdle)
}

#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    pub state: State,
    /// Tickets moved from waiter to holder by this call, in admission order.
    pub admitted: Vec<u64>,
    /// `killed: "holder"` lines for holders pruned here; the caller appends
    /// them to `runs.jsonl` (spec §Architecture, Pruning).
    pub records: Vec<RunRecord>,
}

/// D8: a request is at least one slot and at most the whole budget, so an
/// oversized job runs alone instead of waiting forever.
pub fn cap(slots: u32, budget: u32) -> u32 {
    slots.clamp(1, budget.max(1))
}

/// Waiters in admission order: high before normal (D10), then by ticket
/// (D11). Position `i` here is queue position `i + 1` for stderr/status.
pub fn queue(state: &State) -> Vec<&Waiter> {
    let mut waiters: Vec<&Waiter> = state.waiters.iter().collect();
    waiters.sort_by_key(|w| (w.claim.class, w.ticket));
    waiters
}

/// Prunes dead entries, then admits from the head of the queue while it
/// fits. Uses the budget stored in the state (D17a); with none stored yet it
/// prunes but admits nothing, since the caller resolves the budget first.
pub fn admit(state: State, now_ms: u64, live: &impl Liveness) -> Outcome {
    admit_with(state, now_ms, live, AdmitConfig::default())
}

/// `admit` with explicit G1 thresholds.
pub fn admit_with(
    mut state: State,
    now_ms: u64,
    live: &impl Liveness,
    cfg: AdmitConfig,
) -> Outcome {
    // Pruning: a waiter whose process is gone, recycled pid included.
    state.waiters.retain(|w| live.alive(w.pid, w.start));

    // Pruning: a holder goes once its muzzle (or keeper) is dead *and* its
    // group is empty (and, for a container run, its scope too: D16a). A
    // dead muzzle with a live group keeps its slots: the job is still using
    // the machine (D16).
    // D7a gives floor(cores × overcommit) − reserve, which can be 0 on a
    // 1-core host or a small container with a big reserve (D17a). Floor it once here so `cap` and `free` agree and a
    // job still runs alone (D8) instead of every waiter blocking forever.
    let budget = state.budget.map(|b| b.budget.max(1));
    // G1 runs before the `seen_ms` refresh below: a dead muzzle's orphan
    // clock starts at its last sighting.
    let mut kept = Vec::new();
    let mut dead: Vec<(Holder, Killed)> = Vec::new();
    for mut h in std::mem::take(&mut state.holders) {
        if !holds(&h, live) {
            dead.push((h, Killed::Holder));
        } else if !is_orphaned(&h, live) {
            // Seen alive again: the earlier orphaned sighting was wrong, and
            // its clock must not count towards a later TTL or idle release.
            h.orphan_since_ms = None;
            h.orphan_active_ms = None;
            h.orphan_sample_ms = None;
            h.orphan_procs = None;
            kept.push(h);
        } else if let Some(k) = orphan_check(&mut h, now_ms, live, cfg) {
            dead.push((h, k));
        } else {
            kept.push(h);
        }
    }
    state.holders = kept;
    // ran_s_lag_followup: a holder still in use now is seen now, so the
    // record of a later prune ends here rather than at that prune.
    for h in &mut state.holders {
        h.seen_ms = Some(now_ms);
    }
    let records = dead
        .into_iter()
        .map(|(h, k)| holder_record(h, now_ms, budget, k))
        .collect();

    let mut admitted = Vec::new();
    if let Some(budget) = budget {
        // A budget lowered while slots are held can leave held > budget;
        // nothing is admitted until enough is released.
        let mut free = budget.saturating_sub(state.held());
        // D11: strict FIFO. Stop at the first head that doesn't fit, so a
        // big job is never starved by a stream of small ones.
        for waiter in queue(&state) {
            let slots = cap(waiter.claim.slots, budget);
            if slots > free {
                break;
            }
            free -= slots;
            admitted.push(waiter.ticket);
        }
        for &ticket in &admitted {
            let at = state.waiters.iter().position(|w| w.ticket == ticket);
            let waiter = state.waiters.remove(at.expect("admitted from waiters"));
            state.holders.push(into_holder(waiter, now_ms, budget));
        }
    }

    Outcome {
        state,
        admitted,
        records,
    }
}

fn into_holder(w: Waiter, now_ms: u64, budget: u32) -> Holder {
    let mut claim = w.claim;
    claim.slots = cap(claim.slots, budget);
    Holder {
        ticket: w.ticket,
        pid: w.pid,
        start: w.start,
        pgid: w.pgid,
        run_start_ms: now_ms,
        waited_s: now_ms.saturating_sub(w.enqueued_ms) as f64 / 1000.0,
        enforced: false,
        kept: false,
        enforced_reason: None,
        scope: None,
        probe: None,
        admit_load1: None,
        admit_held: None,
        seen_ms: Some(now_ms),
        orphan_since_ms: None,
        orphan_active_ms: None,
        orphan_sample_ms: None,
        orphan_procs: None,
        grace: false,
        job_procs: Vec::new(),
        muzzle: None,
        boot: None,
        unit: None,
        claim,
    }
}

/// The muzzle or keeper was killed and a waiter pruned the entry, or G1
/// released a still-held orphan (`OrphanIdle` / `OrphanTtl`): no exit
/// status and no CPU figures, since nobody was left to collect them.
///
/// For `Killed::Holder`, the run ends when the claim was last seen in use
/// (`seen_ms`), never after this prune (ran_s_lag_followup: smoke_final
/// recorded 75 s for a 20 s job when the end was the prune). The true end
/// lies between the two, so ran_s is short by at most the gap between
/// stored sightings: [`AdmitConfig::seen_window_ms`] plus one poll (at most
/// 1.25 s) while anyone waits, else the owner's heartbeat (`run::HEARTBEAT`).
/// A muzzle SIGKILLed with its job left running has no heartbeat, so with
/// no waiter either the gap runs to the prune. A state file from before `seen_ms` ends at the prune, as before.
///
/// For `Killed::OrphanIdle` and `Killed::OrphanTtl`, the claim is still
/// held at the moment G1 prunes it, so the run ends at `now_ms` even if no
/// `admit` refreshed `seen_ms` in the interim (for example across sleep).
///
/// These lines carry `killed: Some(...)`, so `report` never counts them as
/// clean (D30): they feed the machine figures (D41) but not run p50/p90 or
/// suggestions.
fn holder_record(h: Holder, now_ms: u64, budget: Option<u32>, killed: Killed) -> RunRecord {
    // max then min, not clamp: a wall clock that went back leaves now_ms
    // below run_start_ms, and clamp panics on inverted bounds.
    let end_ms = match killed {
        Killed::OrphanIdle | Killed::OrphanTtl => now_ms,
        _ => h
            .seen_ms
            .map_or(now_ms, |s| s.max(h.run_start_ms).min(now_ms)),
    };
    RunRecord {
        v: 1,
        end: rfc3339(end_ms),
        rule: h.claim.rule,
        slots: h.claim.slots,
        class: h.claim.class,
        cfg: h.claim.cfg,
        agent: h.claim.agent,
        cwd: h.claim.cwd,
        repo: h.claim.repo,
        waited_s: h.waited_s,
        ran_s: end_ms.saturating_sub(h.run_start_ms) as f64 / 1000.0,
        exit: None,
        killed: Some(killed),
        cpu_s: None,
        mem_peak_mb: None,
        enforced: h.enforced,
        nested: false,
        kept: h.kept,
        budget,
        enforced_reason: h.enforced_reason,
        load1: h.admit_load1,
        held: h.admit_held,
        procs: None,
    }
}

/// `runs.jsonl`'s `end`: UTC, whole seconds.
pub fn rfc3339(ms: u64) -> String {
    let secs = i64::try_from(ms / 1000).unwrap_or(i64::MAX);
    jiff::Timestamp::from_second(secs)
        .unwrap_or(jiff::Timestamp::MAX)
        .strftime("%Y-%m-%dT%H:%M:%SZ")
        .to_string()
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::state::{Budget, Claim};

    /// Live (pid, start) pairs and groups with live members.
    #[derive(Default)]
    struct Table {
        procs: HashSet<(u32, u64)>,
        groups: HashSet<u32>,
        scopes: HashSet<String>,
        cpu: std::collections::HashMap<u32, Vec<ProcCpu>>,
    }

    impl Liveness for Table {
        fn alive(&self, pid: u32, start: u64) -> bool {
            self.procs.contains(&(pid, start))
        }
        fn group_alive(&self, pgid: u32) -> bool {
            self.groups.contains(&pgid)
        }
        fn scope_alive(&self, unit: &str, _probe: Option<&ScopeProbe>) -> bool {
            self.scopes.contains(unit)
        }
        fn group_cpu(&self, pgid: u32) -> Option<Vec<ProcCpu>> {
            self.cpu.get(&pgid).cloned()
        }
    }

    /// Start time of every process `push` creates. Not 1, so code that
    /// passes a constant start instead of the recorded one fails the tests.
    const START: u64 = 4_242;

    /// Every pid in `state` alive with its recorded start, and its group too.
    fn all_alive(state: &State) -> Table {
        let mut t = Table::default();
        for w in &state.waiters {
            t.procs.insert((w.pid, w.start));
        }
        for h in &state.holders {
            t.procs.insert((h.pid, h.start));
            t.groups.extend(h.pgid);
        }
        t
    }

    fn state(budget: u32) -> State {
        State {
            budget: Some(Budget {
                budget,
                cores: budget + 2,
                ram_per_slot: 1 << 30,
            }),
            ..State::default()
        }
    }

    fn claim(slots: u32, class: Class) -> Claim {
        Claim {
            slots,
            class,
            agent: None,
            rule: Some("gate".into()),
            cwd: "/w".into(),
            repo: None,
            cfg: None,
            pane: None,
        }
    }

    /// Enqueue with pid = ticket-to-be, so tests can name processes.
    fn push(s: &mut State, slots: u32, class: Class, now_ms: u64) -> u64 {
        let pid = s.next_ticket as u32 + 100;
        s.enqueue(pid, START, Some(pid), claim(slots, class), now_ms)
    }

    fn run(s: State, now_ms: u64) -> Outcome {
        let live = all_alive(&s);
        admit(s, now_ms, &live)
    }

    fn holder_tickets(s: &State) -> Vec<u64> {
        s.holders.iter().map(|h| h.ticket).collect()
    }

    #[test]
    fn fifo_order_within_a_class() {
        let mut s = state(2);
        let a = push(&mut s, 1, Class::Normal, 0);
        let b = push(&mut s, 1, Class::Normal, 0);
        let c = push(&mut s, 1, Class::Normal, 0);
        let out = run(s, 10);
        assert_eq!(out.admitted, vec![a, b]);
        assert_eq!(queue(&out.state)[0].ticket, c);
    }

    #[test]
    fn high_goes_ahead_of_normal() {
        let mut s = state(2);
        let n = push(&mut s, 2, Class::Normal, 0);
        let h = push(&mut s, 2, Class::High, 0);
        let order: Vec<u64> = queue(&s).iter().map(|w| w.ticket).collect();
        assert_eq!(order, vec![h, n]);
        let out = run(s, 10);
        assert_eq!(out.admitted, vec![h]);
    }

    #[test]
    fn high_never_preempts_a_running_job() {
        let mut s = state(2);
        let n = push(&mut s, 2, Class::Normal, 0);
        let s = run(s, 1).state;
        let mut s = s;
        push(&mut s, 1, Class::High, 2);
        let out = run(s, 3);
        assert!(out.admitted.is_empty());
        assert_eq!(holder_tickets(&out.state), vec![n]);
    }

    #[test]
    fn nothing_jumps_ahead_of_a_head_that_does_not_fit() {
        let mut s = state(4);
        let running = push(&mut s, 2, Class::Normal, 0);
        let mut s = run(s, 1).state;
        let big = push(&mut s, 4, Class::Normal, 2);
        push(&mut s, 1, Class::Normal, 3);
        push(&mut s, 1, Class::Normal, 4);
        // Two slots are free and the small ones would fit; they wait anyway.
        let out = run(s, 5);
        assert!(out.admitted.is_empty());
        // Once the runner leaves, the big head goes first.
        let mut s = out.state;
        s.remove(running);
        let out = run(s, 6);
        assert_eq!(out.admitted, vec![big]);
    }

    #[test]
    fn a_high_head_that_does_not_fit_blocks_a_smaller_normal_waiter() {
        // D10 + D11 (f-d11-test): the queue is one list across classes, so
        // a blocked high head holds back a normal job that would fit.
        let mut s = state(4);
        let running = push(&mut s, 2, Class::Normal, 0);
        let mut s = run(s, 1).state;
        let normal = push(&mut s, 1, Class::Normal, 2);
        let high = push(&mut s, 4, Class::High, 3);
        let out = run(s, 4);
        assert!(out.admitted.is_empty(), "{:?}", out.admitted);
        let mut s = out.state;
        s.remove(running);
        let out = run(s, 5);
        assert_eq!(out.admitted, vec![high]);
        let mut s = out.state;
        s.remove(high);
        assert_eq!(run(s, 6).admitted, vec![normal]);
    }

    #[test]
    fn requests_above_the_budget_are_capped_and_run_alone() {
        let mut s = state(4);
        let huge = push(&mut s, 999, Class::Normal, 0);
        push(&mut s, 1, Class::Normal, 0);
        let out = run(s, 1);
        assert_eq!(out.admitted, vec![huge]);
        assert_eq!(out.state.holders[0].claim.slots, 4);
        assert_eq!(out.state.held(), 4);
        assert_eq!(cap(0, 4), 1);
    }

    #[test]
    fn budget_zero_or_one_runs_one_job_at_a_time() {
        for b in [0, 1] {
            let mut s = state(b);
            let first = push(&mut s, 1, Class::Normal, 0);
            let second = push(&mut s, 3, Class::Normal, 0);
            let out = run(s, 1);
            assert_eq!(out.admitted, vec![first], "budget {b}");
            assert_eq!(out.state.held(), 1, "budget {b}");
            let mut s = out.state;
            s.holders.clear();
            let out = run(s, 2);
            assert_eq!(out.admitted, vec![second], "budget {b}");
            assert_eq!(out.state.holders[0].claim.slots, 1, "budget {b}");
        }
    }

    #[test]
    fn admitted_holder_records_wait_and_start() {
        let mut s = state(4);
        push(&mut s, 2, Class::Normal, 1_000);
        let out = run(s, 3_500);
        let h = &out.state.holders[0];
        assert_eq!(h.run_start_ms, 3_500);
        assert_eq!(h.waited_s, 2.5);
        assert!(out.state.waiters.is_empty());
    }

    #[test]
    fn dead_waiters_are_pruned_and_the_queue_advances() {
        let mut s = state(2);
        let head = push(&mut s, 2, Class::Normal, 0);
        let mut s = run(s, 1).state;
        let dead = push(&mut s, 2, Class::Normal, 2);
        let next = push(&mut s, 2, Class::Normal, 3);
        s.remove(head);
        let mut live = all_alive(&s);
        live.procs.remove(&(dead as u32 + 100, START));
        let out = admit(s, 4, &live);
        assert_eq!(out.admitted, vec![next]);
        assert!(out.state.waiters.is_empty());
        assert!(out.records.is_empty(), "waiters never get run records");
    }

    #[test]
    fn a_recycled_pid_counts_as_dead() {
        let mut s = state(1);
        let t = push(&mut s, 1, Class::Normal, 0);
        let pid = t as u32 + 100;
        let mut live = Table::default();
        live.procs.insert((pid, START + 1)); // same pid, different start time
        let out = admit(s, 1, &live);
        assert!(out.state.waiters.is_empty());
        assert!(out.admitted.is_empty());
    }

    #[test]
    fn a_holder_with_a_recycled_pid_and_empty_group_is_pruned() {
        let mut s = state(2);
        let t = push(&mut s, 2, Class::Normal, 0);
        let s = run(s, 1).state;
        let pid = t as u32 + 100;
        let mut live = Table::default();
        live.procs.insert((pid, START + 1)); // the muzzle's pid, reused
        let out = admit(s, 2, &live);
        assert!(out.state.holders.is_empty());
        assert_eq!(out.records.len(), 1);
        assert_eq!(out.records[0].killed, Some(Killed::Holder));
    }

    #[test]
    fn dead_holder_with_empty_group_is_pruned_with_a_holder_record() {
        let mut s = state(2);
        let t = push(&mut s, 2, Class::High, 0);
        let mut s = run(s, 1_000).state;
        let w = push(&mut s, 2, Class::Normal, 2_000);
        // Its heartbeat saw it in use until just before the prune.
        s.holders[0].seen_ms = Some(61_000);
        // pi's group kill: the muzzle and the whole group are gone.
        let mut live = all_alive(&s);
        live.procs.remove(&(t as u32 + 100, START));
        live.groups.remove(&(t as u32 + 100));
        let out = admit(s, 61_000, &live);
        assert_eq!(out.admitted, vec![w]);
        assert_eq!(out.records.len(), 1);
        let r = &out.records[0];
        assert_eq!(r.killed, Some(Killed::Holder));
        assert_eq!((r.slots, r.class), (2, Class::High));
        assert_eq!(r.ran_s, 60.0);
        assert_eq!(r.exit, None);
        assert_eq!((r.cpu_s, r.mem_peak_mb), (None, None));
        assert_eq!(r.budget, Some(2));
        assert_eq!(r.end, "1970-01-01T00:01:01Z");
        assert_eq!((r.load1, r.held), (None, None));
    }

    #[test]
    fn a_pruned_holder_ends_when_it_was_last_seen_not_at_the_prune() {
        // ran_s_lag_followup: admitted at 1 s, last seen in use at 21 s,
        // pruned by a waiter that turned up at 76 s.
        let mut s = state(2);
        let t = push(&mut s, 2, Class::Normal, 0);
        let s = run(s, 1_000).state;
        assert_eq!(s.holders[0].seen_ms, Some(1_000), "admission is a sighting");
        let mut s = run(s, 21_000).state;
        assert_eq!(
            s.holders[0].seen_ms,
            Some(21_000),
            "a pass that keeps it sees it"
        );
        // The heartbeat goes past the last pass.
        s.holders[0].seen_ms = Some(21_500);
        let mut live = all_alive(&s);
        live.procs.remove(&(t as u32 + 100, START));
        live.groups.clear();
        let out = admit(s, 76_000, &live);
        let r = &out.records[0];
        assert_eq!(r.ran_s, 20.5);
        assert_eq!(r.end, "1970-01-01T00:00:21Z");
        assert_eq!(r.killed, Some(Killed::Holder));
    }

    #[test]
    fn a_holder_from_an_older_state_file_still_prunes_at_the_prune_time() {
        let json = r#"{"v":1,"next_ticket":2,"holders":[{"ticket":1,"pid":5,
            "start":6,"pgid":5,"run_start_ms":1000,"waited_s":0.0,"slots":2,
            "class":"normal","cwd":"/w"}]}"#;
        let s: State = serde_json::from_str(json).unwrap();
        assert_eq!(s.holders[0].seen_ms, None);
        let out = admit(s, 61_000, &Table::default());
        assert!(out.state.holders.is_empty());
        assert_eq!(out.records[0].ran_s, 60.0);
    }

    #[test]
    fn a_seen_time_outside_the_run_is_clamped() {
        let mut s = state(2);
        let t = push(&mut s, 2, Class::Normal, 0);
        let mut s = run(s, 10_000).state;
        let mut live = all_alive(&s);
        live.procs.remove(&(t as u32 + 100, START));
        live.groups.clear();
        // A clock stepped back, or a hand edit: never a negative run.
        s.holders[0].seen_ms = Some(5_000);
        assert_eq!(admit(s.clone(), 20_000, &live).records[0].ran_s, 0.0);
        // Never past the prune.
        s.holders[0].seen_ms = Some(99_000);
        assert_eq!(admit(s, 20_000, &live).records[0].ran_s, 10.0);
    }

    #[test]
    fn a_pruned_holder_keeps_its_admission_load() {
        let mut s = state(2);
        let t = push(&mut s, 2, Class::High, 0);
        let mut s = run(s, 1_000).state;
        s.holders[0].admit_load1 = Some(3.5);
        s.holders[0].admit_held = Some(0);
        let mut live = all_alive(&s);
        live.procs.remove(&(t as u32 + 100, START));
        live.groups.remove(&(t as u32 + 100));
        let out = admit(s, 61_000, &live);
        assert_eq!(
            (out.records[0].load1, out.records[0].held),
            (Some(3.5), Some(0))
        );
    }

    #[test]
    fn dead_muzzle_with_live_group_keeps_its_slots_until_the_group_empties() {
        let mut s = state(2);
        let t = push(&mut s, 2, Class::Normal, 0);
        let mut s = run(s, 1).state;
        let w = push(&mut s, 1, Class::Normal, 2);
        let mut live = all_alive(&s);
        live.procs.remove(&(t as u32 + 100, START)); // muzzle SIGKILLed, job lives
        let out = admit(s, 3, &live);
        assert!(out.admitted.is_empty());
        assert!(out.records.is_empty());
        assert_eq!(holder_tickets(&out.state), vec![t]);
        // The group exits: pruned, recorded, next admitted.
        live.groups.remove(&(t as u32 + 100));
        let out = admit(out.state, 4, &live);
        assert_eq!(out.admitted, vec![w]);
        assert_eq!(out.records.len(), 1);
    }

    #[test]
    fn container_run_keeps_its_slots_until_the_scope_empties() {
        // D16a: pi's group kill took muzzle and its group, but conmon and
        // the in-container job live on in the scope.
        let mut s = state(2);
        let t = push(&mut s, 2, Class::Normal, 0);
        let mut s = run(s, 1).state;
        s.holders[0].scope = Some("muzzle-1-2-3.scope".into());
        s.holders[0].enforced_reason = Some(crate::state::EnforcedReason::Container);
        let w = push(&mut s, 1, Class::Normal, 2);
        let mut live = all_alive(&s);
        live.procs.remove(&(t as u32 + 100, START));
        live.groups.clear();
        live.scopes.insert("muzzle-1-2-3.scope".into());
        let out = admit(s, 3, &live);
        assert!(out.admitted.is_empty());
        assert!(out.records.is_empty());
        assert_eq!(holder_tickets(&out.state), vec![t]);
        // The job ends, conmon exits, the scope empties: pruned like a dead
        // keeper, with the reason carried into the record.
        live.scopes.clear();
        let out = admit(out.state, 4, &live);
        assert_eq!(out.admitted, vec![w]);
        assert_eq!(out.records.len(), 1);
        assert_eq!(out.records[0].killed, Some(Killed::Holder));
        assert_eq!(
            out.records[0].enforced_reason,
            Some(crate::state::EnforcedReason::Container)
        );
    }

    #[test]
    fn a_live_scope_does_not_hold_a_non_container_run() {
        // Only a holder that names its scope is held by it. f-scope-test:
        // a host run has a scope too (D15), under the name `unit_name`
        // gives it, `{prefix}-{pid}-{start}-{ticket}`. Mark that one live:
        // a `holds` that derived a scope for a holder with none would keep
        // the host run, while the container run beside it is kept by the
        // scope it names.
        let mut s = state(2);
        push(&mut s, 1, Class::Normal, 0); // the host run, holders[0]
        let container = push(&mut s, 1, Class::Normal, 0);
        let mut s = run(s, 1).state;
        let unit = |h: &Holder| format!("muzzle-{}-{}-{}.scope", h.pid, h.start, h.ticket);
        let mut live = Table::default();
        live.scopes.extend(s.holders.iter().map(unit));
        s.holders[1].scope = Some(unit(&s.holders[1]));
        let out = admit(s, 2, &live);
        assert_eq!(holder_tickets(&out.state), vec![container]);
        assert_eq!(out.records.len(), 1);
    }

    #[test]
    fn live_muzzle_keeps_its_slots_with_an_empty_group() {
        // Between admission and spawn there is no group yet.
        let mut s = state(2);
        let t = push(&mut s, 2, Class::Normal, 0);
        let mut s = run(s, 1).state;
        s.holders[0].pgid = None;
        let out = run(s, 2);
        assert_eq!(holder_tickets(&out.state), vec![t]);
    }

    #[test]
    fn live_keeper_keeps_its_slots_after_the_group_empties() {
        // D16: the keeper sits outside the job's group and releases the
        // slots itself (writing the real run record), so an empty group with
        // a live keeper must not be pruned or recorded here.
        let mut s = state(2);
        let t = push(&mut s, 2, Class::Normal, 0);
        let mut s = run(s, 1).state;
        let w = push(&mut s, 1, Class::Normal, 2);
        s.holders[0].pid = 9_999;
        s.holders[0].start = 7;
        s.holders[0].kept = true;
        assert!(s.holders[0].pgid.is_some());
        let mut live = all_alive(&s);
        live.groups.clear();
        let out = admit(s, 3, &live);
        assert_eq!(holder_tickets(&out.state), vec![t]);
        assert!(out.records.is_empty());
        assert!(out.admitted.is_empty());
        assert_eq!(queue(&out.state)[0].ticket, w);
    }

    #[test]
    fn dead_keeper_is_pruned_like_any_holder() {
        let mut s = state(2);
        push(&mut s, 2, Class::Normal, 0);
        let mut s = run(s, 1).state;
        s.holders[0].pid = 9_999;
        s.holders[0].start = 7;
        s.holders[0].kept = true;
        let mut live = all_alive(&s);
        live.procs.remove(&(9_999, 7));
        live.groups.clear();
        let out = admit(s, 2, &live);
        assert!(out.state.holders.is_empty());
        assert!(out.records[0].kept);
    }

    #[test]
    fn a_budget_change_while_held() {
        let mut s = state(4);
        let a = push(&mut s, 3, Class::Normal, 0);
        let mut s = run(s, 1).state;
        // Lowered to 2 while 3 are held: the holder keeps its 3, nothing
        // else is admitted until it leaves.
        s.budget.as_mut().unwrap().budget = 2;
        let b = push(&mut s, 1, Class::Normal, 2);
        let out = run(s, 3);
        assert!(out.admitted.is_empty());
        assert_eq!(out.state.holders[0].claim.slots, 3);
        let mut s = out.state;
        s.remove(a);
        let out = run(s, 4);
        assert_eq!(out.admitted, vec![b]);
        // Raised: more fits at once.
        let mut s = out.state;
        s.budget.as_mut().unwrap().budget = 8;
        let c = push(&mut s, 7, Class::Normal, 5);
        assert_eq!(run(s, 6).admitted, vec![c]);
    }

    #[test]
    fn no_stored_budget_admits_nothing_but_still_prunes() {
        let mut s = State::default();
        push(&mut s, 1, Class::Normal, 0);
        let alive = push(&mut s, 1, Class::Normal, 0);
        let mut live = all_alive(&s);
        live.procs.remove(&(101, START));
        let out = admit(s, 1, &live);
        assert!(out.admitted.is_empty());
        let left: Vec<u64> = out.state.waiters.iter().map(|w| w.ticket).collect();
        assert_eq!(left, vec![alive]);
    }

    #[test]
    fn held_never_exceeds_budget_over_a_mixed_run() {
        // A deterministic churn: random-ish sizes and classes, holders
        // leaving in ticket order, checked after every step.
        let mut s = state(4);
        let mut seed = 7u64;
        let mut done = 0;
        for step in 0..200u64 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            if step < 60 {
                let class = if seed >> 63 == 0 {
                    Class::High
                } else {
                    Class::Normal
                };
                push(&mut s, (seed >> 33) as u32 % 6 + 1, class, step);
            }
            if step % 3 == 0 && !s.holders.is_empty() {
                let first = s.holders[0].ticket;
                s.remove(first);
                done += 1;
            }
            s = run(s, step).state;
            assert!(s.held() <= 4, "held {} at step {step}", s.held());
        }
        assert_eq!(done + s.holders.len() as u64, 60);
        assert!(s.waiters.is_empty());
    }

    fn pc(pid: u32, cpu_ns: u64) -> ProcCpu {
        ProcCpu {
            pid,
            start: 1,
            cpu_ns,
        }
    }

    /// One admitted holder (ticket pgid 101) with its muzzle dead and a
    /// live group reporting `cpu`; returns the state and the table.
    fn orphan(cpu: Vec<ProcCpu>) -> (State, Table) {
        let mut s = state(2);
        push(&mut s, 2, Class::Normal, 0);
        let s = run(s, 0).state;
        let mut live = all_alive(&s);
        live.procs.clear();
        live.cpu.insert(s.holders[0].pgid.unwrap(), cpu);
        (s, live)
    }

    fn set_cpu(live: &mut Table, s: &State, cpu: Vec<ProcCpu>) {
        live.cpu.insert(s.holders[0].pgid.unwrap(), cpu);
    }

    #[test]
    fn g1_live_muzzle_with_zero_cpu_is_never_pruned() {
        let mut s = state(2);
        push(&mut s, 2, Class::Normal, 0);
        let mut s = run(s, 0).state;
        let mut live = all_alive(&s);
        live.cpu.insert(s.holders[0].pgid.unwrap(), vec![pc(7, 0)]);
        for now in [1_000, 200_000, 10_000_000] {
            s = admit(s, now, &live).state;
        }
        assert_eq!(s.holders.len(), 1);
        assert_eq!(s.holders[0].orphan_since_ms, None);
    }

    #[test]
    fn g1_holder_seen_alive_again_loses_its_orphan_clocks() {
        let (s, mut live) = orphan(vec![pc(7, 5)]);
        let s = admit(s, 1_000, &live).state;
        assert!(s.holders[0].orphan_since_ms.is_some());
        assert!(s.holders[0].orphan_procs.is_some());
        let muzzle = (s.holders[0].pid, s.holders[0].start);
        live.procs.insert(muzzle);
        let s = admit(s, 2_000, &live).state;
        let h = &s.holders[0];
        assert_eq!(h.orphan_since_ms, None);
        assert_eq!(h.orphan_active_ms, None);
        assert_eq!(h.orphan_sample_ms, None);
        assert_eq!(h.orphan_procs, None);
        // A second transient sighting, past the idle limit since the first,
        // starts afresh.
        live.procs.remove(&muzzle);
        let out = admit(s, 500_000, &live);
        assert_eq!(out.state.holders.len(), 1);
        assert_eq!(out.state.holders[0].orphan_since_ms, Some(2_000));
    }

    #[test]
    fn g1_orphan_with_no_cpu_is_pruned_as_orphan_idle() {
        let (s, live) = orphan(vec![pc(7, 5)]);
        let s = admit(s, 1_000, &live).state;
        assert_eq!(s.holders[0].orphan_active_ms, Some(1_000));
        let s = admit(s, 60_000, &live).state;
        assert_eq!(s.holders.len(), 1, "within the grace");
        let out = admit(s, 121_000, &live);
        assert!(out.state.holders.is_empty());
        assert_eq!(out.records[0].killed, Some(Killed::OrphanIdle));
        // A kept holder is orphaned too.
        let (mut s, mut live) = orphan(vec![pc(7, 5)]);
        s.holders[0].kept = true;
        s.holders[0].pid = 9_999;
        live.procs.insert((9_999, s.holders[0].start));
        let s = admit(s, 1_000, &live).state;
        assert_eq!(s.holders[0].orphan_since_ms, Some(1_000));
        let out = admit(s, 121_000, &live);
        assert_eq!(out.records[0].killed, Some(Killed::OrphanIdle));
    }

    #[test]
    fn g1_member_exit_with_busy_survivor_is_active() {
        // 41 s total -> 31 s total, but the survivor burned 100% of a core.
        let (s, mut live) = orphan(vec![pc(7, 30_000_000_000), pc(8, 11_000_000_000)]);
        let s = admit(s, 0, &live).state;
        set_cpu(&mut live, &s, vec![pc(7, 31_000_000_000)]);
        // One second later the survivor used 1 s of CPU: active. Aggregate
        // deltas (31 - 41 < 0) would call it idle and prune at a 1 s limit.
        let cfg = AdmitConfig {
            orphan_idle_s: 1,
            orphan_ttl: 0,
        };
        let s = admit_with(s, 1_000, &live, cfg).state;
        assert_eq!(s.holders.len(), 1);
        assert_eq!(s.holders[0].orphan_active_ms, Some(1_000));
        // Over 100 s the survivor burned 100 s: a full core.
        set_cpu(&mut live, &s, vec![pc(7, 130_000_000_000)]);
        let s = admit(s, 100_000, &live).state;
        let set = vec![pc(7, 230_000_000_000)];
        set_cpu(&mut live, &s, set);
        let s = admit(s, 200_000, &live).state;
        assert_eq!(s.holders.len(), 1);
        assert_eq!(s.holders[0].orphan_active_ms, Some(200_000));
    }

    #[test]
    fn g1_same_millisecond_poll_does_not_advance_activity() {
        let (s, mut live) = orphan(vec![pc(7, 0)]);
        let s = admit(s, 1_000, &live).state;
        set_cpu(&mut live, &s, vec![pc(7, 999_000_000_000), pc(9, 1)]);
        let s = admit(s, 1_000, &live).state;
        assert_eq!(s.holders[0].orphan_active_ms, Some(1_000));
        assert_eq!(s.holders[0].orphan_procs, Some(vec![pc(7, 0)]));
        // The idle clock still runs from the first activity.
        set_cpu(&mut live, &s, vec![pc(7, 0)]);
        let out = admit(s, 121_000, &live);
        assert_eq!(out.records[0].killed, Some(Killed::OrphanIdle));
    }

    #[test]
    fn g1_cpu_is_sampled_at_most_once_a_second() {
        let (s, mut live) = orphan(vec![pc(7, 0)]);
        let s = admit(s, 1_000, &live).state;
        // Polls inside the second change nothing but `seen_ms`, however
        // busy the group is, so they give the store nothing to save.
        for now in [1_001, 1_250, 1_999] {
            set_cpu(&mut live, &s, vec![pc(7, now * 1_000_000), pc(9, 1)]);
            let mut out = admit(s.clone(), now, &live).state;
            assert_eq!(out.holders[0].seen_ms, Some(now));
            out.holders[0].seen_ms = s.holders[0].seen_ms;
            assert_eq!(out, s, "at {now}");
        }
        // The next sample covers the whole gap: nothing in it was lost.
        set_cpu(&mut live, &s, vec![pc(7, 20_000_000)]);
        let s = admit(s, 2_000, &live).state;
        assert_eq!(s.holders[0].orphan_sample_ms, Some(2_000));
        assert_eq!(s.holders[0].orphan_active_ms, Some(2_000));
        assert_eq!(s.holders[0].orphan_procs, Some(vec![pc(7, 20_000_000)]));
    }

    #[test]
    fn g1_poll_windows_shrink_with_their_threshold() {
        let windows = [0, 1, 2, 3, 4, 600, u64::MAX].map(|s| {
            let idle = AdmitConfig {
                orphan_idle_s: s,
                orphan_ttl: 0,
            };
            let ttl = AdmitConfig {
                orphan_idle_s: 0,
                orphan_ttl: s,
            };
            assert_eq!(
                (idle.seen_window_ms(), ttl.sample_window_ms()),
                (1000, 1000)
            );
            assert_eq!(idle.sample_window_ms(), ttl.seen_window_ms());
            idle.sample_window_ms()
        });
        assert_eq!(windows, [1000, 0, 0, 750, 1000, 1000, 1000]);
    }

    #[test]
    fn g1_a_short_idle_limit_sees_a_short_lived_worker() {
        let cfg = AdmitConfig {
            orphan_idle_s: 1,
            orphan_ttl: 0,
        };
        let (s, mut live) = orphan(vec![pc(7, 0)]);
        let s = admit_with(s, 1_000, &live, cfg).state;
        // A worker alive at the 1.25 s poll only: that poll must see it.
        set_cpu(&mut live, &s, vec![pc(7, 0), pc(9, 1)]);
        let s = admit_with(s, 1_250, &live, cfg).state;
        assert_eq!(s.holders[0].orphan_sample_ms, Some(1_250));
        assert_eq!(s.holders[0].orphan_active_ms, Some(1_250));
        set_cpu(&mut live, &s, vec![pc(7, 0)]);
        let s = admit_with(s, 2_000, &live, cfg).state;
        assert_eq!(s.holders.len(), 1, "active 750 ms ago");
        let out = admit_with(s, 2_250, &live, cfg);
        assert_eq!(out.records[0].killed, Some(Killed::OrphanIdle));
    }

    #[test]
    fn g1_idle_release_never_rests_on_an_old_sample() {
        // Idle since 1 s, last sampled 100 ms before the 120 s limit; the
        // group woke up since. The limit's own pass must look again.
        let (s, mut live) = orphan(vec![pc(7, 5)]);
        let s = admit(s, 1_000, &live).state;
        let s = admit(s, 120_900, &live).state;
        assert_eq!(s.holders[0].orphan_sample_ms, Some(120_900));
        assert_eq!(s.holders[0].orphan_active_ms, Some(1_000));
        let still_idle = admit(s.clone(), 121_000, &live);
        assert_eq!(still_idle.records[0].killed, Some(Killed::OrphanIdle));
        set_cpu(&mut live, &s, vec![pc(7, 50_000_000)]);
        let out = admit(s, 121_000, &live);
        assert_eq!(holder_tickets(&out.state), vec![1]);
        assert_eq!(out.state.holders[0].orphan_active_ms, Some(121_000));
    }

    #[test]
    fn g1_ttl_fires_inside_the_sample_window() {
        let (mut s, live) = orphan(vec![pc(7, 5)]);
        s.holders[0].orphan_since_ms = Some(1_000);
        let s = admit(s, 600_900, &live).state;
        let out = admit(s, 601_000, &live);
        assert_eq!(out.records[0].killed, Some(Killed::OrphanTtl));
    }

    #[test]
    fn g1_busy_orphan_survives_idle_but_not_ttl() {
        let (mut s, mut live) = orphan(vec![pc(7, 0)]);
        let mut cpu = 0u64;
        let mut now = 0;
        s = admit(s, now, &live).state;
        while now < 590_000 {
            now += 10_000;
            cpu += 5_000_000_000; // 50% of a core
            set_cpu(&mut live, &s, vec![pc(7, cpu)]);
            s = admit(s, now, &live).state;
            assert_eq!(s.holders.len(), 1, "at {now}");
        }
        cpu += 5_000_000_000;
        set_cpu(&mut live, &s, vec![pc(7, cpu)]);
        let out = admit(s, 600_000, &live);
        assert!(out.state.holders.is_empty());
        assert_eq!(out.records[0].killed, Some(Killed::OrphanTtl));
    }

    #[test]
    fn g1_unreadable_cpu_still_starts_the_clock_and_hits_ttl() {
        let mut s = state(2);
        push(&mut s, 2, Class::Normal, 0);
        let mut s = run(s, 1_000).state;
        s.holders[0].seen_ms = Some(100_000);
        let live = Table {
            groups: s.holders.iter().filter_map(|h| h.pgid).collect(),
            ..Table::default()
        };
        let s = admit(s, 200_000, &live).state;
        assert_eq!(s.holders[0].orphan_since_ms, Some(100_000));
        assert_eq!(s.holders[0].orphan_active_ms, None);
        // Idle release never fires without CPU; TTL does, 600 s after since.
        let s = admit(s, 699_000, &live).state;
        assert_eq!(s.holders.len(), 1);
        let out = admit(s, 700_000, &live);
        assert_eq!(out.records[0].killed, Some(Killed::OrphanTtl));
    }

    #[test]
    fn g1_empty_group_sample_with_live_scope_uses_only_ttl() {
        let (mut s, mut live) = orphan(vec![]);
        s.holders[0].scope = Some("u.scope".into());
        live.groups.clear();
        live.scopes.insert("u.scope".into());
        let s = admit(s, 1_000, &live).state;
        let s = admit(s, 200_000, &live).state;
        assert_eq!(s.holders.len(), 1);
        assert_eq!(s.holders[0].orphan_active_ms, None);
        let out = admit(s, 601_000, &live);
        assert_eq!(out.records[0].killed, Some(Killed::OrphanTtl));
    }

    #[test]
    fn g1_ttl_prune_with_clock_before_run_start_does_not_panic() {
        let (mut s, live) = orphan(vec![pc(7, 5)]);
        s.holders[0].run_start_ms = 1_000_000;
        s.holders[0].seen_ms = Some(1_000_000);
        let s = admit(s, 1_000, &live).state;
        assert_eq!(s.holders[0].orphan_since_ms, Some(1_000));
        let out = admit(s, 601_000, &live);
        assert_eq!(out.records[0].killed, Some(Killed::OrphanTtl));
        assert_eq!(out.records[0].ran_s, 0.0);
    }

    #[test]
    fn g1_orphan_prunes_end_at_now_not_stale_seen_ms() {
        // OrphanTtl: claim started at 1s, last seen at 35s, no polls until TTL
        // fires at 635s (e.g. across sleep). The claim was held until 635s, so
        // end and ran_s reflect 635s rather than the stale 35s sighting.
        let (mut s, live) = orphan(vec![pc(7, 5)]);
        s.holders[0].run_start_ms = 1_000;
        s.holders[0].seen_ms = Some(35_000);
        s.holders[0].orphan_since_ms = Some(35_000);
        let out = admit(s, 635_000, &live);
        assert_eq!(out.records[0].killed, Some(Killed::OrphanTtl));
        assert_eq!(out.records[0].ran_s, 634.0);
        assert_eq!(out.records[0].end, rfc3339(635_000));

        // OrphanIdle: same when idle release fires after a gap in sightings.
        let (mut s, live) = orphan(vec![pc(7, 5)]);
        s.holders[0].run_start_ms = 1_000;
        s.holders[0].seen_ms = Some(10_000);
        s.holders[0].orphan_since_ms = Some(10_000);
        s.holders[0].orphan_active_ms = Some(10_000);
        s.holders[0].orphan_sample_ms = Some(10_000);
        s.holders[0].orphan_procs = Some(vec![pc(7, 5)]);
        let out = admit(s, 130_000, &live);
        assert_eq!(out.records[0].killed, Some(Killed::OrphanIdle));
        assert_eq!(out.records[0].ran_s, 129.0);
        assert_eq!(out.records[0].end, rfc3339(130_000));
    }
}
