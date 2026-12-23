#[cfg(any(target_os = "macos", target_os = "linux"))]
#[global_allocator]
static METER: sync_lab::meter::Meter = sync_lab::meter::Meter::new();

fn main() -> std::io::Result<()> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        sync_lab::host::end_with_parent()?;
        METER.serve()?;
        sync_daemon::run(sync_lab::host::install()?)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    Err(std::io::Error::other("The lab needs Linux or macOS."))
}
