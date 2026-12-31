//! `bench run TRACE`: tiers, modes, `--window`, result.json, summary.md
//! (spec §Benchmark runner, D31, D35, C3).
//!
//! The replay is plain processes: `--mode muzzle` runs each matched call
//! through `muzzle run` (this binary) with a private state dir, so admission
//! is only ever touched through `run` (§Architecture 6).

mod result;
mod sim;
mod trace;

pub use sim::{Real, burn_main, max_held, role_cap, synthetic_threads, work_s};
pub use trace::{
    Call, Header, LIGHT, UNMATCHED, busiest_start, in_window, parse_trace, parse_window,
    window_load,
};

use std::collections::BTreeSet;
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, anyhow, bail};

use super::probe::{Burst, Probe};
use crate::cli::{BenchMode, BenchRunArgs, BenchTier};
use crate::rules::config::Config;
use result::{Figures, result_json, summary};
use sim::{Plan, prepare_real};

pub fn run_main(args: &BenchRunArgs) -> anyhow::Result<ExitCode> {
    let mode = args.mode.unwrap_or(BenchMode::Muzzle);
    let tier = args.tier.unwrap_or(BenchTier::Synthetic);
    if !(args.speed.is_finite() && args.speed > 0.0) {
        eprintln!("muzzle: --speed {}: must be a positive number", args.speed);
        return Ok(ExitCode::from(crate::exit::USAGE));
    }
    let window = match args.window.as_deref().map(parse_window).transpose() {
        Ok(w) => w,
        Err(e) => {
            eprintln!("muzzle: {e}");
            return Ok(ExitCode::from(crate::exit::USAGE));
        }
    };
    let text = std::fs::read_to_string(&args.trace)
        .with_context(|| format!("reading {}", args.trace.display()))?;
    let (header, all) = parse_trace(&text).context("bad trace")?;
    let (window_start, mut calls) = match window {
        Some(len) => {
            let s = busiest_start(&all, len);
            let mut kept: Vec<Call> = all
                .iter()
                .filter(|c| in_window(c, s, len))
                .cloned()
                .collect();
            kept.iter_mut().for_each(|c| c.t -= s);
            (Some(s), kept)
        }
        None => (None, all),
    };
    let light = calls.iter().filter(|c| c.rule == LIGHT).count();
    calls.retain(|c| c.rule != LIGHT);
    // `try_`: a tiny --speed is finite but its offsets are no Duration, and
    // `from_secs_f64` panics.
    let Ok(due) = calls
        .iter()
        .map(|c| Duration::try_from_secs_f64(c.t / args.speed))
        .collect::<Result<Vec<_>, _>>()
    else {
        eprintln!(
            "muzzle: --speed {}: puts a call of this trace at no valid time",
            args.speed
        );
        return Ok(ExitCode::from(crate::exit::USAGE));
    };

    let config = Config::load().map_err(|e| anyhow::anyhow!("{e}"))?;
    let missing: BTreeSet<&str> = calls
        .iter()
        .filter(|c| c.matched() && config.rule_anywhere(&c.rule).is_none())
        .map(|c| c.rule.as_str())
        .collect();
    if !missing.is_empty() {
        eprintln!("muzzle: bench: rules not in the config: {missing:?}");
        return Ok(ExitCode::from(crate::exit::USAGE));
    }

    // Before the slow tier 2 setup; `claim_out` decides, under its lock.
    if let Some(out) = &args.out
        && let Some(taken) = foreign_entry(out)?
    {
        return Ok(refuse_out(out, &foreign_msg(taken)));
    }

    let real = match tier {
        BenchTier::Synthetic => None,
        BenchTier::Real => {
            let path = args
                .real
                .clone()
                .unwrap_or_else(|| "bench/real.toml".into());
            let real: Real = toml::from_str(
                &std::fs::read_to_string(&path)
                    .with_context(|| format!("reading {}", path.display()))?,
            )
            .with_context(|| format!("parsing {}", path.display()))?;
            let missing: BTreeSet<&str> = calls
                .iter()
                .filter(|c| c.matched() && !real.rules.contains_key(&c.rule))
                .map(|c| c.rule.as_str())
                .collect();
            if !missing.is_empty() {
                bail!("{} has no command for {missing:?}", path.display());
            }
            let agents = calls.iter().map(|c| c.agent.as_str()).collect();
            let dir = prepare_real(&real, &agents)?;
            Some((real, dir))
        }
    };

    let out = match &args.out {
        Some(out) => {
            std::fs::create_dir_all(out).with_context(|| format!("creating {}", out.display()))?;
            out.clone()
        }
        None => {
            let ts = jiff::Timestamp::now().strftime("%Y%m%dT%H%M%SZ");
            new_dir(&format!("muzzle-bench-{ts}-{mode:?}-{tier:?}").to_lowercase())?
        }
    };
    let out = out.canonicalize()?;
    // Held until the results are written.
    let _lock = match claim_out(&out)? {
        Ok(lock) => lock,
        Err(why) => return Ok(refuse_out(&out, &why)),
    };
    // A fresh queue and log every time: the bench measures one replay.
    for stale in ["state", "reports", "runs.jsonl"] {
        remove(&out.join(stale))?;
    }
    // Not `create_dir_all`, which takes a link to a directory for one.
    for dir in ["state", "reports"] {
        std::fs::create_dir(out.join(dir)).with_context(|| format!("creating {dir}"))?;
    }

    let plan = Arc::new(Plan {
        mode,
        exe: std::env::current_exe().context("finding the muzzle binary")?,
        out: out.clone(),
        speed: args.speed,
        config,
        real,
    });

    // D35: the probe samples alongside the whole replay.
    let probe = Probe::open(&out.join("probe-repo"))?;
    let stop = Arc::new(AtomicBool::new(false));
    let bursts = Arc::new(Mutex::new(Vec::<Burst>::new()));
    let prober = {
        let (stop, bursts) = (stop.clone(), bursts.clone());
        std::thread::spawn(move || -> anyhow::Result<()> {
            // At least one burst, even for a replay shorter than one.
            loop {
                let b = probe.burst()?;
                bursts.lock().unwrap().push(b);
                if stop.load(Ordering::Relaxed) {
                    return Ok(());
                }
            }
        })
    };

    eprintln!(
        "muzzle: bench: replaying {} calls ({light} light skipped), mode {mode:?}, tier {tier:?}, speed {}",
        calls.len(),
        args.speed
    );
    let t0 = Instant::now();
    let t0_ms = now_ms();
    // Every worker thread is scoped so even a mid-loop spawn failure/panic joins
    // all already-started workers before `--out` is unlocked.
    let outcomes = std::thread::scope(|s| {
        let mut handles = Vec::new();
        for (i, (call, due)) in calls.iter().cloned().zip(due).enumerate() {
            if let Some(wait) = due.checked_sub(t0.elapsed()) {
                std::thread::sleep(wait);
            }
            let plan = plan.clone();
            handles.push(s.spawn(move || plan.run_call(i, &call, t0, t0_ms)));
        }
        let mut out = Vec::with_capacity(handles.len());
        let mut err: Option<anyhow::Error> = None;
        for h in handles {
            match h.join() {
                Ok(Ok(v)) => out.push(v),
                Ok(Err(e)) => {
                    if err.is_none() {
                        err = Some(e);
                    }
                }
                Err(_) => {
                    if err.is_none() {
                        err = Some(anyhow::anyhow!("bench worker panicked"));
                    }
                }
            }
        }
        match err {
            Some(e) => Err(e),
            None => Ok(out),
        }
    });
    let makespan = t0.elapsed().as_secs_f64();
    stop.store(true, Ordering::Relaxed);
    let probed = join_all(vec![prober]);
    let outcomes = outcomes?;
    probed?;
    let _ = std::fs::remove_dir_all(out.join("probe-repo"));

    // runs.jsonl stays next to the result; it is local state (never
    // published), unlike result.json and summary.md.
    let runs_src = out.join("state/muzzle/runs.jsonl");
    let runs = std::fs::read_to_string(&runs_src).unwrap_or_default();
    if mode == BenchMode::Muzzle {
        publish(&out, "runs.jsonl", &runs)?;
    }
    let budget = crate::state::Store::open(out.join("state/muzzle"))
        .and_then(|s| s.read())
        .ok()
        .and_then(|s| s.budget)
        .map(|b| b.budget);

    let bursts = bursts.lock().unwrap();
    let result = result_json(&Figures {
        mode,
        tier,
        speed: args.speed,
        window: args.window.as_deref(),
        window_start,
        header: &header,
        light,
        outcomes: &outcomes,
        makespan,
        bursts: &bursts,
        runs: &runs,
        budget,
        cfg: plan.config.hash(),
    });
    publish(
        &out,
        "result.json",
        &(serde_json::to_string_pretty(&result)? + "\n"),
    )?;
    publish(&out, "summary.md", &summary(&result))?;
    eprintln!("muzzle: bench: wrote {}", out.join("result.json").display());
    Ok(ExitCode::SUCCESS)
}

