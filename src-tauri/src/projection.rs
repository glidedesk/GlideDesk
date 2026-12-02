// GlideDesk — Copyright (C) 2026 GlideDesk Contributors. GPL-3.0, see LICENSE.
// Where the projection window ("GlideDesk — Remote Window") opens, and at what size.
//
// Before this module nothing positioned it: the OS centred it, on top of the main window it was
// opened from, at a fixed 4:3 that letterboxed a portrait phone into a black slab
// (../specs/005-projection-window-placement/spec.md, "What happens today").
//
// `place()` is pure — points in, points out, no Tauri types — so every rule is a unit test. The
// glue below it reads the displays and the main window, applies the frame while the window is
// still hidden, refits once when the stream's size becomes known, and remembers a frame the person
// chose. Everything is in *points* (Tauri's logical units): a display's physical rect divided by
// its own scale, which is how macOS lays displays out.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// Gap between the main window and the projection beside it.
pub const GAP: f64 = 16.0;
/// The projection page's own header strip (`.projection-header`, 40 px).
pub const HEADER: f64 = 40.0;
/// The tallest a fitted window may be, as a share of the work area's height.
const MAX_HEIGHT_SHARE: f64 = 0.85;
/// Beside the app is accepted when the window there is at least this share of the size it would
/// have centred on the same display.
const FIT_SHARE: f64 = 0.75;
/// The smallest inner size (content + header), matching `minWidth`/`minHeight` in tauri.conf.json.
const MIN_INNER: (f64, f64) = (280.0, 300.0);
/// A remembered frame is used only when at least this share of it is on a connected display.
const VISIBLE_SHARE: f64 = 0.25;

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Rect {
    pub fn right(&self) -> f64 {
        self.x + self.w
    }
    pub fn bottom(&self) -> f64 {
        self.y + self.h
    }
    pub fn area(&self) -> f64 {
        self.w.max(0.0) * self.h.max(0.0)
    }
    pub fn overlap(&self, o: &Rect) -> f64 {
        let w = (self.right().min(o.right()) - self.x.max(o.x)).max(0.0);
        let h = (self.bottom().min(o.bottom()) - self.y.max(o.y)).max(0.0);
        w * h
    }
}

/// What the window shows. Decides the provisional shape before the first frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Phone,
    Computer,
}

