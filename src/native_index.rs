//! Tools > Search index…: what the content index is, how it's doing (up to date, or building), how big it is (a bar:
//! what's in use, and what deleted files' entries still hold until it's freed), how many files it has and where it
//! lives, with a button to open that place, and one to scan the drives again from scratch (file names, sizes and
//! dates: a list gone wrong, as one kept by an older version could be).

use std::cell::RefCell;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{BOOL, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute;
use windows_sys::Win32::Graphics::Gdi::{BeginPaint, EndPaint, InvalidateRect, ScreenToClient, PAINTSTRUCT};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::WM_MOUSELEAVE;
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, SetFocus, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT, VK_ESCAPE, VK_RETURN};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::gfx::{Canvas, Gfx};
use super::{fmt_size, put, put_mid, t, theme, wz, xy};

const W: i32 = 440; // CSS px
const PAD: i32 = 24;
const ICON: i32 = 40; // the header's icon tile

#[derive(Clone, Copy, PartialEq)]
enum Hot {
    Rebuild,
    Open,
    Close,
}

struct Dialog {
    hwnd: HWND,
    owner: HWND,
    gfx: Gfx,
    cv: Canvas,
    scale: f64,
    intro_h: i32, // the explanation's height, wrapped (px)
    hot: Option<Hot>,
    press: Option<Hot>,
    asking: bool,                  // Rebuild clicked: the body asks first, and the buttons are Cancel and Rebuild
    rebuilt: Option<&'static str>, // once Rebuild was confirmed: what came of it, shown on the button
    tracking: bool,
}

thread_local!(static DIALOG: RefCell<Option<Dialog>> = const { RefCell::new(None) });

fn with<R>(f: impl FnOnce(&mut Dialog) -> R) -> Option<R> {
    DIALOG.with(|p| p.try_borrow_mut().ok().and_then(|mut g| g.as_mut().map(f)))
}

/// What the dialog shows, from the last status poll: (building as (done, all), size, files, deleted files' entries).
fn stats() -> (Option<(usize, usize)>, u64, u64, u64) {
    super::with(|u| (crate::content_progress(u.content_done, u.content_total).map(|(d, a, _)| (d, a)), u.content_bytes, u.content_docs, u.content_deleted)).unwrap_or_default()
}

impl Dialog {
    fn px(&self, v: i32) -> i32 {
        (v as f64 * self.scale).round() as i32
    }
    /// Where each part starts (px): the explanation, the size section, the rows, the footer's rule.
    fn layout(&self) -> (i32, i32, i32, i32) {
        let intro = self.px(22 + ICON + 18);
        let size = intro + self.intro_h + self.px(22);
        let rows = size + self.px(86);
        let foot = rows + self.px(2 * 50 + 12);
        (intro, size, rows, foot)
    }
    fn height(&self) -> i32 {
        self.layout().3 + self.px(PAD + 34 + PAD - 4)
    }
    /// Rebuild, at the footer's left.
    fn rebuild_button(&self) -> RECT {
        let (_, close) = self.buttons();
        let w = self.gfx.width(t(self.rebuilt.unwrap_or("index.rebuild")), &self.gfx.f.reg) + self.px(32);
        RECT { left: self.px(PAD), right: self.px(PAD) + w, ..close }
    }
    /// The footer's two buttons on the right: Open location and Close, or while asking, Cancel and Rebuild.
    fn labels(&self) -> (&'static str, &'static str) {
        if self.asking {
            ("theme.cancel", "index.rebuild")
        } else {
            ("index.open", "index.close")
        }
    }
    fn buttons(&self) -> (RECT, RECT) {
        let mut c: RECT = unsafe { std::mem::zeroed() };
        unsafe { GetClientRect(self.hwnd, &mut c) };
        let (a, b) = self.labels();
        let (cw, ow, bh) = ((self.gfx.width(t(b), &self.gfx.f.semi) + self.px(44)).max(self.px(96)), self.gfx.width(t(a), &self.gfx.f.reg) + self.px(44), self.px(34));
        let (y, x) = (c.bottom - self.px(PAD) - bh, c.right - self.px(PAD));
        let close = RECT { left: x - cw, top: y, right: x, bottom: y + bh };
        let open = RECT { left: close.left - self.px(10) - ow, right: close.left - self.px(10), ..close };
        (open, close)
    }
    fn hit(&self, x: i32, y: i32) -> Option<Hot> {
        let inside = |r: &RECT| x >= r.left && x < r.right && y >= r.top && y < r.bottom;
        let (o, c) = self.buttons();
        if !self.asking && self.rebuilt.is_none() && inside(&self.rebuild_button()) {
            Some(Hot::Rebuild)
        } else if inside(&o) {
            Some(Hot::Open)
        } else if inside(&c) {
            Some(Hot::Close)
        } else {
            None
        }
    }

