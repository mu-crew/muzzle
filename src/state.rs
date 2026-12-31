//! Unit `state` (spec §Architecture 2): `$XDG_STATE_HOME/muzzle/state.json`,
//! read-modify-write under an exclusive lock on `state.lock`.
//!
//! Every change is one short [`Store::update`]: lock, read, mutate, write to
//! a temp file, rename, unlock. A queue poll that changed nothing skips the
//! write ([`Store::poll_logged`]).
//!
//! The lock is `std::fs::File::lock` (flock on Unix), so it is released by
//! the kernel when a holder is SIGKILLed and no stale lock file can wedge
//! the queue.

use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};

use crate::admit::{AdmitConfig, Class};

/// The `state.json` schema version. A newer file is refused rather than
/// rewritten, so an older muzzle can't drop fields it doesn't know.
pub const SCHEMA_VERSION: u32 = 1;

/// D17a: stored budget values are cleared once the file has been idle (no
/// holders, no waiters) for longer than this.
pub const BUDGET_TTL_MS: u64 = 60 * 60 * 1000;

/// The whole of `state.json`. Times are Unix milliseconds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct State {
    pub v: u32,
    /// Monotonic; never reused, so a ticket names one request forever.
    pub next_ticket: u64,
    /// D17a: the budget the first run stored. `None` until then, or after
    /// the idle expiry.
    #[serde(default)]
    pub budget: Option<Budget>,
    /// In arrival (ticket) order. Admission order is [`crate::admit::queue`].
    #[serde(default)]
    pub waiters: Vec<Waiter>,
    #[serde(default)]
    pub holders: Vec<Holder>,
    /// Time of the last write, for the D17a expiry.
    #[serde(default)]
    pub updated_ms: u64,
}

impl Default for State {
    fn default() -> Self {
        State {
            v: SCHEMA_VERSION,
            next_ticket: 1,
            budget: None,
            waiters: Vec::new(),
            holders: Vec::new(),
            updated_ms: 0,
        }
    }
}

/// D17a: one budget per state file, shared by host and container runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Budget {
    pub budget: u32,
    pub cores: u32,
    /// Bytes of RAM per slot (D9).
    pub ram_per_slot: u64,
}

/// What a request asks for, carried from waiter to holder unchanged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Claim {
    /// As requested; [`crate::admit::admit`] caps it to the budget (D8).
    pub slots: u32,
    pub class: Class,
    pub agent: Option<String>,
    pub rule: Option<String>,
    pub cwd: String,
    /// The repo's main checkout (D27a). Added field: absent in a state
    /// file an older muzzle wrote.
    #[serde(default)]
    pub repo: Option<String>,
    /// The config hash (D28), copied into the run record.
    pub cfg: Option<String>,
    /// The tmux pane the run was started from (`$TMUX_PANE`), so mu can
    /// tell a worker queued here from a stalled one (every-harness D14).
    /// Added field: absent in a state file an older muzzle wrote.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Waiter {
    pub ticket: u64,
    pub pid: u32,
    /// Process start time as `proc` reports it; with `pid` it identifies
    /// the process, so a recycled pid counts as dead.
    pub start: u64,
    /// The group the job will run in, when already known (muzzle leads its
    /// group, D16). `None` when the job gets a new group at spawn.
    pub pgid: Option<u32>,
    pub enqueued_ms: u64,
    #[serde(flatten)]
    pub claim: Claim,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Holder {
    pub ticket: u64,
    /// The muzzle, or after a handoff the keeper (D16).
    pub pid: u32,
    pub start: u64,
    /// `None` between admission and spawn of a job that gets a new group.
    pub pgid: Option<u32>,
    pub run_start_ms: u64,
    pub waited_s: f64,
    /// Set at spawn: running under a systemd scope (D15).
    #[serde(default)]
    pub enforced: bool,
    /// A keeper took over the entry (D16).
    #[serde(default)]
    pub kept: bool,
    /// Why `enforced` is false despite a scope (D16a).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enforced_reason: Option<EnforcedReason>,
    /// The job's scope unit (`muzzle-….scope`), set only for a container
    /// run (D16a): its job lives outside the group, so the claim stays
    /// held while the scope still has processes (conmon), muzzle alive or
    /// not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    /// Where to look for that scope's processes (D16a), recorded at spawn
    /// by the muzzle that owns it. Answered from the holder, never from
    /// systemctl, so a waiter without a user bus (inside the container, ssh
    /// without lingering) can't read "no answer" as "empty".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probe: Option<ScopeProbe>,
    /// P12: the 1-minute load average and the slots others held, read when
    /// this muzzle found itself admitted; copied into its run line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admit_load1: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admit_held: Option<u32>,
    /// Last time the claim was seen in use: set at admission, by every
    /// `admit` pass that keeps the holder, and by the owning muzzle's or
    /// keeper's heartbeat. A pruned holder's run ends here, not at the
    /// prune (ran_s_lag_followup). `None` in a state file written before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seen_ms: Option<u64>,
    /// G1: when the holder was first seen orphaned (kept, or its muzzle
    /// dead): the TTL backstop's clock.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orphan_since_ms: Option<u64>,
    /// G1: last time the orphaned group showed activity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orphan_active_ms: Option<u64>,
    /// G1: when `orphan_procs` was sampled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orphan_sample_ms: Option<u64>,
    /// G1: the previous per-member CPU snapshot (at most 64 members).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orphan_procs: Option<Vec<ProcCpu>>,
    /// H4: promoted retroactively by `run --grace`; never swallows a nested
    /// `muzzle run` (D17).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub grace: bool,
    /// G4: processes known to be the job's, recorded while its group's
    /// number could not have been reused: the top command at spawn, the
    /// surviving members at a keeper handoff, before the top command was
    /// reaped. One of them still in `pgid` proves the group is this claim's.
    /// Unlike `orphan_procs`, which any waiter samples by bare pgid.
    /// Added field: empty in a state file an older muzzle wrote.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub job_procs: Vec<ProcId>,
    /// G4: the muzzle that spawned the job, set when a keeper takes over
    /// `pid` and `start`: the scope's name still carries it. Added field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub muzzle: Option<ProcId>,
    /// G4: the boot ([`crate::proc::boot_id`]) `job_procs`, `muzzle` and
    /// `unit` were recorded in. In another boot the same pid and start can
    /// be any process, so without a match they are no evidence. Added field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot: Option<String>,
    /// G4: the scope the job was started in, for every run that has one, so
    /// `muzzle drop --kill` can end the job through it. `scope` is set only
    /// for a container run, where it also keeps the claim held. Added field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    /// Capped to the budget at admission (D8).
    #[serde(flatten)]
    pub claim: Claim,
}

