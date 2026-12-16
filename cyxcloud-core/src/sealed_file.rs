//! Sealed files: the format a client encrypts a file into before it uploads
//! it, so the gateway and the storage nodes only ever hold ciphertext
//! (TOFIX176 phase 3).
//!
//! The construction is the one `age` uses for its payload, on AES-256-GCM:
//!
//! - a fresh random 32-byte salt per file;
//! - HKDF-SHA256(ikm = the dataset key, salt) gives the file's own payload key
//!   and a 32-byte key commitment (the AWS Encryption SDK's committing-key
//!   idea), so a wrong key is refused before any segment is tried and one
//!   ciphertext can never open under two keys;
//! - the plaintext is cut into 64 KiB segments, each sealed with AES-256-GCM
//!   under the STREAM construction (Hoang, Reyhanitabar, Rogaway, Vizar 2015)
//!   as the `aead` crate implements it (`StreamBE32`): nonce = 7 zero bytes ||
//!   32-bit big-endian segment number || last-segment flag.
//!
//! Layout (all lengths fixed by the version byte):
//!
//! ```text
//! "CYXSEAL" 0x01 | salt (32) | commitment (32) | segment 0 | segment 1 | ... | last segment
//! segment = AES-256-GCM(payload key, nonce(i, last), 64 KiB of plaintext) = 64 KiB + 16-byte tag
//! the last segment holds 1..=64 KiB (0 only when the file is empty, then it is the only one)
//! ```
//!
//! Why each attack fails:
//! - nonce reuse: every file has its own derived key, and within a file every
//!   segment number is used once;
//! - a changed byte: the segment's tag fails (header bytes change the derived
//!   key or the commitment);
//! - reordered segments: segment i only opens with nonce i;
//! - a segment from another file: other salt, other key;
//! - truncation at a segment boundary: the new last segment was sealed with the
//!   flag off, so it fails as a last segment; appending after the last segment
//!   fails because a flagged segment cannot open as a middle one;
//! - a wrong key: the commitment differs.
//!
//! What it does not hide: the file's size (to within 16 bytes per 64 KiB), its
//! name and when it was written. Swapping one whole sealed file for another
//! sealed under the same key is caught only by a manifest that names each
//! file's salt (see the design note).
//!
//! Range reads: segment i of a file sits at a fixed offset, so a reader
//! fetches the header and the segments a plaintext range touches
//! ([`segment_span`]) and opens only those ([`FileOpener::open_range`]).

use crate::crypto::{EncryptionKey, KEY_SIZE, TAG_SIZE};
use aes_gcm::aead::generic_array::GenericArray;
use aes_gcm::aead::stream::{NewStream, StreamBE32, StreamPrimitive};
use aes_gcm::aead::{KeyInit, OsRng};
use aes_gcm::Aes256Gcm;
use std::fmt;
use std::ops::Range;

/// The first 8 bytes of every sealed file: a name and the format version.
pub const MAGIC: [u8; 8] = *b"CYXSEAL\x01";
/// Random salt per file (HKDF salt).
pub const SALT_LEN: usize = 32;
/// Key commitment stored in the header.
pub const COMMITMENT_LEN: usize = 32;
/// Header: magic, salt, commitment.
pub const HEADER_LEN: usize = MAGIC.len() + SALT_LEN + COMMITMENT_LEN;
/// Plaintext bytes per segment.
pub const SEGMENT_PLAIN: usize = 64 * 1024;
/// Sealed bytes per full segment.
pub const SEGMENT_SEALED: usize = SEGMENT_PLAIN + TAG_SIZE;

const PAYLOAD_INFO: &[u8] = b"cyxcloud sealed file v1 payload key";
const COMMITMENT_INFO: &[u8] = b"cyxcloud sealed file v1 key commitment";
/// STREAM nonce prefix: 12-byte GCM nonce minus the 4-byte counter and the
/// 1-byte flag. Zero is safe because every file has its own key.
const NONCE_PREFIX: [u8; 7] = [0u8; 7];
/// Segments are numbered with a u32.
const MAX_SEGMENTS: u64 = u32::MAX as u64 + 1;

