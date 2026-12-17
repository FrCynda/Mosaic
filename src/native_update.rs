//! The window an update icon in the tab strip opens: what's new in the release, and what to do about it: update
//! now, be reminded later (after a time to pick), skip this version, never check, or read it on GitHub. Large (most
//! of the screen): the changes on the left, the options on the right.

use std::cell::RefCell;
use std::ptr::{null, null_mut};
use std::time::Instant;

use windows_sys::Win32::Foundation::{BOOL, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute;
use windows_sys::Win32::Graphics::Gdi::{BeginPaint, EndPaint, GetMonitorInfoW, InvalidateRect, MonitorFromWindow, ScreenToClient, MONITORINFO, MONITOR_DEFAULTTONEAREST, PAINTSTRUCT};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::WM_MOUSELEAVE;
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, ReleaseCapture, SetCapture, SetFocus, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT, VK_DOWN, VK_END, VK_ESCAPE, VK_HOME, VK_NEXT, VK_PRIOR, VK_RETURN, VK_UP};
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::gfx::{metrics, Bitmap, Canvas, Gfx, Text};
use super::themes::ink;
use super::{put, put_mid, t, theme, w, wz, xy};
use crate::update::{self, Info, Progress, GREEN, REMIND};

const PAD: i32 = 20;
/// The window's size at most (px at 96 dpi); less on a smaller screen.
const MAX_W: i32 = 1240;
const MAX_H: i32 = 900;
/// The options' column, and the gap between it and the notes.
const OPT_W: i32 = 360;
const GAP: i32 = 24;
/// How long it takes to fade in.
const FADE: f64 = 0.15;
const ROW_H: i32 = 42;

#[derive(Clone, Copy, PartialEq)]
enum Hot {
    Now,
    Remind,
    Less,
    More,
    Skip,
    Never,
    Page,
    Thumb, // the notes' scrollbar: its thumb…
    Track, // …and the rest of it
}
const ROWS: [Hot; 5] = [Hot::Now, Hot::Remind, Hot::Skip, Hot::Never, Hot::Page];

struct Dlg {
    hwnd: HWND,
    owner: HWND,
    gfx: Gfx,
    cv: Canvas,
    scale: f64,
    info: Info,
    hot: Option<Hot>,
    press: Option<Hot>,
    tracking: bool,
    size: (i32, i32),
    full: i32,                // the notes' height, all of them
    y: f64,                   // where the notes are scrolled to on screen…
    to: f64,                  // …and where they're gliding to,
    glide: (f64, Instant),    // from where, since when
    grab: Option<(i32, f64)>, // the scrollbar's thumb held: where, and `y` then
    born: Instant,
    remind: usize,
    gh: Option<Bitmap>, // the GitHub mark, in the accent colour
}

thread_local!(static DLG: RefCell<Option<Dlg>> = const { RefCell::new(None) });

fn with<R>(f: impl FnOnce(&mut Dlg) -> R) -> Option<R> {
    DLG.with(|p| p.try_borrow_mut().ok().and_then(|mut g| g.as_mut().map(f)))
}

fn rect(l: i32, t: i32, r: i32, b: i32) -> RECT {
    RECT { left: l, top: t, right: r, bottom: b }
}

fn inside(r: &RECT, x: i32, y: i32) -> bool {
    x >= r.left && x < r.right && y >= r.top && y < r.bottom
}

/// Where the parts start (px): the "you have" line, "What's new", its box and the options beside it.
struct Lay {
    sub: i32,
    label: i32,
    notes: i32,
    opts: i32,
    height: i32,
}

impl Dlg {
    fn px(&self, v: i32) -> i32 {
        (v as f64 * self.scale).round() as i32
    }
    fn width(&self) -> i32 {
        self.size.0
    }

    fn lay(&self) -> Lay {
        let (g, p) = (&self.gfx, |v| self.px(v));
        let sub = p(18) + g.f.big_lh + p(2);
        let label = sub + g.f.lh + p(18);
        let notes = label + g.f.big_lh + p(6);
        Lay { sub, label, notes, opts: notes, height: self.size.1 }
    }

