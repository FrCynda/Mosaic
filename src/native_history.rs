//! Edit > History (Ctrl+H): every file operation done in Mosaic (moves, copies, renames, deletes, new folders),
//! newest first under its day, each with its file's icon, what was done, where, when, and Undo. Kept in a file,
//! so it outlives the window and every Mosaic window shares it; the sidebar's History shows the last few.
//! Only what was done here is in it: nothing other programs do to the files.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{BOOL, HWND, LPARAM, LRESULT, POINT, RECT, SYSTEMTIME, WPARAM};
use windows_sys::Win32::Globalization::{GetDateFormatEx, GetTimeFormatEx};
use windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute;
use windows_sys::Win32::Graphics::Gdi::{BeginPaint, EndPaint, InvalidateRect, ScreenToClient, PAINTSTRUCT};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::WM_MOUSELEAVE;
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, SetFocus, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT, VK_CONTROL, VK_DOWN, VK_ESCAPE, VK_RETURN, VK_SHIFT, VK_UP};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::gfx::{Bitmap, Canvas, Gfx};
use super::themes::ink;
use super::{key_down, mix, png_pixels, put, put_mid, shell, t, t_plural, theme, w, wz, xy, Clip, Field};

// ---- what was done ---------------------------------------------------------------------------------------------

/// A file operation done here, as Ctrl+Z or History reverses it, and Ctrl+Y does again.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(super) enum Undo {
    Renamed(String, String),       // (now, was)
    Recycled(Vec<String>),         // where they were
    Made(Vec<String>),             // a new folder, or what a drop copied in: back to the Recycle Bin
    Copied(Vec<(String, String)>), // a paste's copies (copy, original): back to the Recycle Bin
    Moved(Vec<(String, String)>),  // a paste's or a drop's moves: (now, was)
}

const KEEP: usize = 300;

