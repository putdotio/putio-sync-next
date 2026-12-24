use crate::client::{number, positive, text};
use crate::{Client, Error, ErrorKind, FileId, Request, Result, Transport};
use serde_json::Value;
use std::collections::HashSet;

/// Remote metadata used for identity and change detection.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct File {
    /// Stable remote identity.
    pub id: FileId,
    /// Containing folder, absent for the root.
    pub parent: Option<FileId>,
    /// Original server name, which can be empty. Validate it before using it as a local path.
    pub name: String,
    /// True for a folder.
    pub folder: bool,
    /// Reported byte count.
    pub size: u64,
    /// Server modification timestamp, absent for a virtual root without a timestamp.
    pub updated_at: Option<String>,
    /// Content checksum when available.
    pub crc32: Option<u32>,
}

pub(crate) fn checksum(value: &str) -> Result<u32> {
    if value.len() != 8 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Error::contract());
    }
    u32::from_str_radix(value, 16).map_err(|_| Error::contract())
}

fn nullable_id(data: &Value, key: &str) -> Result<Option<FileId>> {
    match data.get(key) {
        Some(Value::Null) => Ok(None),
        Some(v) => Ok(Some(FileId::new(number(v)?))),
        None => Err(Error::contract()),
    }
}

impl File {
    fn parse(data: &Value) -> Result<Self> {
        let folder = match text(&data["file_type"])? {
            "FOLDER" => true,
            "FILE" | "AUDIO" | "VIDEO" | "IMAGE" | "ARCHIVE" | "PDF" | "TEXT" | "SWF" => false,
            _ => return Err(Error::contract()),
        };
        let crc32 = match data.get("crc32") {
            Some(Value::Null) => None,
            Some(Value::String(value)) => Some(checksum(value)?),
            _ => return Err(Error::contract()),
        };
        let id = FileId::new(number(&data["id"])?);
        let parent = nullable_id(data, "parent_id")?;
        if (id == FileId::ROOT) != parent.is_none()
            || parent == Some(id)
            || (id == FileId::ROOT && !folder)
        {
            return Err(Error::contract());
        }
        Ok(Self {
            id,
            parent,
            name: data["name"].as_str().ok_or_else(Error::contract)?.into(),
            folder,
            size: number(&data["size"])?,
            updated_at: match data.get("updated_at") {
                Some(Value::Null) if id == FileId::ROOT => None,
                Some(value) => Some(text(value)?.into()),
                None => return Err(Error::contract()),
            },
            crc32,
        })
    }
}

/// Transfer states relevant to file availability.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TransferStatus {
    /// Queued, preparing, downloading or finalizing.
    Pending,
    /// Download complete, still seeding.
    Seeding,
    /// Finished.
    Completed,
    /// The transfer failed.
    Failed,
}

/// A transfer and its associated remote file, if created.
#[derive(Debug, Eq, PartialEq)]
pub struct Transfer {
    /// Transfer identifier.
    pub id: u64,
    /// Associated remote item.
    pub file: Option<FileId>,
    /// Current transfer state.
    pub status: TransferStatus,
}

impl Transfer {
    fn parse(data: &Value) -> Result<Self> {
        let status = match text(&data["status"])? {
            "WAITING"
            | "PREPARING_DOWNLOAD"
            | "IN_QUEUE"
            | "DOWNLOADING"
            | "WAITING_FOR_COMPLETE_QUEUE"
            | "WAITING_FOR_DOWNLOADER"
            | "COMPLETING"
            | "STOPPING"
            | "PREPARING_SEED" => TransferStatus::Pending,
            "SEEDING" => TransferStatus::Seeding,
            "COMPLETED" => TransferStatus::Completed,
            "ERROR" => TransferStatus::Failed,
            _ => return Err(Error::contract()),
        };
        Ok(Self {
            id: positive(&data["id"])?,
            file: nullable_id(data, "file_id")?,
            status,
        })
    }
}

