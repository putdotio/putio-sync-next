use crate::failure::Failure;
use std::ffi::OsString;
use std::path::PathBuf;

/// How to write each command, and what it does. The first word names the command.
const COMMANDS: &[(&str, &str)] = &[
    ("login", "Sign in to put.io"),
    ("logout", "Sign out and pause every folder"),
    ("add REMOTE LOCAL [--yes]", "Download a put.io folder"),
    (
        "remove NAME [--yes]",
        "Forget a folder and keep both copies",
    ),
    ("apply [--yes]", "Use the folder changes in config.toml"),
    ("restore", "Sign in again with the saved sign-in"),
    ("start", "Start Sync, also after \"stop\""),
    ("stop", "End Sync and keep it off until \"start\""),
    ("autostart [on|off]", "Start Sync at login, or not"),
    ("status [--json]", "Show what Sync does now"),
    ("problems [--json]", "Show what holds files back"),
    ("plan NAME", "Show what Sync would change"),
    ("snapshot", "Show the revision and download limits"),
    (
        "set-limit KIB REVISION",
        "Limit the speed, in KiB per second",
    ),
    (
        "folders limit ID REV NAME KIB|inherit",
        "Set or clear a folder limit in KiB/s",
    ),
    ("tui", "Watch Sync in this terminal"),
    ("folders", "Show the folders on put.io"),
    (
        "folders list ACCOUNT PARENT [AFTER]",
        "Open a folder on put.io",
    ),
    (
        "folders preview ACCOUNT REVISION FILE",
        "Check changed settings",
    ),
    ("folders more TOKEN AFTER", "Show the next page"),
    ("folders apply TOKEN", "Use the settings of a preview"),
    ("folders pause NAME", "Pause one folder"),
    ("folders resume NAME", "Resume one folder"),
    ("folders retry NAME", "Try failed downloads again"),
    (
        "folders restore NAME ID",
        "Get a deleted file or cancelled update",
    ),
];

const HINT: &str = "Run \"putio-sync --help\".";

#[derive(Debug, PartialEq, Eq)]
pub enum Request {
    Help,
    Version,
    Run {
        profile: Option<PathBuf>,
        args: Vec<String>,
    },
}

pub fn help() -> String {
    let mut text = "Download put.io folders to this computer and keep them up to date.\n\nUsage: putio-sync [--profile DIR] COMMAND\n\nCommands:\n".to_owned();
    for (usage, purpose) in COMMANDS {
        text.push_str(&format!("  {usage:<40}{purpose}\n"));
    }
    text.push_str(
        "\nOptions:\n  --profile DIR    Another private folder for the settings and state\n  --yes            Confirm \"add\", \"remove\" or \"apply\", no question\n  --json           One JSON document. Accept new fields and values in it\n  -h, --help       Show this help\n  -V, --version    Show the version\n\nExit codes: 0 done, 1 failed, 2 wrong usage, 3 Sync does not run\n            (status and problems)",
    );
    text
}

/// What is wrong with the arguments of this command.
pub fn wrong(args: &[String]) -> Failure {
    let name = args.first().map_or("", String::as_str);
    let same = |usage: &&str| usage.split(' ').next() == Some(name);
    let known: Vec<_> = COMMANDS.iter().map(|(usage, _)| *usage).collect();
    let known: Vec<_> = known.into_iter().filter(same).collect();
    Failure::Usage(match known.as_slice() {
        [] if name == "operation" => "Wrong arguments for \"operation\".".into(),
        [] if name == "--json" => {
            format!("\"--json\" works only with \"status\" and \"problems\". {HINT}")
        }
        [] if name.starts_with('-') => format!("Unknown option \"{name}\". {HINT}"),
        [] => format!("Unknown command \"{name}\". {HINT}"),
        [usage] if *usage == name => format!("\"{name}\" takes no arguments. {HINT}"),
        known => format!("Wrong arguments. Use:\n  {}", known.join("\n  ")),
    })
}

pub fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Request, Failure> {
    let mut args: Vec<_> = args.into_iter().collect();
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        return Ok(Request::Help);
    }
    let mut profile = None;
    if args.first().is_some_and(|arg| arg == "--profile") {
        if args.len() < 2 || args[1].is_empty() {
            return Err(Failure::Usage(format!(
                "\"--profile\" needs a folder. {HINT}"
            )));
        }
        profile = Some(args.remove(1).into());
        args.remove(0);
    }
    let args = args.into_iter().map(OsString::into_string);
    let args: Vec<String> = args.collect::<Result<_, _>>().map_err(|arg| {
        let shown = arg.to_string_lossy();
        Failure::Usage(format!("\"{shown}\" is not valid text (UTF-8)."))
    })?;
    match args.first().map(String::as_str) {
        None => Err(Failure::Usage(format!(
            "Usage: putio-sync [--profile DIR] COMMAND\n{HINT}"
        ))),
        Some("help") => Ok(Request::Help),
        Some("--version" | "-V") => Ok(Request::Version),
        Some(_) => Ok(Request::Run { profile, args }),
    }
}

#[test]
fn arguments_select_help_the_version_or_a_command() {
    let parse = |args: &[&str]| parse(args.iter().map(OsString::from));
    for args in [
        &["--help"][..],
        &["-h"],
        &["help"],
        &["help", "stop"],
        &["stop", "--help"],
        &["--profile", "p", "stop", "-h"],
    ] {
        assert_eq!(parse(args), Ok(Request::Help), "{args:?}");
    }
    assert_eq!(parse(&["--version"]), Ok(Request::Version));
    let run = |profile: Option<&str>| Request::Run {
        profile: profile.map(PathBuf::from),
        args: vec!["stop".into()],
    };
    assert_eq!(parse(&["stop"]), Ok(run(None)));
    assert_eq!(parse(&["--profile", "p", "stop"]), Ok(run(Some("p"))));
    for args in [
        &[][..],
        &["--profile"],
        &["--profile", ""],
        &["--profile", "p"],
    ] {
        assert!(matches!(parse(args), Err(Failure::Usage(_))), "{args:?}");
    }
}

#[test]
fn the_help_fits_a_terminal_and_hides_test_commands() {
    let help = help();
    assert!(!help.contains("operation"));
    for command in [
        "list", "preview", "more", "apply", "pause", "resume", "retry", "restore",
    ] {
        assert!(help.contains(&format!("  folders {command} ")), "{command}");
    }
    assert!(
        help.lines().all(|line| line.chars().count() <= 80),
        "{help}"
    );
    let text = wrong(&["sotp".into()]).text().to_owned();
    assert_eq!(text, "Unknown command \"sotp\". Run \"putio-sync --help\".");
}
