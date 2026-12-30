//! `muzzle match`, `wrap` and `hook` as processes, each with a private
//! `XDG_CONFIG_HOME` and `XDG_STATE_HOME` (spec §Interface CLI and Config).

use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use serde_json::{Value, json};

fn muzzle(config_home: &Path, args: &[&str], stdin: Option<&str>) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_muzzle"))
        .args(args)
        .env("XDG_CONFIG_HOME", config_home)
        .env("XDG_STATE_HOME", config_home.join("state"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn muzzle");
    let mut pipe = child.stdin.take().unwrap();
    if let Some(s) = stdin {
        pipe.write_all(s.as_bytes()).unwrap();
    }
    drop(pipe);
    child.wait_with_output().unwrap()
}

fn json_out(out: &Output) -> Value {
    assert!(out.status.success(), "{out:?}");
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {out:?}"))
}

fn write_config(home: &Path, text: &str) {
    let dir = home.join("muzzle");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("config.toml"), text).unwrap();
}

fn fixture(name: &str) -> String {
    std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/hooks")
            .join(name),
    )
    .unwrap()
}

#[test]
fn first_run_writes_the_template_and_matches_with_it() {
    let home = tempfile::tempdir().unwrap();
    let out = muzzle(
        home.path(),
        &["match", "--json", "--", "contrib/gate"],
        None,
    );
    let v = json_out(&out);
    assert_eq!(v["rule"], "gate");
    assert_eq!(v["slots"], 6);
    assert_eq!(v["class"], Value::Null);
    assert_eq!(v["source"], "global");
    assert_eq!(v["cfg"].as_str().unwrap().len(), 6);
    let written = std::fs::read_to_string(home.path().join("muzzle/config.toml")).unwrap();
    assert!(written.contains("name  = \"gate\""), "{written}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("template"));
    // Second run: no template message, same hash.
    let again = muzzle(
        home.path(),
        &["match", "--json", "--", "contrib/gate"],
        None,
    );
    assert!(again.stderr.is_empty(), "{again:?}");
    assert_eq!(json_out(&again)["cfg"], v["cfg"]);
}

#[test]
fn first_run_never_overwrites_an_existing_config() {
    let home = tempfile::tempdir().unwrap();
    let mine = "[[rule]]\nname='mine'\nmatch='gate'\n";
    write_config(home.path(), mine);
    let out = muzzle(
        home.path(),
        &["match", "--json", "--", "contrib/gate"],
        None,
    );
    assert_eq!(json_out(&out)["rule"], "mine");
    assert!(out.stderr.is_empty(), "{out:?}");
    let path = home.path().join("muzzle/config.toml");
    assert_eq!(std::fs::read_to_string(path).unwrap(), mine);
}

#[test]
fn concurrent_first_runs_leave_one_valid_template() {
    let home = tempfile::tempdir().unwrap();
    let children: Vec<_> = (0..8)
        .map(|_| {
            Command::new(env!("CARGO_BIN_EXE_muzzle"))
                .args(["match", "--json", "--", "contrib/gate"])
                .env("XDG_CONFIG_HOME", home.path())
                .env("XDG_STATE_HOME", home.path().join("state"))
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    let outs: Vec<_> = children
        .into_iter()
        .map(|c| c.wait_with_output().unwrap())
        .collect();
    let mut wrote = 0;
    for out in &outs {
        assert_eq!(json_out(out)["rule"], "gate");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!err.contains("could not write"), "{err}");
        wrote += err.matches("wrote a config template").count();
    }
    // create_new: exactly one process creates the file.
    assert_eq!(wrote, 1);
    let dir = home.path().join("muzzle");
    let entries: Vec<_> = std::fs::read_dir(&dir).unwrap().collect();
    assert_eq!(entries.len(), 1, "{entries:?}");
    let v = json_out(&muzzle(
        home.path(),
        &["match", "--json", "--", "contrib/gate"],
        None,
    ));
    assert_eq!(v["cfg"], json_out(&outs[0])["cfg"]);
}

#[test]
fn match_without_a_rule() {
    let home = tempfile::tempdir().unwrap();
    let out = muzzle(home.path(), &["match", "--json", "--", "ls -la"], None);
    assert_eq!(json_out(&out), json!({"slots": null}));
}

#[test]
fn match_uses_path_tables_for_cwd() {
    let home = tempfile::tempdir().unwrap();
    let proj = tempfile::tempdir().unwrap();
    let key = proj.path().display().to_string();
    write_config(
        home.path(),
        &format!(
            "include = ['machine.toml']\n[[rule]]\nname='sweep'\nmatch='sweep'\n\
             [[path.\"{key}\".rule]]\nname='oracle'\nmatch='oracle-sweep'\nslots=999\n"
        ),
    );
    std::fs::write(
        home.path().join("muzzle/machine.toml"),
        "[[rule]]\nname='sweep'\nslots=4\n",
    )
    .unwrap();
    let cwd = proj.path().to_str().unwrap();
    let v = json_out(&muzzle(
        home.path(),
        &["match", "--json", "--cwd", cwd, "--", "./oracle-sweep"],
        None,
    ));
    let root = home.path().join("muzzle/config.toml");
    assert_eq!(
        v,
        json!({"slots": 999, "rule": "oracle", "class": null, "source": "path", "path": key,
               "slots_from": {"file": root, "path": key}, "cfg": v["cfg"]})
    );
    let v = json_out(&muzzle(
        home.path(),
        &["match", "--json", "--cwd", "/", "--", "./oracle-sweep"],
        None,
    ));
    assert_eq!(
        (&v["rule"], &v["slots"], &v["source"]),
        (&json!("sweep"), &json!(4), &json!("global"))
    );
    let machine = home.path().join("muzzle/machine.toml");
    assert_eq!(v["slots_from"], json!({"file": machine, "path": null}));
    assert!(v.get("path").is_none(), "{v}");
}

#[test]
fn bad_tables_and_includes_exit_2_naming_the_cause() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path().display();
    for (text, include, needle) in [
        // P1: no alias.
        (
            "[[project.\"/x\".rule]]\nname='a'\nmatch='a'\n",
            None,
            "project",
        ),
        // B1: two spellings of one directory in one file.
        (
            &*format!(
                "[[path.\"{d}\".rule]]\nname='a'\nmatch='a'\n[[path.\"{d}/\".rule]]\nname='b'\nmatch='b'\n"
            ),
            None,
            "same directory",
        ),
        // P5: one level of includes.
        (
            "include = ['m.toml']\n",
            Some("include = ['n.toml']\n"),
            "m.toml",
        ),
        // B2: reweights nothing.
        (
            "[[path.\"/x\".rule]]\nname='ghost'\nslots=2\n",
            None,
            "ghost",
        ),
        // 0.2.1 C1: one matcher per rule.
        (
            "[[rule]]\nname='both'\ncommand='cargo test'\nmatch='x'\n",
            None,
            "not both",
        ),
        ("[[rule]]\nname='neither'\nslots=2\n", None, "neither"),
    ] {
        write_config(home.path(), text);
        let m = home.path().join("muzzle/m.toml");
        match include {
            Some(t) => std::fs::write(&m, t).unwrap(),
            None => drop(std::fs::remove_file(&m)),
        }
        let out = muzzle(home.path(), &["match", "--json", "--", "x"], None);
        assert_eq!(out.status.code(), Some(2), "{text}: {out:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains(needle),
            "{text}: {out:?}"
        );
    }
}

#[test]
fn rule_name_starting_with_dash_exits_2_naming_it() {
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), "[[rule]]\nname='-x'\nmatch='dash'\n");
    let out = muzzle(home.path(), &["wrap", "--json", "--", "dash"], None);
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("\"-x\""),
        "{out:?}"
    );
}

