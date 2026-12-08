//! Screen pixel acquisition, in two very different modes.
//!
//! **Stills ([`grab_all`]) are taken on demand**, once per capture, and
//! nothing runs in between. The primary path is a GDI `BitBlt` out of the
//! screen DC ([`blit_monitor`]): synchronous, no session to start, no thread,
//! and it returns the desktop as it is *right now*. Its blind spots are
//! exclusive-fullscreen apps and hardware-overlay (MPO) video, which come back
//! black, so a monitor whose blit looks contentless is retried with a one-shot
//! Windows Graphics Capture session ([`grab_wgc_once`]), which does see them.
//!
//! The DXGI Desktop Duplication API is deliberately *not* used here despite
//! looking like the ideal fit. It's pull-based, which is exactly right for
//! idle cost — but pull-based also means `AcquireNextFrame` only yields a
//! frame when the desktop has *changed*. The first acquire after creating a
//! duplication reports `LastPresentTime == 0` with an unpopulated (all-zero)
//! surface, and on a static desktop — the normal case for a screenshot —
//! nothing ever presents to replace it. Measured on a 4-monitor setup: every
//! monitor, every capture, pure black. WGC's frame pool hands over the current
//! surface instead of a delta, which is why it's the fallback here.
//!
//! **Recording ([`start_for_rect`]) still streams**, via one Windows Graphics
//! Capture session per monitor pushing frames into a [`FrameSlot`]. A
//! recording genuinely needs a continuous frame source, so that push model is
//! the right shape there — but those sessions are now started when recording
//! starts and dropped when it stops, rather than living for the whole process.

use std::sync::{Arc, Mutex};

use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CAPTUREBLT, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS,
    DeleteDC, DeleteObject, GetDC, HBITMAP, HGDIOBJ, ReleaseDC, SRCCOPY, SelectObject,
};
use windows_capture::capture::{CaptureControl, Context, GraphicsCaptureApiHandler};
use windows_capture::frame::Frame;
use windows_capture::graphics_capture_api::InternalCaptureControl;
use windows_capture::monitor::Monitor;
use windows_capture::settings::{
    ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings, MinimumUpdateIntervalSettings,
    SecondaryWindowSettings, Settings,
};

use crate::monitors::{MonitorInfo, PxRect};

type HandlerError = Box<dyn std::error::Error + Send + Sync>;

/// The latest captured frame for one monitor: RGBA8, no row padding.
///
/// The pixel buffer is behind an `Arc` so that cloning a `SharedFrame` is a
/// refcount bump rather than a multi-megabyte `memcpy`. That matters a lot on
/// the recording path, which reads a frame out from behind its mutex, keeps a
/// "last known good" copy of it, and hands it to the cropper — three clones
/// per monitor per frame, each of which used to copy the monitor's entire
/// RGBA buffer (~8 MB at 1080p, ~33 MB at 4K). Nothing ever mutates a frame
/// after it's published, so sharing the buffer is free of aliasing concerns.
#[derive(Clone)]
pub struct SharedFrame {
    pub width: u32,
    pub height: u32,
    pub rgba: std::sync::Arc<Vec<u8>>,
}

/// Shared cell holding a monitor's latest captured frame, written by that
/// monitor's capture thread and read by the UI thread when the overlay
/// freezes a new composite. `None` until the first frame arrives.
pub type FrameSlot = Arc<Mutex<Option<SharedFrame>>>;

/// Fraction of sampled pixels that must agree for a frame to be judged
/// contentless. Shared by both predicates below.
const BLANK_FRACTION: f32 = 0.9;

