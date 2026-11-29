//! Shared Zero-Knowledge Private Vault screen for Holo Gallery.
//!
//! Shares `/storage/emulated/0/.HoloVault` (HVLT0001: Argon2id + XChaCha20-Poly1305
//! 64 KiB seekable chunks) with Holo Files and Holo Video.
//! - Photos are decrypted strictly in RAM and uploaded to an OpenGL texture (zero temp files).
//! - Videos stream strictly over authenticated loopback HTTP/1.1 Range (`VaultHttpServer`)
//!   into Holo Gallery's native `Player` + `SurfaceTexture` with `FLAG_SECURE` active.
//! - Auto-locks and wipes RAM/GL textures when the app goes to background.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use android_activity::AndroidApp;
use gallery_core::format;
use gallery_core::media::{Kind, MediaItem};
use glow::{Context, HasContext};
use holo_platform::fonts::Weight;
use holo_platform::holo::{self, BAR, BLACK, DIVIDER, TEXT_QUIET, WHITE};
use holo_platform::jni_util::with_activity;
use holo_platform::render::Renderer;
use holo_platform::waker;
use holo_vault::{Vault, VaultEntry, VaultKey, VaultReader};
use jni::objects::{JByteArray, JClass, JLongArray, JString, JValue};
use jni::sys::{jint, jlong};
use jni::{EnvUnowned, jni_sig, jni_str};
use launcher_core::scroll::{ListGesture, Scroller};
use launcher_draw::batch::Batch;
use launcher_draw::{Rect, Rgba};

use crate::chrome::{self, BAR_DP};
use crate::input::{Touch, TouchKind};
use crate::keyboard;
use crate::library;
use crate::photo_tex::{PhotoDraw, Tex};
use crate::photos::Frame;
use crate::thumbs;
use crate::video::{self, VideoDraw};
use crate::widgets::{self, MenuRow, TILE_EMPTY};

pub const STORAGE_ROOT: &str = "/storage/emulated/0";

const COLS: usize = 3;
const GAP_DP: f32 = 2.0;
const BOTTOM_DP: f32 = 64.0;
const SEEK_DP: f32 = 44.0;
const ERROR_CORAL: u32 = 0xFF6B6B;
const DIALOG_BG: u32 = 0x1E1E1E;
const DIALOG_BORDER: u32 = 0x3A3A3A;
const INPUT_BG: u32 = 0x121212;
const TOAST_FOR: Duration = Duration::from_millis(2600);

// --- Biometric JNI callback queue ---

#[derive(Debug)]
enum BioEvent {
    Cancelled(String),
    Enrolled,
    Unlocked([u8; 32]),
    FallbackToPassword(String),
}

static BIO_EVENTS: Mutex<VecDeque<BioEvent>> = Mutex::new(VecDeque::new());

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_launcherrs_gallery_MainActivity_onVaultBioResult<'l>(
    mut unowned_env: EnvUnowned<'l>,
    _class: JClass<'l>,
    kind: jint,
    key_arr: JByteArray<'l>,
    msg: JString<'l>,
) {
    let outcome = unowned_env.with_env(|env| -> jni::errors::Result<()> {
        let text: String = if msg.is_null() {
            String::new()
        } else {
            msg.mutf8_chars(env)?.into()
        };
        let ev = match kind {
            1 => BioEvent::Enrolled,
            2 => {
                if !key_arr.is_null() {
                    let bytes = env.convert_byte_array(&key_arr)?;
                    if bytes.len() == 32 {
                        let mut k = [0u8; 32];
                        k.copy_from_slice(&bytes);
                        BioEvent::Unlocked(k)
                    } else {
                        BioEvent::FallbackToPassword("Invalid biometric key".into())
                    }
                } else {
                    BioEvent::FallbackToPassword(text)
                }
            }
            3 => BioEvent::FallbackToPassword(text),
            _ => BioEvent::Cancelled(text),
        };
        BIO_EVENTS.lock().unwrap().push_back(ev);
        Ok(())
    });
    outcome.resolve::<jni::errors::LogErrorAndDefault>();
    waker::wake();
}

fn take_bio_events() -> Vec<BioEvent> {
    BIO_EVENTS.lock().unwrap().drain(..).collect()
}

// --- Zero-temp-file, zero-network MediaDataSource backed by VaultReader ---

struct StreamHandle {
    blob_path: PathBuf,
    key: VaultKey,
    reader: Arc<Mutex<VaultReader>>,
}

static NEXT_STREAM: AtomicI64 = AtomicI64::new(1);
static STREAMS: OnceLock<Mutex<HashMap<i64, StreamHandle>>> = OnceLock::new();

fn streams_map() -> &'static Mutex<HashMap<i64, StreamHandle>> {
    STREAMS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn register_stream(blob_path: PathBuf, key: VaultKey, reader: VaultReader) -> i64 {
    let id = NEXT_STREAM.fetch_add(1, Ordering::Relaxed);
    streams_map().lock().unwrap().insert(
        id,
        StreamHandle {
            blob_path,
            key,
            reader: Arc::new(Mutex::new(reader)),
        },
    );
    id
}

pub fn clone_stream_handle(handle: i64) -> i64 {
    let info = {
        let map = streams_map().lock().unwrap();
        map.get(&handle).map(|h| (h.blob_path.clone(), h.key.clone()))
    };
    let Some((blob_path, key)) = info else { return -1 };
    let Ok(reader) = VaultReader::open(&blob_path, key.clone()) else { return -1 };
    register_stream(blob_path, key, reader)
}

pub fn close_stream_handle(handle: i64) {
    streams_map().lock().unwrap().remove(&handle);
}

fn revoke_all_streams() {
    streams_map().lock().unwrap().clear();
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_launcherrs_gallery_MainActivity_vaultStreamSize<'l>(
    _env: EnvUnowned<'l>,
    _class: JClass<'l>,
    handle: jlong,
) -> jlong {
    let entry = streams_map().lock().unwrap().get(&handle).map(|h| h.reader.clone());
    match entry {
        Some(r) => r.lock().unwrap().len() as jlong,
        None => -1,
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_launcherrs_gallery_MainActivity_vaultStreamClone<'l>(
    _env: EnvUnowned<'l>,
    _class: JClass<'l>,
    handle: jlong,
) -> jlong {
    clone_stream_handle(handle)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_launcherrs_gallery_MainActivity_vaultStreamReadAt<'l>(
    mut unowned_env: EnvUnowned<'l>,
    _class: JClass<'l>,
    handle: jlong,
    pos: jlong,
    buf: JByteArray<'l>,
    offset: jint,
    size: jint,
) -> jint {
    if pos < 0 || offset < 0 || size <= 0 {
        return -1;
    }
    let Some(reader_arc) = streams_map().lock().unwrap().get(&handle).map(|h| h.reader.clone()) else {
        return -1;
    };
    let want = (size as usize).min(256 * 1024);
    let mut tmp = vec![0u8; want];
    let n = {
        let mut r = reader_arc.lock().unwrap();
        if r.seek(SeekFrom::Start(pos as u64)).is_err() {
            return -1;
        }
        match r.read(&mut tmp) {
            Ok(0) => return -1,
            Ok(n) => n,
            Err(_) => return -1,
        }
    };
    let outcome = unowned_env.with_env(|env| -> jni::errors::Result<jint> {
        let signed: &[i8] = unsafe { std::slice::from_raw_parts(tmp.as_ptr().cast(), n) };
        buf.set_region(env, offset, signed)?;
        Ok(n as jint)
    });
    outcome.resolve::<jni::errors::LogErrorAndDefault>()
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_launcherrs_gallery_MainActivity_vaultStreamClose<'l>(
    _env: EnvUnowned<'l>,
    _class: JClass<'l>,
    handle: jlong,
) {
    close_stream_handle(handle);
}

// --- Android JNI helpers ---

fn has_all_files_access(app: &AndroidApp) -> bool {
    with_activity(app, |env, a| {
        env.call_method(a, jni_str!("hasAllFilesAccess"), jni_sig!("()Z"), &[])?.z()
    })
    .unwrap_or(false)
}

fn request_all_files_access(app: &AndroidApp) {
    let _ = with_activity(app, |env, a| {
        env.call_method(a, jni_str!("requestAllFilesAccess"), jni_sig!("()V"), &[]).map(|_| ())
    });
}

fn set_secure_screen(app: &AndroidApp, secure: bool) {
    let _ = with_activity(app, |env, a| {
        env.call_method(a, jni_str!("setSecureScreen"), jni_sig!("(Z)V"), &[JValue::Bool(secure)]).map(|_| ())
    });
}

pub fn is_biometric_prompt_active(app: &AndroidApp) -> bool {
    with_activity(app, |env, a| {
        env.call_method(a, jni_str!("isBiometricPromptActive"), jni_sig!("()Z"), &[])?.z()
    })
    .unwrap_or(false)
}

fn can_use_biometrics(app: &AndroidApp) -> bool {
    with_activity(app, |env, a| {
        env.call_method(a, jni_str!("canUseBiometrics"), jni_sig!("()Z"), &[])?.z()
    })
    .unwrap_or(false)
}

fn has_vault_biometric(app: &AndroidApp) -> bool {
    with_activity(app, |env, a| {
        env.call_method(a, jni_str!("hasVaultBiometric"), jni_sig!("()Z"), &[])?.z()
    })
    .unwrap_or(false)
}

fn clear_vault_biometric(app: &AndroidApp) {
    let _ = with_activity(app, |env, a| {
        env.call_method(a, jni_str!("clearVaultBiometric"), jni_sig!("()V"), &[]).map(|_| ())
    });
}

fn enroll_vault_biometric(app: &AndroidApp, key: &[u8; 32]) {
    let _ = with_activity(app, |env, a| {
        let jarr = env.byte_array_from_slice(key)?;
        env.call_method(a, jni_str!("enrollVaultBiometric"), jni_sig!("([B)V"), &[JValue::Object(&jarr)]).map(|_| ())
    });
}

fn unlock_vault_biometric(app: &AndroidApp) {
    let _ = with_activity(app, |env, a| {
        env.call_method(a, jni_str!("unlockVaultBiometric"), jni_sig!("()V"), &[]).map(|_| ())
    });
}

fn jni_media_path(app: &AndroidApp, id: i64, is_video: bool) -> String {
    with_activity(app, |env, a| {
        let obj = env.call_method(a, jni_str!("mediaPath"), jni_sig!("(JZ)Ljava/lang/String;"), &[JValue::Long(id), JValue::Bool(is_video)])?.l()?;
        if obj.is_null() {
            return Ok(String::new());
        }
        let s = env.cast_local::<JString>(obj)?;
        Ok(s.mutf8_chars(env)?.into())
    })
    .unwrap_or_default()
}

fn jni_delete_path_and_scan(app: &AndroidApp, id: i64, is_video: bool, path: &str) -> bool {
    with_activity(app, |env, a| {
        let jp = env.new_string(path)?;
        env.call_method(
            a,
            jni_str!("deletePathAndScan"),
            jni_sig!("(JZLjava/lang/String;)Z"),
            &[JValue::Long(id), JValue::Bool(is_video), JValue::Object(&jp)],
        )?
        .z()
    })
    .unwrap_or(false)
}

fn jni_scan_file(app: &AndroidApp, path: &str) {
    let _ = with_activity(app, |env, a| {
        let jp = env.new_string(path)?;
        env.call_method(a, jni_str!("scanFile"), jni_sig!("(Ljava/lang/String;)V"), &[JValue::Object(&jp)]).map(|_| ())
    });
}

fn jni_load_media_thumb(app: &AndroidApp, id: i64, is_video: bool, orientation: u16, size: i32) -> Option<Vec<u8>> {
    with_activity(app, |env, a| {
        let obj = env.call_method(
            a,
            jni_str!("loadThumb"),
            jni_sig!("(JZII)[B"),
            &[JValue::Long(id), JValue::Bool(is_video), JValue::Int(orientation as i32), JValue::Int(size)],
        )?
        .l()?;
        if obj.is_null() {
            return Ok(None);
        }
        let arr = env.cast_local::<JByteArray>(obj)?;
        Ok(Some(env.convert_byte_array(&arr)?))
    })
    .ok()
    .flatten()
}

fn jni_decode_vault_image_full(app: &AndroidApp, raw: &[u8], max_w: i32, max_h: i32) -> Option<(u32, u32, (u32, u32), Vec<u8>)> {
    let packed = with_activity(app, |env, a| {
        let jarr = env.byte_array_from_slice(raw)?;
        let obj = env.call_method(
            a,
            jni_str!("decodeVaultImage"),
            jni_sig!("([BII)[B"),
            &[JValue::Object(&jarr), JValue::Int(max_w), JValue::Int(max_h)],
        )?
        .l()?;
        if obj.is_null() {
            return Ok(None);
        }
        let out = env.cast_local::<JByteArray>(obj)?;
        Ok(Some(env.convert_byte_array(&out)?))
    })
    .ok()
    .flatten()?;
    if packed.len() < 16 {
        return None;
    }
    let w = u32::from_le_bytes(packed[0..4].try_into().ok()?);
    let h = u32::from_le_bytes(packed[4..8].try_into().ok()?);
    let fw = u32::from_le_bytes(packed[8..12].try_into().ok()?);
    let fh = u32::from_le_bytes(packed[12..16].try_into().ok()?);
    let need = 16 + (w as usize).checked_mul(h as usize)?.checked_mul(4)?;
    if packed.len() < need || w == 0 || h == 0 {
        return None;
    }
    Some((w, h, (fw.max(w), fh.max(h)), packed[16..need].to_vec()))
}

fn jni_decode_vault_image(app: &AndroidApp, raw: &[u8], max_w: i32, max_h: i32) -> Option<(u32, u32, Vec<u8>)> {
    let (w, h, _, rgba) = jni_decode_vault_image_full(app, raw, max_w, max_h)?;
    Some((w, h, rgba))
}

fn jni_video_info_vault(app: &AndroidApp, handle: i64) -> (u64, u32, u32, u16) {
    with_activity(app, |env, a| {
        let obj = env
            .call_method(a, jni_str!("clipVideoInfoVault"), jni_sig!("(J)[J"), &[JValue::Long(handle)])?
            .l()?;
        if obj.is_null() {
            return Ok((0, 0, 0, 0));
        }
        let arr = env.cast_local::<JLongArray>(obj)?;
        let mut v = [0i64; 4];
        arr.get_region(env, 0, &mut v)?;
        Ok((v[0].max(0) as u64, v[1].max(0) as u32, v[2].max(0) as u32, v[3].max(0) as u16))
    })
    .unwrap_or((0, 0, 0, 0))
}

fn jni_decode_vault_thumb(app: &AndroidApp, raw: &[u8], size: i32) -> Option<Vec<u8>> {
    with_activity(app, |env, a| {
        let jarr = env.byte_array_from_slice(raw)?;
        let obj = env.call_method(
            a,
            jni_str!("decodeVaultThumb"),
            jni_sig!("([BI)[B"),
            &[JValue::Object(&jarr), JValue::Int(size)],
        )?
        .l()?;
        if obj.is_null() {
            return Ok(None);
        }
        let out = env.cast_local::<JByteArray>(obj)?;
        Ok(Some(env.convert_byte_array(&out)?))
    })
    .ok()
    .flatten()
}

fn jni_video_thumb_vault(app: &AndroidApp, handle: i64, size: i32) -> Option<Vec<u8>> {
    with_activity(app, |env, a| {
        let obj = env.call_method(
            a,
            jni_str!("videoThumbVault"),
            jni_sig!("(JI)[B"),
            &[JValue::Long(handle), JValue::Int(size)],
        )?
        .l()?;
        if obj.is_null() {
            return Ok(None);
        }
        let out = env.cast_local::<JByteArray>(obj)?;
        Ok(Some(env.convert_byte_array(&out)?))
    })
    .ok()
    .flatten()
}

// --- Media filtering & fast square RGBA resizer ---

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum MediaKind {
    Image,
    Video,
}

#[derive(Clone, Debug)]
struct VaultMedia {
    entry: VaultEntry,
    kind: MediaKind,
}

fn classify_entry(e: &VaultEntry) -> Option<MediaKind> {
    if e.is_dir {
        return None;
    }
    let m = e.mime.to_ascii_lowercase();
    if m.starts_with("image/") {
        return Some(MediaKind::Image);
    }
    if m.starts_with("video/") {
        return Some(MediaKind::Video);
    }
    let ext = Path::new(&e.name)
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "jpg" | "jpeg" | "png" | "webp" | "gif" | "bmp" | "heic" | "heif" | "avif" => Some(MediaKind::Image),
        "mp4" | "mkv" | "webm" | "mov" | "3gp" | "m4v" | "avi" | "ts" => Some(MediaKind::Video),
        _ => None,
    }
}

