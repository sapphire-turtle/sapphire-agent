//! Minimal WAV (PCM, mono, 16 kHz, 16-bit) header encoding and crash repair.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};

use crate::config::SAMPLE_RATE;

pub const HEADER_LEN: usize = 44;

const BYTES_PER_SAMPLE: u32 = 2;

/// Header for `num_samples` mono 16-bit samples at `SAMPLE_RATE`.
pub fn header(num_samples: u32) -> [u8; HEADER_LEN] {
    let data_len = num_samples.saturating_mul(BYTES_PER_SAMPLE);
    let mut h = [0u8; HEADER_LEN];
    h[0..4].copy_from_slice(b"RIFF");
    h[4..8].copy_from_slice(&data_len.saturating_add(36).to_le_bytes());
    h[8..16].copy_from_slice(b"WAVEfmt ");
    h[16..20].copy_from_slice(&16u32.to_le_bytes()); // fmt chunk size
    h[20..22].copy_from_slice(&1u16.to_le_bytes()); // PCM
    h[22..24].copy_from_slice(&1u16.to_le_bytes()); // mono
    h[24..28].copy_from_slice(&SAMPLE_RATE.to_le_bytes());
    h[28..32].copy_from_slice(&(SAMPLE_RATE * BYTES_PER_SAMPLE).to_le_bytes()); // byte rate
    h[32..34].copy_from_slice(&(BYTES_PER_SAMPLE as u16).to_le_bytes()); // block align
    h[34..36].copy_from_slice(&16u16.to_le_bytes()); // bits per sample
    h[36..40].copy_from_slice(b"data");
    h[40..44].copy_from_slice(&data_len.to_le_bytes());
    h
}

/// Rewrites the RIFF/data sizes from the file length. Ok(Some(samples)) if the
/// file has a valid 44-byte header prefix ("RIFF"…"WAVE"…"fmt "…"data") and
/// at least one whole sample; Ok(None) if it cannot be repaired.
pub fn repair(file: &mut File) -> io::Result<Option<u32>> {
    let len = file.seek(SeekFrom::End(0))?;
    if len < HEADER_LEN as u64 {
        return Ok(None);
    }
    let mut existing = [0u8; HEADER_LEN];
    file.seek(SeekFrom::Start(0))?;
    file.read_exact(&mut existing)?;
    if &existing[0..4] != b"RIFF"
        || &existing[8..12] != b"WAVE"
        || &existing[12..16] != b"fmt "
        || &existing[36..40] != b"data"
    {
        return Ok(None);
    }
    let samples = (len - HEADER_LEN as u64) / u64::from(BYTES_PER_SAMPLE);
    let Ok(samples) = u32::try_from(samples) else {
        return Ok(None);
    };
    if samples == 0
        || samples
            .checked_mul(BYTES_PER_SAMPLE)
            .is_none_or(|n| n > u32::MAX - 36)
    {
        return Ok(None);
    }
    // Drop a trailing partial sample, then rewrite the header.
    file.set_len(HEADER_LEN as u64 + u64::from(samples * BYTES_PER_SAMPLE))?;
    file.seek(SeekFrom::Start(0))?;
    file.write_all(&header(samples))?;
    file.sync_all()?;
    Ok(Some(samples))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u32_at(b: &[u8], i: usize) -> u32 {
        u32::from_le_bytes(b[i..i + 4].try_into().unwrap())
    }

    fn read_all(f: &mut File) -> Vec<u8> {
        f.seek(SeekFrom::Start(0)).unwrap();
        let mut v = Vec::new();
        f.read_to_end(&mut v).unwrap();
        v
    }

    fn file_with(bytes: &[u8]) -> File {
        let mut f = tempfile::tempfile().unwrap();
        f.write_all(bytes).unwrap();
        f
    }

    #[test]
    fn header_is_16k_mono_s16() {
        let h = header(16_000);
        assert_eq!(&h[0..4], b"RIFF");
        assert_eq!(u32::from_le_bytes(h[4..8].try_into().unwrap()), 36 + 32_000);
        assert_eq!(&h[8..16], b"WAVEfmt ");
        assert_eq!(u16::from_le_bytes([h[22], h[23]]), 1);
        assert_eq!(u32::from_le_bytes(h[24..28].try_into().unwrap()), 16_000);
        assert_eq!(u16::from_le_bytes([h[34], h[35]]), 16);
        assert_eq!(&h[36..40], b"data");
        assert_eq!(u32::from_le_bytes(h[40..44].try_into().unwrap()), 32_000);
    }

    #[test]
    fn repair_fixes_sizes_from_length() {
        let mut bytes = header(0).to_vec();
        bytes.extend(std::iter::repeat_n(0x11u8, 200));
        let mut f = file_with(&bytes);
        assert_eq!(repair(&mut f).unwrap(), Some(100));
        let out = read_all(&mut f);
        assert_eq!(out.len(), 244);
        assert_eq!(u32_at(&out, 4), 36 + 200);
        assert_eq!(u32_at(&out, 40), 200);
        assert_eq!(&out[..44], &header(100)[..]);
        assert!(out[44..].iter().all(|&b| b == 0x11));
    }

    #[test]
    fn repair_drops_trailing_odd_byte() {
        let mut bytes = header(0).to_vec();
        bytes.extend(std::iter::repeat_n(0x22u8, 201));
        let mut f = file_with(&bytes);
        assert_eq!(repair(&mut f).unwrap(), Some(100));
        let out = read_all(&mut f);
        assert_eq!(out.len(), 44 + 200);
        assert_eq!(u32_at(&out, 4), 36 + 200);
        assert_eq!(u32_at(&out, 40), 200);
    }

    #[test]
    fn repair_rejects_garbage() {
        let garbage = [0x01u8, 2, 3, 4, 5, 6, 7, 8, 9, 10];
        let mut f = file_with(&garbage);
        assert_eq!(repair(&mut f).unwrap(), None);
        assert_eq!(read_all(&mut f), garbage);
    }

    #[test]
    fn repair_rejects_wrong_tags_in_full_length_header() {
        let mut bytes = header(0).to_vec();
        bytes[36..40].copy_from_slice(b"junk");
        bytes.extend([0u8; 10]);
        let mut f = file_with(&bytes);
        assert_eq!(repair(&mut f).unwrap(), None);
        assert_eq!(read_all(&mut f), bytes);
    }

    #[test]
    fn repair_rejects_header_without_samples() {
        let mut f = file_with(&header(0));
        assert_eq!(repair(&mut f).unwrap(), None);
        assert_eq!(read_all(&mut f).len(), 44);
    }

    #[test]
    fn repair_rejects_header_plus_single_byte() {
        let mut bytes = header(0).to_vec();
        bytes.push(7);
        let mut f = file_with(&bytes);
        assert_eq!(repair(&mut f).unwrap(), None);
    }
}