/// What was done, oldest first, with when (Unix seconds). ponytail: read, changed and written whole with no lock
/// across processes (two operations in the same instant can lose one); a named mutex if that ever shows.
fn file() -> std::path::PathBuf {
    std::path::PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap_or_default()).join("Mosaic").join("history.json")
}
fn history() -> Vec<(i64, Undo)> {
    std::fs::read(file()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}
fn set_history(h: &[(i64, Undo)]) {
    let _ = crate::write_safe(file(), serde_json::to_vec(h).unwrap_or_default());
    super::side::history_changed();
    dlg(|d| d.reload());
}

// what was undone in this window, newest last: Ctrl+Y does it again; anything newly done clears it, as in Explorer
thread_local!(static REDO: RefCell<Vec<Undo>> = const { RefCell::new(Vec::new()) });

pub(super) fn did(u: Undo) {
    REDO.with(|r| r.borrow_mut().clear());
    noted(u);
}
fn noted(u: Undo) {
    let mut h = history();
    h.push((chrono::Local::now().timestamp(), u));
    if h.len() > KEEP {
        h.drain(..h.len() - KEEP);
    }
    set_history(&h);
}

/// Ctrl+Z: the newest operation reversed.
pub(super) unsafe fn undo() {
    undo_at(None);
}

/// Operation `k` of the history (none: the newest) reversed, whatever came after it, as far as the files still
/// allow (nothing put back over a newer file). Whether anything was.
pub(super) unsafe fn undo_at(k: Option<usize>) -> bool {
    use crate::infrastructure::fileops;
    let gone = |p: &String| !fileops::exact(p).exists();
    let mut h = history();
    let Some(k) = k.or(h.len().checked_sub(1)).filter(|&k| k < h.len()) else {
        super::with(|u| u.flash(t("status.nothing_undo").into()));
        return false;
    };
    let op = h.remove(k).1;
    set_history(&h);
    let again = op.clone();
    let ok = match op {
        Undo::Renamed(now, was) => {
            super::preview::release(std::slice::from_ref(&now));
            !gone(&now) && (gone(&was) || now.to_lowercase() == was.to_lowercase()) && std::fs::rename(fileops::exact(&now), fileops::exact(&was)).is_ok()
        }
        Undo::Recycled(paths) => fileops::restore(&paths) > 0,
        Undo::Made(paths) => {
            let there: Vec<String> = paths.into_iter().filter(|p| !gone(p)).collect();
            super::preview::release(&there);
            !there.is_empty() && fileops::delete_many(&there, true).is_ok()
        }
        Undo::Copied(pairs) => {
            // only what is still that copy: a cancelled paste leaves the name free for some other file
            // (a file's copy keeps its size and date; a folder's gets a new date, so only that it's a folder)
            let stamp = |p: &str| std::fs::metadata(p).ok().map(|m| if m.is_dir() { (0, None) } else { (m.len() + 1, m.modified().ok()) });
            let there: Vec<String> = pairs.into_iter().filter(|(c, o)| stamp(c).is_some() && stamp(c) == stamp(o)).map(|p| p.0).collect();
            super::preview::release(&there);
            !there.is_empty() && fileops::delete_many(&there, true).is_ok()
        }
        Undo::Moved(pairs) => {
            let back: Vec<(String, String)> = pairs.into_iter().filter(|(now, was)| !gone(now) && gone(was)).collect();
            super::preview::release(&back.iter().map(|b| b.0.clone()).collect::<Vec<_>>());
            !back.is_empty() && fileops::move_many(&back).is_ok()
        }
    };
    let said = told(true, &again);
    if ok {
        REDO.with(|r| r.borrow_mut().push(again));
    }
    super::with(|u| {
        match ok {
            true => u.pill(said.0, said.1),
            false => u.flash(t("status.nothing_undo").into()),
        }
        u.relist_soon();
    });
    ok
}

/// Ctrl+Y: the last thing undone here done again, as far as the files still allow, and back in the history.
pub(super) unsafe fn redo() {
    use crate::infrastructure::fileops;
    let gone = |p: &String| !fileops::exact(p).exists();
    let Some(op) = REDO.with(|r| r.borrow_mut().pop()) else {
        super::with(|u| u.flash(t("status.nothing_redo").into()));
        return;
    };
    let ok = match &op {
        Undo::Renamed(now, was) => {
            super::preview::release(std::slice::from_ref(was));
            !gone(was) && (gone(now) || now.to_lowercase() == was.to_lowercase()) && std::fs::rename(fileops::exact(was), fileops::exact(now)).is_ok()
        }
        Undo::Recycled(paths) => {
            let there: Vec<String> = paths.iter().filter(|p| !gone(p)).cloned().collect();
            super::preview::release(&there);
            !there.is_empty() && fileops::delete_many(&there, true).is_ok()
        }
        // undone to the Recycle Bin: back from it
        Undo::Made(paths) => fileops::restore(paths) > 0,
        Undo::Copied(pairs) => fileops::restore(&pairs.iter().map(|p| p.0.clone()).collect::<Vec<_>>()) > 0,
        Undo::Moved(pairs) => {
            let again: Vec<(String, String)> = pairs.iter().filter(|(now, was)| !gone(was) && gone(now)).map(|(now, was)| (was.clone(), now.clone())).collect();
            super::preview::release(&again.iter().map(|a| a.0.clone()).collect::<Vec<_>>());
            !again.is_empty() && fileops::move_many(&again).is_ok()
        }
    };
    let said = told(false, &op);
    if ok {
        noted(op);
    }
    super::with(|u| {
        match ok {
            true => u.pill(said.0, said.1),
            false => u.flash(t("status.nothing_redo").into()),
        }
        u.relist_soon();
    });
}

/// The undo pill's words for `u` undone (else redone), and its kind's colour: "report.pdf moved back to Desktop",
/// "240 items moved back to Desktop" for many at once (named by the first one's folder).
fn told(undone: bool, u: &Undo) -> (String, u32) {
    let file = |p: &str| std::path::Path::new(p).file_name().map_or(p.to_string(), |n| n.to_string_lossy().into_owned());
    // a folder by its name (a drive by its letter), long names cut short
    let cut = |s: String| if s.chars().count() > 40 { s.chars().take(39).collect::<String>() + "\u{2026}" } else { s };
    let dir = |p: &str| cut(std::path::Path::new(p).parent().map_or(String::new(), |d| d.file_name().map_or(d.to_string_lossy().trim_end_matches('\\').to_string(), |n| n.to_string_lossy().into_owned())));
    let what = |v: &[&String]| if v.len() == 1 { cut(file(v[0])) } else { t_plural("item", v.len() as i64) };
    let say = |key: &str, what: &str, at: &str| t(key).replace("{what}", what).replace("{dir}", at);
    let s = match u {
        Undo::Moved(pairs) | Undo::Copied(pairs) => {
            let (now, was): (Vec<&String>, Vec<&String>) = pairs.iter().map(|m| (&m.0, &m.1)).unzip();
            let w = what(&now);
            match (matches!(u, Undo::Moved(_)), undone) {
                (true, true) => say("pill.moved_back", &w, &dir(was[0])),
                (true, false) => say("pill.moved", &w, &dir(now[0])),
                (false, true) => say(if now.len() == 1 { "pill.copy_removed" } else { "pill.copies_removed" }, &w, &dir(now[0])),
                (false, false) => say("pill.copied", &w, &dir(now[0])),
            }
        }
        Undo::Recycled(v) | Undo::Made(v) => {
            let v: Vec<&String> = v.iter().collect();
            let (w, at) = (what(&v), dir(v[0]));
            match (matches!(u, Undo::Recycled(_)), undone) {
                (true, true) | (false, false) => say("pill.restored", &w, &at),
                (true, false) => say("pill.recycled", &w, &at),
                (false, true) => say("pill.removed", &w, &at),
            }
        }
        Undo::Renamed(now, was) => say(if undone { "pill.renamed_back" } else { "pill.renamed" }, &cut(file(if undone { was } else { now })), ""),
    };
    (s, op(0, 0, u).kind.color())
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Kind {
    Moved,
    Copied,
    Renamed,
    Deleted,
    Added,
}

impl Kind {
    fn verb(self) -> &'static str {
        t(match self {
            Kind::Moved => "history.moved",
            Kind::Copied => "history.copied",
            Kind::Renamed => "history.renamed",
            Kind::Deleted => "history.deleted",
            Kind::Added => "history.added",
        })
    }
    /// Its badge's colour: the same in light and dark (white on it).
    fn color(self) -> u32 {
        match self {
            Kind::Moved => 0x3b82f6,
            Kind::Copied => 0x8b5cf6,
            Kind::Renamed => 0xd97706,
            Kind::Deleted => 0xdc2626,
            Kind::Added => 0x16a34a,
        }
    }
}

/// One operation as shown: what, to what, where from and to, and where the item is now (`gone`: in the Recycle Bin).
#[derive(Clone)]
struct Op {
    at: usize, // its place in the history file
    ts: i64,
    kind: Kind,
    title: String,
    detail: String,
    path: String,
    gone: bool,
}

fn op(at: usize, ts: i64, u: &Undo) -> Op {
    let path = |s: &str| std::path::Path::new(s).to_path_buf();
    let name = |s: &str| path(s).file_name().map_or(s.to_string(), |n| n.to_string_lossy().into_owned());
    let dir = |s: &str| path(s).parent().map_or(String::new(), |d| short(&d.to_string_lossy()));
    let what = |v: &[&String]| if v.len() == 1 { name(v[0]) } else { t_plural("item", v.len() as i64) };
    let first = |v: &[&String]| v.first().map_or(String::new(), |s| s.to_string());
    let (kind, title, detail, now) = match u {
        Undo::Renamed(now, was) => (Kind::Renamed, name(now), format!("{} \u{2192} {}   -   {}", name(was), name(now), dir(now)), now.clone()),
        Undo::Recycled(v) | Undo::Made(v) => {
            let v: Vec<&String> = v.iter().collect();
            let kind = if matches!(u, Undo::Made(_)) { Kind::Added } else { Kind::Deleted };
            (kind, what(&v), dir(&first(&v)), first(&v))
        }
        Undo::Copied(pairs) | Undo::Moved(pairs) => {
            let (now, was): (Vec<&String>, Vec<&String>) = pairs.iter().map(|m| (&m.0, &m.1)).unzip();
            let kind = if matches!(u, Undo::Moved(_)) { Kind::Moved } else { Kind::Copied };
            (kind, what(&now), format!("{} \u{2192} {}", dir(&first(&was)), dir(&first(&now))), first(&now))
        }
    };
    Op { at, ts, kind, title, detail, gone: kind == Kind::Deleted, path: now }
}

/// A long folder's middle left out, so both ends of a move fit on its line: `C:\…\Projects\notes`.
fn short(dir: &str) -> String {
    let parts: Vec<&str> = dir.split('\\').filter(|p| !p.is_empty()).collect();
    if dir.chars().count() <= 36 || parts.len() <= 3 {
        return dir.to_string();
    }
    let head = if dir.starts_with(r"\\") { format!(r"\\{}\{}", parts[0], parts[1]) } else { parts[0].to_string() };
    format!("{head}\\\u{2026}\\{}\\{}", parts[parts.len() - 2], parts[parts.len() - 1])
}

/// Newest first.
fn ops() -> Vec<Op> {
    history().iter().enumerate().rev().map(|(k, (ts, u))| op(k, *ts, u)).collect()
}

/// The sidebar's rows: the last `n` operations, as (label, where the item is now, its place in the history).
pub(super) fn latest(n: usize) -> Vec<(String, String, usize)> {
    ops().into_iter().take(n).map(|o| (format!("{}  -  {}", o.kind.verb(), o.title), if o.gone { String::new() } else { o.path }, o.at)).collect()
}

fn local(ts: i64) -> Option<chrono::DateTime<chrono::Local>> {
    chrono::DateTime::from_timestamp(ts, 0).map(|d| d.with_timezone(&chrono::Local))
}
fn systemtime(d: &chrono::DateTime<chrono::Local>) -> SYSTEMTIME {
    use chrono::{Datelike, Timelike};
    SYSTEMTIME { wYear: d.year() as u16, wMonth: d.month() as u16, wDayOfWeek: d.weekday().num_days_from_sunday() as u16, wDay: d.day() as u16, wHour: d.hour() as u16, wMinute: d.minute() as u16, wSecond: 0, wMilliseconds: 0 }
}
/// The user's own time of day (no seconds).
fn time_of(ts: i64) -> String {
    let Some(d) = local(ts) else { return String::new() };
    let mut b = [0u16; 64];
    let n = unsafe { GetTimeFormatEx(null(), 2, &systemtime(&d), null(), b.as_mut_ptr(), 64) }; // TIME_NOSECONDS
    String::from_utf16_lossy(&b[..(n.max(1) - 1) as usize])
}
/// Today, Yesterday, or the user's long date.
fn day_of(ts: i64) -> String {
    let Some(d) = local(ts) else { return String::new() };
    let today = chrono::Local::now().date_naive();
    match (today - d.date_naive()).num_days() {
        0 => t("help.today").into(),
        1 => t("help.yesterday").into(),
        _ => {
            let mut b = [0u16; 128];
            let n = unsafe { GetDateFormatEx(null(), 2, &systemtime(&d), null(), b.as_mut_ptr(), 128, null()) }; // DATE_LONGDATE
            String::from_utf16_lossy(&b[..(n.max(1) - 1) as usize])
        }
    }
}

// ---- the window --------------------------------------------------------------------------------------------

// the layout, in CSS px from the top
const WIDTH: i32 = 660;
const PAD: i32 = 24;
const SEARCH_TOP: i32 = 62;
const LIST_TOP: i32 = 110;
const LIST_H: i32 = 460;
const ROW: i32 = 54;
const DAY: i32 = 32;
const FOOT_TOP: i32 = LIST_TOP + LIST_H + 32;
const HEIGHT: i32 = FOOT_TOP + 34 + PAD;
const WM_ICON: u32 = WM_APP + 23;

#[derive(Clone, Copy, PartialEq)]
enum Hot {
    Row(usize), // an operation, by its place in `shown`
    Undo(usize),
    Search,
    Clear,
    Done,
}

/// A line of the list: a day's heading, or an operation (its place in `ops`), at `top` (px, the list's own).
#[derive(Clone, Copy)]
enum Line {
    Day(usize),
    Op(usize),
}

struct Dlg {
    hwnd: HWND,
    owner: HWND,
    gfx: Gfx,
    cv: Canvas,
    scale: f64,
    ops: Vec<Op>,
    lines: Vec<(Line, i32, i32)>, // with its top and height, in px
    shown: Vec<usize>,            // the operations listed (the search's), by their place in `ops`
    find: Field,
    sel: Option<usize>, // in `shown`
    note: Option<(String, bool)>, // what the last Undo did
    png: HashMap<String, Vec<u8>>,
    bmp: HashMap<String, (Bitmap, u32)>, // decoded for canvas `gen`
    asked: HashSet<String>,
    scroll: i32,
    hot: Option<Hot>,
    press: Option<Hot>,
    tracking: bool,
}

thread_local!(static DLG: RefCell<Option<Dlg>> = const { RefCell::new(None) });

fn dlg<R>(f: impl FnOnce(&mut Dlg) -> R) -> Option<R> {
    DLG.with(|p| p.try_borrow_mut().ok().and_then(|mut g| g.as_mut().map(f)))
}

/// Where everything is (device px).
struct Geo {
    search: RECT,
    list: RECT,
    clear: RECT,
    done: RECT,
}

impl Dlg {
    fn px(&self, v: i32) -> i32 {
        (v as f64 * self.scale).round() as i32
    }

    fn geo(&self) -> Geo {
        let p = |v: i32| self.px(v);
        let (l, r) = (p(PAD), p(WIDTH - PAD));
        let g = &self.gfx;
        let clear_w = g.width(t("help.clear"), &g.f.reg) + p(32);
        let done_w = (g.width(t("apps.done"), &g.f.semi) + p(32)).max(p(104));
        Geo {
            search: RECT { left: l, top: p(SEARCH_TOP), right: r, bottom: p(SEARCH_TOP + 34) },
            list: RECT { left: l, top: p(LIST_TOP), right: r, bottom: p(LIST_TOP + LIST_H) },
            clear: RECT { left: l, top: p(FOOT_TOP), right: l + clear_w, bottom: p(FOOT_TOP + 34) },
            done: RECT { left: r - done_w, top: p(FOOT_TOP), right: r, bottom: p(FOOT_TOP + 34) },
        }
    }

    /// The history read again (it changed, here or in another window), what's typed applied.
    fn reload(&mut self) {
        self.ops = ops();
        self.filter();
    }

    /// The operations whose words have what's typed (each word, anywhere: name, folders, what was done), under
    /// their days.
    fn filter(&mut self) {
        let words: Vec<String> = self.find.q.to_lowercase().split_whitespace().map(String::from).collect();
        self.shown = (0..self.ops.len())
            .filter(|&i| {
                let o = &self.ops[i];
                let hay = format!("{} {} {} {}", o.kind.verb(), o.title, o.detail, o.path).to_lowercase();
                words.iter().all(|w| hay.contains(w.as_str()))
            })
            .collect();
        let (mut y, mut last) = (self.px(4), String::new());
        self.lines.clear();
        for (k, &i) in self.shown.iter().enumerate() {
            let day = day_of(self.ops[i].ts);
            if day != last {
                self.lines.push((Line::Day(i), y, self.px(DAY)));
                y += self.px(DAY);
                last = day;
            }
            self.lines.push((Line::Op(k), y, self.px(ROW)));
            y += self.px(ROW);
        }
        self.sel = self.sel.filter(|&k| k < self.shown.len());
        self.hot = None;
        self.scroll_by(0);
    }

    fn content_h(&self) -> i32 {
        self.lines.last().map_or(0, |l| l.1 + l.2) + self.px(4)
    }
    fn max_scroll(&self) -> i32 {
        (self.content_h() - self.px(LIST_H)).max(0)
    }
    fn scroll_by(&mut self, d: i32) {
        self.scroll = (self.scroll + d).clamp(0, self.max_scroll());
        unsafe { InvalidateRect(self.hwnd, null(), 0) };
    }

    /// Operation `k`'s row (in `shown`), on screen.
    fn row(&self, g: &Geo, k: usize) -> Option<RECT> {
        let &(_, top, h) = self.lines.iter().find(|l| matches!(l.0, Line::Op(j) if j == k))?;
        let top = g.list.top + top - self.scroll;
        Some(RECT { left: g.list.left + self.px(4), top, right: g.list.right - self.px(4), bottom: top + h })
    }

    /// A row's Undo button, at its right.
    fn undo_in(&self, r: &RECT) -> RECT {
        let g = &self.gfx;
        let w = g.width(t("menu.undo"), &g.f.reg) + self.px(24);
        let h = self.px(28);
        RECT { left: r.right - self.px(10) - w, top: (r.top + r.bottom - h) / 2, right: r.right - self.px(10), bottom: (r.top + r.bottom + h) / 2 }
    }

    fn hit(&self, x: i32, y: i32) -> Option<Hot> {
        let inside = |r: &RECT| x >= r.left && x < r.right && y >= r.top && y < r.bottom;
        let g = self.geo();
        if inside(&g.done) {
            return Some(Hot::Done);
        }
        if inside(&g.clear) && !self.ops.is_empty() {
            return Some(Hot::Clear);
        }
        if inside(&g.search) {
            return Some(Hot::Search);
        }
        if !inside(&g.list) {
            return None;
        }
        let k = (0..self.shown.len()).find(|&k| self.row(&g, k).is_some_and(|r| inside(&r)))?;
        let r = self.row(&g, k)?;
        Some(if inside(&self.undo_in(&r)) { Hot::Undo(k) } else { Hot::Row(k) })
    }

    /// Operation `k` (in `shown`) scrolled into view, and picked.
    fn pick(&mut self, k: usize) {
        self.sel = Some(k);
        let g = self.geo();
        if let Some(r) = self.row(&g, k) {
            // its day's heading too, when it's the first of the day
            let above = if self.lines.iter().any(|l| matches!(l.0, Line::Day(_)) && l.1 + l.2 + g.list.top - self.scroll == r.top) { self.px(DAY) } else { 0 };
            if r.top - above < g.list.top {
                self.scroll -= g.list.top - (r.top - above);
            } else if r.bottom > g.list.bottom {
                self.scroll += r.bottom - g.list.bottom;
            }
        }
        self.scroll_by(0);
    }

    /// The shell helper draws each item's icon, once (the rows on screen only).
    fn ask_icon(&mut self, path: &str) {
        if path.is_empty() || self.png.contains_key(path) || !self.asked.insert(path.to_string()) {
            return;
        }
        let (size, hw, p) = (self.px(64), self.hwnd as isize, path.to_string()); // twice the size shown: sharper
        shell::shell_spawn(Box::new(move |dropped| {
            let png = if dropped || !std::path::Path::new(&p).exists() { None } else { shell::thumbnail(&p, size, true) };
            let b: Box<(String, Option<Vec<u8>>)> = Box::new((p, png));
            unsafe { PostMessageW(hw as HWND, WM_ICON, 0, Box::into_raw(b) as isize) };
        }));
    }

    /// What it was: a white mark on a disc of its colour, at the icon's lower right.
    fn badge(&self, kind: Kind, cx: f32, cy: f32) {
        let (cv, s) = (&self.cv, self.scale as f32);
        let rad = 8.5 * s;
        cv.circle(cx, cy, rad + 1.5 * s, theme().card, 1.0);
        cv.circle(cx, cy, rad, kind.color(), 1.0);
        let (h, wd, white) = (3.6 * s, 1.5 * s, 0xffffff);
        match kind {
            Kind::Moved => cv.arrow(cx, cy, h, true, white, wd),
            Kind::Copied => {
                let k = (2.6 * s).round() as i32;
                let (x, y) = (cx.round() as i32, cy.round() as i32);
                cv.rrect(&RECT { left: x - k - 1, top: y - k - 1, right: x + k - 2, bottom: y + k - 2 }, s, None, Some(white));
                cv.rrect(&RECT { left: x - k + 2, top: y - k + 2, right: x + k + 1, bottom: y + k + 1 }, s, Some(kind.color()), Some(white));
            }
            Kind::Renamed => {
                // a text cursor: what was typed over
                cv.lines(&[(cx, cy - h), (cx, cy + h)], white, wd);
                cv.lines(&[(cx - h / 2.0, cy - h), (cx + h / 2.0, cy - h)], white, wd);
                cv.lines(&[(cx - h / 2.0, cy + h), (cx + h / 2.0, cy + h)], white, wd);
            }
            Kind::Deleted => cv.cross(cx, cy, h * 0.8, white, wd),
            Kind::Added => {
                cv.lines(&[(cx - h, cy), (cx + h, cy)], white, wd);
                cv.lines(&[(cx, cy - h), (cx, cy + h)], white, wd);
            }
        }
    }

    fn paint(&mut self) {
        // the icons of the rows on screen, in this canvas's own bitmaps (after a GPU reset, again)
        let geo = self.geo();
        let (gen, isz) = (self.cv.gen, self.px(32));
        let visible: Vec<String> = (0..self.shown.len())
            .filter(|&k| self.row(&geo, k).is_some_and(|r| r.bottom >= geo.list.top && r.top <= geo.list.bottom))
            .map(|k| self.ops[self.shown[k]].path.clone())
            .collect();
        for p in &visible {
            self.ask_icon(p);
            if self.bmp.get(p).is_some_and(|b| b.1 == gen) {
                continue;
            }
            if let Some((px, w, h)) = self.png.get(p).and_then(|b| png_pixels(b, isz)) {
                if let Some(bm) = self.cv.make_bitmap(&px, w, h) {
                    self.bmp.insert(p.clone(), (bm, gen));
                }
            }
        }
        if !self.cv.begin() {
            return;
        }
        let (g, cv, s, lh) = (&self.gfx, &self.cv, self.scale, self.gfx.f.lh);
        let px = |v: i32| (v as f64 * s).round() as i32;
        let rad = |v: f64| (v * s) as f32;
        let th = theme();
        let mut c: RECT = unsafe { std::mem::zeroed() };
        unsafe { GetClientRect(self.hwnd, &mut c) };
        let hot = |h: Hot| self.hot == Some(h);
        let mid_y = |r: &RECT| r.top + (r.bottom - r.top - lh) / 2;
        let (l, r) = (px(PAD), px(WIDTH - PAD));
        cv.clear(th.card);
        // the title, and how many
        if let Some(tl) = g.layout(&w(t("menu.history")), &g.f.big, (r - l) as f32, g.f.big_lh as f32) {
            cv.text(&tl, l, px(22), th.text);
        }
        if !self.ops.is_empty() {
            let n = t_plural("item", self.ops.len() as i64);
            put(g, cv, &n, &g.f.reg, r - g.width(&n, &g.f.reg), px(22) + (g.f.big_lh - lh) / 2, th.muted);
        }
        // the search box: a magnifier, the text, a caret
        let b = &geo.search;
        let focus = self.find.q.is_empty();
        cv.rrect(b, rad(6.0), Some(th.bg), Some(if hot(Hot::Search) { mix(th.line, th.accent, 0.5) } else { th.line }));
        let (mx, my) = (b.left as f32 + rad(17.0), (b.top + b.bottom) as f32 / 2.0 - rad(1.5));
        cv.circle_line(mx, my, rad(5.0), th.muted, rad(1.4));
        cv.lines(&[(mx + rad(3.6), my + rad(3.6)), (mx + rad(7.0), my + rad(7.0))], th.muted, rad(1.4));
        let (x, ty) = (b.left + px(32), mid_y(b));
        let f = &self.find;
        let at = |i: usize| x + g.width(&f.q[..i], &g.f.reg);
        let (sa, sb) = f.sel();
        if sa != sb {
            cv.fill(&RECT { left: at(sa), top: ty, right: at(sb), bottom: ty + lh }, th.accent, 0.35);
        }
        if focus {
            put(g, cv, t("menubar.search"), &g.f.reg, x + px(2), ty, th.muted);
        } else {
            put(g, cv, &f.q, &g.f.reg, x, ty, th.text);
        }
        let cx = at(f.caret);
        cv.fill(&RECT { left: cx, top: ty, right: cx + 1.max(px(1)), bottom: ty + lh }, th.accent, 1.0);
        // the list
        cv.rrect(&geo.list, rad(8.0), Some(th.bg), Some(th.line));
        let inner = RECT { left: geo.list.left + 1, top: geo.list.top + 1, right: geo.list.right - 1, bottom: geo.list.bottom - 1 };
        cv.clip(&inner);
        if self.shown.is_empty() {
            let msg = if self.ops.is_empty() { t("status.nothing_undo") } else { t("side.empty") };
            put_mid(g, cv, msg, &g.f.reg, &geo.list, mid_y(&geo.list), th.muted);
        }
        let small_lh = (9.0 * 1.4 * s).round() as i32;
        for &(line, top, h) in &self.lines {
            let top = geo.list.top + top - self.scroll;
            if top + h < geo.list.top || top > geo.list.bottom {
                continue;
            }
            let k = match line {
                Line::Day(i) => {
                    let day = day_of(self.ops[i].ts);
                    put(g, cv, &day, &g.f.semi, geo.list.left + px(16), top + (h - lh) / 2 + px(3), th.muted);
                    continue;
                }
                Line::Op(k) => k,
            };
            let o = &self.ops[self.shown[k]];
            let rw = RECT { left: geo.list.left + px(4), top, right: geo.list.right - px(4), bottom: top + h };
            let over = hot(Hot::Row(k)) || hot(Hot::Undo(k));
            let picked = self.sel == Some(k);
            if over || picked {
                cv.rrect(&rw, rad(6.0), Some(th.hl), if picked { Some(mix(th.hl, th.accent, 0.45)) } else { None });
            }
            // the item's icon (a letter on a tile when it has none to show: gone, or not drawn yet), its badge
            let ic = RECT { left: rw.left + px(12), top: (rw.top + rw.bottom - px(32)) / 2, right: rw.left + px(44), bottom: (rw.top + rw.bottom + px(32)) / 2 };
            match self.bmp.get(&o.path) {
                Some((bm, _)) => cv.bitmap(bm, &ic, if o.gone { 0.5 } else { 1.0 }),
                None => {
                    let tile = RECT { left: ic.left + px(2), top: ic.top + px(2), right: ic.right - px(2), bottom: ic.bottom - px(2) };
                    cv.rrect(&tile, rad(6.0), Some(mix(th.bg, th.line, 0.8)), None);
                    let letter: String = o.title.chars().next().map(|c| c.to_uppercase().collect()).unwrap_or_default();
                    put_mid(g, cv, &letter, &g.f.semi, &tile, mid_y(&tile), th.muted);
                }
            }
            self.badge(o.kind, ic.right as f32 - rad(1.0), ic.bottom as f32 - rad(1.0));
            // what was done to what, over where; its time (or Undo, pointed at) at the right
            let btn = self.undo_in(&rw);
            let time = time_of(o.ts);
            let tw = g.width(&time, &g.f.small);
            let tx = ic.right + px(16);
            let room = (btn.left.min(rw.right - px(14) - tw) - px(12) - tx) as f32;
            let ty = rw.top + (rw.bottom - rw.top - lh - small_lh - px(2)) / 2;
            let verb = o.kind.verb();
            let vw = g.width(verb, &g.f.semi) + px(6);
            cv.clip(&RECT { left: tx, top: rw.top, right: tx + room as i32, bottom: rw.bottom });
            put(g, cv, verb, &g.f.semi, tx, ty, mix(o.kind.color(), th.text, 0.25));
            if let Some(tl) = g.layout(&w(&o.title), &g.f.reg, room - vw as f32, lh as f32) {
                cv.text(&tl, tx + vw, ty, th.text);
            }
            if let Some(tl) = g.layout(&w(&o.detail), &g.f.small, room, small_lh as f32) {
                cv.text(&tl, tx, ty + lh + px(2), th.muted);
            }
            cv.unclip(); // back to the list's own (clips nest)
            if over || picked {
                let on = hot(Hot::Undo(k));
                cv.rrect(&btn, rad(6.0), Some(if on { th.accent } else { th.card }), Some(if on { th.accent } else { th.line }));
                put_mid(g, cv, t("menu.undo"), &g.f.reg, &btn, mid_y(&btn), if on { ink(th.accent) } else { th.text });
            } else {
                put(g, cv, &time, &g.f.small, rw.right - px(14) - tw, (rw.top + rw.bottom - small_lh) / 2, th.muted);
            }
        }
        cv.unclip();
        // a scroll mark, when there are more than fit
        let max = self.max_scroll();
        if max > 0 {
            let view = geo.list.bottom - geo.list.top;
            let track = (view - px(12)) as f32;
            let len = (track * view as f32 / (view + max) as f32).max(px(24) as f32);
            let y = geo.list.top as f32 + px(6) as f32 + (track - len) * self.scroll as f32 / max as f32;
            let x = geo.list.right - px(6);
            cv.rrect(&RECT { left: x - px(3), top: y as i32, right: x, bottom: (y + len) as i32 }, rad(1.5), Some(th.muted), None);
        }
        // footer: a rule, Clear history, what the last Undo did, the tip, Done
        let rule = geo.done.top - px(18);
        cv.fill(&RECT { left: 0, top: rule, right: c.right, bottom: rule + 1 }, th.line, 1.0);
        let clear_on = !self.ops.is_empty();
        cv.rrect(&geo.clear, rad(6.0), Some(if hot(Hot::Clear) { th.hl } else { th.card }), Some(th.line));
        put_mid(g, cv, t("help.clear"), &g.f.reg, &geo.clear, mid_y(&geo.clear), if clear_on { th.text } else { th.muted });
        let (msg, color) = match &self.note {
            Some((m, ok)) => (m.as_str(), if *ok { th.accent } else { th.muted }),
            None => ("", th.muted),
        };
        let room = geo.done.left - px(16) - (geo.clear.right + px(16));
        if let Some(tl) = g.layout(&w(msg), &g.f.reg, room as f32, (2 * lh) as f32) {
            let m = super::gfx::metrics(&tl);
            cv.text(&tl, geo.clear.right + px(16), (geo.done.top + geo.done.bottom - m.height.round() as i32) / 2, color);
        }
        cv.rrect(&geo.done, rad(6.0), Some(th.accent), None);
        if hot(Hot::Done) {
            cv.rrect_a(&geo.done, rad(6.0), Some(ink(th.accent)), None, 0.12);
        }
        put_mid(g, cv, t("apps.done"), &g.f.semi, &geo.done, mid_y(&geo.done), ink(th.accent));
        super::frame(cv, self.hwnd, self.scale);
        self.cv.end();
    }
}

/// The window, over `owner` (which waits, disabled, until it closes).
pub(super) fn open(owner: HWND) {
    if dlg(|p| unsafe { SetForegroundWindow(p.hwnd) }).is_some() {
        return;
    }
    static CLASS: std::sync::Once = std::sync::Once::new();
    let class = wz("MosaicHistory");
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
        let (w, h) = ((WIDTH as f64 * scale).round() as i32, (HEIGHT as f64 * scale).round() as i32);
        let mut o: RECT = std::mem::zeroed();
        GetWindowRect(owner, &mut o);
        let (x, y) = (o.left + (o.right - o.left - w) / 2, o.top + ((o.bottom - o.top - h) / 2).max(0));
        let hwnd = CreateWindowExW(0, class.as_ptr(), wz(t("menu.history")).as_ptr(), WS_POPUP, x, y, w, h, owner, null_mut(), GetModuleHandleW(null()), null());
        if hwnd.is_null() {
            return;
        }
        let round: u32 = 2; // DWMWCP_ROUND
        DwmSetWindowAttribute(hwnd, 33, &round as *const _ as *const std::ffi::c_void, 4);
        let dark: BOOL = theme().dark as i32;
        DwmSetWindowAttribute(hwnd, 20, &dark as *const _ as *const std::ffi::c_void, 4);
        super::outline(hwnd);
        let mut d = Dlg {
            hwnd,
            owner,
            cv: Canvas::new(hwnd, &gfx),
            gfx,
            scale,
            ops: Vec::new(),
            lines: Vec::new(),
            shown: Vec::new(),
            find: Field::default(),
            sel: None,
            note: None,
            png: HashMap::new(),
            bmp: HashMap::new(),
            asked: HashSet::new(),
            scroll: 0,
            hot: None,
            press: None,
            tracking: false,
        };
        d.reload();
        DLG.with(|c| *c.borrow_mut() = Some(d));
        EnableWindow(owner, 0);
        ShowWindow(hwnd, SW_SHOW);
        SetFocus(hwnd);
    }
}

