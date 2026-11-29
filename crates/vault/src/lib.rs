//! Shared Zero-Knowledge Encrypted Private Vault (`holo-vault`) for
//! Holo Files, Holo Gallery, and Holo Video.
//!
//! On-disk layout inside `<storage_root>/.HoloVault/`:
//! - `.nomedia`         Blocks Android MediaScanner from indexing anything inside
//! - `vault.hdr`        Public JSON header (Argon2id salt/params + XChaCha20-wrapped Master Key)
//! - `index.enc`        Encrypted JSON directory tree & entry metadata (`HVLT-IDX-V1`)
//! - `blobs/<id>.vlt`   Seekable 64 KiB chunked XChaCha20-Poly1305 encrypted file blobs
//! - `thumbs/<id>.thb`  Single-frame XChaCha20-Poly1305 encrypted 128x128 RGBA thumbnails

pub mod crypto;
pub mod stream;

use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use serde::{Deserialize, Serialize};

pub use crate::crypto::{CHUNK_SIZE, VaultKey, VaultReader};
pub use crate::stream::VaultHttpServer;

pub const VAULT_DIR_NAME: &str = ".HoloVault";
const HEADER_FILE: &str = "vault.hdr";
const INDEX_FILE: &str = "index.enc";
const BLOBS_DIR: &str = "blobs";
const THUMBS_DIR: &str = "thumbs";

const INDEX_AAD: &[u8] = b"HVLT-INDEX-V1";
const THUMB_AAD: &[u8] = b"HVLT-THUMB-V1";

// Balanced Argon2id parameters: ~250-350ms on Snapdragon 845 ARM64, strong offline resistance.
const DEFAULT_ARGON2_M_KIB: u32 = 32 * 1024;
const DEFAULT_ARGON2_T: u32 = 3;
const DEFAULT_ARGON2_P: u32 = 1;

#[derive(Debug)]
pub enum VaultError {
    NotInitialized,
    AlreadyExists,
    WrongPassword,
    NotFound(String),
    InvalidInput(String),
    Cancelled,
    Io(io::Error),
}

impl fmt::Display for VaultError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            VaultError::NotInitialized => write!(f, "Private Vault is not set up yet"),
            VaultError::AlreadyExists => write!(f, "Private Vault already exists"),
            VaultError::WrongPassword => write!(f, "Incorrect vault password"),
            VaultError::NotFound(m) => write!(f, "Not found: {m}"),
            VaultError::InvalidInput(m) => write!(f, "{m}"),
            VaultError::Cancelled => write!(f, "Cancelled"),
            VaultError::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for VaultError {}

impl From<io::Error> for VaultError {
    fn from(e: io::Error) -> Self {
        match e.kind() {
            io::ErrorKind::PermissionDenied => VaultError::WrongPassword,
            io::ErrorKind::Interrupted => VaultError::Cancelled,
            _ => VaultError::Io(e),
        }
    }
}

