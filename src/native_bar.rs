//! Right-click the status bar > Customize status bar…: each of its buttons a row (shown or not, as its icon, its name
//! or both), dragged up or down to move it, or past the other side's heading to put it that side of the status text;
//! the space between buttons and inside them. Every change shows on the status bar at once.

use std::cell::RefCell;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{BOOL, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute;
use windows_sys::Win32::Graphics::Gdi::{BeginPaint, EndPaint, InvalidateRect, ScreenToClient, PAINTSTRUCT};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::WM_MOUSELEAVE;
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, ReleaseCapture, SetCapture, SetFocus, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT, VK_ESCAPE, VK_RETURN};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::gfx::{Canvas, Gfx};
use super::{bar_default, bar_icon, bar_icon_of, bar_modes, bar_name, put, put_mid, t, theme, wz, xy, BarItem};

const W: i32 = 520; // CSS px
const PAD: i32 = 24;
const TOP: i32 = 84; // where the rows start
const ROW: i32 = 32;
const MODE_W: i32 = 56; // each of Icon | Text | Both

#[derive(Clone, Copy, PartialEq)]
enum Hot {
    Row(usize),
    Check(usize),
    Mode(usize, u8),
    Step(bool, i32), // spacing (false) or padding, one less or more
    Reset,
    Done,
}

/// A row: a side's heading (true: the right's), or a button (its place in the status bar's list).
#[derive(Clone, Copy, PartialEq)]
enum Line {
    Side(bool),
    Item(usize),
}

struct Dialog {
    hwnd: HWND,
    owner: HWND,
    gfx: Gfx,
    cv: Canvas,
    scale: f64,
    hot: Option<Hot>,
    press: Option<(Hot, i32)>, // what the button went down on, and at what y
    drag: Option<(usize, i32)>, // a row being dragged, and where the cursor is (y)
    tracking: bool,
}

thread_local!(static DIALOG: RefCell<Option<Dialog>> = const { RefCell::new(None) });

fn with<R>(f: impl FnOnce(&mut Dialog) -> R) -> Option<R> {
    DIALOG.with(|p| p.try_borrow_mut().ok().and_then(|mut g| g.as_mut().map(f)))
}

fn bar() -> (Vec<BarItem>, i32, i32) {
    super::with(|u| (u.bar.clone(), u.bar_gap, u.bar_pad)).unwrap_or_default()
}

/// The rows: the left side's heading and buttons, then the right's.
fn lines(bar: &[BarItem]) -> Vec<Line> {
    let mut v = vec![Line::Side(false)];
    v.extend((0..bar.len()).filter(|&i| !bar[i].right).map(Line::Item));
    v.push(Line::Side(true));
    v.extend((0..bar.len()).filter(|&i| bar[i].right).map(Line::Item));
    v
}

/// The status bar changed by `f`, shown and kept.
fn apply(f: impl FnOnce(&mut Vec<BarItem>, &mut i32, &mut i32)) {
    super::with(|u| {
        f(&mut u.bar, &mut u.bar_gap, &mut u.bar_pad);
        u.layout();
        u.invalidate_all();
        u.save_settings();
    });
    with(|d| unsafe { InvalidateRect(d.hwnd, null(), 0) });
}

/// Row `from` dropped before row `slot`: the buttons in their new order, each on the side whose heading is above it.
fn drop_at(from: usize, slot: usize) {
    apply(|bar, _, _| {
        let mut ls = lines(bar);
        let it = ls.remove(from);
        ls.insert((if slot > from { slot - 1 } else { slot }).clamp(1, ls.len()), it);
        let mut right = false;
        let mut out = Vec::new();
        for l in ls {
            match l {
                Line::Side(r) => right = r,
                Line::Item(i) => out.push(BarItem { right, ..bar[i] }),
            }
        }
        *bar = out;
    });
}

