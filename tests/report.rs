//! `muzzle report` as a process over a fixture `runs.jsonl`, with a private
//! `XDG_STATE_HOME` (spec §Interface, `report`; D29, D30, D30a, D41).

use std::path::Path;
use std::process::{Command, Output};

use serde_json::Value;
use tempfile::TempDir;

fn run_report(state: &Path, config: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_muzzle"))
        .arg("report")
        .args(args)
        .env("XDG_STATE_HOME", state)
        .env("XDG_CONFIG_HOME", config)
        .output()
        .unwrap()
}

/// Runs `muzzle report ARGS` over `tests/fixtures/runs/basic.jsonl`. The
/// state.json budget fixes memory per slot at 2 GiB, so the result doesn't
/// depend on the test machine. It is stamped now: report ignores a budget
/// the next run would expire (D17a).
fn report(args: &[&str]) -> Output {
    report_in(&tempfile::tempdir().unwrap(), None, 2147483648, args)
}

/// [`report`] in `home`, which is both XDG homes, with `config` as
/// `muzzle/config.toml` if given and `ram_per_slot` in the stored budget.
fn report_in(home: &TempDir, config: Option<&str>, ram_per_slot: u64, args: &[&str]) -> Output {
    let dir = home.path().join("muzzle");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/runs/basic.jsonl"),
        dir.join("runs.jsonl"),
    )
    .unwrap();
    if let Some(config) = config {
        std::fs::write(dir.join("config.toml"), config).unwrap();
    }
    std::fs::write(
        dir.join("state.json"),
        format!(
            r#"{{"v":1,"next_ticket":1,"updated_ms":{},
                "budget":{{"budget":8,"cores":8,"ram_per_slot":{ram_per_slot}}}}}"#,
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis()
        ),
    )
    .unwrap();
    run_report(home.path(), home.path(), args)
}

fn json(args: &[&str]) -> Value {
    let out = report(args);
    assert!(out.status.success(), "{out:?}");
    serde_json::from_slice(&out.stdout).unwrap()
}

fn rule<'a>(v: &'a Value, name: &str) -> &'a Value {
    v["rules"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["rule"] == name)
        .unwrap_or_else(|| panic!("no {name} in {v}"))
}

#[test]
fn one_day_tags_each_suggestion() {
    let v = json(&["--json", "--since", "2026-11-01", "--until", "2026-11-01"]);
    let gate = rule(&v, "gate");
    assert_eq!(gate["runs"], 5);
    assert_eq!(gate["suggest"]["tag"], "experiment");
    assert_eq!(gate["suggest"]["slots"], 8);
    assert_eq!(
        rule(&v, "cargo-test")["suggest"]["reason"],
        "insufficient data (3 runs)"
    );
    let js = rule(&v, "js-test");
    assert_eq!(
        (js["clean"].as_u64(), js["oom"].as_u64()),
        (Some(0), Some(1))
    );
    // ceil(1.25 * 6000 MB / 2048 MB) = 4.
    assert_eq!(js["suggest"]["tag"], "oom");
    assert_eq!(js["suggest"]["slots"], 4);
    // Recomputed by hand over the day's 86400 s, budget 8. Held: gate
    // 5 x 6 x 200 + cargo-test 3 x 2 x 100 + js-test 2 x 30 = 6660 slot-s.
    // The gate waits (10+20+30+40 s) never overlap a hold: 8 x 100 idle.
    // CPU: 5 x 1100 + 3 x 150 + 20 = 5970.
    let m = &v["machine"];
    assert_eq!(m["budget"], 8);
    let close = |k: &str, want: f64| {
        let got = m[k].as_f64().unwrap_or_else(|| panic!("{k} in {m}"));
        assert!((got - want).abs() < 1e-9, "{k}: {got} != {want}");
    };
    close("held_slot_s", 6660.0);
    close("utilisation", 6660.0 / (8.0 * 86400.0));
    close("blocked_idle_slot_s", 800.0);
    close("queue_nonempty", 100.0 / 86400.0);
    close("cpu_efficiency", 5970.0 / 6660.0);
}

#[test]
fn compare_splits_by_hash_and_confirms_the_experiment() {
    let v = json(&[
        "--json",
        "--compare",
        "2026-11-01..2026-11-01",
        "2026-11-02..2026-11-02",
    ]);
    let d = v["deltas"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["rule"] == "gate")
        .unwrap();
    assert_eq!(d["slots"], serde_json::json!([6, 8]));
    assert_eq!(d["experiment"], "confirmed");
    // The whole log under one period holds both hashes: split.
    let all = json(&["--json", "--compare", "..2026-11-01", "..2026-11-02"]);
    let by: Vec<&str> = rule(&all["periods"][1], "gate")["by_cfg"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["cfg"].as_str().unwrap())
        .collect();
    assert_eq!(by, ["c1", "c2"]);
}