/// Why a sealed file was refused (or could not be made).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SealError {
    /// The bytes do not start with the sealed-file magic.
    NotSealed,
    /// A sealed file of a format version this build does not read.
    UnknownVersion(u8),
    /// The key is not the one the file was sealed with.
    WrongKey,
    /// Segment `n` did not authenticate: changed, moved, or from another file.
    Segment(u64),
    /// The file ends before its last segment, or continues after it.
    BadLength,
    /// A plaintext range outside the file.
    Range,
    /// More than 2^32 segments (256 TiB).
    TooLarge,
}

impl fmt::Display for SealError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SealError::NotSealed => write!(f, "not an encrypted CyxCloud file"),
            SealError::UnknownVersion(v) => write!(
                f,
                "encrypted with format version {}, which this program does not read (update it)",
                v
            ),
            SealError::WrongKey => write!(f, "the key is not the one this file was encrypted with"),
            SealError::Segment(n) => write!(
                f,
                "part {} of the encrypted file failed its check (changed, moved or from another file); nothing from it is used",
                n
            ),
            SealError::BadLength => write!(
                f,
                "the encrypted file is cut short or has bytes added after its end"
            ),
            SealError::Range => write!(f, "the range is outside the file"),
            SealError::TooLarge => write!(f, "the file is too large to encrypt (256 TiB at most)"),
        }
    }
}

impl std::error::Error for SealError {}

/// True when `prefix` (the first bytes of a file) starts like a sealed file of
/// any version.
pub fn is_sealed(prefix: &[u8]) -> bool {
    prefix.len() >= MAGIC.len() && prefix[..MAGIC.len() - 1] == MAGIC[..MAGIC.len() - 1]
}

/// Segments a plaintext of `plain_len` bytes is sealed into (an empty file
/// still has one).
fn segment_count(plain_len: u64) -> u64 {
    plain_len.div_ceil(SEGMENT_PLAIN as u64).max(1)
}

/// The sealed size of a plaintext of `plain_len` bytes.
pub fn sealed_len(plain_len: u64) -> u64 {
    HEADER_LEN as u64 + plain_len + segment_count(plain_len) * TAG_SIZE as u64
}

/// The plaintext size of a sealed file of `sealed_len` bytes, or BadLength
/// when no plaintext seals to that size.
pub fn plain_len(sealed_len: u64) -> Result<u64, SealError> {
    let body = sealed_len
        .checked_sub(HEADER_LEN as u64)
        .ok_or(SealError::BadLength)?;
    if body < TAG_SIZE as u64 {
        return Err(SealError::BadLength);
    }
    let segments = body.div_ceil(SEGMENT_SEALED as u64);
    let last = body - (segments - 1) * SEGMENT_SEALED as u64;
    // A last segment of only a tag is the empty file, and nothing else.
    if last <= TAG_SIZE as u64 && segments > 1 {
        return Err(SealError::BadLength);
    }
    Ok(body - segments * TAG_SIZE as u64)
}

/// HKDF-SHA256 (RFC 5869) of `ikm` with `salt` and `info`, 32 bytes: the
/// one key derivation of the sealed format, also for keys that wrap keys.
pub fn hkdf_sha256(ikm: &[u8], salt: &[u8], info: &[u8]) -> [u8; 32] {
    let mut out = [0u8; 32];
    hkdf::Hkdf::<sha2::Sha256>::new(Some(salt), ikm)
        .expand(info, &mut out)
        .expect("32 bytes is a valid HKDF-SHA256 length");
    out
}

/// The file's payload key and key commitment from the dataset key and salt.
fn derive(key: &EncryptionKey, salt: &[u8]) -> ([u8; KEY_SIZE], [u8; COMMITMENT_LEN]) {
    (
        hkdf_sha256(key.as_bytes(), salt, PAYLOAD_INFO),
        hkdf_sha256(key.as_bytes(), salt, COMMITMENT_INFO),
    )
}