fn filter_media(entries: &[VaultEntry]) -> Vec<VaultMedia> {
    let mut out: Vec<VaultMedia> = entries
        .iter()
        .filter_map(|entry| classify_entry(entry).map(|kind| VaultMedia { entry: entry.clone(), kind }))
        .collect();
    out.sort_by(|a, b| b.entry.modified.cmp(&a.entry.modified).then_with(|| a.entry.name.to_lowercase().cmp(&b.entry.name.to_lowercase())));
    out
}

/// Bilinearly resize a square RGBA buffer `src_dim x src_dim` -> `dst_dim x dst_dim`.
fn resize_square_rgba(src: &[u8], src_dim: u32, dst_dim: u32) -> Vec<u8> {
    if src_dim == dst_dim {
        return src.to_vec();
    }
    let (sw, dw) = (src_dim as usize, dst_dim as usize);
    let mut out = vec![0u8; dw * dw * 4];
    let scale = src_dim as f32 / dst_dim as f32;
    for dy in 0..dw {
        let sy = ((dy as f32 + 0.5) * scale - 0.5).clamp(0.0, (sw - 1) as f32);
        let y0 = sy as usize;
        let y1 = (y0 + 1).min(sw - 1);
        let fy = sy - y0 as f32;
        for dx in 0..dw {
            let sx = ((dx as f32 + 0.5) * scale - 0.5).clamp(0.0, (sw - 1) as f32);
            let x0 = sx as usize;
            let x1 = (x0 + 1).min(sw - 1);
            let fx = sx - x0 as f32;
            let p00 = (y0 * sw + x0) * 4;
            let p10 = (y0 * sw + x1) * 4;
            let p01 = (y1 * sw + x0) * 4;
            let p11 = (y1 * sw + x1) * 4;
            let dst = (dy * dw + dx) * 4;
            for c in 0..4 {
                let top = src[p00 + c] as f32 + (src[p10 + c] as f32 - src[p00 + c] as f32) * fx;
                let bot = src[p01 + c] as f32 + (src[p11 + c] as f32 - src[p01 + c] as f32) * fx;
                out[dst + c] = (top + (bot - top) * fy + 0.5).clamp(0.0, 255.0) as u8;
            }
        }
    }
    out
}

// --- Background Worker (zero GL stalls) ---

pub struct VaultClipSource {
    pub handle: i64,
    pub name: String,
    pub size: u64,
    pub dur_ms: u64,
    pub w: u32,
    pub h: u32,
    pub orientation: u16,
}

enum WorkReq {
    Create { password: String },
    UnlockPwd { password: String },
    UnlockKey { key: [u8; 32] },
    ChangePwd { old_pwd: String, new_pwd: String },
    Import { items: Vec<MediaItem>, app: AndroidApp },
    ImportEditedBytes { name: String, bytes: Vec<u8>, app: AndroidApp },
    ImportEditedVideoFile { name: String, temp_path: PathBuf, app: AndroidApp },
    Restore { ids: Vec<String>, app: AndroidApp },
    Delete { ids: Vec<String> },
    LoadThumb { id: String, is_video: bool, app: AndroidApp },
    DecodePhoto { id: String, max_w: i32, max_h: i32, app: AndroidApp },
    OpenVideoStream { id: String },
    PreparePhotoEdit { id: String, name: String, mime: String, max_w: i32, max_h: i32, app: AndroidApp },
    PrepareVideoEdit { id: String, name: String, size: u64, app: AndroidApp },
    Lock,
}

enum WorkResp {
    Created(Result<(Vec<VaultMedia>, [u8; 32]), String>),
    Unlocked(Result<(Vec<VaultMedia>, [u8; 32], bool), String>),
    ChangedPwd(Result<(), String>),
    Imported { items: Vec<VaultMedia>, count: usize, err: Option<String> },
    SavedEdited { items: Vec<VaultMedia>, name: String, err: Option<String> },
    Restored { items: Vec<VaultMedia>, count: usize, err: Option<String> },
    Deleted { items: Vec<VaultMedia>, count: usize },
    ThumbReady { id: String, rgba: Vec<u8> },
    ThumbFailed { id: String },
    PhotoReady { id: String, w: u32, h: u32, rgba: Vec<u8> },
    PhotoFailed { id: String },
    VideoStreamReady { id: String, handle: i64 },
    PhotoEditReady(Result<crate::crop_screen::VaultCropSource, String>),
    VideoEditReady(Result<VaultClipSource, String>),
}

fn spawn_worker() -> (mpsc::Sender<WorkReq>, Arc<Mutex<VecDeque<WorkResp>>>) {
    let (tx, rx) = mpsc::channel::<WorkReq>();
    let out: Arc<Mutex<VecDeque<WorkResp>>> = Arc::default();
    let out_w = out.clone();
    thread::Builder::new()
        .name("vault-worker".into())
        .spawn(move || {
            let mut vault: Option<Vault> = None;

            let push = |resp: WorkResp| {
                out_w.lock().unwrap().push_back(resp);
                waker::wake();
            };

            while let Ok(req) = rx.recv() {
                match req {
                    WorkReq::Lock => {
                        revoke_all_streams();
                        vault = None;
                    }
                    WorkReq::Create { password } => {
                        match Vault::create(Path::new(STORAGE_ROOT), &password) {
                            Ok(v) => {
                                let raw_key = *v.master_key().as_bytes();
                                let items = filter_media(v.list_all());
                                vault = Some(v);
                                push(WorkResp::Created(Ok((items, raw_key))));
                            }
                            Err(e) => push(WorkResp::Created(Err(e.to_string()))),
                        }
                    }
                    WorkReq::UnlockPwd { password } => {
                        match Vault::unlock_with_password(Path::new(STORAGE_ROOT), &password) {
                            Ok(v) => {
                                let raw_key = *v.master_key().as_bytes();
                                let items = filter_media(v.list_all());
                                vault = Some(v);
                                push(WorkResp::Unlocked(Ok((items, raw_key, false))));
                            }
                            Err(e) => push(WorkResp::Unlocked(Err(e.to_string()))),
                        }
                    }
                    WorkReq::UnlockKey { key } => {
                        match Vault::unlock_with_raw_key(Path::new(STORAGE_ROOT), key) {
                            Ok(v) => {
                                let raw_key = *v.master_key().as_bytes();
                                let items = filter_media(v.list_all());
                                vault = Some(v);
                                push(WorkResp::Unlocked(Ok((items, raw_key, true))));
                            }
                            Err(e) => push(WorkResp::Unlocked(Err(e.to_string()))),
                        }
                    }
                    WorkReq::ChangePwd { old_pwd, new_pwd } => {
                        let res = match vault.as_mut() {
                            Some(v) => v.change_password(&old_pwd, &new_pwd).map_err(|e| e.to_string()),
                            None => Err("Vault is locked".into()),
                        };
                        push(WorkResp::ChangedPwd(res));
                    }
                    WorkReq::Import { items: to_import, app } => {
                        let Some(v) = vault.as_mut() else {
                            push(WorkResp::Imported { items: Vec::new(), count: 0, err: Some("Vault is locked".into()) });
                            continue;
                        };
                        let _ = v.reload_index();
                        let cancel = AtomicBool::new(false);
                        let mut count = 0usize;
                        let mut last_err = None;
                        for it in to_import {
                            let is_video = it.kind == Kind::Video;
                            let path = jni_media_path(&app, it.id, is_video);
                            if path.is_empty() || !Path::new(&path).is_file() {
                                last_err = Some(format!("Couldn't read {}", it.name));
                                continue;
                            }
                            let thumb_128 = jni_load_media_thumb(&app, it.id, is_video, it.orientation, 128)
                                .filter(|b| b.len() == 128 * 128 * 4);
                            match v.import_file(Path::new(&path), "/", false, thumb_128.as_deref(), &cancel, |_| {}) {
                                Ok(_) => {
                                    let _ = jni_delete_path_and_scan(&app, it.id, is_video, &path);
                                    count += 1;
                                }
                                Err(e) => {
                                    last_err = Some(e.to_string());
                                }
                            }
                        }
                        if count > 0 {
                            library::refresh();
                        }
                        push(WorkResp::Imported {
                            items: filter_media(v.list_all()),
                            count,
                            err: if count == 0 { last_err } else { None },
                        });
                    }
                    WorkReq::Restore { ids, app } => {
                        let Some(v) = vault.as_mut() else {
                            push(WorkResp::Restored { items: Vec::new(), count: 0, err: Some("Vault is locked".into()) });
                            continue;
                        };
                        let cancel = AtomicBool::new(false);
                        let fallback = Path::new("/storage/emulated/0/Pictures/Restored");
                        let mut count = 0usize;
                        let mut last_err = None;
                        for id in ids {
                            match v.export_entry(&id, None, fallback, true, &cancel, &mut |_, _| {}) {
                                Ok(out_path) => {
                                    jni_scan_file(&app, &out_path.to_string_lossy());
                                    count += 1;
                                }
                                Err(e) => last_err = Some(e.to_string()),
                            }
                        }
                        if count > 0 {
                            library::refresh();
                        }
                        push(WorkResp::Restored {
                            items: filter_media(v.list_all()),
                            count,
                            err: if count == 0 { last_err } else { None },
                        });
                    }
                    WorkReq::Delete { ids } => {
                        let Some(v) = vault.as_mut() else { continue };
                        let mut count = 0usize;
                        for id in ids {
                            if v.delete(&id).is_ok() {
                                count += 1;
                            }
                        }
                        push(WorkResp::Deleted { items: filter_media(v.list_all()), count });
                    }
                    WorkReq::LoadThumb { id, is_video, app } => {
                        let Some(v) = vault.as_mut() else {
                            push(WorkResp::ThumbFailed { id });
                            continue;
                        };
                        if let Ok(Some(t128)) = v.read_thumb(&id)
                            && t128.len() == 128 * 128 * 4
                        {
                            let rgba = resize_square_rgba(&t128, 128, thumbs::SIZE);
                            push(WorkResp::ThumbReady { id, rgba });
                            continue;
                        }
                        let generated = if is_video {
                            if let Ok(reader) = v.open_reader(&id) {
                                let handle = register_stream(v.blob_path(&id), v.master_key(), reader);
                                let res = jni_video_thumb_vault(&app, handle, thumbs::SIZE as i32);
                                close_stream_handle(handle);
                                res
                            } else {
                                None
                            }
                        } else if let Ok(bytes) = v.read_all_bytes(&id, 32 * 1024 * 1024) {
                            jni_decode_vault_thumb(&app, &bytes, thumbs::SIZE as i32)
                        } else {
                            None
                        };
                        if let Some(rgba) = generated
                            && rgba.len() == (thumbs::SIZE * thumbs::SIZE * 4) as usize
                        {
                            let t128 = resize_square_rgba(&rgba, thumbs::SIZE, 128);
                            let _ = v.save_thumb(&id, &t128);
                            push(WorkResp::ThumbReady { id, rgba });
                        } else {
                            push(WorkResp::ThumbFailed { id });
                        }
                    }
                    WorkReq::DecodePhoto { id, max_w, max_h, app } => {
                        let Some(v) = vault.as_ref() else {
                            push(WorkResp::PhotoFailed { id });
                            continue;
                        };
                        match v.read_all_bytes(&id, 48 * 1024 * 1024) {
                            Ok(bytes) => {
                                if let Some((w, h, rgba)) = jni_decode_vault_image(&app, &bytes, max_w, max_h) {
                                    push(WorkResp::PhotoReady { id, w, h, rgba });
                                } else {
                                    push(WorkResp::PhotoFailed { id });
                                }
                            }
                            Err(_) => push(WorkResp::PhotoFailed { id }),
                        }
                    }
                    WorkReq::OpenVideoStream { id } => {
                        let Some(v) = vault.as_ref() else { continue };
                        if let Ok(reader) = v.open_reader(&id) {
                            let handle = register_stream(v.blob_path(&id), v.master_key(), reader);
                            push(WorkResp::VideoStreamReady { id, handle });
                        }
                    }
                    WorkReq::PreparePhotoEdit { id, name, mime, max_w, max_h, app } => {
                        let Some(v) = vault.as_ref() else {
                            push(WorkResp::PhotoEditReady(Err("Vault is locked".into())));
                            continue;
                        };
                        match v.read_all_bytes(&id, 48 * 1024 * 1024) {
                            Ok(raw) => {
                                if let Some((w, h, full, rgba)) = jni_decode_vault_image_full(&app, &raw, max_w, max_h) {
                                    push(WorkResp::PhotoEditReady(Ok(crate::crop_screen::VaultCropSource {
                                        name,
                                        mime,
                                        raw_bytes: Arc::new(raw),
                                        preview: Some((w, h, rgba)),
                                        full,
                                    })));
                                } else {
                                    push(WorkResp::PhotoEditReady(Err("Couldn't decode image for editing".into())));
                                }
                            }
                            Err(e) => push(WorkResp::PhotoEditReady(Err(e.to_string()))),
                        }
                    }
                    WorkReq::PrepareVideoEdit { id, name, size, app } => {
                        let Some(v) = vault.as_ref() else {
                            push(WorkResp::VideoEditReady(Err("Vault is locked".into())));
                            continue;
                        };
                        match v.open_reader(&id) {
                            Ok(reader) => {
                                let base_h = register_stream(v.blob_path(&id), v.master_key(), reader);
                                let probe_h = clone_stream_handle(base_h);
                                let (dur_ms, w, h, orientation) = if probe_h > 0 {
                                    let info = jni_video_info_vault(&app, probe_h);
                                    close_stream_handle(probe_h);
                                    info
                                } else {
                                    (0, 0, 0, 0)
                                };
                                push(WorkResp::VideoEditReady(Ok(VaultClipSource {
                                    handle: base_h,
                                    name,
                                    size,
                                    dur_ms,
                                    w,
                                    h,
                                    orientation,
                                })));
                            }
                            Err(e) => push(WorkResp::VideoEditReady(Err(e.to_string()))),
                        }
                    }
                    WorkReq::ImportEditedBytes { name, bytes, app } => {
                        let Some(v) = vault.as_mut() else {
                            push(WorkResp::SavedEdited { items: Vec::new(), name, err: Some("Vault is locked".into()) });
                            continue;
                        };
                        let thumb_128 = jni_decode_vault_thumb(&app, &bytes, 128).filter(|b| b.len() == 128 * 128 * 4);
                        match v.import_bytes(&name, "/", &bytes, thumb_128.as_deref()) {
                            Ok(entry) => push(WorkResp::SavedEdited {
                                items: filter_media(v.list_all()),
                                name: entry.name,
                                err: None,
                            }),
                            Err(e) => push(WorkResp::SavedEdited {
                                items: filter_media(v.list_all()),
                                name,
                                err: Some(e.to_string()),
                            }),
                        }
                    }
                    WorkReq::ImportEditedVideoFile { name, temp_path, app } => {
                        let Some(v) = vault.as_mut() else {
                            let _ = std::fs::remove_file(&temp_path);
                            push(WorkResp::SavedEdited { items: Vec::new(), name, err: Some("Vault is locked".into()) });
                            continue;
                        };
                        let cancel = AtomicBool::new(false);
                        let res = v.import_named_file(&temp_path, &name, "/", true, None, &cancel);
                        let _ = std::fs::remove_file(&temp_path);
                        match res {
                            Ok(entry) => {
                                // Pre-generate encrypted 128x128 thumbnail for instant display in Files & Gallery
                                if let Ok(reader) = v.open_reader(&entry.id) {
                                    let th = register_stream(v.blob_path(&entry.id), v.master_key(), reader);
                                    if let Some(t128) = jni_video_thumb_vault(&app, th, 128)
                                        && t128.len() == 128 * 128 * 4
                                    {
                                        let _ = v.save_thumb(&entry.id, &t128);
                                    }
                                    close_stream_handle(th);
                                }
                                push(WorkResp::SavedEdited {
                                    items: filter_media(v.list_all()),
                                    name: entry.name,
                                    err: None,
                                });
                            }
                            Err(e) => push(WorkResp::SavedEdited {
                                items: filter_media(v.list_all()),
                                name,
                                err: Some(e.to_string()),
                            }),
                        }
                    }
                }
            }
        })
        .expect("vault worker thread");
    (tx, out)
}

