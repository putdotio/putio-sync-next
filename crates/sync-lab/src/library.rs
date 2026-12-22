use std::collections::BTreeMap;
use std::io;
use std::path::PathBuf;

pub(crate) const ROOT: u64 = 0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Content {
    pub seed: u64,
    pub size: u64,
}

fn mix(seed: u64) -> u64 {
    let mut z = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

impl Content {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> usize {
        let left = self.size.saturating_sub(offset);
        let len = buf.len().min(usize::try_from(left).unwrap_or(usize::MAX));
        let (mut at, mut filled) = (offset, 0);
        while filled < len {
            let word = mix(self.seed ^ mix(at / 8)).to_le_bytes();
            let tail = &word[(at % 8) as usize..];
            let count = tail.len().min(len - filled);
            buf[filled..filled + count].copy_from_slice(&tail[..count]);
            filled += count;
            at += count as u64;
        }
        len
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
}

/// The files and folders one account owns.
pub struct Library {
    seed: u64,
    next: u64,
    clock: u64,
    nodes: BTreeMap<u64, Node>,
}

impl Library {
    pub fn new(seed: u64) -> Self {
        Self {
            seed,
            next: 1,
            clock: 0,
            nodes: BTreeMap::new(),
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
            },
        );
        id
    }

    /// Add a folder. Use parent `0` for the library root.
    pub fn folder(&mut self, parent: u64, name: impl Into<String>) -> u64 {
        self.insert(parent, name.into(), None)
    }

    pub fn file(&mut self, parent: u64, name: impl Into<String>, size: u64) -> u64 {
        let content = Content {
            seed: mix(self.seed ^ self.next),
            size,
        };
        self.insert(parent, name.into(), Some((content, content.crc32())))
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

    pub fn move_to(&mut self, id: u64, parent: u64) -> io::Result<()> {
        self.clock += 1;
        let clock = self.clock;
        let node = self.nodes.get_mut(&id).ok_or(io::ErrorKind::NotFound)?;
        node.parent = parent;
        node.updated = clock;
        Ok(())
    }

    /// Remove one item and everything inside it.
    pub fn remove(&mut self, id: u64) -> io::Result<()> {
        self.nodes.remove(&id).ok_or(io::ErrorKind::NotFound)?;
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
        let content = Content { seed: 7, size: 100 };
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
        assert_ne!(content.crc32(), Content { seed: 8, size: 100 }.crc32());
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