/// Sample an 8x8 grid of RGB triples spread across the frame. Cheap enough to
/// run per encoded frame during a recording.
fn sample_grid(frame: &SharedFrame) -> Vec<(i32, i32, i32)> {
    const GRID: u32 = 8;

    let mut samples = Vec::with_capacity((GRID * GRID) as usize);
    for gy in 0..GRID {
        for gx in 0..GRID {
            let x = (gx * frame.width) / GRID;
            let y = (gy * frame.height) / GRID;
            let idx = ((y * frame.width + x) * 4) as usize;
            let (Some(&r), Some(&g), Some(&b)) =
                (frame.rgba.get(idx), frame.rgba.get(idx + 1), frame.rgba.get(idx + 2))
            else {
                continue;
            };
            samples.push((r as i32, g as i32, b as i32));
        }
    }
    samples
}

/// Heuristic guard against Windows Graphics Capture occasionally delivering a
/// spurious near-blank (essentially always pure white) frame as if it were
/// valid content — observed around DWM fade transitions, secure-desktop
/// prompts (UAC, lock screen), and races when a monitor wakes from sleep.
///
/// Deliberately tests for white specifically rather than for uniformity in
/// general (which is what [`looks_suspiciously_uniform`] does): this one runs
/// per frame during a **recording**, where a genuinely uniform frame is
/// ordinary content — a video fading to black, a screen blanking — and
/// rejecting those would freeze the recording on the last non-uniform frame.
/// A pure-white frame is a specific, observed WGC failure; a black one isn't.
pub fn looks_suspiciously_blank(frame: &SharedFrame) -> bool {
    const WHITE_THRESHOLD: i32 = 250;

    if frame.width == 0 || frame.height == 0 {
        return true;
    }

    let samples = sample_grid(frame);
    let blank = samples
        .iter()
        .filter(|&&(r, g, b)| r >= WHITE_THRESHOLD && g >= WHITE_THRESHOLD && b >= WHITE_THRESHOLD)
        .count();

    !samples.is_empty() && (blank as f32 / samples.len() as f32) >= BLANK_FRACTION
}

/// Heuristic for a **still** capture that came back flat and contentless,
/// whatever the color — used to decide whether to retry a monitor with the
/// other backend. Duplication failing tends to look white (the WGC-style
/// failures above), a `BitBlt` over exclusive-fullscreen or protected content
/// tends to look black, so this tests for "nearly every sample is the same
/// color" rather than for any particular one.
///
/// Safe to be aggressive here in a way it wouldn't be during a recording: a
/// false positive on a genuinely uniform desktop just means one wasted
/// fallback capture that returns the same pixels.
///
/// Note this can only detect *whole-monitor* failure. A capture that's correct
/// except for a black rectangle where a hardware-overlay video sits is
/// indistinguishable from a real screenshot of a black rectangle — which is
/// exactly why duplication, which doesn't have that failure mode, is the
/// primary path rather than something we fall back to.
pub fn looks_suspiciously_uniform(frame: &SharedFrame) -> bool {
    /// Per-channel distance from the first sample still counted as "the same
    /// color" — loose enough to absorb a subtle desktop gradient, tight
    /// enough that any real content breaks it.
    const TOLERANCE: i32 = 6;

    if frame.width == 0 || frame.height == 0 {
        return true;
    }

    let samples = sample_grid(frame);
    let Some(&(rr, rg, rb)) = samples.first() else {
        return false;
    };
    let uniform = samples
        .iter()
        .filter(|&&(r, g, b)| (r - rr).abs() <= TOLERANCE && (g - rg).abs() <= TOLERANCE && (b - rb).abs() <= TOLERANCE)
        .count();

    (uniform as f32 / samples.len() as f32) >= BLANK_FRACTION
}