    fn paint(&mut self) {
        if !self.cv.begin() {
            return;
        }
        let (g, cv, s, lh) = (&self.gfx, &self.cv, self.scale, self.gfx.f.lh);
        let px = |v: i32| (v as f64 * s).round() as i32;
        let pf = |v: f64| (v * s) as f32;
        let th = theme();
        let mut c: RECT = unsafe { std::mem::zeroed() };
        unsafe { GetClientRect(self.hwnd, &mut c) };
        let (l, r) = (px(PAD), c.right - px(PAD));
        let (building, bytes, docs, deleted) = stats();
        let (intro, size, rows, foot) = self.layout();
        cv.clear(th.card);

        // header: the icon (a magnifier over a page), the title, and how it's doing under it
        let tile = RECT { left: l, top: px(22), right: l + px(ICON), bottom: px(22 + ICON) };
        cv.rrect_a(&tile, pf(10.0), Some(th.accent), None, 0.16);
        let (tx, ty) = (tile.left as f32, tile.top as f32);
        cv.rrect(&RECT { left: tile.left + px(10), top: tile.top + px(8), right: tile.left + px(26), bottom: tile.top + px(30) }, pf(2.5), None, Some(th.accent));
        for k in 0..3 {
            let y = ty + pf(14.0 + 4.0 * k as f64);
            cv.lines(&[(tx + pf(14.0), y), (tx + pf(if k == 2 { 18.0 } else { 22.0 }), y)], th.accent, pf(1.4));
        }
        cv.circle(tx + pf(26.0), ty + pf(25.0), pf(6.5), th.card, 1.0);
        cv.circle_line(tx + pf(26.0), ty + pf(25.0), pf(5.0), th.accent, pf(1.8));
        cv.lines(&[(tx + pf(29.8), ty + pf(28.8)), (tx + pf(33.0), ty + pf(32.0))], th.accent, pf(2.2));
        let hx = tile.right + px(14);
        if let Some(tl) = g.layout(&super::w(t("menu.index")), &g.f.big, (r - hx) as f32, g.f.big_lh as f32) {
            cv.text(&tl, hx, tile.top - px(1), th.text);
        }
        let (status, dot) = match building {
            Some((d, a)) => (t("index.building").replace("{done}", &super::with(|u| u.num(d)).unwrap_or_default()).replace("{all}", &super::with(|u| u.num(a)).unwrap_or_default()), th.accent),
            None if bytes == 0 => (t("index.none").into(), th.muted),
            None => (t("index.ready").into(), 0x2ea043),
        };
        let sy = tile.top + g.f.big_lh + px(3);
        cv.circle((hx + px(4)) as f32, (sy + lh / 2) as f32, pf(4.0), dot, 1.0);
        put(g, cv, &status, &g.f.reg, hx + px(14), sy, th.muted);

        // what it is
        if let Some(tl) = g.wrapped(&super::w(t("index.intro")), &g.f.reg, (r - l) as f32) {
            cv.text(&tl, l, intro, th.text);
        }

        // size: the number, a bar (in use, then what deleted files' entries hold until freed), its legend; while
        // building, the bar is the pass's progress instead
        put(g, cv, t("index.size"), &g.f.semi, l, size, th.text);
        let total = fmt_size(bytes as i64);
        put(g, cv, &total, &g.f.semi, r - g.width(&total, &g.f.semi), size, th.text);
        let bar = RECT { left: l, top: size + lh + px(10), right: r, bottom: size + lh + px(20) };
        cv.rrect(&bar, pf(5.0), Some(th.hl), None);
        let freeable = if docs + deleted > 0 { (bytes as f64 * deleted as f64 / (docs + deleted) as f64) as u64 } else { 0 };
        let share = |part: f64| bar.left + ((bar.right - bar.left) as f64 * part.clamp(0.0, 1.0)).round() as i32;
        let ly = bar.bottom + px(10);
        match building {
            Some((d, a)) => {
                let x = share(d as f64 / a.max(1) as f64);
                if x > bar.left {
                    cv.rrect(&RECT { right: x.max(bar.left + px(10)), ..bar }, pf(5.0), Some(th.accent), None);
                }
                let pct = format!("{}%", d * 100 / a.max(1));
                put(g, cv, &pct, &g.f.small, l, ly, th.muted);
            }
            None if bytes > 0 => {
                let used = share(1.0 - freeable as f64 / bytes as f64);
                cv.rrect(&RECT { right: bar.right, ..bar }, pf(5.0), Some(th.accent), None);
                if used < bar.right {
                    cv.rrect_a(&RECT { left: used, ..bar }, pf(5.0), Some(th.card), None, 1.0);
                    cv.rrect_a(&RECT { left: used + px(2), ..bar }, pf(5.0), Some(th.accent), None, 0.35);
                }
                // the legend: a swatch and a label each
                let mut x = l;
                for (label, n, a) in [(t("index.in_use"), bytes - freeable, 1.0), (t("index.to_free"), freeable, 0.35)] {
                    cv.rrect_a(&RECT { left: x, top: ly + px(4), right: x + px(10), bottom: ly + px(14) }, pf(3.0), Some(th.accent), None, a);
                    x += px(16) + put(g, cv, &format!("{label}  {}", fmt_size(n as i64)), &g.f.small, x + px(16), ly, th.muted) + px(18);
                }
            }
            None => {}
        }

        // rows: files indexed, and where it lives
        cv.fill(&RECT { left: l, top: rows - px(1), right: r, bottom: rows }, th.line, 1.0);
        let row = |i: i32| rows + px(12 + 50 * i);
        // a page
        let (ix, iy) = (l as f32, row(0) as f32);
        cv.rrect(&RECT { left: l + px(3), top: row(0) + px(1), right: l + px(17), bottom: row(0) + px(19) }, pf(2.0), None, Some(th.muted));
        for k in 0..3 {
            let y = iy + pf(6.0 + 4.0 * k as f64);
            cv.lines(&[(ix + pf(6.5), y), (ix + pf(if k == 2 { 10.5 } else { 13.5 }), y)], th.muted, pf(1.2));
        }
        put(g, cv, t("index.files"), &g.f.semi, l + px(30), row(0), th.text);
        let n = super::with(|u| u.num(docs as usize)).unwrap_or_default();
        put(g, cv, &n, &g.f.reg, r - g.width(&n, &g.f.reg), row(0), th.text);
        // a folder
        let (fx, fy) = (l as f32, row(1) as f32);
        cv.lines(
            &[(fx + pf(2.0), fy + pf(17.0)), (fx + pf(2.0), fy + pf(3.0)), (fx + pf(7.5), fy + pf(3.0)), (fx + pf(9.5), fy + pf(5.5)), (fx + pf(18.0), fy + pf(5.5)), (fx + pf(18.0), fy + pf(17.0)), (fx + pf(2.0), fy + pf(17.0))],
            th.muted,
            pf(1.3),
        );
        put(g, cv, t("index.location"), &g.f.semi, l + px(30), row(1), th.text);
        put(g, cv, &crate::contentindex::location().to_string_lossy(), &g.f.small, l + px(30), row(1) + lh, th.muted);

        // Rebuild asks first, over the body: what it's for, and about how long search stops
        if self.asking {
            cv.fill(&RECT { left: 0, top: intro - px(4), right: c.right, bottom: foot }, th.card, 1.0);
            let mut y = intro;
            for (text, f, col) in [(t("index.rebuild_title").to_string(), &g.f.semi, th.text), (t("index.rebuild_ask").to_string(), &g.f.reg, th.text), (eta(), &g.f.reg, th.muted)] {
                if let Some(tl) = g.wrapped(&super::w(&text), f, (r - l) as f32) {
                    cv.text(&tl, l, y, col);
                    y += super::gfx::metrics(&tl).height.ceil() as i32 + px(12);
                }
            }
        }

        // footer: a rule, then Rebuild (once confirmed, what came of it), Open location and Close; while asking, Cancel
        // and Rebuild
        let (open, close) = self.buttons();
        let (a, b) = self.labels();
        cv.fill(&RECT { left: 0, top: foot, right: c.right, bottom: foot + 1 }, th.line, 1.0);
        let by = |b: &RECT| b.top + (b.bottom - b.top - lh) / 2;
        if !self.asking {
            let rb = self.rebuild_button();
            cv.rrect(&rb, pf(6.0), Some(if self.hot == Some(Hot::Rebuild) { th.hl } else { th.card }), Some(th.line));
            put_mid(g, cv, t(self.rebuilt.unwrap_or("index.rebuild")), &g.f.reg, &rb, by(&rb), if self.rebuilt.is_some() { th.muted } else { th.text });
        }
        cv.rrect(&open, pf(6.0), Some(if self.hot == Some(Hot::Open) { th.hl } else { th.card }), Some(th.line));
        put_mid(g, cv, t(a), &g.f.reg, &open, by(&open), th.text);
        cv.rrect(&close, pf(6.0), Some(th.accent), None);
        if self.hot == Some(Hot::Close) {
            cv.rrect_a(&close, pf(6.0), Some(super::themes::ink(th.accent)), None, 0.12);
        }
        put_mid(g, cv, t(b), &g.f.semi, &close, by(&close), super::themes::ink(th.accent));
        super::frame(cv, self.hwnd, s);
        self.cv.end();
    }
}

