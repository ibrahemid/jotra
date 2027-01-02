"""Checks on packages.yml: which releases it takes, and the bumped AUR package it builds on Arch.

Run from the repository root:
    python3 -m unittest discover -s .github/scripts -p 'test_*.py'
"""

from __future__ import annotations

import importlib.util
import os
import pathlib
import shutil
import subprocess
import tempfile
import unittest

FIXTURE_PATH = pathlib.Path(__file__).with_name("test_release_workflow.py")
SPEC = importlib.util.spec_from_file_location("test_release_workflow_fixture", FIXTURE_PATH)
if SPEC is None or SPEC.loader is None:
    raise RuntimeError(f"Could not load {FIXTURE_PATH}")
FIXTURE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(FIXTURE)

PACKAGES = FIXTURE.REPO_ROOT / ".github/workflows/packages.yml"
ARTIFACT = "name: aur-pkgbuild"
BASH = shutil.which("bash")
FINAL_RELEASE = "${{ github.event_name != 'release' || !github.event.release.prerelease }}"


class PackagesWorkflowTest(unittest.TestCase):
    def setUp(self) -> None:
        self.jobs = FIXTURE.workflow_jobs(PACKAGES.read_text())

    def step_index(self, steps: list[str], needle: str) -> int:
        matches = [index for index, step in enumerate(steps) if needle in step]
        self.assertEqual(len(matches), 1, f"expected one step with {needle!r}")
        return matches[0]


class FinalReleaseTests(PackagesWorkflowTest):
    def resolve(self, event: str, tag: str) -> tuple[subprocess.CompletedProcess[str], str]:
        """The tag step run the way the runner runs it, and what it wrote to GITHUB_OUTPUT."""
        steps = FIXTURE.job_steps(self.jobs["bump"])
        script = FIXTURE.step_script(steps[self.step_index(steps, "id: tag")])
        with tempfile.TemporaryDirectory() as folder:
            output = pathlib.Path(folder, "output")
            output.touch()
            env = {
                "PATH": os.environ["PATH"],
                "GITHUB_OUTPUT": str(output),
                "EVENT_NAME": event,
                "RELEASE_TAG": tag if event == "release" else "",
                "INPUT_TAG": "" if event == "release" else tag,
            }
            result = subprocess.run([BASH, "-e", "-c", script], env=env, capture_output=True, text=True)
            return result, output.read_text()

    def test_a_pre_release_starts_no_bump(self) -> None:
        self.assertEqual(FIXTURE.job_condition(self.jobs["bump"]), FINAL_RELEASE)
        self.assertEqual(FIXTURE.job_needs(self.jobs["aur-build"]), ["bump"])
        self.assertEqual(FIXTURE.job_condition(self.jobs["aur-build"]), "")

    @unittest.skipIf(BASH is None, "bash is not installed")
    def test_a_tag_that_is_no_final_version_is_refused_by_name(self) -> None:
        for event in ("release", "workflow_dispatch"):
            for tag in ("v1.1.0-1", "v1.1.0-rc.1", "v1.1", "v1.1.0.1", "1.1.0", "v1.1.0\nv1.1.0", "main"):
                with self.subTest(event=event, tag=tag):
                    result, outputs = self.resolve(event, tag)
                    self.assertNotEqual(result.returncode, 0, result.stdout)
                    self.assertIn(tag, result.stderr)
                    self.assertEqual(outputs, "")

    @unittest.skipIf(BASH is None, "bash is not installed")
    def test_a_final_tag_is_resolved_for_a_release_and_a_manual_run(self) -> None:
        for event in ("release", "workflow_dispatch"):
            with self.subTest(event=event):
                result, outputs = self.resolve(event, "v1.10.0")
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(outputs, "tag=v1.10.0\nversion=1.10.0\n")


class AurBuildTests(PackagesWorkflowTest):
    def test_the_bump_job_hands_on_the_bumped_pkgbuild(self) -> None:
        steps = FIXTURE.job_steps(self.jobs["bump"])
        upload = self.step_index(steps, ARTIFACT)

        self.assertTrue((FIXTURE.step_uses(steps[upload]) or "").startswith("actions/upload-artifact@"))
        self.assertIn("path: packaging/aur/writ-bin/PKGBUILD", steps[upload])
        self.assertIn("if-no-files-found: error", steps[upload])
        self.assertLess(self.step_index(steps, "packaging_bump_aur.py"), upload)

    def test_the_arch_job_builds_the_bumped_pkgbuild_in_an_arch_container_with_no_token_scopes(self) -> None:
        job = self.jobs["aur-build"]

        self.assertEqual(FIXTURE.job_field(job, "needs"), "bump")
        self.assertEqual(FIXTURE.job_field(job, "container"), "archlinux:base-devel")
        self.assertEqual(FIXTURE.job_permissions(job, {"contents": "write"}), {})
        steps = FIXTURE.job_steps(job)
        download = self.step_index(steps, ARTIFACT)
        self.assertTrue((FIXTURE.step_uses(steps[download]) or "").startswith("actions/download-artifact@"))
        self.assertLess(download, self.step_index(steps, "makepkg"))

    def test_makepkg_runs_as_a_user_who_may_only_run_pacman_as_root(self) -> None:
        steps = FIXTURE.job_steps(self.jobs["aur-build"])
        script = FIXTURE.step_script(steps[self.step_index(steps, "makepkg")])

        self.assertIn("useradd --create-home builder\n", script)
        self.assertIn("printf 'builder ALL=(root) NOPASSWD: /usr/bin/pacman\\n' > /etc/sudoers.d/builder\n", script)
        makepkg = [line for line in script.splitlines() if "makepkg" in line]
        self.assertEqual(
            makepkg, ["sudo -u builder bash -c 'cd /home/builder/package && makepkg --syncdeps --noconfirm'"]
        )

    def test_the_built_package_must_hold_both_commands(self) -> None:
        steps = FIXTURE.job_steps(self.jobs["aur-build"])
        check = self.step_index(steps, "pacman -Qlpq")

        self.assertLess(self.step_index(steps, "makepkg"), check)
        script = FIXTURE.step_script(steps[check])
        self.assertIn("for command in /usr/bin/jotra /usr/bin/writ; do\n", script)
        self.assertIn('if ! grep -qxF "$command" <<<"$LISTING"; then\n', script)


if __name__ == "__main__":
    unittest.main()