impl<T: Transport> Client<T> {
    async fn pages<Item>(
        &mut self,
        parent: Option<FileId>,
        max_pages: usize,
        mut parse: impl FnMut(&Value) -> Result<Item>,
    ) -> Result<Vec<Item>> {
        if !(1..=1024).contains(&max_pages) {
            return Err(Error::invalid());
        }
        let mut seen = HashSet::new();
        let mut items = Vec::new();
        let mut total = None;
        let mut ids = HashSet::new();
        let (domain, mut request) = match parent {
            Some(id) => (
                "files",
                Request::api(&format!("files/list?parent_id={}&per_page=1000", id.get())),
            ),
            None => ("transfers", Request::api("transfers/list?per_page=1000")),
        };
        for page in 0..max_pages {
            let data = self.api(request).await?;
            if let Some(id) = parent {
                match data.get("parent") {
                    None if page > 0 => {}
                    Some(Value::Null) if id == FileId::ROOT => {}
                    Some(value)
                        if number(&value["id"])? == id.get() && value["file_type"] == "FOLDER" => {}
                    _ => return Err(Error::contract()),
                }
            }
            let values = data[domain]
                .as_array()
                .filter(|v| v.len() <= 1000)
                .ok_or_else(Error::contract)?;
            if let Some(value) = data.get("total") {
                let announced = number(value)?;
                if total
                    .replace(announced)
                    .is_some_and(|previous| previous != announced)
                {
                    return Err(Error::contract());
                }
            }
            for value in values {
                let id = value["id"].as_number().ok_or_else(Error::contract)?;
                if !ids.insert(id.clone()) {
                    return Err(Error::contract());
                }
                if parent == Some(FileId::ROOT)
                    && value["id"] == -2
                    && value["file_type"] == "FOLDER"
                    && value["folder_type"] == "SHARED_ROOT"
                    && value["parent_id"] == 0
                {
                    continue;
                }
                items.push(parse(value)?);
            }
            let cursor = match data.get("cursor") {
                Some(Value::Null) if total.is_some_and(|total| total != ids.len() as u64) => {
                    return Err(Error::contract());
                }
                Some(Value::Null) => return Ok(items),
                Some(v) => text(v)?,
                None => return Err(Error::contract()),
            };
            if !seen.insert(cursor.to_owned()) {
                return Err(Error::new(ErrorKind::RepeatedCursor));
            }
            request = Request::form(
                &format!("{domain}/list/continue?per_page=1000"),
                &[("cursor", cursor)],
            );
        }
        Err(Error::new(ErrorKind::PageLimit))
    }

    /// Fetch owned items within 1–1024 pages, excluding the virtual shared-items root.
    /// An incomplete scan fails without returning partial results.
    pub async fn files(&mut self, parent: FileId, max_pages: usize) -> Result<Vec<File>> {
        self.pages(Some(parent), max_pages, |value| {
            let file = File::parse(value)?;
            if file.parent != Some(parent) {
                return Err(Error::contract());
            }
            Ok(file)
        })
        .await
    }

    /// Fetch one file by identity.
    pub async fn file(&mut self, id: FileId) -> Result<File> {
        let data = self
            .api(Request::api(&format!("files/{}", id.get())))
            .await?;
        let file = File::parse(&data["file"])?;
        if file.id != id {
            return Err(Error::contract());
        }
        Ok(file)
    }

    /// List transfers with the same page budget as [`Self::files`].
    /// The server caps paginated results at 10,000 transfers, including the reported total.
    /// Use [`Self::transfer`] to check a known ID absent from the list.
    pub async fn transfers(&mut self, max_pages: usize) -> Result<Vec<Transfer>> {
        self.pages(None, max_pages, Transfer::parse).await
    }

    /// Look up a transfer returned by the upload server.
    pub async fn transfer(&mut self, id: u64) -> Result<Transfer> {
        if id == 0 {
            return Err(Error::invalid());
        }
        let data = self.api(Request::api(&format!("transfers/{id}"))).await?;
        let transfer = Transfer::parse(&data["transfer"])?;
        if transfer.id != id {
            return Err(Error::contract());
        }
        Ok(transfer)
    }

    /// Create one folder without retrying an ambiguous result.
    pub async fn create_folder(&mut self, parent: FileId, name: &str) -> Result<File> {
        if name.is_empty() {
            return Err(Error::invalid());
        }
        let data = self
            .api(Request::form(
                "files/create-folder",
                &[("parent_id", &parent.get().to_string()), ("name", name)],
            ))
            .await?;
        let file = File::parse(&data["file"])?;
        if !file.folder || file.parent != Some(parent) || file.id == parent {
            return Err(Error::contract());
        }
        Ok(file)
    }

    /// Rename one item.
    pub async fn rename(&mut self, file: FileId, name: &str) -> Result<()> {
        if file == FileId::ROOT || name.is_empty() {
            return Err(Error::invalid());
        }
        self.api(Request::form(
            "files/rename",
            &[("file_id", &file.get().to_string()), ("name", name)],
        ))
        .await?;
        Ok(())
    }

    /// Move one item and reject partial failure.
    pub async fn move_file(&mut self, file: FileId, parent: FileId) -> Result<()> {
        if file == FileId::ROOT || file == parent {
            return Err(Error::invalid());
        }
        let data = self
            .api(Request::form(
                "files/move",
                &[
                    ("file_ids", &file.get().to_string()),
                    ("parent_id", &parent.get().to_string()),
                ],
            ))
            .await?;
        if !data["errors"]
            .as_array()
            .ok_or_else(Error::contract)?
            .is_empty()
        {
            return Err(Error::new(ErrorKind::Api));
        }
        Ok(())
    }

    /// Request normal deletion of one item. Reject skipped or incomplete results.
    pub async fn delete_file(&mut self, file: FileId) -> Result<()> {
        if file == FileId::ROOT {
            return Err(Error::invalid());
        }
        let data = self
            .api(Request::form(
                "files/delete",
                &[("file_ids", &file.get().to_string())],
            ))
            .await?;
        if number(&data["skipped"])? != 0 || data.get("cursor") != Some(&Value::Null) {
            return Err(Error::new(ErrorKind::Api));
        }
        Ok(())
    }
}
