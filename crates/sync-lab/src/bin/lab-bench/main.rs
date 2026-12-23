#[cfg(any(target_os = "macos", target_os = "linux"))]
mod bench;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod budget;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod downloads;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod time;

fn main() -> std::process::ExitCode {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    return bench::main();
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    std::process::ExitCode::from(3)
}
