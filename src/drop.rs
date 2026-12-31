//! Unit `drop` (G4): `muzzle drop` clears wedged claims without editing
//! `state.json`.
//!
//! Three phases, so the state lock is never held while waiting on a job:
//! 1. validate the selectors (before any state access), read the state, pick
//!    the holders, and with `--kill` tie each job to its claim (a refusal
//!    changes nothing);
//! 2. with `--kill`, end the jobs, no lock. A claim whose job can't be shown
//!    to be gone stays;
//! 3. remove the holders and append their `killed: "dropped"` lines. One that
//!    its muzzle or keeper released meanwhile has its line already.

use std::path::Path;
use std::process::{Command, ExitCode};
use std::time::{Duration, Instant};

use crate::admit::rfc3339;
use crate::cli::DropArgs;
use crate::exit;
use crate::proc;
use crate::state::{Holder, Killed, ProcId, RunRecord, ScopeProbe, State, Store};
use crate::status::now_ms;

/// SIGTERM to SIGKILL grace, polled every [`POLL`].
const GRACE: Duration = Duration::from_secs(5);
/// How long a SIGKILLed job gets to be gone.
const SETTLE: Duration = Duration::from_secs(2);
/// Short, because a group is followed by its known members: a worker that
/// forks and then exits must be seen in between (see [`Group::look`]).
const POLL: Duration = Duration::from_millis(20);
/// Bounds [`Group::kill`]'s stop rounds; [`end`] calls it again anyway.
const FREEZES: usize = 10;

/// The selector check, which needs no state: run before the store is opened
/// so a bad invocation never reads (or quarantines) `state.json`.
fn usage(args: &DropArgs) -> Result<(), String> {
    if args.tickets.is_empty() && !args.dead && args.agent.is_none() {
        return Err("name a ticket, or pass --dead or --agent NAME".into());
    }
    Ok(())
}

/// Picks the holders `args` names. `live` says whether a holder is healthy
/// (its muzzle lives and it is not kept). `Err` is a usage error for stderr.
fn select(
    state: &State,
    args: &DropArgs,
    live: impl Fn(&Holder) -> bool,
) -> Result<Vec<Holder>, String> {
    usage(args)?;
    if !args.tickets.is_empty() {
        let mut out: Vec<Holder> = Vec::new();
        for t in &args.tickets {
            let Some(h) = state.holders.iter().find(|h| h.ticket == *t) else {
                return Err(format!("no holder with ticket {t}"));
            };
            if live(h) && !args.force {
                return Err(format!(
                    "ticket {t} is live (its muzzle is running); pass --force to drop it"
                ));
            }
            if args.kill && h.pgid.is_none() && h.scope.is_none() {
                return Err(format!(
                    "ticket {t} has no process group yet, nothing to --kill; drop it without --kill"
                ));
            }
            if !out.iter().any(|o| o.ticket == *t) {
                out.push(h.clone());
            }
        }
        return Ok(out);
    }
    let out: Vec<Holder> = state
        .holders
        .iter()
        .filter(|h| !live(h))
        .filter(|h| {
            args.agent
                .as_deref()
                .is_none_or(|a| h.claim.agent.as_deref() == Some(a))
        })
        .filter(|h| !args.kill || h.pgid.is_some() || h.scope.is_some())
        .cloned()
        .collect();
    Ok(out)
}

/// Unreadable counts as live, so `--dead` inside a sandbox doesn't drop
/// other sessions' running jobs. Signalling uses the strict check.
fn is_live(h: &Holder) -> bool {
    !h.kept && proc::is_alive_or_unreadable(h.pid as proc::Pid, h.start)
}

