//! D16 keeper: the handoff of a live group's claim.

use std::time::Instant;

use anyhow::bail;

use super::job::{Ending, Job, copy_evidence};
use super::report::Measured;
use super::scope::{Sampler, mb, scope_figures, scope_outcome};
use super::spawn::{Launches, Target};
use super::{POLL, ProcLive, now_ms};
use crate::admit;
use crate::proc::{self, Pid};
use crate::state::{Killed, ProcId};

impl Job<'_> {
    /// D16 keeper: fork a detached process that takes over the holder entry
    /// and releases it once the job's group is empty. Returns in the parent
    /// once the keeper owns the entry, so the caller gets the top command's
    /// status at once. `self.holder.job_procs` is what the group is known by
    /// from here on (G4).
    pub(super) fn hand_off(
        &self,
        target: Target,
        sampler: Option<Sampler>,
        launches: Launches,
        unit: String,
        started: Instant,
        ending: &Ending,
    ) -> anyhow::Result<()> {
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: plain syscalls on fds this function owns. muzzle runs no
        // other threads, so the forked child may run ordinary Rust.
        unsafe {
            if libc::pipe(fds.as_mut_ptr()) != 0 {
                bail!("pipe: {}", std::io::Error::last_os_error());
            }
            match libc::fork() {
                -1 => bail!("fork: {}", std::io::Error::last_os_error()),
                0 => {
                    libc::close(fds[0]);
                    libc::setsid();
                    detach_stdio();
                    // Out of the caller's session, terminal signals don't
                    // apply; SIGTERM kills it, and a dead keeper is pruned
                    // like any holder (D16).
                    for sig in [libc::SIGINT, libc::SIGHUP, libc::SIGQUIT] {
                        libc::signal(sig, libc::SIG_IGN);
                    }
                    libc::signal(libc::SIGTERM, libc::SIG_DFL);
                    self.keep(target, sampler, launches, &unit, started, ending, fds[1]);
                    libc::_exit(0);
                }
                _ => {
                    libc::close(fds[1]);
                    // One byte once the keeper owns the entry, EOF if it
                    // died first. Either way the entry stays safe: a dead
                    // muzzle's live group holds its slots (admit).
                    let mut b = 0u8;
                    while libc::read(fds[0], (&mut b as *mut u8).cast(), 1) < 0
                        && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
                    {
                    }
                    libc::close(fds[0]);
                }
            }
        }
        Ok(())
    }

    /// One locked pass: `admit` prunes by G1 (and refreshes `seen_ms`) and
    /// reports whether this ticket is still held. A missing ticket, or a
    /// pass that changed nothing ([`crate::state::Store::poll_logged`]),
    /// writes nothing. A failed write counts as held; the next tick retries.
    fn keeper_tick(&self) -> bool {
        let mut held = true;
        let r = self.store.poll_logged_if(now_ms(), self.orphan, |s| {
            if s.holder_mut(self.ticket).is_none() {
                held = false;
                return Ok(None);
            }
            let out = admit::admit_with(std::mem::take(s), now_ms(), &ProcLive, self.orphan);
            *s = out.state;
            held = s.holder_mut(self.ticket).is_some();
            Ok(Some(out.records))
        });
        r.is_err() || held
    }

    /// The keeper's body. Writes one byte to `ready` once it holds the
    /// entry, then waits for the group to empty.
    #[allow(clippy::too_many_arguments)] // all the run handed across fork
    fn keep(
        &self,
        target: Target,
        mut sampler: Option<Sampler>,
        mut launches: Launches,
        unit: &str,
        started: Instant,
        ending: &Ending,
        ready: libc::c_int,
    ) {
        let kpid = std::process::id();
        let Some(kstart) = proc::start_time(kpid as Pid) else {
            return;
        };
        let owned = self.store.update_logged_if(now_ms(), |s| {
            let Some(h) = s.holder_mut(self.ticket) else {
                return Ok(None);
            };
            h.muzzle = Some(ProcId {
                pid: self.me,
                start: self.my_start,
            });
            h.pid = kpid;
            h.start = kstart;
            h.kept = true;
            // G4: listed by muzzle before it reaped the top command. Never
            // by the keeper: muzzle may be gone by now, the group empty and
            // its number another's.
            copy_evidence(h, &self.holder);
            // G1: the orphan clock starts at the handoff.
            h.orphan_since_ms = Some(now_ms());
            Ok(Some(Vec::new()))
        });
        // SAFETY: writing one byte to a pipe this process owns.
        unsafe {
            libc::write(ready, b"k".as_ptr().cast(), 1);
            libc::close(ready);
        }
        if !matches!(owned, Ok(true)) {
            return;
        }
        loop {
            // G1, G4: run the G1 idle/TTL check on every POLL, so an
            // uncontended keeper releases idle orphans promptly. A ticket
            // pruned or dropped is already settled: leave without a write,
            // a signal or a second `runs.jsonl` line.
            if !self.keeper_tick() {
                return;
            }
            let others = target.others();
            // L1: the group is listed anyway; every POLL, so a background
            // job's short-lived processes are undercounted more than a
            // foreground one's.
            launches.see(others.clone(), proc::start_time);
            match others.first() {
                Some(&member) => {
                    if let Some(s) = sampler.as_mut() {
                        // The top command is gone; find the scope through
                        // any member.
                        s.sample(member);
                    }
                }
                None if self.scope_busy() => {}
                None => break,
            }
            std::thread::sleep(POLL);
        }
        let ran_s = started.elapsed().as_secs_f64();
        let mut ending = *ending;
        // D16: figures for a backgrounded run come only from the scope;
        // without one (macOS, advisory Linux) they are null.
        let (mut cpu_s, mut peak) = (None, None);
        if let Some(s) = &sampler {
            let show = scope_outcome(unit);
            (cpu_s, peak) = scope_figures(s.last, &show);
            if show.result == "oom-kill" || s.last.is_some_and(|f| f.oom_kills > 0) {
                ending.killed = Some(Killed::Oom);
            }
        }
        let m = Measured {
            cpu_s,
            mem_peak_mb: peak.map(mb),
            procs: Some(launches.count),
        };
        let _ = self.release(ran_s, &ending, m, true);
    }
}

/// The keeper keeps no stdio: a caller reading muzzle's output (pi, a
/// test) would otherwise wait for EOF until the keeper exits.
pub(super) fn detach_stdio() {
    // SAFETY: plain syscalls on the standard fds.
    unsafe {
        let null = libc::open(c"/dev/null".as_ptr(), libc::O_RDWR);
        if null >= 0 {
            for fd in 0..3 {
                libc::dup2(null, fd);
            }
            if null > 2 {
                libc::close(null);
            }
        }
    }
}
