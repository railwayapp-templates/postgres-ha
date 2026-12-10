//! The page cache a full backup leaves behind.
//!
//! pgBackRest reads every file of the data directory through the page cache,
//! and the pages stay cached after it exits: the kernel drops them only when
//! the container reaches its memory limit. A container's memory is metered
//! with its page cache in it, so after each full a database carries, until
//! its next restart, memory that only the backup used.
//!
//! [`snapshot`] records, before the backup, which parts of each file were
//! already cached. [`release`] runs after it and drops the parts that were
//! not. What Postgres had warm before the backup stays warm; what Postgres
//! first read while the backup ran is dropped with the rest, because nothing
//! tells the two readers apart afterwards.

use nix::fcntl::{posix_fadvise, PosixFadviseAdvice};
use nix::libc;
use std::fs::{self, File};
use std::io;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

/// Granularity of the snapshot. A chunk with one cached page before the
/// backup is kept whole, so a hot page keeps its neighbours and a terabyte
/// of data costs a megabyte of snapshot.
const CHUNK_BYTES: u64 = 1 << 20;

/// Not read by a backup: WAL reaches the repository through archive-push.
const SKIPPED_TOP_LEVEL_DIRS: [&str; 2] = ["pg_wal", "pgbackrest-spool"];

/// Which chunks of each file had a cached page when the snapshot was taken.
#[derive(Debug, Default)]
pub struct Snapshot {
    files: Vec<FileSnapshot>,
}

#[derive(Debug)]
struct FileSnapshot {
    path: PathBuf,
    /// Size at snapshot time. Bytes appended later are not the backup's.
    len: u64,
    /// One entry per chunk; true when any of its pages was cached.
    warm: Vec<bool>,
}

/// What [`release`] asked the kernel to drop.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Released {
    pub files: u64,
    pub bytes: u64,
}

/// Record which parts of the files under `root` are in the page cache.
/// A file that cannot be read is left out, so nothing of it is dropped later.
pub fn snapshot(root: &Path) -> Snapshot {
    let mut files = Vec::new();
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            // file_type does not follow symlinks: a tablespace or a relocated
            // pg_wal behind one is left alone.
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                let skipped = dir == root
                    && SKIPPED_TOP_LEVEL_DIRS
                        .iter()
                        .any(|s| entry.file_name() == *s);
                if !skipped {
                    dirs.push(path);
                }
            } else if kind.is_file() {
                if let Some(file) = snapshot_file(path) {
                    files.push(file);
                }
            }
        }
    }
    Snapshot { files }
}

fn snapshot_file(path: PathBuf) -> Option<FileSnapshot> {
    let file = File::open(&path).ok()?;
    let len = file.metadata().ok()?.len();
    if len == 0 {
        return None;
    }
    let resident = residency(&file, len).ok()?;
    Some(FileSnapshot {
        path,
        len,
        warm: warm_chunks(&resident, page_size()),
    })
}

/// Drop from the page cache every chunk the snapshot saw uncached.
pub fn release(snapshot: &Snapshot) -> Released {
    let mut released = Released::default();
    for file in &snapshot.files {
        let ranges = cold_ranges(&file.warm, file.len);
        if ranges.is_empty() {
            continue;
        }
        // Gone since the snapshot (a dropped table, a truncated segment):
        // its pages went with it.
        let Ok(handle) = File::open(&file.path) else {
            continue;
        };
        let mut advised = 0;
        for (offset, len) in ranges {
            // Only clean pages are dropped; a page Postgres dirtied in the
            // meantime stays until it is written back.
            if posix_fadvise(
                handle.as_raw_fd(),
                offset as libc::off_t,
                len as libc::off_t,
                PosixFadviseAdvice::POSIX_FADV_DONTNEED,
            )
            .is_ok()
            {
                advised += len;
            }
        }
        if advised > 0 {
            released.files += 1;
            released.bytes += advised;
        }
    }
    released
}

/// Bytes of page cache charged to this container, from cgroup v2. None where
/// the file is absent (cgroup v1, a test outside a container).
pub fn cgroup_file_bytes() -> Option<u64> {
    parse_memory_stat_file(&fs::read_to_string("/sys/fs/cgroup/memory.stat").ok()?)
}

fn parse_memory_stat_file(stat: &str) -> Option<u64> {
    stat.lines().find_map(|line| {
        let (key, value) = line.split_once(' ')?;
        (key == "file").then(|| value.trim().parse().ok())?
    })
}

fn page_size() -> u64 {
    // SAFETY: sysconf has no preconditions.
    let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if size > 0 {
        size as u64
    } else {
        4096
    }
}

/// One byte per page of `file`, bit 0 set when the page is in the page cache.
/// Mapping a file reads nothing from it, and the mapping is gone on return.
///
/// The kernel answers "cached" for every page of a file the caller neither
/// owns nor can write, which errs toward dropping nothing.
fn residency(file: &File, len: u64) -> io::Result<Vec<u8>> {
    let map_len = usize::try_from(len).map_err(|_| io::ErrorKind::InvalidInput)?;
    let pages = len.div_ceil(page_size()) as usize;
    let mut resident = vec![0u8; pages];
    // SAFETY: a private read-only mapping of a file we hold open, never
    // dereferenced, unmapped before returning. mincore writes one byte per
    // page of the mapping into `resident`, which holds exactly that many.
    unsafe {
        let addr = libc::mmap(
            std::ptr::null_mut(),
            map_len,
            libc::PROT_READ,
            libc::MAP_PRIVATE,
            file.as_raw_fd(),
            0,
        );
        if addr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let rc = libc::mincore(addr, map_len, resident.as_mut_ptr().cast());
        let err = io::Error::last_os_error();
        libc::munmap(addr, map_len);
        if rc != 0 {
            return Err(err);
        }
    }
    Ok(resident)
}

