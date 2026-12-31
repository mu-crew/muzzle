//! `~/.config/muzzle/config.toml` and its includes: parsing, merging,
//! validation, template and hash. What applies at a cwd is
//! [`super::resolve`].
//!
//! Spec 0.2 (`docs/specs/2026-10-30-paths.md`): P1 path tables,
//! P5 includes, P6 budget keys, P7 hash, B1 key identity, B2 validation,
//! B5 read errors. v1: D8 (slots default 1, capping is admit's job).

mod hash;
mod keys;
mod layer;
mod template;

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::cli::Class;
use crate::rules::heads::Matcher;
pub(crate) use keys::canonical_prefix;
use keys::expand_tilde;
use layer::{Layer, parse_layer};
pub use template::TEMPLATE;
use template::write_template;

/// D7: default reserve 2.
pub const DEFAULT_RESERVE: u32 = 2;
/// D7a (0.2.5): slots claim a job's peak parallelism, which it holds for
/// only part of its run, so the budget overcommits the cores. At 1.0 the
/// budget filled while load1 p50 sat at ~9 of 16 cores; 24 slots (1.5x 16
/// cores, no reserve) cut the lost throughput from 40% to 13% and 20 slots
/// to 23% (docs/eval/2026-11-muzzle-v1.md §2b, §2c). The default gives 22
/// on 16 cores, between the two.
pub const DEFAULT_OVERCOMMIT: f64 = 1.5;

/// G1: seconds an orphaned group may show no activity before its claim is
/// released; 0 disables.
pub const DEFAULT_ORPHAN_IDLE_S: u64 = 120;
/// G1: seconds after which an orphaned claim is released regardless; 0
/// disables.
pub const DEFAULT_ORPHAN_TTL: u64 = 600;
pub const DEFAULT_SCRIPT_SLOTS: u32 = 2;
pub const DEFAULT_GRACE_CPU_S: f64 = 1.0;
pub const DEFAULT_GRACE_MAX_SLOTS: u32 = 4;
/// D7a: `overcommit` must lie in this range.
pub const OVERCOMMIT_RANGE: std::ops::RangeInclusive<f64> = 1.0..=4.0;

/// D7, D7a: the budget a host reads from its cores, before any explicit
/// `slots =` (D17a decides between that, this and the stored one).
pub fn budget_for(cores: u32, reserve: u32, overcommit: f64) -> u32 {
    ((f64::from(cores) * overcommit).floor() as u32).saturating_sub(reserve)
}

/// Errors callers switch on: everything here is "bad config", exit 2
/// (spec §Exit codes), except a file that exists but can't be read (B5).
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("{path}: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    /// TOML syntax, a wrong type, or an unknown key; toml's message names
    /// the key and its line.
    #[error("{path}: {message}")]
    Parse { path: PathBuf, message: String },
    #[error("{path}: {message}")]
    Invalid { path: PathBuf, message: String },
}

/// Which path tables' `match` patterns loading compiles. The global list's
/// always are, and a pattern left out is still syntax-checked.
#[derive(Debug, Clone, Copy)]
pub(super) enum Compile<'a> {
    All,
    /// Those that apply at this target (P2); `None` is no table.
    At(Option<&'a Path>),
}

impl Compile<'_> {
    fn includes(self, canonical: &Path) -> bool {
        match self {
            Compile::All => true,
            Compile::At(target) => applies(canonical, target),
        }
    }
}

/// P2: whether the table at `canonical` applies at `target`. `starts_with`
/// compares whole components: `crew` is not an ancestor of `crewmate`.
pub(super) fn applies(canonical: &Path, target: Option<&Path>) -> bool {
    target.is_some_and(|t| t.starts_with(canonical))
}

/// One rule entry with only the fields it sets (P3), merged field by field
/// when a later file names it again (P5).
#[derive(Debug, Clone)]
pub struct Entry {
    pub name: String,
    /// `command` or `match` (C1): one field, so either replaces the other.
    pub matcher: Option<Matcher>,
    pub slots: Option<u32>,
    pub class: Option<Class>,
    pub enabled: Option<bool>,
    /// The first file that defined this entry: B2 messages.
    pub file: PathBuf,
    /// The files that last set the matcher and `slots` (P8).
    pub match_from: Option<PathBuf>,
    pub slots_from: Option<PathBuf>,
}