// --- Screen State & Actions ---

pub enum Action {
    None,
    Close,
    EditPhoto(crate::crop_screen::VaultCropSource),
    EditVideo(VaultClipSource),
}

#[derive(Clone, Debug)]
enum Dialog {
    NeedAllFiles,
    Setup {
        pwd: String,
        confirm: String,
        focus: usize, // 0 = pwd, 1 = confirm
        reveal: bool,
        error: Option<String>,
    },
    Unlock {
        pwd: String,
        reveal: bool,
        has_bio: bool,
        error: Option<String>,
    },
    ChangePwd {
        old_pwd: String,
        new_pwd: String,
        confirm: String,
        focus: usize, // 0, 1, 2
        reveal: bool,
        error: Option<String>,
    },
    ConfirmDelete {
        ids: Vec<String>,
    },
    Busy(String),
}

struct VaultViewer {
    index: usize,
    bars: bool,
    /// Decoded full photo in RAM -> GL texture (freed immediately on switch/close/lock).
    photo_id: Option<String>,
    photo_tex: Option<Tex>,
    photo_loading: bool,
    photo_failed: bool,
    /// Inline encrypted video streaming over loopback HTTP -> SurfaceTexture.
    video_id: Option<String>,
    video_tex: Option<glow::Texture>,
    video_draw: Option<VideoDraw>,
    video_tm: [f32; 16],
    video_dims: (u32, u32),
    video_prepared: bool,
    video_playing: bool,
    video_muted: bool,
    video_error: bool,
    /// Horizontal swipe gesture between vault items.
    swipe_down: Option<(f32, f32, Instant)>,
    swipe_dx: f32,
    swiping: bool,
    seeking: bool,
}

impl VaultViewer {
    fn new(index: usize) -> Self {
        Self {
            index,
            bars: true,
            photo_id: None,
            photo_tex: None,
            photo_loading: false,
            photo_failed: false,
            video_id: None,
            video_tex: None,
            video_draw: None,
            video_tm: [
                1.0, 0.0, 0.0, 0.0,
                0.0, 1.0, 0.0, 0.0,
                0.0, 0.0, 1.0, 0.0,
                0.0, 0.0, 0.0, 1.0,
            ],
            video_dims: (0, 0),
            video_prepared: false,
            video_playing: false,
            video_muted: false,
            video_error: false,
            swipe_down: None,
            swipe_dx: 0.0,
            swiping: false,
            seeking: false,
        }
    }

    fn stop_video(&mut self, app: &AndroidApp, gl: Option<&Context>) {
        if self.video_id.is_some() || self.video_tex.is_some() {
            video::close(app);
            self.video_id = None;
            self.video_prepared = false;
            self.video_playing = false;
            self.video_error = false;
            if let (Some(g), Some(t)) = (gl, self.video_tex.take()) {
                unsafe { g.delete_texture(t) };
            }
        }
    }