/// About how long search stops for a rebuild (the service restarting, then the drives read again), from how many files
/// the index holds: 13-45 s measured for 3.5 million, so 5 s and 10 s per million, rounded up.
fn eta() -> String {
    let s = 5 + super::with(|u| u.files).unwrap_or(0) / 100_000;
    let time = if s < 60 { t("index.sec").replace("{n}", &s.next_multiple_of(5).to_string()) } else { t("index.min").replace("{n}", &s.div_ceil(60).to_string()) };
    t("index.rebuild_eta").replace("{time}", &time)
}

/// Rebuild confirmed: the service asked, and what came of it shown on the button.
fn rebuild(h: HWND) {
    let said = match crate::infrastructure::service::client::ServiceClient.rebuild() {
        Ok(()) => "index.rebuilding",
        Err(m) if m == crate::application::ipc::REBUILD_SOON => "index.rebuild_soon",
        Err(_) => "index.rebuild_failed",
    };
    with(|p| (p.rebuilt, p.asking, p.hot) = (Some(said), false, None));
    unsafe { InvalidateRect(h, null(), 0) };
}

/// Rebuild asked about, or the question dropped.
fn ask(h: HWND, on: bool) {
    with(|p| (p.asking, p.hot) = (on, None));
    unsafe { InvalidateRect(h, null(), 0) };
}

