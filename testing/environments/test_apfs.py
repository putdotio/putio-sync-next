import io
import plistlib
import subprocess
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from unittest.mock import patch

import apfs


class DetachTests(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.root = Path(scratch.name)
        self.images = {
            self.root / "other.dmg": "/dev/disk5",
            self.root / "unrelated.dmg": "/dev/disk9",
        }
        self.events = []
        self.errors = self.enterContext(redirect_stderr(io.StringIO()))
        self.enterContext(patch("subprocess.check_output", side_effect=self.inventory))
        self.run = self.enterContext(patch("subprocess.run"))
        self.wait = self.enterContext(patch("time.sleep"))

    def inventory(self, args, **kwargs):
        self.assertEqual(tuple(args), ("hdiutil", "info", "-plist"))
        self.events.append("info")
        return plistlib.dumps({"images": [
            {"image-path": str(path), "system-entities": [{"dev-entry": device}]}
            for path, device in self.images.items()
        ]})

    def eject(self, args, **kwargs):
        self.assertEqual(args, ["hdiutil", "detach", "/dev/disk5"])
        self.events.append("detach")
        if self.run.call_count == 1:
            raise self.busy()
        del self.images[self.root / "other.dmg"]
        return subprocess.CompletedProcess(args, 0, stderr="")

    @staticmethod
    def busy():
        return subprocess.CalledProcessError(
            16, ["hdiutil", "detach", "/dev/disk5"],
            stderr='hdiutil: couldn\'t eject "disk5" - Resource busy\n',
        )

    def test_busy_then_success_rechecks_ownership_and_removes_mountpoint(self):
        mount = self.root / "drive"
        mount.mkdir()
        self.run.side_effect = self.eject
        apfs.detach(self.root)
        self.assertEqual(self.run.call_count, 2)
        self.assertEqual(self.events[-4:], ["detach", "info", "detach", "info"])
        self.wait.assert_called_once_with(0.25)
        self.assertIn("Resource busy", self.errors.getvalue())
        self.assertFalse(mount.exists())

    def test_busy_exhausts_budget_and_leaves_mountpoint(self):
        mount = self.root / "parked"
        mount.mkdir()
        self.run.side_effect = self.busy()
        with self.assertRaises(subprocess.CalledProcessError) as caught:
            apfs.detach(self.root)
        self.assertEqual(caught.exception.returncode, 16)
        self.assertEqual(self.run.call_count, 3)
        self.assertEqual([c.args[0] for c in self.wait.call_args_list], [0.25, 0.75])
        self.assertTrue(mount.is_dir())

    def test_device_reassigned_during_backoff(self):
        def reassign(_):
            self.images[self.root / "other.dmg"] = "/dev/disk6"
            self.images[self.root / "unrelated.dmg"] = "/dev/disk5"

        self.run.side_effect = self.busy()
        self.wait.side_effect = reassign
        with self.assertRaisesRegex(RuntimeError, "changed"):
            apfs.detach(self.root)
        self.run.assert_called_once()
        self.assertEqual(self.run.call_args.args[0], ["hdiutil", "detach", "/dev/disk5"])

    def test_second_image_is_revalidated_after_first_detach(self):
        def eject_first(args, **kwargs):
            self.assertEqual(args, ["hdiutil", "detach", "/dev/disk5"])
            del self.images[self.root / "other.dmg"]
            del self.images[self.root / "original.dmg"]
            self.images[self.root / "unrelated.dmg"] = "/dev/disk6"
            return subprocess.CompletedProcess(args, 0, stderr="")

        self.images[self.root / "original.dmg"] = "/dev/disk6"
        self.run.side_effect = eject_first
        with self.assertRaisesRegex(RuntimeError, "changed"):
            apfs.detach(self.root)
        self.run.assert_called_once()

    def test_ambiguous_device_is_never_detached(self):
        self.images[self.root / "unrelated.dmg"] = "/dev/disk5"
        with self.assertRaisesRegex(RuntimeError, "Ambiguous"):
            apfs.detach(self.root)
        self.run.assert_not_called()

    def test_other_errors_are_immediate(self):
        for code, message in [(1, self.busy().stderr), (16, "Permission denied")]:
            with self.subTest(code=code, message=message):
                self.run.reset_mock()
                self.run.side_effect = subprocess.CalledProcessError(code, "detach", stderr=message)
                with self.assertRaises(subprocess.CalledProcessError) as caught:
                    apfs.detach(self.root)
                self.assertEqual(caught.exception.stderr, message)
                self.run.assert_called_once()
                self.wait.assert_not_called()

    def test_cleanup_recovery_preserves_scenario_failure(self):
        self.images.clear()
        test = self.root / "test"
        attempts = []

        def execute(args, **kwargs):
            if args[:2] == ["hdiutil", "create"]:
                return subprocess.CompletedProcess(args, 0)
            if args[0] == test:
                self.images[kwargs["cwd"] / "original.dmg"] = "/dev/disk5"
                return subprocess.CompletedProcess(args, 101, stdout="scenario failed")
            self.assertEqual(args, ["hdiutil", "detach", "/dev/disk5"])
            attempts.append(args)
            if len(attempts) == 1:
                raise self.busy()
            self.images.clear()
            return subprocess.CompletedProcess(args, 0, stderr="")

        self.run.side_effect = execute
        with redirect_stdout(io.StringIO()), self.assertRaises(subprocess.CalledProcessError) as caught:
            apfs.exercise(test, self.root, "candidate")
        self.assertEqual(caught.exception.returncode, 101)
        self.assertEqual(len(attempts), 2)
        self.assertEqual(list(self.root.iterdir()), [])