    fn notes_box(&self) -> RECT {
        let l = self.lay();
        rect(self.px(PAD), l.notes, self.width() - self.px(PAD + OPT_W + GAP), l.height - self.px(PAD))
    }

    /// The scrollbar at the notes' right edge (when they scroll), and its thumb, wider while pointed at or held.
    fn track(&self) -> Option<(RECT, RECT)> {
        let max = self.max_scroll();
        if max <= 0 {
            return None;
        }
        let nb = self.notes_box();
        let bh = nb.bottom - nb.top;
        let (track, total) = ((bh - self.px(12)) as f64, (max + bh) as f64);
        let (len, off) = (track * bh as f64 / total, track * self.y.clamp(0.0, max as f64) / total);
        let wide = self.grab.is_some() || self.hot == Some(Hot::Thumb);
        let x = nb.right - self.px(if wide { 10 } else { 8 });
        let thumb = rect(x, nb.top + self.px(6) + off as i32, x + self.px(if wide { 6 } else { 3 }), nb.top + self.px(6) + (off + len) as i32);
        Some((rect(nb.right - self.px(16), nb.top, nb.right, nb.bottom), thumb))
    }

    /// Dragging the thumb to `y`: the notes follow at once, as far along as it is along its track.
    fn drag_to(&mut self, y: i32) {
        let Some((y0, from)) = self.grab else { return };
        let nb = self.notes_box();
        let bh = nb.bottom - nb.top;
        let (track, total) = ((bh - self.px(12)).max(1) as f64, (self.max_scroll() + bh) as f64);
        self.y = (from + (y - y0) as f64 * total / track).clamp(0.0, self.max_scroll() as f64);
        self.to = self.y;
        unsafe { InvalidateRect(self.hwnd, null(), 0) };
    }

    /// Scroll to `t`, gliding there as the file list does.
    fn glide_to(&mut self, t: f64) {
        self.to = t.clamp(0.0, self.max_scroll() as f64);
        self.glide = (self.y, Instant::now());
    }

    /// The wheel (or arrow keys): the system's lines per notch.
    fn wheel(&mut self, delta: i32) {
        let lines = super::with(|u| u.wheel_lines).unwrap_or(3.0);
        self.glide_to(self.to - delta as f64 / 120.0 * lines * self.gfx.f.tabs[2].2 as f64);
    }

    /// A page up (-1) or down (1): the box's height less a line, so one line stays in view.
    fn page(&mut self, dir: f64) {
        let nb = self.notes_box();
        self.glide_to(self.to + dir * (nb.bottom - nb.top - self.gfx.f.tabs[2].2 * 2) as f64);
    }

    /// Something still moves: fading in, or the notes gliding to where they're scrolled.
    fn moving(&self) -> bool {
        self.born.elapsed().as_secs_f64() < FADE || self.y != self.to
    }

    /// One frame: the fade, and the glide (fixed-length, easing out, as the file list's).
    fn step(&mut self) {
        let t = (self.glide.1.elapsed().as_secs_f64() / super::GLIDE).min(1.0);
        let (from, to) = (self.glide.0, self.to);
        self.y = if t >= 1.0 { to } else { from + (to - from) * (1.0 - (1.0 - t) * (1.0 - t)) };
        let a = super::ease_out(self.born.elapsed().as_secs_f64() / FADE);
        unsafe {
            SetLayeredWindowAttributes(self.hwnd, 0, (a * 255.0).round() as u8, LWA_ALPHA);
            InvalidateRect(self.hwnd, null(), 0);
        }
    }

    /// Option `i` in the right-hand column: from the top, but View on GitHub at the bottom, level with the notes' end.
    fn row(&self, i: usize) -> RECT {
        let l = self.lay();
        let top = if i == 4 { l.height - self.px(PAD) - self.px(ROW_H) } else { l.opts + i as i32 * self.px(ROW_H + 2) };
        rect(self.width() - self.px(PAD + OPT_W + 6), top, self.width() - self.px(PAD) + self.px(6), top + self.px(ROW_H))
    }