/// The `runs.jsonl` line for a dropped holder; the run ends now.
fn record(h: Holder, now_ms: u64, budget: Option<u32>) -> RunRecord {
    let end_ms = now_ms.max(h.run_start_ms);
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
        ran_s: (end_ms - h.run_start_ms) as f64 / 1000.0,
        exit: None,
        killed: Some(Killed::Dropped),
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

/// The effective uid of `pid`, from the process credentials. `None` when
/// unreadable: the caller fails closed. (Not `/proc/PID` ownership, which the
/// kernel presents as root for non-dumpable processes, and not `kill(pid, 0)`,
/// which root passes for every uid.)
fn euid_of(pid: proc::Pid) -> Option<u32> {
    #[cfg(target_os = "linux")]
    {
        let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
        // "Uid:\treal\teffective\tsaved\tfs"
        let line = status.lines().find_map(|l| l.strip_prefix("Uid:"))?;
        line.split_whitespace().nth(1)?.parse().ok()
    }
    #[cfg(target_os = "macos")]
    {
        // PROC_PIDTBSDINFO is EPERM for another euid unless we are root,
        // which is the fail-closed answer for a foreign process anyway.
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
        // SAFETY: the buffer is `size` bytes.
        let n = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTBSDINFO,
                0,
                (&mut info as *mut libc::proc_bsdinfo).cast(),
                size,
            )
        };
        (n == size).then_some(info.pbi_uid)
    }
}

/// Whether `(pid, start)` is ours to signal: its effective uid is ours, read
/// between two start-stamp reads so the uid belongs to the sampled process.
fn mine(pid: proc::Pid, start: proc::StartTime) -> bool {
    // SAFETY: geteuid has no preconditions.
    let me = unsafe { libc::geteuid() };
    proc::is_alive(pid, start) && euid_of(pid) == Some(me) && proc::is_alive(pid, start)
}

/// Whether the listing `now` of group `pgid` is the claim's own, and not of
/// a group that reused the number (G4). The kernel doesn't hand out a number
/// that still names a group, so one member known to be the job's proves the
/// whole group, if it is `there`, still in the group, after the listing: then
/// the group was never empty in between. Known are
/// - the processes in `known`, by pid and start: recorded for the claim in
///   this boot, or since seen in the group while it was proven;
/// - those in the claim's own scope (`in_scope`).
///
/// Nothing else is evidence. An age isn't: a start stamp can tie, and a
/// process older than the keeper can join a new group. `MUZZLE_HOLD` isn't:
/// anyone can set it, and a daemon that left the job still carries it. Nor
/// is G1's `orphan_procs`, sampled by bare pgid.
///
/// A leader with a known pid and another start is a reuse whatever else.
fn attributed(
    pgid: proc::Pid,
    known: &[ProcId],
    now: &[ProcId],
    in_scope: impl Fn(ProcId) -> bool,
    there: impl Fn(ProcId) -> bool,
) -> bool {
    let reused = now.iter().any(|m| {
        m.pid == pgid as u32 && known.iter().any(|k| k.pid == m.pid && k.start != m.start)
    });
    !reused
        && now
            .iter()
            .any(|&m| (known.contains(&m) || in_scope(m)) && there(m))
}

/// Whether `m` runs in the scope `unit`; false on macOS.
fn in_unit(m: ProcId, unit: Option<&str>) -> bool {
    unit.is_some_and(|unit| {
        let uid = unsafe { libc::geteuid() };
        proc::cgroup_of(m.pid as proc::Pid).is_some_and(|dir| is_unit_dir_for_uid(&dir, uid, unit))
    })
}

/// Whether the cgroup `dir` is that of the current user manager's unit `unit`,
/// or one the job made below it. The manager puts a scope directly under
/// `/sys/fs/cgroup/user.slice/user-{uid}.slice/user@{uid}.service/<slices>/UNIT`,
/// so any other hierarchy or UID is rejected.
fn is_unit_dir_for_uid(dir: &Path, uid: u32, unit: &str) -> bool {
    let expected = format!("/sys/fs/cgroup/user.slice/user-{uid}.slice/user@{uid}.service");
    let Ok(rel) = dir.strip_prefix(&expected) else {
        return false;
    };
    rel.iter()
        .map(|part| part.to_string_lossy())
        .find(|part| !part.ends_with(".slice"))
        .is_some_and(|part| part == unit)
}

/// What a [`Group::look`] found.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Look {
    Empty,
    /// Proven the claim's; `known` has every member.
    Ours,
    /// Has members, but nothing shows whose.
    Unknown,
}

/// The process group of a claim being killed.
#[derive(Debug)]
struct Group {
    pgid: proc::Pid,
    known: Vec<ProcId>,
    unit: Option<String>,
}