/// Waits for all of `threads`, then returns their results, or the first error.
fn join_all<T>(threads: Vec<JoinHandle<anyhow::Result<T>>>) -> anyhow::Result<Vec<T>> {
    let ended: Vec<_> = threads.into_iter().map(JoinHandle::join).collect();
    ended
        .into_iter()
        .map(|r| r.unwrap_or_else(|_| Err(anyhow!("a bench thread panicked"))))
        .collect()
}

/// Left in `--out` by every bench run: the entries it replaces there are an
/// earlier run's, not the user's.
const MARKER: &str = ".muzzle-bench";

/// Everything a bench run writes in `--out`, and so replaces or removes.
const OUTPUTS: [&str; 6] = [
    "state",
    "reports",
    "runs.jsonl",
    "probe-repo",
    "result.json",
    "summary.md",
];

/// The first entry in `out` that no bench run put there: one of [`OUTPUTS`]
/// without a [`MARKER`], or a link under any of these names. Bench makes no
/// links, and following one would write or delete somewhere else.
fn foreign_entry(out: &Path) -> anyhow::Result<Option<&'static str>> {
    // Not `exists`: it follows links, and an unreadable directory is an
    // error, not an empty one.
    let look = |name: &str| match out.join(name).symlink_metadata() {
        Ok(m) => Ok(Some(m.file_type())),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("looking for {name} in {}", out.display())),
    };
    let marked = match look(MARKER)? {
        Some(t) if !t.is_file() => return Ok(Some(MARKER)),
        t => t.is_some(),
    };
    for name in OUTPUTS {
        if look(name)?.is_some_and(|t| !marked || t.is_symlink()) {
            return Ok(Some(name));
        }
    }
    Ok(None)
}

