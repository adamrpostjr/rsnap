//! Native Win32 marching-ants recording border.
//!
//! This deliberately does NOT go through egui/eframe. Two rounds of trying
//! got it transparent that way: first an AMD OpenGL driver crash from wgpu's
//! default backend list including `GL` (fixed separately by restricting
//! `wgpu::Backends` to `PRIMARY`), then — even with that fixed — the border
//! viewport rendered as a solid opaque box instead of a transparent
//! click-through overlay, which survived dropping `.with_mouse_passthrough`
//! from the viewport builder too. Rather than keep guessing at the
//! egui/wgpu/winit multi-viewport transparency stack, this draws the border
//! as a small dedicated `WS_EX_LAYERED` window updated via
//! `UpdateLayeredWindow`, the same reliable mechanism real screen-recording
//! overlays use — bypassing Direct3D/OpenGL/Vulkan entirely for this piece.
//! Matches this codebase's existing pattern of dropping to raw Win32 for
//! things a GUI framework doesn't do well (see `win32.rs`, and the tray
//! icon's own dedicated thread + message loop in `main.rs`).

// Both thread-locals below already use `const { .. }` initializers, which is
// exactly what `missing_const_for_thread_local` asks for — the lint flags
// them anyway on the current toolchain, and it fires from inside the
// `thread_local!` expansion where an attribute on the invocation can't reach
// it.
#![allow(clippy::missing_const_for_thread_local)]

