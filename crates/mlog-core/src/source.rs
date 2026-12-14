//! Byte access to a file on disk: positional reads through a bounded block cache, plus change
//! detection (growth, truncation, replacement). The file is never loaded into memory and never
//! memory-mapped (decision D1).

use std::collections::HashMap;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use crate::platform::{self, FileId};

/// Size of a cached block.
pub const BLOCK_SIZE: usize = 64 * 1024;
/// Default cache size: 1024 blocks of 64 KiB.
pub const DEFAULT_CACHE_BYTES: usize = 64 * 1024 * 1024;

/// What changed since the file was last seen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    Unchanged,
    /// The file grew from `from` to `to` bytes.
    Grew {
        from: u64,
        to: u64,
    },
    /// The file got shorter: it was truncated, perhaps then rewritten.
    Shrank {
        from: u64,
        to: u64,
    },
    /// The path now names a different file (rotation, or replaced by an editor).
    Replaced,
    /// Nothing exists at the path any more. The open handle still reads the old file.
    Missing,
}

/// An open file with cached positional reads. Safe to share between threads.
pub struct Source {
    path: Mutex<PathBuf>,
    file: File,
    id: Option<FileId>,
    cache: Mutex<BlockCache>,
}

impl Source {
    pub fn open(path: &Path) -> io::Result<Self> {
        Self::open_with_cache(path, DEFAULT_CACHE_BYTES)
    }

    pub fn open_with_cache(path: &Path, cache_bytes: usize) -> io::Result<Self> {
        let file = File::open(path)?;
        let id = platform::file_id(&file.metadata()?);
        Ok(Source {
            path: Mutex::new(path.to_path_buf()),
            file,
            id,
            cache: Mutex::new(BlockCache::new((cache_bytes / BLOCK_SIZE).max(4))),
        })
    }

    pub fn path(&self) -> PathBuf {
        self.path.lock().unwrap().clone()
    }

    /// Points change detection at a new path after the file was renamed, for example when a
    /// `.partial` file becomes the finished output. The handle is unaffected.
    pub fn set_path(&self, path: &Path) {
        *self.path.lock().unwrap() = path.to_path_buf();
    }

    /// The current length of the open file.
    pub fn len(&self) -> io::Result<u64> {
        Ok(self.file.metadata()?.len())
    }

    pub fn is_empty(&self) -> io::Result<bool> {
        Ok(self.len()? == 0)
    }

    pub fn modified(&self) -> Option<SystemTime> {
        self.file.metadata().and_then(|m| m.modified()).ok()
    }

    /// Reads up to `buf.len()` bytes at `offset` through the block cache. Returns fewer bytes
    /// only at end of file. Use this for small, random reads such as visible lines.
    pub fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let mut filled = 0;
        while filled < buf.len() {
            let pos = offset + filled as u64;
            let block_index = pos / BLOCK_SIZE as u64;
            let within = (pos % BLOCK_SIZE as u64) as usize;
            let block = self.block(block_index)?;
            if within >= block.len() {
                break;
            }
            let n = (block.len() - within).min(buf.len() - filled);
            buf[filled..filled + n].copy_from_slice(&block[within..within + n]);
            filled += n;
            if block.len() < BLOCK_SIZE {
                break; // the last block of the file
            }
        }
        Ok(filled)
    }

    /// Reads without the cache. Use this for large sequential scans (indexing, search), which
    /// would otherwise evict the blocks the view needs.
    pub fn read_uncached(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        platform::read_at(&self.file, buf, offset)
    }

    fn block(&self, index: u64) -> io::Result<Arc<[u8]>> {
        if let Some(block) = self.cache.lock().unwrap().get(index) {
            return Ok(block);
        }
        let mut buf = vec![0u8; BLOCK_SIZE];
        let n = platform::read_at(&self.file, &mut buf, index * BLOCK_SIZE as u64)?;
        buf.truncate(n);
        let block: Arc<[u8]> = buf.into();
        // Only full blocks are cached: the last block of a growing file changes.
        if n == BLOCK_SIZE {
            self.cache.lock().unwrap().insert(index, block.clone());
        }
        Ok(block)
    }

    /// Drops every cached block, after the file shrank or was rewritten.
    pub fn clear_cache(&self) {
        self.cache.lock().unwrap().clear();
    }

    /// Compares the file at the path with the open handle and the length last seen.
    pub fn check(&self, known_len: u64) -> io::Result<Change> {
        let path = self.path();
        let at_path = match std::fs::metadata(&path) {
            Ok(metadata) => metadata,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Change::Missing),
            Err(err) => return Err(err),
        };
        if let (Some(ours), Some(theirs)) = (self.id, platform::file_id(&at_path))
            && ours != theirs
        {
            return Ok(Change::Replaced);
        }
        let len = self.len()?;
        Ok(match len.cmp(&known_len) {
            std::cmp::Ordering::Equal => Change::Unchanged,
            std::cmp::Ordering::Greater => Change::Grew {
                from: known_len,
                to: len,
            },
            std::cmp::Ordering::Less => Change::Shrank {
                from: known_len,
                to: len,
            },
        })
    }
}

