//! fix-queue-poll: what queued runs write to `state.json`, and that many of
//! them drain. Real processes, each test in a private `XDG_STATE_HOME` and
//! `XDG_CONFIG_HOME` with a stored budget of 4 slots (D17a).

use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use muzzle::state::{Budget, State, Store};
use serde_json::Value;

const BUDGET: u32 = 4;

struct Env {
    dir: tempfile::TempDir,
    units: String,
}

impl Env {
    fn new() -> Env {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let env = Env {
            dir: tempfile::tempdir().unwrap(),
            units: format!(
                "muzzle-q{}x{}",
                std::process::id(),
                N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ),
        };
        let config = env.path("config/muzzle");
        std::fs::create_dir_all(&config).unwrap();
        // G1 off: a claim here goes only when its processes do.
        std::fs::write(
            config.join("config.toml"),
            "orphan_idle_s = 0\norphan_ttl = 0\n",
        )
        .unwrap();
        env.store()
            .update(now_ms(), |s| {
                s.budget = Some(Budget {
                    budget: BUDGET,
                    cores: BUDGET + 2,
                    ram_per_slot: 64 << 20,
                });
                Ok(())
            })
            .unwrap();
        env
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.dir.path().join(rel)
    }

    fn store(&self) -> Store {
        Store::open(self.path("state/muzzle")).unwrap()
    }

    /// Without the lock: `state.json` is replaced by rename, so a reader
    /// sees a whole file and doesn't slow the queue it watches.
    fn state(&self) -> State {
        serde_json::from_slice(&std::fs::read(self.path("state/muzzle/state.json")).unwrap())
            .unwrap()
    }