impl Entry {
    /// P3 merge: every field `other` sets replaces this one's.
    fn merge(&mut self, other: Entry) {
        if other.matcher.is_some() {
            self.matcher = other.matcher;
            self.match_from = other.match_from;
        }
        if other.slots.is_some() {
            self.slots = other.slots;
            self.slots_from = other.slots_from;
        }
        if other.class.is_some() {
            self.class = other.class;
        }
        if other.enabled.is_some() {
            self.enabled = other.enabled;
        }
    }
}

/// A `[path."<dir>"]` table, merged across files (B1).
#[derive(Debug, Clone)]
pub struct Table {
    /// As written in the first file that defines the table: what displays
    /// show (B1).
    pub key: String,
    /// Its identity (B1): `~` expanded, canonicalised when it exists, else
    /// normalised lexically (P1).
    pub canonical: PathBuf,
    pub entries: Vec<Entry>,
}

#[derive(Debug, Clone)]
pub struct Config {
    /// The root file.
    pub path: PathBuf,
    pub reserve: u32,
    /// D7a: the factor on the cores before the reserve.
    pub overcommit: f64,
    /// An explicit budget, overriding `reserve` and `overcommit` (D7, D17a).
    pub slots: Option<u32>,
    /// G1 (default 120, 0 disables).
    pub orphan_idle_s: u64,
    /// G1 (default 600, 0 disables).
    pub orphan_ttl: u64,
    /// G5: default queue wait in seconds; `None` waits indefinitely.
    pub queue_timeout: Option<f64>,
    /// G2: queue behind an own orphaned claim instead of exiting 76.
    pub allow_concurrent: bool,
    /// H3: slots of the built-in `script-heavy` rule (default 2, 0 disables).
    pub script_slots: u32,
    /// H4: default `--grace` seconds for `wrap --with-grace`; `None` is off.
    pub grace_s: Option<f64>,
    /// H4: CPU-seconds that promote a grace run (default 1.0).
    pub grace_cpu_s: f64,
    /// H4: cap on a promoted grace claim (default 4).
    pub grace_max_slots: u32,
    /// The global list, root then includes merged in (P5).
    pub global: Vec<Entry>,
    /// Sorted by canonical key, so an ancestor comes before its
    /// descendants (`PathBuf` orders by component).
    pub tables: Vec<Table>,
    includes: Vec<(PathBuf, bool)>,
}

/// `$XDG_CONFIG_HOME/muzzle/config.toml`, else `~/.config/muzzle/config.toml`
/// on every platform: the spec names that path, and `directories` would put
/// it under `~/Library` on macOS.
pub fn path() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".config"));
    base.join("muzzle").join("config.toml")
}

pub(crate) fn home() -> PathBuf {
    directories::BaseDirs::new()
        .map(|d| d.home_dir().to_path_buf())
        .unwrap_or_else(|| PathBuf::from("/"))
}

/// Merge `entries` into `into` by name; new names are appended.
fn merge_entries(into: &mut Vec<Entry>, entries: Vec<Entry>) {
    for e in entries {
        match into.iter_mut().find(|d| d.name == e.name) {
            Some(d) => d.merge(e),
            None => into.push(e),
        }
    }
}

impl Config {
    /// Load the config at [`path`] with its includes, writing the template
    /// first when the root is missing. A template that can't be written is
    /// a warning: muzzle continues with its defaults.
    pub fn load() -> Result<Config, ConfigError> {
        Self::load_from(&path())
    }

    /// [`Config::load`] for a command that only matches in `cwd`, which is
    /// what every `wrap`, `hook` and `run` does: the patterns of tables that
    /// don't apply there are syntax-checked, not compiled
    /// ([`super::pattern`]). Without a `cwd`, no table applies.
    pub fn load_at(cwd: Option<&Path>) -> Result<Config, ConfigError> {
        let target = cwd.map(super::resolve::target_of);
        Self::load_with(&path(), Compile::At(target.as_deref()))
    }

