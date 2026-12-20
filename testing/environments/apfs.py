"""Run the daemon integration test only on the disposable macOS runner."""

from __future__ import annotations

import errno
import fcntl
import hashlib
import json
import os
from pathlib import Path
import plistlib
import re
import shutil
import subprocess
import sys
import tempfile
import time


def plist(*args: str | Path) -> dict:
    return plistlib.loads(subprocess.check_output(args, timeout=30))


def attached(root: Path) -> dict[str, str]:
    images = plist("hdiutil", "info", "-plist")["images"]
    owned = {}
    for image in images:
        path = image.get("image-path")
        if path not in (str(root / "original.dmg"), str(root / "other.dmg")):
            continue
        device = image["system-entities"][0]["dev-entry"]
        if path in owned or not re.fullmatch(r"/dev/disk[0-9]+", device):
            raise RuntimeError("Unexpected APFS image mapping")
        if any(
            entity.get("dev-entry") == device
            for other in images if other is not image
            for entity in other.get("system-entities", [])
        ):
            raise RuntimeError("Ambiguous APFS device ownership")
        owned[path] = device
    return owned


def detach_image(root: Path, image: str, device: str) -> None:
    delays = (0.25, 0.75)
    for attempt in range(len(delays) + 1):
        if attached(root).get(image) != device:
            raise RuntimeError("APFS image to device mapping changed before detach")
        try:
            result = subprocess.run(
                ["hdiutil", "detach", device], check=True, timeout=30,
                stdout=sys.stderr, stderr=subprocess.PIPE, text=True,
            )
            if result.stderr:
                sys.stderr.write(result.stderr)
            return
        except subprocess.CalledProcessError as error:
            message = (error.stderr or "").strip()
            print(message, file=sys.stderr)
            busy = error.returncode == errno.EBUSY and message.endswith(" - Resource busy")
            if not busy or attempt == len(delays):
                raise
            time.sleep(delays[attempt])


def detach(root: Path) -> None:
    for image, device in attached(root).items():
        detach_image(root, image, device)
    if attached(root):
        raise RuntimeError("APFS image still attached")
    for mount in (root / "drive", root / "parked", root / "Music/nested"):
        if mount.is_mount():
            raise RuntimeError("APFS volume still mounted")
        if mount.exists():
            mount.rmdir()


def attach(image: Path, mount: Path, readonly: bool = False) -> str:
    mount.mkdir()
    flags = ["-readonly"] if readonly else []
    plist("hdiutil", "attach", "-plist", "-nobrowse", "-noautoopen", "-mountpoint", mount, *flags, image)
    info = plist("diskutil", "info", "-plist", mount)
    if not mount.is_mount() or info["MountPoint"] != str(mount) or info["FilesystemType"] != "apfs":
        raise RuntimeError("Missing private APFS mount")
    if bool(os.statvfs(mount).f_flag & os.ST_RDONLY) != readonly:
        raise RuntimeError("Unexpected volume write access")
    return info["VolumeUUID"]


def switch(root: Path, action: str) -> None:
    detach(root)
    if action == "unplug":
        return
    if action == "nested":
        print(attach(root / "original.dmg", root / "Music/nested", readonly=True))
        return
    if action == "renumbered":
        attach(root / "other.dmg", root / "parked", readonly=True)
    image = "other.dmg" if action == "other" else "original.dmg"
    print(attach(root / image, root / "drive", readonly=action == "readonly"))


def exercise(test: Path, temp: Path, case: str) -> None:
    root = Path(tempfile.mkdtemp(dir=temp, prefix="apfs-"))
    try:
        for name in ("original", "other"):
            subprocess.run(
                ["hdiutil", "create", "-type", "UDIF", "-size", "256m", "-fs", "APFS",
                 "-volname", name, "-nospotlight", root / f"{name}.dmg"],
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
        print(f"{case}: no attached images, scratch removed")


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
    exercise(artifacts["apfs"], temp, "overwrite")
    exercise(artifacts["apfs"], temp, "candidate")


if __name__ == "__main__":
    main()
