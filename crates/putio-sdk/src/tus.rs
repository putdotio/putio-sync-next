use crate::files::checksum;
use crate::{Client, Error, FileId, Request, Response, Result, Transport};
use base64::{Engine, engine::general_purpose::STANDARD};

const ENDPOINT: &str = "https://upload.put.io/files/";

/// Private upload identity and its expected length.
pub struct Upload {
    url: String,
    length: u64,
}

impl Upload {
    /// Restore an upload from private state. Only accept the HTTPS upload origin.
    pub fn restore(url: &str, length: u64) -> Result<Self> {
        let id = url.strip_prefix(ENDPOINT).ok_or_else(Error::invalid)?;
        if id.is_empty()
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            || i64::try_from(length).is_err()
        {
            return Err(Error::invalid());
        }
        Ok(Self {
            url: url.into(),
            length,
        })
    }

    /// Borrow the secret location for private persistence.
    pub fn location(&self) -> &str {
        &self.url
    }
}

/// Result of probing an interrupted upload.
#[derive(Debug, Eq, PartialEq)]
pub enum UploadState {
    /// The server still needs bytes starting at this offset.
    ResumeAt(u64),
    /// The server has all bytes. Reconcile remote identity before doing anything else.
    ReceiptUnknown,
}

/// Acknowledgment of an upload chunk.
#[derive(Debug, Eq, PartialEq)]
pub enum Append {
    /// More bytes are needed at this offset.
    Continue(u64),
    /// Completed with a remote file ID and optional CRC32.
    File(FileId, Option<u32>),
    /// Completed with a remote transfer ID.
    Transfer(u64),
}

fn request(method: &'static str, url: &str) -> Request {
    Request {
        url: url.into(),
        method,
        headers: vec![("Tus-Resumable", "1.0.0".into())],
        body: vec![],
    }
}

impl<T: Transport> Client<T> {
    async fn tus(&mut self, request: Request, status: u16) -> Result<Response> {
        let response = self.send(request, true).await?;
        if response.status != status || response.header("Tus-Resumable") != Some("1.0.0") {
            return Err(Error::contract());
        }
        for key in ["Putio-File-Id", "Putio-Transfer-Id", "Putio-File-Crc32"] {
            if response
                .headers
                .iter()
                .filter(|(name, _)| name.eq_ignore_ascii_case(key))
                .count()
                > 1
            {
                return Err(Error::contract());
            }
        }
        Ok(response)
    }

    /// Create a fixed-length upload. Preserve torrent files and disable overwrites.
    pub async fn create_upload(
        &mut self,
        name: &str,
        parent: FileId,
        length: u64,
    ) -> Result<Upload> {
        if name.is_empty() || i64::try_from(length).is_err() {
            return Err(Error::invalid());
        }
        let mut req = request("POST", ENDPOINT);
        let metadata = format!(
            "name {},parent_id {},no-torrent {},overwrite {}",
            STANDARD.encode(name),
            STANDARD.encode(parent.get().to_string()),
            STANDARD.encode("true"),
            STANDARD.encode("false")
        );
        req.headers.extend([
            ("Upload-Length", length.to_string()),
            ("Upload-Metadata", metadata),
        ]);
        let response = self.tus(req, 201).await?;
        let location = response.header("Location").ok_or_else(Error::contract)?;
        Upload::restore(location, length).map_err(|_| Error::contract())
    }

    /// Probe an interrupted upload. A full offset or missing session cannot prove completion.
    pub async fn upload_offset(&mut self, upload: &Upload) -> Result<UploadState> {
        let response = self.tus(request("HEAD", &upload.url), 200).await?;
        if response.number("Upload-Length") != Some(upload.length) {
            return Err(Error::contract());
        }
        match response.number("Upload-Offset") {
            Some(n) if n < upload.length => Ok(UploadState::ResumeAt(n)),
            Some(n) if n == upload.length => Ok(UploadState::ReceiptUnknown),
            _ => Err(Error::contract()),
        }
    }

    /// Send one chunk once. A lost acknowledgment requires an offset query.
    pub async fn append(&mut self, upload: &Upload, offset: u64, body: Vec<u8>) -> Result<Append> {
        let end = offset
            .checked_add(body.len() as u64)
            .filter(|n| *n <= upload.length)
            .ok_or_else(Error::invalid)?;
        if body.is_empty() && upload.length != 0 {
            return Err(Error::invalid());
        }
        let mut req = request("PATCH", &upload.url);
        req.headers.extend([
            ("Content-Type", "application/offset+octet-stream".into()),
            ("Upload-Offset", offset.to_string()),
        ]);
        req.body = body;
        let response = self.tus(req, 204).await?;
        if response.number("Upload-Offset") != Some(end) {
            return Err(Error::contract());
        }
        let file = response.header("Putio-File-Id");
        let transfer = response.header("Putio-Transfer-Id");
        match (end == upload.length, file, transfer) {
            (false, None, None) => Ok(Append::Continue(end)),
            (true, Some(_), None) => {
                let id = response
                    .number("Putio-File-Id")
                    .filter(|id| *id > 0)
                    .ok_or_else(Error::contract)?;
                let crc = response
                    .header("Putio-File-Crc32")
                    .map(checksum)
                    .transpose()?;
                Ok(Append::File(FileId::new(id), crc))
            }
            (true, None, Some(_)) => response
                .number("Putio-Transfer-Id")
                .filter(|id| *id > 0)
                .map(Append::Transfer)
                .ok_or_else(Error::contract),
            _ => Err(Error::contract()),
        }
    }

    /// Terminate an incomplete upload.
    pub async fn terminate(&mut self, upload: &Upload) -> Result<()> {
        self.tus(request("DELETE", &upload.url), 204).await?;
        Ok(())
    }
}
