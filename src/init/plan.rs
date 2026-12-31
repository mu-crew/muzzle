//! What bringing one settings file in line with muzzle's hook entry takes,
//! without I/O: `init` writes the plan, `doctor` reports it as drift.

use serde::Serialize;

use super::json::{Json, Object};

/// One harness's muzzle entry: the snippets in `docs/harnesses/`, which
/// `tests/init.rs` checks a fresh `init` against.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Target {
    /// The harness name, as murmur's and mu's `init` spell it.
    pub harness: &'static str,
    pub event: &'static str,
    /// The shell tool's name, as a group matcher.
    pub matcher: &'static str,
    pub command: &'static str,
    /// Fields a new handler gets beside `type` and `command`. Cosmetic, so
    /// never required of an existing one.
    pub extra: &'static [(&'static str, &'static str)],
}

/// Every hook harness's entry. Muse Code sends Claude's `PreToolUse`
/// format, so it runs `hook claude`; its shell tool is `bash`.
pub const TARGETS: [Target; 4] = [
    Target {
        harness: "claude",
        event: "PreToolUse",
        matcher: "Bash",
        command: "muzzle hook claude",
        extra: &[],
    },
    Target {
        harness: "codex",
        event: "PreToolUse",
        matcher: "^Bash$",
        command: "muzzle hook codex",
        extra: &[("statusMessage", "muzzle: matching the command")],
    },
    Target {
        harness: "grok",
        event: "PreToolUse",
        matcher: "Bash",
        command: "muzzle hook grok",
        extra: &[],
    },
    Target {
        harness: "muse",
        event: "PreToolUse",
        matcher: "bash",
        command: "muzzle hook claude",
        extra: &[],
    },
];

/// What one file needs. Each entry reads `<event>: <what>`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Plan {
    /// muzzle-owned (`muzzle hook`) handlers found before any change.
    #[serde(skip)]
    pub owned: usize,
    /// The event had no usable muzzle handler, and gets one.
    pub added: Vec<String>,
    /// muzzle's handler kept but corrected in place.
    pub fixed: Vec<String>,
    /// muzzle handlers removed, as `<event>: <command>`.
    pub removed: Vec<String>,
}

impl Plan {
    pub fn changed(&self) -> bool {
        !(self.added.is_empty() && self.fixed.is_empty() && self.removed.is_empty())
    }
}

/// A handler command is muzzle's to manage: its first two words are
/// `muzzle hook` (D13). muzzle is also a general wrapper, so a handler that
/// runs a gate through `muzzle run` or `muzzle wrap` is the user's, as is
/// one that runs muzzle by absolute path or through a wrapper: all are
/// left alone.
pub fn is_muzzle_hook(command: &str) -> bool {
    let mut words = command.split_whitespace();
    words.next() == Some("muzzle") && words.next() == Some("hook")
}

/// Remove from `list` every muzzle handler but the one `init` would keep,
/// and fix that one in place.
fn sweep(
    t: &Target,
    event: &str,
    matcher: Option<&str>,
    list: &mut Vec<Json>,
    kept: &mut bool,
    plan: &mut Plan,
) {
    let mut i = 0;
    while i < list.len() {
        let Json::Object(handler) = &mut list[i] else {
            i += 1;
            continue;
        };
        let Some(command) = handler
            .get("command")
            .and_then(Json::as_str)
            .filter(|c| is_muzzle_hook(c))
            .map(str::to_string)
        else {
            i += 1;
            continue;
        };
        plan.owned += 1;
        let typed = match handler.get("type") {
            None => true,
            Some(t) => t.as_str() == Some("command"),
        };
        let usable = event == t.event
            && !*kept
            && command == t.command
            && matcher == Some(t.matcher)
            && typed;
        if !usable {
            plan.removed.push(format!("{event}: {command}"));
            list.remove(i);
            continue;
        }
        *kept = true;
        if handler.get("type").is_none() {
            handler.insert("type", Json::str("command"));
            plan.fixed.push(format!("{event}: type"));
        }
        // An async handler runs in the background, so its rewrite never
        // reaches the call.
        if handler
            .get("async")
            .is_some_and(|a| *a != Json::Bool(false))
        {
            handler.remove("async");
            plan.fixed.push(format!("{event}: async"));
        }
        i += 1;
    }
}

