"""Run the daemon integration test only on the disposable macOS runner."""

from __future__ import annotations

import fcntl
import hashlib
import json
import os
from pathlib import Path
import plistlib
import shutil
import subprocess
import sys
import tempfile


def plist(*args: str | Path) -> dict:
    return plistlib.loads(subprocess.check_output(args, timeout=30))


def attached(root: Path) -> list[str]:
    devices = []
    for image in plist("hdiutil", "info", "-plist")["images"]:
        if image.get("image-path") in (str(root / "original.dmg"), str(root / "other.dmg")):
            devices.append(image["system-entities"][0]["dev-entry"])
    return devices


def detach(root: Path) -> None:
    for device in attached(root):
        subprocess.run(["hdiutil", "detach", device], stdout=sys.stderr, check=True, timeout=30)
    mount = root / "drive"
    if attached(root) or mount.is_mount():
        raise RuntimeError("APFS image still attached")
    if mount.exists():
        mount.rmdir()


def switch(root: Path, action: str) -> None:
    detach(root)
    if action == "unplug":
        return
    image = root / {"original": "original.dmg", "other": "other.dmg", "readonly": "original.dmg"}[action]
    mount = root / "drive"
    mount.mkdir()
    flags = ["-readonly"] if action == "readonly" else []
    plist("hdiutil", "attach", "-plist", "-nobrowse", "-noautoopen", "-mountpoint", mount, *flags, image)
    info = plist("diskutil", "info", "-plist", mount)
    if not mount.is_mount() or info["MountPoint"] != str(mount) or info["FilesystemType"] != "apfs":
        raise RuntimeError("Missing private APFS mount")
    if bool(os.statvfs(mount).f_flag & os.ST_RDONLY) != (action == "readonly"):
        raise RuntimeError("Unexpected volume write access")
    print(info["VolumeUUID"])


def exercise(test: Path, temp: Path, case: str) -> None:
    root = Path(tempfile.mkdtemp(dir=temp, prefix="apfs-"))
    try:
        for name in ("original", "other"):
            subprocess.run(
                ["hdiutil", "create", "-quiet", "-size", "128m", "-fs", "APFS",
                 "-volname", name, "-format", "UDRW", root / f"{name}.dmg"],
                check=True, timeout=60,
            )
        result = subprocess.run(
            [test, "--ignored", "--nocapture"],
            cwd=root,
            env={"PATH": "/usr/bin:/bin:/usr/sbin:/sbin", "HOME": str(root),
                 "APFS_PYTHON": sys.executable,
                 "TMPDIR": str(root), "APFS_CASE": case, "RUNNER_TEMP": str(temp),
                 "RUNNER_ENVIRONMENT": "github-hosted", "RUNNER_OS": "macOS"},
            stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, timeout=180,
        )
        if case == "overwrite":
            if (result.returncode != 101 or "Injected same-length overwrite" not in result.stdout
                    or "no-clobber: replacement bytes changed" not in result.stdout):
                raise RuntimeError(result.stdout)
            print("Rejected deliberate same-length overwrite on replacement APFS volume")
        else:
            print(result.stdout)
            result.check_returncode()
            if "APFS recovery complete" not in result.stdout:
                raise RuntimeError("Missing APFS test")
    finally:
        detach(root)
        lock = root / "profile" / "owner.lock"
        if lock.exists():
            with lock.open("rb") as owner:
                fcntl.flock(owner, fcntl.LOCK_EX | fcntl.LOCK_NB)
        shutil.rmtree(root)
        print(f"{case}: images detached, profile released, scratch removed")


def main() -> None:
    if (sys.platform != "darwin" or os.geteuid() == 0 or
            os.environ.get("RUNNER_ENVIRONMENT") != "github-hosted" or
            os.environ.get("RUNNER_OS") != "macOS"):
        raise RuntimeError("Requires a standard hosted macOS runner")
    temp = Path(os.environ["RUNNER_TEMP"]).resolve(strict=True)
    if len(sys.argv) == 2:
        root = Path.cwd()
        if root.parent != temp or not root.name.startswith("apfs-"):
            raise RuntimeError("Expected private APFS scratch")
        switch(root, sys.argv[1])
        return
    with (temp / "apfs-build.jsonl").open() as build:
        artifacts = {row["target"]["name"]: Path(row["executable"])
                     for row in map(json.loads, build) if row.get("executable")}
    for name in ("sync-daemon", "apfs"):
        print(name, hashlib.sha256(artifacts[name].read_bytes()).hexdigest())
    exercise(artifacts["apfs"], temp, "candidate")
    exercise(artifacts["apfs"], temp, "overwrite")


if __name__ == "__main__":
    main()
