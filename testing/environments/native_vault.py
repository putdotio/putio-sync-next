"""Exercise the daemon's native credential store on a disposable hosted runner."""

from __future__ import annotations

from contextlib import contextmanager
import json
import os
from pathlib import Path
import shlex
import subprocess
import sys
import tempfile
import time

UNLOCK = "dummy-vault-unlock"


def check_output(output: bytes) -> None:
    if b"dummy-vault-" in output:
        raise RuntimeError("Synthetic credential in diagnostics")


@contextmanager
def keychain(root: Path, env: dict[str, str]):
    def security(command: str, *args: str) -> list[str]:
        result = subprocess.run(
            ["/usr/bin/security", command, *args], env=env, cwd=root,
            capture_output=True, timeout=10,
        )
        check_output(result.stdout + result.stderr)
        if result.returncode:
            if (command == "default-keychain" and args == ("-d", "user")
                    and result.returncode == 1 and not result.stdout
                    and result.stderr.strip().endswith(b"A default keychain could not be found.")):
                print("No default keychain in scratch home")
                return []
            operation = "set" if "-s" in args else "run"
            raise RuntimeError(f"Cannot {operation} security {command} ({result.returncode})")
        return shlex.split(result.stdout.decode())

    def settings():
        return (security("default-keychain", "-d", "user"),
                security("list-keychains", "-d", "user"))

    for directory in ("Keychains", "Preferences"):
        (root / "Library" / directory).mkdir(parents=True, mode=0o700)
    default, search = settings()
    if len(default) > 1 or (default and default[0] not in search):
        raise RuntimeError("Cannot restore runner keychain preferences")
    print("Captured runner keychain preferences")
    path = str(root / "isolated.keychain-db")
    try:
        security("create-keychain", "-p", UNLOCK, path)
        security("list-keychains", "-d", "user", "-s", path)
        security("default-keychain", "-d", "user", "-s", path)
        security("unlock-keychain", "-p", UNLOCK, path)
        if settings() != ([path], [path]):
            raise RuntimeError("Temporary keychain is not isolated")
        yield
    finally:
        security("list-keychains", "-d", "user", "-s", *search)
        security("default-keychain", "-d", "user", "-s", *default)
        if Path(path).is_file():
            security("delete-keychain", path)
        if settings() != (default, search) or Path(path).exists():
            raise RuntimeError("Keychain cleanup failed")
        print("Restored runner keychain preferences")


@contextmanager
def daemon(root: Path, env: dict[str, str], *args: str):
    with tempfile.TemporaryFile(dir=root) as log, subprocess.Popen(
        args, env=env, cwd=root, stdin=subprocess.PIPE, stdout=log, stderr=subprocess.STDOUT,
    ) as process:
        try:
            yield process
        finally:
            process.terminate()
            try:
                process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait(timeout=5)
                raise
            log.seek(0)
            check_output(log.read())


def wait_until(process: subprocess.Popen, ready) -> None:
    deadline = time.monotonic() + 10
    while time.monotonic() < deadline and process.poll() is None:
        if ready():
            return
        time.sleep(0.1)
    raise RuntimeError(f"{process.args[0]} did not become ready")


@contextmanager
def secret_service(root: Path, env: dict[str, str]):
    address = f"unix:path={root}/bus"
    env.update(DBUS_SESSION_BUS_ADDRESS=address, XDG_RUNTIME_DIR=str(root),
               XDG_DATA_HOME=str(root / "data"), XDG_CONFIG_HOME=str(root / "config"),
               XDG_CACHE_HOME=str(root / "cache"), GNOME_KEYRING_CONTROL=str(root / "keyring"))
    (root / "keyring").mkdir(mode=0o700)

    def owner() -> bytes:
        result = subprocess.run(
            ["busctl", f"--address={address}", "call", "org.freedesktop.DBus",
             "/org/freedesktop/DBus", "org.freedesktop.DBus", "GetConnectionUnixProcessID",
             "s", "org.freedesktop.secrets"],
            env=env, cwd=root, capture_output=True, timeout=3,
        )
        check_output(result.stdout + result.stderr)
        return result.stdout.strip() if result.returncode == 0 else b""

    with daemon(root, env, "dbus-daemon", "--session", "--nofork", f"--address={address}") as bus:
        wait_until(bus, (root / "bus").is_socket)
        with daemon(root, env, "gnome-keyring-daemon", "--foreground", "--unlock",
                    "--components=secrets", f"--control-directory={root}/keyring") as service:
            service.stdin.write(UNLOCK.encode())
            service.stdin.close()
            expected = f"u {service.pid}".encode()
            wait_until(service, lambda: owner() == expected)
            yield
            if service.poll() is not None or bus.poll() is not None or owner() != expected:
                raise RuntimeError("Private Secret Service owner changed")


def exercise(test: Path, root: Path, env: dict[str, str]) -> None:
    def phase(name: str, *, control: bool = False) -> None:
        result = subprocess.run(
            [test, "--ignored", "--exact", "service::auth::vault::native::profiles", "--nocapture"],
            cwd=root, env={**env, "SYNC_NATIVE_VAULT_PHASE": name},
            stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=30,
        )
        check_output(result.stdout)
        if control:
            if result.returncode != 101 or b"credential survived logout" not in result.stdout:
                raise RuntimeError("Expected the missing logout to fail the check")
            print("Control detected the skipped logout")
        elif result.returncode or f"vault phase complete: {name}".encode() not in result.stdout:
            raise RuntimeError(f"Native vault phase failed: {name} ({result.returncode})")
        else:
            print(f"Fresh process passed: {name}")

    phase("save")
    phase("check-first", control=True)
    phase("logout-first")
    phase("check-first")
    phase("logout-second")
    phase("empty")


def main() -> None:
    platform = {"darwin": "macOS", "linux": "Linux"}.get(sys.platform)
    if (not platform or os.geteuid() == 0 or os.getenv("RUNNER_OS") != platform
            or os.getenv("GITHUB_ACTIONS") != "true" or os.getenv("SYNC_NATIVE_VAULT") != "isolated"
            or os.getenv("RUNNER_ENVIRONMENT") != "github-hosted"):
        raise RuntimeError("Requires explicit opt-in on a hosted macOS or Linux runner")
    temp = Path(os.environ["RUNNER_TEMP"]).resolve(strict=True)
    with (temp / "vault-build.jsonl").open() as build:
        [test] = [Path(row["executable"]) for row in map(json.loads, build)
                  if row.get("executable") and row["target"]["name"] == "sync-daemon"
                  and row["profile"]["test"]]
    with tempfile.TemporaryDirectory(dir=temp, prefix="vault-") as scratch:
        root = Path(scratch)
        for name in ("first", "second"):
            (root / name).mkdir(mode=0o700)
        env = {"PATH": "/usr/bin:/bin", "HOME": scratch, "TMPDIR": scratch,
               "RUNNER_TEMP": str(temp), "GITHUB_ACTIONS": "true", "RUNNER_ENVIRONMENT": "github-hosted"}
        store = keychain if platform == "macOS" else secret_service
        with store(root, env):
            exercise(test, root, env)
    print("Private vault removed; no dummy credentials in diagnostics")


if __name__ == "__main__":
    try:
        main()
    except RuntimeError as error:
        sys.exit(str(error))
    except Exception as error:
        sys.exit(f"Native vault setup or cleanup failed: {type(error).__name__}")