#[test]
fn text_has_the_hint_line_and_bad_dates_exit_2() {
    let out = report(&["--rule", "gate"]);
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(
        text.contains("museum-search calls --min-secs 30 --tool bash"),
        "{text}"
    );
    assert!(!text.contains("cargo-test"), "{text}");
    assert_eq!(report(&["--since", "last tuesday"]).status.code(), Some(2));
}

#[test]
fn missing_log_is_an_empty_report() {
    let home = tempfile::tempdir().unwrap();
    let out = run_report(home.path(), home.path(), &["--json"]);
    assert!(out.status.success(), "{out:?}");
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(v["machine"].is_null());
    assert_eq!(v["rules"], serde_json::json!([]));
}

/// P11: report reads the monthly archives that overlap the period plus
/// `runs.jsonl`, and never opens one outside it. The September archive is
/// not gzip, so opening it fails the report.
#[test]
fn since_skips_archives_outside_the_period() {
    use std::io::Write;
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join("muzzle");
    std::fs::create_dir_all(&dir).unwrap();
    let basic = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/runs/basic.jsonl"),
    )
    .unwrap();
    let (first, rest) = basic.split_once('\n').unwrap();
    // November's first line lives in an archive and again in the live file
    // (a crash between rename and truncate): it must count once.
    let mut gz = flate2::write::GzEncoder::new(
        std::fs::File::create(dir.join("runs-2026-11.jsonl.gz")).unwrap(),
        flate2::Compression::default(),
    );
    writeln!(gz, "{first}").unwrap();
    gz.finish().unwrap();
    // An archive's lines reach at most the next file's month, so October's
    // archive bounds September's to October.
    let mut gz = flate2::write::GzEncoder::new(
        std::fs::File::create(dir.join("runs-2026-10.jsonl.gz")).unwrap(),
        flate2::Compression::default(),
    );
    writeln!(gz, "{}", first.replace("2026-11-01T10", "2026-10-15T10")).unwrap();
    gz.finish().unwrap();
    std::fs::write(dir.join("runs-2026-09.jsonl.gz"), "not gzip").unwrap();
    std::fs::write(dir.join("runs.jsonl"), format!("{first}\n{rest}")).unwrap();
    let run = |args: &[&str]| run_report(home.path(), home.path(), args);
    let out = run(&["--json", "--since", "2026-11-01", "--until", "2026-11-01"]);
    assert!(out.status.success(), "{out:?}");
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(rule(&v, "gate")["runs"], 5, "{v}");
    let all = run(&["--json"]);
    assert!(
        !all.status.success(),
        "the bad archive is read with no period"
    );
    assert!(
        String::from_utf8_lossy(&all.stderr).contains("runs-2026-09.jsonl.gz"),
        "{all:?}"
    );
}

#[test]
fn historical_report_includes_a_holder_pruned_in_a_later_month() {
    use muzzle::{runlog, state::RunRecord};

    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join("muzzle");
    std::fs::create_dir_all(&dir).unwrap();
    let mut record: RunRecord = serde_json::from_str(
        include_str!("fixtures/runs/basic.jsonl")
            .lines()
            .next()
            .unwrap(),
    )
    .unwrap();
    let ms = |end: &str| end.parse::<jiff::Timestamp>().unwrap().as_millisecond() as u64;
    let november = "2026-11-15T10:00:00Z";
    record.end = november.into();
    runlog::append(&dir, &[record.clone()], ms(november)).unwrap();
    record.end = "2026-10-15T10:00:00Z".into();
    record.ran_s = 1800.0;
    record.killed = Some(muzzle::state::Killed::Holder);
    runlog::append(&dir, &[record.clone()], ms(november)).unwrap();
    let december = "2026-12-01T10:00:00Z";
    record.end = december.into();
    runlog::append(&dir, &[record], ms(december)).unwrap();
    assert!(dir.join("runs-2026-10.jsonl.gz").exists());
    assert!(dir.join("runs-2026-11.jsonl.gz").exists());
    let out = run_report(
        home.path(),
        home.path(),
        &["--json", "--since", "2026-10-15", "--until", "2026-10-15"],
    );
    assert!(out.status.success(), "{out:?}");
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["machine"]["held_slot_s"], 10800.0, "{v}");
}

/// rv020r_dedupe_drops_runs: identical lines in one file (a loop of fast
/// runs ending in the same second) all count.
#[test]
fn identical_runs_in_one_file_all_count() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join("muzzle");
    std::fs::create_dir_all(&dir).unwrap();
    let basic = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/runs/basic.jsonl"),
    )
    .unwrap();
    let first = basic.lines().next().unwrap();
    std::fs::write(dir.join("runs.jsonl"), format!("{first}\n").repeat(200)).unwrap();
    let out = run_report(home.path(), home.path(), &["--json"]);
    assert!(out.status.success(), "{out:?}");
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(rule(&v, "gate")["runs"], 200, "{v}");
}