/// The dialog, over `owner` (which waits, disabled, until it closes).
pub fn open(owner: HWND) {
    if with(|p| unsafe { SetForegroundWindow(p.hwnd) }).is_some() {
        return;
    }
    static CLASS: std::sync::Once = std::sync::Once::new();
    let class = wz("MosaicIndex");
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
        let w = (W as f64 * scale).round() as i32;
        let intro_h = gfx.wrapped(&super::w(t("index.intro")), &gfx.f.reg, (w - 2 * (PAD as f64 * scale).round() as i32) as f32).map_or(0, |t| super::gfx::metrics(&t).height.ceil() as i32);
        let hwnd = CreateWindowExW(0, class.as_ptr(), wz(t("menu.index")).as_ptr(), WS_POPUP, 0, 0, w, 100, owner, null_mut(), GetModuleHandleW(null()), null());
        if hwnd.is_null() {
            return;
        }
        let mut d = Dialog { hwnd, owner, cv: Canvas::new(hwnd, &gfx), gfx, scale, intro_h, hot: None, press: None, asking: false, rebuilt: None, tracking: false };
        let h = d.height();
        let mut o: RECT = std::mem::zeroed();
        GetWindowRect(owner, &mut o);
        SetWindowPos(hwnd, null_mut(), o.left + (o.right - o.left - w) / 2, o.top + ((o.bottom - o.top - h) / 2).max(0), w, h, SWP_NOZORDER | SWP_NOACTIVATE);
        d.cv = Canvas::new(hwnd, &d.gfx); // sized for the window's height
        let round: u32 = 2; // DWMWCP_ROUND
        DwmSetWindowAttribute(hwnd, 33, &round as *const _ as *const std::ffi::c_void, 4);
        let dark: BOOL = theme().dark as i32;
        DwmSetWindowAttribute(hwnd, 20, &dark as *const _ as *const std::ffi::c_void, 4);
        super::outline(hwnd);
        DIALOG.with(|c| *c.borrow_mut() = Some(d));
        EnableWindow(owner, 0);
        ShowWindow(hwnd, SW_SHOW);
        SetFocus(hwnd);
    }
}