fn close() {
    let Some(p) = DLG.with(|c| c.borrow_mut().take()) else { return };
    unsafe {
        EnableWindow(p.owner, 1);
        SetForegroundWindow(p.owner);
        DestroyWindow(p.hwnd);
    }
}

/// Closed by a click outside it.
pub(super) fn dismiss() {
    close();
}

pub(super) fn hwnd() -> Option<HWND> {
    dlg(|p| p.hwnd)
}

/// Operation `k` (in `shown`) reversed, and said so in the footer.
unsafe fn undo_row(k: usize) {
    let Some(at) = dlg(|d| d.shown.get(k).map(|&i| d.ops[i].at)).flatten() else { return };
    let ok = undo_at(Some(at)); // the list is read again (`set_history`)
    dlg(|d| {
        d.note = Some((t(if ok { "status.undone" } else { "status.nothing_undo" }).into(), ok));
        d.sel = d.sel.map(|s| s.min(d.shown.len().saturating_sub(1))).filter(|_| !d.shown.is_empty());
        InvalidateRect(d.hwnd, null(), 0);
    });
}

/// Operation `k` (in `shown`) shown where it is now, selected; the window closes.
fn show_row(k: usize) {
    let Some(Some((path, there))) = dlg(|d| d.shown.get(k).map(|&i| &d.ops[i]).map(|o| (o.path.clone(), !o.gone && std::path::Path::new(&o.path).exists()))) else { return };
    if !there {
        let name = std::path::Path::new(&path).file_name().map_or(path.clone(), |n| n.to_string_lossy().into_owned());
        dlg(|d| {
            d.note = Some((t("save.not_found").replace("{name}", &name), false));
            unsafe { InvalidateRect(d.hwnd, null(), 0) };
        });
        return;
    }
    close();
    super::show_item(&path);
}