fn stream_for(payload: &mut [u8; KEY_SIZE]) -> StreamBE32<Aes256Gcm> {
    let cipher = Aes256Gcm::new_from_slice(payload).expect("a 32-byte AES-256 key");
    payload.iter_mut().for_each(|b| *b = 0);
    StreamBE32::from_aead(cipher, GenericArray::from_slice(&NONCE_PREFIX))
}

/// Encrypts one file as it is read: `push` plaintext in pieces of any size,
/// then `finish`. The output, concatenated, is the sealed file.
pub struct Sealer {
    stream: StreamBE32<Aes256Gcm>,
    header: Option<[u8; HEADER_LEN]>,
    pending: Vec<u8>,
    next: u64,
}

impl Sealer {
    /// A new file under `key` (the dataset key), with a fresh random salt.
    pub fn new(key: &EncryptionKey) -> Self {
        use rand::RngCore;
        let mut salt = [0u8; SALT_LEN];
        OsRng.fill_bytes(&mut salt);
        let (mut payload, commitment) = derive(key, &salt);
        let mut header = [0u8; HEADER_LEN];
        header[..MAGIC.len()].copy_from_slice(&MAGIC);
        header[MAGIC.len()..MAGIC.len() + SALT_LEN].copy_from_slice(&salt);
        header[MAGIC.len() + SALT_LEN..].copy_from_slice(&commitment);
        Self {
            stream: stream_for(&mut payload),
            header: Some(header),
            pending: Vec::with_capacity(SEGMENT_PLAIN * 2),
            next: 0,
        }
    }

    fn seal_segment(
        &mut self,
        plain: &[u8],
        last: bool,
        out: &mut Vec<u8>,
    ) -> Result<(), SealError> {
        if self.next >= MAX_SEGMENTS {
            return Err(SealError::TooLarge);
        }
        let mut buffer = Vec::with_capacity(plain.len() + TAG_SIZE);
        buffer.extend_from_slice(plain);
        self.stream
            .encrypt_in_place(self.next as u32, last, &[], &mut buffer)
            .map_err(|_| SealError::TooLarge)?;
        out.extend_from_slice(&buffer);
        self.next += 1;
        Ok(())
    }

    fn take_header(&mut self, out: &mut Vec<u8>) {
        if let Some(header) = self.header.take() {
            out.extend_from_slice(&header);
        }
    }

    /// Adds plaintext; returns the sealed bytes that are ready (the header
    /// first). A full segment is held back until more plaintext shows it is
    /// not the last.
    pub fn push(&mut self, plain: &[u8]) -> Result<Vec<u8>, SealError> {
        let mut out = Vec::new();
        self.take_header(&mut out);
        let mut input = plain;
        // Top up a started segment; seal it once more input follows it.
        if !self.pending.is_empty() {
            let take = (SEGMENT_PLAIN - self.pending.len()).min(input.len());
            self.pending.extend_from_slice(&input[..take]);
            input = &input[take..];
            if input.is_empty() {
                return Ok(out);
            }
            let full = std::mem::take(&mut self.pending);
            self.seal_segment(&full, false, &mut out)?;
        }
        // Whole segments straight from the input (no copy of the file).
        out.reserve((input.len() / SEGMENT_PLAIN) * SEGMENT_SEALED);
        while input.len() > SEGMENT_PLAIN {
            self.seal_segment(&input[..SEGMENT_PLAIN], false, &mut out)?;
            input = &input[SEGMENT_PLAIN..];
        }
        self.pending.extend_from_slice(input);
        Ok(out)
    }

    /// Seals what is left as the last segment.
    pub fn finish(mut self) -> Result<Vec<u8>, SealError> {
        let mut out = Vec::new();
        self.take_header(&mut out);
        let pending = std::mem::take(&mut self.pending);
        self.seal_segment(&pending, true, &mut out)?;
        Ok(out)
    }
}

