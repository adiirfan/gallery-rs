//! Seekable 64 KiB chunked XChaCha20-Poly1305 streaming encryption and single-shot AEAD helpers.
//!
//! File format (`HVLT0001`, 48-byte fixed header + sequential authenticated chunks):
//! - `[0..8]`   Magic `b"HVLT0001"`
//! - `[8..12]`  Chunk size `u32` little-endian (default `65536` = 64 KiB)
//! - `[12..20]` Plaintext length `u64` little-endian
//! - `[20..36]` Random 16-byte per-file base nonce
//! - `[36..48]` Reserved zeroes (`[0u8; 12]`)
//!
//! Chunk `i` (`0..num_chunks`) has:
//! - 24-byte XChaCha20 nonce = `base_nonce[0..16] || i.to_le_bytes()[0..8]`
//! - AAD = `b"HVLT" || i.to_le_bytes()[0..8] || [is_last_u8]`
//! - Ciphertext length = `plain_chunk_len + 16` (Poly1305 tag)

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use argon2::{Algorithm, Argon2, Params, Version};
use chacha20poly1305::aead::{Aead, Payload};
use chacha20poly1305::{KeyInit, XChaCha20Poly1305, XNonce};
use zeroize::{Zeroize, ZeroizeOnDrop};

pub const FILE_MAGIC: &[u8; 8] = b"HVLT0001";
pub const HEADER_LEN: u64 = 48;
pub const CHUNK_SIZE: usize = 64 * 1024;
pub const TAG_LEN: usize = 16;

/// 256-bit Master Key wiped automatically from RAM when dropped.
#[derive(Clone, Zeroize, ZeroizeOnDrop)]
pub struct VaultKey([u8; 32]);

impl VaultKey {
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub fn generate() -> io::Result<Self> {
        let mut bytes = [0u8; 32];
        random_bytes(&mut bytes)?;
        Ok(Self(bytes))
    }

    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

pub fn random_bytes(out: &mut [u8]) -> io::Result<()> {
    getrandom::getrandom(out).map_err(|e| io::Error::other(format!("csprng failed: {e}")))
}

pub fn random_hex_id() -> io::Result<String> {
    let mut b = [0u8; 16];
    random_bytes(&mut b)?;
    let mut s = String::with_capacity(32);
    for byte in b {
        use std::fmt::Write as _;
        let _ = write!(&mut s, "{byte:02x}");
    }
    Ok(s)
}

/// Derive a 256-bit Key-Encryption Key (KEK) from user password + salt using Argon2id.
pub fn derive_kek(
    password: &str,
    salt: &[u8],
    m_cost_kib: u32,
    t_cost: u32,
    p_cost: u32,
) -> io::Result<VaultKey> {
    let params = Params::new(m_cost_kib, t_cost, p_cost, Some(32))
        .map_err(|e| io::Error::other(format!("argon2 params: {e}")))?;
    let argon = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let mut out = [0u8; 32];
    argon
        .hash_password_into(password.as_bytes(), salt, &mut out)
        .map_err(|e| io::Error::other(format!("argon2 hash: {e}")))?;
    Ok(VaultKey(out))
}

/// Single-shot XChaCha20-Poly1305 encryption (`24-byte nonce || ciphertext + 16-byte tag`).
pub fn seal_blob(key: &VaultKey, aad: &[u8], plaintext: &[u8]) -> io::Result<Vec<u8>> {
    let cipher = XChaCha20Poly1305::new(key.as_bytes().into());
    let mut nonce = [0u8; 24];
    random_bytes(&mut nonce)?;
    let ct = cipher
        .encrypt(XNonce::from_slice(&nonce), Payload { msg: plaintext, aad })
        .map_err(|_| io::Error::other("aead encrypt failed"))?;
    let mut out = Vec::with_capacity(24 + ct.len());
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&ct);
    Ok(out)
}