/// A least-recently-used cache of fixed-size blocks. Small enough (about 1024 entries) that
/// eviction by linear scan is cheaper than maintaining an ordered structure.
struct BlockCache {
    blocks: HashMap<u64, (Arc<[u8]>, u64)>,
    capacity: usize,
    tick: u64,
}

impl BlockCache {
    fn new(capacity: usize) -> Self {
        BlockCache {
            blocks: HashMap::with_capacity(capacity),
            capacity,
            tick: 0,
        }
    }

    fn get(&mut self, index: u64) -> Option<Arc<[u8]>> {
        self.tick += 1;
        let tick = self.tick;
        self.blocks.get_mut(&index).map(|(block, used)| {
            *used = tick;
            block.clone()
        })
    }

    fn insert(&mut self, index: u64, block: Arc<[u8]>) {
        if self.blocks.len() >= self.capacity
            && !self.blocks.contains_key(&index)
            && let Some(oldest) = self
                .blocks
                .iter()
                .min_by_key(|(_, (_, used))| *used)
                .map(|(key, _)| *key)
        {
            self.blocks.remove(&oldest);
        }
        self.tick += 1;
        self.blocks.insert(index, (block, self.tick));
    }

    fn clear(&mut self) {
        self.blocks.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn pattern(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i % 251) as u8).collect()
    }

    #[test]
    fn cached_reads_match_the_file_across_block_boundaries() {
        let data = pattern(BLOCK_SIZE * 3 + 123);
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(&data).unwrap();
        // A tiny cache forces evictions.
        let source = Source::open_with_cache(file.path(), BLOCK_SIZE * 4).unwrap();
        for (offset, len) in [
            (0, 10),
            (BLOCK_SIZE - 5, 10),
            (BLOCK_SIZE * 2 - 1, BLOCK_SIZE + 2),
            (data.len() - 50, 100),
            (data.len(), 10),
            (data.len() + 10, 10),
        ] {
            let mut buf = vec![0u8; len];
            let n = source.read_at(offset as u64, &mut buf).unwrap();
            let expected = &data[offset.min(data.len())..(offset + len).min(data.len())];
            assert_eq!(&buf[..n], expected, "offset {offset} len {len}");
        }
    }

    #[test]
    fn growth_is_visible_through_the_cache() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(b"first\n").unwrap();
        file.flush().unwrap();
        let source = Source::open(file.path()).unwrap();
        let mut buf = [0u8; 32];
        assert_eq!(source.read_at(0, &mut buf).unwrap(), 6);

        file.write_all(b"second\n").unwrap();
        file.flush().unwrap();
        assert_eq!(source.check(6).unwrap(), Change::Grew { from: 6, to: 13 });
        let n = source.read_at(0, &mut buf).unwrap();
        assert_eq!(&buf[..n], b"first\nsecond\n");
    }

    #[test]
    fn detects_truncation_replacement_and_removal() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.log");
        std::fs::write(&path, b"one\ntwo\n").unwrap();
        let source = Source::open(&path).unwrap();
        assert_eq!(source.check(8).unwrap(), Change::Unchanged);

        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(4)
            .unwrap();
        assert_eq!(source.check(8).unwrap(), Change::Shrank { from: 8, to: 4 });

        let rotated = dir.path().join("app.log.1");
        std::fs::rename(&path, &rotated).unwrap();
        assert_eq!(source.check(4).unwrap(), Change::Missing);

        std::fs::write(&path, b"new file\n").unwrap();
        assert_eq!(source.check(4).unwrap(), Change::Replaced);

        source.set_path(&rotated);
        assert_eq!(source.check(4).unwrap(), Change::Unchanged);
    }
}