impl Kind {
    /// Width over height while the stream's size is not known yet.
    fn provisional_aspect(self) -> f64 {
        match self {
            Kind::Phone => 9.0 / 19.5,
            Kind::Computer => 16.0 / 10.0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Display {
    /// The usable area — below the menu bar, beside the Dock — in points.
    pub work: Rect,
    pub scale: f64,
    pub primary: bool,
}

/// Outer frame minus the area the picture is drawn in: borders, the title bar and the page header.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Chrome {
    pub w: f64,
    pub h: f64,
}

pub struct Request<'a> {
    pub displays: &'a [Display],
    /// The main window's outer frame, or `None` when it is hidden, minimised or full screen.
    pub main: Option<Rect>,
    /// The stream's size in pixels, when known.
    pub stream: Option<(u32, u32)>,
    pub kind: Kind,
    pub remembered: Option<Rect>,
    pub chrome: Chrome,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum How {
    Remembered,
    Right,
    Left,
    OtherDisplay,
    Centred,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Placement {
    pub display: usize,
    /// The outer frame, in points.
    pub frame: Rect,
    pub how: How,
}

struct Fit {
    w: f64,
    h: f64,
    /// Height of the picture area; compares two fits of the same aspect.
    content_h: f64,
}

/// The largest outer frame of the stream's shape inside `region_w × region_h` on `d`.
fn fit(req: &Request, d: &Display, region_w: f64, region_h: f64) -> Fit {
    let aspect = match req.stream {
        Some((w, h)) if w > 0 && h > 0 => w as f64 / h as f64,
        _ => req.kind.provisional_aspect(),
    };
    let max_ch = (region_h.min(d.work.h * MAX_HEIGHT_SHARE) - req.chrome.h).max(1.0);
    let max_cw = (region_w - req.chrome.w).max(1.0);
    let mut ch = max_ch.min(max_cw / aspect);
    if let Some((_, sh)) = req.stream {
        // A small feed is not blown up into a blur: at most twice its own size.
        if sh > 0 {
            ch = ch.min(2.0 * sh as f64 / d.scale.max(0.1));
        }
    }
    let cw = ch * aspect;
    Fit {
        w: (cw + req.chrome.w).max(MIN_INNER.0 + req.chrome.w),
        h: (ch + req.chrome.h).max(MIN_INNER.1 + req.chrome.h - HEADER),
        content_h: ch,
    }
}

fn clamp_into(frame: Rect, wa: &Rect) -> Rect {
    let x = frame.x.min(wa.right() - frame.w).max(wa.x);
    let y = frame.y.min(wa.bottom() - frame.h).max(wa.y);
    Rect { x, y, ..frame }
}

fn centred(f: &Fit, wa: &Rect) -> Rect {
    clamp_into(
        Rect { x: wa.x + (wa.w - f.w) / 2.0, y: wa.y + (wa.h - f.h) / 2.0, w: f.w, h: f.h },
        wa,
    )
}

fn primary_index(displays: &[Display]) -> usize {
    displays.iter().position(|d| d.primary).unwrap_or(0)
}

/// Where the projection window goes (FR-001, FR-003, FR-004).
///
/// Order: a remembered frame that is still on a display → right of the main window → left of it →
/// centred on another display → centred on the main window's display.
pub fn place(req: &Request) -> Placement {
    if req.displays.is_empty() {
        let frame = Rect { x: 100.0, y: 100.0, w: 1024.0, h: 768.0 };
        return Placement { display: 0, frame, how: How::Centred };
    }

    if let Some(r) = req.remembered {
        let best = req
            .displays
            .iter()
            .enumerate()
            .map(|(i, d)| (i, r.overlap(&d.work)))
            .max_by(|a, b| a.1.total_cmp(&b.1));
        if let Some((i, shown)) = best {
            if r.area() > 0.0 && shown >= VISIBLE_SHARE * r.area() {
                return Placement { display: i, frame: r, how: How::Remembered };
            }
        }
    }

    // The display the main window is mostly on; the primary one when there is no main window.
    let md = req
        .main
        .and_then(|m| {
            req.displays
                .iter()
                .enumerate()
                .map(|(i, d)| (i, m.overlap(&d.work)))
                .filter(|(_, a)| *a > 0.0)
                .max_by(|a, b| a.1.total_cmp(&b.1))
                .map(|(i, _)| i)
        })
        .unwrap_or_else(|| primary_index(req.displays));
    let d = &req.displays[md];
    let wa = d.work;
    let whole = fit(req, d, wa.w, wa.h);

    if let Some(m) = req.main {
        let right_x = m.right() + GAP;
        let right_w = wa.right() - right_x;
        if right_w > 0.0 {
            let f = fit(req, d, right_w, wa.h);
            if f.content_h >= FIT_SHARE * whole.content_h {
                let frame = clamp_into(Rect { x: right_x, y: m.y, w: f.w, h: f.h }, &wa);
                return Placement { display: md, frame, how: How::Right };
            }
        }
        let left_w = m.x - GAP - wa.x;
        if left_w > 0.0 {
            let f = fit(req, d, left_w, wa.h);
            if f.content_h >= FIT_SHARE * whole.content_h {
                let frame = clamp_into(Rect { x: m.x - GAP - f.w, y: m.y, w: f.w, h: f.h }, &wa);
                return Placement { display: md, frame, how: How::Left };
            }
        }
        let other = req
            .displays
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != md)
            .map(|(i, o)| (i, fit(req, o, o.work.w, o.work.h)))
            .max_by(|a, b| a.1.content_h.total_cmp(&b.1.content_h));
        if let Some((i, f)) = other {
            let frame = centred(&f, &req.displays[i].work);
            return Placement { display: i, frame, how: How::OtherDisplay };
        }
    }

    Placement { display: md, frame: centred(&whole, &wa), how: How::Centred }
}

// ---------------------------------------------------------------------------------------------
// The window itself.
// ---------------------------------------------------------------------------------------------

#[derive(Default)]
struct Ctl {
    kind: Option<Kind>,
    phone_stream: Option<(u32, u32)>,
    computer_stream: Option<(u32, u32)>,
    /// The stream size the window was last fitted to during this showing.
    fitted_to: Option<(u32, u32)>,
    /// The person moved or resized the window during this showing: theirs wins (US2.2).
    user_sized: bool,
    /// Moves and resizes before this instant are the app's own (`apply`), not the person's.
    quiet_until: Option<Instant>,
    last_frame: Option<Rect>,
    save_pending: bool,
}

static CTL: Mutex<Option<Ctl>> = Mutex::new(None);

fn with_ctl<T>(f: impl FnOnce(&mut Ctl) -> T) -> T {
    let mut g = CTL.lock().unwrap_or_else(|p| p.into_inner());
    f(g.get_or_insert_with(Ctl::default))
}

use tauri::{AppHandle, Manager, WebviewWindow};

fn displays(app: &AppHandle) -> Vec<Display> {
    let primary = app
        .primary_monitor()
        .ok()
        .flatten()
        .map(|m| (*m.position(), *m.size()));
    app.available_monitors()
        .unwrap_or_default()
        .iter()
        .map(|m| {
            let scale = m.scale_factor().max(0.1);
            let wa = m.work_area();
            Display {
                work: Rect {
                    x: wa.position.x as f64 / scale,
                    y: wa.position.y as f64 / scale,
                    w: wa.size.width as f64 / scale,
                    h: wa.size.height as f64 / scale,
                },
                scale,
                primary: primary == Some((*m.position(), *m.size())),
            }
        })
        .collect()
}

/// A window's outer frame in points.
fn frame_of(win: &WebviewWindow) -> Option<Rect> {
    let scale = win.scale_factor().ok()?.max(0.1);
    let p = win.outer_position().ok()?;
    let s = win.outer_size().ok()?;
    Some(Rect {
        x: p.x as f64 / scale,
        y: p.y as f64 / scale,
        w: s.width as f64 / scale,
        h: s.height as f64 / scale,
    })
}

fn main_frame(app: &AppHandle) -> Option<Rect> {
    let main = app.get_webview_window("main")?;
    let shown = main.is_visible().unwrap_or(false)
        && !main.is_minimized().unwrap_or(false)
        && !main.is_fullscreen().unwrap_or(false);
    if shown {
        frame_of(&main)
    } else {
        None
    }
}

fn chrome(win: &WebviewWindow) -> Chrome {
    let scale = win.scale_factor().unwrap_or(1.0).max(0.1);
    let (outer, inner) = (win.outer_size().ok(), win.inner_size().ok());
    let (w, title) = match (outer, inner) {
        (Some(o), Some(i)) => (
            (o.width as f64 - i.width as f64).max(0.0) / scale,
            (o.height as f64 - i.height as f64).max(0.0) / scale,
        ),
        _ => (0.0, 0.0),
    };
    // On macOS this app's windows report outer == inner (measured 2026-11-20: a 1024×768 window
    // reads 2048×1536 for both at scale 2), so the title bar is already inside the frame and
    // there is nothing to add. Windows and Linux report real borders here.
    Chrome { w, h: title + HEADER }
}

fn apply(app: &AppHandle, win: &WebviewWindow, kind: Kind, remembered: Option<Rect>) {
    let stream = with_ctl(|c| match kind {
        Kind::Phone => c.phone_stream,
        Kind::Computer => c.computer_stream,
    });
    let ds = displays(app);
    let ch = chrome(win);
    let req = Request { displays: &ds, main: main_frame(app), stream, kind, remembered, chrome: ch };
    let p = place(&req);
    log::info!(
        "[Projection] {:?} {:?} stream={:?} → {:?} at ({:.0},{:.0}) {:.0}×{:.0} on display {}",
        kind, p.how, stream, p.how, p.frame.x, p.frame.y, p.frame.w, p.frame.h, p.display
    );
    with_ctl(|c| {
        c.quiet_until = Some(Instant::now() + Duration::from_millis(600));
        c.fitted_to = stream;
        if p.how == How::Remembered {
            c.user_sized = true;
        }
    });
    let title_h = ch.h - HEADER;
    let _ = win.set_size(tauri::LogicalSize::new(
        (p.frame.w - ch.w).max(MIN_INNER.0),
        (p.frame.h - title_h).max(MIN_INNER.1),
    ));
    let _ = win.set_position(tauri::LogicalPosition::new(p.frame.x, p.frame.y));
    log::debug!(
        "[Projection] chrome {:.0}×{:.0}; now outer {:?} inner {:?}",
        ch.w, ch.h, win.outer_size().ok(), win.inner_size().ok()
    );
}

/// Show the projection window for `kind`, placed and sized before it appears (FR-002).
/// A window that is already up is only brought forward — the person may be looking at it.
pub fn show(app: &AppHandle, kind: Kind) {
    let Some(win) = app.get_webview_window("projection") else {
        log::warn!("[Projection] no projection window");
        return;
    };
    let fresh = !win.is_visible().unwrap_or(false);
    if fresh {
        with_ctl(|c| {
            c.kind = Some(kind);
            c.user_sized = false;
            c.fitted_to = None;
        });
        if !win.is_fullscreen().unwrap_or(false) {
            let remembered = crate::pairstore::load_projection().and_then(|f| f.get(kind));
            apply(app, &win, kind, remembered);
        }
    }
    let _ = win.show();
    let _ = win.unminimize();
    let _ = win.set_focus();
}

/// The stream's real size became known (FR-005, FR-006). Refit once, unless the person has sized
/// the window themselves during this showing, or it is full screen.
pub fn set_stream(app: &AppHandle, kind: Kind, w: u32, h: u32) {
    if w == 0 || h == 0 {
        return;
    }
    let refit = with_ctl(|c| {
        match kind {
            Kind::Phone => c.phone_stream = Some((w, h)),
            Kind::Computer => c.computer_stream = Some((w, h)),
        }
        c.kind == Some(kind) && !c.user_sized && c.fitted_to != Some((w, h))
    });
    if !refit {
        return;
    }
    let Some(win) = app.get_webview_window("projection") else { return };
    if win.is_visible().unwrap_or(false) && !win.is_fullscreen().unwrap_or(false) {
        apply(app, &win, kind, None);
    }
}

/// A move or resize of the projection window. The person's own become the remembered frame,
/// written at most once a second (FR-007).
pub fn on_moved_or_resized(win: &WebviewWindow) {
    if win.is_fullscreen().unwrap_or(false) || !win.is_visible().unwrap_or(false) {
        return;
    }
    let Some(frame) = frame_of(win) else { return };
    let spawn = with_ctl(|c| {
        if c.quiet_until.is_some_and(|t| Instant::now() < t) {
            return false;
        }
        c.user_sized = true;
        c.last_frame = Some(frame);
        if c.save_pending {
            false
        } else {
            c.save_pending = true;
            true
        }
    });
    if spawn {
        std::thread::spawn(|| {
            std::thread::sleep(Duration::from_millis(1000));
            let (kind, frame) = with_ctl(|c| {
                c.save_pending = false;
                (c.kind, c.last_frame)
            });
            if let (Some(kind), Some(frame)) = (kind, frame) {
                crate::pairstore::save_projection(kind, frame);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHROME: Chrome = Chrome { w: 0.0, h: 28.0 + HEADER };

    /// A 1920×1080 pt display with the menu bar (25) and a 55 pt Dock taken off.
    fn screen(x: f64, primary: bool, scale: f64) -> Display {
        Display { work: Rect { x, y: 25.0, w: 1920.0, h: 1000.0 }, scale, primary }
    }
    /// The main window at its default 1040×700, centred the way the OS centres it.
    fn main_default() -> Rect {
        Rect { x: 440.0, y: 118.0, w: 1040.0, h: 700.0 }
    }
    fn req<'a>(ds: &'a [Display], main: Option<Rect>, stream: Option<(u32, u32)>, kind: Kind) -> Request<'a> {
        Request { displays: ds, main, stream, kind, remembered: None, chrome: CHROME }
    }
    fn content_aspect(f: &Rect) -> f64 {
        (f.w - CHROME.w) / (f.h - CHROME.h)
    }
    fn inside(f: &Rect, wa: &Rect) -> bool {
        f.x >= wa.x - 0.01 && f.y >= wa.y - 0.01 && f.right() <= wa.right() + 0.01 && f.bottom() <= wa.bottom() + 0.01
    }

    #[test]
    fn a_phone_opens_right_of_the_app_without_touching_it() {
        let ds = [screen(0.0, true, 2.0)];
        let p = place(&req(&ds, Some(main_default()), Some((1080, 2400)), Kind::Phone));
        assert_eq!(p.how, How::Right);
        assert_eq!(p.frame.overlap(&main_default()), 0.0, "{:?}", p.frame);
        assert!((p.frame.x - (main_default().right() + GAP)).abs() < 0.01);
        assert!(inside(&p.frame, &ds[0].work));
        assert!((content_aspect(&p.frame) - 1080.0 / 2400.0).abs() < 0.005, "{}", content_aspect(&p.frame));
        assert!(p.frame.h <= 0.85 * 1000.0 + 0.01);
    }

    #[test]
    fn with_no_room_on_the_right_it_opens_on_the_left() {
        let ds = [screen(0.0, true, 2.0)];
        let main = Rect { x: 860.0, y: 100.0, w: 1040.0, h: 700.0 };
        let p = place(&req(&ds, Some(main), Some((1080, 2400)), Kind::Phone));
        assert_eq!(p.how, How::Left);
        assert_eq!(p.frame.overlap(&main), 0.0);
        assert!((p.frame.right() - (main.x - GAP)).abs() < 0.01);
    }

    #[test]
    fn a_wide_stream_goes_to_the_other_display_when_there_is_one() {
        let ds = [screen(0.0, true, 2.0), screen(1920.0, false, 1.0)];
        let p = place(&req(&ds, Some(main_default()), Some((2560, 1600)), Kind::Computer));
        assert_eq!(p.how, How::OtherDisplay);
        assert_eq!(p.display, 1);
        assert!(inside(&p.frame, &ds[1].work));
        assert!((content_aspect(&p.frame) - 1.6).abs() < 0.005);
    }

    #[test]
    fn a_wide_stream_on_one_display_is_centred_and_may_overlap() {
        let ds = [screen(0.0, true, 2.0)];
        let p = place(&req(&ds, Some(main_default()), Some((2560, 1600)), Kind::Computer));
        assert_eq!(p.how, How::Centred);
        assert!(inside(&p.frame, &ds[0].work));
        assert!((content_aspect(&p.frame) - 1.6).abs() < 0.005);
    }

    #[test]
    fn without_a_main_window_it_is_centred_on_the_primary_display() {
        let ds = [screen(-1920.0, false, 1.0), screen(0.0, true, 2.0)];
        let p = place(&req(&ds, None, Some((1080, 2400)), Kind::Phone));
        assert_eq!((p.how, p.display), (How::Centred, 1));
    }

    #[test]
    fn a_remembered_frame_wins_while_its_display_is_there() {
        let ds = [screen(0.0, true, 2.0), screen(1920.0, false, 1.0)];
        let mine = Rect { x: 2100.0, y: 200.0, w: 500.0, h: 800.0 };
        let mut r = req(&ds, Some(main_default()), Some((1080, 2400)), Kind::Phone);
        r.remembered = Some(mine);
        assert_eq!(place(&r), Placement { display: 1, frame: mine, how: How::Remembered });

        // That display is unplugged: the frame is now off every screen and is ignored.
        let one = [screen(0.0, true, 2.0)];
        let mut r = req(&one, Some(main_default()), Some((1080, 2400)), Kind::Phone);
        r.remembered = Some(mine);
        assert_eq!(place(&r).how, How::Right);
    }

    #[test]
    fn a_frame_mostly_off_screen_is_not_remembered() {
        let ds = [screen(0.0, true, 2.0)];
        let mut r = req(&ds, Some(main_default()), None, Kind::Phone);
        r.remembered = Some(Rect { x: 1850.0, y: 100.0, w: 400.0, h: 800.0 }); // 70 of 400 pt on screen
        assert_ne!(place(&r).how, How::Remembered);
    }

    #[test]
    fn a_small_feed_is_not_blown_up() {
        let ds = [screen(0.0, true, 2.0)];
        let p = place(&req(&ds, None, Some((640, 360)), Kind::Computer));
        // twice its size in points at scale 2 is 640×360 points of picture
        assert!(p.frame.h - CHROME.h <= 360.0 + 0.01, "{:?}", p.frame);
        let ds1 = [screen(0.0, true, 1.0)];
        let p1 = place(&req(&ds1, None, Some((640, 360)), Kind::Computer));
        assert!(p1.frame.h - CHROME.h <= 720.0 + 0.01);
        assert!(p1.frame.h > p.frame.h);
    }

    #[test]
    fn a_main_window_across_two_displays_belongs_to_the_one_holding_more_of_it() {
        let ds = [screen(0.0, true, 2.0), screen(1920.0, false, 1.0)];
        let main = Rect { x: 1500.0, y: 100.0, w: 1040.0, h: 700.0 }; // 420 left, 620 right
        let p = place(&req(&ds, Some(main), Some((1080, 2400)), Kind::Phone));
        assert_eq!(p.display, 1);
        assert_eq!(p.how, How::Right);
        assert_eq!(p.frame.overlap(&main), 0.0);
    }

    #[test]
    fn before_the_first_frame_a_phone_is_already_tall() {
        let ds = [screen(0.0, true, 2.0)];
        let p = place(&req(&ds, Some(main_default()), None, Kind::Phone));
        assert!((content_aspect(&p.frame) - 9.0 / 19.5).abs() < 0.005);
        assert!(p.frame.h > p.frame.w);
    }

    #[test]
    fn no_displays_does_not_panic() {
        let p = place(&req(&[], None, None, Kind::Computer));
        assert!(p.frame.w > 0.0 && p.frame.h > 0.0);
    }

    #[test]
    fn a_tiny_work_area_still_gives_the_minimum_window() {
        let ds = [Display { work: Rect { x: 0.0, y: 0.0, w: 300.0, h: 260.0 }, scale: 1.0, primary: true }];
        let p = place(&req(&ds, None, Some((1080, 2400)), Kind::Phone));
        assert!(p.frame.w >= MIN_INNER.0 && p.frame.h >= MIN_INNER.1 - HEADER + CHROME.h - 0.01);
    }
}