/// Opens the segments of one sealed file in any order (range reads), once
/// its header has been checked against the key.
pub struct FileOpener {
    stream: StreamBE32<Aes256Gcm>,
}

impl FileOpener {
    /// Checks `header` (the first [`HEADER_LEN`] bytes of the file) against
    /// `key`.
    pub fn new(key: &EncryptionKey, header: &[u8]) -> Result<Self, SealError> {
        if !is_sealed(header) {
            return Err(SealError::NotSealed);
        }
        if header[MAGIC.len() - 1] != MAGIC[MAGIC.len() - 1] {
            return Err(SealError::UnknownVersion(header[MAGIC.len() - 1]));
        }
        if header.len() < HEADER_LEN {
            return Err(SealError::BadLength);
        }
        let salt = &header[MAGIC.len()..MAGIC.len() + SALT_LEN];
        let stored = &header[MAGIC.len() + SALT_LEN..HEADER_LEN];
        let (mut payload, commitment) = derive(key, salt);
        use subtle::ConstantTimeEq;
        if !bool::from(commitment.as_slice().ct_eq(stored)) {
            payload.iter_mut().for_each(|b| *b = 0);
            return Err(SealError::WrongKey);
        }
        Ok(Self {
            stream: stream_for(&mut payload),
        })
    }

    /// Opens segment `index` (sealed bytes, tag included); `last` says whether
    /// the reader expects it to be the file's last.
    pub fn open_segment(
        &self,
        index: u64,
        last: bool,
        sealed: &[u8],
    ) -> Result<Vec<u8>, SealError> {
        if index >= MAX_SEGMENTS {
            return Err(SealError::Range);
        }
        if sealed.len() < TAG_SIZE || sealed.len() > SEGMENT_SEALED {
            return Err(SealError::Segment(index));
        }
        let mut buffer = sealed.to_vec();
        self.stream
            .decrypt_in_place(index as u32, last, &[], &mut buffer)
            .map_err(|_| SealError::Segment(index))?;
        Ok(buffer)
    }

    /// The plaintext bytes `range` of a sealed file of `sealed_total` bytes,
    /// from `span`: the file's bytes at [`segment_span`]`(sealed_total, range)`.
    pub fn open_range(
        &self,
        sealed_total: u64,
        range: Range<u64>,
        span: &[u8],
    ) -> Result<Vec<u8>, SealError> {
        let where_ = segment_span(sealed_total, range.clone())?;
        if span.len() as u64 != where_.end - where_.start {
            return Err(SealError::BadLength);
        }
        if range.is_empty() {
            return Ok(Vec::new());
        }
        let segments = segment_count(plain_len(sealed_total)?);
        let first = range.start / SEGMENT_PLAIN as u64;
        let mut plain = Vec::with_capacity(span.len());
        for (i, sealed) in span.chunks(SEGMENT_SEALED).enumerate() {
            let index = first + i as u64;
            plain.extend_from_slice(&self.open_segment(index, index + 1 == segments, sealed)?);
        }
        let skip = (range.start - first * SEGMENT_PLAIN as u64) as usize;
        let len = (range.end - range.start) as usize;
        Ok(plain[skip..skip + len].to_vec())
    }
}

/// The bytes of a sealed file of `sealed_total` bytes that hold the plaintext
/// `range`: whole segments, the first [`HEADER_LEN`] bytes not included.
pub fn segment_span(sealed_total: u64, range: Range<u64>) -> Result<Range<u64>, SealError> {
    let total = plain_len(sealed_total)?;
    if range.start > range.end || range.end > total {
        return Err(SealError::Range);
    }
    if range.is_empty() {
        return Ok(HEADER_LEN as u64..HEADER_LEN as u64);
    }
    let first = range.start / SEGMENT_PLAIN as u64;
    let last = (range.end - 1) / SEGMENT_PLAIN as u64;
    let start = HEADER_LEN as u64 + first * SEGMENT_SEALED as u64;
    let end = (HEADER_LEN as u64 + (last + 1) * SEGMENT_SEALED as u64).min(sealed_total);
    Ok(start..end)
}