/// Capture one frame of `m` by starting a Windows Graphics Capture session,
/// waiting for its first real frame, and stopping it again.
///
/// Used only when [`blit_monitor`] came back contentless, which in practice
/// means the monitor is showing an exclusive-fullscreen app or
/// hardware-overlay video that a screen-DC blit can't see. WGC does see those.
///
/// Blocking the UI thread here is deliberate and acceptable: it's the rare
/// path, and the overlay window is still parked off-screen at this point, so a
/// stall shows up as the overlay taking a moment longer to appear rather than
/// as a visibly frozen window.
fn grab_wgc_once(m: &MonitorInfo) -> Option<SharedFrame> {
    /// Give up rather than hang if frames never arrive — e.g. a monitor
    /// mid-disconnect, or a session that starts but never delivers.
    const DEADLINE: std::time::Duration = std::time::Duration::from_millis(500);
    const POLL: std::time::Duration = std::time::Duration::from_millis(4);

    let slot: FrameSlot = Arc::new(Mutex::new(None));
    let target = Monitor::from_raw_hmonitor(m.hmonitor as *mut std::ffi::c_void);
    let settings = Settings::new(
        target,
        CursorCaptureSettings::WithoutCursor,
        DrawBorderSettings::WithoutBorder,
        SecondaryWindowSettings::Include,
        MinimumUpdateIntervalSettings::Default,
        DirtyRegionSettings::Default,
        ColorFormat::Rgba8,
        slot.clone(),
    );

    let control = match MonitorFrameHandler::start_free_threaded(settings) {
        Ok(control) => control,
        Err(e) => {
            crate::logging::log_error(format!("one-shot capture failed to start for monitor {}: {e}", m.name));
            return None;
        }
    };

    // Wait for a frame that actually has content. WGC's first frame or two can
    // come back blank around DWM transitions (see `looks_suspiciously_blank`),
    // so a blank one is kept as a last resort but isn't a reason to stop
    // waiting yet.
    let deadline = std::time::Instant::now() + DEADLINE;
    let mut result: Option<SharedFrame> = None;
    while std::time::Instant::now() < deadline {
        if let Some(frame) = slot.lock().ok().and_then(|guard| guard.clone()) {
            let blank = looks_suspiciously_uniform(&frame);
            result = Some(frame);
            if !blank {
                break;
            }
        }
        std::thread::sleep(POLL);
    }

    // Stops the session's background thread. A failure here only means it's
    // already gone, which is the outcome we wanted anyway.
    let _ = control.stop();

    if result.is_none() {
        crate::logging::log_error(format!("one-shot capture produced no frame for monitor {}", m.name));
    }
    result
}

/// Capture one frame of `m` by blitting out of the screen DC — the fallback
/// for when duplication is unavailable (e.g. no DXGI output matches the
/// monitor, or another process already holds the only duplication for it).
///
/// The screen DC spans the whole virtual desktop, but its coordinate origin
/// is the **primary monitor's** top-left, which is virtual-desktop coordinate
/// `(0, 0)` — *not* `vd.left/vd.top`. So `m.rect` goes in as-is, negative
/// values and all. Offsetting it by the virtual-desktop origin instead (as
/// this first did) silently works on any layout whose bounding box starts at
/// the primary monitor, and shifts every monitor by the overhang on any
/// layout that extends above or left of it.
fn blit_monitor(m: &MonitorInfo) -> Option<SharedFrame> {
    let width = m.rect.width();
    let height = m.rect.height();
    if width <= 0 || height <= 0 {
        return None;
    }

    unsafe {
        let screen_dc = GetDC(None);
        if screen_dc.is_invalid() {
            return None;
        }
        // Every path below has to get back here, so the actual work is in a
        // closure and the teardown runs unconditionally after it.
        let result = (|| {
            let mem_dc = CreateCompatibleDC(Some(screen_dc));
            if mem_dc.is_invalid() {
                return None;
            }

            // Negative height requests a top-down DIB, matching the row order
            // every other frame source here uses.
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width,
                    biHeight: -height,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };

            let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
            let bitmap: HBITMAP = match CreateDIBSection(Some(mem_dc), &info, DIB_RGB_COLORS, &mut bits, None, 0) {
                Ok(bitmap) if !bits.is_null() => bitmap,
                _ => {
                    let _ = DeleteDC(mem_dc);
                    return None;
                }
            };

            let previous = SelectObject(mem_dc, HGDIOBJ(bitmap.0));
            // `CAPTUREBLT` is required to include layered windows; without it
            // things like tooltips and translucent panels are simply missing.
            let blitted = BitBlt(
                mem_dc,
                0,
                0,
                width,
                height,
                Some(screen_dc),
                m.rect.left,
                m.rect.top,
                SRCCOPY | CAPTUREBLT,
            )
            .is_ok();

            let frame = blitted.then(|| {
                let len = (width as usize) * (height as usize) * 4;
                let mut rgba = std::slice::from_raw_parts(bits as *const u8, len).to_vec();
                // A DIB section is BGRA in memory.
                normalize_pixels(&mut rgba, true);
                SharedFrame {
                    width: width as u32,
                    height: height as u32,
                    rgba: Arc::new(rgba),
                }
            });

            SelectObject(mem_dc, previous);
            let _ = DeleteObject(HGDIOBJ(bitmap.0));
            let _ = DeleteDC(mem_dc);
            frame
        })();
        ReleaseDC(None, screen_dc);
        result
    }
}