/// One process: a recycled pid has another `start`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcId {
    pub pid: u32,
    pub start: u64,
}

/// The `MUZZLE_HOLD` value a job under `ticket` inherits from `muzzle`
/// (D17).
pub fn hold_token(ticket: u64, muzzle: ProcId) -> String {
    format!("{ticket}:{}:{}", muzzle.pid, muzzle.start)
}

/// G1: one group member's CPU at a sample. `(pid, start)` identifies the
/// process across a pid recycle; `cpu_ns` is user plus system time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcCpu {
    pub pid: u32,
    pub start: u64,
    pub cpu_ns: u64,
}

/// D16a: how a waiter tells whether a container run's scope is populated.
/// `cgroup` is the scope's path as seen in `cgroup_ns`; a waiter in that
/// namespace reads its `cgroup.events`. A waiter in another cgroup
/// namespace but the same `pid_ns` (distrobox, toolbox) scans `/proc` for a
/// process in the scope. Any other waiter can't see it and keeps the claim.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ScopeProbe {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cgroup: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cgroup_ns: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid_ns: Option<u64>,
}

/// One `runs.jsonl` line (spec §Interface, `runs.jsonl`). Defined here so
/// `admit` can build the `killed: "holder"` record without I/O and `run`
/// can write it. Report can validate a record with borrowed strings when
/// it falls before the requested period.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunRecord<S = String> {
    pub v: u32,
    /// RFC 3339, UTC, whole seconds.
    pub end: S,
    pub rule: Option<S>,
    pub slots: u32,
    pub class: Class,
    pub cfg: Option<S>,
    pub agent: Option<S>,
    pub cwd: S,
    /// Added field (D27a); absent on older lines.
    #[serde(default)]
    pub repo: Option<S>,
    pub waited_s: f64,
    pub ran_s: f64,
    pub exit: Option<i32>,
    pub killed: Option<Killed>,
    pub cpu_s: Option<f64>,
    pub mem_peak_mb: Option<u64>,
    pub enforced: bool,
    pub nested: bool,
    pub kept: bool,
    pub budget: Option<u32>,
    /// Added field (D16a); absent on older lines.
    #[serde(default)]
    pub enforced_reason: Option<EnforcedReason>,
    /// P12: the 1-minute load average at admission; absent on older lines.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub load1: Option<f64>,
    /// P12: slots held by other tickets at admission; absent on older lines.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held: Option<u32>,
    /// L1 (0.3.1): processes seen in the job's group, sampled, so a lower
    /// bound; absent on older lines and null-free: omitted when unmeasured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub procs: Option<u64>,
}

/// D16a: why a run that had a scope was not enforced.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EnforcedReason {
    /// The job entered a container (`distrobox enter`, `podman exec`, …)
    /// and runs in the container's cgroup, out of reach of muzzle's scope.
    Container,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Killed {
    Timeout,
    Oom,
    Signal,
    Holder,
    /// G1: an orphaned claim's group showed no activity for `orphan_idle_s`.
    OrphanIdle,
    /// G1: an orphaned claim outlived `orphan_ttl`.
    OrphanTtl,
    /// G4: `muzzle drop` removed the claim.
    Dropped,
    /// G2: refused at once behind the caller's own orphaned claim.
    SelfOverlap,
}

impl State {
    /// Appends a waiter and returns its ticket.
    pub fn enqueue(
        &mut self,
        pid: u32,
        start: u64,
        pgid: Option<u32>,
        claim: Claim,
        now_ms: u64,
    ) -> u64 {
        let ticket = self.next_ticket;
        self.next_ticket += 1;
        self.waiters.push(Waiter {
            ticket,
            pid,
            start,
            pgid,
            enqueued_ms: now_ms,
            claim,
        });
        ticket
    }

    /// Drops the waiter or holder with this ticket (queue timeout, signal,
    /// release). Returns whether anything was removed.
    pub fn remove(&mut self, ticket: u64) -> bool {
        let before = self.waiters.len() + self.holders.len();
        self.waiters.retain(|w| w.ticket != ticket);
        self.holders.retain(|h| h.ticket != ticket);
        before != self.waiters.len() + self.holders.len()
    }

    pub fn holder_mut(&mut self, ticket: u64) -> Option<&mut Holder> {
        self.holders.iter_mut().find(|h| h.ticket == ticket)
    }

    pub fn held(&self) -> u32 {
        self.holders.iter().map(|h| h.claim.slots).sum()
    }

    /// D17a: the budget at enqueue. A config `slots =` replaces the stored
    /// values; otherwise stored values win over this process's own reading,
    /// so a container and its host agree on one budget.
    pub fn resolve_budget(&mut self, reading: Budget, config_slots: Option<u32>) -> Budget {
        let budget = match (config_slots, self.budget) {
            (Some(slots), _) => Budget {
                budget: slots,
                ..reading
            },
            (None, Some(stored)) => stored,
            (None, None) => reading,
        };
        self.budget = Some(budget);
        budget
    }

    /// D17a: the budget for everything after enqueue (polls, `--grace`
    /// promotion, `status`). The stored values win, even over a config
    /// `slots =`: this process read its config at startup, and a newer run
    /// may have replaced the values since. With nothing stored, as
    /// [`State::resolve_budget`].
    pub fn current_budget(&mut self, reading: Budget, config_slots: Option<u32>) -> Budget {
        match self.budget {
            Some(stored) => stored,
            None => self.resolve_budget(reading, config_slots),
        }
    }