/// Decrypts one sealed file as it arrives: `push` sealed bytes in pieces of any
/// size, then `finish`. Only authenticated plaintext is ever returned; a
/// caller that must not keep a partly checked file writes it aside and keeps
/// it only when `finish` succeeds.
pub struct Opener {
    key: EncryptionKey,
    file: Option<FileOpener>,
    pending: Vec<u8>,
    next: u64,
}

impl Opener {
    pub fn new(key: &EncryptionKey) -> Self {
        Self {
            key: key.clone(),
            file: None,
            pending: Vec::new(),
            next: 0,
        }
    }

    /// Adds sealed bytes; returns the plaintext of the segments that are
    /// complete and known not to be the last.
    pub fn push(&mut self, sealed: &[u8]) -> Result<Vec<u8>, SealError> {
        self.pending.extend_from_slice(sealed);
        if self.file.is_none() {
            if self.pending.len() >= MAGIC.len() && !is_sealed(&self.pending) {
                return Err(SealError::NotSealed);
            }
            if self.pending.len() < HEADER_LEN {
                return Ok(Vec::new());
            }
            self.file = Some(FileOpener::new(&self.key, &self.pending[..HEADER_LEN])?);
            self.pending.drain(..HEADER_LEN);
        }
        let Some(file) = &self.file else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        let mut used = 0;
        // Hold back at least one byte past a full segment: until then it
        // may be the last one.
        while self.pending.len() - used > SEGMENT_SEALED {
            out.extend_from_slice(&file.open_segment(
                self.next,
                false,
                &self.pending[used..used + SEGMENT_SEALED],
            )?);
            used += SEGMENT_SEALED;
            self.next += 1;
        }
        self.pending.drain(..used);
        Ok(out)
    }