impl Group {
    /// List the group again, and learn the members it gained.
    fn look(&mut self) -> Look {
        let pgid = self.pgid;
        let now = proc::group_ids(pgid).unwrap_or_default();
        let there = |m: ProcId| {
            let pid = m.pid as proc::Pid;
            proc::pgid(pid) == Some(pgid) && proc::is_alive(pid, m.start)
        };
        let in_scope = |m| in_unit(m, self.unit.as_deref());
        if attributed(pgid, &self.known, &now, in_scope, there) {
            for m in now {
                if !self.known.contains(&m) {
                    self.known.push(m);
                }
            }
            return Look::Ours;
        }
        // Not from `now`, which lacks the members we may not read.
        match proc::group_members(pgid) {
            Ok(m) if m.is_empty() => Look::Empty,
            _ => Look::Unknown,
        }
    }

    /// Signals the `wanted` members that are ours to signal, each only while
    /// its `(pid, start)` matches and it is in the group, so a recycled pid
    /// is never hit.
    fn signal(&self, sig: libc::c_int, wanted: impl Fn(ProcId) -> bool) {
        for m in self.known.iter().filter(|&&m| wanted(m)) {
            let pid = m.pid as proc::Pid;
            if proc::pgid(pid) == Some(self.pgid) && mine(pid, m.start) {
                // SAFETY: pid was verified against its start time just above.
                unsafe { libc::kill(pid, sig) };
            }
        }
    }

    /// SIGKILL, after a [`Look::Ours`], to each member and never to the
    /// group: its last member can exit just before the call, and the number
    /// be another group's by then. They are stopped first, until a listing
    /// has no new one: a build forking all the time would otherwise leave
    /// one behind that nothing known vouches for.
    fn kill(&mut self) {
        for _ in 0..FREEZES {
            let seen = self.known.len();
            self.signal(libc::SIGSTOP, |_| true);
            if self.look() != Look::Ours || self.known.len() == seen {
                break;
            }
        }
        self.signal(libc::SIGKILL, |_| true);
    }
}

/// The scope `h`'s job was started in, if it is certain to be that one: from
/// this boot, and named for the muzzle that spawned the job and the ticket
/// (`run::scope::unit_name`).
fn verified_unit<'a>(h: &'a Holder, boot: Option<&str>) -> Option<&'a str> {
    if boot.is_none() || h.boot.as_deref() != boot {
        return None;
    }
    let m = h.muzzle.unwrap_or(ProcId {
        pid: h.pid,
        start: h.start,
    });
    let name = format!("-{}-{}-{}.scope", m.pid, m.start, h.ticket);
    h.unit.as_deref().filter(|u| u.ends_with(&name))
}

/// What `--kill` has to end for one claim.
#[derive(Debug)]
struct Plan {
    ticket: u64,
    /// The job's scope, verified.
    unit: Option<String>,
    /// D16a: a container's job is only in the scope, so without systemd
    /// there is nothing to signal.
    container: bool,
    probe: Option<ScopeProbe>,
    /// `None` when there is nothing to signal.
    group: Option<Group>,
    /// systemd is stopping the scope.
    stopping: bool,
}

impl Plan {
    /// Ties `h`'s job to the claim. `Err` when that fails: nothing may be
    /// signalled then.
    fn new(h: &Holder, boot: Option<&str>) -> Result<Plan, String> {
        let unit = verified_unit(h, boot).map(String::from);
        let refuse = |what: String| {
            Err(format!(
                "ticket {}: {what} can't be tied to this claim (its number was reused, or the claim is from another boot or an older muzzle); not signalling. Drop it without --kill",
                h.ticket
            ))
        };
        // A host run's scope is gone with its boot. Otherwise it may still
        // have processes, which an empty group doesn't rule out.
        let rebooted = matches!((h.boot.as_deref(), boot), (Some(a), Some(b)) if a != b);
        let scope = h.scope.as_ref().or(h.unit.as_ref().filter(|_| !rebooted));
        if let (Some(scope), None) = (scope, &unit) {
            return refuse(format!("scope {scope}"));
        }
        // SAFETY: getpgrp has no preconditions.
        let own = unsafe { libc::getpgrp() };
        let mut group = None;
        if let Some(pgid) = h
            .pgid
            .map(|g| g as proc::Pid)
            .filter(|&g| g > 1 && g != own)
        {
            let mut known = Vec::new();
            if boot.is_some() && h.boot.as_deref() == boot {
                known.extend(&h.job_procs);
                known.extend(h.muzzle);
                known.push(ProcId {
                    pid: h.pid,
                    start: h.start,
                });
            }
            let mut g = Group {
                pgid,
                known,
                unit: unit.clone(),
            };
            match g.look() {
                Look::Empty => {}
                Look::Ours => group = Some(g),
                Look::Unknown => return refuse(format!("process group {pgid}")),
            }
        }
        Ok(Plan {
            ticket: h.ticket,
            unit,
            container: h.scope.is_some(),
            probe: h.probe.clone(),
            group,
            stopping: false,
        })
    }

