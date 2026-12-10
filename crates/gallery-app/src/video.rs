//! Video playback. Android's player decodes into a texture we create, so
//! the viewer draws video frames under its bars like any picture. Java
//! tells us when a frame is ready and when the player's state changes.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use android_activity::AndroidApp;
use holo_platform::jni_util::with_activity;
use holo_video_gl::video_pass::VideoPass;
use jni::objects::{JClass, JFloatArray, JValue};
use jni::sys::jint;
use jni::{jni_sig, jni_str, EnvUnowned};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Event {
    /// Ready to play; the picture's size before turning.
    Prepared(u32, u32),
    Completed,
    Error,
    /// Paused by Android (the app left the screen, a call came in).
    Paused,
}

static FRAME: AtomicBool = AtomicBool::new(false);
static EVENTS: Mutex<VecDeque<Event>> = Mutex::new(VecDeque::new());

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_launcherrs_gallery_MainActivity_onVideoFrame<'l>(_env: EnvUnowned<'l>, _class: JClass<'l>) {
    FRAME.store(true, Ordering::Release);
    holo_platform::waker::wake();
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_launcherrs_gallery_MainActivity_onVideoState<'l>(_env: EnvUnowned<'l>, _class: JClass<'l>, state: jint, w: jint, h: jint) {
    let e = match state {
        1 => Event::Prepared(w.max(0) as u32, h.max(0) as u32),
        2 => Event::Completed,
        4 => Event::Paused,
        _ => {
            log::warn!("video error {w} {h}");
            Event::Error
        }
    };
    EVENTS.lock().unwrap().push_back(e);
    // Draw soon, so the viewer hears about it.
    FRAME.store(true, Ordering::Release);
    holo_platform::waker::wake();
}

/// A new frame is waiting (the loop should draw).
pub fn frame_waiting() -> bool {
    FRAME.load(Ordering::Acquire)
}

pub fn take_events() -> Vec<Event> {
    EVENTS.lock().unwrap().drain(..).collect()
}

fn call(app: &AndroidApp, what: &str, f: impl FnOnce(&mut jni::Env, &jni::objects::JObject) -> jni::errors::Result<()>) {
    if let Err(e) = with_activity(app, f) {
        log::warn!("video {what} failed: {e}");
    }
}

pub fn open(app: &AndroidApp, id: i64, tex: glow::Texture) {
    FRAME.store(false, Ordering::Release);
    EVENTS.lock().unwrap().clear();
    call(app, "open", |env, a| {
        env.call_method(a, jni_str!("videoOpen"), jni_sig!("(JI)V"), &[JValue::Long(id), JValue::Int(tex.0.get() as i32)])?;
        Ok(())
    });
}

pub fn open_vault(app: &AndroidApp, handle: i64, tex: glow::Texture) {
    FRAME.store(false, Ordering::Release);
    EVENTS.lock().unwrap().clear();
    call(app, "open_vault", |env, a| {
        env.call_method(a, jni_str!("videoOpenVault"), jni_sig!("(JI)V"), &[JValue::Long(handle), JValue::Int(tex.0.get() as i32)])?;
        Ok(())
    });
}

/// Take the newest frame into the texture (drawing thread only). Returns
/// its texture-coordinate transform.
pub fn update(app: &AndroidApp) -> Option<[f32; 16]> {
    FRAME.store(false, Ordering::Release);
    let r = with_activity(app, |env, a| {
        let obj = env.call_method(a, jni_str!("videoUpdate"), jni_sig!("()[F"), &[])?.l()?;
        if obj.is_null() {
            return Ok(None);
        }
        let arr = env.cast_local::<JFloatArray>(obj)?;
        let mut m = [0f32; 16];
        arr.get_region(env, 0, &mut m)?;
        Ok(Some(m))
    });
    r.unwrap_or_else(|e| {
        log::warn!("video update failed: {e}");
        None
    })
}

pub fn play(app: &AndroidApp) {
    call(app, "play", |env, a| env.call_method(a, jni_str!("videoPlay"), jni_sig!("()V"), &[]).map(|_| ()));
}

pub fn pause(app: &AndroidApp) {
    call(app, "pause", |env, a| env.call_method(a, jni_str!("videoPause"), jni_sig!("()V"), &[]).map(|_| ()));
}

pub fn seek(app: &AndroidApp, ms: u64) {
    call(app, "seek", |env, a| env.call_method(a, jni_str!("videoSeek"), jni_sig!("(I)V"), &[JValue::Int(ms.min(i32::MAX as u64) as i32)]).map(|_| ()));
}

pub fn mute(app: &AndroidApp, muted: bool) {
    call(app, "mute", |env, a| env.call_method(a, jni_str!("videoMute"), jni_sig!("(Z)V"), &[JValue::Bool(muted)]).map(|_| ()));
}

pub fn close(app: &AndroidApp) {
    call(app, "close", |env, a| env.call_method(a, jni_str!("videoClose"), jni_sig!("()V"), &[]).map(|_| ()));
    FRAME.store(false, Ordering::Release);
}

/// Where playback is and how long the video is, in ms.
pub fn position(app: &AndroidApp) -> (u64, u64) {
    with_activity(app, |env, a| {
        let p = env.call_method(a, jni_str!("videoPosition"), jni_sig!("()I"), &[])?.i()?;
        let d = env.call_method(a, jni_str!("videoDuration"), jni_sig!("()I"), &[])?.i()?;
        Ok((p.max(0) as u64, d.max(0) as u64))
    })
    .unwrap_or((0, 0))
}

pub struct VideoDraw {
    pass: VideoPass,
}

impl VideoDraw {
    pub fn new(gl: &glow::Context) -> Option<VideoDraw> {
        Some(VideoDraw { pass: VideoPass::new(gl) })
    }

    pub fn oes_texture(&self) -> glow::Texture {
        self.pass.oes_texture()
    }

    pub fn draw(&self, gl: &glow::Context, dest: (f32, f32, f32, f32), tm: &[f32; 16], screen: (i32, i32)) {
        self.pass.draw_video(gl, dest, (screen.0.max(0) as u32, screen.1.max(0) as u32), tm);
    }

    pub fn free(self, _gl: &glow::Context) {}
}