impl Dialog {
    fn px(&self, v: i32) -> i32 {
        (v as f64 * self.scale).round() as i32
    }
    fn width(&self) -> i32 {
        let mut c: RECT = unsafe { std::mem::zeroed() };
        unsafe { GetClientRect(self.hwnd, &mut c) };
        c.right
    }
    /// Where the steppers' row and the footer's rule are (px), for `n` rows.
    fn layout(&self, n: usize) -> (i32, i32) {
        let steps = self.px(TOP + ROW * n as i32 + 14);
        (steps, steps + self.px(30 + 18))
    }
    fn height(&self, n: usize) -> i32 {
        self.layout(n).1 + self.px(PAD + 34 + PAD - 4)
    }
    fn row_y(&self, i: usize) -> i32 {
        self.px(TOP + ROW * i as i32)
    }
    /// A row's check box, and its Icon | Text | Both.
    fn check(&self, i: usize) -> RECT {
        let (l, y) = (self.px(PAD + 20), self.row_y(i) + self.px((ROW - 16) / 2));
        RECT { left: l, top: y, right: l + self.px(16), bottom: y + self.px(16) }
    }
    fn mode(&self, i: usize, m: u8) -> RECT {
        let r = self.width() - self.px(PAD) - self.px(MODE_W) * (2 - m as i32);
        let y = self.row_y(i) + self.px((ROW - 24) / 2);
        RECT { left: r - self.px(MODE_W), top: y, right: r, bottom: y + self.px(24) }
    }
    /// The steppers: spacing's [−] [+] (false) or padding's; the value between them.
    fn step(&self, pad: bool, d: i32, steps: i32) -> RECT {
        let x = self.px(if pad { PAD + 250 } else { PAD }) + self.px(90) + if d > 0 { self.px(26 + 40) } else { 0 };
        RECT { left: x, top: steps + self.px(2), right: x + self.px(26), bottom: steps + self.px(28) }
    }
    fn buttons(&self) -> (RECT, RECT) {
        let mut c: RECT = unsafe { std::mem::zeroed() };
        unsafe { GetClientRect(self.hwnd, &mut c) };
        let g = &self.gfx;
        let (rw, dw, bh) = (g.width(t("bar.defaults"), &g.f.reg) + self.px(36), (g.width(t("bar.done"), &g.f.semi) + self.px(44)).max(self.px(96)), self.px(34));
        let y = c.bottom - self.px(PAD) - bh;
        let reset = RECT { left: self.px(PAD), top: y, right: self.px(PAD) + rw, bottom: y + bh };
        let done = RECT { left: c.right - self.px(PAD) - dw, top: y, right: c.right - self.px(PAD), bottom: y + bh };
        (reset, done)
    }
    fn hit(&self, x: i32, y: i32) -> Option<Hot> {
        let inside = |r: &RECT| x >= r.left && x < r.right && y >= r.top && y < r.bottom;
        let (bar, _, _) = bar();
        let ls = lines(&bar);
        let (steps, _) = self.layout(ls.len());
        let (reset, done) = self.buttons();
        if inside(&reset) {
            return Some(Hot::Reset);
        }
        if inside(&done) {
            return Some(Hot::Done);
        }
        for (pad, d) in [(false, -1), (false, 1), (true, -1), (true, 1)] {
            if inside(&self.step(pad, d, steps)) {
                return Some(Hot::Step(pad, d));
            }
        }
        if y < self.px(TOP) {
            return None;
        }
        let i = ((y - self.px(TOP)) / self.px(ROW)) as usize;
        let Some(&Line::Item(k)) = ls.get(i) else { return None };
        let c = self.check(i);
        if inside(&RECT { left: c.left - self.px(6), right: c.right + self.px(6), top: self.row_y(i), bottom: self.row_y(i + 1) }) {
            return Some(Hot::Check(i));
        }
        if let Some(m) = (0..3).find(|&m| inside(&self.mode(i, m))) {
            return bar_modes(bar[k].id).contains(&m).then_some(Hot::Mode(i, m));
        }
        Some(Hot::Row(i))
    }
    /// The slot the dragged row would go to, for the cursor at `y`: before row 1 at the earliest (under the left side's
    /// heading), after the last at the latest.
    fn slot(&self, y: i32, n: usize) -> usize {
        (((y - self.px(TOP) + self.px(ROW) / 2) / self.px(ROW)).max(1) as usize).min(n)
    }