/// The group containing the handler that `init` appends.
fn new_entry(t: &Target) -> Json {
    let mut handler = Object::from_pairs(vec![
        ("type", Json::str("command")),
        ("command", Json::str(t.command)),
    ]);
    for (k, v) in t.extra {
        handler.insert(k, Json::str(v));
    }
    Json::Object(Object::from_pairs(vec![
        ("matcher", Json::str(t.matcher)),
        ("hooks", Json::Array(vec![Json::Object(handler)])),
    ]))
}

/// Bring `root`, one parsed settings file, in line with muzzle's entry, in
/// place, and say what that took. `Err` names what muzzle won't guess its
/// way through; the file is then left alone.
///
/// The first muzzle handler that is exactly the one muzzle writes, on its
/// event and under its matcher, is kept wherever it sits, with any field
/// the user added; a missing `type` is set and an `async` dropped. Every
/// other muzzle handler is removed: a duplicate, an older form, one under
/// another matcher or on another event. A group or event list that held
/// only muzzle handlers goes with them. Without a kept handler a new group
/// is appended to the event's list. Nothing else is touched.
pub fn plan(t: &Target, root: &mut Object) -> Result<Plan, String> {
    let mut plan = Plan::default();
    let mut hooks = match root.get("hooks") {
        None => Object::new(),
        Some(Json::Object(h)) => h.clone(),
        Some(_) => return Err("its `hooks` is not an object".into()),
    };
    let mut kept = false;
    for event in hooks.keys() {
        let Some(entries) = hooks.get_mut(&event) else {
            continue;
        };
        let Json::Array(entries) = entries else {
            if event == t.event {
                return Err(format!("its `hooks.{event}` is not a list"));
            }
            continue;
        };
        let before = plan.removed.len();
        let mut i = 0;
        while i < entries.len() {
            let mut emptied = false;
            if let Json::Object(group) = &mut entries[i] {
                // A missing matcher matches every tool, so it
                // is never muzzle's.
                let matcher = group
                    .get("matcher")
                    .and_then(Json::as_str)
                    .map(String::from);
                if let Some(Json::Array(list)) = group.get_mut("hooks") {
                    let had = list.len();
                    sweep(t, &event, matcher.as_deref(), list, &mut kept, &mut plan);
                    // One muzzle emptied goes too; one already
                    // empty is not muzzle's.
                    emptied = had > 0 && list.is_empty();
                }
            }
            if emptied {
                entries.remove(i);
            } else {
                i += 1;
            }
        }
        if entries.is_empty() && plan.removed.len() > before {
            hooks.remove(&event);
        }
    }
    if !kept {
        match hooks.get_mut(t.event) {
            Some(Json::Array(entries)) => entries.push(new_entry(t)),
            _ => hooks.insert(t.event, Json::Array(vec![new_entry(t)])),
        }
        plan.added.push(t.event.to_string());
    }
    if plan.changed() {
        root.insert("hooks", Json::Object(hooks));
    }
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(harness: &str) -> &'static Target {
        TARGETS.iter().find(|t| t.harness == harness).unwrap()
    }

    fn parse(text: &str) -> Object {
        match serde_json::from_str::<Json>(text).unwrap() {
            Json::Object(o) => o,
            other => panic!("{other:?}"),
        }
    }

    fn text(o: &Object) -> String {
        serde_json::to_string(&Json::Object(o.clone())).unwrap()
    }

    /// Plan `text` for `harness`, then plan the result again: the second
    /// pass must change nothing.
    fn settle(harness: &str, text_in: &str) -> (Plan, String) {
        let t = target(harness);
        let mut root = parse(text_in);
        let first = plan(t, &mut root).unwrap();
        let out = text(&root);
        let mut again = root.clone();
        let second = plan(t, &mut again).unwrap();
        assert!(!second.changed(), "second pass changed {second:?} in {out}");
        assert_eq!(text(&again), out);
        (first, out)
    }

    #[test]
    fn muzzle_hook_decides_ownership() {
        for c in ["muzzle hook claude", "  muzzle  hook", "muzzle\thook codex"] {
            assert!(is_muzzle_hook(c), "{c}");
        }
        for c in [
            "/usr/local/bin/muzzle hook claude",
            "muzzled hook claude",
            "muzzle hooks",
            "muzzle",
            "muzzle run --rule gate -- make check",
            "muzzle wrap -- ./lint.sh",
            "env muzzle hook claude",
            "murmur hook claude",
        ] {
            assert!(!is_muzzle_hook(c), "{c}");
        }
    }

    #[test]
    fn the_users_muzzle_run_and_wrap_handlers_survive() {
        // muzzle's docs suggest wrapping gates and linters by hand; a hook
        // that does so is the user's, on any event.
        let before = r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"muzzle run --rule gate -- make check"}]}],"PostToolUse":[{"matcher":"Edit","hooks":[{"type":"command","command":"muzzle wrap -- ./lint.sh"}]}]}}"#;
        let (p, out) = settle("claude", before);
        assert_eq!(
            (p.added.as_slice(), p.removed.len(), p.owned),
            (["PreToolUse".to_string()].as_slice(), 0, 0)
        );
        assert_eq!(
            out,
            before.replace(
                r#"}]}]}}"#,
                r#"}]}],"PreToolUse":[{"matcher":"Bash","hooks":[{"type":"command","command":"muzzle hook claude"}]}]}}"#
            )
        );
    }

    #[test]
    fn an_empty_file_gets_exactly_the_snippet() {
        let (p, out) = settle("claude", "{}");
        assert_eq!(p.added, ["PreToolUse"]);
        assert_eq!(
            out,
            r#"{"hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[{"type":"command","command":"muzzle hook claude"}]}]}}"#
        );
        let (_, out) = settle("codex", "{}");
        assert!(
            out.contains(r#""statusMessage":"muzzle: matching the command""#),
            "{out}"
        );
        let (_, out) = settle("grok", "{}");
        assert_eq!(
            out,
            r#"{"hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[{"type":"command","command":"muzzle hook grok"}]}]}}"#
        );
        let (_, out) = settle("muse", r#"{"model":"m"}"#);
        assert_eq!(
            out,
            r#"{"model":"m","hooks":{"PreToolUse":[{"matcher":"bash","hooks":[{"type":"command","command":"muzzle hook claude"}]}]}}"#
        );
    }

    #[test]
    fn foreign_entries_stay_where_they_were() {
        // murmur's, mu's and the user's handlers, another tool's matcher,
        // and keys muzzle knows nothing of, in an order sorting would break.
        let before = r#"{"permissions":{"allow":["Read"]},"hooks":{"Stop":[{"hooks":[{"type":"command","command":"mu hook stop","timeout":600}]}],"PreToolUse":[{"matcher":"Edit","hooks":[{"type":"command","command":"./lint.sh"}]},{"matcher":"Bash","hooks":[{"type":"command","command":"murmur hook claude"}]}],"SessionStart":[{"hooks":[{"type":"command","command":"murmur hook claude"}]}]},"env":{"B":"1","A":"2"}}"#;
        let (p, out) = settle("claude", before);
        assert_eq!(
            (p.added.as_slice(), p.removed.len(), p.owned),
            (["PreToolUse".to_string()].as_slice(), 0, 0)
        );
        let want = before.replace(
            r#""command":"murmur hook claude"}]}],"SessionStart""#,
            r#""command":"murmur hook claude"}]},{"matcher":"Bash","hooks":[{"type":"command","command":"muzzle hook claude"}]}],"SessionStart""#,
        );
        assert_eq!(out, want);
    }

    #[test]
    fn its_own_handler_is_kept_in_place_with_the_users_fields() {
        let before = r#"{"hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[{"type":"command","command":"murmur x"},{"type":"command","command":"muzzle hook claude","timeout":30}]}]}}"#;
        let (p, out) = settle("claude", before);
        assert!(!p.changed(), "{p:?}");
        assert_eq!(p.owned, 1);
        assert_eq!(out, before);
    }

    #[test]
    fn stale_and_duplicate_handlers_go_and_their_empty_groups_with_them() {
        let before = r#"{"hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[{"type":"command","command":"muzzle hook codex"}]},{"matcher":"Bash","hooks":[{"type":"command","command":"muzzle hook claude"},{"type":"command","command":"muzzle hook claude"},{"type":"command","command":"/opt/bin/muzzle hook claude"}]},{"hooks":[{"type":"command","command":"muzzle hook claude"}]}],"PostToolUse":[{"matcher":"Bash","hooks":[{"type":"command","command":"muzzle hook claude"}]}]}}"#;
        let (p, out) = settle("claude", before);
        assert!(p.added.is_empty(), "{p:?}");
        assert_eq!(
            p.removed,
            [
                "PreToolUse: muzzle hook codex",
                "PreToolUse: muzzle hook claude",
                "PreToolUse: muzzle hook claude",
                "PostToolUse: muzzle hook claude",
            ]
        );
        assert_eq!(p.owned, 5);
        assert_eq!(
            out,
            r#"{"hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[{"type":"command","command":"muzzle hook claude"},{"type":"command","command":"/opt/bin/muzzle hook claude"}]}]}}"#
        );
    }

    #[test]
    fn a_missing_type_is_set_and_async_dropped() {
        let (p, out) = settle(
            "muse",
            r#"{"hooks":{"PreToolUse":[{"matcher":"bash","hooks":[{"command":"muzzle hook claude","async":true}]}]}}"#,
        );
        assert_eq!(p.fixed, ["PreToolUse: type", "PreToolUse: async"]);
        assert_eq!(
            out,
            r#"{"hooks":{"PreToolUse":[{"matcher":"bash","hooks":[{"command":"muzzle hook claude","type":"command"}]}]}}"#
        );
        // Another type is not muzzle's handler: replaced.
        let (p, _) = settle(
            "claude",
            r#"{"hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[{"type":"prompt","command":"muzzle hook claude"}]}]}}"#,
        );
        assert_eq!(
            (p.removed.len(), p.added.as_slice()),
            (1, ["PreToolUse".to_string()].as_slice())
        );
    }

    #[test]
    fn grok_keeps_other_events_and_replaces_stray_muzzle() {
        let before =
            r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"mu hook stop grok"}]}]}}"#;
        let (p, out) = settle("grok", before);
        assert_eq!(p.added, ["PreToolUse"]);
        assert!(out.contains(r#""command":"muzzle hook grok""#), "{out}");
        assert!(out.contains(r#""command":"mu hook stop grok""#), "{out}");
    }

    #[test]
    fn shapes_it_cannot_read_are_refused() {
        let t = target("claude");
        for bad in [
            r#"{"hooks":[]}"#,
            r#"{"hooks":{"PreToolUse":{"matcher":"Bash"}}}"#,
        ] {
            let mut root = parse(bad);
            assert!(plan(t, &mut root).is_err(), "{bad}");
            assert_eq!(text(&root), bad, "untouched");
        }
        // Another event in a shape muzzle doesn't know is someone else's.
        let (p, _) = settle("claude", r#"{"hooks":{"Stop":"x"}}"#);
        assert_eq!(p.added, ["PreToolUse"]);
    }
}
