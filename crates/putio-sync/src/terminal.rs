use std::io::{self, IsTerminal, Write};
use std::path::Path;
use std::sync::mpsc;
use std::time::Duration;
use std::{env, thread};
use sync_client::{Command, Snapshot, call};

fn render(snapshot: Snapshot) -> String {
    let mut text = format!(
        "Revision {} | Download limit: {} KiB/s",
        snapshot.revision, snapshot.download_limit_kib
    );
    if let Some(warning) = snapshot.warning {
        text.push_str(&format!("\n{warning}"));
    }
    text
}

fn watch(profile: &Path) -> io::Result<()> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(io::Error::other("Open the TUI in a terminal."));
    }
    let (quit, input) = mpsc::channel();
    thread::spawn(move || {
        for line in io::stdin().lines() {
            if line.map_or(true, |s| s.trim() == "q") {
                break;
            }
        }
        let _ = quit.send(());
    });
    let mut previous = String::new();
    loop {
        let current = match call(profile, Command::Snapshot) {
            Ok(snapshot) => render(snapshot),
            Err(_) => "Disconnected. Reconnecting…".to_owned(),
        };
        if previous != current {
            print!("\x1b[2J\x1b[Hput.io Sync\n{current}\n\nq + Enter to quit\n");
            io::stdout().flush()?;
            previous = current;
        }
        if input.recv_timeout(Duration::from_millis(50)).is_ok() {
            return Ok(());
        }
    }
}

pub fn run() -> io::Result<()> {
    let usage = || io::Error::other("Use --profile DIR status | tui | set-limit KIB REVISION");
    let args: Vec<_> = env::args().skip(1).collect();
    let [flag, directory, rest @ ..] = args.as_slice() else {
        return Err(usage());
    };
    if flag != "--profile" {
        return Err(usage());
    }
    let profile = Path::new(directory);
    let command = match rest {
        [cmd] if cmd == "tui" => return watch(profile),
        [cmd] if cmd == "status" => Command::Snapshot,
        [cmd, kib, revision] if cmd == "set-limit" => Command::SetLimit {
            kib: kib.parse().map_err(|_| usage())?,
            revision: revision.parse().map_err(|_| usage())?,
        },
        _ => return Err(usage()),
    };
    println!("{}", render(call(profile, command)?));
    Ok(())
}