    fn paint(&mut self) {
        if !self.cv.begin() {
            return;
        }
        let (g, cv, s, lh) = (&self.gfx, &self.cv, self.scale, self.gfx.f.lh);
        let px = |v: i32| (v as f64 * s).round() as i32;
        let pf = |v: f64| (v * s) as f32;
        let th = theme();
        let wd = self.width();
        let (l, r) = (px(PAD), wd - px(PAD));
        let (bar, gap, pad) = bar();
        let ls = lines(&bar);
        let (steps, foot) = self.layout(ls.len());
        let hot = |h: Hot| self.hot == Some(h) && self.drag.is_none();
        cv.clear(th.card);

        // header: the title, and how it works under it
        put(g, cv, t("bar.title"), &g.f.big, l, px(20), th.text);
        put(g, cv, t("bar.hint"), &g.f.reg, l, px(20) + g.f.big_lh + px(2), th.muted);

        // the rows: a heading for each side, then its buttons
        let row = |i: usize, y: i32, lifted: bool| {
            let mid = y + (px(ROW) - lh) / 2;
            match ls[i] {
                Line::Side(right) => {
                    put(g, cv, t(if right { "bar.right" } else { "bar.left" }), &g.f.semi, l, mid + px(2), th.muted);
                    cv.fill(&RECT { left: l, top: y + px(ROW) - 1, right: r, bottom: y + px(ROW) }, th.line, 1.0);
                }
                Line::Item(k) => {
                    let b = bar[k];
                    let full = RECT { left: l - px(8), top: y + px(2), right: r + px(8), bottom: y + px(ROW - 2) };
                    if lifted {
                        cv.rrect(&full, pf(6.0), Some(th.card), Some(th.accent));
                    } else if hot(Hot::Row(i)) || hot(Hot::Check(i)) || (0..3).any(|m| hot(Hot::Mode(i, m))) {
                        cv.rrect(&full, pf(6.0), Some(th.hl), None);
                    }
                    // grip: two columns of dots
                    for (dx, dy) in [(0, -4), (0, 0), (0, 4), (4, -4), (4, 0), (4, 4)] {
                        cv.circle((l + px(2 + dx)) as f32, (y + px(ROW / 2 + dy)) as f32, pf(1.1), th.muted, 1.0);
                    }
                    let c = RECT { top: y + px((ROW - 16) / 2), bottom: y + px((ROW - 16) / 2 + 16), ..self.check(i) };
                    if b.on {
                        cv.rrect(&c, pf(4.0), Some(th.accent), None);
                        cv.check((c.left + c.right) as f32 / 2.0, (c.top + c.bottom) as f32 / 2.0, pf(4.5), super::themes::ink(th.accent), pf(1.6));
                    } else {
                        cv.rrect(&c, pf(4.0), None, Some(th.muted));
                    }
                    let col = if b.on { th.text } else { th.muted };
                    if let Some(k) = bar_icon_of(b.id) {
                        bar_icon(cv, &RECT { left: l + px(46), top: y, right: l + px(68), bottom: y + px(ROW) }, k, col, s);
                    }
                    put(g, cv, bar_name(b.id), &g.f.reg, l + px(78), mid, col);
                    let modes = bar_modes(b.id);
                    for m in 0..3u8 {
                        if !modes.contains(&m) {
                            continue;
                        }
                        let mr = RECT { top: y + px((ROW - 24) / 2), bottom: y + px((ROW - 24) / 2 + 24), ..self.mode(i, m) };
                        let on = b.mode == m;
                        let radii = match (modes.len(), m) {
                            (1, _) => [pf(4.0); 4],
                            (_, 0) => [pf(4.0), 0.0, 0.0, pf(4.0)],
                            (_, 2) => [0.0, pf(4.0), pf(4.0), 0.0],
                            _ => [0.0; 4],
                        };
                        let fill = if on { th.hl } else if hot(Hot::Mode(i, m)) { th.bg } else { th.card };
                        cv.corners(&RECT { right: mr.right + if m < 2 { 1 } else { 0 }, ..mr }, radii, fill, if on { th.accent } else { th.line });
                        let label = t(["bar.icons", "bar.text", "bar.both"][m as usize]);
                        put_mid(g, cv, label, &g.f.reg, &mr, mr.top + (mr.bottom - mr.top - lh) / 2, if on { th.accent } else { th.muted });
                    }
                }
            }
        };
        for i in 0..ls.len() {
            if self.drag.is_some_and(|d| d.0 == i) {
                continue;
            }
            row(i, self.row_y(i), false);
        }
        // dragged: where it would go (a line), and the row itself under the cursor
        if let Some((i, y)) = self.drag {
            let ly = self.row_y(self.slot(y, ls.len())) - px(1);
            cv.rrect(&RECT { left: l - px(8), top: ly - px(1), right: r + px(8), bottom: ly + px(2) }, pf(1.5), Some(th.accent), None);
            row(i, (y - px(ROW) / 2).clamp(px(TOP), self.row_y(ls.len() - 1)), true);
        }

        // spacing and padding: a name, [−] the value [+]
        for (padding, v, name) in [(false, gap, "bar.spacing"), (true, pad, "bar.padding")] {
            let minus = self.step(padding, -1, steps);
            let mid = minus.top + (minus.bottom - minus.top - lh) / 2;
            put(g, cv, t(name), &g.f.reg, minus.left - px(90), mid, th.text);
            for d in [-1, 1] {
                let b = self.step(padding, d, steps);
                cv.rrect(&b, pf(5.0), Some(if hot(Hot::Step(padding, d)) { th.hl } else { th.card }), Some(th.line));
                put_mid(g, cv, if d < 0 { "−" } else { "+" }, &g.f.reg, &b, mid, th.text);
            }
            let vr = RECT { left: minus.right, right: minus.right + px(40), ..minus };
            put_mid(g, cv, &v.to_string(), &g.f.semi, &vr, mid, th.text);
        }

        // footer: a rule, Reset at the left, Done at the right
        cv.fill(&RECT { left: 0, top: foot, right: wd, bottom: foot + 1 }, th.line, 1.0);
        let (reset, done) = self.buttons();
        let by = |b: &RECT| b.top + (b.bottom - b.top - lh) / 2;
        cv.rrect(&reset, pf(6.0), Some(if hot(Hot::Reset) { th.hl } else { th.card }), Some(th.line));
        put_mid(g, cv, t("bar.defaults"), &g.f.reg, &reset, by(&reset), th.text);
        cv.rrect(&done, pf(6.0), Some(th.accent), None);
        if hot(Hot::Done) {
            cv.rrect_a(&done, pf(6.0), Some(super::themes::ink(th.accent)), None, 0.12);
        }
        put_mid(g, cv, t("bar.done"), &g.f.semi, &done, by(&done), super::themes::ink(th.accent));
        super::frame(cv, self.hwnd, s);
        self.cv.end();
    }
}

