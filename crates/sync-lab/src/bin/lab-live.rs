#[cfg(any(target_os = "macos", target_os = "linux"))]
mod command {
    use std::io::{self, IsTerminal, Read, Write};
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;
    use std::time::Duration;
    use std::{env, process::ExitCode};
    use sync_lab::host;
    use sync_lab::live::{End, Live, SCHEDULE, Say};

    const CONSENT: &str = "--change-files-on-this-account";
    const USAGE: &str = "Pipe the API token of a test account to: cargo xtask lab live --change-files-on-this-account [--clean RUN-DIRECTORY]";

    struct Options {
        revision: String,
        clean: Option<PathBuf>,
    }

    fn options(args: impl IntoIterator<Item = String>) -> Result<Options, String> {
        let (mut consent, mut revision, mut clean) = (false, None, None);
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            match arg.as_str() {
                CONSENT => consent = true,
                "--revision" => revision = args.next(),
                "--clean" => clean = Some(args.next().ok_or(USAGE)?.into()),
                _ => return Err(USAGE.into()),
            }
        }
        if !consent {
            return Err(format!(
                "This changes files on the put.io account of the token. Add {CONSENT} to allow it."
            ));
        }
        Ok(Options {
            revision: revision.unwrap_or_else(|| "unknown".into()),
            clean,
        })
    }

    fn token(input: impl Read) -> Result<String, String> {
        let mut text = String::new();
        let read = input.take(4097).read_to_string(&mut text);
        let token = text.trim_ascii();
        if read.is_err() || token.is_empty() || text.len() > 4096 {
            return Err(USAGE.into());
        }
        Ok(token.into())
    }

    /// The first signal ends the run early, and it still cleans up. A second one ends the process.
    fn watch_signals(stop: Arc<AtomicBool>) -> io::Result<()> {
        for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            let stop = stop.clone();
            let end = move || {
                if stop.swap(true, Ordering::Relaxed) {
                    // SAFETY: `_exit` is safe in a signal handler and needs nothing from the process.
                    unsafe { libc::_exit(1) }
                }
            };
            // SAFETY: the action only changes an atomic value or calls `_exit`.
            unsafe { signal_hook_registry::register(signal, end)? };
        }
        thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(100));
            }
            let _ = writeln!(
                io::stderr(),
                "Interrupted. Cleaning up, which can take 7 minutes. Interrupt again to skip that, and use --clean RUN-DIRECTORY later."
            );
        });
        Ok(())
    }

    fn start() -> Result<End, String> {
        let options = options(env::args().skip(1))?;
        if io::stdin().is_terminal() {
            return Err(USAGE.into());
        }
        let token = token(io::stdin().lock())?;
        let program = env::current_exe().map_err(|error| error.kind().to_string())?;
        let mut live = Live::new(program.with_file_name("lab-daemon"), options.revision);
        live.timeline = env::var_os(host::TIMELINE).as_deref() == Some("1".as_ref());
        live.stand_in = host::stand_in().map_err(|error| error.kind().to_string())?;
        watch_signals(live.stop.clone()).map_err(|error| error.kind().to_string())?;
        let say: &mut Say = &mut |_, text| {
            let _ = writeln!(io::stdout(), "{text}");
        };
        if let Some(home) = options.clean {
            return Ok(live.clean(&env::temp_dir().join(home), &token, say));
        }
        println!(
            "The daemon uses {} and the shipped rules for redirects and tokens.",
            match &live.stand_in {
                Some(_) => "a stand-in for put.io on this computer",
                None => "real put.io addresses",
            }
        );
        println!(
            "It downloads up to {} files at once and checks every {} minutes without notifications. It uses the run directory for secrets and measures memory use.",
            SCHEDULE.0,
            SCHEDULE.1.as_secs() / 60
        );
        println!(
            "Not checked: a new version of a file that was edited on this computer or is still downloading, a folder that was created again, two-way folders, uploads by Sync and sign-in."
        );
        Ok(live.run(&env::temp_dir(), &token, say))
    }

    pub fn run() -> ExitCode {
        match start() {
            Ok(End::Passed) => ExitCode::SUCCESS,
            Ok(End::Failed) => ExitCode::FAILURE,
            Ok(End::NotRun) => 3.into(),
            Err(error) => {
                eprintln!("Not run. {error}");
                3.into()
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn a_run_needs_consent_and_a_token() {
            let parse = |line: &str| options(line.split_whitespace().map(String::from));
            assert!(parse("").is_err_and(|text| text.contains(CONSENT)));
            assert!(parse("--clean x").is_err_and(|text| text.contains(CONSENT)));
            assert!(parse(&format!("{CONSENT} secret")).is_err_and(|text| text == USAGE));
            let clean = parse(&format!("{CONSENT} --clean x")).map(|options| options.clean);
            assert_eq!(clean, Ok(Some("x".into())));
            assert_eq!(token(&b"secret\r\n"[..]), Ok("secret".into()));
            assert!(token(&b" \n"[..]).is_err());
            assert!(token(&[b'x'; 5000][..]).is_err());
        }
    }
}

fn main() -> std::process::ExitCode {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    return command::run();
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        eprintln!("Not run. The lab needs Linux or macOS.");
        3.into()
    }
}