fn foreign_msg(taken: &str) -> String {
    format!(
        "{taken:?} is already there and not from an earlier bench run (a link, or no {MARKER}); \
         bench run would replace it. Move it away or name another directory"
    )
}

fn refuse_out(out: &Path, why: &str) -> ExitCode {
    eprintln!("muzzle: --out {}: {why}", out.display());
    ExitCode::from(crate::exit::USAGE)
}

/// Makes `out` this run's: locks the directory, so that no other bench run
/// clears it or publishes there meanwhile, then checks and marks it. `Err` is
/// why it can't be had. The lock goes with the file, or with the process.
fn claim_out(out: &Path) -> anyhow::Result<Result<File, String>> {
    let lock = File::open(out).with_context(|| format!("opening {}", out.display()))?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => {
            return Ok(Err("another bench run is using it".into()));
        }
        Err(TryLockError::Error(e)) => {
            return Err(e).with_context(|| format!("locking {}", out.display()));
        }
    }
    if let Some(taken) = foreign_entry(out)? {
        return Ok(Err(foreign_msg(taken)));
    }
    match create_new(&out.join(MARKER)) {
        Err(e) if e.kind() != ErrorKind::AlreadyExists => {
            Err(e).with_context(|| format!("marking {}", out.display()))
        }
        _ => Ok(Ok(lock)),
    }
}

/// Creates `name`, or `name-2`, `name-3`, … when it is taken: two runs in one
/// second must not share a directory.
fn new_dir(name: &str) -> anyhow::Result<PathBuf> {
    let mut n = 1;
    loop {
        let dir = match n {
            1 => PathBuf::from(name),
            n => PathBuf::from(format!("{name}-{n}")),
        };
        match std::fs::create_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => n += 1,
            Err(e) => return Err(e).with_context(|| format!("creating {}", dir.display())),
        }
    }
}

/// A file that wasn't there: `O_EXCL` doesn't follow a link either.
fn create_new(path: &Path) -> std::io::Result<File> {
    OpenOptions::new().write(true).create_new(true).open(path)
}

/// Writes `out/name` through a temp file and a rename, which replaces a link
/// of that name instead of writing through it. The temp file is always a new
/// one: whatever else has such a name may be the user's.
fn publish(out: &Path, name: &str, text: &str) -> anyhow::Result<()> {
    let context = || format!("writing {name} in {}", out.display());
    let (tmp, mut file) = new_tmp(out, name).with_context(context)?;
    file.write_all(text.as_bytes())
        .and_then(|()| std::fs::rename(&tmp, out.join(name)))
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&tmp);
        })
        .with_context(context)
}