    fn runs(&self) -> Vec<Value> {
        std::fs::read_to_string(self.path("state/muzzle/runs.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    /// `muzzle run --slots SLOTS -- JOB…` leading its own group (D16).
    fn run(&self, slots: u32, job: &[&str]) -> Run {
        let child = Command::new(env!("CARGO_BIN_EXE_muzzle"))
            .args(["run", "--slots", &slots.to_string(), "--"])
            .args(job)
            .env("XDG_STATE_HOME", self.path("state"))
            .env("XDG_CONFIG_HOME", self.path("config"))
            .env("MUZZLE_UNIT_PREFIX", &self.units)
            .env_remove("MUZZLE_HOLD")
            .env_remove("MUZZLE_CLASS")
            .env_remove("MU_MANAGED_AGENT")
            .env_remove("MU_AGENT_NAME")
            .env_remove("MUZZLE_QUEUE_TIMEOUT")
            .env_remove("TMUX_PANE")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .unwrap();
        Run { child, gone: false }
    }

    /// Every slot held by a job that has exec'd.
    fn hog(&self) -> Run {
        let hog = self.run(BUDGET, &["sleep", "300"]);
        let pid = hog.pid();
        assert!(eventually(20, || {
            self.state().holders.len() == 1
                && muzzle::proc::group_members(pid).is_ok_and(|m| m.iter().any(|&p| p != pid))
        }));
        // Past the forked muzzle or `systemd-run` that execs the job.
        std::thread::sleep(Duration::from_millis(500));
        hog
    }

    fn queue(&self, n: usize) -> Vec<Run> {
        let runs: Vec<Run> = (0..n).map(|_| self.run(1, &["true"])).collect();
        assert!(eventually(30, || self.state().waiters.len() == n));
        runs
    }

    /// How often `state.json` is replaced in `secs`: every save stamps
    /// `updated_ms`.
    fn writes(&self, secs: u64) -> usize {
        let deadline = Instant::now() + Duration::from_secs(secs);
        let mut last = self.state().updated_ms;
        let mut n = 0;
        while Instant::now() < deadline {
            let now = self.state().updated_ms;
            n += usize::from(now != last);
            last = now;
            std::thread::sleep(Duration::from_millis(2));
        }
        n
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

fn eventually(secs: u64, mut f: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < deadline {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    f()
}

fn kill(pid: i32, sig: i32) {
    // SAFETY: plain syscall; a negative pid targets a group.
    unsafe { libc::kill(pid, sig) };
}

/// A spawned `muzzle run` and its group. Dropping it kills both, so a failed
/// assertion leaves no job running behind it.
struct Run {
    child: Child,
    /// Reaped with its group empty: the pid may be another's by now.
    gone: bool,
}

impl Run {
    fn pid(&self) -> i32 {
        self.child.id() as i32
    }

    fn kill_group(&mut self) {
        if !self.gone {
            kill(-self.pid(), libc::SIGKILL);
            self.gone = true;
        }
    }

    fn try_wait(&mut self) -> Option<ExitStatus> {
        let status = self.child.try_wait().unwrap()?;
        // SAFETY: plain syscall; signal 0 only asks whether the group exists.
        let empty = unsafe { libc::kill(-self.pid(), 0) } == -1
            && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
        self.gone |= empty;
        Some(status)
    }

    /// Fails the test, rather than hanging it, on a run that never ends.
    fn wait(&mut self) -> ExitStatus {
        let mut status = None;
        let ended = eventually(60, || {
            status = self.try_wait();
            status.is_some()
        });
        assert!(ended, "run {} still going after 60 s", self.pid());
        status.unwrap()
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        self.kill_group();
        // Can't hang: the child is SIGKILLed or already reaped.
        let _ = self.child.wait();
    }
}

/// 20 waiters poll 80 times a second. Over 4 s that is at most 4 writes for
/// `seen_ms` and 2 for the hog's own 2 s heartbeat, plus 1 of each at the
/// edges. Load only lowers the count, so the bound can't flake.
#[test]
fn waiters_that_change_nothing_write_about_once_a_second() {
    let env = Env::new();
    let _hog = env.hog();
    let _waiters = env.queue(20);
    let seen = env.state().holders[0].seen_ms.unwrap();
    let n = env.writes(4);
    assert!(n <= 8, "{n} writes in 4 s");
    assert!(
        env.state().holders[0].seen_ms.unwrap() > seen,
        "the sighting still moves"
    );
}

/// The muzzle dies and its job lives on: the poll that sees it stores the
/// orphan clock, and from then on the claim's CPU samples don't make every
/// poll write. The claim still goes the moment its group does.
#[test]
fn an_orphaned_claim_is_recorded_sampled_and_reaped() {
    let env = Env::new();
    let mut hog = env.hog();
    let mut waiters = env.queue(10);
    kill(hog.pid(), libc::SIGKILL);
    hog.wait();
    assert!(eventually(10, || {
        let h = &env.state().holders[0];
        h.orphan_since_ms.is_some() && h.orphan_procs.is_some()
    }));
    let sampled = env.state().holders[0].orphan_sample_ms.unwrap();
    // No heartbeat any more; the sighting and the sample may be out of step
    // at first, so allow each its own write.
    let n = env.writes(4);
    assert!(n <= 10, "{n} writes in 4 s");
    let s = env.state();
    assert!(s.holders[0].orphan_sample_ms.unwrap() > sampled);
    assert_eq!((s.holders.len(), s.waiters.len()), (1, 10));
    hog.kill_group();
    for w in &mut waiters {
        assert!(w.wait().success());
    }
    let s = env.state();
    assert!(s.holders.is_empty() && s.waiters.is_empty(), "{s:?}");
    let runs = env.runs();
    assert_eq!(runs.len(), 11, "{runs:?}");
    assert_eq!(
        runs.iter().filter(|r| r["killed"] == "holder").count(),
        1,
        "{runs:?}"
    );
}

/// D16: a keeper polls its own claim every 250 ms with no waiter around.
#[test]
fn a_keeper_alone_writes_about_once_a_second() {
    let env = Env::new();
    let mut top = env.run(BUDGET, &["sh", "-c", "sleep 300 & exit 0"]);
    assert!(top.wait().success());
    let h = env.state().holders[0].clone();
    assert!(h.kept);
    let n = env.writes(4);
    assert!(n <= 7, "{n} writes in 4 s");
    assert!(env.state().holders[0].seen_ms > h.seen_ms);
    assert_eq!(h.pgid, Some(top.pid() as u32));
    top.kill_group();
    assert!(eventually(10, || env.state().holders.is_empty()));
}

/// 50 runs behind one hog, a few of them killed or told to stop while
/// queued, then the hog SIGKILLed with its job. Every other run must get its
/// slots and end cleanly, within the budget, with nothing left behind.
#[test]
fn fifty_waiters_drain_with_no_stuck_slots() {
    const N: usize = 50;
    let env = Env::new();
    let mut hog = env.hog();
    let mut waiters: Vec<Run> = (0..N)
        .map(|i| env.run(i as u32 % BUDGET + 1, &["sleep", "0.02"]))
        .collect();
    assert!(eventually(30, || env.state().waiters.len() == N));
    for (i, w) in waiters.iter().enumerate() {
        match i % 10 {
            3 => kill(w.pid(), libc::SIGKILL),
            7 => kill(w.pid(), libc::SIGTERM),
            _ => {}
        }
    }
    // Reaped here, so none is a zombie; each leaves the stored queue.
    for (i, w) in waiters.iter_mut().enumerate() {
        match i % 10 {
            3 => assert!(!w.wait().success()),
            7 => assert_eq!(w.wait().code(), Some(128 + libc::SIGTERM)),
            _ => {}
        }
    }
    assert!(eventually(10, || env.state().waiters.len() == N - 10));
    hog.kill_group();
    hog.wait();

    let deadline = Instant::now() + Duration::from_secs(120);
    let mut left: Vec<usize> = (0..N).filter(|i| !matches!(i % 10, 3 | 7)).collect();
    while !left.is_empty() {
        let s = env.state();
        assert!(s.held() <= BUDGET, "{s:?}");
        left.retain(|&i| match waiters[i].try_wait() {
            Some(status) => {
                assert!(status.success(), "run {i}: {status}");
                false
            }
            None => true,
        });
        assert!(Instant::now() < deadline, "stuck: {left:?}, {s:?}");
        std::thread::sleep(Duration::from_millis(5));
    }
    let s = env.state();
    assert!(s.holders.is_empty() && s.waiters.is_empty(), "{s:?}");
    // One line per run that held slots: the hog's, pruned, and 40 clean.
    let runs = env.runs();
    let clean = runs.iter().filter(|r| r["exit"] == 0).count();
    let pruned = runs.iter().filter(|r| r["killed"] == "holder").count();
    assert_eq!((runs.len(), clean, pruned), (N - 9, N - 10, 1), "{runs:?}");
}