pub type VaultResult<T> = Result<T, VaultError>;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VaultHeader {
    pub version: u32,
    pub salt_b64: String,
    pub argon2_m_kib: u32,
    pub argon2_t_cost: u32,
    pub argon2_p_cost: u32,
    pub pwd_nonce_b64: String,
    pub pwd_wrapped_mk_b64: String,
    pub created_at: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VaultEntry {
    pub id: String,
    /// Virtual folder path inside the vault (`"/"`, `"/Photos"`, etc.).
    pub parent: String,
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub modified: i64,
    /// Original unencrypted storage path (used when restoring out of vault).
    pub orig_path: String,
    pub mime: String,
    pub has_thumb: bool,
}

impl VaultEntry {
    /// Virtual path inside the vault (`"/name"` or `"/parent/name"`).
    pub fn virtual_path(&self) -> String {
        join_virtual(&self.parent, &self.name)
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct VaultIndex {
    version: u32,
    entries: Vec<VaultEntry>,
}

/// An unlocked Private Vault session. Dropping `Vault` zeroizes the 256-bit Master Key from RAM.
pub struct Vault {
    root: PathBuf,
    key: VaultKey,
    index: VaultIndex,
}

impl Vault {
    pub fn vault_root(storage_root: &Path) -> PathBuf {
        storage_root.join(VAULT_DIR_NAME)
    }

    pub fn exists(storage_root: &Path) -> bool {
        Self::vault_root(storage_root).join(HEADER_FILE).is_file()
    }

    /// Initialize a brand-new encrypted Private Vault with `password`.
    pub fn create(storage_root: &Path, password: &str) -> VaultResult<Vault> {
        if password.len() < 4 {
            return Err(VaultError::InvalidInput("Password must be at least 4 characters".into()));
        }
        let root = Self::vault_root(storage_root);
        if root.join(HEADER_FILE).is_file() {
            return Err(VaultError::AlreadyExists);
        }
        fs::create_dir_all(root.join(BLOBS_DIR))?;
        fs::create_dir_all(root.join(THUMBS_DIR))?;
        let _ = fs::write(root.join(".nomedia"), b"");

        let mk = VaultKey::generate()?;
        let header = build_header(&mk, password, DEFAULT_ARGON2_M_KIB, DEFAULT_ARGON2_T, DEFAULT_ARGON2_P)?;
        write_atomic_json(&root.join(HEADER_FILE), &header)?;

        let vault = Vault {
            root,
            key: mk,
            index: VaultIndex { version: 1, entries: Vec::new() },
        };
        vault.save_index()?;
        Ok(vault)
    }

    /// Unlock an existing vault using the user's vault password.
    pub fn unlock_with_password(storage_root: &Path, password: &str) -> VaultResult<Vault> {
        let root = Self::vault_root(storage_root);
        let hdr_path = root.join(HEADER_FILE);
        if !hdr_path.is_file() {
            return Err(VaultError::NotInitialized);
        }
        let hdr: VaultHeader = serde_json::from_str(&fs::read_to_string(&hdr_path)?)
            .map_err(|e| VaultError::InvalidInput(format!("corrupt vault header: {e}")))?;
        let salt = B64
            .decode(&hdr.salt_b64)
            .map_err(|_| VaultError::InvalidInput("corrupt salt".into()))?;
        let nonce_vec = B64
            .decode(&hdr.pwd_nonce_b64)
            .map_err(|_| VaultError::InvalidInput("corrupt nonce".into()))?;
        if nonce_vec.len() != 24 {
            return Err(VaultError::InvalidInput("invalid nonce length".into()));
        }
        let mut nonce = [0u8; 24];
        nonce.copy_from_slice(&nonce_vec);
        let wrapped = B64
            .decode(&hdr.pwd_wrapped_mk_b64)
            .map_err(|_| VaultError::InvalidInput("corrupt wrapped key".into()))?;

        let kek = crypto::derive_kek(password, &salt, hdr.argon2_m_kib, hdr.argon2_t_cost, hdr.argon2_p_cost)?;
        let mk = crypto::unwrap_key(&kek, &nonce, &wrapped)?;
        Self::open_with_key(root, mk)
    }

    /// Unlock an existing vault directly using a 32-byte Master Key unwrapped by Android KeyStore Biometrics.
    pub fn unlock_with_raw_key(storage_root: &Path, raw_key: [u8; 32]) -> VaultResult<Vault> {
        let root = Self::vault_root(storage_root);
        if !root.join(HEADER_FILE).is_file() {
            return Err(VaultError::NotInitialized);
        }
        Self::open_with_key(root, VaultKey::from_bytes(raw_key))
    }

    fn open_with_key(root: PathBuf, key: VaultKey) -> VaultResult<Vault> {
        let index = load_index(&root, &key)?;
        Ok(Vault { root, key, index })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Expose a clone of the 256-bit Master Key (e.g. for wrapping with AndroidKeyStore BiometricPrompt).
    pub fn master_key(&self) -> VaultKey {
        self.key.clone()
    }

    /// Re-load `index.enc` from disk so changes made by Holo Gallery / Video / Files appear live.
    pub fn reload_index(&mut self) -> VaultResult<()> {
        self.index = load_index(&self.root, &self.key)?;
        Ok(())
    }

    /// Change the vault password without re-encrypting any stored files (only re-wraps the 32-byte Master Key).
    pub fn change_password(&mut self, old_password: &str, new_password: &str) -> VaultResult<()> {
        if new_password.len() < 4 {
            return Err(VaultError::InvalidInput("Password must be at least 4 characters".into()));
        }
        let parent = self.root.parent().unwrap_or(Path::new("/"));
        let _verify = Self::unlock_with_password(parent, old_password)?;
        let header = build_header(&self.key, new_password, DEFAULT_ARGON2_M_KIB, DEFAULT_ARGON2_T, DEFAULT_ARGON2_P)?;
        write_atomic_json(&self.root.join(HEADER_FILE), &header)?;
        Ok(())
    }

    pub fn list_all(&self) -> &[VaultEntry] {
        &self.index.entries
    }

    pub fn entry_count(&self) -> usize {
        self.index.entries.len()
    }

    pub fn list_dir(&self, virtual_dir: &str) -> Vec<VaultEntry> {
        let norm = normalize_virtual(virtual_dir);
        self.index
            .entries
            .iter()
            .filter(|e| e.parent == norm)
            .cloned()
            .collect()
    }

    pub fn get_entry(&self, id: &str) -> Option<&VaultEntry> {
        self.index.entries.iter().find(|e| e.id == id)
    }

    pub fn find_by_virtual_path(&self, vpath: &str) -> Option<&VaultEntry> {
        let norm = normalize_virtual(vpath);
        self.index.entries.iter().find(|e| e.virtual_path() == norm)
    }

    pub fn blob_path(&self, id: &str) -> PathBuf {
        self.root.join(BLOBS_DIR).join(format!("{id}.vlt"))
    }

    pub fn thumb_path(&self, id: &str) -> PathBuf {
        self.root.join(THUMBS_DIR).join(format!("{id}.thb"))
    }

    pub fn mkdir(&mut self, parent: &str, name: &str) -> VaultResult<VaultEntry> {
        let clean = sanitize_name(name)?;
        let parent_norm = normalize_virtual(parent);
        if self
            .index
            .entries
            .iter()
            .any(|e| e.parent == parent_norm && e.name.eq_ignore_ascii_case(&clean))
        {
            return Err(VaultError::InvalidInput(format!("'{clean}' already exists")));
        }
        let entry = VaultEntry {
            id: crypto::random_hex_id()?,
            parent: parent_norm,
            name: clean,
            is_dir: true,
            size: 0,
            modified: now_unix(),
            orig_path: String::new(),
            mime: String::new(),
            has_thumb: false,
        };
        self.index.entries.push(entry.clone());
        self.save_index()?;
        Ok(entry)
    }

    pub fn rename(&mut self, id: &str, new_name: &str) -> VaultResult<()> {
        let clean = sanitize_name(new_name)?;
        let idx = self
            .index
            .entries
            .iter()
            .position(|e| e.id == id)
            .ok_or_else(|| VaultError::NotFound(id.to_string()))?;
        let parent = self.index.entries[idx].parent.clone();
        if self
            .index
            .entries
            .iter()
            .enumerate()
            .any(|(i, e)| i != idx && e.parent == parent && e.name.eq_ignore_ascii_case(&clean))
        {
            return Err(VaultError::InvalidInput(format!("'{clean}' already exists")));
        }
        let old_vpath = self.index.entries[idx].virtual_path();
        let is_dir = self.index.entries[idx].is_dir;
        self.index.entries[idx].name = clean;
        self.index.entries[idx].modified = now_unix();
        let new_vpath = self.index.entries[idx].virtual_path();

        if is_dir && old_vpath != new_vpath {
            let prefix = format!("{old_vpath}/");
            for e in &mut self.index.entries {
                if e.parent == old_vpath {
                    e.parent = new_vpath.clone();
                } else if let Some(rest) = e.parent.strip_prefix(&prefix) {
                    e.parent = format!("{new_vpath}/{rest}");
                }
            }
        }
        self.save_index()
    }

    pub fn delete(&mut self, id: &str) -> VaultResult<()> {
        let entry = self
            .get_entry(id)
            .cloned()
            .ok_or_else(|| VaultError::NotFound(id.to_string()))?;
        let mut to_remove = vec![entry.id.clone()];
        if entry.is_dir {
            let vpath = entry.virtual_path();
            let prefix = format!("{vpath}/");
            for e in &self.index.entries {
                if e.parent == vpath || e.parent.starts_with(&prefix) {
                    to_remove.push(e.id.clone());
                }
            }
        }
        for rid in &to_remove {
            let _ = fs::remove_file(self.blob_path(rid));
            let _ = fs::remove_file(self.thumb_path(rid));
        }
        self.index.entries.retain(|e| !to_remove.contains(&e.id));
        self.save_index()
    }

    /// Encrypt and import one plaintext file into the vault (optionally deleting the source on success).
    pub fn import_file(
        &mut self,
        src_path: &Path,
        parent: &str,
        delete_source: bool,
        thumb_rgba: Option<&[u8]>,
        cancel: &AtomicBool,
        on_progress: impl FnMut(u64),
    ) -> VaultResult<VaultEntry> {
        let meta = fs::metadata(src_path)?;
        if !meta.is_file() {
            return Err(VaultError::InvalidInput("Not a regular file".into()));
        }
        let parent_norm = normalize_virtual(parent);
        let base_name = src_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("file")
            .to_string();
        let unique_name = self.unique_name_in(&parent_norm, &base_name);
        let id = crypto::random_hex_id()?;
        let dst_blob = self.blob_path(&id);

        let plain_len = crypto::encrypt_file_streaming(&self.key, src_path, &dst_blob, cancel, on_progress)?;

        let mut has_thumb = false;
        if let Some(rgba) = thumb_rgba {
            if let Ok(sealed) = crypto::seal_blob(&self.key, THUMB_AAD, rgba) {
                if fs::write(self.thumb_path(&id), sealed).is_ok() {
                    has_thumb = true;
                }
            }
        }

        let modified = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or_else(now_unix, |d| d.as_secs() as i64);

        let entry = VaultEntry {
            id: id.clone(),
            parent: parent_norm,
            name: unique_name.clone(),
            is_dir: false,
            size: plain_len,
            modified,
            orig_path: src_path.to_string_lossy().into_owned(),
            mime: guess_mime(&unique_name).to_string(),
            has_thumb,
        };
        self.index.entries.push(entry.clone());
        if let Err(e) = self.save_index() {
            let _ = fs::remove_file(&dst_blob);
            let _ = fs::remove_file(self.thumb_path(&id));
            return Err(e);
        }
        if delete_source {
            let _ = fs::remove_file(src_path);
        }
        Ok(entry)
    }

    /// Encrypt in-memory bytes directly into the vault under `name` (zero plaintext disk writes).
    pub fn import_bytes(
        &mut self,
        name: &str,
        parent: &str,
        data: &[u8],
        thumb_rgba: Option<&[u8]>,
    ) -> VaultResult<VaultEntry> {
        let parent_norm = normalize_virtual(parent);
        let unique_name = self.unique_name_in(&parent_norm, name);
        let id = crypto::random_hex_id()?;
        let dst_blob = self.blob_path(&id);
        let plain_len = crypto::encrypt_bytes_to_file(&self.key, data, &dst_blob)?;

        let mut has_thumb = false;
        if let Some(rgba) = thumb_rgba {
            if let Ok(sealed) = crypto::seal_blob(&self.key, THUMB_AAD, rgba) {
                if fs::write(self.thumb_path(&id), sealed).is_ok() {
                    has_thumb = true;
                }
            }
        }
        let entry = VaultEntry {
            id: id.clone(),
            parent: parent_norm,
            name: unique_name.clone(),
            is_dir: false,
            size: plain_len,
            modified: now_unix(),
            orig_path: String::new(),
            mime: guess_mime(&unique_name).to_string(),
            has_thumb,
        };
        self.index.entries.push(entry.clone());
        if let Err(e) = self.save_index() {
            let _ = fs::remove_file(&dst_blob);
            let _ = fs::remove_file(self.thumb_path(&id));
            return Err(e);
        }
        Ok(entry)
    }

    /// Encrypt a file on disk into the vault with an explicit display `name` (deleting source on success).
    pub fn import_named_file(
        &mut self,
        src_path: &Path,
        name: &str,
        parent: &str,
        delete_source: bool,
        thumb_rgba: Option<&[u8]>,
        cancel: &AtomicBool,
    ) -> VaultResult<VaultEntry> {
        let parent_norm = normalize_virtual(parent);
        let unique_name = self.unique_name_in(&parent_norm, name);
        let id = crypto::random_hex_id()?;
        let dst_blob = self.blob_path(&id);
        let plain_len = crypto::encrypt_file_streaming(&self.key, src_path, &dst_blob, cancel, |_| {})?;

        let mut has_thumb = false;
        if let Some(rgba) = thumb_rgba {
            if let Ok(sealed) = crypto::seal_blob(&self.key, THUMB_AAD, rgba) {
                if fs::write(self.thumb_path(&id), sealed).is_ok() {
                    has_thumb = true;
                }
            }
        }
        let entry = VaultEntry {
            id: id.clone(),
            parent: parent_norm,
            name: unique_name.clone(),
            is_dir: false,
            size: plain_len,
            modified: now_unix(),
            orig_path: String::new(),
            mime: guess_mime(&unique_name).to_string(),
            has_thumb,
        };
        self.index.entries.push(entry.clone());
        if let Err(e) = self.save_index() {
            let _ = fs::remove_file(&dst_blob);
            let _ = fs::remove_file(self.thumb_path(&id));
            return Err(e);
        }
        if delete_source {
            let _ = fs::remove_file(src_path);
        }
        Ok(entry)
    }

    /// Recursively encrypt and import an entire directory into the vault.
    pub fn import_dir(
        &mut self,
        src_dir: &Path,
        parent: &str,
        delete_source: bool,
        cancel: &AtomicBool,
        on_progress: &mut impl FnMut(u64, &str),
    ) -> VaultResult<usize> {
        let dir_name = src_dir
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("Folder")
            .to_string();
        let parent_norm = normalize_virtual(parent);
        let unique = self.unique_name_in(&parent_norm, &dir_name);
        let created = self.mkdir(&parent_norm, &unique)?;
        let child_vdir = created.virtual_path();

        let mut count = 0usize;
        for item in fs::read_dir(src_dir)? {
            if cancel.load(Ordering::Relaxed) {
                return Err(VaultError::Cancelled);
            }
            let item = item?;
            let path = item.path();
            let ft = item.file_type()?;
            if ft.is_dir() {
                count += self.import_dir(&path, &child_vdir, delete_source, cancel, on_progress)?;
            } else if ft.is_file() {
                let label = item.file_name().to_string_lossy().into_owned();
                self.import_file(&path, &child_vdir, delete_source, None, cancel, |n| {
                    on_progress(n, &label);
                })?;
                count += 1;
            }
        }
        if delete_source {
            let _ = fs::remove_dir_all(src_dir);
        }
        Ok(count)
    }

    /// Decrypt an entry (file or folder) back to `dest_dir` (or its original path when `None`).
    pub fn export_entry(
        &mut self,
        id: &str,
        dest_dir: Option<&Path>,
        fallback_dir: &Path,
        remove_from_vault: bool,
        cancel: &AtomicBool,
        on_progress: &mut impl FnMut(u64, &str),
    ) -> VaultResult<PathBuf> {
        let entry = self
            .get_entry(id)
            .cloned()
            .ok_or_else(|| VaultError::NotFound(id.to_string()))?;

        let target_dir = match dest_dir {
            Some(d) => d.to_path_buf(),
            None if !entry.orig_path.is_empty() => Path::new(&entry.orig_path)
                .parent()
                .map(Path::to_path_buf)
                .filter(|p| p.exists())
                .unwrap_or_else(|| fallback_dir.to_path_buf()),
            None => fallback_dir.to_path_buf(),
        };
        fs::create_dir_all(&target_dir)?;

        let out_path = if entry.is_dir {
            let dir_out = unique_disk_path(&target_dir, &entry.name);
            fs::create_dir_all(&dir_out)?;
            let children = self.list_dir(&entry.virtual_path());
            for ch in children {
                if cancel.load(Ordering::Relaxed) {
                    return Err(VaultError::Cancelled);
                }
                self.export_entry(&ch.id, Some(&dir_out), fallback_dir, false, cancel, on_progress)?;
            }
            dir_out
        } else {
            let file_out = unique_disk_path(&target_dir, &entry.name);
            let tmp = file_out.with_extension("vlt_export.tmp");
            let res = (|| -> io::Result<()> {
                let mut reader = self.open_reader(&entry.id).map_err(io::Error::other)?;
                let mut out = File::create(&tmp)?;
                let mut buf = [0u8; CHUNK_SIZE];
                loop {
                    if cancel.load(Ordering::Relaxed) {
                        return Err(io::Error::new(io::ErrorKind::Interrupted, "Cancelled"));
                    }
                    let n = reader.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    out.write_all(&buf[..n])?;
                    on_progress(n as u64, &entry.name);
                }
                out.flush()?;
                Ok(())
            })();
            match res {
                Ok(()) => fs::rename(&tmp, &file_out)?,
                Err(e) => {
                    let _ = fs::remove_file(&tmp);
                    return Err(VaultError::from(e));
                }
            }
            file_out
        };

        if remove_from_vault {
            self.delete(id)?;
        }
        Ok(out_path)
    }

    pub fn save_thumb(&mut self, id: &str, rgba_bytes: &[u8]) -> VaultResult<()> {
        let sealed = crypto::seal_blob(&self.key, THUMB_AAD, rgba_bytes)?;
        let path = self.thumb_path(id);
        let tmp = path.with_extension("thb.tmp");
        fs::write(&tmp, sealed)?;
        fs::rename(&tmp, &path)?;
        if let Some(e) = self.index.entries.iter_mut().find(|e| e.id == id) {
            e.has_thumb = true;
            self.save_index()?;
        }
        Ok(())
    }

    pub fn read_thumb(&self, id: &str) -> VaultResult<Option<Vec<u8>>> {
        let path = self.thumb_path(id);
        if !path.is_file() {
            return Ok(None);
        }
        let sealed = fs::read(&path)?;
        let plain = crypto::open_blob(&self.key, THUMB_AAD, &sealed)?;
        Ok(Some(plain))
    }

    pub fn open_reader(&self, id: &str) -> VaultResult<VaultReader> {
        let blob = self.blob_path(id);
        if !blob.is_file() {
            return Err(VaultError::NotFound(id.to_string()));
        }
        Ok(VaultReader::open(&blob, self.key.clone())?)
    }

    /// Decrypt an entire small-to-medium entry straight into RAM (for Gallery photos & previews).
    pub fn read_all_bytes(&self, id: &str, max_bytes: usize) -> VaultResult<Vec<u8>> {
        let mut r = self.open_reader(id)?;
        if r.len() as usize > max_bytes {
            return Err(VaultError::InvalidInput("File exceeds RAM preview limit".into()));
        }
        let mut out = Vec::with_capacity(r.len() as usize);
        r.read_to_end(&mut out)?;
        Ok(out)
    }

    fn save_index(&self) -> VaultResult<()> {
        let json = serde_json::to_vec(&self.index)
            .map_err(|e| VaultError::InvalidInput(format!("index serialize: {e}")))?;
        let sealed = crypto::seal_blob(&self.key, INDEX_AAD, &json)?;
        let path = self.root.join(INDEX_FILE);
        let tmp = path.with_extension("enc.tmp");
        fs::write(&tmp, sealed)?;
        fs::rename(&tmp, &path)?;
        Ok(())
    }

    fn unique_name_in(&self, parent_norm: &str, name: &str) -> String {
        if !self
            .index
            .entries
            .iter()
            .any(|e| e.parent == parent_norm && e.name.eq_ignore_ascii_case(name))
        {
            return name.to_string();
        }
        let (stem, ext) = split_stem_ext(name);
        for i in 1..10_000 {
            let cand = if ext.is_empty() {
                format!("{stem} ({i})")
            } else {
                format!("{stem} ({i}).{ext}")
            };
            if !self
                .index
                .entries
                .iter()
                .any(|e| e.parent == parent_norm && e.name.eq_ignore_ascii_case(&cand))
            {
                return cand;
            }
        }
        format!("{name}_{}", now_unix())
    }
}

fn build_header(
    mk: &VaultKey,
    password: &str,
    m_kib: u32,
    t_cost: u32,
    p_cost: u32,
) -> VaultResult<VaultHeader> {
    let mut salt = [0u8; 16];
    crypto::random_bytes(&mut salt)?;
    let kek = crypto::derive_kek(password, &salt, m_kib, t_cost, p_cost)?;
    let (nonce, wrapped) = crypto::wrap_key(&kek, mk)?;
    Ok(VaultHeader {
        version: 1,
        salt_b64: B64.encode(salt),
        argon2_m_kib: m_kib,
        argon2_t_cost: t_cost,
        argon2_p_cost: p_cost,
        pwd_nonce_b64: B64.encode(nonce),
        pwd_wrapped_mk_b64: B64.encode(wrapped),
        created_at: now_unix(),
    })
}

fn load_index(root: &Path, key: &VaultKey) -> VaultResult<VaultIndex> {
    let path = root.join(INDEX_FILE);
    if !path.is_file() {
        return Ok(VaultIndex { version: 1, entries: Vec::new() });
    }
    let sealed = fs::read(&path)?;
    let plain = crypto::open_blob(key, INDEX_AAD, &sealed)?;
    let idx: VaultIndex = serde_json::from_slice(&plain)
        .map_err(|e| VaultError::InvalidInput(format!("corrupt index: {e}")))?;
    Ok(idx)
}

fn write_atomic_json<T: Serialize>(path: &Path, value: &T) -> VaultResult<()> {
    let tmp = path.with_extension("hdr.tmp");
    let json = serde_json::to_string_pretty(value)
        .map_err(|e| VaultError::InvalidInput(format!("header serialize: {e}")))?;
    fs::write(&tmp, json)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

pub fn normalize_virtual(path: &str) -> String {
    let trimmed = path.trim().trim_matches('/');
    if trimmed.is_empty() {
        "/".to_string()
    } else {
        format!("/{trimmed}")
    }
}

pub fn join_virtual(parent: &str, name: &str) -> String {
    let p = normalize_virtual(parent);
    let n = name.trim_matches('/');
    if p == "/" {
        format!("/{n}")
    } else {
        format!("{p}/{n}")
    }
}

pub fn parent_virtual(path: &str) -> Option<String> {
    let norm = normalize_virtual(path);
    if norm == "/" {
        return None;
    }
    match norm.rsplit_once('/') {
        Some(("", _)) | None => Some("/".to_string()),
        Some((p, _)) => Some(p.to_string()),
    }
}

fn sanitize_name(name: &str) -> VaultResult<String> {
    let clean = name.trim();
    if clean.is_empty() || clean == "." || clean == ".." || clean.contains('/') || clean.contains('\\') {
        return Err(VaultError::InvalidInput("Invalid name".into()));
    }
    Ok(clean.to_string())
}

fn split_stem_ext(name: &str) -> (&str, &str) {
    match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s, e),
        _ => (name, ""),
    }
}

fn unique_disk_path(dir: &Path, name: &str) -> PathBuf {
    let direct = dir.join(name);
    if !direct.exists() {
        return direct;
    }
    let (stem, ext) = split_stem_ext(name);
    for i in 1..10_000 {
        let cand = if ext.is_empty() {
            dir.join(format!("{stem} ({i})"))
        } else {
            dir.join(format!("{stem} ({i}).{ext}"))
        };
        if !cand.exists() {
            return cand;
        }
    }
    dir.join(format!("{}_{}", now_unix(), name))
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

pub fn guess_mime(name: &str) -> &'static str {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase());
    match ext.as_deref() {
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("png") => "image/png",
        Some("webp") => "image/webp",
        Some("gif") => "image/gif",
        Some("bmp") => "image/bmp",
        Some("heic" | "heif") => "image/heif",
        Some("avif") => "image/avif",
        Some("mp4" | "m4v") => "video/mp4",
        Some("mkv") => "video/x-matroska",
        Some("webm") => "video/webm",
        Some("mov") => "video/quicktime",
        Some("avi") => "video/x-msvideo",
        Some("mp3") => "audio/mpeg",
        Some("flac") => "audio/flac",
        Some("ogg" | "opus") => "audio/ogg",
        Some("wav") => "audio/wav",
        Some("m4a" | "aac") => "audio/mp4",
        Some("pdf") => "application/pdf",
        Some("txt" | "md" | "log") => "text/plain",
        Some("json") => "application/json",
        Some("zip") => "application/zip",
        Some("apk") => "application/vnd.android.package-archive",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Seek, SeekFrom};
    use std::net::TcpStream;

    fn temp_dir(tag: &str) -> PathBuf {
        let id = crypto::random_hex_id().unwrap();
        let d = std::env::temp_dir().join(format!("holo_vault_test_{tag}_{id}"));
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn roundtrip_create_unlock_import_seek_thumb_and_export() {
        let root = temp_dir("rt");
        let cancel = AtomicBool::new(false);

        assert!(!Vault::exists(&root));
        let mut v = Vault::create(&root, "secret123").unwrap();
        assert!(Vault::exists(&root));
        assert!(Vault::vault_root(&root).join(".nomedia").is_file());

        // Wrong password must fail
        assert!(matches!(
            Vault::unlock_with_password(&root, "wrongpass"),
            Err(VaultError::WrongPassword)
        ));

        // Raw key biometric unlock must succeed
        let raw_mk = *v.master_key().as_bytes();
        let v_bio = Vault::unlock_with_raw_key(&root, raw_mk).unwrap();
        assert_eq!(v_bio.entry_count(), 0);

        // Create a multi-chunk (~200 KiB, > 3 x 64 KiB chunks) test file
        let src_dir = root.join("DCIM");
        fs::create_dir_all(&src_dir).unwrap();
        let src_file = src_dir.join("clip.mp4");
        let payload: Vec<u8> = (0..(200 * 1024 + 137)).map(|i| ((i * 31 + 7) & 0xFF) as u8).collect();
        fs::write(&src_file, &payload).unwrap();

        let fake_thumb = vec![0xABu8; 64];
        let entry = v
            .import_file(&src_file, "/", true, Some(&fake_thumb), &cancel, |_| {})
            .unwrap();
        assert!(!src_file.exists(), "source should be removed on move into vault");
        assert_eq!(entry.name, "clip.mp4");
        assert_eq!(entry.size, payload.len() as u64);
        assert!(entry.has_thumb);

        // Raw blob on disk must NOT contain plaintext bytes
        let raw_blob = fs::read(v.blob_path(&entry.id)).unwrap();
        assert_eq!(&raw_blob[..8], b"HVLT0001");
        assert!(!raw_blob.windows(64).any(|w| w == &payload[..64]));

        // Encrypted thumbnail roundtrip
        assert_eq!(v.read_thumb(&entry.id).unwrap(), Some(fake_thumb));

        // O(1) random-access seek across chunk boundaries
        let mut r = v.open_reader(&entry.id).unwrap();
        assert_eq!(r.len(), payload.len() as u64);
        let off = 65_530usize; // straddles chunk 0 -> chunk 1 boundary!
        r.seek(SeekFrom::Start(off as u64)).unwrap();
        let mut slice = vec![0u8; 4096];
        r.read_exact(&mut slice).unwrap();
        assert_eq!(slice, payload[off..off + 4096]);

        // Seek near end
        let tail_off = payload.len() - 500;
        r.seek(SeekFrom::Start(tail_off as u64)).unwrap();
        let mut tail = Vec::new();
        r.read_to_end(&mut tail).unwrap();
        assert_eq!(tail, payload[tail_off..]);

        // Change password without re-encrypting files
        v.change_password("secret123", "newpass456").unwrap();
        assert!(matches!(
            Vault::unlock_with_password(&root, "secret123"),
            Err(VaultError::WrongPassword)
        ));
        let mut v2 = Vault::unlock_with_password(&root, "newpass456").unwrap();
        assert_eq!(v2.list_dir("/").len(), 1);

        // HTTP Range streaming test
        let srv = VaultHttpServer::start().unwrap();
        let url = srv.register(v2.blob_path(&entry.id), v2.master_key(), &entry.name, &entry.mime).unwrap();
        let addr_part = url.strip_prefix("http://").unwrap();
        let (host_port, req_path) = addr_part.split_once('/').unwrap();
        let mut sock = TcpStream::connect(host_port).unwrap();
        let req = format!("GET /{req_path} HTTP/1.1\r\nHost: {host_port}\r\nRange: bytes=65530-66529\r\n\r\n");
        sock.write_all(req.as_bytes()).unwrap();
        let mut resp = Vec::new();
        sock.read_to_end(&mut resp).unwrap();
        let hdr_end = resp.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let hdr_str = std::str::from_utf8(&resp[..hdr_end]).unwrap();
        assert!(hdr_str.contains("206 Partial Content"), "got headers: {hdr_str}");
        assert_eq!(&resp[hdr_end + 4..], &payload[65530..66530]);
        srv.revoke_all();

        // Restore back to original path & remove from vault
        let restored = v2
            .export_entry(&entry.id, None, &root, true, &cancel, &mut |_, _| {})
            .unwrap();
        assert_eq!(restored, src_file);
        assert_eq!(fs::read(&restored).unwrap(), payload);
        assert_eq!(v2.entry_count(), 0);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn tamper_detection_rejects_corrupted_blob() {
        let root = temp_dir("tamper");
        let cancel = AtomicBool::new(false);
        let mut v = Vault::create(&root, "pass1234").unwrap();
        let f = root.join("note.txt");
        fs::write(&f, b"top secret message").unwrap();
        let e = v.import_file(&f, "/", false, None, &cancel, |_| {}).unwrap();

        // Flip 1 bit inside ciphertext
        let bp = v.blob_path(&e.id);
        let mut bytes = fs::read(&bp).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0x01;
        fs::write(&bp, bytes).unwrap();

        let mut r = v.open_reader(&e.id).unwrap();
        let mut buf = Vec::new();
        assert!(r.read_to_end(&mut buf).is_err());

        let _ = fs::remove_dir_all(&root);
    }
}
