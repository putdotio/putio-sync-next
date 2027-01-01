# Disposable Rune probe

Use this external consumer for [#11](https://github.com/putdotio/putio-sync-next/issues/11).
Keep its build, lockfile and test fixtures separate from the Sync workspace.
The status window shows fixed data. It never contacts the daemon or starts a transfer.

## Follow a running Sync service

On Linux or macOS, the separate `activity` example connects to an existing service.
Use a disposable profile with the service already running. From this directory, run:

```sh
SYNC_ACTIVITY_PROFILE=/absolute/path/to/test-profile cargo run --frozen --example activity
```

If signed out, choose **Sign In…** to request a device code. **Open put.io/link**
opens the browser. Enter the code there. **Cancel** or Escape stops future checks;
an approval already being processed may still complete. Request a new code if
the old one expires. The service handles credentials.

With no folder pairs, choose a put.io folder by clicking its name. **Open** lists
its subfolders. Choose an existing local folder with the system picker. **Continue**
asks the service for a download-only preview. Check the paths, size and warnings.
Only **Start Downloads** applies the preview. If the listing changes, review a
fresh preview. This example leaves start-at-login settings alone.

Activity refreshes once a second. The service shares up to 20 active, queued and
recently downloaded files across all pairs. A queued resume appears once it starts.
Time remaining uses the change in received bytes between consecutive snapshots.
The footer shows speed when every running file in the selected folder has a
measurement. Estimates disappear on a stall or settings change. Use the magnifier
to reveal a completed file in Finder or the Linux file manager. If Linux cannot
select the file, Sync asks the desktop to open its containing folder.
The circled × cancels the displayed version of one running or queued download.
Other files keep downloading. Sync remembers the cancellation after restart.
In **Issues**, check the relative path and choose **Restore** to download one
cancelled or locally deleted file. **More files** extends the list. If another
client replaces the plan, check the refreshed list before choosing Restore again.
The CLI also supports `putio-sync plan NAME` and `putio-sync folders restore NAME ID`.
An incomplete private staging file can still take up space.
Open **Network** (⌘, on macOS or Ctrl+, on Linux) to set the shared download
limit in KiB/s. The effective limit shows the lower of the saved shared cap and
the selected folder’s cap. **Restore Default** fills in 1048576 KiB/s.

Choose the value beside the folder name to edit just that folder. **Use Shared
Limit** removes its cap when you save. Clearing the field by hand does not.
Save or cancel a shared edit before switching to a folder. **Save** applies
the change and returns to Activity. **Cancel** discards it.
If another client changes settings, cancel and reopen Network before editing.

Use **Next Folder** to change pairs. Pause and Resume change the selected folder pair
for every client. Closing the window leaves the service running. This example has
no default profile and never launches the service. Headless renders take one snapshot.

On Linux, install the dependencies below including Xvfb and xdotool. Fetch both
workspaces with `cargo fetch --locked` from their respective roots. From the
repository root, run the offline test with a temporary profile and local server:

```sh
cargo build --frozen --manifest-path testing/environments/rune/Cargo.toml --example activity
SYNC_LAB_ACTIVITY="$PWD/testing/environments/rune/target/debug/examples/activity" \
  xvfb-run -a cargo test --frozen -p sync-lab --test desktop_activity -- --ignored --test-threads=1
```

The tests check rendered snapshots and drive the open window by keyboard and mouse.
Sign-in tests use the lab vault and intercept browser launches. They check
cancellation, expiry and approval of a replacement code. The
first-run test sets `SYNC_ACTIVITY_DESTINATION` to preselect an empty directory
instead of opening the system picker. It checks that a changed listing invalidates
confirmation. Activity tests pause and resume from both clients. One moves the
original folder aside and puts an empty folder at the same path. Sync leaves
the replacement alone and stays paused when the original returns. The test
resumes from Activity and checks the downloaded bytes. This simulates a missing
folder on one filesystem. Physical drive removal needs a separate check.

## Try the download-only preview

The [preview](examples/preview.rs) for [#364](https://github.com/putdotio/putio-sync-next/issues/364)
is a separate example. In a disposable desktop profile with the dependencies below, run
`cargo run --frozen --example preview` from this directory. Click controls or use Tab and Enter.
Use Escape to go back from confirmation, the tray menu or the Stop prompt.

1. Review Films → Downloads/Films, choose **Use these folders**, then **Start downloads**.
2. In Activity, pause and resume. Try **Disconnect drive** and **Reconnect** while paused.
   The downloads should stay paused. Switch between light and dark in the title bar.
3. Open **Tray menu** to resume or show Activity. **Quit Desktop** exits the preview.
   **Stop Syncing & Quit…** asks first and records a stop request in memory before exiting.

The folders, progress and drive events are simulated. The tray menu runs inside the window.
Use the original probe for native tray integration. Neither program signs in or moves files.

## Prepare a disposable Ubuntu guest

Use a fresh [Ubuntu 24.04 guest](../ubuntu.yaml) without shared folders, forwarded credentials
or a desktop session. Start with rustup installed for the guest user and on `PATH`.
See the [ARM64 guest bootstrap](../ubuntu.sh#L8-L15) for prerequisites and the verified installer.

From the checkout root, archive the full revision to a new file:

```bash
scratch=$(mktemp -d)
git archive --format=tar -o "$scratch/source.tar" HEAD
```

Copy `source.tar` into the guest and extract it in a fresh directory. Keep the archive for the
negative control. Both copies need [rust-toolchain.toml](../../../rust-toolchain.toml)
at the repository root so rustup can select the pinned toolchain.

Start in the extracted root as a regular user with sudo. Use the same Bash shell through
verification and packaging so `source_dir` and the `offline` function remain available.

```bash
unset RUSTUP_TOOLCHAIN
sudo apt-get update
sudo apt-get install --no-install-recommends build-essential git ca-certificates iproute2 \
  file time pkg-config libwayland-dev libxkbcommon-dev libvulkan1 mesa-vulkan-drivers
rustup toolchain install --no-self-update
cd testing/environments/rune
cargo fetch --locked
```

For packaging, also fetch the CLI's locked dependencies and cross targets before disconnecting:

```bash
sudo apt-get install --no-install-recommends gcc-mingw-w64-x86-64-posix xvfb xauth xdotool \
  libxkbcommon-x11-0 libxcb-xinput0 libxcb-xfixes0 libxcb-randr0 libxcb-shape0 libx11-xcb1
rustup target add aarch64-apple-darwin x86_64-pc-windows-gnu
source_dir=$(git -C "$HOME"/.cargo/git/checkouts/rune-*/966489f rev-parse --show-toplevel)
cargo fetch --locked --manifest-path "$source_dir/crates/rune-cli/Cargo.toml"
```

## Run with loopback only

The Ubuntu wrapper creates a network namespace with only loopback enabled.
Skip the `offline bundle.sh` command if you skipped packaging setup.

```bash
offline() {
  sudo unshare --net bash -ec 'ip link set lo up; exec "$@"' bash \
    setpriv --no-new-privs --reuid "$(id -u)" --regid "$(id -g)" --clear-groups \
    env -i HOME="$(mktemp -d)" CARGO_HOME="$HOME/.cargo" RUSTUP_HOME="$HOME/.rustup" \
    PATH="$(dirname "$(rustup which cargo)"):/usr/bin:/bin" bash "$@"
}
offline verify.sh
offline preview.sh
offline bundle.sh "$source_dir"
```

[Verification](verify.sh) runs [Rune runtime tests](src/tests.rs) and renders two frames
with Mesa software Vulkan. Inspect the PNGs and trees under `target/render.*`.
The [script](activity.json) uses Tab and Enter to pick `src` and paste a magnet.

[Preview verification](preview.sh) runs the example’s keyboard and accessibility tests,
then saves PNGs, trees and replay scripts under `target/preview.*`. Headless captures
start in light mode with reduced motion. Desktop windows start with the system appearance.

[Packaging](bundle.sh) checks the extracted Debian executable, the Windows GUI subsystem,
the installer marker and the setup footer. It also type-checks the macOS target.
The [X11 check](x11.sh) uses a virtual display without a tray or session bus. It times
window detection and Ctrl+Q, focuses the window explicitly and samples RSS after two seconds.
Install the X11 libraries in the guest first. Rune's Debian control file omits runtime dependencies.
All artifacts are unsigned debug builds. Keep them in the guest and destroy it after inspection.

### Negative control

Extract the same full archive into a second empty directory. Keep its `target` directories
separate. From that copy's `testing/environments/rune`, remove the last Enter event and
the preceding comma from `activity.json`. Run `offline verify.sh` in the same shell.
Expect exit 1 and `Folder selected` instead of `Magnet received` in `target/render.*/activity.json`.
A rustup or build failure invalidates the control.

## Hosted native checks

The [manual workflow](../../../.github/workflows/rune.yml) fetches locked dependencies on macOS
and Windows. [The native script](native.sh) links the probe, runs its tests and drives the
packaged executable headlessly with memory backends. It inspects the Windows setup file
without running it. `CARGO_NET_OFFLINE=true` and `--frozen` prevent Cargo downloads.
The hosted jobs leave network access available to other processes.

## What still needs a desktop

- Use disposable macOS and Windows profiles. Test tray launch, activation, focus, screen readers,
  picker cancellation, close, reopen and both quit commands. Measure startup, idle memory and exit.
  A headless `Shell::Quit` shows a request. The stop flag only records intent.
- Try one local file on the tray on macOS. On both systems try the window for a file or text,
  and Paste for HTTP(S) or a magnet with a 40-digit hexadecimal `btih`. Check invalid input.
  A missing tray host should open Activity. Check that closing it leaves no unreachable process.
- Check installed login items and a dummy credential round trip separately. The tests force
  Rune's memory backends. Never run the setup executable or change a personal profile.
- Check install, restart, uninstall and cleanup on each candidate OS floor.
  Rune [defaults to macOS 13](https://github.com/anomalyco/rune/blob/966489f0d58087b2ae6b415f23ec2662a6bbf7c6/crates/rune-cli/src/bundle/cli.rs#L40)
  and [requires 13 for login items](https://github.com/anomalyco/rune/blob/966489f0d58087b2ae6b415f23ec2662a6bbf7c6/crates/rune-shell/src/login_item/macos.rs).
  Its [MSIX manifest](https://github.com/anomalyco/rune/blob/966489f0d58087b2ae6b415f23ec2662a6bbf7c6/crates/rune-cli/src/bundle/windows/msix.rs)
  specifies Windows 10 build 19041. The self-extracting installer needs its own floor test.