use std::cell::Cell;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{COLORREF, HWND, LRESULT, POINT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION, CreateCompatibleDC,
    CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, HBITMAP, HDC, HGDIOBJ, ReleaseDC, SelectObject,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{MOD_NOREPEAT, RegisterHotKey, UnregisterHotKey, VK_ESCAPE};
use windows::Win32::UI::WindowsAndMessaging::{
    CS_HREDRAW, CS_VREDRAW, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GWL_EXSTYLE,
    GetWindowLongPtrW, HTCLIENT, HTTRANSPARENT, MSG, PM_REMOVE, PeekMessageW, RegisterClassExW, SW_SHOWNOACTIVATE,
    SetWindowLongPtrW, ShowWindow, TranslateMessage, ULW_ALPHA, UpdateLayeredWindow, WM_HOTKEY, WM_LBUTTONDOWN,
    WM_NCHITTEST, WM_NCLBUTTONDOWN, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::PCWSTR;

use crate::annotate;
use crate::monitors::PxRect;
use crate::win32;

const CLASS_NAME: &str = "RsnapRecordingBorder";

/// What the border is currently indicating.
///
/// `Counting` is the pre-roll shown while a recording is being set up — see
/// `Config::recording_countdown_secs` for why it exists. `Recording` marches
/// the ants and runs the timer; `Paused`/`Stopped` both freeze the ants and
/// the timer and swap the label text — the only difference is the word shown.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum BorderState {
    /// Counting down to the start of the recording, with this many whole
    /// seconds left to show.
    Counting(u32),
    Recording,
    Paused,
    Stopped,
}

impl BorderState {
    /// Whether the elapsed-time clock and the ants stand still. Counting
    /// animates (the ants march, and the number ticks) but doesn't run the
    /// recording timer — that only starts once the recording is live.
    fn is_frozen(self) -> bool {
        matches!(self, BorderState::Paused | BorderState::Stopped)
    }

    fn is_counting(self) -> bool {
        matches!(self, BorderState::Counting(_))
    }
}

/// Cross-thread instruction sent from `BorderHandle` to the border's own
/// message loop (`run`).
enum BorderCommand {
    SetState(BorderState),
    Close,
}

/// Handle to a running border indicator — dropping this without calling
/// `close()` leaks the thread (it'll just run until the process exits), so
/// `close()` should always be called when the border is no longer needed.
pub struct BorderHandle {
    tx: Sender<BorderCommand>,
    /// Set by the border's own thread when the user asks to abort the
    /// countdown, either by clicking the badge or pressing Escape. Polled by
    /// the overlay rather than pushed, since the overlay is already coming
    /// back every pass to tick the countdown down.
    cancelled: Arc<AtomicBool>,
}

impl BorderHandle {
    /// Update what the border shows (counting / marching / frozen + label).
    /// Ignored if the thread has already exited.
    pub fn set_state(&self, state: BorderState) {
        let _ = self.tx.send(BorderCommand::SetState(state));
    }

    /// Whether the user has asked to cancel the countdown. Only ever true
    /// while the border is in a `Counting` state — the cancel affordances
    /// are torn down as soon as recording actually starts.
    pub fn cancel_requested(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }

    /// Tear the border window down and end its thread.
    pub fn close(self) {
        let _ = self.tx.send(BorderCommand::Close);
    }
}

/// Spawns the border on its own thread, sized/positioned to `rect`
/// (physical, virtual-desktop pixels), in `initial` state. Fully independent
/// of eframe's `logic()`/repaint cycle — it animates and tears itself down on
/// its own.
pub fn start(rect: PxRect, initial: BorderState) -> BorderHandle {
    let (tx, rx) = channel();
    let cancelled = Arc::new(AtomicBool::new(false));
    let thread_cancelled = cancelled.clone();
    std::thread::spawn(move || run(rect, initial, rx, thread_cancelled));
    BorderHandle { tx, cancelled }
}

/// Hotkey id for the countdown's Escape binding. Ids are per-thread, so this
/// is independent of the capture hotkey registered on the tray thread.
const ESCAPE_HOTKEY_ID: i32 = 2;

thread_local! {
    /// The countdown badge's rect in window-local pixels, published for
    /// `wnd_proc`'s hit-testing. `None` whenever there's no badge on screen,
    /// which makes the whole window click-through again.
    static BADGE_RECT: Cell<Option<(i32, i32, i32, i32)>> = const { Cell::new(None) };
    /// Set by `wnd_proc` when the badge is clicked; drained by the loop in
    /// `run`. A thread-local rather than state hung off the HWND because the
    /// window, its message loop, and its procedure are all on this one
    /// thread by construction.
    static BADGE_CLICKED: Cell<bool> = const { Cell::new(false) };
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// `RegisterClassExW`'s `lpfnWndProc` needs an `extern "system"` fn pointer;
/// `windows::Win32::UI::WindowsAndMessaging::DefWindowProcW` is a plain
/// `unsafe fn` wrapper around the real extern, so it can't be passed
/// directly — this forwards to it with the right ABI, handling the two
/// messages the countdown's cancel affordance needs first.
///
/// The interesting one is `WM_NCHITTEST`. The border spans the entire
/// recording region and must not swallow clicks meant for whatever is
/// underneath, but the countdown badge in the middle of it does need to be
/// clickable. Answering `HTTRANSPARENT` everywhere except the badge gives
/// exactly that: Windows passes the hit straight through to the window below
/// for every other pixel, so a single window is click-through and
/// interactive at the same time. While recording (no badge) the window also
/// carries `WS_EX_TRANSPARENT`, so this never even runs.
unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: windows::Win32::Foundation::LPARAM,
) -> LRESULT {
    match msg {
        WM_NCHITTEST => {
            let Some((bx, by, bw, bh)) = BADGE_RECT.with(Cell::get) else {
                return LRESULT(HTTRANSPARENT as isize);
            };
            // Screen coordinates, packed low/high word — signed, so a
            // monitor left of the primary doesn't wrap to a huge positive.
            let sx = (lparam.0 & 0xffff) as u16 as i16 as i32;
            let sy = ((lparam.0 >> 16) & 0xffff) as u16 as i16 as i32;
            let mut origin = windows::Win32::Foundation::RECT::default();
            let inside = unsafe { windows::Win32::UI::WindowsAndMessaging::GetWindowRect(hwnd, &mut origin) }.is_ok()
                && (sx - origin.left) >= bx
                && (sx - origin.left) < bx + bw
                && (sy - origin.top) >= by
                && (sy - origin.top) < by + bh;
            LRESULT(if inside {
                HTCLIENT as isize
            } else {
                HTTRANSPARENT as isize
            })
        }
        // WS_EX_NOACTIVATE means a press on the badge arrives as a
        // non-client click, so both forms are treated the same.
        WM_LBUTTONDOWN | WM_NCLBUTTONDOWN => {
            BADGE_CLICKED.with(|c| c.set(true));
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// Adds or removes `WS_EX_TRANSPARENT` on the border window.
///
/// The window is fully click-through for its whole life except while a
/// countdown badge is on screen, when the style comes off so `wnd_proc`'s
/// `WM_NCHITTEST` handler above gets a say.
fn set_click_through(hwnd: HWND, click_through: bool) {
    unsafe {
        let current = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let transparent = WS_EX_TRANSPARENT.0 as isize;
        let updated = if click_through {
            current | transparent
        } else {
            current & !transparent
        };
        if updated != current {
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, updated);
        }
    }
}

/// Turns the countdown's two cancel affordances on or off together, tracking
/// the current setting in `cancellable` so repeated calls are cheap no-ops.
///
/// Escape is bound as a thread-scoped hotkey rather than read as a key event,
/// because that needs no keyboard focus — the countdown never has to steal
/// focus from whatever the user is lining up to record. Registration is
/// best-effort: if something else already holds Escape, clicking the badge
/// still works. Dropping `WS_EX_TRANSPARENT` is what lets `wnd_proc` hit-test
/// the badge at all.
fn set_cancellable(hwnd: HWND, on: bool, cancellable: &mut bool) {
    if on == *cancellable {
        return;
    }
    *cancellable = on;
    set_click_through(hwnd, !on);
    unsafe {
        if on {
            let _ = RegisterHotKey(Some(hwnd), ESCAPE_HOTKEY_ID, MOD_NOREPEAT, VK_ESCAPE.0 as u32);
        } else {
            let _ = UnregisterHotKey(Some(hwnd), ESCAPE_HOTKEY_ID);
        }
    }
}

/// Body of the border's dedicated thread: creates the layered window, then
/// pumps its own message loop — driving the marching-ants animation timer
/// and draining `cmd_rx` for state/close commands from `BorderHandle` —
/// until a `Close` command or the window is destroyed.
fn run(rect: PxRect, initial: BorderState, cmd_rx: Receiver<BorderCommand>, cancelled: Arc<AtomicBool>) {
    let class_name = wide(CLASS_NAME);
    let window_name = wide("rsnap-recording-border");

    unsafe {
        let hinstance = GetModuleHandleW(None).unwrap_or_default();

        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinstance.into(),
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        // Errors ignored: harmless if a previous recording in this same
        // process already registered the class.
        let _ = RegisterClassExW(&wc);

        let Ok(hwnd) = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE,
            PCWSTR(class_name.as_ptr()),
            PCWSTR(window_name.as_ptr()),
            WS_POPUP,
            rect.left,
            rect.top,
            rect.width().max(1),
            rect.height().max(1),
            None,
            None,
            Some(hinstance.into()),
            None,
        ) else {
            return;
        };

        win32::exclude_from_capture(hwnd);
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);

        let mut started_at = Instant::now();
        // Mirror `Recorder`'s pause accounting so the border's timer + ants
        // freeze in lockstep with the actual recording: `frozen_total` is
        // completed frozen spans, `frozen_since` an open one. Effective
        // elapsed subtracts both.
        let mut state = initial;
        let mut frozen_total = Duration::ZERO;
        let mut frozen_since: Option<Instant> = None;
        let mut closing = false;

        // A countdown is cancellable, and both of its cancel affordances are
        // set up here and torn down the moment it ends: Escape becomes a
        // thread-scoped hotkey (which needs no focus, so the countdown never
        // has to steal it from whatever the user is lining up), and the
        // window drops `WS_EX_TRANSPARENT` so `wnd_proc` can hit-test the
        // badge. Registering the hotkey is best-effort — if something else
        // already holds Escape, clicking the badge still works.
        let mut cancellable = false;
        set_cancellable(hwnd, state.is_counting(), &mut cancellable);

        let Some(mut canvas) = Canvas::new(rect) else {
            let _ = DestroyWindow(hwnd);
            return;
        };
        // Whether the window content needs pushing again. Always true while
        // the ants are marching; while frozen it goes false after the one
        // render that shows the new label, so a paused or stopped border
        // sits there costing nothing instead of redrawing an identical
        // image 30 times a second for as long as the dock stays open.
        let mut dirty = true;

        loop {
            // Drain any messages Windows delivers to this window/thread —
            // we don't act on individual messages (teardown is handled
            // below via `DestroyWindow`), this just keeps the window from
            // looking hung to the OS.
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_HOTKEY && msg.wParam.0 as i32 == ESCAPE_HOTKEY_ID && cancellable {
                    cancelled.store(true, Ordering::Relaxed);
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            if cancellable && BADGE_CLICKED.with(Cell::take) {
                cancelled.store(true, Ordering::Relaxed);
            }

            while let Ok(cmd) = cmd_rx.try_recv() {
                match cmd {
                    BorderCommand::Close => closing = true,
                    BorderCommand::SetState(new_state) => {
                        // Opening a frozen span (Recording -> Paused/Stopped).
                        if !state.is_frozen() && new_state.is_frozen() {
                            frozen_since = Some(Instant::now());
                        }
                        // Closing one (Paused -> Recording).
                        if state.is_frozen()
                            && !new_state.is_frozen()
                            && let Some(since) = frozen_since.take()
                        {
                            frozen_total += since.elapsed();
                        }
                        // The recording clock only starts when the
                        // recording does, so a countdown's pre-roll doesn't
                        // show up as time already elapsed.
                        if state.is_counting() && !new_state.is_counting() {
                            started_at = Instant::now();
                            frozen_total = Duration::ZERO;
                            frozen_since = None;
                        }
                        state = new_state;
                        set_cancellable(hwnd, state.is_counting(), &mut cancellable);
                        dirty = true;
                    }
                }
            }
            if closing {
                break;
            }

            if dirty {
                let open_frozen = frozen_since.map(|s| s.elapsed()).unwrap_or_default();
                let elapsed = started_at
                    .elapsed()
                    .saturating_sub(frozen_total)
                    .saturating_sub(open_frozen);
                canvas.render(hwnd, state, elapsed);
                dirty = !state.is_frozen();
            }
            std::thread::sleep(Duration::from_millis(33));
        }

        set_cancellable(hwnd, false, &mut cancellable);
        BADGE_RECT.with(|c| c.set(None));
        canvas.destroy();
        let _ = DestroyWindow(hwnd);
    }
}

/// Widest region the "REC mm:ss" / "PAUSED mm:ss" / "STOPPED mm:ss" label
/// and its backing box can ever occupy, in pixels. Fixed rather than
/// measured so the dirty region below doesn't have to change with the label
/// text — the longest string here is "STOPPED 99:99".
const LABEL_W: i32 = 160;
const LABEL_H: i32 = 32;

/// Preferred size of the countdown badge. Shrunk to fit if the recording
/// region is smaller than this.
const BADGE_W: i32 = 260;
const BADGE_H: i32 = 132;

/// The layered window's persistent drawing surface: an `image::RgbaImage`
/// (reusing the same `image`/`imageproc`/`ab_glyph` pipeline the rest of the
/// app already uses for baking annotations) plus the GDI DIB section it gets
/// pushed to via `UpdateLayeredWindow`.
///
/// Both live for the lifetime of the border rather than being rebuilt per
/// frame, and only the handful of pixels that actually change are touched.
/// The original version allocated a fresh region-sized `RgbaImage`, created a
/// fresh DC + DIB section, and premultiplied every pixel into it, 30 times a
/// second — for a full-screen recording region that is ~8 million pixels of
/// work per frame to animate a 1px dashed outline and a small clock. It was
/// comfortably the most expensive thing running during a recording, and it
/// kept running unchanged after Stop for as long as the dock stayed open.
///
/// What actually changes between frames is only the four 1px edge lines
/// (where the ants march) and the label box in the top-left corner, so that's
/// all [`Canvas::render`] clears, redraws, and copies across.
struct Canvas {
    img: image::RgbaImage,
    screen_dc: HDC,
    mem_dc: HDC,
    bitmap: HBITMAP,
    old_obj: HGDIOBJ,
    bits: *mut u8,
    w: i32,
    h: i32,
}

impl Canvas {
    /// Creates the DIB-backed surface for `rect`. `None` if GDI refuses any
    /// part of it, in which case the caller gives up on the border entirely
    /// rather than running a loop that can't draw.
    fn new(rect: PxRect) -> Option<Self> {
        let w = rect.width().max(1);
        let h = rect.height().max(1);

        unsafe {
            let screen_dc = GetDC(None);
            let mem_dc = CreateCompatibleDC(Some(screen_dc));
            if mem_dc.is_invalid() {
                ReleaseDC(None, screen_dc);
                return None;
            }

            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h, // negative == top-down
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };

            let mut bits_ptr: *mut std::ffi::c_void = std::ptr::null_mut();
            let Ok(bitmap) = CreateDIBSection(Some(mem_dc), &bmi, DIB_RGB_COLORS, &mut bits_ptr, None, 0) else {
                let _ = DeleteDC(mem_dc);
                ReleaseDC(None, screen_dc);
                return None;
            };
            if bits_ptr.is_null() {
                let _ = DeleteObject(HGDIOBJ::from(bitmap));
                let _ = DeleteDC(mem_dc);
                ReleaseDC(None, screen_dc);
                return None;
            }
            let old_obj = SelectObject(mem_dc, HGDIOBJ::from(bitmap));

            Some(Self {
                // Starts fully transparent, and stays that way everywhere
                // outside the regions `render` repaints.
                img: image::RgbaImage::new(w as u32, h as u32),
                screen_dc,
                mem_dc,
                bitmap,
                old_obj,
                bits: bits_ptr as *mut u8,
                w,
                h,
            })
        }
    }

    /// The regions `render` touches, and therefore the only ones it has to
    /// clear beforehand and copy to the DIB afterward: the four 1px outline
    /// edges the ants march along, plus the label box. The label overlaps the
    /// top and left edges, which is harmless — clearing is idempotent and the
    /// label is drawn last either way.
    fn dirty_regions(&self) -> [(i32, i32, i32, i32); 6] {
        let (w, h) = (self.w, self.h);
        [
            (0, 0, w, 1),
            (0, h - 1, w, 1),
            (0, 0, 1, h),
            (w - 1, 0, 1, h),
            (0, 0, LABEL_W.min(w), LABEL_H.min(h)),
            // Listed unconditionally, not only while counting: it's what
            // wipes the badge off the window on the transition to Recording,
            // and clearing a couple of hundred pixels square that are
            // already blank costs nothing next to the region as a whole.
            self.badge_rect(),
        ]
    }

    /// Where the countdown badge sits, centred in the region.
    fn badge_rect(&self) -> (i32, i32, i32, i32) {
        let bw = BADGE_W.min(self.w);
        let bh = BADGE_H.min(self.h);
        ((self.w - bw) / 2, (self.h - bh) / 2, bw, bh)
    }

    /// Redraws the ants + label for `state`/`elapsed` and pushes the changed
    /// pixels to the window.
    fn render(&mut self, hwnd: HWND, state: BorderState, elapsed: Duration) {
        let dirty = self.dirty_regions();

        for &(x, y, w, h) in &dirty {
            fill_transparent(&mut self.img, x, y, w, h);
        }

        // A frozen state keeps `elapsed` constant, so the phase (and thus the
        // ants) stop advancing on their own — no extra branch needed here.
        let phase = (elapsed.as_secs_f32() * 30.0) % 16.0;
        draw_marching_ants(&mut self.img, phase);

        let secs = elapsed.as_secs();
        let (word, text_color) = match state {
            BorderState::Counting(_) => ("STARTING", image::Rgba([120, 200, 255, 255])),
            BorderState::Recording => ("REC", image::Rgba([255, 80, 80, 255])),
            BorderState::Paused => ("PAUSED", image::Rgba([255, 200, 60, 255])),
            BorderState::Stopped => ("STOPPED", image::Rgba([200, 200, 200, 255])),
        };
        let label = match state {
            // No elapsed time to show yet — the recording hasn't begun.
            BorderState::Counting(_) => word.to_owned(),
            _ => format!("{word} {:02}:{:02}", secs / 60, secs % 60),
        };
        imageproc::drawing::draw_filled_rect_mut(
            &mut self.img,
            imageproc::rect::Rect::at(4, 4).of_size((label.len() as u32 * 8).max(70), 22),
            image::Rgba([0, 0, 0, 200]),
        );
        if let Some(font) = annotate::cached_font() {
            imageproc::drawing::draw_text_mut(
                &mut self.img,
                text_color,
                10,
                8,
                ab_glyph::PxScale::from(14.0),
                font,
                &label,
            );
        }

        // Publishing the badge rect is what makes it clickable — `wnd_proc`
        // hit-tests against exactly this, and a `None` here leaves the whole
        // window click-through. Kept in lockstep with what was actually
        // drawn so the two can't disagree.
        match state {
            BorderState::Counting(n) => {
                let badge = self.badge_rect();
                self.draw_badge(badge, n);
                BADGE_RECT.with(|c| c.set(Some(badge)));
            }
            _ => BADGE_RECT.with(|c| c.set(None)),
        }

        unsafe {
            for &(x, y, w, h) in &dirty {
                self.blit_region(x, y, w, h);
            }

            let size = SIZE { cx: self.w, cy: self.h };
            let src_pt = POINT { x: 0, y: 0 };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            let _ = UpdateLayeredWindow(
                hwnd,
                Some(self.screen_dc),
                None,
                Some(&size),
                Some(self.mem_dc),
                Some(&src_pt),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            );
        }
    }

    /// Draws the countdown badge: the seconds remaining, big, over a dark
    /// panel, with a line telling the user how to back out.
    fn draw_badge(&mut self, (bx, by, bw, bh): (i32, i32, i32, i32), remaining: u32) {
        let panel = image::Rgba([18, 18, 20, 225]);
        imageproc::drawing::draw_filled_rect_mut(
            &mut self.img,
            imageproc::rect::Rect::at(bx, by).of_size(bw.max(1) as u32, bh.max(1) as u32),
            panel,
        );
        // A one-pixel outline keeps the panel legible over a light desktop,
        // matching how the ants pair a dark base with a light mark.
        imageproc::drawing::draw_hollow_rect_mut(
            &mut self.img,
            imageproc::rect::Rect::at(bx, by).of_size(bw.max(1) as u32, bh.max(1) as u32),
            image::Rgba([90, 170, 255, 255]),
        );

        let Some(font) = annotate::cached_font() else {
            return;
        };

        let number = remaining.to_string();
        let number_scale = ab_glyph::PxScale::from(72.0);
        let (nw, nh) = imageproc::drawing::text_size(number_scale, font, &number);
        imageproc::drawing::draw_text_mut(
            &mut self.img,
            image::Rgba([255, 255, 255, 255]),
            bx + (bw - nw as i32) / 2,
            by + 12,
            number_scale,
            font,
            &number,
        );

        let hint = "Click or press Esc to cancel";
        let hint_scale = ab_glyph::PxScale::from(13.0);
        let (hw, _) = imageproc::drawing::text_size(hint_scale, font, hint);
        imageproc::drawing::draw_text_mut(
            &mut self.img,
            image::Rgba([190, 190, 195, 255]),
            bx + (bw - hw as i32) / 2,
            by + 20 + nh as i32,
            hint_scale,
            font,
            hint,
        );
    }

    /// Copies one subrect of `img` into the DIB, swapping RGBA to BGRA and
    /// premultiplying — the same conversion `recording.rs` does for the video
    /// encoder's raw-buffer path, plus the premultiplication `ULW_ALPHA` /
    /// `AC_SRC_ALPHA` require (and top-down here, unlike the encoder's
    /// bottom-up requirement).
    ///
    /// # Safety
    /// The rect must lie within the DIB, which `dirty_regions` guarantees.
    unsafe fn blit_region(&mut self, x: i32, y: i32, w: i32, h: i32) {
        let stride = (self.w * 4) as usize;
        let cols = w.min(self.w - x).max(0);
        for row in y.max(0)..(y + h).min(self.h) {
            let start = row as usize * stride + (x as usize) * 4;
            let dst = unsafe { std::slice::from_raw_parts_mut(self.bits.add(start), cols as usize * 4) };
            for (i, chunk) in dst.chunks_exact_mut(4).enumerate() {
                let [r, g, b, a] = self.img.get_pixel(x as u32 + i as u32, row as u32).0;
                chunk[0] = (b as u16 * a as u16 / 255) as u8;
                chunk[1] = (g as u16 * a as u16 / 255) as u8;
                chunk[2] = (r as u16 * a as u16 / 255) as u8;
                chunk[3] = a;
            }
        }
    }

    /// Releases every GDI object this holds. Called once, as the border
    /// thread winds down.
    fn destroy(&mut self) {
        unsafe {
            SelectObject(self.mem_dc, self.old_obj);
            let _ = DeleteObject(HGDIOBJ::from(self.bitmap));
            let _ = DeleteDC(self.mem_dc);
            ReleaseDC(None, self.screen_dc);
        }
    }
}

/// Zeroes one subrect of `img` to fully transparent, so it can be redrawn
/// from scratch without clearing the whole frame.
fn fill_transparent(img: &mut image::RgbaImage, x: i32, y: i32, w: i32, h: i32) {
    let (iw, ih) = (img.width() as i32, img.height() as i32);
    for py in y.max(0)..(y + h).min(ih) {
        for px in x.max(0)..(x + w).min(iw) {
            img.put_pixel(px as u32, py as u32, image::Rgba([0, 0, 0, 0]));
        }
    }
}

/// Draws a dashed rectangle outline around the full image, offsetting every
/// dash by `phase` pixels so repeated calls with an increasing phase produce
/// the "marching" animation.
fn draw_marching_ants(img: &mut image::RgbaImage, phase: f32) {
    const DASH_LEN: f32 = 8.0;
    let (w, h) = img.dimensions();
    // Inset by 1px: valid pixel coordinates only go up to `w - 1`/`h - 1`,
    // and `imageproc`'s line drawing silently clips (draws nothing) for a
    // segment sitting exactly on the out-of-bounds far edge — which is why
    // only the top and left edges were ever showing up.
    let (w, h) = ((w - 1) as f32, (h - 1) as f32);
    // Classic two-tone marching ants: a solid dark line under the whole
    // outline, with white dashes marching over it. The dark base shows through
    // the gaps, so the outline stays visible on both light and dark
    // backgrounds (plain white dashes vanished on a white page).
    let base = image::Rgba([0, 0, 0, 255]);
    let dash = image::Rgba([255, 255, 255, 255]);

    let edges = [
        ((0.0, 0.0), (w, 0.0)),
        ((w, 0.0), (w, h)),
        ((w, h), (0.0, h)),
        ((0.0, h), (0.0, 0.0)),
    ];

    // Pass 1: solid dark base along every edge.
    for (start, end) in edges {
        imageproc::drawing::draw_line_segment_mut(img, start, end, base);
    }

    // Pass 2: white dashes marching over the base.
    for (start, end) in edges {
        let (sx, sy) = start;
        let (ex, ey) = end;
        let len = ((ex - sx).powi(2) + (ey - sy).powi(2)).sqrt();
        let (dx, dy) = ((ex - sx) / len, (ey - sy) / len);

        let mut t = -(phase % (DASH_LEN * 2.0));
        while t < len {
            let seg_start = t.max(0.0);
            let seg_end = (t + DASH_LEN).min(len);
            if seg_end > seg_start {
                let a = (sx + dx * seg_start, sy + dy * seg_start);
                let b = (sx + dx * seg_end, sy + dy * seg_end);
                imageproc::drawing::draw_line_segment_mut(img, a, b, dash);
            }
            t += DASH_LEN * 2.0;
        }
    }
}
