# Changelog

## Unreleased

Fixed:

- **`drop --kill` on orphaned claims:** it refused every ordinary kept or dead-muzzle claim, because the holder's pid is then the keeper's or a dead one. Holders now record the job's own processes, its scope and the boot they belong to (`job_procs`, `muzzle`, `unit`, `boot`; added `state.json` fields). Only those prove a group; one that reused the pgid, and a claim from another boot or an older muzzle, is refused with exit 125.
- **`drop --kill` keeps a claim whose job isn't gone:** it checks the whole group again before it frees the slots, so a process forked in a SIGTERM handler is killed too, or the claim stays and drop exits 125. A run in a systemd scope is ended through the scope, and its claim stays until the scope is empty. A container claim whose scope can't be stopped now stays too, instead of being dropped with a warning. When the keeper logs the run's end first, drop says `already released`.
- **`doctor` is read-only on a corrupt `state.json`:** it reports the corruption and exits 125 instead of moving the file aside and exiting 0.
- **Self-overlap refusals log capped slots:** the exit-76 run line and `--report` have the slots capped to the budget (D8), not a raw `--slots 999`, which `report` then showed as the rule's setting. `report` now takes the setting from the run that was admitted last, not from the one that ended last.
- **Final scope figures of kept runs:** the keeper records the larger of its last sample and systemd's final CPU and memory peak, also when it never took a sample.
- **Runs pruned after a month boundary:** the line goes to the archive of the month the run ended in, so `report` for that month finds it, also when a crash had torn that archive's last line.
- **`bench run --out`** refuses a directory that has its own `state`, `reports`, `runs.jsonl` or other bench output names, unless an earlier bench run made them. Results from a muzzle before this release lack the `.muzzle-bench` marker, so name a new directory or remove them once. Links under any of those names are refused, a second run in a directory still in use is too, and two runs started in the same second no longer share a default directory.
- **`bench probe --interval 1e30`** and a `bench run --speed` too small for the trace exit 2 instead of panicking.

## 0.5.5

Added:

- Pi extension: show live `muzzle` queue status in Pi's footer when non-empty (supporting remote
  hosts via `@mu-crew/remote-muzzle-status`) and show a cached re-config/re-tune advice banner.

Fixed:

