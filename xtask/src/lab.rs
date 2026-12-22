use std::env;
use std::process::{Command, ExitCode};

const TEAR: &str = "tear 0.4.0";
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

/// Everything after the command goes to `tear test`.
fn options(args: &[String]) -> Option<Vec<String>> {
    let (command, rest) = args.split_first()?;
    let mut options = match command.as_str() {
        "hunt" => Vec::new(),
        "replay" => {
            let (token, rest) = rest.split_first()?;
            let fixed = ["--test", "plans", "--replay", token].map(String::from);
            return Some(fixed.into_iter().chain(rest.iter().cloned()).collect());
        }
        _ => return None,
    };
    options.extend(rest.iter().cloned());
    Some(options)
}

pub fn run(args: &[String]) -> ExitCode {
    let Some(options) = options(args) else {
        eprintln!("usage: cargo xtask lab <hunt|replay TOKEN> [tear test options]");
        return ExitCode::from(2);
    };
    let result = tear().and_then(|()| {
        if !super::run(&["build", "--frozen", "-p", "sync-lab", "--bins"]) {
            return Err("Cannot build the lab.".into());
        }
        let host = env::current_exe()
            .map_err(|error| error.to_string())?
            .with_file_name("lab-host");
        Command::new("tear")
            .args(["test", "--host"])
            .arg(host)
            .args(options)
            .status()
            .map_err(|error| error.to_string())
    });
    match result {
        Ok(status) => {
            let code = status.code().and_then(|code| u8::try_from(code).ok());
            code.unwrap_or(1).into()
        }
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::options;

    #[test]
    fn commands_pass_their_options_to_tear() {
        let parse = |line: &str| {
            let args: Vec<_> = line.split(' ').map(String::from).collect();
            options(&args).map(|options| options.join(" "))
        };
        let hunt = parse("hunt --runs 5000 --seed 7");
        assert_eq!(hunt.as_deref(), Some("--runs 5000 --seed 7"));
        let replay = parse("replay tpbt1_x --twice");
        assert_eq!(
            replay.as_deref(),
            Some("--test plans --replay tpbt1_x --twice")
        );
        assert_eq!(parse("replay"), None);
        assert_eq!(parse("bench"), None);
    }
}