/// Fold per-page residency into per-chunk "had a cached page".
fn warm_chunks(resident: &[u8], page_bytes: u64) -> Vec<bool> {
    let pages_per_chunk = (CHUNK_BYTES / page_bytes).max(1) as usize;
    resident
        .chunks(pages_per_chunk)
        .map(|pages| pages.iter().any(|p| p & 1 == 1))
        .collect()
}

/// `(offset, length)` of each run of chunks with no cached page, clipped to
/// the file's size at snapshot time.
fn cold_ranges(warm: &[bool], len: u64) -> Vec<(u64, u64)> {
    let mut ranges = Vec::new();
    let mut start: Option<u64> = None;
    for (i, is_warm) in warm.iter().enumerate() {
        let offset = i as u64 * CHUNK_BYTES;
        match (is_warm, start) {
            (false, None) => start = Some(offset),
            (true, Some(s)) => {
                ranges.push((s, offset - s));
                start = None;
            }
            _ => {}
        }
    }
    if let Some(s) = start {
        ranges.push((s, len.saturating_sub(s)));
    }
    ranges.retain(|(_, l)| *l > 0);
    ranges
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    const MIB: u64 = 1 << 20;

    #[test]
    fn a_chunk_is_warm_when_any_of_its_pages_is_cached() {
        // Three chunks of 256 pages, then a short one.
        let mut resident = vec![0u8; 256 * 3 + 10];
        resident[5] = 1; // chunk 0
        resident[256 * 2 + 255] = 1; // chunk 2, last page
        assert_eq!(warm_chunks(&resident, 4096), [true, false, true, false]);
        // Bits other than bit 0 are reserved by mincore and mean nothing.
        assert_eq!(warm_chunks(&[2u8; 256], 4096), [false]);
    }

    #[test]
    fn cold_chunks_merge_into_ranges_clipped_to_the_file_size() {
        // warm, cold, cold, warm, cold; the file ends 100 bytes into the
        // last chunk.
        let len = 4 * MIB + 100;
        assert_eq!(
            cold_ranges(&[true, false, false, true, false], len),
            [(MIB, 2 * MIB), (4 * MIB, 100)]
        );
        assert!(cold_ranges(&[true, true], 2 * MIB).is_empty());
        assert_eq!(cold_ranges(&[false, false], 2 * MIB), [(0, 2 * MIB)]);
        assert!(cold_ranges(&[], 0).is_empty());
    }

    #[test]
    fn the_cgroup_file_counter_is_read_by_its_exact_name() {
        let stat = "anon 237568\nfile 491520\nkernel 901120\nfile_mapped 4096\nfile_dirty 0\n";
        assert_eq!(parse_memory_stat_file(stat), Some(491520));
        assert_eq!(parse_memory_stat_file("anon 1\nfile_mapped 2\n"), None);
    }

    fn cached_mib(path: &Path, from_mib: u64, to_mib: u64) -> u64 {
        let file = File::open(path).unwrap();
        let resident = residency(&file, file.metadata().unwrap().len()).unwrap();
        let per_mib = (MIB / page_size()) as usize;
        let pages = &resident[from_mib as usize * per_mib..to_mib as usize * per_mib];
        pages.iter().filter(|p| *p & 1 == 1).count() as u64 / per_mib as u64
    }

    fn drop_whole_file(path: &Path) {
        let file = File::open(path).unwrap();
        posix_fadvise(
            file.as_raw_fd(),
            0,
            0,
            PosixFadviseAdvice::POSIX_FADV_DONTNEED,
        )
        .unwrap();
    }

    /// The whole sequence against the real page cache: what was warm before
    /// the read stays, what the read brought in goes. Skipped on a filesystem
    /// whose pages cannot be dropped (tmpfs), where there is nothing to test.
    #[test]
    fn release_drops_what_a_later_read_cached_and_keeps_what_was_warm() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("base")).unwrap();
        fs::create_dir(dir.path().join("pg_wal")).unwrap();
        let table = dir.path().join("base/16384");
        let wal = dir.path().join("pg_wal/000000010000000000000001");
        for path in [&table, &wal] {
            let mut f = File::create(path).unwrap();
            f.write_all(&vec![7u8; 16 * MIB as usize]).unwrap();
            f.sync_all().unwrap();
            drop_whole_file(path);
        }
        if cached_mib(&table, 0, 16) != 0 {
            eprintln!("skipped: this filesystem does not drop cached pages");
            return;
        }

        // Postgres has the first megabyte warm.
        let mut head = vec![0u8; MIB as usize];
        File::open(&table).unwrap().read_exact(&mut head).unwrap();
        assert!(cached_mib(&table, 0, 1) == 1);

        let before = snapshot(dir.path());

        // The backup reads everything.
        for path in [&table, &wal] {
            let mut all = Vec::new();
            File::open(path).unwrap().read_to_end(&mut all).unwrap();
        }
        assert_eq!(cached_mib(&table, 0, 16), 16);

        let released = release(&before);

        assert_eq!(
            cached_mib(&table, 0, 1),
            1,
            "the megabyte that was warm before the backup must stay cached"
        );
        assert_eq!(
            cached_mib(&table, 8, 16),
            0,
            "the half only the backup read must be dropped"
        );
        assert_eq!(cached_mib(&wal, 0, 16), 16, "pg_wal is not walked");
        assert_eq!(released.files, 1);
        // Read-ahead past the warm megabyte decides how many chunks counted
        // as warm, so the exact figure is the kernel's.
        assert!(released.bytes >= 8 * MIB && released.bytes < 16 * MIB);
    }
}
