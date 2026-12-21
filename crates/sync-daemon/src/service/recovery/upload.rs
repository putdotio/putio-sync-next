use putio_sdk::Upload;
use std::path::Path;
use std::{fs, io};
use sync_core::profile::Profile;
use sync_testkit::api::{APPEND, CREATE, Client, OFFSET};

const TUS: &str = "Tus-Resumable: 1.0.0\r\n";

pub(super) fn enabled(root: &Path, remote: u64) -> io::Result<bool> {
    root.join(format!("drop-upload-reply-{remote}"))
        .try_exists()
}

fn client(root: &Path) -> io::Result<Client> {
    Client::new(
        &fs::read_to_string(root.join("endpoint"))?,
        fs::read_to_string(root.join("credential"))?,
    )
}

fn session(length: u64) -> io::Result<Upload> {
    Upload::restore("https://upload.put.io/files/fixture-1", length).map_err(io::Error::other)
}

pub(super) fn create(root: &Path, length: u64) -> io::Result<Upload> {
    let headers = format!("{TUS}Upload-Length: {length}\r\n");
    let reply = client(root)?.request(CREATE, &headers, &[])?;
    if reply.status != 201 || !reply.headers.lines().any(|line| line == "Location: /tus/1") {
        return Err(io::ErrorKind::InvalidData.into());
    }
    session(length)
}

pub(super) fn resume(
    profile: &mut Profile,
    root: &Path,
    request: &str,
    length: u64,
) -> io::Result<()> {
    let client = client(root)?;
    profile.resume_upload(
        &super::source(root)?,
        request,
        &session(length)?,
        length,
        |_| {
            let reply = client.request(OFFSET, TUS, &[])?;
            let number = |name: &str| {
                reply
                    .headers
                    .lines()
                    .find_map(|line| line.strip_prefix(name))?
                    .parse::<u64>()
                    .ok()
            };
            if reply.status != 200 || number("Upload-Length: ") != Some(length) {
                return Err(io::ErrorKind::InvalidData.into());
            }
            number("Upload-Offset: ").ok_or_else(|| io::ErrorKind::InvalidData.into())
        },
        |_, offset, bytes| {
            let headers = format!(
                "{TUS}Upload-Offset: {offset}\r\nContent-Type: application/offset+octet-stream\r\nX-Fixture-Drop-Reply: 1\r\n"
            );
            match client.request(APPEND, &headers, &bytes) {
                Err(error) => {
                    sync_testkit::save_barrier(root, "UploadReplyLost")?;
                    Err(error)
                }
                Ok(_) => Err(io::Error::other("Expected a lost upload reply.")),
            }
        },
    )?;
    Ok(())
}