    /// The ‹ and › around the reminder's time, and the time between them.
    fn stepper(&self) -> (RECT, RECT, RECT) {
        let r = self.row(1);
        let (s, wd) = (self.px(26), self.px(86));
        let right = r.right - self.px(10);
        let y = (r.top + r.bottom) / 2 - s / 2;
        (rect(right - 2 * s - wd, y, right - s - wd, y + s), rect(right - s - wd, y, right - s, y + s), rect(right - s, y, right, y + s))
    }

    fn hit(&self, x: i32, y: i32) -> Option<Hot> {
        if let Some((track, thumb)) = self.track() {
            if inside(&track, x, y) {
                // the thumb: aimed at anywhere across the bar's width
                return Some(if y >= thumb.top && y < thumb.bottom { Hot::Thumb } else { Hot::Track });
            }
        }
        let (less, _, more) = self.stepper();
        if inside(&less, x, y) {
            return Some(Hot::Less);
        }
        if inside(&more, x, y) {
            return Some(Hot::More);
        }
        (0..5).find(|&i| inside(&self.row(i), x, y)).map(|i| ROWS[i])
    }

    /// The notes as items: (is it a bullet, its text).
    fn items(&self) -> Vec<(bool, String)> {
        let n = update::notes(&self.info);
        let n = if n.is_empty() { t("update.no_notes") } else { n };
        n.lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| match l.strip_prefix("• ") {
                Some(r) => (true, r.to_string()),
                None => (false, l.to_string()),
            })
            .collect()
    }

    /// One item laid out (a bullet's text is indented past its dot).
    fn item_text(&self, bullet: bool, s: &str) -> Option<(Text, i32)> {
        let f = &self.gfx.f.tabs[2];
        let indent = if bullet { self.px(20) } else { 0 };
        let b = self.notes_box();
        let inner = (b.right - b.left - self.px(40) - indent) as f32;
        self.gfx.wrapped(&w(s), if bullet { &f.0 } else { &f.1 }, inner).map(|t| (t, indent))
    }

    fn notes_height(&self) -> i32 {
        self.items().iter().filter_map(|(b, s)| self.item_text(*b, s)).map(|(t, _)| metrics(&t).height.ceil() as i32 + self.px(8)).sum()
    }

    fn max_scroll(&self) -> i32 {
        let nb = self.notes_box();
        (self.full - (nb.bottom - nb.top)).max(0)
    }

    /// Do `h`; true when that leaves nothing more to decide (the caller closes the window, which it can't from in here).
    fn act(&mut self, h: Hot) -> bool {
        match h {
            Hot::Now => {
                if self.info.installer.is_empty() {
                    open_url(&self.info.page);
                } else {
                    update::reset();
                    update::install(&self.info);
                    return true; // it carries on by itself: the installer's own window follows
                }
            }
            Hot::Remind => {
                update::remind_in(REMIND[self.remind].0);
                return true;
            }
            Hot::Less | Hot::More => {
                self.remind = if h == Hot::More { (self.remind + 1) % REMIND.len() } else { (self.remind + REMIND.len() - 1) % REMIND.len() };
                let k = self.remind;
                update::set_prefs(|p| p.remind = k);
            }
            Hot::Skip => {
                update::skip(&self.info.version);
                return true;
            }
            Hot::Never => {
                update::set_prefs(|p| p.check = false);
                return true;
            }
            Hot::Page => open_url(&self.info.page),
            Hot::Thumb | Hot::Track => {}
        }
        unsafe { InvalidateRect(self.hwnd, null(), 0) };
        false
    }

    // ---- painting ----

    fn paint(&mut self) {
        if !self.cv.begin() {
            return;
        }
        if self.gh.is_none() {
            self.gh = github_mark(&mut self.cv, theme().accent);
        }
        let th = theme();
        self.cv.clear(th.card);
        let (g, cv, lay) = (&self.gfx, &self.cv, self.lay());
        let (l, lh) = (self.px(PAD), g.f.lh);
        let rad = |v: f64| (v * self.scale) as f32;
        // title: the download mark in green, the version on offer, and what's running
        let d = self.px(30);
        let (bx, by) = (l + d / 2, self.px(18) + (g.f.big_lh + lh + self.px(2)) / 2);
        self.icon(Hot::Now, bx, by, GREEN);
        let tx = l + d + self.px(10);
        put(g, cv, &t("update.title").replace("{v}", &self.info.version), &g.f.big, tx, self.px(18), th.text);
        let mut have = t("update.have").replace("{c}", &update::current());
        if !self.info.date.is_empty() {
            have = format!("{have} - {}", t("update.released").replace("{d}", &self.info.date));
        }
        put(g, cv, &have, &g.f.reg, tx, lay.sub, th.muted);
        // what's new: each change on its own, a green dot before it
        put(g, cv, t("update.whats_new"), &g.f.big, l, lay.label, th.text);
        let nb = self.notes_box();
        cv.rrect(&nb, rad(8.0), Some(th.row), Some(th.line));
        cv.clip(&rect(nb.left + 1, nb.top + 1, nb.right - 1, nb.bottom - 1));
        let mut y = nb.top + self.px(12) - self.y.round() as i32;
        for (bullet, s) in self.items() {
            let Some((tl, indent)) = self.item_text(bullet, &s) else { continue };
            let x = nb.left + self.px(18);
            if bullet {
                cv.circle((x + self.px(5)) as f32, (y + g.f.tabs[2].2 / 2) as f32, rad(3.0), GREEN, 1.0);
            }
            cv.text(&tl, x + indent, y, th.text);
            y += metrics(&tl).height.ceil() as i32 + self.px(8);
        }
        cv.unclip();
        if let Some((_, bar)) = self.track() {
            // a thin bar at the right edge: where the text is
            let held = self.grab.is_some() || self.hot == Some(Hot::Thumb);
            cv.rrect_a(&bar, (bar.right - bar.left) as f32 / 2.0, Some(th.muted), None, if held { 0.9 } else { 0.6 });
        }
        // the options
        let progress = update::progress();
        let tab = &g.f.tabs[2];
        for (i, &h) in ROWS.iter().enumerate() {
            let rc = self.row(i);
            let hot = self.hot == Some(h) || (h == Hot::Remind && matches!(self.hot, Some(Hot::Less | Hot::More)));
            let primary = h == Hot::Now;
            if primary {
                cv.rrect(&rc, rad(8.0), Some(GREEN), None);
                if hot && progress == Progress::Idle {
                    cv.rrect_a(&rc, rad(8.0), Some(ink(GREEN)), None, 0.12);
                }
            } else if hot {
                cv.rrect(&rc, rad(8.0), Some(th.row), None);
            }
            let name = match h {
                Hot::Now => match &progress {
                    Progress::Downloading => t("update.downloading"),
                    Progress::Installing => t("update.installing"),
                    Progress::Failed(e) => t(if e == "cancelled" { "update.cancelled" } else { "update.failed" }),
                    Progress::Idle => t("update.now"),
                },
                Hot::Remind => t("update.remind"),
                Hot::Skip => t("update.skip"),
                Hot::Never => t("update.never"),
                _ => t("update.page"),
            };
            let (cx, cy) = (rc.left + self.px(26), (rc.top + rc.bottom) / 2);
            if h == Hot::Page {
                if let Some(b) = &self.gh {
                    let s = self.px(18);
                    cv.bitmap(b, &rect(cx - s / 2, cy - s / 2, cx + s / 2, cy + s / 2), 1.0);
                }
            } else {
                self.icon(h, cx, cy, if primary { ink(GREEN) } else { th.accent });
            }
            let tx = rc.left + self.px(52);
            let avail = if h == Hot::Remind { self.stepper().0.left - tx - self.px(8) } else { rc.right - tx - self.px(12) };
            if let Some(tl) = g.layout(&w(name), &tab.1, avail as f32, tab.2 as f32) {
                cv.text(&tl, tx, rc.top + (rc.bottom - rc.top - tab.2) / 2, if primary { ink(GREEN) } else { th.text });
            }
            if h == Hot::Remind {
                let (less, mid, more) = self.stepper();
                for (rc, h) in [(less, Hot::Less), (more, Hot::More)] {
                    if self.hot == Some(h) {
                        cv.rrect(&rc, rad(6.0), Some(th.hl), None);
                    }
                    let (cx, cy, s) = ((rc.left + rc.right) as f32 / 2.0, (rc.top + rc.bottom) as f32 / 2.0, rad(3.5));
                    let k = if h == Hot::More { -1.0 } else { 1.0 };
                    cv.lines(&[(cx + k * s / 1.6, cy - s), (cx - k * s / 1.6, cy), (cx + k * s / 1.6, cy + s)], if self.hot == Some(h) { th.text } else { th.muted }, rad(1.6));
                }
                put_mid(g, cv, t(REMIND[self.remind].1), &g.f.semi, &mid, mid.top + (mid.bottom - mid.top - lh) / 2, th.text);
            }
        }
        super::frame(&self.cv, self.hwnd, self.scale);
        self.cv.end();
    }

    /// Option `h`'s icon, centred at (cx, cy).
    fn icon(&self, h: Hot, cx: i32, cy: i32, c: u32) {
        let (cv, k) = (&self.cv, self.scale as f32);
        let (x, y, wd) = (cx as f32, cy as f32, 1.7 * k);
        match h {
            // down into a tray
            Hot::Now => {
                cv.lines(&[(x, y - 7.0 * k), (x, y + 3.0 * k)], c, wd);
                cv.lines(&[(x - 4.0 * k, y - 1.0 * k), (x, y + 3.0 * k), (x + 4.0 * k, y - 1.0 * k)], c, wd);
                cv.lines(&[(x - 6.0 * k, y + 7.0 * k), (x + 6.0 * k, y + 7.0 * k)], c, wd);
            }
            // a clock
            Hot::Remind | Hot::Less | Hot::More => {
                cv.circle_line(x, y, 8.0 * k, c, wd);
                cv.lines(&[(x, y - 4.5 * k), (x, y), (x + 3.5 * k, y + 2.0 * k)], c, wd);
            }
            // on to the one after
            Hot::Skip => {
                cv.lines(&[(x - 6.0 * k, y - 5.0 * k), (x - 1.0 * k, y), (x - 6.0 * k, y + 5.0 * k)], c, wd);
                cv.lines(&[(x + 1.0 * k, y - 5.0 * k), (x + 6.0 * k, y), (x + 1.0 * k, y + 5.0 * k)], c, wd);
            }
            // a circle struck through
            Hot::Never => {
                cv.circle_line(x, y, 8.0 * k, c, wd);
                cv.lines(&[(x - 5.7 * k, y - 5.7 * k), (x + 5.7 * k, y + 5.7 * k)], c, wd);
            }
            Hot::Page | Hot::Thumb | Hot::Track => {}
        }
    }
}