/// Single-shot XChaCha20-Poly1305 decryption (`24-byte nonce || ciphertext + 16-byte tag`).
pub fn open_blob(key: &VaultKey, aad: &[u8], sealed: &[u8]) -> io::Result<Vec<u8>> {
    if sealed.len() < 24 + TAG_LEN {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "truncated ciphertext"));
    }
    let cipher = XChaCha20Poly1305::new(key.as_bytes().into());
    cipher
        .decrypt(
            XNonce::from_slice(&sealed[..24]),
            Payload { msg: &sealed[24..], aad },
        )
        .map_err(|_| io::Error::new(io::ErrorKind::PermissionDenied, "decryption failed (wrong key or tampered data)"))
}

/// Encrypt a 32-byte key with a KEK, returning `(24-byte nonce, 48-byte wrapped key)`.
pub fn wrap_key(kek: &VaultKey, mk: &VaultKey) -> io::Result<([u8; 24], Vec<u8>)> {
    let cipher = XChaCha20Poly1305::new(kek.as_bytes().into());
    let mut nonce = [0u8; 24];
    random_bytes(&mut nonce)?;
    let wrapped = cipher
        .encrypt(
            XNonce::from_slice(&nonce),
            Payload { msg: mk.as_bytes(), aad: b"HVLT-MK-WRAP-V1" },
        )
        .map_err(|_| io::Error::other("key wrap failed"))?;
    Ok((nonce, wrapped))
}

/// Unwrap a 32-byte Master Key using a KEK and nonce.
pub fn unwrap_key(kek: &VaultKey, nonce: &[u8; 24], wrapped: &[u8]) -> io::Result<VaultKey> {
    let cipher = XChaCha20Poly1305::new(kek.as_bytes().into());
    let mut raw = cipher
        .decrypt(
            XNonce::from_slice(nonce),
            Payload { msg: wrapped, aad: b"HVLT-MK-WRAP-V1" },
        )
        .map_err(|_| io::Error::new(io::ErrorKind::PermissionDenied, "Wrong password"))?;
    if raw.len() != 32 {
        raw.zeroize();
        return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid master key length"));
    }
    let mut arr = [0u8; 32];
    arr.copy_from_slice(&raw);
    raw.zeroize();
    Ok(VaultKey(arr))
}

fn chunk_nonce(base_nonce: &[u8; 16], chunk_idx: u64) -> [u8; 24] {
    let mut n = [0u8; 24];
    n[..16].copy_from_slice(base_nonce);
    n[16..24].copy_from_slice(&chunk_idx.to_le_bytes());
    n
}

fn chunk_aad(chunk_idx: u64, is_last: bool) -> [u8; 13] {
    let mut aad = [0u8; 13];
    aad[..4].copy_from_slice(b"HVLT");
    aad[4..12].copy_from_slice(&chunk_idx.to_le_bytes());
    aad[12] = u8::from(is_last);
    aad
}