    fn free_gl(&mut self, app: &AndroidApp, gl: &Context) {
        if let Some(t) = self.photo_tex.take() {
            t.free(gl);
        }
        self.stop_video(app, Some(gl));
        if let Some(vd) = self.video_draw.take() {
            vd.free(gl);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Press {
    Back,
    LockBtn,
    More,
    MenuSelect,
    MenuChangePwd,
    MenuLock,
    Restore,
    Delete,
    DialogCancel,
    DialogOk,
    DialogBio,
    DialogField(usize),
    DialogEye,
    ViewerBack,
    ViewerLock,
    ViewerPlay,
    ViewerMute,
    ViewerEdit,
    ViewerRestore,
    ViewerDelete,
}

pub struct VaultScreen {
    app: AndroidApp,
    d: f32,
    unlocked: bool,
    items: Vec<VaultMedia>,
    selected: HashSet<String>,
    scroller: Scroller,
    press: Option<Press>,
    menu: bool,
    menu_rows: Vec<(f32, f32)>,
    dialog: Option<Dialog>,
    viewer: Option<VaultViewer>,
    closed_viewers: Vec<VaultViewer>,
    /// Items queued via `Move to -> Private Vault` while vault was locked.
    pending_import: Vec<MediaItem>,
    /// Thumbnail state: queued/failed/ready.
    thumb_inflight: HashSet<String>,
    thumb_failed: HashSet<String>,
    thumb_ready: VecDeque<(String, Vec<u8>)>,
    /// Keys uploaded to `Renderer` atlas so we forget them all on Lock.
    uploaded_keys: HashSet<String>,
    /// Pending MediaDataSource stream handle waiting for GL context to allocate OES texture.
    pending_video_stream: Option<(String, i64)>,
    /// Decoded full photo waiting for GL context to upload `Tex`.
    pending_photo: Option<(String, u32, u32, Vec<u8>)>,
    /// Background worker.
    tx: mpsc::Sender<WorkReq>,
    rx: Arc<Mutex<VecDeque<WorkResp>>>,
    /// Temporary toast message + timestamp.
    toast: Option<(Instant, String)>,
    /// Last drawn frame metrics.
    last: Option<Frame>,
    /// Track whether we asked Android Settings for All Files Access so Resume re-checks.
    waiting_all_files: bool,
    /// Stored dialog hit-rects from latest draw for rock-solid touch handling.
    dlg_rects: DialogRects,
}

#[derive(Default, Clone, Copy)]
struct DialogRects {
    box_rc: Rect,
    fields: [Rect; 3],
    field_count: usize,
    eye_rc: Rect,
    bio_rc: Rect,
    cancel_rc: Rect,
    ok_rc: Rect,
}

impl VaultScreen {
    pub fn open(app: &AndroidApp, d: f32, pending_import: Vec<MediaItem>) -> Self {
        set_secure_screen(app, true);
        let (tx, rx) = spawn_worker();
        let mut s = Self {
            app: app.clone(),
            d,
            unlocked: false,
            items: Vec::new(),
            selected: HashSet::new(),
            scroller: Scroller::new(8.0 * d, d),
            press: None,
            menu: false,
            menu_rows: Vec::new(),
            dialog: None,
            viewer: None,
            closed_viewers: Vec::new(),
            pending_import,
            thumb_inflight: HashSet::new(),
            thumb_failed: HashSet::new(),
            thumb_ready: VecDeque::new(),
            uploaded_keys: HashSet::new(),
            pending_video_stream: None,
            pending_photo: None,
            tx,
            rx,
            toast: None,
            last: None,
            waiting_all_files: false,
            dlg_rects: DialogRects::default(),
        };
        s.begin_entry_flow();
        s
    }

    pub fn set_density(&mut self, d: f32) {
        if (d - self.d).abs() > 0.001 {
            self.d = d;
            self.scroller = Scroller::new(8.0 * d, d);
        }
    }

    pub fn is_viewing(&self) -> bool {
        self.viewer.is_some()
    }

    pub fn wants_keyboard(&self) -> bool {
        matches!(
            self.dialog,
            Some(Dialog::Setup { .. } | Dialog::Unlock { .. } | Dialog::ChangePwd { .. })
        )
    }

    pub fn has_pending_work(&self) -> bool {
        !self.rx.lock().unwrap().is_empty()
            || !BIO_EVENTS.lock().unwrap().is_empty()
            || !self.thumb_ready.is_empty()
            || self.pending_photo.is_some()
            || self.pending_video_stream.is_some()
            || self.viewer.as_ref().is_some_and(|v| v.video_playing)
    }

    pub fn import_edited_photo(&mut self, name: String, bytes: Vec<u8>) {
        self.dialog = Some(Dialog::Busy("Encrypting edited copy...".into()));
        let _ = self.tx.send(WorkReq::ImportEditedBytes { name, bytes, app: self.app.clone() });
    }

    pub fn import_edited_video(&mut self, name: String, temp_path: PathBuf) {
        self.dialog = Some(Dialog::Busy("Encrypting clipped video...".into()));
        let _ = self.tx.send(WorkReq::ImportEditedVideoFile { name, temp_path, app: self.app.clone() });
    }

    /// Re-check All Files Access when returning from Android Settings.
    pub fn on_resume(&mut self) {
        if self.waiting_all_files && has_all_files_access(&self.app) {
            self.waiting_all_files = false;
            self.begin_entry_flow();
        }
    }

    fn begin_entry_flow(&mut self) {
        if !has_all_files_access(&self.app) {
            self.dialog = Some(Dialog::NeedAllFiles);
            return;
        }
        let exists = Vault::exists(Path::new(STORAGE_ROOT));
        if !exists {
            self.dialog = Some(Dialog::Setup {
                pwd: String::new(),
                confirm: String::new(),
                focus: 0,
                reveal: false,
                error: None,
            });
            keyboard::clear(&self.app);
            keyboard::show(&self.app, true);
            return;
        }
        let has_bio = has_vault_biometric(&self.app);
        self.dialog = Some(Dialog::Unlock {
            pwd: String::new(),
            reveal: false,
            has_bio,
            error: None,
        });
        if has_bio {
            keyboard::show(&self.app, false);
            unlock_vault_biometric(&self.app);
        } else {
            keyboard::clear(&self.app);
            keyboard::show(&self.app, true);
        }
    }

    fn show_toast(&mut self, msg: impl Into<String>) {
        self.toast = Some((Instant::now(), msg.into()));
    }

    /// Lock vault, zeroize keys, free GL textures, forget atlas thumbnails, clear FLAG_SECURE.
    pub fn lock_and_cleanup(&mut self, gl: Option<&Context>, r: Option<&mut Renderer>) {
        keyboard::show(&self.app, false);
        if let Some(mut v) = self.viewer.take() {
            if let Some(g) = gl {
                v.free_gl(&self.app, g);
            } else {
                v.stop_video(&self.app, None);
            }
        }
        for mut v in self.closed_viewers.drain(..) {
            if let Some(g) = gl {
                v.free_gl(&self.app, g);
            } else {
                v.stop_video(&self.app, None);
            }
        }
        if let Some(r) = r {
            for k in self.uploaded_keys.drain() {
                r.forget_icon(&k);
            }
        } else {
            self.uploaded_keys.clear();
        }
        revoke_all_streams();
        // Defense-in-depth: wipe any leftover private clip temp files if app was interrupted.
        if let Some(dir) = self.app.internal_data_path()
            && let Ok(rd) = std::fs::read_dir(dir)
        {
            for entry in rd.flatten() {
                let p = entry.path();
                if p.file_name().and_then(|s| s.to_str()).is_some_and(|n| n.starts_with("vault_clip_")) {
                    let _ = std::fs::remove_file(p);
                }
            }
        }
        let _ = self.tx.send(WorkReq::Lock);
        self.unlocked = false;
        self.items.clear();
        self.selected.clear();
        self.thumb_inflight.clear();
        self.thumb_failed.clear();
        self.thumb_ready.clear();
        self.pending_photo = None;
        self.pending_video_stream = None;
        self.dialog = None;
        set_secure_screen(&self.app, false);
    }

    /// Handle keyboard text updates & Enter key from `lib.rs` loop.
    pub fn on_keyboard(&mut self, text: Option<String>, action: bool) -> bool {
        let mut changed = false;
        if let Some(t) = text {
            match self.dialog.as_mut() {
                Some(Dialog::Setup { pwd, confirm, focus, error, .. }) => {
                    if *focus == 0 { *pwd = t; } else { *confirm = t; }
                    *error = None;
                    changed = true;
                }
                Some(Dialog::Unlock { pwd, error, .. }) => {
                    *pwd = t;
                    *error = None;
                    changed = true;
                }
                Some(Dialog::ChangePwd { old_pwd, new_pwd, confirm, focus, error, .. }) => {
                    match *focus {
                        0 => *old_pwd = t,
                        1 => *new_pwd = t,
                        _ => *confirm = t,
                    }
                    *error = None;
                    changed = true;
                }
                _ => {}
            }
        }
        if action {
            self.submit_dialog();
            changed = true;
        }
        changed
    }

    /// Drain worker & biometric responses. Returns true if a redraw is needed.
    pub fn poll(&mut self) -> (bool, Action) {
        let mut dirty = false;

        for bio in take_bio_events() {
            dirty = true;
            match bio {
                BioEvent::Enrolled => {
                    self.show_toast("Fingerprint unlock enabled");
                }
                BioEvent::Unlocked(key) => {
                    self.dialog = Some(Dialog::Busy("Unlocking Private Vault...".into()));
                    let _ = self.tx.send(WorkReq::UnlockKey { key });
                }
                BioEvent::FallbackToPassword(msg) => {
                    let err = if msg.is_empty() { None } else { Some(msg) };
                    self.dialog = Some(Dialog::Unlock {
                        pwd: String::new(),
                        reveal: false,
                        has_bio: has_vault_biometric(&self.app),
                        error: err,
                    });
                    keyboard::clear(&self.app);
                    keyboard::show(&self.app, true);
                }
                BioEvent::Cancelled(msg) => {
                    if !self.unlocked {
                        let err = if msg.is_empty() { None } else { Some(msg) };
                        self.dialog = Some(Dialog::Unlock {
                            pwd: String::new(),
                            reveal: false,
                            has_bio: has_vault_biometric(&self.app),
                            error: err,
                        });
                    } else if !msg.is_empty() {
                        self.show_toast(msg);
                    }
                }
            }
        }

        let resps: Vec<WorkResp> = self.rx.lock().unwrap().drain(..).collect();
        for resp in resps {
            dirty = true;
            match resp {
                WorkResp::Created(Ok((items, raw_key))) => {
                    self.unlocked = true;
                    self.items = items;
                    self.dialog = None;
                    keyboard::show(&self.app, false);
                    if can_use_biometrics(&self.app) {
                        enroll_vault_biometric(&self.app, &raw_key);
                    } else {
                        self.show_toast("Private Vault created");
                    }
                    self.flush_pending_import();
                }
                WorkResp::Created(Err(e)) => {
                    self.dialog = Some(Dialog::Setup {
                        pwd: String::new(),
                        confirm: String::new(),
                        focus: 0,
                        reveal: false,
                        error: Some(e),
                    });
                    keyboard::clear(&self.app);
                    keyboard::show(&self.app, true);
                }
                WorkResp::Unlocked(Ok((items, raw_key, via_bio))) => {
                    self.unlocked = true;
                    self.items = items;
                    self.dialog = None;
                    keyboard::show(&self.app, false);
                    if !via_bio && can_use_biometrics(&self.app) && !has_vault_biometric(&self.app) {
                        enroll_vault_biometric(&self.app, &raw_key);
                    }
                    self.flush_pending_import();
                }
                WorkResp::Unlocked(Err(e)) => {
                    let msg = if e.to_lowercase().contains("wrong") || e.to_lowercase().contains("decrypt") || e.to_lowercase().contains("password") {
                        "Incorrect vault password".to_string()
                    } else {
                        e
                    };
                    self.dialog = Some(Dialog::Unlock {
                        pwd: String::new(),
                        reveal: false,
                        has_bio: has_vault_biometric(&self.app),
                        error: Some(msg),
                    });
                    keyboard::clear(&self.app);
                    keyboard::show(&self.app, true);
                }
                WorkResp::ChangedPwd(Ok(())) => {
                    clear_vault_biometric(&self.app);
                    self.dialog = None;
                    keyboard::show(&self.app, false);
                    self.show_toast("Vault password updated");
                }
                WorkResp::ChangedPwd(Err(e)) => {
                    self.dialog = Some(Dialog::ChangePwd {
                        old_pwd: String::new(),
                        new_pwd: String::new(),
                        confirm: String::new(),
                        focus: 0,
                        reveal: false,
                        error: Some(e),
                    });
                    keyboard::clear(&self.app);
                    keyboard::show(&self.app, true);
                }
                WorkResp::Imported { items, count, err } => {
                    self.items = items;
                    self.dialog = None;
                    if let Some(e) = err {
                        self.show_toast(e);
                    } else if count == 1 {
                        self.show_toast("1 item locked in Private Vault");
                    } else if count > 1 {
                        self.show_toast(format!("{count} items locked in Private Vault"));
                    }
                }
                WorkResp::Restored { items, count, err } => {
                    self.items = items;
                    self.selected.clear();
                    self.dialog = None;
                    self.clamp_viewer_after_removal();
                    if let Some(e) = err {
                        self.show_toast(e);
                    } else if count == 1 {
                        self.show_toast("Restored 1 item to Gallery");
                    } else if count > 1 {
                        self.show_toast(format!("Restored {count} items to Gallery"));
                    }
                }
                WorkResp::Deleted { items, count } => {
                    self.items = items;
                    self.selected.clear();
                    self.dialog = None;
                    self.clamp_viewer_after_removal();
                    if count == 1 {
                        self.show_toast("Permanently deleted 1 item");
                    } else if count > 1 {
                        self.show_toast(format!("Permanently deleted {count} items"));
                    }
                }
                WorkResp::ThumbReady { id, rgba } => {
                    self.thumb_inflight.remove(&id);
                    self.thumb_ready.push_back((id, rgba));
                }
                WorkResp::ThumbFailed { id } => {
                    self.thumb_inflight.remove(&id);
                    self.thumb_failed.insert(id);
                }
                WorkResp::PhotoReady { id, w, h, rgba } => {
                    self.pending_photo = Some((id, w, h, rgba));
                }
                WorkResp::PhotoFailed { id } => {
                    if let Some(v) = self.viewer.as_mut()
                        && v.photo_id.as_deref() == Some(id.as_str())
                    {
                        v.photo_loading = false;
                        v.photo_failed = true;
                    }
                }
                WorkResp::VideoStreamReady { id, handle } => {
                    self.pending_video_stream = Some((id, handle));
                }
                WorkResp::PhotoEditReady(res) => {
                    self.dialog = None;
                    match res {
                        Ok(src) => return (true, Action::EditPhoto(src)),
                        Err(e) => self.show_toast(e),
                    }
                }
                WorkResp::VideoEditReady(res) => {
                    self.dialog = None;
                    match res {
                        Ok(src) => return (true, Action::EditVideo(src)),
                        Err(e) => self.show_toast(e),
                    }
                }
                WorkResp::SavedEdited { items, name, err } => {
                    if !items.is_empty() {
                        self.items = items;
                        // Jump viewer to the newly created encrypted copy (sorted newest first -> index 0).
                        if let Some(v) = self.viewer.as_mut() {
                            v.stop_video(&self.app, None);
                            v.index = self.items.iter().position(|it| it.entry.name == name).unwrap_or(0);
                            v.photo_id = None;
                            v.photo_loading = false;
                            v.photo_failed = false;
                        }
                    }
                    self.dialog = None;
                    if let Some(e) = err {
                        self.show_toast(e);
                    } else {
                        self.show_toast(format!("Saved encrypted: {name}"));
                    }
                }
            }
        }

        // Poll native video player events while viewing a vault video.
        if let Some(v) = self.viewer.as_mut()
            && v.video_id.is_some()
        {
            for ev in video::take_events() {
                dirty = true;
                match ev {
                    video::Event::Prepared(w, h) => {
                        v.video_dims = (w, h);
                        v.video_prepared = true;
                        video::mute(&self.app, v.video_muted);
                        video::play(&self.app);
                        v.video_playing = true;
                    }
                    video::Event::Completed => {
                        v.video_playing = false;
                        v.bars = true;
                    }
                    video::Event::Paused => {
                        v.video_playing = false;
                    }
                    video::Event::Error => {
                        v.video_playing = false;
                        v.video_error = true;
                    }
                }
            }
        }

        (dirty, Action::None)
    }

    fn flush_pending_import(&mut self) {
        if !self.pending_import.is_empty() {
            let items = std::mem::take(&mut self.pending_import);
            let n = items.len();
            self.dialog = Some(Dialog::Busy(if n == 1 {
                "Encrypting 1 item...".into()
            } else {
                format!("Encrypting {n} items...")
            }));
            let _ = self.tx.send(WorkReq::Import { items, app: self.app.clone() });
        }
    }

    fn clamp_viewer_after_removal(&mut self) {
        let Some(v) = self.viewer.as_mut() else { return };
        if self.items.is_empty() {
            if let Some(mut old) = self.viewer.take() {
                old.stop_video(&self.app, None);
                self.closed_viewers.push(old);
            }
            return;
        }
        if v.index >= self.items.len() {
            v.index = self.items.len() - 1;
        }
        v.photo_id = None;
        v.photo_loading = false;
        v.photo_failed = false;
        v.stop_video(&self.app, None);
    }

    pub fn back(&mut self) -> Action {
        if matches!(self.dialog, Some(Dialog::Busy(_))) {
            return Action::None;
        }
        if self.dialog.is_some() {
            keyboard::show(&self.app, false);
            self.dialog = None;
            if !self.unlocked {
                return Action::Close;
            }
            return Action::None;
        }
        if std::mem::take(&mut self.menu) {
            return Action::None;
        }
        if let Some(mut v) = self.viewer.take() {
            v.stop_video(&self.app, None);
            self.closed_viewers.push(v);
            return Action::None;
        }
        if !self.selected.is_empty() {
            self.selected.clear();
            return Action::None;
        }
        Action::Close
    }

    fn submit_dialog(&mut self) {
        let Some(dlg) = self.dialog.as_mut() else { return };
        match dlg {
            Dialog::NeedAllFiles => {
                self.waiting_all_files = true;
                request_all_files_access(&self.app);
            }
            Dialog::Setup { pwd, confirm, focus, error, .. } => {
                if *focus == 0 && confirm.is_empty() && !pwd.is_empty() {
                    *focus = 1;
                    keyboard::set_text(&self.app, confirm);
                    return;
                }
                if pwd.len() < 4 {
                    *error = Some("Password must be at least 4 characters".into());
                    return;
                }
                if pwd != confirm {
                    *error = Some("Passwords do not match".into());
                    return;
                }
                let password = pwd.clone();
                keyboard::show(&self.app, false);
                self.dialog = Some(Dialog::Busy("Creating Private Vault...".into()));
                let _ = self.tx.send(WorkReq::Create { password });
            }
            Dialog::Unlock { pwd, error, .. } => {
                if pwd.is_empty() {
                    *error = Some("Enter your vault password".into());
                    return;
                }
                let password = pwd.clone();
                keyboard::show(&self.app, false);
                self.dialog = Some(Dialog::Busy("Unlocking Private Vault...".into()));
                let _ = self.tx.send(WorkReq::UnlockPwd { password });
            }
            Dialog::ChangePwd { old_pwd, new_pwd, confirm, focus, error, .. } => {
                if *focus == 0 && new_pwd.is_empty() && !old_pwd.is_empty() {
                    *focus = 1;
                    keyboard::set_text(&self.app, new_pwd);
                    return;
                }
                if *focus == 1 && confirm.is_empty() && !new_pwd.is_empty() {
                    *focus = 2;
                    keyboard::set_text(&self.app, confirm);
                    return;
                }
                if old_pwd.is_empty() {
                    *error = Some("Enter your current password".into());
                    return;
                }
                if new_pwd.len() < 4 {
                    *error = Some("New password must be at least 4 characters".into());
                    return;
                }
                if new_pwd != confirm {
                    *error = Some("New passwords do not match".into());
                    return;
                }
                let (o, n) = (old_pwd.clone(), new_pwd.clone());
                keyboard::show(&self.app, false);
                self.dialog = Some(Dialog::Busy("Updating password...".into()));
                let _ = self.tx.send(WorkReq::ChangePwd { old_pwd: o, new_pwd: n });
            }
            Dialog::ConfirmDelete { ids, .. } => {
                let ids = ids.clone();
                self.dialog = Some(Dialog::Busy("Deleting...".into()));
                let _ = self.tx.send(WorkReq::Delete { ids });
            }
            Dialog::Busy(_) => {}
        }
    }

    fn top(&self, f: &Frame) -> f32 {
        f.ins.top + BAR_DP * self.d
    }

    fn bottom(&self, f: &Frame) -> f32 {
        f.h - f.ins.bottom - if !self.selected.is_empty() { BOTTOM_DP * self.d } else { 0.0 }
    }

    fn tile(&self, f: &Frame) -> f32 {
        let gap = GAP_DP * self.d;
        (f.w - f.ins.left - f.ins.right - gap * (COLS - 1) as f32) / COLS as f32
    }

    fn grid_top(&self) -> f32 {
        44.0 * self.d
    }

    fn content_h(&self, f: &Frame) -> f32 {
        let step = self.tile(f) + GAP_DP * self.d;
        self.grid_top() + self.items.len().div_ceil(COLS) as f32 * step + 24.0 * self.d
    }

    fn thumb_key(id: &str) -> String {
        format!("v_{id}")
    }

    fn switch_viewer_index(&mut self, new_idx: usize, gl: Option<&Context>) {
        if new_idx >= self.items.len() {
            return;
        }
        if let Some(v) = self.viewer.as_mut() {
            if v.index == new_idx {
                return;
            }
            v.stop_video(&self.app, gl);
            if let (Some(g), Some(t)) = (gl, v.photo_tex.take()) {
                t.free(g);
            }
            v.index = new_idx;
            v.photo_id = None;
            v.photo_loading = false;
            v.photo_failed = false;
        }
    }

    // --- Drawing ---

    #[allow(clippy::too_many_arguments)]
    pub fn draw(
        &mut self,
        gl: &Context,
        r: &mut Renderer,
        batch: &mut Batch,
        pd: &PhotoDraw,
        f: Frame,
        screen: (i32, i32),
        now: Instant,
    ) -> bool {
        let d = self.d;
        self.last = Some(f);

        for mut old in self.closed_viewers.drain(..) {
            old.free_gl(&self.app, gl);
        }

        // Upload ready encrypted thumbnails into Renderer's 255x255 icon atlas.
        let mut uploaded = 0;
        while uploaded < 4 {
            let Some((id, rgba)) = self.thumb_ready.pop_front() else { break };
            let key = Self::thumb_key(&id);
            r.icon(gl, &key, &rgba, thumbs::SIZE, thumbs::SIZE);
            self.uploaded_keys.insert(key);
            uploaded += 1;
        }

        // Upload decoded full RAM photo texture if viewer is open on that item.
        if let Some((id, w, h, rgba)) = self.pending_photo.take()
            && let Some(v) = self.viewer.as_mut()
            && v.photo_id.as_deref() == Some(id.as_str())
        {
            if let Some(old) = v.photo_tex.take() {
                old.free(gl);
            }
            v.photo_tex = Tex::upload(gl, w, h, &rgba);
            v.photo_loading = false;
            v.photo_failed = v.photo_tex.is_none();
        }

        // Open pending MediaDataSource handle into OES texture if viewer is still on that item.
        if let Some((id, handle)) = self.pending_video_stream.take() {
            if let Some(v) = self.viewer.as_mut()
                && v.video_id.as_deref() == Some(id.as_str())
            {
                if v.video_draw.is_none() {
                    v.video_draw = VideoDraw::new(gl);
                }
                if let Some(old) = v.video_tex.take() {
                    unsafe { gl.delete_texture(old) };
                }
                if let Some(tex) = video::new_texture(gl) {
                    v.video_tex = Some(tex);
                    video::open_vault(&self.app, handle, tex);
                } else {
                    streams_map().lock().unwrap().remove(&handle);
                    v.video_error = true;
                }
            } else {
                streams_map().lock().unwrap().remove(&handle);
            }
        }

        let mut anim = !self.thumb_ready.is_empty();

        if self.viewer.is_some() {
            anim |= self.draw_viewer(gl, r, batch, pd, f, screen, now);
        } else {
            anim |= self.draw_grid(gl, r, batch, f, now);
        }

        // Modal dialog over grid/viewer
        if self.dialog.is_some() {
            self.draw_dialog(gl, r, batch, f);
            if matches!(self.dialog, Some(Dialog::Busy(_))) {
                anim = true;
            }
        }

        // Keyboard-safe toast: placed right below input dialog if one is open, else near bottom.
        if let Some((at, msg)) = self.toast.as_ref() {
            if now < *at + TOAST_FOR {
                let above = if self.wants_keyboard() && self.dlg_rects.box_rc.h > 0.0 {
                    // Place toast directly underneath the top-anchored password dialog!
                    self.dlg_rects.box_rc.y + self.dlg_rects.box_rc.h + 72.0 * d
                } else {
                    f.h - f.ins.bottom - 72.0 * d
                };
                widgets::toast(gl, r, batch, msg, f.w, above, d);
                anim = true;
            } else {
                self.toast = None;
            }
        }

        anim
    }

    fn draw_grid(&mut self, gl: &Context, r: &mut Renderer, batch: &mut Batch, f: Frame, now: Instant) -> bool {
        let d = self.d;
        let (top, bottom) = (self.top(&f), self.bottom(&f));
        self.scroller.set_bounds((self.content_h(&f) - (bottom - top)).max(0.0));
        let scroll = self.scroller.offset(now);
        let x0 = f.ins.left;
        let white = Rgba::hex(WHITE);

        batch.rect(Rect::new(0.0, 0.0, f.w, f.h), Rgba::hex(BLACK), 0.0);

        if !self.unlocked {
            // Subtle locked backdrop while modal dialog is shown
            let em = 16.0 * d;
            let msg = "Private Vault is locked";
            let mw = r.measure(msg, em, f.w, Weight::Light);
            r.text(gl, batch, msg, (f.w - mw) / 2.0, top + 140.0 * d, em, f.w, Rgba::hex(TEXT_QUIET), Weight::Light);
        } else if self.items.is_empty() {
            let cy = top + 110.0 * d;
            draw_lock_icon(batch, f.w / 2.0 - 20.0 * d, cy - 48.0 * d, 40.0 * d, Rgba::hex(holo::accent()));
            for (i, msg) in [
                "Private Vault is empty",
                "Select photos or videos and tap MOVE -> Private Vault",
                "Media locked in Holo Files also appears here",
            ]
            .iter()
            .enumerate()
            {
                let em = if i == 0 { 18.0 * d } else { 14.0 * d };
                let color = if i == 0 { white } else { Rgba::hex(TEXT_QUIET) };
                let mw = r.measure(msg, em, f.w - 32.0 * d, Weight::Regular);
                r.text(gl, batch, msg, (f.w - mw) / 2.0, cy + 16.0 * d + i as f32 * 26.0 * d, em, f.w - 32.0 * d, color, Weight::Regular);
            }
        } else {
            let summary = if self.selected.is_empty() {
                format!("{} encrypted · Shared with Holo Files", format::count(self.items.len()))
            } else {
                format!("{} selected", self.selected.len())
            };
            r.text(gl, batch, &summary, x0 + 16.0 * d, top + 28.0 * d - scroll, 13.0 * d, f.w - 32.0 * d, Rgba::hex(TEXT_QUIET), Weight::Regular);

            let tile = self.tile(&f);
            let step = tile + GAP_DP * d;
            for (i, item) in self.items.iter().enumerate() {
                let y = top + self.grid_top() + (i / COLS) as f32 * step - scroll;
                if y > bottom || y + tile < top {
                    continue;
                }
                let rect = Rect::new(x0 + (i % COLS) as f32 * step, y, tile, tile);
                let key = Self::thumb_key(&item.entry.id);
                match r.icon_uv(&key) {
                    Some(uv) => batch.image(rect, uv, 0.0, 1.0),
                    None => {
                        batch.rect(rect, Rgba::hex(TILE_EMPTY), 0.0);
                        // Subtle geometric placeholder icon
                        if item.kind == MediaKind::Video {
                            widgets::play_triangle(batch, rect.x + rect.w / 2.0 - 8.0 * d, rect.y + rect.h / 2.0, 18.0 * d, Rgba::hex(0x555555));
                        } else {
                            chrome::picture_glyph(batch, rect.x + rect.w / 2.0 - 14.0 * d, rect.y + rect.h / 2.0 - 14.0 * d, 28.0 * d, Rgba::hex(0x444444));
                        }
                        if !self.thumb_inflight.contains(&item.entry.id) && !self.thumb_failed.contains(&item.entry.id) {
                            self.thumb_inflight.insert(item.entry.id.clone());
                            let _ = self.tx.send(WorkReq::LoadThumb {
                                id: item.entry.id.clone(),
                                is_video: item.kind == MediaKind::Video,
                                app: self.app.clone(),
                            });
                        }
                    }
                }
                if item.kind == MediaKind::Video {
                    widgets::badge(gl, r, batch, rect.x + rect.w, rect.y + rect.h, "VIDEO", true, d);
                }
                if !self.selected.is_empty() {
                    let on = self.selected.contains(&item.entry.id);
                    if on {
                        batch.outline(rect, Rgba::hex(holo::accent()), 0.0, 3.0 * d);
                    }
                    widgets::checkbox(batch, rect.x + rect.w - 30.0 * d, rect.y + 4.0 * d, 26.0 * d, on);
                }
            }
        }

        // Top action bar
        batch.rect(Rect::new(0.0, bottom, f.w, f.h - bottom), Rgba::hex(BLACK), 0.0);
        let title = if !self.selected.is_empty() {
            format!("{} selected", self.selected.len())
        } else {
            "Private Vault".into()
        };
        chrome::back_bar(gl, r, batch, f.w, f.ins.top, &title, self.press == Some(Press::Back), d);
        let cy = f.ins.top + BAR_DP * d / 2.0;

        if self.unlocked {
            // Holo Blue LOCK button + overflow ⋮
            let lock_rc = Rect::new(f.w - 116.0 * d, f.ins.top + 10.0 * d, 64.0 * d, 36.0 * d);
            let bg = if self.press == Some(Press::LockBtn) {
                Rgba::hex(holo::accent()).with_alpha(0.45)
            } else {
                Rgba::hex(holo::accent()).with_alpha(0.18)
            };
            batch.rect(lock_rc, bg, 2.0 * d);
            batch.outline(lock_rc, Rgba::hex(holo::accent()), 2.0 * d, 1.0 * d);
            let lem = 12.0 * d;
            let lw = r.measure_spaced("LOCK", lem, 0.6 * d, Weight::Bold);
            r.text_spaced(
                gl,
                batch,
                "LOCK",
                lock_rc.x + (lock_rc.w - lw) / 2.0,
                widgets::baseline(r, lock_rc.y + lock_rc.h / 2.0, lem, d),
                lem,
                0.6 * d,
                lock_rc.w,
                Rgba::hex(holo::accent()),
                Weight::Bold,
            );

            if self.press == Some(Press::More) {
                batch.rect(Rect::new(f.w - 48.0 * d, f.ins.top, 48.0 * d, BAR_DP * d), Rgba::hex(holo::accent()).with_alpha(0.3), 0.0);
            }
            widgets::overflow(batch, f.w - 26.0 * d, cy, d);
        }

        // Bottom selection action bar (RESTORE | DELETE FOREVER)
        if !self.selected.is_empty() {
            let by = bottom;
            batch.rect(Rect::new(0.0, by, f.w, f.h - by), Rgba::hex(BAR), 0.0);
            batch.rect(Rect::new(0.0, by, f.w, 1.0 * d), Rgba::hex(DIVIDER), 0.0);
            let half = f.w / 2.0;
            for (i, (p, label, icon)) in [(Press::Restore, "RESTORE", "RESTORE"), (Press::Delete, "DELETE", "DELETE")].into_iter().enumerate() {
                let x = half * i as f32;
                if self.press == Some(p) {
                    batch.rect(Rect::new(x, by, half, BOTTOM_DP * d), Rgba::hex(holo::accent()).with_alpha(0.3), 0.0);
                }
                widgets::action_icon(batch, icon, x + half / 2.0 - 11.0 * d, by + 12.0 * d, 22.0 * d, white);
                let lem = 12.0 * d;
                let lw = r.measure_spaced(label, lem, 0.6 * d, Weight::Medium);
                r.text_spaced(gl, batch, label, x + (half - lw) / 2.0, by + 50.0 * d, lem, 0.6 * d, half, white, Weight::Medium);
            }
        }

        // Overflow menu
        if self.menu {
            let w = 210.0 * d;
            let pressed = match self.press {
                Some(Press::MenuSelect) => Some(0),
                Some(Press::MenuChangePwd) => Some(1),
                Some(Press::MenuLock) => Some(2),
                _ => None,
            };
            self.menu_rows = widgets::popup(
                gl,
                r,
                batch,
                f.w - 4.0 * d - w,
                f.ins.top + 52.0 * d,
                w,
                &[MenuRow::Plain("Select all"), MenuRow::Plain("Change password"), MenuRow::Plain("Lock vault")],
                pressed,
                d,
            );
        }

        self.scroller.animating(now)
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_viewer(
        &mut self,
        gl: &Context,
        r: &mut Renderer,
        batch: &mut Batch,
        pd: &PhotoDraw,
        f: Frame,
        screen: (i32, i32),
        _now: Instant,
    ) -> bool {
        let d = self.d;
        PhotoDraw::clear(gl, screen);

        let Some(idx) = self.viewer.as_ref().map(|v| v.index) else { return false };
        let Some(item) = self.items.get(idx).cloned() else {
            self.viewer = None;
            return false;
        };

        let mut anim = false;

        match item.kind {
            MediaKind::Image => {
                let v = self.viewer.as_mut().unwrap();
                if v.photo_id.as_deref() != Some(item.entry.id.as_str()) {
                    v.stop_video(&self.app, Some(gl));
                    if let Some(old) = v.photo_tex.take() {
                        old.free(gl);
                    }
                    v.photo_id = Some(item.entry.id.clone());
                    v.photo_loading = true;
                    v.photo_failed = false;
                    let _ = self.tx.send(WorkReq::DecodePhoto {
                        id: item.entry.id.clone(),
                        max_w: (screen.0.max(1080)).min(2400),
                        max_h: (screen.1.max(1080)).min(2400),
                        app: self.app.clone(),
                    });
                }
                if let Some(tex) = v.photo_tex.as_ref() {
                    let (sw, sh) = (screen.0 as f32, screen.1 as f32);
                    let scale = (sw / tex.w as f32).min(sh / tex.h as f32);
                    let dw = tex.w as f32 * scale;
                    let dh = tex.h as f32 * scale;
                    let dx = (sw - dw) / 2.0 + v.swipe_dx;
                    let dy = (sh - dh) / 2.0;
                    pd.draw(gl, tex, (dx, dy, dw, dh), (0.0, 0.0, 1.0, 1.0), screen);
                } else {
                    let msg = if v.photo_failed { "Couldn't decode image" } else { "Decrypting..." };
                    let em = 15.0 * d;
                    let mw = r.measure(msg, em, f.w, Weight::Regular);
                    r.text(gl, batch, msg, (f.w - mw) / 2.0, f.h / 2.0, em, f.w, Rgba::hex(TEXT_QUIET), Weight::Regular);
                    if v.photo_loading {
                        anim = true;
                    }
                }
            }
            MediaKind::Video => {
                let v = self.viewer.as_mut().unwrap();
                if v.video_id.as_deref() != Some(item.entry.id.as_str()) {
                    if let Some(old) = v.photo_tex.take() {
                        old.free(gl);
                    }
                    v.stop_video(&self.app, Some(gl));
                    v.video_id = Some(item.entry.id.clone());
                    v.video_error = false;
                    v.video_prepared = false;
                    let _ = self.tx.send(WorkReq::OpenVideoStream { id: item.entry.id.clone() });
                }
                if let Some(tm) = video::update(&self.app) {
                    v.video_tm = tm;
                }
                if let (Some(vd), Some(tex)) = (v.video_draw.as_ref(), v.video_tex)
                    && v.video_prepared
                {
                    let (vw, vh) = (v.video_dims.0.max(1) as f32, v.video_dims.1.max(1) as f32);
                    let (sw, sh) = (screen.0 as f32, screen.1 as f32);
                    let scale = (sw / vw).min(sh / vh);
                    let dw = vw * scale;
                    let dh = vh * scale;
                    let dx = (sw - dw) / 2.0 + v.swipe_dx;
                    let dy = (sh - dh) / 2.0;
                    vd.draw(gl, tex, (dx, dy, dw, dh), &v.video_tm, screen);
                    if v.video_playing {
                        anim = true;
                    }
                } else {
                    let msg = if v.video_error { "Couldn't play encrypted video" } else { "Streaming encrypted video..." };
                    let em = 15.0 * d;
                    let mw = r.measure(msg, em, f.w, Weight::Regular);
                    r.text(gl, batch, msg, (f.w - mw) / 2.0, f.h / 2.0, em, f.w, Rgba::hex(TEXT_QUIET), Weight::Regular);
                    if !v.video_error {
                        anim = true;
                    }
                }
            }
        }

        // Translucent Holo bars over the picture/video
        let v = self.viewer.as_ref().unwrap();
        if v.bars {
            let white = Rgba::hex(WHITE);
            let bar_h = BAR_DP * d;
            batch.rect(Rect::new(0.0, 0.0, f.w, f.ins.top + bar_h), Rgba::hex(BLACK).with_alpha(0.68), 0.0);
            let cy = f.ins.top + bar_h / 2.0;
            if self.press == Some(Press::ViewerBack) {
                batch.rect(Rect::new(0.0, f.ins.top, 56.0 * d, bar_h), Rgba::hex(holo::accent()).with_alpha(0.3), 0.0);
            }
            holo::stroke(batch, (16.0 * d, cy), (24.0 * d, cy - 8.0 * d), 2.2 * d, white);
            holo::stroke(batch, (16.0 * d, cy), (24.0 * d, cy + 8.0 * d), 2.2 * d, white);

            let counter = format!("{} / {}", v.index + 1, self.items.len());
            r.text(gl, batch, &item.entry.name, 52.0 * d, cy - 2.0 * d, 16.0 * d, f.w - 140.0 * d, white, Weight::Medium);
            r.text(gl, batch, &counter, 52.0 * d, cy + 16.0 * d, 12.0 * d, f.w - 140.0 * d, Rgba::hex(TEXT_QUIET), Weight::Regular);

            let lock_rc = Rect::new(f.w - 76.0 * d, f.ins.top + 10.0 * d, 64.0 * d, 36.0 * d);
            batch.rect(lock_rc, Rgba::hex(holo::accent()).with_alpha(if self.press == Some(Press::ViewerLock) { 0.45 } else { 0.2 }), 2.0 * d);
            batch.outline(lock_rc, Rgba::hex(holo::accent()), 2.0 * d, 1.0 * d);
            let lem = 12.0 * d;
            let lw = r.measure_spaced("LOCK", lem, 0.6 * d, Weight::Bold);
            r.text_spaced(gl, batch, "LOCK", lock_rc.x + (lock_rc.w - lw) / 2.0, widgets::baseline(r, lock_rc.y + lock_rc.h / 2.0, lem, d), lem, 0.6 * d, lock_rc.w, Rgba::hex(holo::accent()), Weight::Bold);

            // Video seek/play controls
            let bottom_bar_y = f.h - f.ins.bottom - BOTTOM_DP * d;
            if item.kind == MediaKind::Video && v.video_prepared {
                // Center play/pause circle
                let pr = 32.0 * d;
                let (pcx, pcy) = (f.w / 2.0, f.h / 2.0);
                batch.circle(pcx, pcy, pr, Rgba::hex(BLACK).with_alpha(0.55));
                batch.outline(Rect::new(pcx - pr, pcy - pr, pr * 2.0, pr * 2.0), white.with_alpha(0.75), pr, 1.6 * d);
                if v.video_playing {
                    batch.rect(Rect::new(pcx - 9.0 * d, pcy - 12.0 * d, 6.0 * d, 24.0 * d), white, 0.0);
                    batch.rect(Rect::new(pcx + 3.0 * d, pcy - 12.0 * d, 6.0 * d, 24.0 * d), white, 0.0);
                } else {
                    widgets::play_triangle(batch, pcx - 7.0 * d, pcy, 22.0 * d, white);
                }

                // Seek bar right above bottom bar
                let sy = bottom_bar_y - SEEK_DP * d;
                batch.rect(Rect::new(0.0, sy, f.w, SEEK_DP * d), Rgba::hex(BLACK).with_alpha(0.68), 0.0);
                let (pos, dur) = video::position(&self.app);
                let pos_s = format::duration(pos);
                let dur_s = format::duration(dur);
                let scy = sy + SEEK_DP * d / 2.0;
                r.text(gl, batch, &pos_s, 14.0 * d, widgets::baseline(r, scy, 12.0 * d, d), 12.0 * d, 60.0 * d, white, Weight::Regular);
                let track_l = 64.0 * d;
                let track_r = f.w - 108.0 * d;
                let track_w = (track_r - track_l).max(20.0);
                let frac = if dur > 0 { (pos as f32 / dur as f32).clamp(0.0, 1.0) } else { 0.0 };
                batch.rect(Rect::new(track_l, scy - 2.0 * d, track_w, 4.0 * d), Rgba::hex(0x444444), 0.0);
                batch.rect(Rect::new(track_l, scy - 2.0 * d, track_w * frac, 4.0 * d), Rgba::hex(holo::accent()), 0.0);
                batch.circle(track_l + track_w * frac, scy, 7.0 * d, Rgba::hex(holo::accent()));
                r.text(gl, batch, &dur_s, track_r + 10.0 * d, widgets::baseline(r, scy, 12.0 * d, d), 12.0 * d, 50.0 * d, Rgba::hex(TEXT_QUIET), Weight::Regular);
                let mute_lbl = if v.video_muted { "MUTE" } else { "SND" };
                r.text(gl, batch, mute_lbl, f.w - 44.0 * d, widgets::baseline(r, scy, 11.0 * d, d), 11.0 * d, 40.0 * d, Rgba::hex(holo::accent()), Weight::Bold);
            }

            // Bottom EDIT | RESTORE | DELETE bar
            batch.rect(Rect::new(0.0, bottom_bar_y, f.w, f.h - bottom_bar_y), Rgba::hex(BLACK).with_alpha(0.72), 0.0);
            batch.rect(Rect::new(0.0, bottom_bar_y, f.w, 1.0 * d), Rgba::hex(DIVIDER), 0.0);
            let third = f.w / 3.0;
            for (i, (p, label, icon)) in [
                (Press::ViewerEdit, "EDIT", "EDIT"),
                (Press::ViewerRestore, "RESTORE", "RESTORE"),
                (Press::ViewerDelete, "DELETE", "DELETE"),
            ]
            .into_iter()
            .enumerate()
            {
                let x = third * i as f32;
                if self.press == Some(p) {
                    batch.rect(Rect::new(x, bottom_bar_y, third, BOTTOM_DP * d), Rgba::hex(holo::accent()).with_alpha(0.3), 0.0);
                }
                if icon == "EDIT" {
                    draw_edit_icon(batch, x + third / 2.0 - 11.0 * d, bottom_bar_y + 12.0 * d, 22.0 * d, white);
                } else {
                    widgets::action_icon(batch, icon, x + third / 2.0 - 11.0 * d, bottom_bar_y + 12.0 * d, 22.0 * d, white);
                }
                let lem = 12.0 * d;
                let lw = r.measure_spaced(label, lem, 0.6 * d, Weight::Medium);
                r.text_spaced(gl, batch, label, x + (third - lw) / 2.0, bottom_bar_y + 50.0 * d, lem, 0.6 * d, third, white, Weight::Medium);
            }
        }

        anim
    }

    fn draw_dialog(&mut self, gl: &Context, r: &mut Renderer, batch: &mut Batch, f: Frame) {
        let d = self.d;
        let Some(dlg) = self.dialog.clone() else { return };
        let white = Rgba::hex(WHITE);
        let accent = Rgba::hex(holo::accent());

        // Scrim
        batch.rect(Rect::new(0.0, 0.0, f.w, f.h), Rgba::hex(BLACK).with_alpha(0.72), 0.0);

        let dw = (f.w - 40.0 * d).min(380.0 * d);
        let dx = (f.w - dw) / 2.0;

        let mut rects = DialogRects::default();

        match dlg {
            Dialog::Busy(msg) => {
                let dh = 92.0 * d;
                let dy = (f.h - dh) / 2.0;
                let rc = Rect::new(dx, dy, dw, dh);
                batch.rect(rc, Rgba::hex(DIALOG_BG), 2.0 * d);
                batch.outline(rc, Rgba::hex(DIALOG_BORDER), 2.0 * d, 1.0 * d);
                batch.rect(Rect::new(dx, dy, dw, 2.0 * d), accent, 0.0);
                let em = 16.0 * d;
                let mw = r.measure(&msg, em, dw - 32.0 * d, Weight::Regular);
                r.text(gl, batch, &msg, dx + (dw - mw) / 2.0, widgets::baseline(r, dy + dh / 2.0, em, d), em, dw - 32.0 * d, white, Weight::Regular);
                rects.box_rc = rc;
            }
            Dialog::NeedAllFiles => {
                let dh = 224.0 * d;
                let dy = (f.h - dh) / 2.0;
                let rc = Rect::new(dx, dy, dw, dh);
                batch.rect(rc, Rgba::hex(DIALOG_BG), 2.0 * d);
                batch.outline(rc, Rgba::hex(DIALOG_BORDER), 2.0 * d, 1.0 * d);
                r.text_spaced(gl, batch, "ALLOW ALL FILES ACCESS", dx + 20.0 * d, dy + 34.0 * d, 14.0 * d, 0.6 * d, dw - 40.0 * d, accent, Weight::Bold);
                batch.rect(Rect::new(dx, dy + 48.0 * d, dw, 2.0 * d), accent, 0.0);
                let lines = widgets::wrap(
                    r,
                    "Private Vault stores encrypted media in /storage/emulated/0/.HoloVault so it stays shared across Holo Files, Gallery, and Video.",
                    14.0 * d,
                    dw - 40.0 * d,
                );
                for (i, line) in lines.iter().enumerate() {
                    r.text(gl, batch, line, dx + 20.0 * d, dy + 78.0 * d + i as f32 * 22.0 * d, 14.0 * d, dw - 40.0 * d, white, Weight::Regular);
                }
                let by = dy + dh - 52.0 * d;
                batch.rect(Rect::new(dx, by, dw, 1.0 * d), Rgba::hex(DIALOG_BORDER), 0.0);
                let half = dw / 2.0;
                batch.rect(Rect::new(dx + half, by, 1.0 * d, 52.0 * d), Rgba::hex(DIALOG_BORDER), 0.0);
                rects.cancel_rc = Rect::new(dx, by, half, 52.0 * d);
                rects.ok_rc = Rect::new(dx + half, by, half, 52.0 * d);
                draw_dlg_btn(gl, r, batch, rects.cancel_rc, "CANCEL", self.press == Some(Press::DialogCancel), false, d);
                draw_dlg_btn(gl, r, batch, rects.ok_rc, "OPEN SETTINGS", self.press == Some(Press::DialogOk), true, d);
                rects.box_rc = rc;
            }
            Dialog::ConfirmDelete { ids, .. } => {
                let dh = 188.0 * d;
                let dy = (f.h - dh) / 2.0;
                let rc = Rect::new(dx, dy, dw, dh);
                batch.rect(rc, Rgba::hex(DIALOG_BG), 2.0 * d);
                batch.outline(rc, Rgba::hex(DIALOG_BORDER), 2.0 * d, 1.0 * d);
                r.text_spaced(gl, batch, "DELETE FOREVER", dx + 20.0 * d, dy + 34.0 * d, 14.0 * d, 0.6 * d, dw - 40.0 * d, Rgba::hex(ERROR_CORAL), Weight::Bold);
                batch.rect(Rect::new(dx, dy + 48.0 * d, dw, 2.0 * d), Rgba::hex(ERROR_CORAL), 0.0);
                let body = if ids.len() == 1 {
                    "Permanently delete this encrypted item? This cannot be undone.".to_string()
                } else {
                    format!("Permanently delete {} encrypted items? This cannot be undone.", ids.len())
                };
                for (i, line) in widgets::wrap(r, &body, 14.0 * d, dw - 40.0 * d).iter().enumerate() {
                    r.text(gl, batch, line, dx + 20.0 * d, dy + 78.0 * d + i as f32 * 22.0 * d, 14.0 * d, dw - 40.0 * d, white, Weight::Regular);
                }
                let by = dy + dh - 52.0 * d;
                batch.rect(Rect::new(dx, by, dw, 1.0 * d), Rgba::hex(DIALOG_BORDER), 0.0);
                let half = dw / 2.0;
                batch.rect(Rect::new(dx + half, by, 1.0 * d, 52.0 * d), Rgba::hex(DIALOG_BORDER), 0.0);
                rects.cancel_rc = Rect::new(dx, by, half, 52.0 * d);
                rects.ok_rc = Rect::new(dx + half, by, half, 52.0 * d);
                draw_dlg_btn(gl, r, batch, rects.cancel_rc, "CANCEL", self.press == Some(Press::DialogCancel), false, d);
                draw_dlg_btn(gl, r, batch, rects.ok_rc, "DELETE", self.press == Some(Press::DialogOk), true, d);
                rects.box_rc = rc;
            }
            Dialog::Setup { pwd, confirm, focus, reveal, error } => {
                let err_h = if error.is_some() { 26.0 * d } else { 0.0 };
                let dh = 266.0 * d + err_h;
                // Anchor near top so soft keyboard NEVER covers the dialog or inline error!
                let dy = f.ins.top + 36.0 * d;
                let rc = Rect::new(dx, dy, dw, dh);
                batch.rect(rc, Rgba::hex(DIALOG_BG), 2.0 * d);
                batch.outline(rc, Rgba::hex(DIALOG_BORDER), 2.0 * d, 1.0 * d);
                r.text_spaced(gl, batch, "CREATE PRIVATE VAULT", dx + 20.0 * d, dy + 34.0 * d, 14.0 * d, 0.6 * d, dw - 80.0 * d, accent, Weight::Bold);
                rects.eye_rc = Rect::new(dx + dw - 62.0 * d, dy + 8.0 * d, 52.0 * d, 36.0 * d);
                draw_eye_btn(gl, r, batch, rects.eye_rc, reveal, d);
                batch.rect(Rect::new(dx, dy + 48.0 * d, dw, 2.0 * d), accent, 0.0);
                r.text(gl, batch, "Shared encrypted vault across Holo Files, Gallery & Video", dx + 20.0 * d, dy + 72.0 * d, 12.0 * d, dw - 40.0 * d, Rgba::hex(TEXT_QUIET), Weight::Regular);

                let f0 = Rect::new(dx + 20.0 * d, dy + 88.0 * d, dw - 40.0 * d, 44.0 * d);
                let f1 = Rect::new(dx + 20.0 * d, dy + 144.0 * d, dw - 40.0 * d, 44.0 * d);
                draw_pwd_field(gl, r, batch, f0, "Vault password (min 4 chars)", &pwd, focus == 0, reveal, d);
                draw_pwd_field(gl, r, batch, f1, "Confirm password", &confirm, focus == 1, reveal, d);
                rects.fields[0] = f0;
                rects.fields[1] = f1;
                rects.field_count = 2;

                if let Some(err) = error.as_ref() {
                    r.text(gl, batch, err, dx + 20.0 * d, dy + 208.0 * d, 13.0 * d, dw - 40.0 * d, Rgba::hex(ERROR_CORAL), Weight::Medium);
                }

                let by = dy + dh - 52.0 * d;
                batch.rect(Rect::new(dx, by, dw, 1.0 * d), Rgba::hex(DIALOG_BORDER), 0.0);
                let half = dw / 2.0;
                batch.rect(Rect::new(dx + half, by, 1.0 * d, 52.0 * d), Rgba::hex(DIALOG_BORDER), 0.0);
                rects.cancel_rc = Rect::new(dx, by, half, 52.0 * d);
                rects.ok_rc = Rect::new(dx + half, by, half, 52.0 * d);
                draw_dlg_btn(gl, r, batch, rects.cancel_rc, "CANCEL", self.press == Some(Press::DialogCancel), false, d);
                draw_dlg_btn(gl, r, batch, rects.ok_rc, "CREATE", self.press == Some(Press::DialogOk), true, d);
                rects.box_rc = rc;
            }
            Dialog::Unlock { pwd, reveal, has_bio, error } => {
                let err_h = if error.is_some() { 26.0 * d } else { 0.0 };
                let bio_h = if has_bio { 52.0 * d } else { 0.0 };
                let dh = 204.0 * d + err_h + bio_h;
                let dy = f.ins.top + 48.0 * d;
                let rc = Rect::new(dx, dy, dw, dh);
                batch.rect(rc, Rgba::hex(DIALOG_BG), 2.0 * d);
                batch.outline(rc, Rgba::hex(DIALOG_BORDER), 2.0 * d, 1.0 * d);
                r.text_spaced(gl, batch, "UNLOCK PRIVATE VAULT", dx + 20.0 * d, dy + 34.0 * d, 14.0 * d, 0.6 * d, dw - 80.0 * d, accent, Weight::Bold);
                rects.eye_rc = Rect::new(dx + dw - 62.0 * d, dy + 8.0 * d, 52.0 * d, 36.0 * d);
                draw_eye_btn(gl, r, batch, rects.eye_rc, reveal, d);
                batch.rect(Rect::new(dx, dy + 48.0 * d, dw, 2.0 * d), accent, 0.0);
                r.text(gl, batch, "Enter your shared vault password", dx + 20.0 * d, dy + 72.0 * d, 12.0 * d, dw - 40.0 * d, Rgba::hex(TEXT_QUIET), Weight::Regular);

                let f0 = Rect::new(dx + 20.0 * d, dy + 88.0 * d, dw - 40.0 * d, 44.0 * d);
                draw_pwd_field(gl, r, batch, f0, "Vault password", &pwd, true, reveal, d);
                rects.fields[0] = f0;
                rects.field_count = 1;

                let mut cy = dy + 148.0 * d;
                if let Some(err) = error.as_ref() {
                    r.text(gl, batch, err, dx + 20.0 * d, cy + 4.0 * d, 13.0 * d, dw - 40.0 * d, Rgba::hex(ERROR_CORAL), Weight::Medium);
                    cy += err_h;
                }
                if has_bio {
                    let brc = Rect::new(dx + 20.0 * d, cy, dw - 40.0 * d, 40.0 * d);
                    batch.rect(brc, accent.with_alpha(if self.press == Some(Press::DialogBio) { 0.35 } else { 0.14 }), 2.0 * d);
                    batch.outline(brc, accent, 2.0 * d, 1.0 * d);
                    let lbl = "UNLOCK WITH FINGERPRINT";
                    let lem = 13.0 * d;
                    let lw = r.measure_spaced(lbl, lem, 0.6 * d, Weight::Bold);
                    r.text_spaced(gl, batch, lbl, brc.x + (brc.w - lw) / 2.0, widgets::baseline(r, brc.y + brc.h / 2.0, lem, d), lem, 0.6 * d, brc.w, accent, Weight::Bold);
                    rects.bio_rc = brc;
                }

                let by = dy + dh - 52.0 * d;
                batch.rect(Rect::new(dx, by, dw, 1.0 * d), Rgba::hex(DIALOG_BORDER), 0.0);
                let half = dw / 2.0;
                batch.rect(Rect::new(dx + half, by, 1.0 * d, 52.0 * d), Rgba::hex(DIALOG_BORDER), 0.0);
                rects.cancel_rc = Rect::new(dx, by, half, 52.0 * d);
                rects.ok_rc = Rect::new(dx + half, by, half, 52.0 * d);
                draw_dlg_btn(gl, r, batch, rects.cancel_rc, "CANCEL", self.press == Some(Press::DialogCancel), false, d);
                draw_dlg_btn(gl, r, batch, rects.ok_rc, "UNLOCK", self.press == Some(Press::DialogOk), true, d);
                rects.box_rc = rc;
            }
            Dialog::ChangePwd { old_pwd, new_pwd, confirm, focus, reveal, error } => {
                let err_h = if error.is_some() { 26.0 * d } else { 0.0 };
                let dh = 304.0 * d + err_h;
                let dy = f.ins.top + 28.0 * d;
                let rc = Rect::new(dx, dy, dw, dh);
                batch.rect(rc, Rgba::hex(DIALOG_BG), 2.0 * d);
                batch.outline(rc, Rgba::hex(DIALOG_BORDER), 2.0 * d, 1.0 * d);
                r.text_spaced(gl, batch, "CHANGE VAULT PASSWORD", dx + 20.0 * d, dy + 34.0 * d, 14.0 * d, 0.6 * d, dw - 80.0 * d, accent, Weight::Bold);
                rects.eye_rc = Rect::new(dx + dw - 62.0 * d, dy + 8.0 * d, 52.0 * d, 36.0 * d);
                draw_eye_btn(gl, r, batch, rects.eye_rc, reveal, d);
                batch.rect(Rect::new(dx, dy + 48.0 * d, dw, 2.0 * d), accent, 0.0);

                let f0 = Rect::new(dx + 20.0 * d, dy + 68.0 * d, dw - 40.0 * d, 44.0 * d);
                let f1 = Rect::new(dx + 20.0 * d, dy + 124.0 * d, dw - 40.0 * d, 44.0 * d);
                let f2 = Rect::new(dx + 20.0 * d, dy + 180.0 * d, dw - 40.0 * d, 44.0 * d);
                draw_pwd_field(gl, r, batch, f0, "Current password", &old_pwd, focus == 0, reveal, d);
                draw_pwd_field(gl, r, batch, f1, "New password (min 4 chars)", &new_pwd, focus == 1, reveal, d);
                draw_pwd_field(gl, r, batch, f2, "Confirm new password", &confirm, focus == 2, reveal, d);
                rects.fields = [f0, f1, f2];
                rects.field_count = 3;

                if let Some(err) = error.as_ref() {
                    r.text(gl, batch, err, dx + 20.0 * d, dy + 244.0 * d, 13.0 * d, dw - 40.0 * d, Rgba::hex(ERROR_CORAL), Weight::Medium);
                }

                let by = dy + dh - 52.0 * d;
                batch.rect(Rect::new(dx, by, dw, 1.0 * d), Rgba::hex(DIALOG_BORDER), 0.0);
                let half = dw / 2.0;
                batch.rect(Rect::new(dx + half, by, 1.0 * d, 52.0 * d), Rgba::hex(DIALOG_BORDER), 0.0);
                rects.cancel_rc = Rect::new(dx, by, half, 52.0 * d);
                rects.ok_rc = Rect::new(dx + half, by, half, 52.0 * d);
                draw_dlg_btn(gl, r, batch, rects.cancel_rc, "CANCEL", self.press == Some(Press::DialogCancel), false, d);
                draw_dlg_btn(gl, r, batch, rects.ok_rc, "UPDATE", self.press == Some(Press::DialogOk), true, d);
                rects.box_rc = rc;
            }
        }

        self.dlg_rects = rects;
    }

    // --- Touch handling ---

    pub fn touch(&mut self, t: Touch) -> Action {
        let Some(f) = self.last else { return Action::None };
        if self.dialog.is_some() {
            return self.touch_dialog(t);
        }
        if self.viewer.is_some() {
            return self.touch_viewer(t, f);
        }
        self.touch_grid(t, f)
    }

    fn hit_dialog(&self, x: f32, y: f32) -> Option<Press> {
        let r = self.dlg_rects;
        if r.cancel_rc.contains(x, y) {
            return Some(Press::DialogCancel);
        }
        if r.ok_rc.contains(x, y) {
            return Some(Press::DialogOk);
        }
        if r.bio_rc.w > 0.0 && r.bio_rc.contains(x, y) {
            return Some(Press::DialogBio);
        }
        if r.eye_rc.w > 0.0 && r.eye_rc.contains(x, y) {
            return Some(Press::DialogEye);
        }
        for i in 0..r.field_count {
            if r.fields[i].contains(x, y) {
                return Some(Press::DialogField(i));
            }
        }
        None
    }

    fn touch_dialog(&mut self, t: Touch) -> Action {
        if matches!(self.dialog, Some(Dialog::Busy(_))) {
            return Action::None;
        }
        match t.kind {
            TouchKind::Down => {
                self.press = self.hit_dialog(t.x, t.y);
            }
            TouchKind::Move => {
                if self.press.is_some() && self.hit_dialog(t.x, t.y) != self.press {
                    self.press = None;
                }
            }
            TouchKind::Up => {
                let Some(p) = self.press.take() else { return Action::None };
                match p {
                    Press::DialogCancel => {
                        keyboard::show(&self.app, false);
                        self.dialog = None;
                        if !self.unlocked {
                            return Action::Close;
                        }
                    }
                    Press::DialogOk => {
                        self.submit_dialog();
                    }
                    Press::DialogBio => {
                        keyboard::show(&self.app, false);
                        unlock_vault_biometric(&self.app);
                    }
                    Press::DialogEye => match self.dialog.as_mut() {
                        Some(Dialog::Setup { reveal, .. })
                        | Some(Dialog::Unlock { reveal, .. })
                        | Some(Dialog::ChangePwd { reveal, .. }) => *reveal = !*reveal,
                        _ => {}
                    },
                    Press::DialogField(idx) => {
                        let cur = match self.dialog.as_mut() {
                            Some(Dialog::Setup { pwd, confirm, focus, .. }) => {
                                *focus = idx;
                                Some(if idx == 0 { pwd.clone() } else { confirm.clone() })
                            }
                            Some(Dialog::Unlock { pwd, .. }) => Some(pwd.clone()),
                            Some(Dialog::ChangePwd { old_pwd, new_pwd, confirm, focus, .. }) => {
                                *focus = idx;
                                Some(match idx {
                                    0 => old_pwd.clone(),
                                    1 => new_pwd.clone(),
                                    _ => confirm.clone(),
                                })
                            }
                            _ => None,
                        };
                        if let Some(val) = cur {
                            keyboard::set_text(&self.app, &val);
                            keyboard::show(&self.app, true);
                        }
                    }
                    _ => {}
                }
            }
            TouchKind::Cancel | TouchKind::SecondDown | TouchKind::SecondUp => {
                self.press = None;
            }
        }
        Action::None
    }

    fn hit_grid_chrome(&self, x: f32, y: f32, f: Frame) -> Option<Press> {
        let d = self.d;
        if self.menu {
            let w = 210.0 * d;
            if x >= f.w - 4.0 * d - w {
                for (i, &(ry, rh)) in self.menu_rows.iter().enumerate() {
                    if y >= ry && y < ry + rh {
                        return Some(match i {
                            0 => Press::MenuSelect,
                            1 => Press::MenuChangePwd,
                            _ => Press::MenuLock,
                        });
                    }
                }
            }
            return None;
        }
        if y >= f.ins.top && y < f.ins.top + BAR_DP * d {
            if x < 160.0 * d {
                return Some(Press::Back);
            }
            if self.unlocked {
                if x >= f.w - 48.0 * d {
                    return Some(Press::More);
                }
                if x >= f.w - 122.0 * d {
                    return Some(Press::LockBtn);
                }
            }
            return None;
        }
        if !self.selected.is_empty() && y >= self.bottom(&f) && y < f.h - f.ins.bottom {
            return Some(if x < f.w / 2.0 { Press::Restore } else { Press::Delete });
        }
        None
    }

    fn touch_grid(&mut self, t: Touch, f: Frame) -> Action {
        let top = self.top(&f);
        match t.kind {
            TouchKind::Down => {
                self.press = self.hit_grid_chrome(t.x, t.y, f);
                if self.press.is_none() && self.menu {
                    self.menu = false;
                    return Action::None;
                }
                if self.press.is_none() && t.y >= top {
                    self.scroller.touch_down(t.x, t.y, t.t);
                }
            }
            TouchKind::Move => {
                if self.press.is_some() {
                    if self.hit_grid_chrome(t.x, t.y, f) != self.press {
                        self.press = None;
                    }
                } else {
                    self.scroller.touch_move(t.x, t.y, t.t);
                }
            }
            TouchKind::Up => {
                if let Some(p) = self.press.take() {
                    return match p {
                        Press::Back => {
                            if !self.selected.is_empty() {
                                self.selected.clear();
                                Action::None
                            } else {
                                Action::Close
                            }
                        }
                        Press::LockBtn | Press::MenuLock => {
                            self.menu = false;
                            Action::Close
                        }
                        Press::More => {
                            self.menu = !self.menu;
                            Action::None
                        }
                        Press::MenuSelect => {
                            self.menu = false;
                            for it in &self.items {
                                self.selected.insert(it.entry.id.clone());
                            }
                            Action::None
                        }
                        Press::MenuChangePwd => {
                            self.menu = false;
                            self.dialog = Some(Dialog::ChangePwd {
                                old_pwd: String::new(),
                                new_pwd: String::new(),
                                confirm: String::new(),
                                focus: 0,
                                reveal: false,
                                error: None,
                            });
                            keyboard::clear(&self.app);
                            keyboard::show(&self.app, true);
                            Action::None
                        }
                        Press::Restore => {
                            let ids: Vec<String> = self.selected.iter().cloned().collect();
                            if !ids.is_empty() {
                                self.dialog = Some(Dialog::Busy(format!("Restoring {}...", ids.len())));
                                let _ = self.tx.send(WorkReq::Restore { ids, app: self.app.clone() });
                            }
                            Action::None
                        }
                        Press::Delete => {
                            let ids: Vec<String> = self.selected.iter().cloned().collect();
                            if !ids.is_empty() {
                                self.dialog = Some(Dialog::ConfirmDelete { ids });
                            }
                            Action::None
                        }
                        _ => Action::None,
                    };
                }
                if let ListGesture::Tap { x, y } = self.scroller.touch_up(t.x, t.y, t.t)
                    && y >= top
                    && self.unlocked
                    && let Some(i) = self.tile_at(x, y, f, t.t)
                    && let Some(item) = self.items.get(i)
                {
                    let id = item.entry.id.clone();
                    if !self.selected.is_empty() {
                        if !self.selected.remove(&id) {
                            self.selected.insert(id);
                        }
                    } else {
                        self.viewer = Some(VaultViewer::new(i));
                    }
                }
            }
            TouchKind::Cancel | TouchKind::SecondDown | TouchKind::SecondUp => {
                self.press = None;
                self.scroller.touch_cancel(t.t);
            }
        }
        Action::None
    }

    fn tile_at(&self, x: f32, y: f32, f: Frame, now: Instant) -> Option<usize> {
        let d = self.d;
        let tile = self.tile(&f);
        let step = tile + GAP_DP * d;
        let cy = y - self.top(&f) + self.scroller.offset(now) - self.grid_top();
        let cx = x - f.ins.left;
        if cy < 0.0 || cx < 0.0 || cy % step >= tile || cx % step >= tile {
            return None;
        }
        let col = (cx / step) as usize;
        if col >= COLS {
            return None;
        }
        let idx = (cy / step) as usize * COLS + col;
        (idx < self.items.len()).then_some(idx)
    }

    fn hit_viewer_chrome(&self, x: f32, y: f32, f: Frame) -> Option<Press> {
        let v = self.viewer.as_ref()?;
        if !v.bars {
            return None;
        }
        let d = self.d;
        let bar_h = BAR_DP * d;
        if y >= f.ins.top && y < f.ins.top + bar_h {
            if x < 56.0 * d {
                return Some(Press::ViewerBack);
            }
            if x >= f.w - 84.0 * d {
                return Some(Press::ViewerLock);
            }
            return None;
        }
        let bottom_bar_y = f.h - f.ins.bottom - BOTTOM_DP * d;
        if y >= bottom_bar_y && y < f.h - f.ins.bottom {
            let third = f.w / 3.0;
            return Some(if x < third {
                Press::ViewerEdit
            } else if x < third * 2.0 {
                Press::ViewerRestore
            } else {
                Press::ViewerDelete
            });
        }
        let is_video = self.items.get(v.index).is_some_and(|it| it.kind == MediaKind::Video);
        if is_video && v.video_prepared {
            let sy = bottom_bar_y - SEEK_DP * d;
            if y >= sy && y < bottom_bar_y && x >= f.w - 54.0 * d {
                return Some(Press::ViewerMute);
            }
            let (dx, dy) = (x - f.w / 2.0, y - f.h / 2.0);
            if dx * dx + dy * dy <= (44.0 * d) * (44.0 * d) {
                return Some(Press::ViewerPlay);
            }
        }
        None
    }

    fn touch_viewer(&mut self, t: Touch, f: Frame) -> Action {
        let d = self.d;
        let bottom_bar_y = f.h - f.ins.bottom - BOTTOM_DP * d;
        let sy = bottom_bar_y - SEEK_DP * d;

        match t.kind {
            TouchKind::Down => {
                self.press = self.hit_viewer_chrome(t.x, t.y, f);
                if self.press.is_none() {
                    let v = self.viewer.as_mut().unwrap();
                    let is_video = self.items.get(v.index).is_some_and(|it| it.kind == MediaKind::Video);
                    if v.bars && is_video && v.video_prepared && t.y >= sy && t.y < bottom_bar_y && t.x >= 56.0 * d && t.x < f.w - 54.0 * d {
                        v.seeking = true;
                        let (_, dur) = video::position(&self.app);
                        if dur > 0 {
                            let frac = ((t.x - 64.0 * d) / (f.w - 172.0 * d).max(20.0)).clamp(0.0, 1.0);
                            video::seek(&self.app, (frac * dur as f32) as u64);
                        }
                    } else {
                        v.swipe_down = Some((t.x, t.y, t.t));
                        v.swipe_dx = 0.0;
                        v.swiping = false;
                    }
                }
            }
            TouchKind::Move => {
                if self.press.is_some() {
                    if self.hit_viewer_chrome(t.x, t.y, f) != self.press {
                        self.press = None;
                    }
                } else if let Some(v) = self.viewer.as_mut() {
                    if v.seeking {
                        let (_, dur) = video::position(&self.app);
                        if dur > 0 {
                            let frac = ((t.x - 64.0 * d) / (f.w - 172.0 * d).max(20.0)).clamp(0.0, 1.0);
                            video::seek(&self.app, (frac * dur as f32) as u64);
                        }
                    } else if let Some((x0, _, _)) = v.swipe_down {
                        let dx = t.x - x0;
                        if dx.abs() > 12.0 * d {
                            v.swiping = true;
                        }
                        if v.swiping {
                            v.swipe_dx = dx;
                        }
                    }
                }
            }
            TouchKind::Up => {
                if let Some(p) = self.press.take() {
                    return match p {
                        Press::ViewerBack => {
                            if let Some(mut v) = self.viewer.take() {
                                v.stop_video(&self.app, None);
                                self.closed_viewers.push(v);
                            }
                            Action::None
                        }
                        Press::ViewerLock => Action::Close,
                        Press::ViewerPlay => {
                            if let Some(v) = self.viewer.as_mut()
                                && v.video_prepared
                            {
                                if v.video_playing {
                                    video::pause(&self.app);
                                    v.video_playing = false;
                                } else {
                                    video::play(&self.app);
                                    v.video_playing = true;
                                }
                            }
                            Action::None
                        }
                        Press::ViewerMute => {
                            if let Some(v) = self.viewer.as_mut() {
                                v.video_muted = !v.video_muted;
                                video::mute(&self.app, v.video_muted);
                            }
                            Action::None
                        }
                        Press::ViewerEdit => {
                            if let Some(idx) = self.viewer.as_ref().map(|v| v.index)
                                && let Some(item) = self.items.get(idx).cloned()
                            {
                                match item.kind {
                                    MediaKind::Image => {
                                        self.dialog = Some(Dialog::Busy("Preparing photo editor...".into()));
                                        let _ = self.tx.send(WorkReq::PreparePhotoEdit {
                                            id: item.entry.id,
                                            name: item.entry.name,
                                            mime: item.entry.mime,
                                            max_w: (f.w as i32).max(1080).min(2400),
                                            max_h: (f.h as i32).max(1080).min(2400),
                                            app: self.app.clone(),
                                        });
                                    }
                                    MediaKind::Video => {
                                        if let Some(v) = self.viewer.as_mut() {
                                            v.stop_video(&self.app, None);
                                        }
                                        self.dialog = Some(Dialog::Busy("Preparing video clipper...".into()));
                                        let _ = self.tx.send(WorkReq::PrepareVideoEdit {
                                            id: item.entry.id,
                                            name: item.entry.name,
                                            size: item.entry.size,
                                            app: self.app.clone(),
                                        });
                                    }
                                }
                            }
                            Action::None
                        }
                        Press::ViewerRestore => {
                            if let Some(idx) = self.viewer.as_ref().map(|v| v.index)
                                && let Some(item) = self.items.get(idx)
                            {
                                let id = item.entry.id.clone();
                                self.dialog = Some(Dialog::Busy("Restoring to Gallery...".into()));
                                let _ = self.tx.send(WorkReq::Restore { ids: vec![id], app: self.app.clone() });
                            }
                            Action::None
                        }
                        Press::ViewerDelete => {
                            if let Some(idx) = self.viewer.as_ref().map(|v| v.index)
                                && let Some(item) = self.items.get(idx)
                            {
                                self.dialog = Some(Dialog::ConfirmDelete {
                                    ids: vec![item.entry.id.clone()],
                                });
                            }
                            Action::None
                        }
                        _ => Action::None,
                    };
                }
                if let Some(v) = self.viewer.as_mut() {
                    if v.seeking {
                        v.seeking = false;
                        return Action::None;
                    }
                    let swiping = v.swiping;
                    let dx = v.swipe_dx;
                    let cur = v.index;
                    v.swipe_down = None;
                    v.swipe_dx = 0.0;
                    v.swiping = false;
                    if swiping {
                        let thresh = f.w * 0.2;
                        if dx < -thresh && cur + 1 < self.items.len() {
                            self.switch_viewer_index(cur + 1, None);
                        } else if dx > thresh && cur > 0 {
                            self.switch_viewer_index(cur - 1, None);
                        }
                    } else {
                        v.bars = !v.bars;
                    }
                }
            }
            TouchKind::Cancel | TouchKind::SecondDown | TouchKind::SecondUp => {
                self.press = None;
                if let Some(v) = self.viewer.as_mut() {
                    v.swipe_down = None;
                    v.swipe_dx = 0.0;
                    v.swiping = false;
                    v.seeking = false;
                }
            }
        }
        Action::None
    }
}

// --- Geometric Holo icons & dialog widgets ---

/// Crisp Holo pencil icon for the EDIT button.
fn draw_edit_icon(batch: &mut Batch, x: f32, y: f32, size: f32, c: Rgba) {
    let u = size / 24.0;
    let lw = 1.9 * u;
    let p = |a: f32, b: f32| (x + a * u, y + b * u);
    holo::stroke(batch, p(4.0, 20.0), p(5.5, 14.5), lw, c);
    holo::stroke(batch, p(5.5, 14.5), p(16.0, 4.0), lw, c);
    holo::stroke(batch, p(16.0, 4.0), p(20.0, 8.0), lw, c);
    holo::stroke(batch, p(20.0, 8.0), p(9.5, 18.5), lw, c);
    holo::stroke(batch, p(9.5, 18.5), p(4.0, 20.0), lw, c);
    holo::stroke(batch, p(13.5, 6.5), p(17.5, 10.5), lw, c);
}

/// Crisp Holo padlock icon on a `size x size` box (shared with `albums_screen.rs`).
pub fn draw_lock_icon(batch: &mut Batch, x: f32, y: f32, size: f32, c: Rgba) {
    let u = size / 24.0;
    let lw = 1.9 * u;
    // Shackle (arch on top)
    let shackle = Rect::new(x + 7.5 * u, y + 3.0 * u, 9.0 * u, 9.0 * u);
    batch.outline(shackle, c, 4.5 * u, lw);
    // Cover lower part of shackle circle with padlock body
    let body = Rect::new(x + 4.5 * u, y + 10.5 * u, 15.0 * u, 10.5 * u);
    batch.rect(body, Rgba::hex(BLACK), 1.5 * u);
    batch.outline(body, c, 1.5 * u, lw);
    // Keyhole dot + vertical slot
    batch.circle(x + 12.0 * u, y + 14.8 * u, 1.6 * u, c);
    batch.rect(Rect::new(x + 11.2 * u, y + 15.5 * u, 1.6 * u, 2.8 * u), c, 0.0);
}

#[allow(clippy::too_many_arguments)]
fn draw_pwd_field(
    gl: &Context,
    r: &mut Renderer,
    batch: &mut Batch,
    rc: Rect,
    placeholder: &str,
    value: &str,
    focused: bool,
    reveal: bool,
    d: f32,
) {
    batch.rect(rc, Rgba::hex(INPUT_BG), 2.0 * d);
    let underline = if focused { Rgba::hex(holo::accent()) } else { Rgba::hex(0x4A4A4A) };
    let uh = if focused { 2.0 * d } else { 1.0 * d };
    batch.rect(Rect::new(rc.x, rc.y + rc.h - uh, rc.w, uh), underline, 0.0);
    let em = 15.0 * d;
    let base = widgets::baseline(r, rc.y + rc.h / 2.0, em, d);
    if value.is_empty() {
        r.text(gl, batch, placeholder, rc.x + 10.0 * d, base, em, rc.w - 20.0 * d, Rgba::hex(TEXT_QUIET), Weight::Regular);
    } else if reveal {
        r.text(gl, batch, value, rc.x + 10.0 * d, base, em, rc.w - 20.0 * d, Rgba::hex(WHITE), Weight::Regular);
    } else {
        let masked: String = "•".repeat(value.chars().count().min(32));
        r.text(gl, batch, &masked, rc.x + 10.0 * d, base, em, rc.w - 20.0 * d, Rgba::hex(WHITE), Weight::Regular);
    }
    if focused {
        let shown = if value.is_empty() {
            String::new()
        } else if reveal {
            value.to_string()
        } else {
            "•".repeat(value.chars().count().min(32))
        };
        let cx = (rc.x + 10.0 * d + r.measure(&shown, em, rc.w - 24.0 * d, Weight::Regular)).min(rc.x + rc.w - 10.0 * d);
        batch.rect(Rect::new(cx, rc.y + 10.0 * d, 1.8 * d, rc.h - 20.0 * d), Rgba::hex(holo::accent()), 0.0);
    }
}

fn draw_eye_btn(gl: &Context, r: &mut Renderer, batch: &mut Batch, rc: Rect, reveal: bool, d: f32) {
    let lbl = if reveal { "HIDE" } else { "SHOW" };
    let em = 11.0 * d;
    let lw = r.measure_spaced(lbl, em, 0.5 * d, Weight::Bold);
    r.text_spaced(
        gl,
        batch,
        lbl,
        rc.x + (rc.w - lw) / 2.0,
        widgets::baseline(r, rc.y + rc.h / 2.0, em, d),
        em,
        0.5 * d,
        rc.w,
        Rgba::hex(if reveal { holo::accent() } else { TEXT_QUIET }),
        Weight::Bold,
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_dlg_btn(gl: &Context, r: &mut Renderer, batch: &mut Batch, rc: Rect, label: &str, pressed: bool, primary: bool, d: f32) {
    if pressed {
        batch.rect(rc, Rgba::hex(holo::accent()).with_alpha(0.3), 0.0);
    }
    let em = 14.0 * d;
    let lw = r.measure_spaced(label, em, 0.6 * d, Weight::Bold);
    let col = if primary { Rgba::hex(holo::accent()) } else { Rgba::hex(WHITE) };
    r.text_spaced(
        gl,
        batch,
        label,
        rc.x + (rc.w - lw) / 2.0,
        widgets::baseline(r, rc.y + rc.h / 2.0, em, d),
        em,
        0.6 * d,
        rc.w,
        col,
        Weight::Bold,
    );
}