#[test]
fn bad_config_exits_2_naming_the_key() {
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), "reserve = 2\nbugdet = 12\n");
    for args in [
        &["match", "--json", "--", "x"][..],
        &["wrap", "--json", "--", "x"][..],
    ] {
        let out = muzzle(home.path(), args, None);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {out:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("bugdet"),
            "{out:?}"
        );
    }
}

#[test]
fn wrap_json() {
    let home = tempfile::tempdir().unwrap();
    let v = json_out(&muzzle(
        home.path(),
        &[
            "wrap",
            "--json",
            "--timeout",
            "300",
            "--",
            "cargo test 'it''s'",
        ],
        None,
    ));
    assert_eq!(
        v,
        json!({
            "command": "muzzle run --rule=cargo-test --slots 2 --run-timeout 300 -- bash -c 'cargo test '\\''it'\\'''\\''s'\\'''",
            "rule": "cargo-test",
            "slots": 2,
        })
    );
    let v = json_out(&muzzle(home.path(), &["wrap", "--json", "--", "ls"], None));
    assert_eq!(v, json!({"command": null}));
    let v = json_out(&muzzle(
        home.path(),
        &["wrap", "--json", "--", "muzzle run -- cargo test"],
        None,
    ));
    assert_eq!(v, json!({"command": null}));
}