/// Closed by a click on the window behind it.
pub fn dismiss() {
    close();
}

fn close() {
    let Some(p) = DIALOG.with(|c| c.borrow_mut().take()) else { return };
    unsafe {
        EnableWindow(p.owner, 1);
        SetForegroundWindow(p.owner);
        DestroyWindow(p.hwnd);
    }
}

/// Repaint: new numbers from the status poll, or the app's colours changed.
pub fn refresh() {
    with(|p| unsafe {
        let dark: BOOL = theme().dark as i32;
        DwmSetWindowAttribute(p.hwnd, 20, &dark as *const _ as *const std::ffi::c_void, 4);
        InvalidateRect(p.hwnd, null(), 0)
    });
}

pub fn hwnd() -> Option<HWND> {
    with(|p| p.hwnd)
}

/// Explorer at the index's folder, selected in its parent: the folder itself is the service's and the
/// administrators' alone, and Explorer's offer to "get access" to it would open it to this user for good.
fn open_location() {
    let index = crate::contentindex::location();
    if let Some(mosaic) = index.parent() {
        crate::shell::reveal(&mosaic.to_string_lossy());
    }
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
        WM_NCHITTEST => {
            // dragged by its header
            let mut pt = POINT { x: (l & 0xffff) as i16 as i32, y: ((l >> 16) & 0xffff) as i16 as i32 };
            ScreenToClient(h, &mut pt);
            let title = with(|p| pt.y < p.px(22 + ICON + 8)).unwrap_or(false);
            return if title { HTCAPTION as LRESULT } else { HTCLIENT as LRESULT };
        }
        WM_MOUSEMOVE => {
            let (x, y) = xy(l);
            with(|p| {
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
        WM_LBUTTONDOWN => {
            let (x, y) = xy(l);
            with(|p| p.press = p.hit(x, y));
            return 0;
        }
        WM_LBUTTONUP => {
            let (x, y) = xy(l);
            let asking = with(|p| p.asking).unwrap_or(false);
            match with(|p| p.press.take().filter(|&b| p.hit(x, y) == Some(b))).flatten() {
                Some(Hot::Rebuild) => ask(h, true),
                Some(Hot::Open) if asking => ask(h, false),
                Some(Hot::Close) if asking => rebuild(h),
                Some(Hot::Open) => open_location(),
                Some(Hot::Close) => close(),
                None => {}
            }
            return 0;
        }
        WM_KEYDOWN => {
            if matches!(wp as u16, VK_ESCAPE | VK_RETURN) {
                if with(|p| p.asking) == Some(true) {
                    ask(h, false); // Esc or Enter while asking: back, never a rebuild by a stray key
                } else {
                    close();
                }
            }
            return 0;
        }
        WM_ACTIVATE if wp & 0xffff == WA_INACTIVE as usize && !super::owns(h, l as HWND) => {
            close(); // a click outside: gone, as a menu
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
