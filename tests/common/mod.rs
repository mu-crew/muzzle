// Each integration-test crate uses a subset of these helpers.
#![allow(dead_code)]

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use muzzle::proc::now_ms;
use muzzle::state::{Budget, Store};
use serde_json::Value;

pub fn seed_budget(store: &Store, slots: u32, ram_per_slot: u64) {
    store
        .update(now_ms(), |s| {
            s.budget = Some(Budget {
                budget: slots,
                cores: slots + 2,
                ram_per_slot,
            });
            Ok(())
        })
        .unwrap();
}

pub fn eventually(within: Duration, mut f: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + within;
    while Instant::now() < deadline {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    f()
}

pub fn runs(state_home: &Path) -> Vec<Value> {
    std::fs::read_to_string(state_home.join("muzzle/runs.jsonl"))
        .unwrap_or_default()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

pub fn muzzle_command(state: &Path, config: &Path, units: &str) -> Command {
    run_command(env!("CARGO_BIN_EXE_muzzle"), state, config, units)
}

pub fn run_command(program: &str, state: &Path, config: &Path, units: &str) -> Command {
    let mut c = Command::new(program);
    c.env("XDG_STATE_HOME", state)
        .env("XDG_CONFIG_HOME", config)
        .env("MUZZLE_UNIT_PREFIX", units)
        .env_remove("MUZZLE_HOLD")
        .env_remove("MUZZLE_CLASS")
        .env_remove("MU_MANAGED_AGENT")
        .env_remove("MU_AGENT_NAME")
        .env_remove("TMUX_PANE")
        .env_remove("MUZZLE_QUEUE_TIMEOUT")
        .stdin(Stdio::null());
    c
}