unsafe extern "system" fn proc_(h: HWND, m: u32, wp: WPARAM, l: LPARAM) -> LRESULT {
    match m {
        WM_ERASEBKGND => return 1,
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            BeginPaint(h, &mut ps);
            dlg(|p| p.paint());
            EndPaint(h, &ps);
            return 0;
        }
        WM_ICON => {
            let b = Box::from_raw(l as *mut (String, Option<Vec<u8>>));
            let (path, png) = *b;
            dlg(|p| {
                if let Some(png) = png {
                    p.bmp.remove(&path);
                    p.png.insert(path, png);
                    InvalidateRect(h, null(), 0);
                }
            });
            return 0;
        }
        WM_NCHITTEST => {
            // dragged by its title
            let mut pt = POINT { x: (l & 0xffff) as i16 as i32, y: ((l >> 16) & 0xffff) as i16 as i32 };
            ScreenToClient(h, &mut pt);
            let title = dlg(|p| pt.y < p.px(54)).unwrap_or(false);
            return if title { HTCAPTION as LRESULT } else { HTCLIENT as LRESULT };
        }
        WM_SETCURSOR if (l & 0xffff) as u32 == HTCLIENT => {
            let mut pt = POINT { x: 0, y: 0 };
            GetCursorPos(&mut pt);
            ScreenToClient(h, &mut pt);
            let cur = match dlg(|p| p.hit(pt.x, pt.y)).flatten() {
                Some(Hot::Search) => IDC_IBEAM,
                Some(Hot::Row(_) | Hot::Undo(_) | Hot::Clear | Hot::Done) => IDC_HAND,
                None => IDC_ARROW,
            };
            SetCursor(LoadCursorW(null_mut(), cur));
            return 1;
        }
        WM_MOUSEMOVE => {
            let (x, y) = xy(l);
            dlg(|p| {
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
            dlg(|p| {
                p.tracking = false;
                p.hot = None;
                InvalidateRect(h, null(), 0);
            });
            return 0;
        }
        WM_MOUSEWHEEL => {
            let d = ((wp >> 16) & 0xffff) as i16 as i32;
            dlg(|p| {
                let step = p.px(ROW);
                p.scroll_by(-d * step / 120);
            });
            return 0;
        }
        WM_LBUTTONDOWN => {
            let (x, y) = xy(l);
            dlg(|p| p.press = p.hit(x, y));
            return 0;
        }
        WM_LBUTTONUP => {
            let (x, y) = xy(l);
            // each of these may close the window or read the history again: done outside its own state
            match dlg(|p| p.press.take().filter(|&b| p.hit(x, y) == Some(b))).flatten() {
                Some(Hot::Done) => close(),
                Some(Hot::Undo(k)) => undo_row(k),
                Some(Hot::Row(k)) => show_row(k),
                Some(Hot::Clear) => set_history(&[]), // ponytail: no "are you sure": only the list goes, the files stay
                Some(Hot::Search) | None => {}
            }
            return 0;
        }
        WM_CHAR => {
            // typed: into the search box (control characters are its keys', in WM_KEYDOWN)
            if let Some(c) = char::from_u32(wp as u32).filter(|c| !c.is_control()) {
                dlg(|p| {
                    p.find.insert(c.encode_utf8(&mut [0; 4]));
                    p.filter();
                });
            }
            return 0;
        }
        WM_KEYDOWN => {
            let vk = wp as u16;
            let (ctrl, shift) = (key_down(VK_CONTROL), key_down(VK_SHIFT));
            let n = dlg(|p| p.shown.len()).unwrap_or(0);
            let sel = dlg(|p| p.sel).flatten();
            match vk {
                VK_ESCAPE => {
                    if dlg(|p| !p.find.q.is_empty()) == Some(true) {
                        dlg(|p| {
                            p.find = Field::default();
                            p.filter();
                        });
                    } else {
                        close();
                    }
                }
                VK_DOWN | VK_UP if n > 0 => {
                    let k = match (sel, vk == VK_DOWN) {
                        (None, true) => 0,
                        (None, false) => n - 1,
                        (Some(k), true) => (k + 1).min(n - 1),
                        (Some(k), false) => k.saturating_sub(1),
                    };
                    dlg(|p| p.pick(k));
                }
                VK_RETURN => match sel {
                    Some(k) => show_row(k),
                    None => close(),
                },
                0x5A if ctrl => undo_row(sel.unwrap_or(0)), // Ctrl+Z: the one picked, else the newest shown
                0x48 if ctrl => close(),                    // Ctrl+H again
                _ => {
                    let mut clip = None;
                    let mine = dlg(|p| p.find.key(vk, ctrl, shift, &mut clip)).unwrap_or(false);
                    let clipped = clip.is_some();
                    match clip {
                        Some(Clip::Copy(s)) => _ = super::clip_text(h, &s),
                        Some(Clip::Paste) => {
                            let s = super::clip_read().unwrap_or_default();
                            let line = s.lines().next().unwrap_or("").to_string();
                            dlg(|p| p.find.insert(&line));
                        }
                        None => {}
                    }
                    if mine || clipped {
                        dlg(|p| p.filter());
                    }
                }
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A row names both ends of a move, and the history survives the trip to the file and back.
    #[test]
    fn rows_and_file() {
        let u = Undo::Moved(vec![(r"D:\Archive\a.txt".into(), r"C:\Docs\a.txt".into())]);
        let o = op(0, 1, &u);
        assert_eq!((o.kind, o.title.as_str(), o.path.as_str(), o.gone), (Kind::Moved, "a.txt", r"D:\Archive\a.txt", false));
        assert!(o.detail.contains(r"C:\Docs") && o.detail.contains(r"D:\Archive"), "{}", o.detail);
        let back: Vec<(i64, Undo)> = serde_json::from_slice(&serde_json::to_vec(&[(1i64, u)]).unwrap()).unwrap();
        assert!(matches!(&back[..], [(1, Undo::Moved(v))] if v[0].1 == r"C:\Docs\a.txt"));
        let del = op(0, 1, &Undo::Recycled(vec![r"C:\x\1".into(), r"C:\x\2".into()]));
        assert!(del.gone && del.title.contains('2') && del.detail == r"C:\x");
        assert_eq!(short(r"C:\Users\me\AppData\Local\Temp\scratch\demo"), "C:\\\u{2026}\\scratch\\demo");
        assert_eq!(short(r"\\nas\share\a\b\c\a long folder name here"), "\\\\nas\\share\\\u{2026}\\c\\a long folder name here");
    }
}
