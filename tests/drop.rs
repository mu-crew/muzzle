//! `muzzle drop` as a process (G4). Each test gets a private `HOME`,
//! `XDG_STATE_HOME` and `XDG_CONFIG_HOME`; holders are seeded into the
//! state file directly.

use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use muzzle::admit::Class;
use muzzle::proc;
use muzzle::state::{Claim, Holder, ProcId, Store};

struct Env {
    dir: tempfile::TempDir,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

fn holder(ticket: u64, agent: &str, pid: u32, start: u64, pgid: Option<u32>, kept: bool) -> Holder {
    Holder {
        ticket,
        pid,
        start,
        pgid,
        run_start_ms: now_ms() - 5000,
        waited_s: 0.0,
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
        boot: proc::boot_id(),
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

/// A holder whose muzzle is long gone.
fn dead(ticket: u64, agent: &str, pgid: Option<u32>) -> Holder {
    holder(ticket, agent, 4_000_000, 1, pgid, false)
}

/// A holder whose muzzle is the live leader of group `pgid` (a child we
/// spawned): recorded in this boot, the evidence `--kill` needs. Live, so
/// `--force`.
fn led(ticket: u64, pgid: i32) -> Holder {
    let start = proc::start_time(pgid).unwrap();
    holder(ticket, "a", pgid as u32, start, Some(pgid as u32), false)
}

impl Env {
    fn new() -> Env {
        let env = Env {
            dir: tempfile::tempdir().unwrap(),
        };
        for d in ["home", "state", "config/muzzle", "cwd"] {
            std::fs::create_dir_all(env.path(d)).unwrap();
        }
        env
    }

    fn path(&self, p: &str) -> PathBuf {
        self.dir.path().join(p)
    }

    fn store(&self) -> Store {
        Store::open(self.path("state/muzzle")).unwrap()
    }

    fn seed(&self, holders: Vec<Holder>) {
        self.store()
            .update(now_ms(), |s| {
                s.holders = holders;
                Ok(())
            })
            .unwrap();
    }

    fn tickets(&self) -> Vec<u64> {
        let s = self.store().read().unwrap();
        s.holders.iter().map(|h| h.ticket).collect()
    }

    fn drop(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_muzzle"))
            .arg("drop")
            .args(args)
            .current_dir(self.path("cwd"))
            .env("HOME", self.path("home"))
            .env("XDG_STATE_HOME", self.path("state"))
            .env("XDG_CONFIG_HOME", self.path("config"))
            .env_remove("MUZZLE_HOLD")
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }

    fn runs(&self) -> Vec<serde_json::Value> {
        std::fs::read_to_string(self.path("state/muzzle/runs.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }
}

/// A job leading its own group: a shell and two sleeps.
fn group() -> Child {
    Command::new("sh")
        .args(["-c", "sleep 60 & sleep 60 & wait"])
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}

fn wait_members(pgid: i32, n: usize) {
    let t = Instant::now();
    while proc::group_members(pgid).unwrap().len() < n {
        assert!(t.elapsed() < Duration::from_secs(5), "group never filled");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn code(o: &Output) -> i32 {
    o.status.code().unwrap()
}

#[test]
fn no_selector_is_usage() {
    let env = Env::new();
    let o = env.drop(&[]);
    assert_eq!(code(&o), 2, "{o:?}");
}

#[test]
fn dead_drops_orphans_and_keeps_live() {
    let env = Env::new();
    let me = std::process::id();
    let start = proc::start_time(me as i32).unwrap();
    env.seed(vec![
        holder(1, "a", me, start, None, false), // live
        dead(2, "a", None),
        holder(3, "b", me, start, None, true), // kept
    ]);
    let o = env.drop(&["--dead"]);
    assert_eq!(code(&o), 0, "{o:?}");
    assert_eq!(env.tickets(), [1]);
    let runs = env.runs();
    assert_eq!(runs.len(), 2);
    assert!(runs.iter().all(|r| r["killed"] == "dropped"));
}

#[test]
fn dead_with_nothing_exits_zero() {
    let env = Env::new();
    let o = env.drop(&["--dead"]);
    assert_eq!(code(&o), 0, "{o:?}");
    assert!(String::from_utf8_lossy(&o.stdout).contains("nothing to drop"));
    assert!(env.runs().is_empty());
}

#[test]
fn agent_drops_only_that_agents_orphans() {
    let env = Env::new();
    env.seed(vec![dead(1, "a", None), dead(2, "b", None)]);
    let o = env.drop(&["--agent", "a"]);
    assert_eq!(code(&o), 0, "{o:?}");
    assert_eq!(env.tickets(), [2]);
}

#[test]
fn live_needs_force() {
    let env = Env::new();
    let me = std::process::id();
    let start = proc::start_time(me as i32).unwrap();
    env.seed(vec![holder(1, "a", me, start, None, false)]);
    let o = env.drop(&["1"]);
    assert_eq!(code(&o), 2, "{o:?}");
    assert!(String::from_utf8_lossy(&o.stderr).contains("--force"));
    assert_eq!(env.tickets(), [1]);
    assert!(env.runs().is_empty());
    let o = env.drop(&["--force", "1"]);
    assert_eq!(code(&o), 0, "{o:?}");
    assert!(env.tickets().is_empty());
    assert_eq!(env.runs()[0]["killed"], "dropped");
}

#[test]
fn kill_refuses_before_spawn() {
    let env = Env::new();
    env.seed(vec![dead(1, "a", None)]);
    let o = env.drop(&["--kill", "1"]);
    assert_eq!(code(&o), 2, "{o:?}");
    assert_eq!(env.tickets(), [1]);
}

#[test]
fn kill_terminates_the_group_and_logs() {
    let env = Env::new();
    let mut child = group();
    let pgid = child.id() as i32;
    wait_members(pgid, 3);
    env.seed(vec![led(7, pgid)]);
    let t = Instant::now();
    let o = env.drop(&["--kill", "--force", "7"]);
    assert_eq!(code(&o), 0, "{o:?}");
    assert!(t.elapsed() < Duration::from_secs(5), "SIGTERM was enough");
    let _ = child.wait();
    assert!(proc::group_members(pgid).unwrap().is_empty());
    assert!(env.tickets().is_empty());
    assert_eq!(env.runs()[0]["killed"], "dropped");
}

#[test]
fn kill_never_signals_own_group() {
    // A holder whose pgid is our own group: nothing may be signalled.
    let env = Env::new();
    // SAFETY: getpgrp has no preconditions.
    let own = unsafe { libc::getpgrp() } as u32;
    env.seed(vec![dead(1, "a", Some(own))]);
    let o = env.drop(&["--kill", "1"]);
    assert_eq!(code(&o), 0, "{o:?}");
    assert!(env.tickets().is_empty());
}

#[test]
fn kill_refuses_a_reused_pgid() {
    // The claim's leader pid/pgid now belong to an unrelated process: same
    // numbers, different start stamp. Nothing may be signalled.
    let env = Env::new();
    let mut child = group();
    let pgid = child.id();
    wait_members(pgid as i32, 3);
    let start = proc::start_time(pgid as i32).unwrap();
    env.seed(vec![holder(7, "a", pgid, start + 1, Some(pgid), false)]);
    let o = env.drop(&["--kill", "7"]);
    assert_ne!(code(&o), 0, "{o:?}");
    assert!(
        String::from_utf8_lossy(&o.stderr).contains("reused"),
        "{o:?}"
    );
    assert_eq!(proc::group_members(pgid as i32).unwrap().len(), 3);
    assert_eq!(env.tickets(), [7]);
    assert!(env.runs().is_empty());
    // With no evidence at all (dead muzzle) it refuses too.
    env.seed(vec![dead(8, "a", Some(pgid))]);
    let o = env.drop(&["--kill", "8"]);
    assert_ne!(code(&o), 0, "{o:?}");
    assert_eq!(proc::group_members(pgid as i32).unwrap().len(), 3);
    // The recorded leader is attribution enough.
    env.seed(vec![holder(9, "a", pgid, start, Some(pgid), false)]);
    let o = env.drop(&["--kill", "--force", "9"]);
    assert_eq!(code(&o), 0, "{o:?}");
    let _ = child.wait();
    assert!(proc::group_members(pgid as i32).unwrap().is_empty());
}

/// A job that, on SIGTERM, touches `marker` and takes `secs` to exit. Returns
/// once its trap is installed (`<marker>.ready`), so no TERM can precede it.
fn slow_group(marker: &std::path::Path, secs: u32) -> Child {
    let ready = marker.with_extension("ready");
    let script = format!(
        "trap 'touch {}; sleep {secs}; exit 0' TERM; touch {}; while :; do sleep 1; done",
        marker.display(),
        ready.display()
    );
    let child = slow_spawn(&script);
    wait_for(&ready);
    child
}

fn slow_spawn(script: &str) -> Child {
    Command::new("sh")
        .args(["-c", script])
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}

fn wait_for(p: &std::path::Path) {
    let t = Instant::now();
    while !p.exists() {
        assert!(t.elapsed() < Duration::from_secs(10), "never saw {p:?}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn spawn_drop(env: &Env, args: &[&str]) -> Child {
    Command::new(env!("CARGO_BIN_EXE_muzzle"))
        .arg("drop")
        .args(args)
        .current_dir(env.path("cwd"))
        .env("HOME", env.path("home"))
        .env("XDG_STATE_HOME", env.path("state"))
        .env("XDG_CONFIG_HOME", env.path("config"))
        .env_remove("MUZZLE_HOLD")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}

#[test]
fn kill_holds_the_claim_through_grace() {
    let env = Env::new();
    let marker = env.path("termed");
    let mut child = slow_group(&marker, 1);
    let pgid = child.id() as i32;
    wait_members(pgid, 2);
    env.seed(vec![led(7, pgid)]);
    let mut d = spawn_drop(&env, &["--kill", "--force", "7"]);
    wait_for(&marker);
    // SIGTERM delivered, job still shutting down: slots still held.
    assert_eq!(env.tickets(), [7]);
    assert!(env.runs().is_empty());
    assert!(d.try_wait().unwrap().is_none());
    assert!(d.wait().unwrap().success());
    let _ = child.wait();
    assert!(env.tickets().is_empty());
    assert_eq!(env.runs().len(), 1);
    assert_eq!(env.runs()[0]["killed"], "dropped");
}

#[test]
fn kill_does_not_double_log_a_self_release() {
    let env = Env::new();
    let marker = env.path("termed");
    let mut child = slow_group(&marker, 1);
    let pgid = child.id() as i32;
    wait_members(pgid, 2);
    env.seed(vec![led(7, pgid)]);
    let mut d = spawn_drop(&env, &["--kill", "--force", "7"]);
    wait_for(&marker);
    // The runner releases itself during the grace.
    env.store()
        .update(now_ms(), |s| {
            s.holders.clear();
            Ok(())
        })
        .unwrap();
    assert!(d.wait().unwrap().success());
    let _ = child.wait();
    assert!(env.runs().is_empty(), "{:?}", env.runs());
}

#[test]
fn kill_refuses_scope_only_when_it_cannot_stop_it() {
    let env = Env::new();
    let mut h = dead(1, "a", None);
    h.scope = Some("muzzle-nonexistent-test.scope".into());
    env.seed(vec![h]);
    let o = env.drop(&["--kill", "1"]);
    // No systemd user manager here, or no such unit: either way not stopped.
    assert_ne!(code(&o), 0, "{o:?}");
    assert_eq!(env.tickets(), [1]);
    assert!(env.runs().is_empty());
    // Without --kill the claim alone may go.
    let o = env.drop(&["1"]);
    assert_eq!(code(&o), 0, "{o:?}");
    assert!(env.tickets().is_empty());
}

#[test]
fn usage_errors_do_not_touch_state() {
    let env = Env::new();
    std::fs::create_dir_all(env.path("state/muzzle")).unwrap();
    let state = env.path("state/muzzle/state.json");
    std::fs::write(&state, r#"{"v":999}"#).unwrap();
    for args in [&[][..], &["--kill"], &["--force"]] {
        let o = env.drop(args);
        assert_eq!(code(&o), 2, "{args:?}: {o:?}");
    }
    assert_eq!(std::fs::read_to_string(&state).unwrap(), r#"{"v":999}"#);
}

#[test]
fn kill_ignores_orphan_samples_after_pgid_reuse() {
    // A stale non-leader holder whose pgid now names an unrelated group, and
    // whose G1 sample was taken from that group: the sample is not proof.
    let env = Env::new();
    let mut child = group();
    let pgid = child.id() as i32;
    wait_members(pgid, 3);
    let mut h = dead(7, "a", Some(pgid as u32));
    h.orphan_procs = Some(
        proc::group_members(pgid)
            .unwrap()
            .into_iter()
            .map(|p| muzzle::state::ProcCpu {
                pid: p as u32,
                start: proc::start_time(p).unwrap(),
                cpu_ns: 0,
            })
            .collect(),
    );
    env.seed(vec![h]);
    let o = env.drop(&["--kill", "7"]);
    assert_ne!(code(&o), 0, "{o:?}");
    assert_eq!(proc::group_members(pgid).unwrap().len(), 3);
    assert_eq!(env.tickets(), [7]);
    assert!(env.runs().is_empty());
    // SAFETY: killing our own spawned child's group.
    unsafe { libc::kill(-pgid, libc::SIGKILL) };
    let _ = child.wait();
}

/// Which of the processes behind a claim are still there when drop runs.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Orphan {
    /// The top command ended; a keeper holds the claim (D16).
    Kept,
    /// As `Kept`, and the keeper was killed too.
    DeadKeeper,
    /// muzzle was SIGKILLed and its job runs on.
    DeadMuzzle,
}

/// A real `muzzle run` of `job`, orphaned as `how`. Returns its holder.
fn orphaned(env: &Env, how: Orphan, leader: bool, flags: &[&str], job: &[&str]) -> Holder {
    let mut c = Command::new(env!("CARGO_BIN_EXE_muzzle"));
    c.arg("run")
        .args(flags)
        .arg("--")
        .args(job)
        .current_dir(env.path("cwd"))
        .env("HOME", env.path("home"))
        .env("XDG_STATE_HOME", env.path("state"))
        .env("XDG_CONFIG_HOME", env.path("config"))
        .env(
            "MUZZLE_UNIT_PREFIX",
            format!("muzzle-d{}", std::process::id()),
        )
        .env_remove("MUZZLE_HOLD")
        .env_remove("MUZZLE_CLASS")
        .env_remove("MUZZLE_QUEUE_TIMEOUT")
        .env_remove("MU_AGENT_NAME")
        .env_remove("TMUX_PANE")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if leader {
        c.process_group(0);
    }
    let mut muzzle = c.spawn().unwrap();
    let kill = |pid: u32| {
        // SAFETY: a pid this test started, still unreaped or checked live.
        unsafe { libc::kill(pid as i32, libc::SIGKILL) };
    };
    let held = || self::held(env).filter(|h| h.pgid.is_some());
    if how == Orphan::DeadMuzzle {
        let t = Instant::now();
        // The job itself is up, not just the group it shares with muzzle.
        while !held().is_some_and(|h| {
            proc::group_members(h.pgid.unwrap() as i32)
                .unwrap()
                .iter()
                .any(|&p| p as u32 != muzzle.id())
        }) {
            assert!(t.elapsed() < Duration::from_secs(10), "never spawned");
            std::thread::sleep(Duration::from_millis(20));
        }
        kill(muzzle.id());
    }
    let _ = muzzle.wait().unwrap();
    let h = held().expect("the claim outlives muzzle");
    assert_eq!(h.kept, how != Orphan::DeadMuzzle);
    if how == Orphan::DeadKeeper {
        kill(h.pid);
        let t = Instant::now();
        while proc::is_alive(h.pid as i32, h.start) {
            assert!(t.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    h
}

fn held(env: &Env) -> Option<Holder> {
    env.store().read().unwrap().holders.first().cloned()
}

/// Makes the claim look as a muzzle before these fields wrote it.
fn as_v1(env: &Env) {
    env.store()
        .update(now_ms(), |s| {
            s.holders[0].job_procs.clear();
            s.holders[0].muzzle = None;
            s.holders[0].boot = None;
            s.holders[0].unit = None;
            Ok(())
        })
        .unwrap();
}

/// `drop --kill` ends the claim's group and settles the claim: one run line,
/// drop's, or the keeper's when it saw the group empty first.
fn assert_kills(env: &Env, h: &Holder, what: &str) {
    let pgid = h.pgid.unwrap() as i32;
    let o = env.drop(&["--kill", &h.ticket.to_string()]);
    let left = proc::group_members(pgid).unwrap();
    for &p in &left {
        // SAFETY: a member of the group this test started.
        unsafe { libc::kill(p, libc::SIGKILL) };
    }
    assert_eq!(code(&o), 0, "{what}: {o:?}");
    assert!(left.is_empty(), "{what}: {left:?} survived");
    assert!(env.tickets().is_empty(), "{what}");
    assert_eq!(env.runs().len(), 1, "{what}: {:?}", env.runs());
}

const BACKGROUNDS: [&str; 3] = ["sh", "-c", "sleep 60 & exit 0"];

/// muzzle-src-core-001: every ordinary orphan was refused, since its
/// holder's pid is the keeper or a dead muzzle.
#[test]
fn kill_ends_an_orphaned_job() {
    for how in [Orphan::Kept, Orphan::DeadKeeper, Orphan::DeadMuzzle] {
        for leader in [true, false] {
            let env = Env::new();
            let job: &[&str] = match how {
                Orphan::DeadMuzzle => &["sleep", "60"],
                _ => &BACKGROUNDS,
            };
            let h = orphaned(&env, how, leader, &[], job);
            assert_kills(&env, &h, &format!("{how:?}, leader {leader}"));
        }
    }
}

/// A `--grace` claim is made after the spawn and has no `MUZZLE_HOLD`.
#[test]
fn kill_ends_an_orphaned_grace_job() {
    let env = Env::new();
    let flags = ["--grace", "0.1", "--grace-cpu", "0"];
    let h = orphaned(&env, Orphan::DeadMuzzle, false, &flags, &["sleep", "60"]);
    assert!(h.grace);
    assert_kills(&env, &h, "grace");
}

fn sigkill_group(pgid: i32) {
    // SAFETY: a group the calling test started and has not reaped.
    unsafe { libc::kill(-pgid, libc::SIGKILL) };
}

/// `drop --kill TICKET` exits 125 and leaves the group's `n` processes and
/// the claim as they were.
fn assert_refuses(env: &Env, ticket: u64, pgid: i32, n: usize, what: &str) {
    let o = env.drop(&["--kill", "--force", &ticket.to_string()]);
    let left = proc::group_members(pgid).unwrap().len();
    if code(&o) != 125 || left != n {
        sigkill_group(pgid);
    }
    assert_eq!(code(&o), 125, "{what}: {o:?}");
    assert_eq!(left, n, "{what}");
    assert_eq!(env.tickets(), [ticket], "{what}");
    assert!(env.runs().is_empty(), "{what}");
}

/// A holder an older muzzle wrote records nothing that proves the group: a
/// live keeper's age and the job's `MUZZLE_HOLD` don't, so it is refused.
#[test]
fn kill_refuses_an_orphan_an_older_muzzle_left() {
    // Not `sleep`: macOS hides the environment of Apple's binaries.
    let burn = [
        env!("CARGO_BIN_EXE_muzzle"),
        "bench",
        "burn",
        "--threads",
        "1",
        "--cpu-s",
        "60",
    ];
    for (how, job) in [
        (Orphan::Kept, &BACKGROUNDS[..]),
        (Orphan::DeadMuzzle, &burn),
    ] {
        let env = Env::new();
        let h = orphaned(&env, how, false, &[], job);
        as_v1(&env);
        let pgid = h.pgid.unwrap() as i32;
        assert_refuses(&env, h.ticket, pgid, 1, &format!("{how:?}"));
        // Without --kill the claim can still go.
        assert_eq!(code(&env.drop(&[&h.ticket.to_string()])), 0);
        assert!(env.tickets().is_empty());
        sigkill_group(pgid);
    }
}

/// A group that took over the pgid under a live keeper is refused whatever
/// its members' age: older than the keeper, of the same tick, or younger.
/// So is one whose environment claims the ticket.
#[test]
fn kill_refuses_a_group_with_only_age_or_environment_to_show() {
    let env = Env::new();
    let mut other = Command::new(env!("CARGO_BIN_EXE_muzzle"))
        .args(["bench", "burn", "--threads", "1", "--cpu-s", "60"])
        .env("MUZZLE_HOLD", "8:4000000:1")
        .process_group(0)
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    let pgid = other.id();
    wait_members(pgid as i32, 1);
    let born = proc::start_time(pgid as i32).unwrap();
    let me = std::process::id();
    let keeper = proc::start_time(me as i32).unwrap();
    // The live keeper is this process; its stamp can't be faked for a live
    // one, so the ages around the member's come from a dead one.
    let mut claims = vec![holder(8, "a", me, keeper, Some(pgid), true)];
    for start in [born - 1, born, born + 1] {
        claims.push(holder(8, "a", 4_000_000, start, Some(pgid), true));
    }
    let mut token = dead(8, "a", Some(pgid));
    token.muzzle = Some(ProcId {
        pid: 4_000_000,
        start: 1,
    });
    claims.push(token);
    for h in claims {
        let what = format!("{h:?}");
        env.seed(vec![h]);
        assert_refuses(&env, 8, pgid as i32, 1, &what);
    }
    sigkill_group(pgid as i32);
    let _ = other.wait();
}

/// `job_procs` from another boot may name any process of this one.
#[test]
fn kill_refuses_evidence_from_another_boot() {
    let env = Env::new();
    let mut child = group();
    let pgid = child.id() as i32;
    wait_members(pgid, 3);
    let mut h = dead(7, "a", Some(pgid as u32));
    h.job_procs = vec![proc::identify(pgid).unwrap()];
    for boot in [None, Some("another".to_string())] {
        let what = format!("{boot:?}");
        h.boot = boot;
        env.seed(vec![h.clone()]);
        assert_refuses(&env, 7, pgid, 3, &what);
    }
    // The same record from this boot is proof.
    h.boot = proc::boot_id();
    env.seed(vec![h]);
    let o = env.drop(&["--kill", "7"]);
    assert_eq!(code(&o), 0, "{o:?}");
    let _ = child.wait();
    assert!(proc::group_members(pgid).unwrap().is_empty());
}

/// The keeper records the survivors muzzle listed before it reaped the top
/// command, not the top command or what it finds itself.
#[test]
fn a_handoff_records_the_surviving_members() {
    for leader in [true, false] {
        let env = Env::new();
        let h = orphaned(&env, Orphan::Kept, leader, &[], &BACKGROUNDS);
        let pgid = h.pgid.unwrap() as i32;
        assert_eq!(h.boot, proc::boot_id());
        assert_eq!(h.job_procs, proc::group_ids(pgid).unwrap(), "{leader}");
        assert_eq!(h.job_procs.len(), 1, "{leader}");
        assert_kills(&env, &h, &format!("leader {leader}"));
    }
}

/// A worker that forks in its SIGTERM handler and exits leaves a process the
/// first listing didn't have. It is killed if drop saw it beside its parent;
/// if not, nothing proves it the job's, and the claim must stay.
#[test]
fn kill_never_drops_the_claim_over_a_process_forked_on_sigterm() {
    for (linger, sure) in [("sleep 0.5; ", true), ("", false)] {
        let env = Env::new();
        let ready = env.path("ready");
        let mut child = slow_spawn(&format!(
            "trap 'sleep 60 & {linger}exit 0' TERM; touch {}; while :; do sleep 0.1; done",
            ready.display()
        ));
        wait_for(&ready);
        let pgid = child.id() as i32;
        env.seed(vec![led(7, pgid)]);
        let o = env.drop(&["--kill", "--force", "7"]);
        let left = proc::group_members(pgid).unwrap();
        if !left.is_empty() {
            sigkill_group(pgid);
        }
        let _ = child.wait();
        match code(&o) {
            0 => {
                assert!(left.is_empty(), "{left:?} left without a claim: {o:?}");
                assert!(env.tickets().is_empty());
                assert_eq!(env.runs().len(), 1);
            }
            125 if !sure => {
                assert!(!left.is_empty(), "{o:?}");
                assert_eq!(env.tickets(), [7]);
                assert!(env.runs().is_empty());
                assert!(String::from_utf8_lossy(&o.stderr).contains("claim kept"));
            }
            _ => panic!("{o:?}"),
        }
    }
}

/// The SIGKILL goes member by member, and ends a job that ignores SIGTERM
/// and forks meanwhile.
#[test]
fn kill_ends_a_job_that_keeps_forking() {
    let env = Env::new();
    let ready = env.path("ready");
    let mut child = slow_spawn(&format!(
        "trap '' TERM; touch {}; while :; do sleep 0.05 & sleep 0.01; done",
        ready.display()
    ));
    wait_for(&ready);
    let pgid = child.id() as i32;
    env.seed(vec![led(7, pgid)]);
    let o = env.drop(&["--kill", "--force", "7"]);
    let left = proc::group_members(pgid).unwrap();
    if !left.is_empty() {
        sigkill_group(pgid);
    }
    let _ = child.wait();
    assert_eq!(code(&o), 0, "{o:?}");
    assert!(left.is_empty(), "{left:?}");
    assert!(env.tickets().is_empty());
}

/// On Linux a job's processes that left its group are still in its scope.
/// They are gone when drop releases the claim, also those that ignore the
/// SIGTERM and outlive the group.
#[test]
fn kill_ends_what_left_the_group_through_the_scope() {
    if !proc::systemd_user_reachable() {
        eprintln!("skipped: no systemd user manager");
        return;
    }
    for trap in ["", "trap \"\" TERM; "] {
        let env = Env::new();
        let pid_file = env.path("away");
        let away = format!(
            "setsid sh -c '{trap}echo $$ > {0}.tmp; mv {0}.tmp {0}; exec sleep 60' & sleep 60",
            pid_file.display()
        );
        let h = orphaned(&env, Orphan::DeadMuzzle, false, &[], &["sh", "-c", &away]);
        wait_for(&pid_file);
        let pid: i32 = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let start = proc::start_time(pid).unwrap();
        assert!(h.unit.is_some());
        assert_kills(&env, &h, &format!("scoped, {trap:?}"));
        // At once: the claim is gone, so the job has to be.
        assert!(!proc::is_alive(pid, start), "{trap:?}: {pid} survived");
    }
}
