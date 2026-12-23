use crate::files::checksum;
use crate::{ApiCode, Client, Error, FileId, Request, Response, Result, Transport};
use base64::{Engine, engine::general_purpose::STANDARD};

const ENDPOINT: &str = "https://upload.put.io/files/";

/// Private upload identity and its expected length.
pub struct Upload {
    url: String,
    length: u64,
}

impl Upload {
    /// Restore an upload from private state. put.io keeps each upload on one of its servers, so
    /// accept any HTTPS host directly under `put.io` except the API.
    pub fn restore(url: &str, length: u64) -> Result<Self> {
        let (server, id) = url
            .strip_prefix("https://")
            .and_then(|rest| rest.split_once(".put.io/files/"))
            .ok_or_else(Error::invalid)?;
        if server.is_empty()
            || server == "api"
            || !server
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            || id.is_empty()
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

    /// Expected total byte count supplied at creation or restore.
    pub fn length(&self) -> u64 {
        self.length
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
    async fn tus(&mut self, request: Request, status: u16, length: u64) -> Result<Response> {
        let method = request.method;
        let response = self.send(request, true).await.map_err(|mut error| {
            error.code = match (method, error.status) {
                ("PATCH", Some(409)) => Some(ApiCode::OffsetMismatch),
                ("HEAD" | "PATCH" | "DELETE", Some(404 | 410)) => Some(ApiCode::UploadMissing),
                _ => error.code,
            };
            error
        })?;
        if response.status != status || response.header("Tus-Resumable")? != Some("1.0.0") {
            return Err(Error::contract());
        }
        let reported = response.number("Upload-Length")?;
        if reported.is_some_and(|n| n != length)
            || (method == "HEAD" && reported.is_none())
            || response.header("Upload-Defer-Length")?.is_some()
        {
            return Err(Error::contract());
        }
        if method != "PATCH"
            && (response.header("Putio-File-Id")?.is_some()
                || response.header("Putio-Transfer-Id")?.is_some()
                || response.header("Putio-File-Crc32")?.is_some())
        {
            return Err(Error::contract());
        }
        Ok(response)
    }

    /// Create a fixed-length upload. Preserve torrent files and disable overwrites.
    /// A cancelled request or lost reply may have created a session. Do not retry automatically.
    pub async fn create_upload(
        &mut self,
        name: &str,
        parent: FileId,
        length: u64,
    ) -> Result<Upload> {
        self.create(name, parent, length, false).await
    }

    /// Create a fixed-length upload that replaces. When its last byte arrives, put.io deletes every
    /// item with this name in `parent` and gives the new file its own ID. If `parent` disappears,
    /// this can happen in the root folder. The rules of `create_upload` apply.
    pub async fn create_overwrite(
        &mut self,
        name: &str,
        parent: FileId,
        length: u64,
    ) -> Result<Upload> {
        self.create(name, parent, length, true).await
    }

    async fn create(
        &mut self,
        name: &str,
        parent: FileId,
        length: u64,
        overwrite: bool,
    ) -> Result<Upload> {
        if name.is_empty() || i64::try_from(parent.get()).is_err() || i64::try_from(length).is_err()
        {
            return Err(Error::invalid());
        }
        let mut req = request("POST", ENDPOINT);
        let metadata = format!(
            "name {},parent_id {},no-torrent {},overwrite {}",
            STANDARD.encode(name),
            STANDARD.encode(parent.get().to_string()),
            STANDARD.encode("true"),
            STANDARD.encode(overwrite.to_string())
        );
        req.headers.extend([
            ("Upload-Length", length.to_string()),
            ("Upload-Metadata", metadata),
        ]);
        let response = self.tus(req, 201, length).await?;
        if response.number("Upload-Offset")?.is_some_and(|n| n != 0) {
            return Err(Error::contract());
        }
        let location = response.header("Location")?.ok_or_else(Error::contract)?;
        Upload::restore(location, length).map_err(|_| Error::contract())
    }

    /// Probe an interrupted upload. A full offset or missing session cannot prove completion.
    /// Check the source identity and the range of bytes actually sent before resuming.
    pub async fn upload_offset(&mut self, upload: &Upload) -> Result<UploadState> {
        let response = self
            .tus(request("HEAD", &upload.url), 200, upload.length)
            .await?;
        match response.number("Upload-Offset")? {
            Some(n) if n < upload.length => Ok(UploadState::ResumeAt(n)),
            Some(n) if n == upload.length => Ok(UploadState::ReceiptUnknown),
            _ => Err(Error::contract()),
        }
    }

    /// Send one chunk once. After cancellation or a lost acknowledgment, query the offset.
    /// Only the final PATCH can provide a receipt. Never repeat it to obtain a missing receipt.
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
        let response = self.tus(req, 204, upload.length).await?;
        if response.number("Upload-Offset")? != Some(end) {
            return Err(Error::contract());
        }
        let file = response.number("Putio-File-Id")?;
        let transfer = response.number("Putio-Transfer-Id")?;
        let crc = response
            .header("Putio-File-Crc32")?
            .map(checksum)
            .transpose()?;
        const MAX_ID: u64 = i64::MAX as u64;
        match (end == upload.length, file, transfer, crc) {
            (false, None, None, None) => Ok(Append::Continue(end)),
            (true, Some(id @ 1..=MAX_ID), None, crc) => Ok(Append::File(FileId::new(id), crc)),
            (true, None, Some(id @ 1..=MAX_ID), None) => Ok(Append::Transfer(id)),
            _ => Err(Error::contract()),
        }
    }

    /// Terminate an incomplete upload once. A missing session cannot confirm termination.
    pub async fn terminate(&mut self, upload: &Upload) -> Result<()> {
        let response = self
            .tus(request("DELETE", &upload.url), 204, upload.length)
            .await?;
        if response.header("Upload-Offset")?.is_some() {
            return Err(Error::contract());
        }
        Ok(())
    }
}