/// Creates `.<name>.<pid>.<n>.tmp` in `out`, with the first free `n`.
fn new_tmp(out: &Path, name: &str) -> std::io::Result<(PathBuf, File)> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    loop {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let tmp = out.join(format!(".{name}.{}.{n}.tmp", std::process::id()));
        match create_new(&tmp) {
            Ok(file) => return Ok((tmp, file)),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
}

/// Removes a file, link or directory tree, if it is there. A leftover would
/// mix an earlier replay into this one's figures, so failing is an error.
fn remove(p: &Path) -> anyhow::Result<()> {
    let removed = match p.symlink_metadata() {
        Ok(m) if m.is_dir() => std::fs::remove_dir_all(p),
        Ok(_) => std::fs::remove_file(p),
        Err(e) => Err(e),
    };
    match removed {
        Err(e) if e.kind() != ErrorKind::NotFound => {
            Err(e).with_context(|| format!("removing {}", p.display()))
        }
        _ => Ok(()),
    }
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_directories_never_collide() {
        let dir = tempfile::tempdir().unwrap();
        let name = dir.path().join("bench").to_str().unwrap().to_string();
        let made: Vec<PathBuf> = (0..3).map(|_| new_dir(&name).unwrap()).collect();
        let want = ["bench", "bench-2", "bench-3"].map(|n| dir.path().join(n));
        assert_eq!(made, want);
        // A dangling link is taken too, and not followed.
        std::os::unix::fs::symlink(dir.path().join("x"), dir.path().join("l")).unwrap();
        let l = dir.path().join("l").to_str().unwrap().to_string();
        assert_eq!(new_dir(&l).unwrap(), dir.path().join("l-2"));
        assert!(!dir.path().join("x").exists());
    }

    #[test]
    fn publish_replaces_a_link_and_not_what_it_names() {
        let dir = tempfile::tempdir().unwrap();
        let (out, mine) = (dir.path().join("out"), dir.path().join("mine"));
        std::fs::create_dir(&out).unwrap();
        std::fs::write(&mine, "mine").unwrap();
        // Names a temp file could have: neither replaced nor followed.
        let pid = std::process::id();
        let mut taken = vec![".result.json.tmp".to_string()];
        taken.extend((0..20).map(|n| format!(".result.json.{pid}.{n}.tmp")));
        for name in taken.iter().map(String::as_str).chain(["result.json"]) {
            std::os::unix::fs::symlink(&mine, out.join(name)).unwrap();
        }
        publish(&out, "result.json", "new").unwrap();
        let result = out.join("result.json");
        assert_eq!(std::fs::read_to_string(&result).unwrap(), "new");
        assert!(result.symlink_metadata().unwrap().is_file());
        assert_eq!(std::fs::read_to_string(&mine).unwrap(), "mine");
        for name in &taken {
            assert_eq!(std::fs::read_link(out.join(name)).unwrap(), mine);
        }
        // A failed write takes its temp file along, and nothing else.
        std::fs::create_dir(out.join("summary.md")).unwrap();
        assert!(publish(&out, "summary.md", "new").is_err());
        assert_eq!(std::fs::read_dir(&out).unwrap().count(), taken.len() + 2);
    }

    #[test]
    fn every_thread_has_ended_when_one_fails() {
        let ended = Arc::new(AtomicBool::new(false));
        let slow = ended.clone();
        let threads = vec![
            std::thread::spawn(|| bail!("first")),
            std::thread::spawn(|| panic!("a panic is an error too")),
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(200));
                slow.store(true, Ordering::Relaxed);
                Ok(())
            }),
        ];
        assert_eq!(join_all(threads).unwrap_err().to_string(), "first");
        assert!(ended.load(Ordering::Relaxed));
    }

    #[test]
    fn a_claimed_directory_is_refused_until_it_is_released() {
        let dir = tempfile::tempdir().unwrap();
        let first = claim_out(dir.path()).unwrap().unwrap();
        assert!(
            claim_out(dir.path())
                .unwrap()
                .unwrap_err()
                .contains("another")
        );
        drop(first);
        assert!(claim_out(dir.path()).unwrap().is_ok());
    }
}