    /// The scope has no processes, or there is none. Asked of every scoped
    /// run: a host job's can leave the group (`setsid`) but not the scope.
    fn scope_done(&self) -> bool {
        !self
            .unit
            .as_deref()
            .is_some_and(|u| crate::run::scope_populated(u, self.probe.as_ref()))
    }

    /// SIGTERM to the whole job. systemd does it for a scope, where it also
    /// reaches what left the group; the group gets it for the rest, or for
    /// everything when there is no scope or no manager to ask.
    fn begin(&mut self) -> Result<(), String> {
        if let Some(unit) = &self.unit
            && !(self.container && self.scope_done())
        {
            match systemctl(&["stop", "--no-block", unit]) {
                Ok(()) => self.stopping = true,
                // Only the scope has a container's job.
                Err(e) if self.container => return Err(e),
                // The group still gets its signals; `done` asks the scope.
                Err(_) => {}
            }
        }
        if let Some(g) = &self.group {
            // Not again to those in the scope: to many programs a second
            // one means "now".
            let unit = self.unit.as_deref().filter(|_| self.stopping);
            g.signal(libc::SIGTERM, |m| !in_unit(m, unit));
        }
        Ok(())
    }

    fn done(&mut self) -> bool {
        self.group.as_mut().is_none_or(|g| g.look() == Look::Empty) && self.scope_done()
    }

    /// Also when the stop failed: the scope is what has to empty.
    fn kill_scope(&self) {
        if let Some(unit) = self.unit.as_ref().filter(|_| !self.scope_done()) {
            // Fails when the scope emptied meanwhile; `done` decides.
            let _ = systemctl(&["kill", "--signal=SIGKILL", unit]);
        }
    }

    fn kill_group(&mut self) {
        if let Some(g) = &mut self.group
            && g.look() == Look::Ours
        {
            g.kill();
        }
    }

    fn left(&self) -> String {
        match (&self.group, &self.unit) {
            (Some(g), _) if !matches!(proc::group_members(g.pgid), Ok(m) if m.is_empty()) => {
                format!("process group {} still has processes", g.pgid)
            }
            (_, Some(unit)) => format!("{unit} still has processes"),
            _ => "the job still has processes".into(),
        }
    }
}

/// `systemctl --user ARGS`. `Err` says why it failed: the manager is
/// unreachable, or it refused.
fn systemctl(args: &[&str]) -> Result<(), String> {
    let what = args.join(" ");
    if !proc::systemd_user_reachable() {
        return Err(format!("systemd user manager not reachable, for {what}"));
    }
    match Command::new("systemctl").arg("--user").args(args).output() {
        Ok(o) if o.status.success() => Ok(()),
        Ok(o) => Err(format!(
            "systemctl --user {what} failed ({}): {}",
            o.status,
            String::from_utf8_lossy(&o.stderr).trim()
        )),
        Err(e) => Err(format!("systemctl --user {what}: {e}")),
    }
}

/// Ends the jobs of `plans` together: SIGTERM, up to [`GRACE`] for them to
/// exit, then SIGKILL. Returns the tickets whose job isn't known to be gone,
/// with why: a worker that forked in its SIGTERM handler, say, still uses the
/// slots, so its claim must stay.
fn end(mut plans: Vec<Plan>) -> Vec<(u64, String)> {
    let mut failed = Vec::new();
    plans.retain_mut(|p| match p.begin() {
        Ok(()) => true,
        Err(e) => {
            failed.push((p.ticket, e));
            false
        }
    });
    let wait = |plans: &mut Vec<Plan>, within: Duration, kill: bool| {
        let deadline = Instant::now() + within;
        loop {
            if kill {
                plans.iter_mut().for_each(Plan::kill_group);
            }
            plans.retain_mut(|p| !p.done());
            if plans.is_empty() || Instant::now() >= deadline {
                return;
            }
            std::thread::sleep(POLL);
        }
    };
    wait(&mut plans, GRACE, false);
    plans.iter().for_each(Plan::kill_scope);
    wait(&mut plans, SETTLE, true);
    failed.extend(plans.iter().map(|p| (p.ticket, p.left())));
    failed
}