    /// D17a: the stored budget as the next [`Store::update`] at `now_ms`
    /// sees it: `None` once the file is idle and old. `status` and `doctor`
    /// read through this too, so they report the budget the next run uses.
    pub fn live_budget(&self, now_ms: u64) -> Option<Budget> {
        let expired = self.waiters.is_empty()
            && self.holders.is_empty()
            && now_ms.saturating_sub(self.updated_ms) > BUDGET_TTL_MS;
        if expired { None } else { self.budget }
    }

    /// Whether a poll that turned `loaded` into `self` must save it: on any
    /// change but a `seen_ms` less than `seen_window_ms` ahead of the stored
    /// one. All else counts, new fields included, so a transition can't be
    /// skipped by leaving it off a list. A `seen_ms` going back (a stepped
    /// clock) is saved too, or it would stay in the future.
    fn needs_save(&self, loaded: &State, seen_window_ms: u64) -> bool {
        let mut new = self.clone();
        for (h, was) in new.holders.iter_mut().zip(&loaded.holders) {
            if let (Some(now), Some(then)) = (h.seen_ms, was.seen_ms)
                && now
                    .checked_sub(then)
                    .is_some_and(|behind| behind < seen_window_ms)
            {
                h.seen_ms = was.seen_ms;
            }
        }
        new != *loaded
    }
}

/// What [`Store::parse`] found in `state.json`.
enum Parsed {
    State(Box<State>),
    Corrupt(serde_json::Error),
}

impl Default for Parsed {
    fn default() -> Self {
        Parsed::State(Box::default())
    }
}

/// The state directory and its two files.
#[derive(Debug, Clone)]
pub struct Store {
    dir: PathBuf,
}

impl Store {
    /// `$XDG_STATE_HOME/muzzle`, defaulting to `~/.local/state/muzzle` on
    /// every platform (the spec names that path; `directories` has no state
    /// dir on macOS). Created if missing.
    pub fn open_default() -> anyhow::Result<Store> {
        let base = match std::env::var_os("XDG_STATE_HOME").map(PathBuf::from) {
            Some(dir) if dir.is_absolute() => dir,
            _ => directories::BaseDirs::new()
                .context("cannot find the home directory")?
                .home_dir()
                .join(".local/state"),
        };
        Store::open(base.join("muzzle"))
    }