- **Slow queue with many waiters (#7):** a waiter's (and a keeper's) 250 ms poll rewrites and fsyncs `state.json` only when it changed something, or when a holder's `seen_ms` is 1 s old. Every poll used to write under the lock, so with 50 waiters each lock wait and each slot handoff took seconds. An orphaned claim's CPU is sampled at most once a second for the same reason; an idle release still takes a fresh sample first. An `orphan_ttl` or `orphan_idle_s` under 4 s shortens its 1 s window, and at 2 s or less every poll writes or samples as before. A run whose muzzle was killed can now be recorded up to 1.25 s short while others wait (was 250 ms).

Changed:

- **Faster runlog scans (#6):** `muzzle status`, `doctor`, `report --since`, and Pi `unwatch()`
  avoid unnecessary full `runs.jsonl` scans (11× lower `status` CPU, 18.8× faster Pi `unwatch()`,
  2.87× faster `doctor`, 1.94× faster `report --since`).
- **Lazy path-table regex compilation (#8):** `wrap`, `match`, `hook` and `run` no longer compile the `match` patterns of `[path]` tables that don't apply at their cwd; they only check the syntax, so a bad pattern anywhere still exits 2. A pattern over the `regex` size limit in such a table is now reported by `doctor` alone. The config hash is unchanged.

## 0.5.4

Added:

- Multi-channel release packaging and automated publishing for Homebrew, Debian/Ubuntu APT, Arch Linux Pacman, and Fedora/EPEL Copr (plus release `.deb` packages and `docs/INSTALL.md`).

## 0.5.3

Fixed:

- **macOS sandbox liveness (#2):** treat `EPERM`/`EACCES` from `proc_pidinfo` as alive for queue, `status`, and `drop --dead` liveness (`proc::is_alive_or_unreadable`) while keeping pre-signal checks strict; clear `errno` before `proc_listpids`/`proc_listallpids` so denied listings return an error instead of an empty group; make `drop --kill` refuse on a group-listing error; clear `orphan_*` clocks when a holder is seen alive again.
- **Stored budget preservation on `slots =` edits (#3):** keep `state.budget` on queue polls, `--grace` promotions, and `status` (`State::current_budget`) so older waiters and grace runs do not write stale startup `slots =` values back over a newer run's budget (D17a).

## 0.5.2

Fixed:

- Keep the shell lexer cursor in bounds at EOF and cap nested command-substitution depth.

## 0.5.1

Added:

- Nix package installs the `pi` extension and skill into `share/pi/muzzle`, so `pi install <profile>/share/pi/muzzle` needs no npm.

## 0.5.0

Changed:

- **Grok Build replaces cursor-agent.** `muzzle hook grok` handles Grok's
  `PreToolUse` hook (`run_terminal_command` / `Bash` / `Shell`) with
  `hookSpecificOutput.updatedInput`, and `muzzle init` writes the grouped
  hook entry into `$GROK_HOME/hooks/hooks.json` (default
  `~/.grok/hooks/hooks.json`).
- **Nix flake & CI.** Added `flake.nix` for NixOS / nix-darwin installs and
  consolidated CI onto Nix.

## 0.4.2

Changed:

- **cursor-agent hook rewrites in place** (D23, every-harness D14).
  `muzzle hook cursor` now answers Cursor's `preToolUse` (`tool_name == "Shell"`)
  with `{"updated_input": {"command": "muzzle run …"}}` instead of denying calls
  on `beforeShellExecution` and forcing an agent retry. Positive
  `tool_input.timeout` (ms) is forwarded as `--run-timeout`, `permission` is
  omitted so Cursor's own permission and sandbox checks still run, and legacy
  `beforeShellExecution` payloads fail open (`{}`).
- **`muzzle init` migrates Cursor to `preToolUse`.** `muzzle init` now
  installs `{"matcher": "^Shell$", "command": "muzzle hook cursor"}` under
  `hooks.preToolUse` in `~/.cursor/hooks.json` (anchored so `WriteShellStdin`
  does not match), removes old `beforeShellExecution` entries, and flags
  missing or wrong matchers as drift in `muzzle doctor`.

## 0.4.1

Fixed:

- **pi extension under mule.** In a `pi --mule` workspace the extension no
  longer wraps bash with the local binary, which made every remote call exit
  127. mule sets the `Symbol.for("@mu-crew/remote-bash")` marker on
  `globalThis` and wraps with the remote host's muzzle itself. New:
  `MUZZLE_PI=0` turns the extension off.
- **Orphan run records.** A still-held claim that admission pruned as an
  orphan (idle or past its TTL) after a gap in polls, such as across a laptop
  sleep, recorded a too-short `ran_s`. It now ends at the prune time.

## 0.4.0

Added:

- **Heredoc & throwaway-script inspection** (H1–H3):
  - Executed shell heredocs and here-strings (`bash <<'EOF'`, `sh <<< …`,
    and `cat`/`tee` write-then-execute chains) are parsed into command heads
    and matched against configured rules. Non-executed heredocs stay
    unclaimed.
  - Local shell script files (`bash /tmp/x.sh`, `./check.sh`, `source`,
    tracking `cd`) are safely read (`O_NONBLOCK | O_NOFOLLOW` + `fstat`,
    16 KiB/file, 8 files / 64 KiB cap, `(dev, ino)` cycle guard) and matched.
  - Throwaway `python3` / `node` scripts (`-c`/`-e`, local files, stdin
    heredocs) with subprocess or test-harness signals match the tuned rule
    they invoke (3-token window, e.g. `subprocess.run(["cargo", "test"])`)
    or the built-in `script-heavy` rule (`script_slots`, default 2; `0`
    disables). Plain file-edit scripts stay unclaimed.
  - Claude Code's hook never auto-allows a body-inspected match.
- **Retroactive `--grace` slot accounting** (H4):
  - `muzzle run --grace <S> [--grace-cpu <C>]` starts unmatched commands
    immediately with no upfront lock/write, tracks monotonic per-member CPU,
    and promotes heavy runs into `state.json` + `runs.jsonl` as
    `unmatched-heavy` without `SIGSTOP`. Inner `muzzle run` calls are not
    swallowed as nested by a grace holder.
  - Opt-in `muzzle wrap --with-grace` (with a light-command allowlist;
    Claude/Codex/Cursor hooks untouched) and pi extension support
    (`grace_s`, `grace_cpu_s`, `grace_max_slots`, `MUZZLE_GRACE`).

## 0.3.3

Fixed:

- Platform npm packages (`@mu-crew/muzzle-{linux-x64,linux-arm64,darwin-arm64}`)
  now run a `prepublishOnly` check that refuses to publish unless `bin/muzzle`
  exists, is non-empty, and is executable, blocking empty manual publishes
  (0.3.2 shipped `darwin-arm64` without its binary).

## 0.3.2

Added:

- **Different-PID deadlock & orphan-hold guards** (G1–G6):
  - **Orphan idle release & TTL (G1):** orphaned (`kept` or dead-muzzle)
    holders release their slot claim without killing surviving processes
    after `orphan_idle_s` (default 120 s) below 1% of one core with no new
    members (`killed: "orphan-idle"`), or unconditionally after
    `orphan_ttl` (default 600 s, `killed: "orphan-ttl"`).
  - **Same-caller overlap guard (G2):** non-nested calls from the same
    caller (`TMUX_PANE`, else `MU_AGENT_NAME` + cwd/repo) warn at t=0 when
    holding slots and fail fast with exit **76** (`SELF_OVERLAP`, logging
    `killed: "self-overlap"`) when blocked by their own orphaned slots
    (`--allow-concurrent` / `allow_concurrent` opt-out).
  - **Status & queue visibility (G3):** `status --json` adds `ticket`,
    `state` (`"live" | "kept" | "dead-muzzle"`), `orphan_s`, and `procs`
    (up to 8 members for non-live holders); human `status` and `queued`
    lines tag `[dead]`/`[kept]` holders.
  - **`muzzle drop` (G4):** clear wedged claims (`<ticket>`, `--dead`,
    `--agent`, `--kill` with `(pid, start)`-verified termination outside
    the state lock, `--force` for live holders; logs `killed: "dropped"`).
  - **Default queue timeout (G5):** `queue_timeout` in `config.toml` and
    `MUZZLE_QUEUE_TIMEOUT` in the environment (`--no-timeout` or `none`
    disables; `--timeout 0` keeps try-once behaviour).
  - **Docs & skill (G6):** updated `README.md`, `docs/usage.md`, and
    `npm/muzzle/skills/muzzle/SKILL.md`.

Fixed:

- 0.3.1 platform packages shipped without the binary. `scripts/check-pack.js`
  now fails the release before any publish unless each platform package's
  `npm pack` lists an executable `bin/muzzle`.

## 0.3.1

Added:

- **Process launches per run** (0.3.1 spec L1–L4). `runs.jsonl` gains
  `procs`: the processes seen in the job's process group, sampled every
  20 ms on macOS and 250 ms on Linux, a lower bound. On hosts where a
  launch is expensive, `cores` misses that cost, and this is the figure
  that shows it. `report` and `--by repo` show `procs/s p50/p90` after
  cores, and `--json` adds `procs_per_s`. Suggestions don't use it yet;
  `recipes/tune.md` says how to read it.
- usage.md: size a tool's own worker pool from `MUZZLE_SLOTS` (vitest
  `maxWorkers`, pytest-xdist `-n`, ninja, jest, go test), since a claim
  can't cap a tool that picks its own worker count.

Changed:

- Release binaries are built with fat LTO, one codegen unit and stripped
  symbols, about a third smaller (macOS arm64: 5.29 -> 3.43 MB). A panic
  backtrace from a release binary no longer names functions.

## 0.3.0

Added:

- **cursor-agent and Muse Code** (mu's every-harness spec D14).
  `muzzle hook cursor` answers cursor-agent's `beforeShellExecution`: it
  can't rewrite, so a matched command is denied with a reason that ends in
  the exact `muzzle run …` line, and the rerun of that line passes.
  `muzzle hook claude` also serves Muse Code, whose shell tool is `bash`:
  `timeout_ms` becomes `--run-timeout`, and path rules follow `workdir`
  (`/workspace` and relative paths resolved as Muse does). Snippets and
  derived payloads in `docs/harnesses/` and `tests/fixtures/hooks/`.
- **`muzzle init`** writes muzzle's hook entry into each harness's settings
  file (`~/.claude/settings.json`, `~/.codex/hooks.json`,
  `~/.cursor/hooks.json`, the `hooks` key of `~/.config/muse/settings.json`)
  for each harness whose config directory exists; `--hooks LIST|all`
  writes others. The files are shared with mu, murmur, museum and the
  user, so muzzle touches only handlers whose command starts
  `muzzle hook` (a `muzzle run` gate in a hook is the user's), keeps every other key in place and in order, and leaves a file
  already right untouched: a second run changes nothing (every-harness
  D13). codex hooked inline in `config.toml` gets no second entry. `muzzle doctor` checks the same plan: a new `hook entries` line,
  `hook_entries` in `--json`, and a warning naming `muzzle init` on drift.
  It also warns when Muse Code has a muzzle entry and `XDG_CONFIG_HOME`
  moves the config: Muse runs hooks without that variable, so its
  `muzzle hook claude` reads `~/.config/muzzle/config.toml` instead,
  unless `~/.config/muzzle` links to the moved directory.
- **`status --json` names each entry's pid and pane.** Waiters gain `pid`
  and `pane`, holders `pane`: the `$TMUX_PANE` the run started from, or
  null. A worker queued here fires no harness hook, so mu reads these to
  report it waiting rather than stalled (every-harness D14). `state.json`
  stores `pane` only when set.

## 0.2.5

Spec: D7a in `docs/specs/2026-10-29-muzzle.md`.

Changed:

- **The default budget is 1.5 slots per core.** budget = floor(cores ×
  `overcommit`) − `reserve`, with a new `overcommit` key defaulting to 1.5,
  so 16 cores give 22 slots instead of 14. A slot claims a job's peak
  parallelism, and jobs hold it for only part of their run: in the
  high-load replays one slot per core left load1 at ~9 of 16 cores and
  finished 40–49% fewer jobs per hour than no muzzle, while 24 slots
  (1.5× cores, no reserve) cut that to 13% with `git status` p95 under
  10 ms, and 20 slots to 23% (`docs/eval/2026-11-muzzle-v1.md`). The new
  default's 22 lies between the two; no run measured it. `overcommit = 1.0`
  gives the 0.2.4 budget back; an explicit `slots =` still overrides both. Memory caps are
  unchanged (RAM / cores per slot). A stored budget in `state.json` keeps
  applying until the file has been idle for an hour (D17a).
- **Every config hash changes** on upgrade: the effective `overcommit` is
  part of it (D28), so `report --compare` splits 0.2.4 and 0.2.5 runs.

Added:

- `overcommit` in `status --json` and `doctor --json`, and in their text
  (`16 cores × 1.5, reserve 2`).

## 0.2.4

Added:

- **A queued run shows on the terminal tab.** While `muzzle run` waits, it
  reports OSC 7501 program status (`working`, `queued 2/3 for 6 slots,
  14/14 held`) under the record id `muzzle`, and clears it on admission or
  when it gives up. It writes to `/dev/tty`, and only when `TERM_PROGRAM`
  names a terminal known to support the protocol (Rex today). New
  `--status FILE` keeps FILE holding the current report instead, for a
  harness with no terminal: the pi extension passes it and forwards changes
  to pi's own output under `muzzle/<n>`, in the TUI of a supporting
  terminal only. Inside tmux nothing is reported: a pane's `TERM_PROGRAM`
  is `tmux`, and tmux drops OSC 7501 unless it is wrapped in passthrough.

## 0.2.3

Spec: `docs/specs/2026-10-31-slow-status.md`.

Added:

- **`status` shows slow jobs.** A holder is slow once it has run longer
  than the p90 of its `(repo, rule)`'s last 50 clean runs (given at least
  10) and at least 60 s; a waiter once queued 30 s. `status --json` adds
  `typical_s` and `slow` per holder, `slow` per waiter, and top-level
  `slow_holders` and `slow_waiters`. Typical times come from the live
  `runs.jsonl` only, read when someone holds slots.

## 0.2.2

Fixes from a review panel (2026-10-30). Spec notes dated 2026-10-30 in
`docs/specs/2026-10-29-muzzle.md` and R5 amendments in
`docs/specs/2026-10-30-command-rules.md`.

Changed:

- **`muzzle hook claude` allows far less.** The raw command text must be
  plain words first: `A-Z a-z 0-9 _ . / : = , + @ % -` separated by single
  spaces. No quotes, `$`, braces, redirections, backslashes, tabs or
  newlines. Then every word must be on an allowlist: prefixes and their
  options, assignment names, the program, and per program every option,
  value, positional and word after `--`. Prefixes must be bare or live in
  `/usr/bin` or `/bin`. `env -C/-S/-a/-P` and abbreviations, glued
  code-naming options (`--config=`, `-C/dir`, `--prefix=`), `cargo +/path`,
  assignments such as `CARGO_TARGET_*_RUNNER=`, `PATH=` and
  `NODE_OPTIONS=`, and any word after `npm test` no longer auto-allow.
  Bare `time` (bash's keyword) takes only `-p`. Commands that used to
  auto-allow and now prompt include `cargo build 2>&1`, anything quoted,
  `vitest run <file>`, `npm run test -- <args>` and `contrib/gate <args>`.
  They are still wrapped. Several of these bypasses were already in
  0.2.1.
- **A non-leader job that stops for the terminal is ended.** muzzle prints
  a `muzzle:` hint, ends the job (SIGTERM, then SIGKILL after 10 s), frees
  the slots and exits 128 + the signal (149 for SIGTTIN, 150 for SIGTTOU).
  Before, it hung and kept the slots. muzzle never takes the terminal.
- **Once the command has ended, muzzle exits with its code** even if a
  later step fails: `--report` write, `runs.jsonl` append, keeper handoff,
  release save. The error goes to stderr. Before, these exited 125.
- `report` under config `slots =` sizes RAM per slot from this host and
  caps suggestions at `slots`. Plain `report` reads `slots =` from an
  existing config, silently, and never writes the template.
- `bench run` results gain `matched_wait_s` and `matched_run_s`, which
  leave out unmatched calls (D35). The existing fields are unchanged.

Fixed:

- An error after the keeper took over no longer frees the claim while the
  job runs, and the keeper's `runs.jsonl` line is no longer lost (D16).
- A failing `runs.jsonl` append no longer wedges the queue: waiters warn,
  prune and admit. The append now comes after the state save, so a
  failed save no longer duplicates the line.
- `nohup muzzle run …` and `trap '' HUP` work: signals the caller ignores
  stay ignored for muzzle and the job.
- A nested `--run-timeout` now reaches the nested job's descendants. On
  Linux that includes orphans in the outer claim's group, but not
  `setsid` daemons. Before, only the direct child was signalled.
- A non-leader job is recorded with its process group as it spawns, so a
  SIGKILLed muzzle can't lose the claim while waiting for the lock.
- `--timeout`/`--run-timeout` values too large for a duration exit 2
  instead of panicking.
- The shell reader finds the script in `bash -o pipefail -c …`, `-O` and
  `--rcfile`, and lexes `$'…'` quotes. Rules and container detection
  missed these in 0.2.1. One-dash long options (`bash -login -c`) and
  zsh's glued `-o<name>` keep working.
- `doctor` under `slots =` shows this host's cores and RAM per slot. Its
  runs-log count counts parseable runs. `report` honours the D17a budget
  expiry.
- Docs: the skill on nested runs and `cd repo && muzzle run` (it leads
  only on bash 4.4 or later, not macOS `/bin/bash`), harness exit codes,
  `linuxpc-config-021.toml` for command rules, the AGENTS.md layout, and
  spec §Architecture 4.4 on the leader's SIGINT/SIGQUIT. Also two
  documented limits: a terminal stop under `timeout` without
  `--foreground` goes unseen, and so does a nested-timeout orphan on
  macOS.
- Tests: a nesting regression fails instead of hanging, new tests cover
  D11 across classes and SIGINT while queued, timing bounds hold under
  load and pin D18 and the heartbeat, the container-scope test no longer
  flakes, and SIGINT tests survive an inherited ignore.

## 0.2.1

Rules that match command words (spec
`docs/specs/2026-10-30-command-rules.md`). Additive: every
0.2.0 config still loads.

- **`command` rules.** `command = "cargo test"` or a list of them names a
  program and its subcommand words. muzzle tokenises the shell text and
  matches the program in command position: after `;`, `&&` and `|`, in
  `$( )`, inside `bash -c '…'`, past assignments, `env`, `timeout`, `nice`,
  `nohup`, and through `npx`, `uv run`, `mise exec --`, `flock` and
  container entry (`distrobox enter … --`, `toolbox run`,
  `podman|docker exec`). Option words are skipped (`cargo +nightly test`
  matches `cargo test`), a word ending in `*` matches by prefix, a
  `$VAR` program is stepped over, and a script's arguments are tried as
  commands. Quoted arguments, heredocs and comments never match, so polls
  such as `pgrep -f 'contrib/gate'` claim nothing.
- `match = '<regex>'` stays, as the escape hatch. A rule sets exactly one
  of `command` and `match` (both, or neither on a new rule, exits 2); in a
  path table or include, setting either replaces the inherited one.
- The config hash covers `command` (whitespace normalised, a single string
  as a one-element list). Switching a rule between `command` and `match`
  changes the hash.
- The template, the new `bench/linuxpc-config-021.toml`, the skill,
  `tune.md`, README and usage use `command` rules
  (`bench/linuxpc-config.toml` stays the v1 snapshot).

Changed:

- **`muzzle hook claude` approves fewer calls.** For a `command` rule it
  sends `allow` only when the one simple command's own word is the rule's
  program (or `./` plus it) followed by its subcommand words. A program
  path elsewhere (`/tmp/evil/cargo`) and a match through a wrapper,
  container, script or variable are wrapped but left to Claude's
  permission check. **`npx vitest run` loses auto-allow**, as do
  `mise exec -- …` and `distrobox enter … -- …`. The hook's form also
  skips no option arguments, so `cargo -C <dir> test`,
  `cargo --config '…runner=…' test` and `npm --prefix <dir> test` are
  wrapped but not auto-allowed.
- A `command` pattern's program can't contain `*` (exit 2): a prefix
  program would match, and auto-allow, any program.

## 0.2.0

Per-repo weights, a shared config with a machine file, and a run log that
keeps its history (spec `docs/specs/2026-10-30-paths.md`).

**BREAKING.** There is no migration and no compatibility shim:

- `[project."<glob>"]` tables are removed. They are now an unknown key and
  exit 2. Use `[path."<dir>"]` tables.
- `match --json` no longer has `"source": "project"` or the `"project"`
  field. `source` is `"global"` or `"path"`, with `"path"` (the nearest
  table that touched the rule) and `"slots_from"` (`{"file", "path"}`).
- The config hash is version 2, computed over the merged config. Every
  0.2 hash differs from every 0.1 hash, so `report --compare` splits at
  the upgrade.

Added and changed:

- `[path."<dir>"]` tables apply to the repo a command runs in (its main
  checkout, so all worktrees share them) and cascade from the outermost
  directory to the nearest. An entry with a known name changes only the
  fields it sets; a new name is a new rule. `enabled = false` turns a rule
  off below a directory.
- `include = ["machine.toml"]` in the root file merges per-machine files.
  A missing include is skipped; `doctor` lists each as `found` or
  `not found`, with the number of path tables.
- `report --by repo` gives rows per rule and repo, with the slots the
  current config gives that repo and the file and table they come from.
- `runs.jsonl` is no longer pruned after 30 days. Each month, and past
  16 MB, it rotates into a `runs-YYYY-MM.jsonl.gz` archive kept forever;
  `report` reads the archives, and `doctor` shows them and warns when
  they grow past 256 MB.
- Run lines record `load1` and `held` at admission, and `report` shows
  `unclaimed load: p50, p90` once 20 runs carry them: a rough figure for
  load outside muzzle's claims.
- The skill says to wrap a script that runs builds or tests as a whole,
  and `tune.md` covers path tables, includes, `--by repo` and the
  unclaimed-load figure.

Fixed:

- A holder killed outright (muzzle and keeper gone) used to record `ran_s`
  up to the moment a later run pruned it (75 s for a 20 s job). Holders now
  write a heartbeat, so `ran_s` ends at the last time the job was seen
  alive (within about 2 s). These lines were already left out of report
  figures; the log is now accurate too.
- `bench/check-trace` never echoes an unknown key, its value or a file
  name in its errors, because CI logs are public. Symlinks under
  `bench/traces` are refused, in CI mode and by the pre-commit hook.
- The npm shim prints one stderr line when `execve` fails and it falls
  back to spawn, instead of failing silently: a group kill may leak the job
  in that mode.
- CI runs the npm package and extension tests on macOS as well as Linux.

Internal: the large modules (`run`, `report`, `doctor`, `rules/config`,
`bench/replay`) are split into submodules, with no change in behaviour.

## 0.1.2

- `wrap`, `match` and `hook` leave a command that already runs muzzle
  alone by its first command word's basename, so `/abs/bin/muzzle run …`,
  `./muzzle run …` and `env A=1 muzzle run …` are no longer wrapped again
  (spec D22). Before, only a literal `muzzle ` prefix was.
- The pi extension registers once per pi process. With both the pi package
  and `-e <extension>` loaded, every bash call was wrapped twice and got
  two result lines and two `muzzle` entries.

## 0.1.1

- Runs record `repo`, the canonical path of the repo's main checkout
  (git or jj; every worktree and workspace maps to the same path), or
  `null` outside a repo (spec D27a). It is an added field in `runs.jsonl`,
  `--report` and `status --json` holders. It is found by reading files,
  never by running git or jj. 0.1.1 only records it; per-repo reports come
  later.

## 0.1.0

First release: per-host admission for heavy commands, with a run log that
tunes itself (spec `docs/specs/2026-10-29-muzzle.md`). Linux and macOS.

- `muzzle run` queues a command for a weighted share of the host's slot
  budget (logical cores minus a reserve). Two classes, `high` ahead of
  `normal`, strict first-come, first-served within a class. No daemon: the
  queue is one locked `state.json`, and every waiter prunes dead entries.
- The claim sets `CARGO_BUILD_JOBS`, `RUST_TEST_THREADS`, `MAKEFLAGS` and
  `MUZZLE_SLOTS`. On Linux with a systemd user manager the job runs in a
  scope with a memory cap and CPU weight sized to the claim; elsewhere
  admission is advisory.
- A claim lasts as long as the job's process group. A background job keeps
  its slots through a detached keeper. Nested runs claim nothing.
- `--run-timeout` counts from admission (exit 124); `--timeout` gives up
  while queued (exit 75).
- Container gates (`distrobox enter`, `podman exec`, `toolbox run`,
  `docker exec`) are admission only, recorded `enforced: false`, and hold
  their slots until the container job exits.
- Every admitted run appends to `runs.jsonl`. `muzzle report` shows machine
  figures (utilisation, blocked-idle, CPU efficiency), per-rule rows and a
  suggested weight, and `--compare` puts two periods side by side.
- `muzzle match`, `muzzle wrap` and `muzzle hook claude|codex` do the
  matching and rewriting for integrations. `status` and `doctor`, with
  `--json`.
- `muzzle bench run` replays a trace without and with muzzle, synthetic or
  real; `muzzle bench probe` samples interactive latency.
  `bench/from-museum` and `bench/check-trace` make and check traces.
- npm package `@mu-crew/muzzle`: the binary, a pi extension that wraps
  matching bash calls, and the `muzzle` skill with recipes for tuning,
  benchmarking and harnesses. Tested hook snippets for Claude Code and
  Codex; an untested opencode example.