/// The window, over `owner` (which waits, disabled, until it closes): at its bottom, so the status bar shows.
pub fn open(owner: HWND) {
    if with(|p| unsafe { SetForegroundWindow(p.hwnd) }).is_some() {
        return;
    }
    static CLASS: std::sync::Once = std::sync::Once::new();
    let class = wz("MosaicBar");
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
        let hwnd = CreateWindowExW(0, class.as_ptr(), wz(t("bar.title")).as_ptr(), WS_POPUP, 0, 0, w, 100, owner, null_mut(), GetModuleHandleW(null()), null());
        if hwnd.is_null() {
            return;
        }
        let mut d = Dialog { hwnd, owner, cv: Canvas::new(hwnd, &gfx), gfx, scale, hot: None, press: None, drag: None, tracking: false };
        let h = d.height(lines(&bar().0).len());
        let mut o: RECT = std::mem::zeroed();
        GetWindowRect(owner, &mut o);
        let bottom = super::with(|u| u.status_top).unwrap_or(0) - (scale * 12.0) as i32;
        SetWindowPos(hwnd, null_mut(), o.right - w - (scale * 24.0) as i32, (o.top + bottom - h).max(o.top), w, h, SWP_NOZORDER | SWP_NOACTIVATE);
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

/// Repaint: the app's colours changed.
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
            let title = with(|p| pt.y < p.px(TOP - 12)).unwrap_or(false);
            return if title { HTCAPTION as LRESULT } else { HTCLIENT as LRESULT };
        }
        WM_MOUSEMOVE => {
            let (x, y) = xy(l);
            with(|p| {
                if let Some((Hot::Row(i), y0)) = p.press {
                    if p.drag.is_some() || (y - y0).abs() > p.px(4) {
                        p.drag = Some((i, y));
                        InvalidateRect(h, null(), 0);
                        return;
                    }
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
        WM_LBUTTONDOWN => {
            let (x, y) = xy(l);
            with(|p| p.press = p.hit(x, y).map(|k| (k, y)));
            SetCapture(h);
            return 0;
        }
        WM_LBUTTONUP => {
            let (x, y) = xy(l);
            ReleaseCapture();
            let n = lines(&bar().0).len();
            let Some((press, drag, slot, now)) = with(|p| (p.press.take().map(|k| k.0), p.drag.take(), p.slot(y, n), p.hit(x, y))) else { return 0 };
            if let Some((i, _)) = drag {
                drop_at(i, slot);
                return 0;
            }
            let (bar, _, _) = bar();
            let ls = lines(&bar);
            let item = |i: usize| match ls.get(i) {
                Some(&Line::Item(k)) => Some(k),
                _ => None,
            };
            match press.filter(|&b| now == Some(b)) {
                Some(Hot::Check(i) | Hot::Row(i)) => {
                    if let Some(k) = item(i) {
                        apply(|b, _, _| b[k].on = !b[k].on);
                    }
                }
                Some(Hot::Mode(i, m)) => {
                    if let Some(k) = item(i) {
                        apply(|b, _, _| b[k].mode = m);
                    }
                }
                Some(Hot::Step(pad, d)) => apply(|_, gap, p| {
                    if pad {
                        *p = (*p + d).clamp(0, 16);
                    } else {
                        *gap = (*gap + d).clamp(0, 24);
                    }
                }),
                Some(Hot::Reset) => apply(|b, gap, p| (*b, (*gap, *p)) = (bar_default(), super::BAR_SPACING)),
                Some(Hot::Done) => close(),
                None => {}
            }
            with(|p| InvalidateRect(p.hwnd, null(), 0));
            return 0;
        }
        WM_KEYDOWN => {
            if matches!(wp as u16, VK_ESCAPE | VK_RETURN) {
                close();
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