    pub fn open(dir: impl Into<PathBuf>) -> anyhow::Result<Store> {
        let dir = dir.into();
        fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        Ok(Store { dir })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn state_path(&self) -> PathBuf {
        self.dir.join("state.json")
    }

    fn lock(&self) -> anyhow::Result<File> {
        let path = self.dir.join("state.lock");
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .with_context(|| format!("opening {}", path.display()))?;
        file.lock()
            .with_context(|| format!("locking {}", path.display()))?;
        Ok(file)
    }

    /// Reads the state under the lock. Writes nothing, but moves a corrupt
    /// file aside as every update does.
    pub fn read(&self) -> anyhow::Result<State> {
        let _lock = self.lock()?;
        self.load()
    }

    /// [`Store::read`] that leaves a corrupt file where it is and says so
    /// in the error: for `doctor`, which must not change what it checks.
    pub fn inspect(&self) -> anyhow::Result<State> {
        let _lock = self.lock()?;
        match self.parse()? {
            Parsed::State(state) => Ok(*state),
            Parsed::Corrupt(e) => bail!(
                "{} is corrupt ({e}); the next `muzzle run` moves it aside and starts from an empty queue",
                self.state_path().display()
            ),
        }
    }

    /// One locked read-modify-write. `f` runs with the lock held; when it
    /// fails nothing is written.
    pub fn update<T>(
        &self,
        now_ms: u64,
        f: impl FnOnce(&mut State) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        let _lock = self.lock()?;
        let mut state = self.load()?;
        state.budget = state.live_budget(now_ms);
        let out = f(&mut state)?;
        state.updated_ms = now_ms;
        self.save(&state)?;
        Ok(out)
    }

    /// [`Store::update`] for a pass that ends runs: `f` also returns their
    /// `runs.jsonl` lines, appended after the save and still under the lock
    /// (rotation relies on it). After, so a failed save writes no line and
    /// the next pass, finding the same holder, can't write it twice
    /// (f-dup-prune-line); a crash between the two loses the line instead,
    /// and the log is statistics, so at most once is the right side.
    /// An append failure only warns: it must neither wedge the queue (a
    /// pruning waiter's pass would roll back) nor replace a job's exit code
    /// (f-append-wedge), as with rotation (rv020r_rotation_failure_wedges).
    pub fn update_logged<T>(
        &self,
        now_ms: u64,
        f: impl FnOnce(&mut State) -> anyhow::Result<(T, Vec<RunRecord>)>,
    ) -> anyhow::Result<T> {
        let mut out = None;
        self.update_logged_if(now_ms, |s| {
            let (t, records) = f(s)?;
            out = Some(t);
            Ok(Some(records))
        })?;
        Ok(out.expect("f ran and returned Some"))
    }

    /// [`Store::update_logged`] for a queue poll, which mostly finds nothing
    /// to do: the file is written only if a run ended or
    /// [`State::needs_save`] says so. When every poll wrote, 50 waiters
    /// asked for 200 fsyncs a second under the one lock, more than the disk
    /// gives, and each lock wait took seconds. `cfg` is what the pass admits
    /// with: it bounds how stale a sighting may get
    /// ([`AdmitConfig::seen_window_ms`]).
    pub fn poll_logged<T>(
        &self,
        now_ms: u64,
        cfg: AdmitConfig,
        f: impl FnOnce(&mut State) -> anyhow::Result<(T, Vec<RunRecord>)>,
    ) -> anyhow::Result<T> {
        let mut out = None;
        self.poll_logged_if(now_ms, cfg, |s| {
            let (t, records) = f(s)?;
            out = Some(t);
            Ok(Some(records))
        })?;
        Ok(out.expect("f ran and returned Some"))
    }

    /// [`Store::poll_logged`] where `f` may return `None`, as in
    /// [`Store::update_logged_if`]. Returns whether the file was written.
    pub fn poll_logged_if(
        &self,
        now_ms: u64,
        cfg: AdmitConfig,
        f: impl FnOnce(&mut State) -> anyhow::Result<Option<Vec<RunRecord>>>,
    ) -> anyhow::Result<bool> {
        self.locked_logged(now_ms, Some(cfg), f)
    }

    /// [`Store::update_logged`] where `f` may return `None`: nothing is
    /// written, not even `updated_ms` (G1: a keeper whose ticket is gone
    /// must not touch `state.json`).
    pub fn update_logged_if(
        &self,
        now_ms: u64,
        f: impl FnOnce(&mut State) -> anyhow::Result<Option<Vec<RunRecord>>>,
    ) -> anyhow::Result<bool> {
        self.locked_logged(now_ms, None, f)
    }

    fn locked_logged(
        &self,
        now_ms: u64,
        poll: Option<AdmitConfig>,
        f: impl FnOnce(&mut State) -> anyhow::Result<Option<Vec<RunRecord>>>,
    ) -> anyhow::Result<bool> {
        let _lock = self.lock()?;
        let mut state = self.load()?;
        let loaded = poll.map(|cfg| (state.clone(), cfg.seen_window_ms()));
        state.budget = state.live_budget(now_ms);
        let Some(records) = f(&mut state)? else {
            return Ok(false);
        };
        if let Some((loaded, seen_window_ms)) = loaded
            && records.is_empty()
            && !state.needs_save(&loaded, seen_window_ms)
        {
            return Ok(false);
        }
        state.updated_ms = now_ms;
        self.save(&state)?;
        if let Err(e) = crate::runlog::append(&self.dir, &records, now_ms) {
            eprintln!("muzzle: {e:#}; the run line is lost, the queue goes on");
        }
        Ok(true)
    }

    /// The state, with a corrupt file moved aside.
    fn load(&self) -> anyhow::Result<State> {
        let e = match self.parse()? {
            Parsed::State(state) => return Ok(*state),
            Parsed::Corrupt(e) => e,
        };
        // A file nobody can parse would fail every update and wedge the
        // queue until a human deletes it. It can only come from a host
        // crash (or a hand edit), after which every pid in it is dead, so
        // start over and keep the bad file for inspection.
        let path = self.state_path();
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let aside = self.dir.join(format!("state.json.corrupt-{ts}"));
        fs::rename(&path, &aside).with_context(|| format!("moving aside {}", path.display()))?;
        eprintln!(
            "muzzle: warning: {} is unreadable ({e}); moved to {} and starting from an empty queue",
            path.display(),
            aside.display()
        );
        Ok(State::default())
    }

    /// Reads `state.json` and changes nothing. A missing or empty file is
    /// the default state; a newer schema is an error, not corruption.
    fn parse(&self) -> anyhow::Result<Parsed> {
        let path = self.state_path();
        // Bytes, not a String: a crash-torn file can hold invalid UTF-8,
        // which must take the corrupt branch below rather than fail every
        // update.
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Parsed::default()),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        if bytes.trim_ascii().is_empty() {
            return Ok(Parsed::default());
        }
        // Probe `v` before the full parse: a newer schema may have changed
        // shape so it fails to parse as ours, and it must be refused, not
        // treated as corrupt and overwritten, or its live holders' slots are
        // dropped and an older muzzle admits over budget (D17a: host and
        // container can run different versions on one state.json).
        #[derive(Deserialize)]
        struct Probe {
            v: u32,
        }
        let parsed = serde_json::from_slice::<Probe>(&bytes).and_then(|probe| {
            if probe.v > SCHEMA_VERSION {
                Ok(Err(probe.v))
            } else {
                serde_json::from_slice::<State>(&bytes).map(Ok)
            }
        });
        match parsed {
            Ok(Ok(state)) => Ok(Parsed::State(Box::new(state))),
            Ok(Err(v)) => bail!(
                "{} has schema v{v}, this muzzle reads up to v{SCHEMA_VERSION}",
                path.display()
            ),
            Err(e) => Ok(Parsed::Corrupt(e)),
        }
    }

