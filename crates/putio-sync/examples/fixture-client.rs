#[cfg(windows)]
#[path = "../src/settings.rs"]
mod settings;

#[cfg(windows)]
fn main() -> std::io::Result<()> {
    use std::io;
    sync_testkit::api::reject_ambient_auth()?;
    let mut args = std::env::args().skip(1);
    let usage = || io::Error::other("Use fixture-client PID status | set-limit KIB REVISION");
    let pid = args
        .next()
        .and_then(|s| s.parse::<std::num::NonZeroU32>().ok())
        .ok_or_else(usage)?;
    let command = settings::parse(&args.collect::<Vec<_>>()).ok_or_else(usage)?;
    if std::env::var_os("SYNC_FIXTURE_BARRIER").is_some() {
        use io::{Read, Write};
        println!("ready");
        io::stdout().flush()?;
        let mut signal = [0];
        io::stdin().read_exact(&mut signal)?;
        if signal != [1] {
            return Err(io::ErrorKind::InvalidInput.into());
        }
    }
    let snapshot = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(sync_client::pipe::call(u128::from(pid.get()), command))?;
    println!("{}", settings::summary(&snapshot));
    Ok(())
}

#[cfg(not(windows))]
fn main() -> std::io::Result<()> {
    Err(std::io::ErrorKind::Unsupported.into())
}