/// Byte-swap BGRA to RGBA in place when needed, and force every pixel fully
/// opaque.
///
/// A captured desktop frame has no legitimate concept of transparency, but
/// both backends have been observed handing back a non-255 alpha channel
/// (`BitBlt` leaves alpha at 0 outright) — and since our own overlay window is
/// itself alpha-transparent, any non-opaque pixel in the captured texture
/// blends with the real, live desktop underneath instead of fully covering it,
/// which looks exactly like a semi-transparent overlay rather than a clean
/// frozen screenshot.
fn normalize_pixels(pixels: &mut [u8], bgra: bool) {
    if bgra {
        for px in pixels.chunks_exact_mut(4) {
            px.swap(0, 2);
            px[3] = 255;
        }
    } else {
        for px in pixels.chunks_exact_mut(4) {
            px[3] = 255;
        }
    }
}

/// Grab one frame per monitor, right now, in the same order as `monitors` —
/// the returned `Vec` is always the same length so callers can keep zipping it
/// against `monitors` by index.
///
/// `BitBlt` first, and a one-shot WGC session only for a monitor whose blit
/// failed outright or came back contentless. A monitor that neither backend
/// can capture yields `None`, which callers already have to handle (the
/// overlay falls back to a debug tint for that monitor rather than refusing to
/// open).
pub fn grab_all(monitors: &[MonitorInfo]) -> Vec<Option<SharedFrame>> {
    monitors
        .iter()
        .map(|m| {
            match blit_monitor(m) {
                Some(frame) if !looks_suspiciously_uniform(&frame) => return Some(frame),
                Some(blank) => {
                    crate::logging::log_error(format!(
                        "screen blit looks blank for monitor {} — retrying with a one-shot capture session",
                        m.name
                    ));
                    // Keep the blit as a last resort: if the monitor really is
                    // showing something uniform, WGC will agree and we lose
                    // nothing, but if WGC can't start we still have pixels.
                    return grab_wgc_once(m).or(Some(blank));
                }
                None => {
                    crate::logging::log_error(format!(
                        "screen blit failed for monitor {} — retrying with a one-shot capture session",
                        m.name
                    ));
                }
            }
            grab_wgc_once(m)
        })
        .collect()
}

struct MonitorFrameHandler {
    slot: FrameSlot,
}

impl GraphicsCaptureApiHandler for MonitorFrameHandler {
    type Flags = FrameSlot;
    type Error = HandlerError;