    /// Temp file, fsync, rename, so a crashed writer or a host crash leaves
    /// the old file or the new one, not a zero-filled one. No directory
    /// fsync: losing the rename itself only loses the last write. If a file
    /// does come back unparseable, [`Store::load`] moves it aside. The
    /// 8-thread test at up to 400 waiters took 2.3 s with fsync and 1.1 s
    /// without, on btrfs.
    fn save(&self, state: &State) -> anyhow::Result<()> {
        let path = self.state_path();
        let tmp = self.dir.join("state.json.tmp");
        // One write: `to_writer` on a bare File is a syscall per token, which
        // cost 47 ms per update at 400 waiters on btrfs.
        let mut bytes = serde_json::to_vec(state)?;
        bytes.push(b'\n');
        let mut file = File::create(&tmp).with_context(|| format!("writing {}", tmp.display()))?;
        file.write_all(&bytes)?;
        file.sync_all()
            .with_context(|| format!("syncing {}", tmp.display()))?;
        fs::rename(&tmp, &path).with_context(|| format!("replacing {}", path.display()))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn claim(slots: u32) -> Claim {
        Claim {
            slots,
            class: Class::Normal,
            agent: Some("worker-7".into()),
            rule: Some("gate".into()),
            cwd: "/tmp".into(),
            repo: None,
            cfg: Some("a1b2c3".into()),
            pane: None,
        }
    }

    #[test]
    fn missing_file_is_default_and_update_persists() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("muzzle")).unwrap();
        assert_eq!(store.read().unwrap(), State::default());
        let ticket = store
            .update(1_000, |s| Ok(s.enqueue(10, 20, Some(10), claim(2), 1_000)))
            .unwrap();
        assert_eq!(ticket, 1);
        let state = store.read().unwrap();
        assert_eq!(state.next_ticket, 2);
        assert_eq!(state.waiters[0].claim, claim(2));
        assert_eq!(state.updated_ms, 1_000);
    }

    #[test]
    fn failed_update_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let err = store.update(1, |s| -> anyhow::Result<()> {
            s.next_ticket = 99;
            bail!("no")
        });
        assert!(err.is_err());
        assert_eq!(store.read().unwrap().next_ticket, 1);
    }

    fn record() -> RunRecord {
        serde_json::from_value(serde_json::json!({
            "v":1,"end":"2026-10-30T00:00:00Z","rule":null,"slots":1,"class":"high",
            "cfg":null,"agent":null,"cwd":"/","waited_s":0.0,"ran_s":0.0,"exit":0,
            "killed":"holder","cpu_s":null,"mem_peak_mb":null,"enforced":false,
            "nested":false,"kept":false,"budget":4
        }))
        .unwrap()
    }

    /// f-dup-prune-line: a pass whose save fails writes no run line, so the
    /// next pass, pruning the same holder again, writes the only one.
    #[test]
    fn a_failed_save_writes_no_run_line() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        fs::create_dir(dir.path().join("state.json.tmp")).unwrap();
        let r = store.update_logged(1, |_| Ok(((), vec![record()])));
        assert!(r.is_err());
        assert!(!dir.path().join("runs.jsonl").exists());
        fs::remove_dir(dir.path().join("state.json.tmp")).unwrap();
        store
            .update_logged(1, |_| Ok(((), vec![record()])))
            .unwrap();
        let log = fs::read_to_string(dir.path().join("runs.jsonl")).unwrap();
        assert_eq!(log.lines().count(), 1);
    }

    /// A store holding one admitted holder last seen at 10 s and one
    /// waiter, and that state as stored.
    fn polled() -> (tempfile::TempDir, Store, State) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .update(10_000, |s| {
                s.resolve_budget(READING, None);
                s.enqueue(1, 1, Some(1), claim(14), 10_000);
                *s = crate::admit::admit(std::mem::take(s), 10_000, &AllAlive).state;
                s.enqueue(2, 2, Some(2), claim(1), 10_000);
                Ok(())
            })
            .unwrap();
        let state = store.read().unwrap();
        assert_eq!((state.holders.len(), state.waiters.len()), (1, 1));
        (dir, store, state)
    }

    /// Every muzzle, group and scope lives.
    struct AllAlive;
    impl crate::admit::Liveness for AllAlive {
        fn alive(&self, _: u32, _: u64) -> bool {
            true
        }
        fn group_alive(&self, _: u32) -> bool {
            true
        }
        fn scope_alive(&self, _: &str, _: Option<&ScopeProbe>) -> bool {
            true
        }
    }

    /// One waiter's poll at `now`, all processes alive. Whether it wrote,
    /// as told by the return value and by the file itself.
    fn poll_at(store: &Store, now: u64) -> bool {
        poll_with(store, now, AdmitConfig::default(), &AllAlive).0
    }

    /// [`poll_at`] with these thresholds and processes, and its run lines.
    fn poll_with(
        store: &Store,
        now: u64,
        cfg: AdmitConfig,
        live: &impl crate::admit::Liveness,
    ) -> (bool, Vec<RunRecord>) {
        use std::os::unix::fs::MetadataExt;
        let stamp = || {
            let m = fs::metadata(store.state_path()).unwrap();
            (m.ino(), m.mtime(), m.mtime_nsec())
        };
        let (bytes, before) = (fs::read(store.state_path()).unwrap(), stamp());
        let mut records = Vec::new();
        let wrote = store
            .poll_logged_if(now, cfg, |s| {
                let out = crate::admit::admit_with(std::mem::take(s), now, live, cfg);
                *s = out.state;
                records = out.records.clone();
                Ok(Some(out.records))
            })
            .unwrap();
        assert_eq!(wrote, fs::read(store.state_path()).unwrap() != bytes);
        assert_eq!(wrote, stamp() != before);
        (wrote, records)
    }

    /// fix-queue-poll: polls that change nothing leave the file alone until
    /// `seen_ms` is a second old, whoever polls.
    #[test]
    fn an_unchanged_poll_writes_once_per_heartbeat_window() {
        let (_dir, store, _) = polled();
        let wrote: Vec<u64> = (10_000..=13_000)
            .step_by(50)
            .filter(|&now| poll_at(&store, now))
            .collect();
        assert_eq!(wrote, [11_000, 12_000, 13_000]);
        let s = store.read().unwrap();
        assert_eq!((s.holders[0].seen_ms, s.updated_ms), (Some(13_000), 13_000));
        // The clock steps back: stored at once, not once it catches up.
        assert!(poll_at(&store, 5_000));
        assert_eq!(store.read().unwrap().holders[0].seen_ms, Some(5_000));
        assert!(!poll_at(&store, 5_250));
    }

    /// The holder's muzzle (pid 1) is dead, its group and the waiter live.
    struct MuzzleDead;
    impl crate::admit::Liveness for MuzzleDead {
        fn alive(&self, pid: u32, _: u64) -> bool {
            pid != 1
        }
        fn group_alive(&self, _: u32) -> bool {
            true
        }
        fn scope_alive(&self, _: &str, _: Option<&ScopeProbe>) -> bool {
            true
        }
    }

    /// A dead muzzle's TTL runs from the stored sighting, so with a short
    /// TTL each healthy one is stored: a job seen healthy 250 ms ago must
    /// not be released as an orphan a second old.
    #[test]
    fn a_short_ttl_counts_from_the_last_healthy_poll() {
        let cfg = AdmitConfig {
            orphan_idle_s: 0,
            orphan_ttl: 1,
        };
        let (_dir, store, _) = polled();
        assert!(poll_with(&store, 10_750, cfg, &AllAlive).0);
        assert_eq!(store.read().unwrap().holders[0].seen_ms, Some(10_750));
        assert_eq!(poll_with(&store, 11_000, cfg, &MuzzleDead).1, []);
        let s = store.read().unwrap();
        assert_eq!(s.holders[0].orphan_since_ms, Some(10_750));
        assert_eq!(poll_with(&store, 11_749, cfg, &MuzzleDead).1, []);
        let (_, records) = poll_with(&store, 11_750, cfg, &MuzzleDead);
        assert_eq!(records[0].killed, Some(Killed::OrphanTtl));
    }

    /// One holder's fresh beat must not hide that another's is stale.
    #[test]
    fn each_holders_sighting_is_kept_fresh() {
        let (_dir, store, _) = polled();
        store
            .update(10_900, |s| {
                let mut h = s.holders[0].clone();
                h.ticket = 9;
                h.seen_ms = Some(10_900);
                s.holders.push(h);
                Ok(())
            })
            .unwrap();
        assert!(!poll_at(&store, 10_950));
        assert!(poll_at(&store, 11_000));
    }

    /// Every real transition is saved by the poll that makes it, however
    /// fresh the file is.
    #[test]
    fn a_poll_saves_every_transition_at_once() {
        type Change = fn(&mut State);
        let changes: [(&str, Change); 15] = [
            ("enqueue", |s| {
                s.enqueue(3, 3, None, claim(1), 10_100);
            }),
            ("a waiter reaped or gone", |s| s.waiters.clear()),
            ("release", |s| s.holders.clear()),
            ("admit", |s| {
                s.budget.as_mut().unwrap().budget = 15;
                *s = crate::admit::admit(std::mem::take(s), 10_100, &AllAlive).state;
                assert_eq!(s.holders.len(), 2);
            }),
            ("budget", |s| s.budget.as_mut().unwrap().budget = 3),
            ("admission stamp", |s| s.holders[0].admit_held = Some(0)),
            ("group", |s| s.holders[0].pgid = Some(7)),
            ("keeper", |s| s.holders[0].kept = true),
            ("orphaned", |s| s.holders[0].orphan_since_ms = Some(10_100)),
            ("active", |s| s.holders[0].orphan_active_ms = Some(10_100)),
            ("sampled", |s| s.holders[0].orphan_sample_ms = Some(10_100)),
            ("snapshot", |s| s.holders[0].orphan_procs = Some(vec![])),
            ("sighting dropped", |s| s.holders[0].seen_ms = None),
            ("holder swapped", |s| s.holders[0].ticket = 77),
            ("nothing but a stale sighting", |s| {
                s.holders[0].seen_ms = Some(11_000);
            }),
        ];
        for (what, change) in changes {
            let (_dir, store, before) = polled();
            let mut want = None;
            store
                .poll_logged(10_100, AdmitConfig::default(), |s| {
                    s.holders[0].seen_ms = Some(10_100);
                    change(s);
                    want = Some(s.clone());
                    Ok(((), vec![]))
                })
                .unwrap();
            let mut want = want.unwrap();
            want.updated_ms = 10_100;
            assert_ne!(want, before, "{what}");
            assert_eq!(store.read().unwrap(), want, "{what}");
        }
    }

    /// A run line is never appended without its pass being saved.
    #[test]
    fn a_poll_with_a_run_line_always_saves() {
        let (dir, store, _) = polled();
        store
            .poll_logged(10_100, AdmitConfig::default(), |_| Ok(((), vec![record()])))
            .unwrap();
        assert_eq!(store.read().unwrap().updated_ms, 10_100);
        let log = fs::read_to_string(dir.path().join("runs.jsonl")).unwrap();
        assert_eq!(log.lines().count(), 1);
    }

    /// f-append-wedge: an append that fails still saves the pass.
    #[test]
    fn a_failed_append_still_saves() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        fs::create_dir(dir.path().join("runs.jsonl")).unwrap();
        let t = store
            .update_logged(1, |s| {
                Ok((s.enqueue(1, 1, None, claim(1), 1), vec![record()]))
            })
            .unwrap();
        assert_eq!(store.read().unwrap().waiters[0].ticket, t);
    }

    #[test]
    fn newer_schema_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        fs::write(store.state_path(), r#"{"v":2,"next_ticket":1}"#).unwrap();
        let err = store.read().unwrap_err().to_string();
        assert!(err.contains("schema v2"), "{err}");
    }

    #[test]
    fn newer_schema_with_an_incompatible_shape_is_refused_and_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let newer = r#"{"v":2,"next_ticket":"t-9","holders":[{"ticket":"t-1"}]}"#;
        fs::write(store.state_path(), newer).unwrap();
        let err = store
            .update(1, |s| Ok(s.enqueue(1, 1, None, claim(1), 1)))
            .unwrap_err()
            .to_string();
        assert!(err.contains("schema v2"), "{err}");
        assert_eq!(fs::read_to_string(store.state_path()).unwrap(), newer);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2); // state.json + lock
    }

    /// Additive changes keep `state.json` at v1 in `~/.local/state/muzzle`
    /// (AGENTS.md, State directories): the bytes muzzle 0.2.4 writes, which
    /// have no `pane`, load here, and so does a file carrying fields a newer
    /// muzzle added. A new required field or `deny_unknown_fields` would
    /// break that, and with it the queue host and container share (D17a).
    /// Loading is all that is kept: a muzzle drops the fields it does not
    /// know when it rewrites the file, as 0.2.4 drops `pane`, so a reader
    /// must take an added field as possibly absent.
    #[test]
    fn older_and_newer_v1_files_load_in_place() {
        let released = r#"{"v":1,"next_ticket":3,"budget":null,"waiters":[{"ticket":2,"pid":11,"start":5,"pgid":null,"enqueued_ms":900,"slots":1,"class":"normal","agent":null,"rule":"gate","cwd":"/w","repo":null,"cfg":null}],"holders":[{"ticket":1,"pid":10,"start":4,"pgid":10,"run_start_ms":800,"waited_s":0.5,"enforced":false,"kept":false,"slots":2,"class":"high","agent":"worker-7","rule":null,"cwd":"/w","repo":"/r","cfg":"a1b2c3"}],"updated_ms":900}"#;
        let added = r#"{"v":1,"next_ticket":3,"budget":null,"later":{"x":1},"waiters":[{"ticket":2,"pid":11,"start":5,"pgid":null,"enqueued_ms":900,"slots":1,"class":"normal","agent":null,"rule":"gate","cwd":"/w","repo":null,"cfg":null,"pane":"%3","later":true}],"holders":[{"ticket":1,"pid":10,"start":4,"pgid":10,"run_start_ms":800,"waited_s":0.5,"enforced":false,"kept":false,"slots":2,"class":"high","agent":"worker-7","rule":null,"cwd":"/w","repo":"/r","cfg":"a1b2c3","later":[1]}],"updated_ms":900}"#;
        // 0.2.4 differs from this muzzle only by `pane`, skipped when None,
        // so this muzzle writes the released bytes back unchanged.
        let parsed: State = serde_json::from_str(released).unwrap();
        assert_eq!(serde_json::to_string(&parsed).unwrap(), released);
        for (text, pane) in [(released, None), (added, Some("%3"))] {
            let dir = tempfile::tempdir().unwrap();
            let store = Store::open(dir.path()).unwrap();
            fs::write(store.state_path(), text).unwrap();
            let ticket = store
                .update(1_000, |s| Ok(s.enqueue(12, 6, None, claim(1), 1_000)))
                .unwrap();
            assert_eq!(ticket, 3, "{text}");
            let state = store.read().unwrap();
            assert_eq!(state.v, SCHEMA_VERSION);
            assert_eq!(state.holders[0].claim.repo.as_deref(), Some("/r"));
            assert_eq!(state.holders[0].claim.pane, None);
            assert_eq!(state.waiters[0].claim.pane.as_deref(), pane);
            assert_eq!(state.waiters.len(), 2);
            // Loaded, not moved aside as corrupt: state.json and the lock.
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2, "{text}");
            // The rewrite kept what this muzzle knows and dropped the rest.
            let written = fs::read_to_string(store.state_path()).unwrap();
            assert!(!written.contains("later"), "{written}");
        }
    }

    #[test]
    fn corrupt_file_is_moved_aside_and_the_queue_starts_over() {
        let zeros = [0u8; 64];
        let not_utf8 = [0xffu8, 0xfe, 0x00, 0x80, 0xc3];
        for bad in [&zeros[..], br#"{"v":1,"next_tic"#, &not_utf8[..]] {
            let dir = tempfile::tempdir().unwrap();
            let store = Store::open(dir.path()).unwrap();
            fs::write(store.state_path(), bad).unwrap();
            let ticket = store
                .update(1, |s| Ok(s.enqueue(1, 1, None, claim(1), 1)))
                .unwrap();
            assert_eq!(ticket, 1);
            assert_eq!(store.read().unwrap().waiters.len(), 1);
            let aside: Vec<_> = fs::read_dir(dir.path())
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .filter(|n| n.starts_with("state.json.corrupt-"))
                .collect();
            assert_eq!(aside.len(), 1, "{aside:?}");
            assert_eq!(fs::read(dir.path().join(&aside[0])).unwrap(), bad);
        }
    }

    #[test]
    fn concurrent_updates_lose_nothing() {
        const THREADS: u64 = 8;
        const EACH: u64 = 50;
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        std::thread::scope(|scope| {
            for t in 0..THREADS {
                let store = store.clone();
                scope.spawn(move || {
                    for i in 0..EACH {
                        store
                            .update(t * 1000 + i, |s| {
                                s.enqueue(t as u32, i, None, claim(1), 0);
                                Ok(())
                            })
                            .unwrap();
                    }
                });
            }
        });
        let state = store.read().unwrap();
        assert_eq!(state.next_ticket, THREADS * EACH + 1);
        let mut tickets: Vec<u64> = state.waiters.iter().map(|w| w.ticket).collect();
        tickets.sort();
        assert_eq!(tickets, (1..=THREADS * EACH).collect::<Vec<_>>());
    }

    const READING: Budget = Budget {
        budget: 14,
        cores: 16,
        ram_per_slot: 2 << 30,
    };

    #[test]
    fn first_run_stores_budget_and_later_runs_use_it() {
        let mut state = State::default();
        assert_eq!(state.resolve_budget(READING, None), READING);
        let container = Budget {
            budget: 6,
            cores: 8,
            ram_per_slot: 1 << 30,
        };
        assert_eq!(state.resolve_budget(container, None), READING);
    }

    #[test]
    fn config_slots_replace_stored_budget() {
        let mut state = State::default();
        state.resolve_budget(READING, None);
        let got = state.resolve_budget(READING, Some(12));
        assert_eq!(got.budget, 12);
        assert_eq!(state.budget, Some(got));
    }

    #[test]
    fn current_budget_keeps_the_stored_budget_over_config_slots() {
        let mut state = State::default();
        let stored = state.resolve_budget(READING, Some(12));
        let other = Budget {
            budget: 1,
            cores: 2,
            ram_per_slot: 1,
        };
        // An older process, lower or higher `slots =` and a different host reading.
        for slots in [Some(4), Some(20), None] {
            assert_eq!(state.current_budget(other, slots), stored);
            assert_eq!(state.budget, Some(stored));
        }
    }

    #[test]
    fn current_budget_resolves_when_nothing_is_stored() {
        for slots in [Some(12), None] {
            let (mut current, mut resolved) = (State::default(), State::default());
            assert_eq!(
                current.current_budget(READING, slots),
                resolved.resolve_budget(READING, slots)
            );
            assert_eq!(current.budget, resolved.budget);
        }
    }

    #[test]
    fn stored_budget_expires_when_idle_and_old() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .update(0, |s| {
                s.resolve_budget(READING, None);
                Ok(())
            })
            .unwrap();
        // Within the hour: kept.
        let kept = store.update(BUDGET_TTL_MS, |s| Ok(s.budget)).unwrap();
        assert_eq!(kept, Some(READING));
        // A waiter keeps it alive past the hour.
        store
            .update(BUDGET_TTL_MS, |s| Ok(s.enqueue(1, 1, None, claim(1), 0)))
            .unwrap();
        let busy = store.update(3 * BUDGET_TTL_MS, |s| Ok(s.budget)).unwrap();
        assert_eq!(busy, Some(READING));
        // Idle and over an hour since the last write: cleared.
        store
            .update(3 * BUDGET_TTL_MS, |s| Ok(s.remove(1)))
            .unwrap();
        let gone = store.update(5 * BUDGET_TTL_MS, |s| Ok(s.budget)).unwrap();
        assert_eq!(gone, None);
    }

    #[test]
    fn live_budget_is_the_expiry_rule() {
        let mut s = State {
            budget: Some(READING),
            updated_ms: 1_000,
            ..State::default()
        };
        assert_eq!(s.live_budget(1_000 + BUDGET_TTL_MS), Some(READING));
        assert_eq!(s.live_budget(1_001 + BUDGET_TTL_MS), None);
        s.enqueue(1, 1, None, claim(1), 0);
        assert_eq!(s.live_budget(10 * BUDGET_TTL_MS), Some(READING));
    }

    #[test]
    fn run_record_serialises_to_spec_shape() {
        let record = RunRecord {
            v: 1,
            end: "2026-11-03T10:12:44Z".into(),
            rule: Some("gate".into()),
            slots: 6,
            class: Class::Normal,
            cfg: Some("a1b2c3".into()),
            agent: None,
            cwd: "/x".into(),
            repo: None,
            waited_s: 1.5,
            ran_s: 2.0,
            exit: None,
            killed: Some(Killed::Holder),
            cpu_s: None,
            mem_peak_mb: None,
            enforced: false,
            nested: false,
            kept: false,
            budget: Some(14),
            enforced_reason: None,
            load1: None,
            held: None,
            procs: None,
        };
        let json = serde_json::to_value(&record).unwrap();
        assert_eq!(json["killed"], "holder");
        assert_eq!(json["class"], "normal");
        assert!(json["cpu_s"].is_null());
        // P12: absent fields stay off the line, so it is the 0.1 shape.
        assert!(json.get("load1").is_none() && json.get("held").is_none());
        let back: RunRecord = serde_json::from_value(json).unwrap();
        assert_eq!(back, record);
    }

    #[test]
    fn run_record_round_trips_load1_and_held() {
        let line = r#"{"v":1,"end":"2026-11-03T10:12:44Z","rule":"gate","slots":6,
            "class":"normal","cfg":null,"agent":null,"cwd":"/x","waited_s":0.0,"ran_s":1.0,
            "exit":0,"killed":null,"cpu_s":null,"mem_peak_mb":null,"enforced":true,
            "nested":false,"kept":false,"budget":14,"load1":7.25,"held":4}"#;
        let r: RunRecord = serde_json::from_str(line).unwrap();
        assert_eq!((r.load1, r.held), (Some(7.25), Some(4)));
        let json = serde_json::to_value(&r).unwrap();
        assert_eq!(
            (json["load1"].as_f64(), json["held"].as_u64()),
            (Some(7.25), Some(4))
        );
        assert_eq!(serde_json::from_value::<RunRecord>(json).unwrap(), r);
    }

    #[test]
    fn killed_variants_serialise_kebab_case() {
        for (k, text) in [
            (Killed::Holder, "holder"),
            (Killed::OrphanIdle, "orphan-idle"),
            (Killed::OrphanTtl, "orphan-ttl"),
            (Killed::Dropped, "dropped"),
            (Killed::SelfOverlap, "self-overlap"),
        ] {
            let v = serde_json::to_value(k).unwrap();
            assert_eq!(v, text);
            assert_eq!(serde_json::from_value::<Killed>(v).unwrap(), k);
        }
    }

    #[test]
    fn orphan_fields_are_additive_in_a_holder() {
        let h = State::default();
        let mut s = h;
        s.holders.push(Holder {
            ticket: 1,
            pid: 2,
            start: 3,
            pgid: None,
            run_start_ms: 0,
            waited_s: 0.0,
            enforced: false,
            kept: false,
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
                slots: 1,
                class: Class::Normal,
                agent: None,
                rule: None,
                cwd: "/".into(),
                repo: None,
                cfg: None,
                pane: None,
            },
        });
        let text = serde_json::to_string(&s).unwrap();
        assert!(!text.contains("orphan"), "{text}");
        // A state written before the fields loads with them absent.
        let back: State = serde_json::from_str(&text).unwrap();
        assert_eq!(back.holders[0].orphan_procs, None);
        s.holders[0].orphan_procs = Some(vec![ProcCpu {
            pid: 9,
            start: 8,
            cpu_ns: 7,
        }]);
        s.holders[0].orphan_since_ms = Some(5);
        let back: State = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(back.holders[0], s.holders[0]);
    }

    #[test]
    fn grace_is_additive_in_a_holder() {
        let mut s = State::default();
        s.holders.push(Holder {
            ticket: 1,
            pid: 2,
            start: 3,
            pgid: None,
            run_start_ms: 0,
            waited_s: 0.0,
            enforced: false,
            kept: false,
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
            claim: claim(1),
        });
        // Omitted when false, so an older muzzle's file is unchanged.
        let text = serde_json::to_string(&s).unwrap();
        assert!(!text.contains("grace"), "{text}");
        let back: State = serde_json::from_str(&text).unwrap();
        assert!(!back.holders[0].grace);
        s.holders[0].grace = true;
        let text = serde_json::to_string(&s).unwrap();
        assert!(text.contains("\"grace\":true"), "{text}");
        let back: State = serde_json::from_str(&text).unwrap();
        assert!(back.holders[0].grace);
    }
}
