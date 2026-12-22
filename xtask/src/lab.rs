use std::env;
use std::process::{Command, ExitCode};
use std::time::UNIX_EPOCH;

const TEAR: &str = "tear 0.4.0";
/// Tear uses 1 for a failure it found and 3 when it could not run.
const BLOCKED: u8 = 3;
const REMEDY: &str =
    "Install Tear 0.4.0 from https://github.com/anomalyco/tear/releases/tag/v0.4.0";

fn tear() -> Result<(), String> {
    let output = Command::new("tear")
        .arg("--version")
        .output()
        .map_err(|error| format!("{REMEDY} ({error})"))?;
    let found = String::from_utf8_lossy(&output.stdout);
    match found.trim() {
        TEAR => Ok(()),
        found => Err(format!("{REMEDY} (found {found:?})")),
    }
}

/// Everything after the command goes to `tear test`. A hunt without a seed uses `seed`.
fn options(args: &[String], seed: u64) -> Option<Vec<String>> {
    let (command, rest) = args.split_first()?;
    let (mut options, rest) = match command.as_str() {
        "hunt" => {
            let seeded = |arg: &String| arg.starts_with("--seed");
            let seed = ["--seed".into(), seed.to_string()];
            let seed = (!rest.iter().any(seeded)).then_some(seed);
            (seed.into_iter().flatten().collect(), rest)
        }
        "replay" => {
            let (token, rest) = rest.split_first()?;
            let fixed = ["--test", "plans", "--replay", token].map(String::from);
            (Vec::from(fixed), rest)
        }
        _ => return None,
    };
    options.extend(rest.iter().cloned());
    Some(options)
}

fn hunt(options: &[String]) -> Result<ExitCode, String> {
    tear()?;
    let mut build = vec!["build", "--frozen", "-p", "sync-lab", "--bins"];
    if !cfg!(debug_assertions) {
        build.push("--release");
    }
    if !super::run(&build) {
        return Err("Cannot build the lab.".into());
    }
    let host = env::current_exe()
        .map_err(|error| error.to_string())?
        .with_file_name("lab-host");
    let host = host.to_str().ok_or("Use a UTF-8 target path.")?;
    eprintln!("tear test {}", options.join(" "));
    let status = Command::new("tear")
        .args(["test", "--host", &format!("'{host}'")])
        .args(options)
        .status()
        .map_err(|error| error.to_string())?;
    let code = status.code().and_then(|code| u8::try_from(code).ok());
    Ok(code.unwrap_or(BLOCKED).into())
}

pub fn run(args: &[String]) -> ExitCode {
    let seed = UNIX_EPOCH.elapsed().map_or(1, |time| time.as_secs());
    let result = options(args, seed)
        .ok_or_else(|| "usage: cargo xtask lab <hunt|replay TOKEN> [tear test options]".into())
        .and_then(|options| hunt(&options));
    result.unwrap_or_else(|error| {
        eprintln!("{error}");
        BLOCKED.into()
    })
}

#[cfg(test)]
mod tests {
    use super::options;

    #[test]
    fn commands_pass_their_options_to_tear() {
        let parse = |line: &str| {
            let args: Vec<_> = line.split(' ').map(String::from).collect();
            options(&args, 9).map(|options| options.join(" "))
        };
        let hunt = parse("hunt --runs 5000 --seed 7");
        assert_eq!(hunt.as_deref(), Some("--runs 5000 --seed 7"));
        let hunt = parse("hunt --runs 5000");
        assert_eq!(hunt.as_deref(), Some("--seed 9 --runs 5000"));
        let hunt = parse("hunt --seeds 1..4");
        assert_eq!(hunt.as_deref(), Some("--seeds 1..4"));
        let replay = parse("replay tpbt1_x --twice");
        assert_eq!(
            replay.as_deref(),
            Some("--test plans --replay tpbt1_x --twice")
        );
        assert_eq!(parse("replay"), None);
        assert_eq!(parse("bench"), None);
    }
}