    /// Opens the last segment; refuses a file cut short.
    pub fn finish(self) -> Result<Vec<u8>, SealError> {
        let Some(file) = &self.file else {
            // Nothing, or the start of a header: cut short. Anything else
            // was refused by push already, or is too short to be sealed.
            let n = self.pending.len().min(MAGIC.len() - 1);
            return Err(if self.pending[..n] == MAGIC[..n] {
                SealError::BadLength
            } else {
                SealError::NotSealed
            });
        };
        if self.pending.len() < TAG_SIZE || (self.next > 0 && self.pending.len() == TAG_SIZE) {
            return Err(SealError::BadLength);
        }
        file.open_segment(self.next, true, &self.pending)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{split_into_chunks, ErasureEncoder, DEFAULT_CHUNK_SIZE};

    fn seal_all(key: &EncryptionKey, plain: &[u8], piece: usize) -> Vec<u8> {
        let mut sealer = Sealer::new(key);
        let mut out = Vec::new();
        for p in plain.chunks(piece.max(1)) {
            out.extend(sealer.push(p).unwrap());
        }
        out.extend(sealer.finish().unwrap());
        out
    }

    fn open_all(key: &EncryptionKey, sealed: &[u8], piece: usize) -> Result<Vec<u8>, SealError> {
        let mut opener = Opener::new(key);
        let mut out = Vec::new();
        for p in sealed.chunks(piece.max(1)) {
            out.extend(opener.push(p)?);
        }
        out.extend(opener.finish()?);
        Ok(out)
    }

    /// Text that is easy to find: what a storage node's owner would grep for.
    fn secret_rows(len: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(len + 64);
        let mut i = 0u64;
        while out.len() < len {
            out.extend_from_slice(format!("CONFIDENTIAL patient {:08} diagnosis;", i).as_bytes());
            i += 1;
        }
        out.truncate(len);
        out
    }

    fn count(haystack: &[u8], needle: &[u8]) -> usize {
        haystack
            .windows(needle.len())
            .filter(|w| *w == needle)
            .count()
    }

    /// What the gateway would give the nodes for these bytes: 4 MB chunks,
    /// 10 + 4 Reed-Solomon shards each.
    fn node_shards(bytes: &[u8]) -> Vec<Vec<u8>> {
        let encoder = ErasureEncoder::new().unwrap();
        split_into_chunks(bytes, DEFAULT_CHUNK_SIZE, None)
            .unwrap()
            .iter()
            .flat_map(|c| encoder.encode(&c.data).unwrap())
            .map(|s| s.data.to_vec())
            .collect()
    }

    #[test]
    fn storage_nodes_hold_none_of_the_plain_bytes() {
        let key = EncryptionKey::generate();
        let plain = secret_rows(9 * 1024 * 1024 + 4321);
        let marker = b"CONFIDENTIAL";

        // Control: stored plain, the shards give the text away.
        let plain_hits: usize = node_shards(&plain).iter().map(|s| count(s, marker)).sum();
        assert!(
            plain_hits > 100_000,
            "the check must see plain text: {plain_hits}"
        );

        let sealed = seal_all(&key, &plain, 1 << 20);
        for (i, shard) in node_shards(&sealed).iter().enumerate() {
            assert_eq!(count(shard, marker), 0, "shard {i} holds plain text");
            assert_eq!(
                count(shard, b"patient 0000"),
                0,
                "shard {i} holds plain text"
            );
        }
        assert_eq!(open_all(&key, &sealed, 1 << 20).unwrap(), plain);
    }

    #[test]
    fn every_size_round_trips_and_has_the_predicted_length() {
        let key = EncryptionKey::generate();
        let s = SEGMENT_PLAIN;
        for len in [
            0,
            1,
            15,
            16,
            17,
            s - 1,
            s,
            s + 1,
            2 * s - 1,
            2 * s,
            2 * s + 1,
            3 * s,
        ] {
            let plain = secret_rows(len);
            for piece in [1usize << 20, s, 7, s + 3] {
                if len > 4 * 1024 && piece == 7 {
                    continue; // byte-sized pieces are slow; the small sizes cover them
                }
                let sealed = seal_all(&key, &plain, piece);
                assert_eq!(sealed.len() as u64, sealed_len(len as u64), "len {len}");
                assert_eq!(plain_len(sealed.len() as u64), Ok(len as u64), "len {len}");
                assert_eq!(
                    open_all(&key, &sealed, piece).unwrap(),
                    plain,
                    "len {len} piece {piece}"
                );
            }
        }
    }

    #[test]
    fn a_large_file_round_trips_in_odd_pieces() {
        let key = EncryptionKey::generate();
        let plain = secret_rows(20 * 1024 * 1024 + 12345);
        let sealed = seal_all(&key, &plain, 999_983);
        assert_eq!(open_all(&key, &sealed, 1_048_573).unwrap(), plain);
    }

    #[test]
    fn the_same_file_seals_differently_each_time() {
        let key = EncryptionKey::generate();
        let plain = secret_rows(1000);
        assert_ne!(seal_all(&key, &plain, 100), seal_all(&key, &plain, 100));
    }

    #[test]
    fn a_wrong_key_is_refused_before_any_segment() {
        let sealed = seal_all(
            &EncryptionKey::generate(),
            &secret_rows(3 * SEGMENT_PLAIN),
            4096,
        );
        assert_eq!(
            open_all(&EncryptionKey::generate(), &sealed, 4096),
            Err(SealError::WrongKey)
        );
        assert!(FileOpener::new(&EncryptionKey::generate(), &sealed[..HEADER_LEN]).is_err());
    }

    #[test]
    fn a_changed_byte_anywhere_is_refused() {
        let key = EncryptionKey::generate();
        let sealed = seal_all(&key, &secret_rows(2 * SEGMENT_PLAIN + 100), 4096);
        // magic, salt, commitment, first segment, a tag, the last segment
        for at in [
            3,
            7,
            20,
            60,
            HEADER_LEN + 5,
            HEADER_LEN + SEGMENT_SEALED - 1,
            sealed.len() - 1,
        ] {
            let mut bad = sealed.clone();
            bad[at] ^= 0x01;
            assert!(
                open_all(&key, &bad, 4096).is_err(),
                "byte {at} changed but accepted"
            );
        }
    }

    fn segments(sealed: &[u8]) -> (Vec<u8>, Vec<Vec<u8>>) {
        (
            sealed[..HEADER_LEN].to_vec(),
            sealed[HEADER_LEN..]
                .chunks(SEGMENT_SEALED)
                .map(|c| c.to_vec())
                .collect(),
        )
    }

    fn join(header: &[u8], segs: &[Vec<u8>]) -> Vec<u8> {
        let mut out = header.to_vec();
        segs.iter().for_each(|s| out.extend_from_slice(s));
        out
    }

    #[test]
    fn reordered_segments_are_refused() {
        let key = EncryptionKey::generate();
        let (header, mut segs) =
            segments(&seal_all(&key, &secret_rows(4 * SEGMENT_PLAIN + 9), 4096));
        segs.swap(1, 2);
        assert_eq!(
            open_all(&key, &join(&header, &segs), 4096),
            Err(SealError::Segment(1))
        );
        // A full middle segment put last, and the short last one earlier.
        let (header, segs) = segments(&seal_all(&key, &secret_rows(2 * SEGMENT_PLAIN), 4096));
        let swapped = vec![segs[1].clone(), segs[0].clone()];
        assert!(open_all(&key, &join(&header, &swapped), 4096).is_err());
    }

    #[test]
    fn truncated_files_are_refused() {
        let key = EncryptionKey::generate();
        let sealed = seal_all(&key, &secret_rows(3 * SEGMENT_PLAIN + 500), 4096);
        // At a segment boundary: the new last segment was not sealed as last.
        let at_boundary = &sealed[..HEADER_LEN + 2 * SEGMENT_SEALED];
        assert_eq!(
            open_all(&key, at_boundary, 4096),
            Err(SealError::Segment(1))
        );
        // Inside a segment, after the header only, inside the header, nothing.
        assert!(open_all(&key, &sealed[..sealed.len() - 1], 4096).is_err());
        assert_eq!(
            open_all(&key, &sealed[..HEADER_LEN], 4096),
            Err(SealError::BadLength)
        );
        assert_eq!(
            open_all(&key, &sealed[..HEADER_LEN + 10], 4096),
            Err(SealError::BadLength)
        );
        assert_eq!(
            open_all(&key, &sealed[..30], 4096),
            Err(SealError::BadLength)
        );
        assert_eq!(open_all(&key, &[], 4096), Err(SealError::BadLength));
        // A whole file of exact segments, its last full segment dropped.
        let exact = seal_all(&key, &secret_rows(2 * SEGMENT_PLAIN), 4096);
        assert!(open_all(&key, &exact[..HEADER_LEN + SEGMENT_SEALED], 4096).is_err());
        assert!(plain_len((HEADER_LEN + SEGMENT_SEALED + TAG_SIZE) as u64).is_err());
    }

    #[test]
    fn bytes_after_the_last_segment_are_refused() {
        let key = EncryptionKey::generate();
        let sealed = seal_all(&key, &secret_rows(SEGMENT_PLAIN), 4096);
        let mut longer = sealed.clone();
        longer.extend_from_slice(&sealed[HEADER_LEN..]);
        assert!(open_all(&key, &longer, 4096).is_err());
        let mut one_more = sealed.clone();
        one_more.push(0);
        assert!(open_all(&key, &one_more, 4096).is_err());
    }

    #[test]
    fn segments_swapped_between_files_are_refused() {
        let key = EncryptionKey::generate();
        let a = seal_all(&key, &secret_rows(3 * SEGMENT_PLAIN), 4096);
        let b = seal_all(&key, &secret_rows(3 * SEGMENT_PLAIN), 4096);
        let (ha, mut sa) = segments(&a);
        let (hb, sb) = segments(&b);
        sa[1] = sb[1].clone();
        assert_eq!(
            open_all(&key, &join(&ha, &sa), 4096),
            Err(SealError::Segment(1))
        );
        // B's header on A's segments.
        let (_, sa) = segments(&a);
        assert_eq!(
            open_all(&key, &join(&hb, &sa), 4096),
            Err(SealError::Segment(0))
        );
    }

    #[test]
    fn plain_bytes_and_unknown_versions_are_named() {
        let key = EncryptionKey::generate();
        assert_eq!(
            open_all(&key, &secret_rows(500), 64),
            Err(SealError::NotSealed)
        );
        let mut v2 = seal_all(&key, b"x", 64);
        v2[7] = 2;
        assert_eq!(open_all(&key, &v2, 64), Err(SealError::UnknownVersion(2)));
        assert!(is_sealed(&v2) && !is_sealed(b"CYXSEA"));
    }

    #[test]
    fn a_range_read_matches_the_plain_range() {
        let key = EncryptionKey::generate();
        let s = SEGMENT_PLAIN as u64;
        for len in [0u64, 1, s, s + 1, 5 * s + 77] {
            let plain = secret_rows(len as usize);
            let sealed = seal_all(&key, &plain, 8192);
            let total = sealed.len() as u64;
            let file = FileOpener::new(&key, &sealed[..HEADER_LEN]).unwrap();
            let mut ranges = vec![0..0, 0..len];
            if len > 0 {
                ranges.extend([0..1, len - 1..len, len / 2..len]);
            }
            if len > s + 1 {
                ranges.extend([s - 1..s + 1, s..2 * s.min(len), 3..len - 3]);
            }
            for r in ranges {
                let span = segment_span(total, r.clone()).unwrap();
                let bytes = &sealed[span.start as usize..span.end as usize];
                assert_eq!(
                    file.open_range(total, r.clone(), bytes).unwrap(),
                    &plain[r.start as usize..r.end as usize],
                    "len {len} range {r:?}"
                );
            }
            assert_eq!(segment_span(total, 0..len + 1), Err(SealError::Range));
        }
    }

    #[test]
    fn a_range_read_refuses_a_changed_or_moved_segment() {
        let key = EncryptionKey::generate();
        let s = SEGMENT_PLAIN as u64;
        let mut sealed = seal_all(&key, &secret_rows(4 * s as usize + 10), 8192);
        let total = sealed.len() as u64;
        let file = FileOpener::new(&key, &sealed[..HEADER_LEN]).unwrap();
        let span = segment_span(total, s + 5..s + 10).unwrap();
        // Segment 2's bytes where segment 1 should be.
        let moved =
            &sealed[(span.start as usize + SEGMENT_SEALED)..(span.end as usize + SEGMENT_SEALED)];
        assert_eq!(
            file.open_range(total, s + 5..s + 10, moved),
            Err(SealError::Segment(1))
        );
        sealed[span.start as usize + 3] ^= 0x80;
        let bytes = &sealed[span.start as usize..span.end as usize];
        assert_eq!(
            file.open_range(total, s + 5..s + 10, bytes),
            Err(SealError::Segment(1))
        );
        // A reader told a wrong size: its idea of the last segment fails.
        let short_total = total - SEGMENT_SEALED as u64;
        let last = segment_span(short_total, 3 * s..3 * s + 1).unwrap();
        let bytes = &sealed[last.start as usize..last.end as usize];
        assert!(file
            .open_range(short_total, 3 * s..3 * s + 1, bytes)
            .is_err());
    }
}
