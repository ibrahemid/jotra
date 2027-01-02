"""Tests for how scripts/capture/run.sh puts a scene in its theme.

Run from the repository root:
    python3 -m unittest discover -s scripts -p 'test_*.py'

The script's own functions run under bash, with scripts in place of the app, the
driver and osascript: no window opens and the Mac keeps its appearance.
"""

from __future__ import annotations

import os
import pathlib
import re
import stat
import subprocess
import tempfile
import unittest

REPO_ROOT = pathlib.Path(__file__).resolve().parents[1]
SCRIPT = REPO_ROOT / "scripts" / "capture" / "run.sh"
FUNCTION = re.compile(r"^(\w+)\(\) \{(?:[^\n]*\}|\n.*?\n\})$", re.MULTILINE | re.DOTALL)

SCENE_LIMIT_S = 120

# What a scene expects from the lines of run.sh that are not functions. The trap
# ends its app, which has to outlive begin: one that is gone before its window is
# listed counts as a crash there.
GLOBALS = """
DRIVE="$BIN/drive"; APP_BIN="$BIN/app"; ROOT="$WORK"; IDLE_FLOOR=45
SHELL_KIND=mac; SIZE=1280x800; WIN_X=120; WIN_Y=100
APP_PID=""; DEV_PID=""; SYSTEM_DARK_BEFORE=""
trap 'kill "$APP_PID" 2>/dev/null || true' EXIT
"""
REPORTED = "INFO jotra_tauri_lib::watcher::handler: config file changed"
APP_THAT_REPORTS_AFTER_4_S = f"""#!/bin/sh
echo '{REPORTED}'
touch "$WORK/window"
until grep -q '^polarity = "dark"$' "$JOTRA_DATA_DIR/config.toml"; do
  [ -d "$WORK" ] || exit
  /bin/sleep 0.1
done
/bin/sleep 4
echo '{REPORTED}'
"""
APP_THAT_NEVER_REPORTS = f"""#!/bin/sh
echo '{REPORTED}'
echo "RUST_LOG=[$RUST_LOG]"
touch "$WORK/window"
exec /bin/sleep {SCENE_LIMIT_S}
"""
# A window is listed once the app has started, and every call is written down
# with the number of config changes the app had reported by then.
DRIVE = """#!/bin/sh
case "$1" in windows) [ -e "$WORK/window" ] || exit 1; printf '7\\t120 100 1280 800\\n' ;; esac
echo "drive $1 $(cat "$WORK"/*/app.log 2>/dev/null | grep -c 'config file changed')" >>"$WORK/calls"
"""
OSASCRIPT = """#!/bin/sh
echo "osascript $*" >>"$WORK/calls"
echo false
"""
NO_WAIT = "#!/bin/sh\n"


def read_functions() -> dict[str, str]:
    """Every function of run.sh as it is written there, by name."""
    return {match.group(1): match.group(0) for match in FUNCTION.finditer(SCRIPT.read_text())}


def find_calls(functions: dict[str, str], name: str) -> set[str]:
    """The functions `name` runs, those it only reaches through another included."""
    found: set[str] = set()
    waiting = [name]
    while waiting:
        words = set(re.findall(r"\w+", functions[waiting.pop()].split("{", 1)[1]))
        called = (words & functions.keys()) - found
        found |= called
        waiting += called
    return found


class SceneThemeTests(unittest.TestCase):
    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory(prefix="jotra-capture-test-")
        self.addCleanup(tmp.cleanup)
        self.work = pathlib.Path(tmp.name)
        self.bin = self.work / "bin"
        self.bin.mkdir()
        self.data = self.work / "garden" / "data"

    def run_scene(self, app: str, body: str, *, waits: bool) -> subprocess.CompletedProcess[str]:
        """Runs `body` after run.sh's functions; without `waits`, sleep returns at once."""
        stubs = {"app": app, "drive": DRIVE, "osascript": OSASCRIPT}
        if not waits:
            stubs["sleep"] = NO_WAIT
        for name, text in stubs.items():
            stub = self.bin / name
            stub.write_text(text)
            stub.chmod(stub.stat().st_mode | stat.S_IXUSR)
        script = self.work / "scene.sh"
        script.write_text("\n".join(["set -euo pipefail", GLOBALS, *read_functions().values(), body]))
        return subprocess.run(
            ["bash", str(script)],
            capture_output=True,
            text=True,
            timeout=SCENE_LIMIT_S,
            env={
                **os.environ,
                "PATH": f"{self.bin}{os.pathsep}{os.environ['PATH']}",
                "BIN": str(self.bin),
                "WORK": str(self.work),
                "RUST_LOG": "error",
            },
        )

    def calls(self) -> list[str]:
        return (self.work / "calls").read_text().splitlines()

    def test_a_scene_starts_in_its_theme_and_leaves_the_mac_alone(self) -> None:
        result = self.run_scene(
            APP_THAT_NEVER_REPORTS,
            "THEMES=dark; reset_state; EMPTY_NOTES=1; begin garden",
            waits=False,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        appearance = (self.data / "config.toml").read_text().split("[theme]")[0]
        self.assertIn('\npolarity = "dark"\n', appearance)
        self.assertEqual([call for call in self.calls() if "osascript" in call], [])

    def test_the_log_a_scene_reads_is_not_quieted_by_the_shell(self) -> None:
        self.run_scene(
            APP_THAT_NEVER_REPORTS,
            "THEMES=dark; reset_state; EMPTY_NOTES=1; begin garden",
            waits=False,
        )
        self.assertIn("RUST_LOG=[]", (self.work / "garden" / "app.log").read_text())

    def test_a_theme_switch_waits_until_the_app_reports_the_new_config(self) -> None:
        result = self.run_scene(
            APP_THAT_REPORTS_AFTER_4_S,
            'THEMES="light dark"; reset_state; EMPTY_NOTES=1; begin garden\n'
            'cp "$DATA/config.toml" "$WORK/before.toml"; : >"$WORK/calls"\n'
            "set_polarity dark",
            waits=True,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.calls(), ["drive wait 2"])
        before = (self.work / "before.toml").read_text()
        self.assertEqual(before.count('polarity = "light"'), 1)
        self.assertEqual(
            (self.data / "config.toml").read_text(),
            before.replace('polarity = "light"', 'polarity = "dark"'),
        )

    def test_a_switch_the_app_never_reports_stops_the_run_and_names_the_log(self) -> None:
        result = self.run_scene(
            APP_THAT_NEVER_REPORTS,
            'THEMES="light dark"; reset_state; EMPTY_NOTES=1; begin garden\n'
            ': >"$WORK/calls"; set_polarity dark; echo shot',
            waits=False,
        )
        self.assertEqual((result.returncode, self.calls()), (1, []), result.stderr)
        self.assertNotIn("shot", result.stdout)
        self.assertIn(str(self.work / "garden" / "app.log"), result.stderr)

    def test_only_the_scenes_in_the_systems_look_flip_the_macs_appearance(self) -> None:
        functions = read_functions()
        scenes = [name for name in functions if name.startswith(("scene_", "loop_"))]
        self.assertGreater(len(scenes), 20)
        self.assertEqual(
            {name for name in scenes if "set_system_dark" in find_calls(functions, name)},
            {"scene_notes_folder", "scene_first_run"},
        )


if __name__ == "__main__":
    unittest.main()
