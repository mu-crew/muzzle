"""CLI regression checks for release stamping and rules-diff."""

import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[1]


class ScriptTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)

    def test_release_gate_checks_optional_platform_versions(self):
        for file in [ROOT / "Cargo.toml", ROOT / "scripts/npm-version.js",
                     *ROOT.glob("npm/*/package.json")]:
            copy = self.root / file.relative_to(ROOT)
            copy.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(file, copy)
        package = self.root / "npm/muzzle/package.json"
        manifest = json.loads(package.read_text())
        dependency = "@mu-crew/muzzle-linux-x64"
        manifest["optionalDependencies"][dependency] = "0.0.0"
        package.write_text(json.dumps(manifest))

        script = ["node", self.root / "scripts/npm-version.js"]
        check = [*script, "--check", f"v{manifest['version']}"]
        stale = subprocess.run(check, capture_output=True, text=True)
        self.assertEqual(stale.returncode, 1, stale.stdout)
        self.assertIn(dependency, stale.stderr)
        subprocess.run(script, check=True, capture_output=True)
        subprocess.run(check, check=True, capture_output=True)

    def compare(self, *commands, fail=False):
        old = self.root / "old.toml"
        old.write_text("old")
        new = self.root / "new.toml"
        new.write_text("new")
        rows = self.root / "rows.json"
        rows.write_text(json.dumps([{"command": c} for c in commands]))
        matcher = self.root / "matcher"
        matcher.write_text("""#!/bin/sh
set -eu
if [ "$FAIL_MATCHER" = 1 ]; then
    echo 'invalid config' >&2
    exit 2
fi
if [ "$(cat "$XDG_CONFIG_HOME/muzzle/config.toml")" = old ]; then
    echo '{"rule":"cargo-test"}'
else
    echo '{"rule":null}'
fi
""")
        matcher.chmod(0o755)
        return subprocess.run(
            [ROOT / "scripts/rules-diff.py", "--tsv", old, new, rows],
            capture_output=True, text=True,
            env=dict(os.environ, MUZZLE_BIN=str(matcher), TMPDIR=str(self.root),
                     FAIL_MATCHER=str(int(fail))),
        )

    def test_matcher_failure_fails_the_comparison(self):
        result = self.compare("cargo test", fail=True)
        self.assertNotEqual(result.returncode, 0, result.stdout)
        self.assertIn("invalid config", result.stderr)
        self.assertNotIn("differ 0", result.stdout)
        self.assertEqual(list(self.root.glob("rules-diff-*")), [])

    def test_temporary_config_copies_are_cleaned_up(self):
        result = self.compare("cargo test")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(list(self.root.glob("rules-diff-*")), [])

    def test_ssh_and_quoting_do_not_hide_dropped_local_matches(self):
        result = self.compare(
            "ssh buildhost true; cargo test", "ssh buildhost 'cargo test'",
            "ssh buildhost true # comment\ncargo test",
            "'cargo' test", "cargo 'test'", "echo 'cargo test'",
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        classes = {fields[-1]: fields[1] for line in result.stdout.splitlines()
                   if line.startswith("complete\t") for fields in [line.split("\t")]}
        self.assertEqual(classes, {
            "ssh buildhost true; cargo test": "regression?",
            "ssh buildhost 'cargo test'": "fix",
            "ssh buildhost true # comment ⏎ cargo test": "regression?",
            "'cargo' test": "regression?",
            "cargo 'test'": "regression?",
            "echo 'cargo test'": "fix",
        })

    def test_tsv_escapes_tabs_without_adding_columns(self):
        result = self.compare("cargo test\t--all")
        self.assertEqual(result.returncode, 0, result.stderr)
        line = next(line for line in result.stdout.splitlines()
                    if line.startswith("complete\t"))
        fields = line.split("\t")
        self.assertEqual(len(fields), 7)
        self.assertEqual(fields[-1], r"cargo test\t--all")


if __name__ == "__main__":
    unittest.main()
