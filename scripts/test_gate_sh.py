"""Tests for scripts/gate.sh.

Run from the repository root:
    python3 -m unittest discover -s scripts -p 'test_*.py'
"""

from __future__ import annotations

import os
import pathlib
import re
import stat
import subprocess
import tempfile
import unittest
from unittest import mock

REPO_ROOT = pathlib.Path(__file__).resolve().parents[1]
SCRIPT = REPO_ROOT / "scripts" / "gate.sh"
CI = REPO_ROOT / ".github" / "workflows" / "ci.yml"
CONTRIBUTING = REPO_ROOT / "CONTRIBUTING.md"
PULL_REQUEST_TEMPLATE = REPO_ROOT / ".github" / "PULL_REQUEST_TEMPLATE.md"

FAKE = """#!/bin/sh
printf '%s JOTRA_PERF_GATE=%s %s\\n' "$(basename "$0")" "${JOTRA_PERF_GATE:-}" "$*" >> "$CALLS"
[ -n "$FAIL_CALL" ] || exit 0
case "$(basename "$0") $*" in "$FAIL_CALL"*) exit 1 ;; esac
"""
ISOLATED_GIT_ENV = {
    "GIT_CONFIG_GLOBAL": os.devnull,
    "GIT_CONFIG_NOSYSTEM": "1",
    "GIT_AUTHOR_NAME": "Jotra Tests",
    "GIT_AUTHOR_EMAIL": "tests@example.com",
    "GIT_COMMITTER_NAME": "Jotra Tests",
    "GIT_COMMITTER_EMAIL": "tests@example.com",
}


class GateTestCase(unittest.TestCase):
    project = REPO_ROOT

    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory(prefix="jotra-gate-test-")
        self.addCleanup(tmp.cleanup)
        self.root = pathlib.Path(tmp.name)
        self.bin = self.root / "bin"
        self.bin.mkdir()
        for tool in ("pnpm", "node", "npx", "cargo"):
            fake = self.bin / tool
            fake.write_text(FAKE)
            fake.chmod(fake.stat().st_mode | stat.S_IXUSR)
        self.calls = self.root / "calls.txt"
        self.logs = self.root / "logs"

    def gate(self, *gates: str, fail_call: str = "") -> subprocess.CompletedProcess[str]:
        """Runs the gates named; a call that starts with `fail_call` fails."""
        env = {
            **os.environ,
            "PATH": f"{self.bin}{os.pathsep}{os.environ['PATH']}",
            "CLAUDE_PROJECT_DIR": str(self.project),
            "JOTRA_GATE_LOG_DIR": str(self.logs),
            "CALLS": str(self.calls),
            "FAIL_CALL": fail_call,
        }
        env.pop("JOTRA_PERF_GATE", None)
        return subprocess.run(
            ["bash", str(SCRIPT), *gates], capture_output=True, text=True, env=env, check=False
        )

    def recorded(self) -> list[str]:
        return self.calls.read_text().splitlines() if self.calls.exists() else []

    def cargo_tests(self) -> list[str]:
        calls = [line.split(" ", 2) for line in self.recorded()]
        return [args for tool, _, args in calls if tool == "cargo" and args.startswith("test ")]


class PerfGateTests(GateTestCase):
    def test_perf_runs_the_steps_of_the_ci_editor_perf_gate(self) -> None:
        result = self.gate("perf")

        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertRegex(result.stdout, r"^PASS perf\s+\d+s$")
        self.assertEqual(
            self.recorded(),
            [
                "pnpm JOTRA_PERF_GATE=1 exec vitest run src/__tests__/lib/document-counts-perf.test.ts"
                " -t counting a 50 MiB document --disable-console-intercept",
                "pnpm JOTRA_PERF_GATE= exec playwright-core install --no-shell chromium",
                "node JOTRA_PERF_GATE=1 scripts/perf-editor.mjs",
            ],
        )

    def test_the_gate_and_ci_run_the_same_budget_commands(self) -> None:
        step = CI.read_text().split("      - name: Editor perf gate\n", 1)[1].split("\n\n", 1)[0]
        ci_commands = re.findall(r"^          (pnpm exec vitest .+|node .+)$", step, flags=re.MULTILINE)

        self.gate("perf")
        gate_commands = [
            line.split(" ", 2)[2] for line in self.recorded() if "JOTRA_PERF_GATE=1" in line
        ]

        self.assertEqual(len(ci_commands), 2, step)
        self.assertEqual(
            [command.replace('"', "") for command in ci_commands],
            [f"{tool} {args}" for tool, args in zip(("pnpm", "node"), gate_commands)],
        )

    def test_a_failed_budget_fails_the_gate_and_stops_it(self) -> None:
        result = self.gate("perf", fail_call="pnpm")

        self.assertEqual(result.returncode, 1)
        self.assertRegex(result.stdout, r"^FAIL perf\s+\d+s  log: ")
        self.assertEqual(len(self.recorded()), 1)

    def test_the_command_line_tests_run_apart_from_the_app_build(self) -> None:
        result = self.gate("test")

        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(
            [line.split(" ", 2)[2] for line in self.recorded()],
            ["test --workspace --exclude jotra-cli --quiet", "test -p jotra-cli --quiet"],
        )

    def test_a_failed_workspace_test_still_runs_the_command_line_tests(self) -> None:
        result = self.gate("test", fail_call="cargo")

        self.assertEqual(result.returncode, 1)
        self.assertEqual(len(self.recorded()), 2)

    def test_the_documents_give_the_commands_the_gate_runs(self) -> None:
        self.gate("test")
        commands = [f"cargo {args.removesuffix(' --quiet')}" for args in self.cargo_tests()]

        self.assertEqual(len(commands), 2)
        for document in (CONTRIBUTING, PULL_REQUEST_TEMPLATE):
            with self.subTest(document=document.name):
                given = re.findall(r"cargo test(?: [-\w]+)*", document.read_text(encoding="utf-8"))
                self.assertEqual(given, commands)

    def test_perf_is_not_in_the_default_set(self) -> None:
        result = self.gate()

        self.assertNotIn("perf", result.stdout)
        self.assertFalse(any("perf-editor" in line for line in self.recorded()))