pub fn main(args: &DropArgs) -> anyhow::Result<ExitCode> {
    if let Err(msg) = usage(args) {
        eprintln!("muzzle: drop: {msg}");
        return Ok(ExitCode::from(exit::USAGE));
    }
    let store = Store::open_default()?;
    let state = store.read()?;
    let picked = match select(&state, args, is_live) {
        Ok(p) => p,
        Err(msg) => {
            eprintln!("muzzle: drop: {msg}");
            return Ok(ExitCode::from(exit::USAGE));
        }
    };
    if picked.is_empty() {
        println!("muzzle: nothing to drop");
        return Ok(ExitCode::SUCCESS);
    }
    let mut tickets: Vec<u64> = picked.iter().map(|h| h.ticket).collect();
    let mut code = ExitCode::SUCCESS;
    if args.kill {
        // Everything that can refuse for lack of evidence does so here,
        // before anything is signalled.
        let boot = proc::boot_id();
        let mut plans = Vec::new();
        for h in &picked {
            match Plan::new(h, boot.as_deref()) {
                Ok(p) => plans.push(p),
                Err(msg) => {
                    eprintln!("muzzle: drop: {msg}");
                    return Ok(ExitCode::from(exit::INTERNAL));
                }
            }
        }
        // G4: the claim stays in state.json through the whole shutdown, so
        // no other run is admitted onto slots still in use, and the state
        // lock is never held across the grace. Only the claims whose job is
        // gone are removed; a runner that exited and released itself
        // meanwhile has already logged its own line.
        for (ticket, why) in end(plans) {
            eprintln!(
                "muzzle: drop: ticket {ticket}: {why}; claim kept. Retry, or drop it without --kill"
            );
            tickets.retain(|t| *t != ticket);
            code = ExitCode::from(exit::INTERNAL);
        }
    }
    let now = now_ms();
    let dropped = store.update_logged(now, |s| {
        let budget = s.budget.map(|b| b.budget);
        let mut done = Vec::new();
        let mut records = Vec::new();
        for t in &tickets {
            // Already released or pruned meanwhile: its own line is written.
            if let Some(i) = s.holders.iter().position(|h| h.ticket == *t) {
                let h = s.holders.remove(i);
                done.push(*t);
                records.push(record(h, now, budget));
            }
        }
        Ok((done, records))
    })?;
    // A keeper polls the group too, and may see it empty and log the run's
    // end before drop gets to the claim.
    let (dropped, released): (Vec<u64>, Vec<u64>) =
        tickets.iter().partition(|t| dropped.contains(t));
    for (what, list) in [("dropped", dropped), ("already released", released)] {
        if !list.is_empty() {
            let names: Vec<String> = list.iter().map(u64::to_string).collect();
            println!(
                "muzzle: {what} {} holder{}: {}",
                list.len(),
                if list.len() == 1 { "" } else { "s" },
                names.join(" ")
            );
        }
    }
    Ok(code)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admit::Class;
    use crate::state::Claim;

    fn holder(ticket: u64, agent: &str, kept: bool, pgid: Option<u32>) -> Holder {
        Holder {
            ticket,
            pid: ticket as u32,
            start: 1,
            pgid,
            run_start_ms: 1000,
            waited_s: 0.5,
            enforced: false,
            kept,
            enforced_reason: None,
            scope: None,
            probe: None,
            admit_load1: None,
            admit_held: None,
            seen_ms: None,
            orphan_since_ms: None,
            orphan_active_ms: None,
            orphan_sample_ms: None,
            orphan_procs: None,
            grace: false,
            job_procs: Vec::new(),
            muzzle: None,
            boot: None,
            unit: None,
            claim: Claim {
                slots: 2,
                class: Class::Normal,
                agent: Some(agent.into()),
                rule: Some("gate".into()),
                cwd: "/tmp".into(),
                repo: None,
                cfg: None,
                pane: None,
            },
        }
    }

    fn args(tickets: &[u64], dead: bool, agent: Option<&str>, kill: bool, force: bool) -> DropArgs {
        DropArgs {
            tickets: tickets.to_vec(),
            dead,
            agent: agent.map(String::from),
            kill,
            force,
        }
    }

    fn state() -> State {
        State {
            holders: vec![
                holder(1, "a", false, Some(10)), // live (odd tickets)
                holder(2, "a", false, Some(20)), // dead muzzle
                holder(3, "b", true, Some(30)),  // kept
                holder(4, "b", false, None),     // dead, not spawned
            ],
            ..State::default()
        }
    }

    fn live(h: &Holder) -> bool {
        h.ticket == 1
    }

    fn tickets(v: Result<Vec<Holder>, String>) -> Vec<u64> {
        v.unwrap().iter().map(|h| h.ticket).collect()
    }

    #[test]
    fn needs_a_selector() {
        assert!(select(&state(), &args(&[], false, None, false, false), live).is_err());
    }

    #[test]
    fn dead_skips_live() {
        let got = select(&state(), &args(&[], true, None, false, false), live);
        assert_eq!(tickets(got), [2, 3, 4]);
    }

    #[test]
    fn agent_picks_that_agents_orphans() {
        let got = select(&state(), &args(&[], false, Some("a"), false, false), live);
        assert_eq!(tickets(got), [2]);
        let got = select(&state(), &args(&[], false, Some("zz"), false, false), live);
        assert!(tickets(got).is_empty());
    }

    #[test]
    fn live_needs_force() {
        let e = select(&state(), &args(&[1], false, None, false, false), live).unwrap_err();
        assert!(e.contains("--force"), "{e}");
        let got = select(&state(), &args(&[1], false, None, false, true), live);
        assert_eq!(tickets(got), [1]);
    }

    #[test]
    fn unknown_ticket_is_refused() {
        assert!(select(&state(), &args(&[99], false, None, false, false), live).is_err());
    }

    #[test]
    fn kill_refuses_unspawned_holder() {
        let e = select(&state(), &args(&[4], false, None, true, false), live).unwrap_err();
        assert!(e.contains("no process group"), "{e}");
        assert!(select(&state(), &args(&[4], false, None, false, false), live).is_ok());
        // A scope is stoppable without a group.
        let mut st = state();
        st.holders[3].scope = Some("muzzle-x.scope".into());
        assert!(select(&st, &args(&[4], false, None, true, false), live).is_ok());
    }

    #[test]
    fn record_is_dropped_and_ends_now() {
        let r = record(holder(2, "a", false, Some(20)), 4000, Some(8));
        assert_eq!(r.killed, Some(Killed::Dropped));
        assert_eq!(r.ran_s, 3.0);
        assert_eq!(r.budget, Some(8));
        assert_eq!(r.exit, None);
    }

    #[test]
    fn own_group_is_nothing_to_signal() {
        // SAFETY: getpgrp has no preconditions.
        let own = unsafe { libc::getpgrp() } as u32;
        for pgid in [own, 1] {
            let p = Plan::new(&holder(1, "a", false, Some(pgid)), Some("b")).unwrap();
            assert!(p.group.is_none());
        }
    }

    #[test]
    fn euid_is_the_process_credential() {
        let me = std::process::id() as proc::Pid;
        // SAFETY: geteuid has no preconditions.
        assert_eq!(euid_of(me), Some(unsafe { libc::geteuid() }));
        assert!(mine(me, proc::start_time(me).unwrap()));
        // Unreadable credentials fail closed.
        assert_eq!(euid_of(4_000_000), None);
        assert!(!mine(4_000_000, 1));
        // A stale start stamp is not ours either.
        assert!(!mine(me, proc::start_time(me).unwrap() + 1));
    }

    fn id(pid: u32, start: u64) -> ProcId {
        ProcId { pid, start }
    }

    #[test]
    fn a_group_is_attributed_only_by_a_known_member_still_in_it() {
        let no = |_: ProcId| false;
        let yes = |_: ProcId| true;
        let known = [id(50, 1), id(51, 9)];
        assert!(attributed(50, &known, &[id(50, 1), id(60, 3)], no, yes));
        assert!(attributed(50, &known, &[id(51, 9), id(60, 3)], no, yes));
        // Gone after the listing: the rest may be another group's.
        assert!(!attributed(50, &known, &[id(51, 9), id(60, 3)], no, no));
        // A known pid with another start is another process, however old.
        assert!(!attributed(50, &known, &[id(51, 8)], no, yes));
        assert!(!attributed(50, &known, &[], no, yes));
        assert!(!attributed(50, &[], &[id(60, 3)], no, yes));
        // The claim's scope is as good.
        let scoped = |m: ProcId| m.pid == 60;
        assert!(attributed(50, &[], &[id(60, 3)], scoped, yes));
        assert!(!attributed(50, &[], &[id(60, 3)], scoped, no));
        // A leader that contradicts the record is a reuse, whatever else.
        let now = [id(50, 2), id(51, 9), id(60, 3)];
        assert!(!attributed(50, &known, &now, yes, yes));
    }

    #[test]
    fn a_unit_is_matched_where_the_user_manager_puts_it() {
        let unit = "muzzle-7-1-7.scope";
        let manager = "/sys/fs/cgroup/user.slice/user-1000.slice/user@1000.service";
        let is =
            |rest: &str| is_unit_dir_for_uid(Path::new(&format!("{manager}/{rest}")), 1000, unit);
        assert!(is("app.slice/muzzle-7-1-7.scope"));
        assert!(is("muzzle-7-1-7.scope"));
        assert!(is("app.slice/app-x.slice/muzzle-7-1-7.scope"));
        // The job made a cgroup of its own.
        assert!(is("app.slice/muzzle-7-1-7.scope/job"));
        // Part of a name, or a directory in another unit.
        assert!(!is("app.slice/x-muzzle-7-1-7.scope"));
        assert!(!is("app.slice/muzzle-7-1-7.scope.d"));
        assert!(!is("app.slice/other.scope/muzzle-7-1-7.scope"));
        assert!(!is("app.slice"));
        // Different UID or unrelated cgroup hierarchy must never match.
        assert!(!is_unit_dir_for_uid(
            Path::new(
                "/sys/fs/cgroup/user.slice/user-1000.slice/user@1000.service/app.slice/muzzle-7-1-7.scope"
            ),
            1001,
            unit
        ));
        assert!(!is_unit_dir_for_uid(
            Path::new("/sys/fs/cgroup/fake/user@1000.service/app.slice/muzzle-7-1-7.scope"),
            1000,
            unit
        ));
        assert!(!is_unit_dir_for_uid(
            Path::new("/sys/fs/cgroup/system.slice/muzzle-7-1-7.scope"),
            1000,
            unit
        ));
    }

    #[test]
    fn a_scope_is_verified_by_boot_and_name() {
        let mut h = holder(7, "a", false, Some(20));
        h.unit = Some("muzzle-7-1-7.scope".into());
        // No boot recorded, or not this one, or this one unknown.
        assert_eq!(verified_unit(&h, Some("b")), None);
        assert_eq!(verified_unit(&h, None), None);
        h.boot = Some("a".into());
        assert_eq!(verified_unit(&h, Some("b")), None);
        assert_eq!(verified_unit(&h, None), None);
        assert_eq!(verified_unit(&h, Some("a")), h.unit.as_deref());
        // After a handoff the name is still the muzzle's, not the keeper's.
        h.pid = 99;
        assert_eq!(verified_unit(&h, Some("a")), None);
        h.muzzle = Some(id(7, 1));
        assert_eq!(verified_unit(&h, Some("a")), h.unit.as_deref());
        // Another claim's, even one whose ticket ends the same.
        h.unit = Some("muzzle-7-1-17.scope".into());
        assert_eq!(verified_unit(&h, Some("a")), None);
        // A claim whose scope isn't verified is refused, a host run's too,
        // unless that scope went with its boot.
        h.pgid = None;
        assert!(Plan::new(&h, Some("a")).unwrap_err().contains("scope"));
        assert!(Plan::new(&h, None).unwrap_err().contains("scope"));
        assert!(Plan::new(&h, Some("b")).is_ok());
        h.scope = h.unit.clone();
        assert!(Plan::new(&h, Some("a")).unwrap_err().contains("scope"));
    }

    #[test]
    fn selectors_are_checked_without_state() {
        assert!(usage(&args(&[], false, None, true, true)).is_err());
        assert!(usage(&args(&[], true, None, false, false)).is_ok());
    }
}