/// The GitHub mark (icons/github.png, white on clear) as a bitmap tinted `c`.
fn github_mark(cv: &mut Canvas, c: u32) -> Option<Bitmap> {
    let mut r = png::Decoder::new(&include_bytes!("../icons/github.png")[..]).read_info().ok()?;
    let mut buf = vec![0; r.output_buffer_size()];
    let info = r.next_frame(&mut buf).ok()?;
    let (cr, cg, cb) = ((c >> 16) & 0xff, (c >> 8) & 0xff, c & 0xff);
    let px: Vec<u8> = buf
        .chunks_exact(4)
        .flat_map(|p| {
            let a = p[3] as u32;
            [(cb * a / 255) as u8, (cg * a / 255) as u8, (cr * a / 255) as u8, p[3]]
        })
        .collect();
    cv.make_bitmap(&px, info.width as i32, info.height as i32)
}

fn open_url(url: &str) {
    if url.starts_with("https://") {
        unsafe { ShellExecuteW(null_mut(), wz("open").as_ptr(), wz(url).as_ptr(), null(), null(), 1) };
    }
}

/// An action that leaves nothing more to decide: the window goes and the strip loses its icon.
fn finish() {
    close();
    super::with(|u| {
        u.layout();
        u.invalidate();
    });
}

