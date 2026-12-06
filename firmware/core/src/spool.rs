//! Bounded, crash-safe on-disk queue of speech segments awaiting upload.
//!
//! Layout: `<root>/spool/<id>_<t>.wav` for queued segments and
//! `<root>/rejected/` for files the server refused. `id` is
//! `<boot:08x>-<boot_tag:08x>-<seq:08x>`: fixed width, so lexical order is
//! chronological across boots. `boot_tag` is a random word drawn each boot,
//! so ids stay unique even if the boot counter repeats (the server drops a
//! repeated id as a duplicate). `t` is `w<unix_ms>` or `b<boot_ms>`. Names in
//! any other shape (including the old two-field ids) are ignored.

use crate::clock::StartedAt;
use crate::config::SAMPLE_RATE;
use crate::wav::{self, HEADER_LEN};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

const PART_EXT: &str = ".part";

/// One queued segment on disk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpoolEntry {
    pub id: String,
    pub started_at: StartedAt,
    pub path: PathBuf,
    /// Whole file size, header included.
    pub bytes: u64,
    pub duration_ms: u64,
}

pub struct Spool {
    dir: PathBuf,
    rejected: PathBuf,
    capacity: u64,
    boot: u32,
    boot_tag: u32,
    seq: u32,
    /// Audio deleted for room and not yet reported to the caller.
    pending_dropped_ms: u64,
    /// Sorted oldest-first by id.
    entries: Vec<SpoolEntry>,
}

pub struct WriteOutcome {
    pub entry: SpoolEntry,
    /// Audio deleted from the queue to make room.
    pub dropped_ms: u64,
}

fn duration_ms(samples: u64) -> u64 {
    samples * 1000 / u64::from(SAMPLE_RATE)
}

fn file_name(id: &str, started_at: StartedAt) -> String {
    match started_at {
        StartedAt::Wall(ms) => format!("{id}_w{ms}.wav"),
        StartedAt::Boot { boot_ms, .. } => format!("{id}_b{boot_ms}.wav"),
    }
}

/// Ids parsed from a spool file name.
struct ParsedName {
    id: String,
    boot: u32,
    boot_tag: u32,
    seq: u32,
    started_at: StartedAt,
}

/// Parses `<8 hex>-<8 hex>-<8 hex>_<w|b><digits>` (no extension).
fn parse_stem(stem: &str) -> Option<ParsedName> {
    let (id, t) = stem.split_once('_')?;
    let mut fields = id.split('-');
    let (boot_s, tag_s, seq_s) = (fields.next()?, fields.next()?, fields.next()?);
    if fields.next().is_some() {
        return None;
    }
    let hex8 = |s: &str| {
        (s.len() == 8 && s.bytes().all(|b| b.is_ascii_hexdigit()))
            .then(|| u32::from_str_radix(s, 16).ok())
            .flatten()
    };
    let boot = hex8(boot_s)?;
    let boot_tag = hex8(tag_s)?;
    let seq = hex8(seq_s)?;
    let started_at = if let Some(d) = t.strip_prefix('w') {
        StartedAt::Wall(d.parse().ok()?)
    } else {
        let d = t.strip_prefix('b')?;
        StartedAt::Boot {
            boot,
            boot_ms: d.parse().ok()?,
        }
    };
    Some(ParsedName {
        id: id.to_owned(),
        boot,
        boot_tag,
        seq,
        started_at,
    })
}

fn entry_from_file(path: PathBuf, id: String, started_at: StartedAt) -> io::Result<SpoolEntry> {
    let meta = fs::metadata(&path)?;
    if !meta.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "not a file"));
    }
    let bytes = meta.len();
    let samples = bytes.saturating_sub(HEADER_LEN as u64) / 2;
    Ok(SpoolEntry {
        id,
        started_at,
        path,
        bytes,
        duration_ms: duration_ms(samples),
    })
}