/// Stream-encrypt a source file into an atomic seekable `.vlt` file on disk.
/// Returns the exact plaintext byte length written.
pub fn encrypt_file_streaming(
    key: &VaultKey,
    src_path: &Path,
    dst_path: &Path,
    cancel: &AtomicBool,
    mut on_progress: impl FnMut(u64),
) -> io::Result<u64> {
    let mut src = File::open(src_path)?;
    let plain_len = src.metadata()?.len();
    let tmp_path = dst_path.with_extension("vlt.tmp");

    let res = (|| -> io::Result<u64> {
        let mut dst = File::create(&tmp_path)?;
        let mut base_nonce = [0u8; 16];
        random_bytes(&mut base_nonce)?;

        let mut hdr = [0u8; HEADER_LEN as usize];
        hdr[0..8].copy_from_slice(FILE_MAGIC);
        hdr[8..12].copy_from_slice(&(CHUNK_SIZE as u32).to_le_bytes());
        hdr[12..20].copy_from_slice(&plain_len.to_le_bytes());
        hdr[20..36].copy_from_slice(&base_nonce);
        dst.write_all(&hdr)?;

        let cipher = XChaCha20Poly1305::new(key.as_bytes().into());
        let mut buf = vec![0u8; CHUNK_SIZE];
        let mut chunk_idx = 0u64;
        let mut written = 0u64;

        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "Cancelled"));
            }
            let n = read_full_or_eof(&mut src, &mut buf)?;
            if n == 0 {
                break;
            }
            written += n as u64;
            let is_last = written >= plain_len;
            let nonce = chunk_nonce(&base_nonce, chunk_idx);
            let aad = chunk_aad(chunk_idx, is_last);
            let ct = cipher
                .encrypt(XNonce::from_slice(&nonce), Payload { msg: &buf[..n], aad: &aad })
                .map_err(|_| io::Error::other("chunk encrypt failed"))?;
            dst.write_all(&ct)?;
            chunk_idx += 1;
            on_progress(n as u64);
        }

        // If source changed size while reading, patch exact written length in header.
        if written != plain_len {
            dst.seek(SeekFrom::Start(12))?;
            dst.write_all(&written.to_le_bytes())?;
        }
        dst.flush()?;
        Ok(written)
    })();

    match res {
        Ok(n) => {
            std::fs::rename(&tmp_path, dst_path)?;
            Ok(n)
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp_path);
            Err(e)
        }
    }
}

/// Encrypt an in-memory byte slice directly into an atomic seekable `.vlt` file (zero plaintext disk writes).
pub fn encrypt_bytes_to_file(key: &VaultKey, data: &[u8], dst_path: &Path) -> io::Result<u64> {
    let plain_len = data.len() as u64;
    let tmp_path = dst_path.with_extension("vlt.tmp");
    let res = (|| -> io::Result<u64> {
        let mut dst = File::create(&tmp_path)?;
        let mut base_nonce = [0u8; 16];
        random_bytes(&mut base_nonce)?;

        let mut hdr = [0u8; HEADER_LEN as usize];
        hdr[0..8].copy_from_slice(FILE_MAGIC);
        hdr[8..12].copy_from_slice(&(CHUNK_SIZE as u32).to_le_bytes());
        hdr[12..20].copy_from_slice(&plain_len.to_le_bytes());
        hdr[20..36].copy_from_slice(&base_nonce);
        dst.write_all(&hdr)?;

        let cipher = XChaCha20Poly1305::new(key.as_bytes().into());
        let mut offset = 0usize;
        let mut chunk_idx = 0u64;
        while offset < data.len() {
            let end = (offset + CHUNK_SIZE).min(data.len());
            let is_last = end >= data.len();
            let nonce = chunk_nonce(&base_nonce, chunk_idx);
            let aad = chunk_aad(chunk_idx, is_last);
            let ct = cipher
                .encrypt(XNonce::from_slice(&nonce), Payload { msg: &data[offset..end], aad: &aad })
                .map_err(|_| io::Error::other("chunk encrypt failed"))?;
            dst.write_all(&ct)?;
            offset = end;
            chunk_idx += 1;
        }
        dst.flush()?;
        Ok(plain_len)
    })();
    match res {
        Ok(n) => {
            std::fs::rename(&tmp_path, dst_path)?;
            Ok(n)
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp_path);
            Err(e)
        }
    }
}