class QuickGateTests(GateTestCase):
    EVERY_OTHER_CRATE = "test --workspace --exclude jotra-cli --quiet"
    CLI_ALONE = "test -p jotra-cli --quiet"
    MANIFESTS = ("Cargo.lock", "Cargo.toml", "rust-toolchain.toml")
    CLI = "crates/jotra-cli/src/main.rs"
    CORE = "crates/jotra-core/src/lib.rs"
    APP = "src-tauri/src/lib.rs"
    FILES = (*MANIFESTS, CLI, CORE, APP, "README.md")

    def setUp(self) -> None:
        super().setUp()
        # An inherited GIT_DIR would aim these commands at another repository.
        inherited = {name: value for name, value in os.environ.items() if not name.startswith("GIT_")}
        environment = mock.patch.dict(os.environ, {**inherited, **ISOLATED_GIT_ENV}, clear=True)
        environment.start()
        self.addCleanup(environment.stop)

    def quick(self, *changed: str, fail_call: str = "") -> subprocess.CompletedProcess[str]:
        """Runs `quick` in a new repository where `changed` differ from its commit."""
        self.project = pathlib.Path(tempfile.mkdtemp(prefix="repository-", dir=self.root))
        self.calls.unlink(missing_ok=True)
        for path in self.FILES:
            (self.project / path).parent.mkdir(parents=True, exist_ok=True)
            (self.project / path).write_text("before\n")
        for command in (
            ("init", "--quiet", "--initial-branch=main"),
            ("add", "--all"),
            ("commit", "--quiet", "--message", "base"),
        ):
            subprocess.run(["git", *command], cwd=self.project, capture_output=True, check=True)
        for path in changed:
            (self.project / path).write_text("after\n")
        return self.gate("quick", fail_call=fail_call)

    def test_a_changed_manifest_tests_every_crate_and_the_command_apart(self) -> None:
        for path in self.MANIFESTS:
            with self.subTest(path=path):
                result = self.quick(path)

                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertEqual(self.cargo_tests(), [self.EVERY_OTHER_CRATE, self.CLI_ALONE])

    def test_every_changed_crate_is_tested_and_the_command_apart(self) -> None:
        for changed, expected in (
            ((self.CLI, self.CORE, self.APP), ["test --quiet -p jotra-core -p jotra-tauri", self.CLI_ALONE]),
            ((self.CORE, self.APP), ["test --quiet -p jotra-core -p jotra-tauri"]),
            ((self.CLI,), [self.CLI_ALONE]),
        ):
            with self.subTest(changed=changed):
                result = self.quick(*changed)

                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertEqual(self.cargo_tests(), expected)
                self.assertEqual(len(re.findall(r"(?m)^PASS ctest ", result.stdout)), 1, result.stdout)

    def test_either_run_failing_fails_the_gate_and_both_are_run(self) -> None:
        for changed, others in (
            (("Cargo.lock",), self.EVERY_OTHER_CRATE),
            ((self.CLI, self.CORE), "test --quiet -p jotra-core"),
        ):
            for failing in (others, self.CLI_ALONE):
                with self.subTest(changed=changed, failing=failing):
                    result = self.quick(*changed, fail_call=f"cargo {failing}")

                    self.assertEqual(result.returncode, 1)
                    self.assertRegex(result.stdout, r"(?m)^FAIL ctest\s+\d+s  log: ")
                    self.assertEqual(self.cargo_tests(), [others, self.CLI_ALONE])

    def test_no_changed_crate_is_reported_as_skipped(self) -> None:
        result = self.quick("README.md")

        self.assertEqual(self.cargo_tests(), [])
        self.assertRegex(result.stdout, r"(?m)^SKIP ctest   no Rust crate changed$")


if __name__ == "__main__":
    unittest.main()