impl Spool {
    /// Meant to run once per boot with that boot's number and random tag: new
    /// ids continue from the highest seq on disk with the same boot and tag.
    /// Creates dirs, repairs or deletes `.part` files, indexes `.wav` files.
    /// Only the directories are required: a file that cannot be listed,
    /// repaired, renamed or read is skipped, so one bad file never stops
    /// capture at boot.
    pub fn open(root: &Path, capacity_bytes: u64, boot: u32, boot_tag: u32) -> io::Result<Spool> {
        let dir = root.join("spool");
        let rejected = root.join("rejected");
        fs::create_dir_all(&dir)?;
        fs::create_dir_all(&rejected)?;

        let mut entries = Vec::new();
        let mut max_seq: Option<u32> = None;
        for dirent in fs::read_dir(&dir)? {
            let Ok(dirent) = dirent else {
                continue;
            };
            let path = dirent.path();
            let Some(name) = dirent.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let (stem, is_part) = if let Some(s) = name.strip_suffix(".wav.part") {
                (s, true)
            } else if let Some(s) = name.strip_suffix(".wav") {
                (s, false)
            } else {
                continue;
            };
            let Some(parsed) = parse_stem(stem) else {
                continue;
            };
            // Count even files skipped below, so no new id names a file
            // that is still on disk.
            if parsed.boot == boot && parsed.boot_tag == boot_tag {
                max_seq = Some(max_seq.map_or(parsed.seq, |m| m.max(parsed.seq)));
            }
            let path = if is_part {
                // A .part that cannot be opened or repaired is deleted.
                let repaired = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&path)
                    .and_then(|mut f| wav::repair(&mut f))
                    .ok()
                    .flatten();
                if repaired.is_none() {
                    let _ = fs::remove_file(&path);
                    continue;
                }
                let done = dir.join(format!("{stem}.wav"));
                if fs::rename(&path, &done).is_err() {
                    continue;
                }
                done
            } else {
                path
            };
            if let Ok(entry) = entry_from_file(path, parsed.id, parsed.started_at) {
                entries.push(entry);
            }
        }
        entries.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(Spool {
            dir,
            rejected,
            capacity: capacity_bytes,
            boot,
            boot_tag,
            seq: max_seq.map_or(0, |m| m + 1),
            pending_dropped_ms: 0,
            entries,
        })
    }

    /// Queues one segment, first dropping the oldest entries if it would
    /// not fit. A segment larger than the capacity is still written.
    pub fn write(&mut self, started_at: StartedAt, pcm: &[i16]) -> io::Result<WriteOutcome> {
        let num_samples = u32::try_from(pcm.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "segment too long"))?;
        let mut buf = Vec::with_capacity(HEADER_LEN + pcm.len() * 2);
        buf.extend_from_slice(&wav::header(num_samples));
        for s in pcm {
            buf.extend_from_slice(&s.to_le_bytes());
        }
        let new_len = buf.len() as u64;

        // Delete the file first so the index never loses an entry whose file
        // survives; the drop is banked in `pending_dropped_ms` so it is
        // reported even if this write later fails.
        while !self.entries.is_empty() && self.bytes() + new_len > self.capacity {
            match fs::remove_file(&self.entries[0].path) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
            self.pending_dropped_ms += self.entries.remove(0).duration_ms;
        }

        let id = format!("{:08x}-{:08x}-{:08x}", self.boot, self.boot_tag, self.seq);
        let name = file_name(&id, started_at);
        let path = self.dir.join(&name);
        let part = self.dir.join(format!("{name}{PART_EXT}"));
        let res = (|| -> io::Result<()> {
            let mut f = File::create(&part)?;
            f.write_all(&buf)?;
            f.sync_all()?;
            drop(f);
            fs::rename(&part, &path)
        })();
        if let Err(e) = res {
            let _ = fs::remove_file(&part);
            return Err(e);
        }
        self.seq += 1;
        let entry = SpoolEntry {
            id,
            started_at,
            path,
            bytes: new_len,
            duration_ms: duration_ms(u64::from(num_samples)),
        };
        self.entries.push(entry.clone());
        let dropped_ms = self.take_dropped_ms();
        Ok(WriteOutcome { entry, dropped_ms })
    }

    /// Drains the audio dropped for room that no successful `write` has
    /// reported yet (drops made by a write that then failed).
    pub fn take_dropped_ms(&mut self) -> u64 {
        std::mem::take(&mut self.pending_dropped_ms)
    }

    pub fn oldest(&self) -> Option<&SpoolEntry> {
        self.entries.first()
    }

    fn position(&self, id: &str) -> io::Result<usize> {
        self.entries
            .iter()
            .position(|e| e.id == id)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("no spool entry {id}")))
    }

    /// Deletes a queued segment (uploaded successfully).
    pub fn remove(&mut self, id: &str) -> io::Result<()> {
        let i = self.position(id)?;
        match fs::remove_file(&self.entries[i].path) {
            Ok(()) => {}
            // Already gone: still drop the entry or it would block the queue.
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        self.entries.remove(i);
        Ok(())
    }

    /// Moves a segment the server refused into `rejected/`.
    pub fn reject(&mut self, id: &str) -> io::Result<()> {
        let i = self.position(id)?;
        let path = &self.entries[i].path;
        let name = path.file_name().expect("spool entry has a file name");
        fs::rename(path, self.rejected.join(name))?;
        self.entries.remove(i);
        Ok(())
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Total size of all queued files, headers included.
    pub fn bytes(&self) -> u64 {
        self.entries.iter().map(|e| e.bytes).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wav::{HEADER_LEN, header};
    use std::fs;

    /// Boot tag used by the tests (the app draws one from the hardware RNG).
    const TAG: u32 = 0xa;
    const ONE_SEC: usize = 16_000;
    const ONE_SEC_FILE: u64 = (HEADER_LEN + ONE_SEC * 2) as u64;

    fn pcm(n: usize) -> Vec<i16> {
        (0..n).map(|i| (i % 100) as i16).collect()
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    #[test]
    fn spool_opens_on_empty_root_and_reports_zero() {
        let dir = tempfile::tempdir().unwrap();
        let s = Spool::open(dir.path(), 1_000_000, 1, TAG).unwrap();
        assert_eq!(s.len(), 0);
        assert_eq!(s.bytes(), 0);
        assert!(s.oldest().is_none());
        assert!(dir.path().join("spool").is_dir());
        assert!(dir.path().join("rejected").is_dir());
    }

    #[test]
    fn write_then_reopen_preserves_order_and_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let stamps = [
            StartedAt::Wall(1_760_000_000_123),
            StartedAt::Boot {
                boot: 1,
                boot_ms: 5_000,
            },
            StartedAt::Wall(1_760_000_009_000),
        ];
        let lens = [16_000usize, 8_000, 160];
        let mut written = Vec::new();
        {
            let mut s = Spool::open(dir.path(), 10_000_000, 1, TAG).unwrap();
            for (st, n) in stamps.iter().zip(lens) {
                let out = s.write(*st, &pcm(n)).unwrap();
                assert_eq!(out.dropped_ms, 0);
                written.push(out.entry);
            }
        }
        let ids: Vec<&str> = written.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "00000001-0000000a-00000000",
                "00000001-0000000a-00000001",
                "00000001-0000000a-00000002"
            ]
        );
        assert_eq!(written[0].duration_ms, 1000);
        assert_eq!(written[1].duration_ms, 500);
        assert_eq!(written[2].duration_ms, 10);
        assert_eq!(written[0].bytes, ONE_SEC_FILE);

        let s = Spool::open(dir.path(), 10_000_000, 2, TAG).unwrap();
        assert_eq!(s.len(), 3);
        assert_eq!(s.bytes(), written.iter().map(|e| e.bytes).sum::<u64>());
        assert_eq!(s.oldest().unwrap(), &written[0]);
        for (i, e) in s.entries.iter().enumerate() {
            assert_eq!(e, &written[i]);
            assert_eq!(e.started_at, stamps[i]);
            assert!(e.path.is_file());
            assert_eq!(fs::metadata(&e.path).unwrap().len(), e.bytes);
        }
    }

    #[test]
    fn ids_are_unique_across_boots() {
        let dir = tempfile::tempdir().unwrap();
        let a = Spool::open(dir.path(), 1_000_000, 1, TAG)
            .unwrap()
            .write(StartedAt::Wall(1), &pcm(160))
            .unwrap()
            .entry;
        let mut s2 = Spool::open(dir.path(), 1_000_000, 2, TAG).unwrap();
        let b = s2.write(StartedAt::Wall(2), &pcm(160)).unwrap().entry;
        assert_eq!(a.id, "00000001-0000000a-00000000");
        assert_eq!(b.id, "00000002-0000000a-00000000");
        assert!(b.id > a.id);
        assert_eq!(s2.oldest().unwrap().id, a.id);
        // Reopening within the same boot never repeats an id.
        let mut s3 = Spool::open(dir.path(), 1_000_000, 2, TAG).unwrap();
        let c = s3.write(StartedAt::Wall(3), &pcm(160)).unwrap().entry;
        assert_eq!(c.id, "00000002-0000000a-00000001");
    }

    #[test]
    fn same_boot_with_another_tag_never_repeats_an_id() {
        // The boot counter failed to advance (NVS erased or write failed):
        // the per-boot random tag still keeps ids apart.
        let dir = tempfile::tempdir().unwrap();
        let mut ids = Vec::new();
        let mut s1 = Spool::open(dir.path(), 1_000_000, 1, 0x1111_1111).unwrap();
        for i in 0..3 {
            ids.push(s1.write(StartedAt::Wall(i), &pcm(160)).unwrap().entry.id);
        }
        let mut s2 = Spool::open(dir.path(), 1_000_000, 1, 0x2222_2222).unwrap();
        for i in 0..3 {
            ids.push(s2.write(StartedAt::Wall(i), &pcm(160)).unwrap().entry.id);
        }
        assert_eq!(ids[0], "00000001-11111111-00000000");
        assert_eq!(ids[3], "00000001-22222222-00000000");
        let mut uniq = ids.clone();
        uniq.sort();
        uniq.dedup();
        assert_eq!(uniq.len(), ids.len(), "{ids:?}");
        assert_eq!(s2.len(), 6);
    }

    #[test]
    fn old_two_field_names_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let sp = dir.path().join("spool");
        fs::create_dir_all(&sp).unwrap();
        fs::write(sp.join("00000001-00000000_w1.wav"), header(0)).unwrap();
        fs::write(sp.join("00000001-00000001_w2.wav.part"), b"junk").unwrap();
        let s = Spool::open(dir.path(), 1_000_000, 2, TAG).unwrap();
        assert!(s.is_empty());
        assert_eq!(
            names(&sp),
            ["00000001-00000000_w1.wav", "00000001-00000001_w2.wav.part"]
        );
    }

    #[test]
    fn boot_stamp_round_trips_boot_from_id() {
        let dir = tempfile::tempdir().unwrap();
        let st = StartedAt::Boot {
            boot: 7,
            boot_ms: 123_456,
        };
        let e = Spool::open(dir.path(), 1_000_000, 7, TAG)
            .unwrap()
            .write(st, &pcm(160))
            .unwrap()
            .entry;
        assert_eq!(
            e.path.file_name().unwrap().to_str().unwrap(),
            "00000007-0000000a-00000000_b123456.wav"
        );
        let s = Spool::open(dir.path(), 1_000_000, 8, TAG).unwrap();
        assert_eq!(s.oldest().unwrap().started_at, st);
    }

    #[test]
    fn recovers_part_file_with_unfinalised_header() {
        let dir = tempfile::tempdir().unwrap();
        let sp = dir.path().join("spool");
        fs::create_dir_all(&sp).unwrap();
        let mut data = header(0).to_vec();
        for s in pcm(100) {
            data.extend_from_slice(&s.to_le_bytes());
        }
        fs::write(sp.join("00000001-0000000a-00000000_w1.wav.part"), &data).unwrap();
        let s = Spool::open(dir.path(), 1_000_000, 2, TAG).unwrap();
        assert_eq!(s.len(), 1);
        let e = s.oldest().unwrap();
        assert_eq!(e.id, "00000001-0000000a-00000000");
        assert_eq!(e.started_at, StartedAt::Wall(1));
        assert_eq!(e.duration_ms, 6);
        assert_eq!(e.bytes, (HEADER_LEN + 200) as u64);
        assert_eq!(names(&sp), ["00000001-0000000a-00000000_w1.wav"]);
    }

    #[test]
    fn deletes_unrepairable_part_file() {
        let dir = tempfile::tempdir().unwrap();
        let sp = dir.path().join("spool");
        fs::create_dir_all(&sp).unwrap();
        fs::write(sp.join("00000001-0000000a-00000000_w1.wav.part"), b"junk").unwrap();
        fs::write(sp.join("notes.txt"), b"keep me").unwrap();
        let s = Spool::open(dir.path(), 1_000_000, 2, TAG).unwrap();
        assert_eq!(s.len(), 0);
        assert_eq!(names(&sp), ["notes.txt"]);
    }

    #[test]
    fn overflow_drops_oldest_and_reports_duration() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = Spool::open(dir.path(), 2 * ONE_SEC_FILE, 1, TAG).unwrap();
        let a = s.write(StartedAt::Wall(1), &pcm(ONE_SEC)).unwrap();
        let b = s.write(StartedAt::Wall(2), &pcm(ONE_SEC)).unwrap();
        assert_eq!((a.dropped_ms, b.dropped_ms), (0, 0));
        assert_eq!(s.bytes(), 2 * ONE_SEC_FILE);
        let c = s.write(StartedAt::Wall(3), &pcm(ONE_SEC)).unwrap();
        assert_eq!(c.dropped_ms, 1000);
        assert_eq!(s.len(), 2);
        assert_eq!(s.oldest().unwrap().id, b.entry.id);
        assert!(!a.entry.path.exists());
        assert!(b.entry.path.exists());
        assert!(c.entry.path.exists());
        assert_eq!(s.bytes(), 2 * ONE_SEC_FILE);
    }

    #[test]
    fn oversized_segment_is_written_after_emptying() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = Spool::open(dir.path(), ONE_SEC_FILE, 1, TAG).unwrap();
        s.write(StartedAt::Wall(1), &pcm(1600)).unwrap();
        let out = s.write(StartedAt::Wall(2), &pcm(2 * ONE_SEC)).unwrap();
        assert_eq!(out.dropped_ms, 100);
        assert_eq!(s.len(), 1);
        assert_eq!(s.oldest().unwrap().duration_ms, 2000);
    }

    #[test]
    fn reject_moves_file_out_of_queue() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = Spool::open(dir.path(), 1_000_000, 1, TAG).unwrap();
        let a = s.write(StartedAt::Wall(1), &pcm(160)).unwrap().entry;
        let b = s.write(StartedAt::Wall(2), &pcm(160)).unwrap().entry;
        s.reject(&a.id).unwrap();
        assert_eq!(s.len(), 1);
        assert_eq!(s.oldest().unwrap().id, b.id);
        assert_eq!(s.bytes(), b.bytes);
        assert!(!a.path.exists());
        assert_eq!(
            names(&dir.path().join("rejected")),
            ["00000001-0000000a-00000000_w1.wav"]
        );
        assert_eq!(
            s.reject("nope").unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
    }

    #[test]
    fn remove_deletes_file_and_unknown_id_is_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = Spool::open(dir.path(), 1_000_000, 1, TAG).unwrap();
        let a = s.write(StartedAt::Wall(-5), &pcm(160)).unwrap().entry;
        s.remove(&a.id).unwrap();
        assert_eq!(s.len(), 0);
        assert_eq!(s.bytes(), 0);
        assert!(names(&dir.path().join("spool")).is_empty());
        assert_eq!(s.remove(&a.id).unwrap_err().kind(), io::ErrorKind::NotFound);
        // negative wall stamps round-trip
        let e = s.write(StartedAt::Wall(-5), &pcm(160)).unwrap().entry;
        let s2 = Spool::open(dir.path(), 1_000_000, 2, TAG).unwrap();
        assert_eq!(s2.oldest().unwrap().started_at, StartedAt::Wall(-5));
        assert_eq!(s2.oldest().unwrap().id, e.id);
    }

    #[test]
    fn failed_write_after_overflow_still_reports_drop() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = Spool::open(dir.path(), 2 * ONE_SEC_FILE, 1, TAG).unwrap();
        let a = s.write(StartedAt::Wall(1), &pcm(ONE_SEC)).unwrap().entry;
        s.write(StartedAt::Wall(2), &pcm(ONE_SEC)).unwrap();
        // A directory squatting on the next .part name makes the write fail.
        fs::create_dir(
            dir.path()
                .join("spool/00000001-0000000a-00000002_w3.wav.part"),
        )
        .unwrap();
        assert!(s.write(StartedAt::Wall(3), &pcm(ONE_SEC)).is_err());
        assert!(!a.path.exists());
        assert_eq!(s.len(), 1);
        assert_eq!(s.take_dropped_ms(), 1000);
        assert_eq!(s.take_dropped_ms(), 0);
    }

    #[test]
    fn open_survives_unopenable_part_file() {
        let dir = tempfile::tempdir().unwrap();
        let sp = dir.path().join("spool");
        fs::create_dir_all(sp.join("00000001-0000000a-00000000_w1.wav.part")).unwrap();
        fs::write(sp.join("00000001-0000000a-00000001_w2.wav"), header(0)).unwrap();
        let s = Spool::open(dir.path(), 1_000_000, 2, TAG).unwrap();
        assert_eq!(s.len(), 1);
        assert_eq!(s.oldest().unwrap().id, "00000001-0000000a-00000001");
    }

    #[test]
    fn open_skips_part_whose_rename_fails() {
        let dir = tempfile::tempdir().unwrap();
        let sp = dir.path().join("spool");
        fs::create_dir_all(&sp).unwrap();
        let mut data = header(0).to_vec();
        data.extend_from_slice(&[0u8; 200]);
        fs::write(sp.join("00000001-0000000a-00000000_w1.wav.part"), &data).unwrap();
        // A non-empty directory squats on the rename target.
        fs::create_dir_all(sp.join("00000001-0000000a-00000000_w1.wav/x")).unwrap();
        fs::write(sp.join("00000001-0000000a-00000001_w2.wav"), header(0)).unwrap();
        let s = Spool::open(dir.path(), 1_000_000, 2, TAG).unwrap();
        assert_eq!(s.len(), 1);
        assert_eq!(s.oldest().unwrap().id, "00000001-0000000a-00000001");
        // The skipped file still counts toward the next seq of its boot.
        let mut s = Spool::open(dir.path(), 1_000_000, 1, TAG).unwrap();
        let e = s.write(StartedAt::Wall(3), &pcm(160)).unwrap().entry;
        assert_eq!(e.id, "00000001-0000000a-00000002");
    }

    #[cfg(unix)]
    #[test]
    fn open_skips_unreadable_wav() {
        let dir = tempfile::tempdir().unwrap();
        let sp = dir.path().join("spool");
        fs::create_dir_all(&sp).unwrap();
        // A dangling symlink: listed, but its metadata cannot be read.
        std::os::unix::fs::symlink(
            dir.path().join("gone"),
            sp.join("00000001-0000000a-00000000_w1.wav"),
        )
        .unwrap();
        fs::write(sp.join("00000001-0000000a-00000001_w2.wav"), header(0)).unwrap();
        let s = Spool::open(dir.path(), 1_000_000, 2, TAG).unwrap();
        assert_eq!(s.len(), 1);
        assert_eq!(s.oldest().unwrap().id, "00000001-0000000a-00000001");
    }

    #[test]
    fn remove_tolerates_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = Spool::open(dir.path(), 1_000_000, 1, TAG).unwrap();
        let a = s.write(StartedAt::Wall(1), &pcm(160)).unwrap().entry;
        fs::remove_file(&a.path).unwrap();
        s.remove(&a.id).unwrap();
        assert_eq!(s.len(), 0);
        assert!(s.oldest().is_none());
    }
}