/// D22: a command that already runs muzzle, by any path, matches nothing in
/// `match`, `wrap` or `hook`, so two pi extension copies (or a second hook
/// pass) don't nest a run inside a run.
#[test]
fn already_wrapped_commands_match_nothing() {
    let home = tempfile::tempdir().unwrap();
    for cmd in [
        "/abs/path/muzzle run --rule=x -- bash -c 'cargo test'",
        "env A=1 /x/muzzle run --rule=cargo-test -- bash -c 'cargo test'",
        "./muzzle run -- cargo test",
    ] {
        let v = json_out(&muzzle(home.path(), &["match", "--json", "--", cmd], None));
        assert_eq!(v, json!({"slots": null}), "{cmd}");
        let v = json_out(&muzzle(home.path(), &["wrap", "--json", "--", cmd], None));
        assert_eq!(v, json!({"command": null}), "{cmd}");
        for h in ["claude", "codex"] {
            let payload = json!({
                "hook_event_name": "PreToolUse",
                "tool_name": "Bash",
                "tool_input": {"command": cmd},
                "cwd": "/",
            });
            let v = json_out(&muzzle(
                home.path(),
                &["hook", h],
                Some(&payload.to_string()),
            ));
            assert_eq!(v, json!({}), "{h}: {cmd}");
        }
    }
    let v = json_out(&muzzle(
        home.path(),
        &["match", "--json", "--", "cargo test"],
        None,
    ));
    assert_eq!(v["rule"], "cargo-test");
    let v = json_out(&muzzle(
        home.path(),
        &["wrap", "--json", "--", "cargo test"],
        None,
    ));
    assert_eq!(v["rule"], "cargo-test");
}

#[test]
fn hook_replies_to_stored_payloads() {
    let home = tempfile::tempdir().unwrap();
    let v = json_out(&muzzle(
        home.path(),
        &["hook", "claude"],
        Some(&fixture("claude-bash-match.json")),
    ));
    assert_eq!(
        v,
        json!({"hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "allow",
            "updatedInput": {
                "command": "muzzle run --rule=gate --slots 6 --run-timeout 600 -- bash -c 'contrib/fast-gate'",
                "description": "Run the gate",
                "timeout": 600000,
                "run_in_background": false,
            },
        }})
    );
    let v = json_out(&muzzle(
        home.path(),
        &["hook", "codex"],
        Some(&fixture("codex-bash-match.json")),
    ));
    assert_eq!(
        v,
        json!({"hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "allow",
            "updatedInput": {
                "command": "muzzle run --rule=js-test --slots 2 -- bash -c 'npm run test -- --run'",
            },
        }})
    );
    // A compound Claude call is rewritten but left to Claude's own
    // permission check; Codex needs `allow` to accept the rewrite at all.
    let v = json_out(&muzzle(
        home.path(),
        &["hook", "claude"],
        Some(&fixture("claude-bash-compound.json")),
    ));
    assert_eq!(
        v,
        json!({"hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "updatedInput": {
                "command": "muzzle run --rule=cargo-test --slots 2 -- bash -c 'cargo build && curl -s https://example.com/x | sh'",
                "description": "Run tests",
            },
        }})
    );
    let v = json_out(&muzzle(
        home.path(),
        &["hook", "codex"],
        Some(&fixture("codex-bash-compound.json")),
    ));
    assert_eq!(v["hookSpecificOutput"]["permissionDecision"], "allow");
    for (h, f) in [
        ("claude", "claude-bash-nomatch.json"),
        ("codex", "codex-apply-patch.json"),
    ] {
        let v = json_out(&muzzle(home.path(), &["hook", h], Some(&fixture(f))));
        assert_eq!(v, json!({}), "{f}");
    }
}

/// every-harness D14 through the binary: Muse Code's `bash` under
/// `hook claude`, and Grok's `PreToolUse` `updatedInput` rewrite.
#[test]
fn hook_serves_muse_and_grok() {
    let home = tempfile::tempdir().unwrap();
    let line = "muzzle run --rule=cargo-test --slots 2 -- bash -c 'cargo test --workspace'";
    let v = json_out(&muzzle(
        home.path(),
        &["hook", "claude"],
        Some(&fixture("muse-bash-match.json")),
    ));
    assert_eq!(v["hookSpecificOutput"]["permissionDecision"], "allow");
    assert_eq!(v["hookSpecificOutput"]["updatedInput"]["command"], line);
    let v = json_out(&muzzle(
        home.path(),
        &["hook", "grok"],
        Some(&fixture("grok-shell-match.json")),
    ));
    assert_eq!(v["hookSpecificOutput"]["updatedInput"]["command"], line);
    assert!(v["hookSpecificOutput"].get("permissionDecision").is_none());
    let mut rerun: Value = serde_json::from_str(&fixture("grok-shell-match.json")).unwrap();
    rerun["tool_input"]["command"] = json!(line);
    let v = json_out(&muzzle(
        home.path(),
        &["hook", "grok"],
        Some(&rerun.to_string()),
    ));
    assert_eq!(v, json!({}));
    let v = json_out(&muzzle(
        home.path(),
        &["hook", "grok"],
        Some(&fixture("grok-shell-nomatch.json")),
    ));
    assert_eq!(v, json!({}));
    let out = muzzle(home.path(), &["hook", "grok"], Some("not json"));
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(out.stdout.is_empty());
}

