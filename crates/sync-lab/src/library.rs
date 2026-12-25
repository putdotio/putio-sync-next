use hyper::body::Bytes;
use percent_encoding::percent_decode_str;
use std::collections::BTreeMap;
use std::io;
use std::path::PathBuf;

pub(crate) const ROOT: u64 = 0;

/// The bytes of one file. Seeded content is computed on demand, so size costs no memory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Content {
    Seeded { seed: u64, size: u64 },
    Uploaded(Bytes),
}

fn mix(seed: u64) -> u64 {
    let mut z = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

impl Content {
    pub fn size(&self) -> u64 {
        match self {
            Self::Seeded { size, .. } => *size,
            Self::Uploaded(bytes) => bytes.len() as u64,
        }
    }

    pub fn read_at(&self, offset: u64, buf: &mut [u8]) -> usize {
        let left = self.size().saturating_sub(offset);
        let len = buf.len().min(usize::try_from(left).unwrap_or(usize::MAX));
        let seed = match self {
            Self::Seeded { seed, .. } => *seed,
            Self::Uploaded(bytes) => {
                if len > 0 {
                    let start = offset as usize;
                    buf[..len].copy_from_slice(&bytes[start..start + len]);
                }
                return len;
            }
        };
        let (mut at, mut filled) = (offset, 0);
        while filled < len {
            let word = mix(seed ^ mix(at / 8)).to_le_bytes();
            let tail = &word[(at % 8) as usize..];
            let count = tail.len().min(len - filled);
            buf[filled..filled + count].copy_from_slice(&tail[..count]);
            filled += count;
            at += count as u64;
        }
        len
    }

    /// Size and checksum, as put.io lists them.
    pub fn version(&self) -> (u64, u32) {
        (self.size(), self.crc32())
    }

    fn crc32(&self) -> u32 {
        let mut hash = crc32fast::Hasher::new();
        let (mut offset, mut buf) = (0, [0; 8192]);
        loop {
            let count = self.read_at(offset, &mut buf);
            if count == 0 {
                return hash.finalize();
            }
            hash.update(&buf[..count]);
            offset += count as u64;
        }
    }
}

pub(crate) struct Node {
    pub parent: u64,
    pub name: String,
    pub updated: u64,
    pub file: Option<(Content, u32)>,
    /// The checksum is not listed yet.
    pub unlisted: bool,
}

/// One file or folder. Names may repeat inside a folder.
pub struct Item {
    pub id: u64,
    pub parent: u64,
    pub name: String,
    pub folder: bool,
}

/// The files and folders one account owns.
pub struct Library {
    seed: u64,
    next: u64,
    clock: u64,
    nodes: BTreeMap<u64, Node>,
    trash: BTreeMap<u64, Node>,
}

impl Library {
    pub fn new(seed: u64) -> Self {
        Self {
            seed,
            next: 1,
            clock: 0,
            nodes: BTreeMap::new(),
            trash: BTreeMap::new(),
        }
    }

    fn insert(&mut self, parent: u64, name: String, file: Option<(Content, u32)>) -> u64 {
        let id = self.next;
        self.next += 1;
        self.clock += 1;
        self.nodes.insert(
            id,
            Node {
                parent,
                name,
                updated: self.clock,
                file,
                unlisted: false,
            },
        );
        id
    }

    /// Add a folder. Use parent `0` for the library root.
    pub fn folder(&mut self, parent: u64, name: impl Into<String>) -> u64 {
        self.insert(parent, name.into(), None)
    }

    pub fn file(&mut self, parent: u64, name: impl Into<String>, size: u64) -> u64 {
        let content = Content::Seeded {
            seed: mix(self.seed ^ self.next),
            size,
        };
        let crc32 = content.crc32();
        self.insert(parent, name.into(), Some((content, crc32)))
    }

    /// Upload new bytes over a file. put.io deletes the old file, so the new one has another ID.
    pub fn overwrite(&mut self, id: u64, size: u64) -> io::Result<u64> {
        let node = self.nodes.remove(&id).ok_or(io::ErrorKind::NotFound)?;
        Ok(self.file(node.parent, node.name, size))
    }

    /// Replace an item with a copy of itself. The copy and everything inside it have new IDs.
    pub fn renew(&mut self, id: u64) -> io::Result<u64> {
        let node = self.nodes.remove(&id).ok_or(io::ErrorKind::NotFound)?;
        let copy = self.insert(node.parent, node.name, node.file);
        let children: Vec<_> = self.children(id).map(|(id, _)| id).collect();
        for child in children {
            let child = self.renew(child)?;
            self.move_to(child, copy)?;
        }
        Ok(copy)
    }

    /// Give a file new bytes and keep its ID. No known put.io call does this.
    pub fn rewrite(&mut self, id: u64, size: u64) -> io::Result<()> {
        self.next += 1;
        self.clock += 1;
        let content = Content::Seeded {
            seed: mix(self.seed ^ self.next),
            size,
        };
        let crc32 = content.crc32();
        let node = self.nodes.get_mut(&id).ok_or(io::ErrorKind::NotFound)?;
        node.file = Some((content, crc32));
        node.updated = self.clock;
        Ok(())
    }

    /// Leave out the checksum of a file, as put.io does until it has read a new file.
    pub fn hide_checksum(&mut self, id: u64, hidden: bool) -> io::Result<()> {
        let node = self.nodes.get_mut(&id).ok_or(io::ErrorKind::NotFound)?;
        node.unlisted = hidden;
        Ok(())
    }

    /// List a file of any size, for a daemon that must not ask for its bytes.
    pub fn promise(&mut self, parent: u64, name: impl Into<String>, size: u64) -> u64 {
        let content = Content::Seeded { seed: 0, size };
        self.insert(parent, name.into(), Some((content, 1)))
    }

    /// Save finished upload bytes, or refuse as put.io does. It decodes percent codes in the
    /// name. When another item has that name in any letter case, it adds a suffix, or deletes that
    /// item for `overwrite`.
    pub(crate) fn upload(
        &mut self,
        parent: u64,
        name: &str,
        bytes: Bytes,
        overwrite: bool,
    ) -> Option<(u64, u32)> {
        let folder = self.node(parent).is_some_and(|node| node.file.is_none());
        let name = percent_decode_str(name).decode_utf8_lossy().into_owned();
        let valid = !name.trim().is_empty() && !name.contains('/') && name.chars().count() <= 255;
        if !valid || (parent != ROOT && !folder) {
            return None;
        }
        let same = self
            .children(parent)
            .filter(|(_, node)| node.name.to_lowercase() == name.to_lowercase());
        let same: Vec<_> = same.map(|(id, _)| id).collect();
        let name = if overwrite {
            same.into_iter().try_for_each(|id| self.remove(id)).ok()?;
            name
        } else if !same.is_empty() {
            match name.rsplit_once('.') {
                Some((stem, extension))
                    if !stem.is_empty()
                        && !extension.is_empty()
                        && extension == extension.to_lowercase() =>
                {
                    format!("{stem} {}.{extension}", self.next)
                }
                Some((stem, _)) => format!("{stem} {}", self.next),
                None => format!("{name} {}", self.next),
            }
        } else {
            name
        };
        let content = Content::Uploaded(bytes);
        let crc32 = content.crc32();
        Some((self.insert(parent, name, Some((content, crc32))), crc32))
    }

    /// The whole content of one file.
    pub fn bytes(&self, id: u64) -> io::Result<Vec<u8>> {
        let (content, _) = self
            .node(id)
            .and_then(|node| node.file.as_ref())
            .ok_or(io::ErrorKind::NotFound)?;
        let mut bytes = vec![0; usize::try_from(content.size()).map_err(io::Error::other)?];
        content.read_at(0, &mut bytes);
        Ok(bytes)
    }

    /// Spread `folders` nested folders and `files` files below `parent`.
    pub fn grow(&mut self, parent: u64, folders: u64, files: u64) {
        let mut parents = vec![parent];
        for index in 0..folders {
            let at = mix(self.seed ^ mix(index)) as usize % parents.len();
            let name = format!("Séason {index} – 第{index}集");
            parents.push(self.folder(parents[at], name));
        }
        for index in 0..files {
            let draw = mix(self.seed ^ !mix(index));
            let at = draw as usize % parents.len();
            self.file(parents[at], format!("Clip {index:06}.mkv"), draw % 257);
        }
    }

    pub fn rename(&mut self, id: u64, name: impl Into<String>) -> io::Result<()> {
        self.clock += 1;
        let clock = self.clock;
        let node = self.nodes.get_mut(&id).ok_or(io::ErrorKind::NotFound)?;
        node.name = name.into();
        node.updated = clock;
        Ok(())
    }

    /// Move one item. Both folders get a new time, and the item keeps its own.
    pub fn move_to(&mut self, id: u64, parent: u64) -> io::Result<()> {
        self.clock += 1;
        let node = self.nodes.get_mut(&id).ok_or(io::ErrorKind::NotFound)?;
        let old = std::mem::replace(&mut node.parent, parent);
        for folder in [old, parent] {
            if let Some(node) = self.nodes.get_mut(&folder) {
                node.updated = self.clock;
            }
        }
        Ok(())
    }

    /// Bring a removed item and everything inside it back, with the same IDs.
    pub fn restore(&mut self, id: u64) -> io::Result<()> {
        let node = self.trash.remove(&id).ok_or(io::ErrorKind::NotFound)?;
        self.nodes.insert(id, node);
        let inside = self.trash.iter().filter(|(_, node)| node.parent == id);
        let inside: Vec<_> = inside.map(|(id, _)| *id).collect();
        inside.into_iter().try_for_each(|id| self.restore(id))
    }

    /// Remove one item and everything inside it.
    pub fn remove(&mut self, id: u64) -> io::Result<()> {
        let node = self.nodes.remove(&id).ok_or(io::ErrorKind::NotFound)?;
        self.trash.insert(id, node);
        let children: Vec<_> = self.children(id).map(|(id, _)| id).collect();
        children.into_iter().try_for_each(|id| self.remove(id))
    }

    /// Everything below `folder`, by its path relative to that folder.
    pub fn tree(&self, folder: u64) -> BTreeMap<PathBuf, u64> {
        let mut found = BTreeMap::new();
        let mut pending = vec![(folder, PathBuf::new())];
        while let Some((parent, path)) = pending.pop() {
            for (id, node) in self.children(parent) {
                let path = path.join(&node.name);
                if node.file.is_none() {
                    pending.push((id, path.clone()));
                }
                found.insert(path, id);
            }
        }
        found
    }

    /// Every item below `folder`, by ID.
    pub fn items(&self, folder: u64) -> Vec<Item> {
        let (mut found, mut pending) = (Vec::new(), vec![folder]);
        while let Some(parent) = pending.pop() {
            for (id, node) in self.children(parent) {
                let folder = node.file.is_none();
                if folder {
                    pending.push(id);
                }
                found.push(Item {
                    id,
                    parent,
                    name: node.name.clone(),
                    folder,
                });
            }
        }
        found.sort_by_key(|item| item.id);
        found
    }

    pub(crate) fn node(&self, id: u64) -> Option<&Node> {
        self.nodes.get(&id)
    }

    pub(crate) fn children(&self, parent: u64) -> impl Iterator<Item = (u64, &Node)> {
        self.nodes
            .iter()
            .filter(move |(_, node)| node.parent == parent)
            .map(|(id, node)| (*id, node))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_reads_the_same_bytes_from_any_offset() {
        let content = Content::Seeded { seed: 7, size: 100 };
        let mut whole = [0; 128];
        assert_eq!(content.read_at(0, &mut whole), 100);
        for offset in 0..=100 {
            let mut part = [0; 13];
            let count = content.read_at(offset, &mut part);
            let start = offset as usize;
            assert_eq!(count, 13.min(100 - start));
            assert_eq!(part[..count], whole[start..start + count]);
        }
        assert_eq!(content.crc32(), crc32fast::hash(&whole[..100]));
        assert_ne!(
            content.crc32(),
            Content::Seeded { seed: 8, size: 100 }.crc32()
        );
    }

    #[test]
    fn a_seed_reproduces_the_same_library() {
        let build = |seed| {
            let mut library = Library::new(seed);
            library.grow(ROOT, 20, 300);
            library.tree(ROOT)
        };
        assert_eq!(build(42).len(), 320);
        assert_eq!(build(42), build(42));
        assert_ne!(build(42), build(43));
    }
}