/// 0.2 P9, B6: `--by repo` over runs in three repos plus none, with the
/// current config's `[path]` override coming from an include, so the origin
/// line names that file.
#[test]
fn by_repo_rows_carry_the_current_config_per_repo() {
    let home = tempfile::tempdir().unwrap();
    let (state, conf) = (home.path().join("state"), home.path().join("conf"));
    std::fs::create_dir_all(state.join("muzzle")).unwrap();
    std::fs::create_dir_all(conf.join("muzzle")).unwrap();
    std::fs::write(
        conf.join("muzzle/config.toml"),
        "include = [\"machine.toml\"]\n\
         [[rule]]\nname = \"gate\"\nmatch = 'gate'\nslots = 3\n\
         [[path.\"/r/off\".rule]]\nname = \"gate\"\nenabled = false\n",
    )
    .unwrap();
    std::fs::write(
        conf.join("muzzle/machine.toml"),
        "[[path.\"/r/crew\".rule]]\nname = \"gate\"\nslots = 2\n",
    )
    .unwrap();
    let mut log = String::new();
    for (repo, slots, n) in [
        ("\"/r/crew\"", 4, 5),
        ("\"/r/plain\"", 3, 5),
        ("\"/r/off\"", 3, 5),
        ("null", 3, 2),
    ] {
        for i in 0..n {
            log.push_str(&format!(
                "{{\"v\":1,\"end\":\"2026-11-01T1{i}:00:00Z\",\"rule\":\"gate\",\"slots\":{slots},\
                 \"class\":\"normal\",\"cfg\":\"c1\",\"agent\":null,\"cwd\":\"/w\",\"repo\":{repo},\
                 \"waited_s\":0.0,\"ran_s\":100.0,\"exit\":0,\"killed\":null,\"cpu_s\":200.0,\
                 \"mem_peak_mb\":100,\"enforced\":true,\"nested\":false,\"kept\":false,\"budget\":8}}\n"
            ));
        }
    }
    std::fs::write(state.join("muzzle/runs.jsonl"), log).unwrap();
    let run = |args: &[&str]| run_report(&state, &conf, args);

    let out = run(&["--by", "repo"]);
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8(out.stdout).unwrap();
    for want in [
        "now 2 (from [path.\"/r/crew\"] in machine.toml); runs used 4",
        "now 3 (from [[rule]] in config.toml)\t",
        "not in the current config here",
        "gate\t(none)\t2\t",
        "insufficient data (2 runs)",
    ] {
        assert!(text.contains(want), "{want:?} in\n{text}");
    }

    let out = run(&["--by", "repo", "--json"]);
    assert!(out.status.success(), "{out:?}");
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let rows = v["rules"].as_array().unwrap();
    assert_eq!(rows.len(), 4, "{v}");
    let crew = rows.iter().find(|r| r["repo"] == "/r/crew").unwrap();
    assert_eq!(crew["now_slots"], 2);
    assert_eq!(crew["runs_slots"], 4);
    assert_eq!(crew["slots_from"]["path"], "/r/crew");
    assert!(
        crew["slots_from"]["file"]
            .as_str()
            .unwrap()
            .ends_with("machine.toml")
    );
    assert!(rows.iter().any(|r| r["repo"].is_null()));

    let out = run(&["--by", "repo", "--compare", "..2026-11-01", "2026-11-02.."]);
    assert_eq!(out.status.code(), Some(2), "{out:?}");
}

/// D17a: under a config `slots =`, report sizes as the next run does. RAM
/// per slot is this host's reading, not a container-written 1 MB/slot in
/// state.json, and the cap is the slots value, not the runs' budget 8.
#[test]
fn config_slots_sizes_and_caps_suggestions() {
    let home = tempfile::tempdir().unwrap();
    let out = report_in(&home, Some("slots = 2\n"), 1024 * 1024, &["--json"]);
    assert!(out.status.success(), "{out:?}");
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    for r in v["rules"].as_array().unwrap() {
        assert!(r["suggest"]["slots"].as_u64().is_none_or(|s| s <= 2), "{r}");
    }
    let per = muzzle::proc::total_ram().unwrap() as f64
        / muzzle::proc::logical_cores().unwrap() as f64
        / (1024.0 * 1024.0 * 1024.0);
    // gate's cores alone ask for 6 (8 as an experiment).
    assert_eq!(rule(&v, "gate")["suggest"]["slots"], 2, "{v}");
    let js = rule(&v, "js-test");
    assert_eq!(js["suggest"]["tag"], "oom", "{js}");
    let evidence = js["suggest"]["evidence"].as_str().unwrap();
    assert!(
        evidence.ends_with(&format!("at {per:.1} GB per slot")),
        "{evidence}"
    );
}

/// D29: plain report reads the config only if it exists, so with none it
/// writes no template.
#[test]
fn no_config_writes_no_template() {
    let home = tempfile::tempdir().unwrap();
    let out = report_in(&home, None, 2147483648, &[]);
    assert!(out.status.success(), "{out:?}");
    assert!(out.stderr.is_empty(), "{out:?}");
    assert!(!home.path().join("muzzle/config.toml").exists());
}