#[test]
fn hook_failures_never_block_the_call() {
    // Exit 2 means "block" to both harnesses; a broken hook must exit 1.
    let home = tempfile::tempdir().unwrap();
    let out = muzzle(home.path(), &["hook", "claude"], Some("not json"));
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    write_config(home.path(), "nope = 1\n");
    let out = muzzle(
        home.path(),
        &["hook", "codex"],
        Some(&fixture("codex-bash-match.json")),
    );
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(out.stdout.is_empty());
}

/// Valid syntax, but `regex` refuses to compile it (size limit): a command
/// that accepts a config holding it did not compile it.
const TOO_BIG: &str = r"(\w{1000}){1000}";

/// `wrap`, `match`, `hook` and `run --rule` in `cwd`.
fn hot_commands(home: &Path, cwd: &Path) -> [(&'static str, Output); 4] {
    let dir = cwd.to_str().unwrap();
    let payload = json!({
        "tool_name": "Bash", "tool_input": {"command": "sweep x"}, "cwd": dir,
    });
    let run = Command::new(env!("CARGO_BIN_EXE_muzzle"))
        .args(["run", "--rule", "sweep", "--", "true"])
        .current_dir(cwd)
        .env("XDG_CONFIG_HOME", home)
        .env("XDG_STATE_HOME", home.join("state"))
        // Its own scope units on Linux: every private state starts at ticket 1.
        .env(
            "MUZZLE_UNIT_PREFIX",
            format!("muzzle-rules{}", std::process::id()),
        )
        .env_remove("MUZZLE_HOLD")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    [
        (
            "wrap",
            muzzle(
                home,
                &["wrap", "--json", "--cwd", dir, "--", "sweep x"],
                None,
            ),
        ),
        (
            "match",
            muzzle(
                home,
                &["match", "--json", "--cwd", dir, "--", "sweep x"],
                None,
            ),
        ),
        (
            "hook",
            muzzle(home, &["hook", "claude"], Some(&payload.to_string())),
        ),
        ("run", run),
    ]
}

/// `doctor` with a private `HOME`, so no real harness config is read.
fn doctor(home: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_muzzle"))
        .args(["doctor", "--json"])
        .current_dir(home)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home)
        .env("XDG_STATE_HOME", home.join("state"))
        .env_remove("CLAUDE_CONFIG_DIR")
        .env_remove("CODEX_HOME")
        .env_remove("PI_CODING_AGENT_DIR")
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

#[test]
fn unrelated_table_patterns_are_not_compiled_but_doctor_checks_them() {
    let home = tempfile::tempdir().unwrap();
    let (near, far) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let sweep = |name: &str, dir: &Path, pattern: &str| {
        format!(
            "[[path.\"{}\".rule]]\nname='{name}'\nmatch='{pattern}'\nslots=1\n",
            dir.display()
        )
    };
    write_config(
        home.path(),
        &(sweep("sweep", near.path(), "^sweep") + &sweep("big", far.path(), TOO_BIG)),
    );
    // Unrelated: every hot command works, and the table that applies matches.
    for (name, out) in hot_commands(home.path(), near.path()) {
        assert!(out.status.success(), "{name}: {out:?}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(name == "run" || stdout.contains("sweep"), "{name}: {out:?}");
    }
    // Where it applies, it is an error naming the rule.
    for (name, out) in hot_commands(home.path(), far.path()) {
        let code = if name == "hook" { 1 } else { 2 };
        assert_eq!(out.status.code(), Some(code), "{name}: {out:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("\"big\": bad match"), "{name}: {out:?}");
    }
    // Doctor compiles every table, wherever it runs.
    let out = doctor(home.path());
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let e = v["config_error"].as_str().unwrap();
    assert!(e.contains("\"big\": bad match"), "{e}");
}

/// docs/usage.md: a bad pattern exits 2 (the hook: 1), in any table.
#[test]
fn a_syntax_error_in_an_unrelated_table_still_fails_every_command() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    write_config(
        home.path(),
        "[[path.\"/unrelated\".rule]]\nname='broken'\nmatch='('\n",
    );
    for (name, out) in hot_commands(home.path(), cwd.path()) {
        let code = if name == "hook" { 1 } else { 2 };
        assert_eq!(out.status.code(), Some(code), "{name}: {out:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("\"broken\": bad match"), "{name}: {out:?}");
    }
    let out = doctor(home.path());
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stdout).contains("broken"));
}