    /// Every pattern compiled, so every bad one is an error.
    pub fn load_from(path: &Path) -> Result<Config, ConfigError> {
        Self::load_with(path, Compile::All)
    }

    fn load_with(path: &Path, compile: Compile) -> Result<Config, ConfigError> {
        match std::fs::read_to_string(path) {
            Ok(text) => Self::parse_with(&text, path, compile),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                match write_template(path) {
                    Ok(()) => {
                        eprintln!("muzzle: wrote a config template to {}", path.display())
                    }
                    // Another muzzle's first run won the race: it wrote the
                    // template and said so.
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(e) => eprintln!("muzzle: could not write {}: {e}", path.display()),
                }
                Self::parse_with(TEMPLATE, path, compile)
            }
            Err(source) => Err(ConfigError::Read {
                path: path.to_path_buf(),
                source,
            }),
        }
    }

    /// Parse the root file's text, read its includes (relative to `path`'s
    /// directory), merge them in and validate the result (P5, B2).
    pub fn parse(text: &str, path: &Path) -> Result<Config, ConfigError> {
        Self::parse_with(text, path, Compile::All)
    }

    pub(super) fn parse_with(
        text: &str,
        path: &Path,
        compile: Compile,
    ) -> Result<Config, ConfigError> {
        let mut root = parse_layer(text, path, compile)?;
        let mut cfg = Config {
            path: path.to_path_buf(),
            reserve: DEFAULT_RESERVE,
            overcommit: DEFAULT_OVERCOMMIT,
            slots: None,
            orphan_idle_s: DEFAULT_ORPHAN_IDLE_S,
            orphan_ttl: DEFAULT_ORPHAN_TTL,
            queue_timeout: None,
            allow_concurrent: false,
            script_slots: DEFAULT_SCRIPT_SLOTS,
            grace_s: None,
            grace_cpu_s: DEFAULT_GRACE_CPU_S,
            grace_max_slots: DEFAULT_GRACE_MAX_SLOTS,
            global: Vec::new(),
            tables: Vec::new(),
            includes: Vec::new(),
        };
        let includes = root.include.take().unwrap_or_default();
        cfg.layer(root, path)?;
        let base = path.parent().unwrap_or(Path::new("."));
        for inc in includes {
            let p = base.join(expand_tilde(&inc));
            let found = match std::fs::read_to_string(&p) {
                Ok(text) => {
                    let layer = parse_layer(&text, &p, compile)?;
                    if layer.include.is_some() {
                        return Err(ConfigError::Invalid {
                            path: p,
                            message: "an included file can't set include".into(),
                        });
                    }
                    cfg.layer(layer, &p)?;
                    true
                }
                // P5: skipped silently; doctor lists it.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
                Err(source) => return Err(ConfigError::Read { path: p, source }),
            };
            cfg.includes.push((p, found));
        }
        cfg.tables.sort_by(|a, b| a.canonical.cmp(&b.canonical));
        cfg.validate_tables()?;
        Ok(cfg)
    }

    /// Merge one file into what is loaded so far (P5).
    fn layer(&mut self, layer: Layer, file: &Path) -> Result<(), ConfigError> {
        if let Some(r) = layer.reserve {
            self.reserve = r;
        }
        if let Some(o) = layer.overcommit {
            self.overcommit = o;
        }
        if layer.slots.is_some() {
            self.slots = layer.slots;
        }
        if let Some(v) = layer.orphan_idle_s {
            self.orphan_idle_s = v;
        }
        if let Some(v) = layer.orphan_ttl {
            self.orphan_ttl = v;
        }
        if layer.queue_timeout.is_some() {
            self.queue_timeout = layer.queue_timeout;
        }
        if let Some(v) = layer.allow_concurrent {
            self.allow_concurrent = v;
        }
        if let Some(v) = layer.script_slots {
            self.script_slots = v;
        }
        if layer.grace_s.is_some() {
            self.grace_s = layer.grace_s;
        }
        if let Some(v) = layer.grace_cpu_s {
            self.grace_cpu_s = v;
        }
        if let Some(v) = layer.grace_max_slots {
            self.grace_max_slots = v;
        }
        for e in layer.global {
            // B2: a global entry with no matcher reweights a rule an
            // earlier file defined.
            // H3.3: so does one naming a built-in rule, which has its own.
            if e.matcher.is_none()
                && !super::resolve::is_builtin(&e.name)
                && !self.global.iter().any(|g| g.name == e.name)
            {
                return Err(ConfigError::Invalid {
                    path: file.to_path_buf(),
                    message: format!(
                        "global rule {:?} has no command or match, and no earlier file defines it",
                        e.name
                    ),
                });
            }
            merge_entries(&mut self.global, vec![e]);
        }
        for (key, canonical, entries) in layer.tables {
            match self.tables.iter_mut().find(|t| t.canonical == canonical) {
                Some(t) => merge_entries(&mut t.entries, entries),
                None => self.tables.push(Table {
                    key,
                    canonical,
                    entries,
                }),
            }
        }
        Ok(())
    }

    /// B2: after merging, a table entry with no match names a rule in the
    /// global list or in an ancestor table, so `resolve` can't fail.
    fn validate_tables(&self) -> Result<(), ConfigError> {
        for t in &self.tables {
            for e in t.entries.iter().filter(|e| e.matcher.is_none()) {
                let global = self.global.iter().any(|g| g.name == e.name);
                let ancestor = self.tables.iter().any(|a| {
                    a.canonical != t.canonical
                        && t.canonical.starts_with(&a.canonical)
                        && a.entries.iter().any(|ae| ae.name == e.name)
                });
                if !global && !ancestor && !super::resolve::is_builtin(&e.name) {
                    return Err(ConfigError::Invalid {
                        path: e.file.clone(),
                        message: format!(
                            "[path.{:?}] rule {:?} has no command or match, and no rule of \
                             that name is in effect there",
                            t.key, e.name
                        ),
                    });
                }
            }
        }
        Ok(())
    }

    /// Each include as resolved, and whether it was found (P8, doctor).
    pub fn includes(&self) -> Vec<(PathBuf, bool)> {
        self.includes.clone()
    }

    /// Distinct rule names across the global list and every table: what
    /// doctor counts.
    pub fn rule_count(&self) -> usize {
        self.entries()
            .map(|e| e.name.as_str())
            .collect::<HashSet<_>>()
            .len()
    }

    pub fn path_table_count(&self) -> usize {
        self.tables.len()
    }

    /// Every entry that sets a matcher, global and in tables, in file
    /// order: what doctor probes.
    pub fn patterns(&self) -> impl Iterator<Item = (&str, &Matcher)> {
        self.entries()
            .filter_map(|e| e.matcher.as_ref().map(|m| (e.name.as_str(), m)))
    }

    fn entries(&self) -> impl Iterator<Item = &Entry> {
        self.global
            .iter()
            .chain(self.tables.iter().flat_map(|t| &t.entries))
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub(super) fn parse(text: &str) -> Result<Config, ConfigError> {
        Config::parse(text, Path::new("/nonexistent/config.toml"))
    }

    pub(super) fn invalid(text: &str, needle: &str) {
        let err = parse(text).unwrap_err();
        assert!(matches!(err, ConfigError::Invalid { .. }), "{text}: {err}");
        assert!(err.to_string().contains(needle), "{text}: {err}");
    }

    #[test]
    fn d7a_budget_overcommits_the_cores_before_the_reserve() {
        // 16 cores: 0.2.4 gave 14; 0.2.5 gives floor(24) - 2.
        assert_eq!(budget_for(16, 2, DEFAULT_OVERCOMMIT), 22);
        assert_eq!(budget_for(16, 2, 1.0), 14);
        assert_eq!(budget_for(8, 2, 1.5), 10);
        // floor, not round: 3 x 1.5 = 4.5.
        assert_eq!(budget_for(3, 0, 1.5), 4);
        // Never below 0; admit floors 0 to 1 (D8).
        assert_eq!(budget_for(1, 4, 1.5), 0);
    }

    #[test]
    fn d7a_overcommit_defaults_to_1_5_and_an_include_replaces_it() {
        assert_eq!(parse("").unwrap().overcommit, 1.5);
        assert_eq!(parse("overcommit = 1.0").unwrap().overcommit, 1.0);
        // A TOML integer is a factor too.
        assert_eq!(parse("overcommit = 2").unwrap().overcommit, 2.0);
        let (_dir, c) = files(&[
            ("config.toml", "include = [\"m.toml\"]\novercommit = 2.0"),
            ("m.toml", "overcommit = 1.25"),
        ]);
        assert_eq!(c.unwrap().overcommit, 1.25);
    }

    #[test]
    fn d7a_overcommit_outside_1_to_4_is_invalid() {
        for bad in ["0.5", "0.99", "4.01", "nan", "inf", "-1.5"] {
            invalid(&format!("overcommit = {bad}"), "overcommit");
        }
        assert!(parse("overcommit = 4.0").is_ok());
    }

    #[test]
    fn guard_keys_default_when_absent() {
        let c = parse("").unwrap();
        assert_eq!(c.orphan_idle_s, 120);
        assert_eq!(c.orphan_ttl, 600);
        assert_eq!(c.queue_timeout, None);
        assert!(!c.allow_concurrent);
    }

    #[test]
    fn guard_keys_parse() {
        let c = parse(
            "orphan_idle_s = 0\norphan_ttl = 30\nqueue_timeout = 900\nallow_concurrent = true\n",
        )
        .unwrap();
        assert_eq!(c.orphan_idle_s, 0);
        assert_eq!(c.orphan_ttl, 30);
        assert_eq!(c.queue_timeout, Some(900.0));
        assert!(c.allow_concurrent);
        assert_eq!(
            parse("queue_timeout = 0\n").unwrap().queue_timeout,
            Some(0.0)
        );
        assert_eq!(
            parse("queue_timeout = 1.5\n").unwrap().queue_timeout,
            Some(1.5)
        );
    }

    #[test]
    fn guard_keys_reject_a_bad_queue_timeout() {
        invalid("queue_timeout = -1\n", "queue_timeout");
        invalid("queue_timeout = inf\n", "queue_timeout");
        invalid("queue_timeout = nan\n", "queue_timeout");
    }

    #[test]
    fn script_and_grace_keys_default_and_parse() {
        let c = parse("").unwrap();
        assert_eq!(c.script_slots, 2);
        assert_eq!(c.grace_s, None);
        assert_eq!(c.grace_cpu_s, 1.0);
        assert_eq!(c.grace_max_slots, 4);
        let c =
            parse("script_slots = 0\ngrace_s = 5\ngrace_cpu_s = 0\ngrace_max_slots = 8\n").unwrap();
        assert_eq!(c.script_slots, 0);
        assert_eq!(c.grace_s, Some(5.0));
        assert_eq!(c.grace_cpu_s, 0.0);
        assert_eq!(c.grace_max_slots, 8);
    }

    #[test]
    fn script_and_grace_keys_reject_bad_values() {
        invalid("grace_s = 0\n", "grace_s");
        invalid("grace_s = -1\n", "grace_s");
        invalid("grace_s = inf\n", "grace_s");
        invalid("grace_s = nan\n", "grace_s");
        invalid("grace_cpu_s = -0.5\n", "grace_cpu_s");
        invalid("grace_cpu_s = nan\n", "grace_cpu_s");
        invalid("grace_max_slots = 0\n", "grace_max_slots");
    }

    #[test]
    fn script_and_grace_keys_do_not_change_the_hash() {
        let with =
            "reserve = 2\nscript_slots = 5\ngrace_s = 3\ngrace_cpu_s = 2\ngrace_max_slots = 9\n";
        assert_eq!(
            parse("reserve = 2\n").unwrap().hash(),
            parse(with).unwrap().hash()
        );
    }

    #[test]
    fn guard_keys_do_not_change_the_hash() {
        let base = "reserve = 2\n";
        let with = "reserve = 2\norphan_idle_s = 5\norphan_ttl = 6\nqueue_timeout = 7\nallow_concurrent = true\n";
        assert_eq!(parse(base).unwrap().hash(), parse(with).unwrap().hash());
    }

    #[test]
    fn d7a_overcommit_is_a_budget_key_so_no_path_table_sets_it() {
        let err = parse("[path.\"/x\"]\novercommit = 2.0").unwrap_err();
        assert!(err.to_string().contains("overcommit"), "{err}");
    }

    #[test]
    fn b2_entry_without_match_needs_a_rule_in_effect() {
        // Root global: nothing earlier.
        invalid("[[rule]]\nname='a'\nslots=2", "\"a\"");
        // A table: neither global nor an ancestor table has it.
        invalid("[[path.\"/p\".rule]]\nname='a'\nslots=2", "\"a\"");
        // A sibling or a descendant doesn't count, only an ancestor.
        invalid(
            "[[path.\"/p/x\".rule]]\nname='a'\nmatch='a'\n[[path.\"/p\".rule]]\nname='a'\nslots=2",
            "\"a\"",
        );
        invalid(
            "[[path.\"/p/x\".rule]]\nname='a'\nmatch='a'\n[[path.\"/p/xy\".rule]]\nname='a'\nslots=2",
            "\"a\"",
        );
        let ok = parse(
            "[[path.\"/p\".rule]]\nname='a'\nmatch='a'\n[[path.\"/p/x\".rule]]\nname='a'\nslots=2",
        );
        assert!(ok.is_ok());
    }

    #[test]
    fn tables_sort_ancestors_first() {
        let c = parse(
            "[[path.\"/p/x/y\".rule]]\nname='c'\nmatch='c'\n[[path.\"/p\".rule]]\nname='a'\nmatch='a'\n[[path.\"/p/x\".rule]]\nname='b'\nmatch='b'",
        )
        .unwrap();
        let keys: Vec<_> = c.tables.iter().map(|t| t.key.as_str()).collect();
        assert_eq!(keys, ["/p", "/p/x", "/p/x/y"]);
        assert_eq!(c.path_table_count(), 3);
    }

    /// A root at `<dir>/config.toml` with includes beside it.
    fn files(files: &[(&str, &str)]) -> (tempfile::TempDir, Result<Config, ConfigError>) {
        let dir = tempfile::tempdir().unwrap();
        for (name, text) in files {
            let p = dir.path().join(name);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        }
        let c = Config::load_from(&dir.path().join("config.toml"));
        (dir, c)
    }

    #[test]
    fn includes_merge_after_the_root_in_order() {
        let root = r#"
include = ["machine.toml", "sub/more.toml", "missing.toml"]
reserve = 2
[[rule]]
name = "a"
match = 'a'
slots = 3
enabled = false
[[path."/p".rule]]
name = "a"
slots = 5
"#;
        let machine = r#"
reserve = 4
slots = 10
[[rule]]
name = "a"
slots = 4
enabled = true
[[rule]]
name = "b"
match = 'b'
[[path."/p/".rule]]
name = "pn"
match = 'pn'
[[path."/q".rule]]
name = "a"
slots = 7
"#;
        let more = "reserve = 6
[[rule]]
name='c'
match='c'
[[rule]]
name='b'
slots=2";
        let (dir, c) = files(&[
            ("config.toml", root),
            ("machine.toml", machine),
            ("sub/more.toml", more),
        ]);
        let c = c.unwrap();
        // Budget keys from includes, the last one winning.
        assert_eq!((c.reserve, c.slots), (6, Some(10)));
        // Global: merged by name, new names appended.
        let g: Vec<_> = c
            .global
            .iter()
            .map(|e| (e.name.as_str(), e.slots, e.enabled))
            .collect();
        assert_eq!(
            g,
            [
                ("a", Some(4), Some(true)),
                ("b", Some(2), None),
                ("c", None, None)
            ]
        );
        let machine_path = dir.path().join("machine.toml");
        assert_eq!(
            c.global[0].slots_from.as_deref(),
            Some(machine_path.as_path())
        );
        assert_eq!(
            c.global[0].match_from.as_deref(),
            Some(dir.path().join("config.toml").as_path())
        );
        // Same canonical key: one table, displayed as the root spelled it.
        assert_eq!(c.path_table_count(), 2);
        let p = &c.tables[0];
        assert_eq!(p.key, "/p");
        let names: Vec<_> = p.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["a", "pn"]);
        assert_eq!(
            c.includes(),
            [
                (machine_path, true),
                (dir.path().join("sub/more.toml"), true),
                (dir.path().join("missing.toml"), false),
            ]
        );
        // A missing include contributes nothing to the hash.
        let without = root.replace(", \"missing.toml\"", "");
        let (_d2, c2) = files(&[
            ("config.toml", &without),
            ("machine.toml", machine),
            ("sub/more.toml", more),
        ]);
        assert_eq!(c.hash(), c2.unwrap().hash());
    }

    #[test]
    fn include_with_tilde_is_from_home() {
        let Ok(tmp) = tempfile::tempdir_in(home()) else {
            return; // read-only home: nothing to check
        };
        let name = tmp
            .path()
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        std::fs::write(tmp.path().join("m.toml"), "reserve = 7").unwrap();
        let (_d, c) = files(&[("config.toml", &format!("include = [\"~/{name}/m.toml\"]"))]);
        let c = c.unwrap();
        assert_eq!(c.reserve, 7);
        assert_eq!(c.includes(), [(home().join(&name).join("m.toml"), true)]);
    }

    #[test]
    fn include_errors_name_the_included_file() {
        for (inc, needle) in [
            // One level only.
            ("include = ['x.toml']", "include"),
            ("bogus = 1", "bogus"),
            ("[[rule]]\nname='zz'\nslots=2", "\"zz\""),
        ] {
            let (_d, c) = files(&[("config.toml", "include = ['m.toml']"), ("m.toml", inc)]);
            let err = c.unwrap_err();
            assert!(!matches!(err, ConfigError::Read { .. }), "{inc}: {err}");
            let msg = err.to_string();
            assert!(
                msg.contains("m.toml") && msg.contains(needle),
                "{inc}: {msg}"
            );
        }
        // B5: exists but can't be read.
        let (_d, c) = files(&[("config.toml", "include = ['m.toml']"), ("m.toml/x", "")]);
        assert!(matches!(c, Err(ConfigError::Read { .. })), "{c:?}");
    }

    #[test]
    fn b2_include_global_reweights_only_earlier_rules() {
        let (_d, c) = files(&[
            (
                "config.toml",
                "include = ['a.toml', 'b.toml']\n[[rule]]\nname='r'\nmatch='r'",
            ),
            ("a.toml", "[[rule]]\nname='new'\nmatch='n'"),
            (
                "b.toml",
                "[[rule]]\nname='new'\nslots=2\n[[rule]]\nname='r'\nslots=3",
            ),
        ]);
        assert!(c.is_ok(), "{c:?}");
        // A later include defines it: too late for an earlier entry.
        let (_d, c) = files(&[
            ("config.toml", "include = ['a.toml', 'b.toml']"),
            ("a.toml", "[[rule]]\nname='new'\nslots=2"),
            ("b.toml", "[[rule]]\nname='new'\nmatch='n'"),
        ]);
        assert!(matches!(c, Err(ConfigError::Invalid { .. })), "{c:?}");
    }

    /// The names of the patterns loading at `target` compiled.
    fn compiled(c: &Config) -> Vec<&str> {
        c.patterns()
            .filter(|(_, m)| matches!(m, Matcher::Regex(p) if p.is_compiled()))
            .map(|(n, _)| n)
            .collect()
    }

    #[test]
    fn only_patterns_that_apply_at_the_target_are_compiled() {
        let (dir, _) = files(&[(
            "m.toml",
            "[[path.\"/c\".rule]]\nname='c-inc'\nmatch='c2'\n\
             [[path.\"/other\".rule]]\nname='other-inc'\nmatch='o2'",
        )]);
        let root = dir.path().join("config.toml");
        let text = "include = ['m.toml']\n[[rule]]\nname='g'\nmatch='g'\n\
             [[path.\"/c\".rule]]\nname='c'\nmatch='c1'\n\
             [[path.\"/c/m\".rule]]\nname='cm'\nmatch='cm'\n\
             [[path.\"/crew\".rule]]\nname='crew'\nmatch='crew'\n\
             [[path.\"/other\".rule]]\nname='g'\nmatch='og'";
        let at = |t: Option<&str>| {
            Config::parse_with(text, &root, Compile::At(t.map(Path::new))).unwrap()
        };
        for (target, want) in [
            (None, &["g"][..]),
            (Some("/elsewhere"), &["g"]),
            (Some("/c"), &["g", "c", "c-inc"]),
            (Some("/c/m/deep"), &["g", "c", "c-inc", "cm"]),
            // By component: neither /c nor /crew is above it.
            (Some("/crewmate"), &["g"]),
            (Some("/other"), &["g", "g", "other-inc"]),
        ] {
            let c = at(target);
            assert_eq!(compiled(&c), want, "{target:?}");
            // Resolving and matching there compiles nothing more.
            c.resolve_target(target.map(Path::new)).matches("zzz");
            assert_eq!(compiled(&c), want, "{target:?} after matching");
        }
        let all = Config::parse(text, &root).unwrap();
        assert_eq!(compiled(&all).len(), all.patterns().count());
        // P7: the hash reads the pattern text, compiled or not.
        assert_eq!(at(Some("/c")).hash(), all.hash());
        assert_eq!(at(None).hash(), all.hash());
    }

    /// Loading for a target resolves there exactly as loading everything.
    #[test]
    fn loading_for_a_target_matches_like_a_full_load() {
        let (dir, _) = files(&[(
            "m.toml",
            "[[path.\"/p\".rule]]\nname='inc'\nmatch='^inc'\nslots=6\n\
             [[path.\"/p\".rule]]\nname='over'\nmatch='from-include'",
        )]);
        let root = dir.path().join("config.toml");
        let text = "include = ['m.toml']\n\
             [[rule]]\nname='a'\nmatch='^a'\nslots=2\n\
             [[rule]]\nname='off'\nmatch='^off'\nenabled=false\n\
             [[path.\"/p\".rule]]\nname='a'\nmatch='^b'\n\
             [[path.\"/p\".rule]]\nname='off'\nenabled=true\nslots=5\n\
             [[path.\"/p\".rule]]\nname='over'\nmatch='from-root'\nslots=4\n\
             [[path.\"/p/q\".rule]]\nname='off'\nenabled=false\n\
             [[path.\"/p/q\".rule]]\nname='a'\ncommand='make'\n\
             [[path.\"/z\".rule]]\nname='a'\nmatch='^z'";
        let all = Config::parse(text, &root).unwrap();
        let mut hits = 0;
        for target in ["/", "/p", "/p/q", "/z/y"].map(Path::new) {
            let c = Config::parse_with(text, &root, Compile::At(Some(target))).unwrap();
            let (lazy, full) = (
                c.resolve_target(Some(target)),
                all.resolve_target(Some(target)),
            );
            for cmd in [
                "a",
                "b",
                "z",
                "off",
                "inc",
                "from-root",
                "from-include",
                "make",
            ] {
                let show = |e: &super::super::resolve::Effective| {
                    e.matches(cmd).map(|m| {
                        let r = m.rule;
                        (
                            r.name.clone(),
                            r.slots,
                            m.source.clone(),
                            m.slots_from.clone(),
                        )
                    })
                };
                assert_eq!(show(&lazy), show(&full), "{cmd} at {target:?}");
                hits += usize::from(show(&lazy).is_some());
            }
        }
        // `/`: a. /p: b, off, inc, from-include. /p/q: make, inc,
        // from-include. /z/y: z.
        assert_eq!(hits, 9);
    }

    #[test]
    fn a_bad_pattern_in_an_unrelated_table_is_the_same_error() {
        for text in [
            "[[path.\"/x\".rule]]\nname='a'\nmatch='('",
            // Even when a later file replaces it.
            "include = ['m.toml']\n[[path.\"/x\".rule]]\nname='a'\nmatch='('",
        ] {
            let (dir, _) = files(&[("m.toml", "[[path.\"/x\".rule]]\nname='a'\nmatch='ok'")]);
            let root = dir.path().join("config.toml");
            let full = Config::parse(text, &root).unwrap_err().to_string();
            let at = Compile::At(Some(Path::new("/y")));
            let lazy = Config::parse_with(text, &root, at).unwrap_err().to_string();
            assert_eq!(lazy, full);
            assert!(full.contains("bad match") && full.contains("[path.\"/x\"]"));
        }
    }
}