    fn new(ctx: Context<Self::Flags>) -> Result<Self, Self::Error> {
        Ok(Self { slot: ctx.flags })
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut Frame,
        _capture_control: InternalCaptureControl,
    ) -> Result<(), Self::Error> {
        let buffer = frame.buffer()?;
        let width = buffer.width();
        let height = buffer.height();
        let mut scratch = Vec::new();
        let mut rgba = buffer.as_nopadding_buffer(&mut scratch).to_vec();

        // Already RGBA (see `ColorFormat::Rgba8` in `start_for_rect`), so this is
        // only forcing alpha opaque — see `normalize_pixels` for why.
        normalize_pixels(&mut rgba, false);

        // A poisoned lock (some other thread panicked while holding it) would
        // otherwise take this capture thread down too; recover the guard and
        // keep going rather than propagating the panic — a dropped frame is
        // harmless, this slot gets overwritten again on the next tick.
        match self.slot.lock() {
            Ok(mut guard) => {
                *guard = Some(SharedFrame {
                    width,
                    height,
                    rgba: Arc::new(rgba),
                })
            }
            Err(poisoned) => {
                *poisoned.into_inner() = Some(SharedFrame {
                    width,
                    height,
                    rgba: Arc::new(rgba),
                })
            }
        }
        Ok(())
    }
}

/// A single monitor's streaming capture session, used only while a recording
/// is active. Holding this alive keeps the background capture thread running;
/// nothing needs to be done with it beyond keeping it in scope and reading
/// `slot`. **Dropping it does NOT stop the thread** — `windows_capture`'s
/// `CaptureControl` has no `Drop` impl, so simply letting a `MonitorCapture`
/// go out of scope just detaches its background thread, which keeps
/// capturing and burning CPU forever. Callers must call [`MonitorCapture::stop`]
/// (or [`stop_all`]) explicitly before discarding these.
///
/// `_control` is `None` when this monitor's session failed to start (see
/// `start_for_rect`) — `slot` then simply never receives a frame, and callers that
/// treat "no frame yet" as "nothing to show for this monitor" (which they
/// already have to, for the pre-first-frame case) handle it for free.
pub struct MonitorCapture {
    pub slot: FrameSlot,
    _control: Option<CaptureControl<MonitorFrameHandler, HandlerError>>,
}

impl MonitorCapture {
    /// Stops this session's background capture thread and joins it. A
    /// failure here only means it's already gone, which is the outcome we
    /// wanted anyway (mirrors the one-shot `grab_wgc_once` path above).
    fn stop(self) {
        if let Some(control) = self._control {
            let _ = control.stop();
        }
    }
}

/// Stops every session in `captures`, joining each background thread before
/// returning. Must be called whenever a recording's capture sessions are torn
/// down — see [`MonitorCapture`]'s doc comment for why dropping the `Vec`
/// alone is not enough.
pub fn stop_all(captures: Vec<MonitorCapture>) {
    for capture in captures {
        capture.stop();
    }
}