fn read_full_or_eof(r: &mut impl Read, mut buf: &mut [u8]) -> io::Result<usize> {
    let mut total = 0;
    while !buf.is_empty() {
        match r.read(buf) {
            Ok(0) => break,
            Ok(n) => {
                total += n;
                buf = &mut buf[n..];
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(total)
}

/// O(1) seekable streaming decryptor for a `.vlt` file (`HVLT0001`).
/// Keeps at most 1 decrypted 64 KiB chunk in RAM at any time.
pub struct VaultReader {
    file: File,
    key: VaultKey,
    chunk_size: usize,
    plain_len: u64,
    base_nonce: [u8; 16],
    pos: u64,
    cached_idx: Option<u64>,
    cached_plain: Vec<u8>,
}

impl VaultReader {
    pub fn open(path: &Path, key: VaultKey) -> io::Result<Self> {
        let mut file = File::open(path)?;
        let mut hdr = [0u8; HEADER_LEN as usize];
        file.read_exact(&mut hdr)?;
        if &hdr[0..8] != FILE_MAGIC {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid vault blob header"));
        }
        let chunk_size = u32::from_le_bytes(hdr[8..12].try_into().unwrap()) as usize;
        if !(4096..=4 * 1024 * 1024).contains(&chunk_size) {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid chunk size"));
        }
        let plain_len = u64::from_le_bytes(hdr[12..20].try_into().unwrap());
        let mut base_nonce = [0u8; 16];
        base_nonce.copy_from_slice(&hdr[20..36]);
        Ok(Self {
            file,
            key,
            chunk_size,
            plain_len,
            base_nonce,
            pos: 0,
            cached_idx: None,
            cached_plain: Vec::new(),
        })
    }

    pub fn len(&self) -> u64 {
        self.plain_len
    }

    pub fn is_empty(&self) -> bool {
        self.plain_len == 0
    }

    fn load_chunk(&mut self, chunk_idx: u64) -> io::Result<()> {
        if self.cached_idx == Some(chunk_idx) {
            return Ok(());
        }
        let total_chunks = self.plain_len.div_ceil(self.chunk_size as u64);
        if chunk_idx >= total_chunks {
            self.cached_plain.clear();
            self.cached_idx = Some(chunk_idx);
            return Ok(());
        }
        let is_last = chunk_idx + 1 == total_chunks;
        let expected_plain = if is_last {
            let rem = (self.plain_len % self.chunk_size as u64) as usize;
            if rem == 0 { self.chunk_size } else { rem }
        } else {
            self.chunk_size
        };
        let enc_chunk_stride = (self.chunk_size + TAG_LEN) as u64;
        let disk_off = HEADER_LEN + chunk_idx * enc_chunk_stride;
        self.file.seek(SeekFrom::Start(disk_off))?;

        let mut ct = vec![0u8; expected_plain + TAG_LEN];
        self.file.read_exact(&mut ct)?;

        let cipher = XChaCha20Poly1305::new(self.key.as_bytes().into());
        let nonce = chunk_nonce(&self.base_nonce, chunk_idx);
        let aad = chunk_aad(chunk_idx, is_last);
        let plain = cipher
            .decrypt(XNonce::from_slice(&nonce), Payload { msg: &ct, aad: &aad })
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "vault chunk authentication failed"))?;

        self.cached_plain = plain;
        self.cached_idx = Some(chunk_idx);
        Ok(())
    }
}

impl Read for VaultReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.plain_len || buf.is_empty() {
            return Ok(0);
        }
        let chunk_idx = self.pos / self.chunk_size as u64;
        let in_chunk = (self.pos % self.chunk_size as u64) as usize;
        self.load_chunk(chunk_idx)?;
        if in_chunk >= self.cached_plain.len() {
            return Ok(0);
        }
        let avail = self.cached_plain.len() - in_chunk;
        let to_copy = avail.min(buf.len());
        buf[..to_copy].copy_from_slice(&self.cached_plain[in_chunk..in_chunk + to_copy]);
        self.pos += to_copy as u64;
        Ok(to_copy)
    }
}

impl Seek for VaultReader {
    fn seek(&mut self, style: SeekFrom) -> io::Result<u64> {
        let next: i128 = match style {
            SeekFrom::Start(o) => o as i128,
            SeekFrom::End(d) => self.plain_len as i128 + d as i128,
            SeekFrom::Current(d) => self.pos as i128 + d as i128,
        };
        if next < 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "seek before start"));
        }
        self.pos = (next as u64).min(self.plain_len);
        Ok(self.pos)
    }
}

impl Drop for VaultReader {
    fn drop(&mut self) {
        self.cached_plain.zeroize();
    }
}