/// The update window, in the middle of `owner`'s screen, for the release on offer.
pub fn open(owner: HWND) {
    close();
    let Some(info) = update::pending() else { return };
    static CLASS: std::sync::Once = std::sync::Once::new();
    let class = wz("MosaicUpdate");
    unsafe {
        CLASS.call_once(|| {
            let mut wc: WNDCLASSEXW = std::mem::zeroed();
            wc.cbSize = std::mem::size_of::<WNDCLASSEXW>() as u32;
            wc.style = CS_DROPSHADOW;
            wc.hInstance = GetModuleHandleW(null());
            wc.hCursor = LoadCursorW(null_mut(), IDC_ARROW);
            wc.lpfnWndProc = Some(proc_);
            wc.lpszClassName = class.as_ptr();
            RegisterClassExW(&wc);
        });
        let scale = GetDpiForWindow(owner) as f64 / 96.0;
        let Ok(gfx) = Gfx::new(scale, crate::i18n::rtl()) else { return };
        let hwnd = CreateWindowExW(WS_EX_LAYERED, class.as_ptr(), wz("Mosaic").as_ptr(), WS_POPUP, 0, 0, 1, 1, owner, null_mut(), GetModuleHandleW(null()), null());
        if hwnd.is_null() {
            return;
        }
        SetLayeredWindowAttributes(hwnd, 0, 0, LWA_ALPHA); // fades in (`step`)
        let remind = update::prefs().remind.min(REMIND.len() - 1);
        let mut mi: MONITORINFO = std::mem::zeroed();
        mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        GetMonitorInfoW(MonitorFromWindow(owner, MONITOR_DEFAULTTONEAREST), &mut mi);
        let wa = mi.rcWork;
        let px = |v: i32| (v as f64 * scale).round() as i32;
        let (w, h) = (px(MAX_W).min(wa.right - wa.left - px(64)), px(MAX_H).min(wa.bottom - wa.top - px(64)));
        let now = Instant::now();
        let mut d = Dlg {
            hwnd,
            owner,
            cv: Canvas::new(hwnd, &gfx),
            gfx,
            scale,
            info,
            hot: None,
            press: None,
            tracking: false,
            size: (w, h),
            full: 0,
            y: 0.0,
            to: 0.0,
            glide: (0.0, now),
            grab: None,
            born: now,
            remind,
            gh: None,
        };
        d.full = d.notes_height() + d.px(20);
        SetWindowPos(hwnd, null_mut(), wa.left + (wa.right - wa.left - w) / 2, wa.top + (wa.bottom - wa.top - h) / 2, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
        let round: u32 = 2; // DWMWCP_ROUND
        DwmSetWindowAttribute(hwnd, 33, &round as *const _ as *const std::ffi::c_void, 4);
        let dark: BOOL = theme().dark as i32;
        DwmSetWindowAttribute(hwnd, 20, &dark as *const _ as *const std::ffi::c_void, 4);
        super::outline(hwnd);
        DLG.with(|c| *c.borrow_mut() = Some(d));
        EnableWindow(owner, 0);
        ShowWindow(hwnd, SW_SHOW);
        SetFocus(hwnd);
        SetTimer(hwnd, 1, 300, None);
    }
}

fn close() {
    let Some(p) = DLG.with(|c| c.try_borrow_mut().ok().and_then(|mut c| c.take())) else { return };
    unsafe {
        EnableWindow(p.owner, 1);
        SetForegroundWindow(p.owner);
        DestroyWindow(p.hwnd);
    }
}

/// Closed by a click outside it.
pub fn dismiss() {
    close();
}

pub fn hwnd() -> Option<HWND> {
    with(|p| p.hwnd)
}

/// Whether the window has a frame to draw (see [`Dlg::moving`]).
pub fn moving() -> bool {
    with(|p| p.moving()).unwrap_or(false)
}

/// One frame of its motion.
pub fn step() {
    with(|p| p.step());
}

unsafe extern "system" fn proc_(h: HWND, m: u32, wp: WPARAM, l: LPARAM) -> LRESULT {
    match m {
        WM_ERASEBKGND => return 1,
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            BeginPaint(h, &mut ps);
            with(|p| p.paint());
            EndPaint(h, &ps);
            return 0;
        }
        WM_TIMER => {
            if update::progress() != Progress::Idle {
                InvalidateRect(h, null(), 0);
            }
            return 0;
        }
        WM_NCHITTEST => {
            // dragged by its title
            let mut pt = POINT { x: (l & 0xffff) as i16 as i32, y: ((l >> 16) & 0xffff) as i16 as i32 };
            ScreenToClient(h, &mut pt);
            let title = with(|p| pt.y < p.lay().sub + p.gfx.f.lh).unwrap_or(false);
            return if title { HTCAPTION as LRESULT } else { HTCLIENT as LRESULT };
        }
        WM_MOUSEMOVE => {
            let (x, y) = xy(l);
            with(|p| {
                if p.grab.is_some() {
                    p.drag_to(y);
                    return;
                }
                let hot = p.hit(x, y);
                if hot != p.hot {
                    p.hot = hot;
                    InvalidateRect(h, null(), 0);
                }
                if !p.tracking {
                    p.tracking = true;
                    let mut t = TRACKMOUSEEVENT { cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: h, dwHoverTime: 0 };
                    TrackMouseEvent(&mut t);
                }
            });
            return 0;
        }
        WM_MOUSELEAVE => {
            with(|p| {
                p.tracking = false;
                p.hot = None;
                InvalidateRect(h, null(), 0);
            });
            return 0;
        }
        WM_MOUSEWHEEL => {
            let d = (wp >> 16) as i16 as i32;
            with(|p| p.wheel(d)); // glides there (`step`)
            return 0;
        }
        WM_LBUTTONDOWN => {
            let (x, y) = xy(l);
            with(|p| match p.hit(x, y) {
                Some(Hot::Track) => {
                    let thumb = p.track().map_or(0, |t| t.1.top);
                    p.page(if y < thumb { -1.0 } else { 1.0 });
                }
                Some(Hot::Thumb) => {
                    p.grab = Some((y, p.y));
                    SetCapture(h);
                    InvalidateRect(h, null(), 0);
                }
                hot => p.press = hot,
            });
            return 0;
        }
        WM_LBUTTONUP => {
            let (x, y) = xy(l);
            if with(|p| p.grab.take().is_some()) == Some(true) {
                ReleaseCapture();
                InvalidateRect(h, null(), 0);
                return 0;
            }
            if let Some(Some(k)) = with(|p| p.press.take().filter(|&b| p.hit(x, y) == Some(b))) {
                if with(|p| p.act(k)) == Some(true) {
                    finish();
                }
            }
            return 0;
        }
        WM_KEYDOWN => {
            match wp as u16 {
                VK_ESCAPE => close(),
                VK_UP | VK_DOWN => _ = with(|p| p.wheel(if wp as u16 == VK_UP { 120 } else { -120 })),
                VK_PRIOR | VK_NEXT => _ = with(|p| p.page(if wp as u16 == VK_PRIOR { -1.0 } else { 1.0 })),
                VK_HOME | VK_END => _ = with(|p| p.glide_to(if wp as u16 == VK_HOME { 0.0 } else { f64::MAX })),
                VK_RETURN => {
                    if with(|p| p.act(Hot::Now)) == Some(true) {
                        finish();
                    }
                }
                _ => {}
            }
            return 0;
        }
        WM_ACTIVATE if wp & 0xffff == WA_INACTIVE as usize && !super::owns(h, l as HWND) => {
            close(); // a click outside (another window, another app): gone, as a menu
            return 0;
        }
        WM_CLOSE => {
            close();
            return 0;
        }
        _ => {}
    }
    DefWindowProcW(h, m, wp, l)
}