/// Start a streaming capture session for every monitor that `rect` overlaps,
/// in the same order as `monitors` — the returned `Vec` is always the same
/// length, so callers can keep zipping it against `monitors` by index.
///
/// This is the **recording** path only. Stills go through [`grab_all`], which
/// pulls a frame on demand instead; these sessions push frames continuously
/// and so are started when a recording starts and dropped when it stops,
/// never held at idle.
///
/// Two things here are about how long "Record" takes to actually begin.
///
/// First, only the monitors the recording region touches get a session at
/// all. `crop_virtual_desktop` already skips any monitor that doesn't overlap
/// the rect, so a session on one never contributed a single pixel — it just
/// cost a D3D device and a capture thread to start, and then a full-monitor
/// frame to copy and lock past on every encoded frame. On a four-monitor desk
/// recording a region on one screen, that's three sessions of pure waste.
///
/// Second, the ones that remain start concurrently. Despite the name,
/// `start_free_threaded` blocks its caller until the session's own thread has
/// initialized WinRT, spun up a dispatcher queue, created a Direct3D device,
/// and called `start_capture` — so starting them in a loop paid that cost
/// once per monitor, end to end. Started together, a multi-monitor region
/// costs roughly what its slowest single monitor does.
///
/// A monitor that `rect` misses, or whose session fails to start (a transient
/// WGC hiccup, a monitor mid-disconnect), gets a `MonitorCapture` whose slot
/// simply never receives a frame. Callers already have to handle that for the
/// before-the-first-frame case, so it needs no special casing.
pub fn start_for_rect(monitors: &[MonitorInfo], rect: PxRect) -> Vec<MonitorCapture> {
    let mut pending = Vec::with_capacity(monitors.len());

    for m in monitors {
        let slot: FrameSlot = Arc::new(Mutex::new(None));
        if !m.rect.intersects(rect) {
            pending.push((slot, None));
            continue;
        }

        let hmonitor = m.hmonitor;
        let name = m.name.clone();
        let thread_slot = slot.clone();
        let handle = std::thread::spawn(move || {
            let target = Monitor::from_raw_hmonitor(hmonitor as *mut std::ffi::c_void);
            let settings = Settings::new(
                target,
                CursorCaptureSettings::WithoutCursor,
                DrawBorderSettings::WithoutBorder,
                SecondaryWindowSettings::Include,
                MinimumUpdateIntervalSettings::Default,
                DirtyRegionSettings::Default,
                ColorFormat::Rgba8,
                thread_slot,
            );
            match MonitorFrameHandler::start_free_threaded(settings) {
                Ok(control) => Some(control),
                Err(e) => {
                    crate::logging::log_error(format!(
                        "Failed to start capture session for monitor {name} ({hmonitor}): {e}"
                    ));
                    None
                }
            }
        });
        pending.push((slot, Some(handle)));
    }

    pending
        .into_iter()
        .map(|(slot, handle)| MonitorCapture {
            slot,
            // A panic on a starter thread is reported and treated the same as
            // a session that failed to start — one monitor missing from the
            // recording beats losing the whole take.
            _control: handle.and_then(|h| match h.join() {
                Ok(control) => control,
                Err(_) => {
                    crate::logging::log_error("capture session starter thread panicked");
                    None
                }
            }),
        })
        .collect()
}

/// Composite a virtual-desktop-space selection rect out of each monitor's
/// frozen frame. Monitors that don't overlap the selection are skipped;
/// monitors that partially overlap contribute only their overlapping rows.
pub fn crop_virtual_desktop(
    monitors: &[MonitorInfo],
    frames: &[Option<SharedFrame>],
    sel: PxRect,
) -> Option<image::RgbaImage> {
    let width = sel.width();
    let height = sel.height();
    if width <= 0 || height <= 0 {
        return None;
    }

    let mut out = image::RgbaImage::new(width as u32, height as u32);

    for (m, frame) in monitors.iter().zip(frames.iter()) {
        let Some(frame) = frame else { continue };

        let ix_left = m.rect.left.max(sel.left);
        let ix_top = m.rect.top.max(sel.top);
        let ix_right = m.rect.right.min(sel.right);
        let ix_bottom = m.rect.bottom.min(sel.bottom);
        if ix_left >= ix_right || ix_top >= ix_bottom {
            continue;
        }

        let row_px = (ix_right - ix_left) as usize;
        let src_x0 = (ix_left - m.rect.left) as u32;
        let dst_x0 = (ix_left - sel.left) as u32;

        let out_width = out.width();
        let buf: &mut [u8] = &mut out;

        for y in ix_top..ix_bottom {
            let src_y = (y - m.rect.top) as u32;
            let dst_y = (y - sel.top) as u32;

            let src_start = (src_y * frame.width + src_x0) as usize * 4;
            let src_end = src_start + row_px * 4;
            if src_end > frame.rgba.len() {
                continue;
            }

            let dst_start = (dst_y * out_width + dst_x0) as usize * 4;
            let dst_end = dst_start + row_px * 4;
            buf[dst_start..dst_end].copy_from_slice(&frame.rgba[src_start..src_end]);
        }
    }

    Some(out)
}
