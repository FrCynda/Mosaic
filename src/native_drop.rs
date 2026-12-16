//! Files dragged onto the window (from Explorer, another app, or a pane here): onto a tab (its folder), the +
//! (folders open in new tabs), a pane (its folder), or a folder in a pane. No zone is drawn: the dragged image
//! says where it goes ("Move to Documents").
//! Copied or moved by the shell (`fileops::transfer`, its progress and questions), never through the clipboard.
//! A tab held over for a moment opens, a folder held over opens in its pane. Onto a program or script (.exe, .bat…)
//! runs it with the files as its arguments, as Explorer does. Onto a file the shell takes drops on itself (a .zip, a
//! shortcut: its type's DropHandler), handed to that file's own drop target, as Explorer does.

use super::*;
use std::sync::atomic::{AtomicU32, Ordering};
use windows::Win32::Foundation::POINTL;
use windows::Win32::System::Com::IDataObject;
use windows::Win32::System::Ole::{IDropTarget, DROPEFFECT};
use windows::Win32::System::SystemServices::MODIFIERKEYS_FLAGS;
use windows::Win32::UI::Shell::IDropTargetHelper;
use windows_sys::Win32::System::Ole::{RegisterDragDrop, RevokeDragDrop, DROPEFFECT_COPY, DROPEFFECT_LINK, DROPEFFECT_MOVE, DROPEFFECT_NONE};

pub(super) const WM_DROPPED: u32 = WM_APP + 44; // lParam: a boxed `Dropped`

#[derive(Clone, PartialEq)]
enum Spot {
    Tab(usize),
    NewTab,
    Pane(usize, String),
    Item(usize, String),
    Run(String), // a program or script in a pane: run with the files
    Mark, // the sidebar's Bookmarks: bookmarked, never moved into one
    Shell(String, IDropTarget), // a .zip, a shortcut…: the shell's own target for it takes the drop
    Crumb(usize, String), // a part of the address's path: into that folder
}
pub(super) struct Dropped {
    files: Vec<String>,
    spot: Spot,
    effect: u32,
}
/// The drag over the window now: what's dragged, where it points, since when.
struct Over {
    files: Vec<String>,
    spot: Option<Spot>,
    since: Instant,
    sprung: bool,
    /// the drag's data and the shell's helper drawing its image over this window
    data: Option<IDataObject>,
    helper: Option<IDropTargetHelper>,
    /// the words last put under the dragged image
    said: Option<Say>,
    /// the last file asked for its shell drop target, and the answer; the one the drag is over now
    bound: Option<(String, Option<IDropTarget>)>,
    entered: Option<IDropTarget>,
}
/// Under the dragged image: its icon (DROPIMAGE_MOVE…), a message with %1, and the name for %1.
type Say = (i32, String, String);
thread_local!(static OVER: RefCell<Option<Over>> = const { RefCell::new(None) });

#[repr(C)]
#[derive(Clone, Copy)]
struct Pointl {
    x: i32,
    y: i32,
}
#[repr(C)]
struct Vtbl {
    qi: unsafe extern "system" fn(*mut Target, *const windows_sys::core::GUID, *mut *mut c_void) -> i32,
    add_ref: unsafe extern "system" fn(*mut Target) -> u32,
    release: unsafe extern "system" fn(*mut Target) -> u32,
    enter: unsafe extern "system" fn(*mut Target, *mut c_void, u32, Pointl, *mut u32) -> i32,
    over: unsafe extern "system" fn(*mut Target, u32, Pointl, *mut u32) -> i32,
    leave: unsafe extern "system" fn(*mut Target) -> i32,
    drop: unsafe extern "system" fn(*mut Target, *mut c_void, u32, Pointl, *mut u32) -> i32,
}
#[repr(C)]
struct Target {
    vtbl: *const Vtbl,
    refs: AtomicU32,
}
static VTBL: Vtbl = Vtbl { qi, add_ref, release, enter, over, leave, drop: drop_in };

unsafe extern "system" fn qi(this: *mut Target, iid: *const windows_sys::core::GUID, out: *mut *mut c_void) -> i32 {
    let g = &*iid;
    let unknown = g.data1 == 0 && g.data2 == 0 && g.data3 == 0 && g.data4 == [0xC0, 0, 0, 0, 0, 0, 0, 0x46];
    let target = g.data1 == 0x122 && g.data2 == 0 && g.data3 == 0 && g.data4 == [0xC0, 0, 0, 0, 0, 0, 0, 0x46];
    if unknown || target {
        add_ref(this);
        *out = this as *mut c_void;
        0
    } else {
        *out = null_mut();
        0x80004002u32 as i32 // E_NOINTERFACE
    }
}
unsafe extern "system" fn add_ref(this: *mut Target) -> u32 {
    (*this).refs.fetch_add(1, Ordering::Relaxed) + 1
}
unsafe extern "system" fn release(this: *mut Target) -> u32 {
    let n = (*this).refs.fetch_sub(1, Ordering::Relaxed) - 1;
    if n == 0 {
        drop(Box::from_raw(this));
    }
    n
}

/// Drops onto `h` taken (OLE is initialized on this thread).
pub(super) fn register(h: HWND) {
    let t = Box::into_raw(Box::new(Target { vtbl: &VTBL, refs: AtomicU32::new(1) }));
    unsafe {
        if RegisterDragDrop(h, t as *mut c_void) < 0 {
            drop(Box::from_raw(t));
        } else {
            release(t); // the window holds it now
        }
    }
}
pub(super) fn revoke(h: HWND) {
    unsafe { RevokeDragDrop(h) };
}

/// The files a drag carries (CF_HDROP).
fn files(data: *mut c_void) -> Vec<String> {
    use windows::Win32::System::Com::{IDataObject, DVASPECT_CONTENT, FORMATETC, TYMED_HGLOBAL};
    use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};
    let Some(d) = (unsafe { windows::core::Interface::from_raw_borrowed(&data) }) else { return Vec::new() };
    let d: &IDataObject = d;
    let f = FORMATETC { cfFormat: 15, ptd: null_mut(), dwAspect: DVASPECT_CONTENT.0, lindex: -1, tymed: TYMED_HGLOBAL.0 as u32 };
    let Ok(mut m) = (unsafe { d.GetData(&f) }) else { return Vec::new() };
    let h = HDROP(unsafe { m.u.hGlobal.0 });
    let n = unsafe { DragQueryFileW(h, u32::MAX, None) };
    let v = (0..n)
        .map(|i| {
            let len = unsafe { DragQueryFileW(h, i, None) } as usize;
            let mut b = vec![0u16; len + 1];
            unsafe { DragQueryFileW(h, i, Some(&mut b)) };
            String::from_utf16_lossy(&b[..len])
        })
        .collect();
    unsafe { windows::Win32::System::Ole::ReleaseStgMedium(&mut m) };
    v
}

fn same(a: &str, b: &str) -> bool {
    a.trim_end_matches('\\').eq_ignore_ascii_case(b.trim_end_matches('\\'))
}
/// What a drop of `files` into `dest` does with keys `keys` held: Ctrl copies, Shift moves, Ctrl+Shift or Alt makes
/// shortcuts; else a move on the same drive, a copy across drives, as Explorer does. Nothing into itself.
fn effect(keys: u32, files: &[String], dest: &str, allowed: u32) -> u32 {
    let (ctrl, shift, alt) = (keys & 8 != 0, keys & 4 != 0, keys & 0x20 != 0);
    if files.iter().any(|f| same(f, dest) || parent_of(f).is_some_and(|p| same(&p, dest)) || dest.to_lowercase().starts_with(&format!("{}\\", f.trim_end_matches('\\').to_lowercase()))) {
        return DROPEFFECT_NONE;
    }
    let want = if ctrl && shift || alt {
        DROPEFFECT_LINK
    } else if ctrl {
        DROPEFFECT_COPY
    } else if shift {
        DROPEFFECT_MOVE
    } else if files.first().is_some_and(|f| volume_of(f) == volume_of(dest)) {
        DROPEFFECT_MOVE
    } else {
        DROPEFFECT_COPY
    };
    if allowed & want != 0 {
        want
    } else if allowed & DROPEFFECT_COPY != 0 {
        DROPEFFECT_COPY
    } else {
        DROPEFFECT_NONE
    }
}
/// The drive (`C:`) or share (`\\server\share`) `p` is on, lowercased.
fn volume_of(p: &str) -> String {
    let p = p.to_lowercase();
    match p.strip_prefix("\\\\") {
        Some(rest) => rest.splitn(3, '\\').take(2).collect::<Vec<_>>().join("\\"),
        None => p.chars().take(2).collect(),
    }
}

fn parent_of(p: &str) -> Option<String> {
    std::path::Path::new(p).parent().map(|d| d.to_string_lossy().into_owned())
}

impl Ui {
    /// Where a drag at screen point `pt` points.
    fn spot_at(&mut self, pt: Pointl, files: &[String], bound: &mut Option<(String, Option<IDropTarget>)>) -> Option<Spot> {
        if side::over_marks(pt.x, pt.y) {
            return Some(Spot::Mark);
        }
        let mut p = POINT { x: pt.x, y: pt.y };
        unsafe { ScreenToClient(self.main, &mut p) };
        let (x, y) = (p.x, p.y);
        if let Some((k, _, d, _)) = self.crumb_at(x, y).filter(|c| !c.2.is_empty() && c.2 != super::PC) {
            return Some(Spot::Crumb(k, d));
        }
        match self.hits.iter().find(|(r, _)| inside(r, x, y)).map(|h| h.1) {
            Some(Hit::Tab(k) | Hit::TabClose(k)) => return Some(Spot::Tab(k)),
            Some(Hit::NewTab) if files.iter().any(|f| is_dir_path(f)) => return Some(Spot::NewTab),
            _ => {}
        }
        let &(id, _) = self.areas.iter().find(|(_, r)| inside(r, x, y))?;
        let item = self.with_pane(id, |u| u.get(u.item_at(x - u.org.x, y - u.org.y)?).map(|r| (r.path.clone(), r.is_dir)));
        let shell = match &item {
            Some((f, false)) if !runnable(f) && !files.iter().any(|d| same(d, f)) => shell_target(f, bound),
            _ => None,
        };
        match (item, shell) {
            (Some((d, true)), _) => Some(Spot::Item(id, d)),
            (Some((f, _)), Some(t)) => Some(Spot::Shell(f, t)),
            (Some((f, _)), _) if runnable(&f) => (!files.iter().any(|d| same(d, &f))).then_some(Spot::Run(f)),
            _ => Some(Spot::Pane(id, self.pane_dir(id)?)),
        }
    }
    fn spot_dir(&self, s: &Spot) -> Option<String> {
        match s {
            Spot::Tab(k) => listed_dir(&self.focus_q(*k)),
            Spot::Pane(_, d) | Spot::Item(_, d) | Spot::Crumb(_, d) => Some(d.clone()),
            _ => None,
        }
    }
    /// A drag moved to `pt`: a tab or folder held over opened. Returns the drop's effect and the words for under
    /// the dragged image ("Move to Documents"); a new tab or a pane's edge shows its zone instead. A file's shell
    /// target, with the file's name, is returned to be asked outside this borrow.
    fn drag_over(&mut self, keys: u32, pt: Pointl, allowed: u32) -> (u32, Option<Say>, Option<(IDropTarget, String)>) {
        let Some(mut o) = OVER.with(|o| o.borrow_mut().take()) else { return (DROPEFFECT_NONE, None, None) };
        let spot = self.spot_at(pt, &o.files, &mut o.bound);
        if spot != o.spot {
            side::dropping(spot == Some(Spot::Mark));
            self.crumb_hot = match &spot {
                Some(Spot::Crumb(k, _)) => Some((*k, false)),
                _ => None,
            };
            unsafe { InvalidateRect(self.main, &self.search_box, 0) };
            (o.spot, o.since, o.sprung) = (spot.clone(), Instant::now(), false);
        }
        // held over: a tab opens, a folder opens in its pane
        let held = o.since.elapsed().as_secs_f64();
        match &o.spot {
            Some(Spot::Tab(k)) if !o.sprung && held > 0.6 && *k != self.cur => {
                o.sprung = true;
                self.switch_tab(*k);
            }
            Some(Spot::Item(p, d)) if !o.sprung && held > 0.8 => {
                o.sprung = true;
                let (p, d) = (*p, d.clone());
                self.take_to(p, &d);
            }
            _ => {}
        }
        let eff = match &spot {
            None => DROPEFFECT_NONE,
            Some(Spot::NewTab | Spot::Mark) => {
                if allowed & DROPEFFECT_LINK != 0 { DROPEFFECT_LINK } else { DROPEFFECT_COPY & allowed }
            }
            Some(Spot::Run(_)) => DROPEFFECT_COPY & allowed,
            Some(s) => self.spot_dir(s).map_or(DROPEFFECT_NONE, |d| effect(keys, &o.files, &d, allowed)),
        };
        let say = match (&spot, eff) {
            (None, _) | (_, DROPEFFECT_NONE) => None,
            (Some(Spot::NewTab), _) => Some((6, t("drop.new_tab").to_string(), String::new())), // DROPIMAGE_LABEL: words only
            (Some(Spot::Mark), _) => Some((4, t("drop.bookmark").to_string(), String::new())), // DROPIMAGE_LINK
            (Some(Spot::Run(f)), _) => Some((1, t("drop.open").replace("{name}", "%1"), file_name(f))),
            (Some(s), e) => say_for(e, self.spot_dir(s).map_or(String::new(), |d| place_name(&self.browse_q(&d)))),
        };
        let shell = match spot {
            Some(Spot::Shell(f, t)) => Some((t, file_name(&f))),
            _ => None,
        };
        self.step_ui();
        OVER.with(|x| *x.borrow_mut() = Some(o));
        (eff, say, shell)
    }
}
fn file_name(p: &str) -> String {
    std::path::Path::new(p).file_name().map_or(String::new(), |n| n.to_string_lossy().into_owned())
}
/// The words under the dragged image for effect `e` into the place named `name`.
fn say_for(e: u32, name: String) -> Option<Say> {
    let (img, key) = match e {
        DROPEFFECT_NONE => return None,
        DROPEFFECT_MOVE => (2, "drop.move"), // DROPIMAGE_MOVE: the shell's arrow
        DROPEFFECT_LINK => (4, "drop.link"),
        _ => (1, "drop.copy"),
    };
    Some((img, t(key).replace("{name}", "%1"), name))
}
/// The shell's own drop target for file `f`, if its type has one (a .zip, a shortcut); the last one asked is kept, as
/// the drag asks again at every move.
fn shell_target(f: &str, bound: &mut Option<(String, Option<IDropTarget>)>) -> Option<IDropTarget> {
    use windows::Win32::UI::Shell::{IShellItem, SHCreateItemFromParsingName, BHID_SFUIObject};
    if bound.as_ref().is_none_or(|b| b.0 != f) {
        let t = unsafe { SHCreateItemFromParsingName::<_, _, IShellItem>(windows::core::PCWSTR(wz(f).as_ptr()), None).and_then(|i| i.BindToHandler(None, &BHID_SFUIObject)) };
        *bound = Some((f.to_string(), t.ok()));
    }
    bound.as_ref()?.1.clone()
}
/// Shell target `t` told the drag is over it, entered first if it isn't `was` (which is left). Returns its effect.
unsafe fn shell_over(t: &IDropTarget, was: Option<IDropTarget>, data: &IDataObject, keys: u32, pt: Pointl, allowed: u32) -> u32 {
    let mut e = DROPEFFECT(allowed);
    let pt = POINTL { x: pt.x, y: pt.y };
    let ok = if was.as_ref() == Some(t) {
        t.DragOver(MODIFIERKEYS_FLAGS(keys), pt, &mut e)
    } else {
        if let Some(w) = was {
            let _ = w.DragLeave();
        }
        t.DragEnter(data, MODIFIERKEYS_FLAGS(keys), pt, &mut e)
    };
    if ok.is_ok() { e.0 } else { DROPEFFECT_NONE }
}
fn is_dir_path(p: &str) -> bool {
    std::fs::metadata(p).is_ok_and(|m| m.is_dir())
}
/// A file Windows runs as a program (its extension in PATHEXT: .exe, .bat, .cmd…).
fn runnable(p: &str) -> bool {
    let Some(ext) = std::path::Path::new(p).extension() else { return false };
    let ext = format!(".{}", ext.to_string_lossy());
    std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into()).split(';').any(|e| e.eq_ignore_ascii_case(&ext))
}

fn wpt(pt: Pointl) -> windows::Win32::Foundation::POINT {
    windows::Win32::Foundation::POINT { x: pt.x, y: pt.y }
}
/// Put `say` under the dragged image (`None`: the source's own words again). Explorer's drags, and ours, show it.
unsafe fn describe(data: &IDataObject, say: &Option<Say>) {
    use windows::Win32::Foundation::HGLOBAL;
    use windows::Win32::System::Com::{DVASPECT_CONTENT, FORMATETC, STGMEDIUM, STGMEDIUM_0, TYMED_HGLOBAL};
    use windows::Win32::UI::Shell::{DROPDESCRIPTION, DROPIMAGETYPE};
    use windows_sys::Win32::System::DataExchange::RegisterClipboardFormatW;
    use windows_sys::Win32::Foundation::GlobalFree;
    use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
    let mut d: DROPDESCRIPTION = std::mem::zeroed();
    d.r#type = DROPIMAGETYPE(-1); // DROPIMAGE_INVALID
    if let Some((img, msg, ins)) = say {
        let z = |s: &str| {
            let mut a = [0u16; 260];
            a.iter_mut().take(259).zip(s.encode_utf16()).for_each(|(a, b)| *a = b);
            a
        };
        (d.r#type, d.szMessage, d.szInsert) = (DROPIMAGETYPE(*img), z(msg), z(ins)); // packed: whole fields only
    }
    let h = GlobalAlloc(GMEM_MOVEABLE, size_of::<DROPDESCRIPTION>());
    if h.is_null() {
        return;
    }
    std::ptr::write(GlobalLock(h) as *mut DROPDESCRIPTION, d);
    GlobalUnlock(h);
    let f = FORMATETC { cfFormat: RegisterClipboardFormatW(wz("DropDescription").as_ptr()) as u16, ptd: null_mut(), dwAspect: DVASPECT_CONTENT.0, lindex: -1, tymed: TYMED_HGLOBAL.0 as u32 };
    let m = STGMEDIUM { tymed: TYMED_HGLOBAL.0 as u32, u: STGMEDIUM_0 { hGlobal: HGLOBAL(h) }, pUnkForRelease: std::mem::ManuallyDrop::new(None) };
    if data.SetData(&f, &m, true).is_err() {
        GlobalFree(h);
    }
}
/// The drag left or dropped: its image off this window, its words cleared.
unsafe fn done(o: Option<Over>) {
    side::dropping(false);
    with(|u| {
        if u.crumb_hot.take().is_some() {
            InvalidateRect(u.main, &u.search_box, 0);
        }
    });
    let Some(o) = o else { return };
    if let (Some(d), Some(_)) = (&o.data, &o.said) {
        describe(d, &None);
    }
    if let Some(h) = &o.helper {
        let _ = h.DragLeave();
    }
    if let Some(t) = &o.entered {
        let _ = t.DragLeave();
    }
}

unsafe extern "system" fn enter(this: *mut Target, data: *mut c_void, keys: u32, pt: Pointl, eff: *mut u32) -> i32 {
    use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
    let fs = files(data);
    if fs.is_empty() {
        *eff = DROPEFFECT_NONE;
        return 0;
    }
    let data: Option<IDataObject> = windows::core::Interface::from_raw_borrowed(&data).cloned();
    let helper: Option<IDropTargetHelper> = CoCreateInstance(&windows::Win32::UI::Shell::CLSID_DragDropHelper, None, CLSCTX_INPROC_SERVER).ok();
    if let (Some(h), Some(d), Some(m)) = (&helper, &data, with(|u| u.main)) {
        let _ = h.DragEnter(windows::Win32::Foundation::HWND(m), d, &wpt(pt), windows::Win32::System::Ole::DROPEFFECT(*eff));
    }
    OVER.with(|o| *o.borrow_mut() = Some(Over { files: fs, spot: None, since: Instant::now(), sprung: false, data, helper, said: None, bound: None, entered: None }));
    over(this, keys, pt, eff)
}
unsafe extern "system" fn over(_: *mut Target, keys: u32, pt: Pointl, eff: *mut u32) -> i32 {
    let allowed = *eff;
    let (mut e, mut say, shell) = with(|u| u.drag_over(keys, pt, allowed)).unwrap_or((DROPEFFECT_NONE, None, None));
    if let Some(m) = with(|u| u.main) {
        UpdateWindow(m);
    }
    // outside the borrow: the source may be another process
    let Some((data, helper, was)) = OVER.with(|o| o.borrow_mut().as_mut().map(|o| (o.data.clone(), o.helper.clone(), o.entered.take()))) else { return 0 };
    // a file the shell takes drops on itself: its own target says what the drop does
    let entered = match (shell, &data) {
        (Some((t, name)), Some(d)) => {
            e = shell_over(&t, was, d, keys, pt, allowed);
            say = say_for(e, name);
            Some(t)
        }
        _ => {
            if let Some(w) = was {
                let _ = w.DragLeave();
            }
            None
        }
    };
    *eff = e;
    let Some(changed) = OVER.with(|o| {
        let mut o = o.borrow_mut();
        let o = o.as_mut()?;
        o.entered = entered;
        let changed = o.said != say;
        o.said.clone_from(&say);
        Some(changed)
    }) else {
        return 0;
    };
    if let (Some(d), true) = (&data, changed) {
        describe(d, &say);
    }
    if let Some(h) = helper {
        let _ = h.DragOver(&wpt(pt), windows::Win32::System::Ole::DROPEFFECT(e));
    }
    0
}
unsafe extern "system" fn leave(_: *mut Target) -> i32 {
    done(OVER.with(|o| o.borrow_mut().take()));
    0
}
unsafe extern "system" fn drop_in(_: *mut Target, data: *mut c_void, keys: u32, pt: Pointl, eff: *mut u32) -> i32 {
    let allowed = *eff;
    let (e, _, shell) = with(|u| u.drag_over(keys, pt, allowed)).unwrap_or((DROPEFFECT_NONE, None, None));
    let mut o = OVER.with(|o| o.borrow_mut().take());
    // onto a .zip, a shortcut…: its own target takes it whole (the copy into the archive, its progress), and its
    // answer goes back to the source
    if let Some((t, _)) = shell {
        let was = o.as_mut().and_then(|o| o.entered.take());
        done(o);
        *eff = DROPEFFECT_NONE;
        let Some(d) = windows::core::Interface::from_raw_borrowed(&data) else { return 0 };
        if was.as_ref() != Some(&t) && shell_over(&t, was, d, keys, pt, allowed) == DROPEFFECT_NONE {
            let _ = t.DragLeave();
            return 0;
        }
        let mut e = DROPEFFECT(allowed);
        if t.Drop(d, MODIFIERKEYS_FLAGS(keys), POINTL { x: pt.x, y: pt.y }, &mut e).is_ok() {
            *eff = e.0;
        }
        return 0;
    }
    let (files, spot) = o.as_mut().map(|o| (std::mem::take(&mut o.files), o.spot.take())).unwrap_or_default();
    done(o);
    *eff = DROPEFFECT_NONE;
    let Some(spot) = spot else { return 0 };
    if e == DROPEFFECT_NONE {
        return 0;
    }
    // done once the drag is over (the source waits for this answer): the shell's progress, its questions
    if let Some(m) = with(|u| u.main) {
        PostMessageW(m, WM_DROPPED, 0, Box::into_raw(Box::new(Dropped { files, spot, effect: e })) as LPARAM);
    }
    // the files are moved here, not by the source: it must not delete them too
    *eff = if e == DROPEFFECT_COPY { DROPEFFECT_COPY } else { DROPEFFECT_NONE };
    0
}

/// WM_DROPPED: what was dropped, done.
pub(super) unsafe fn dropped(l: LPARAM) {
    use crate::infrastructure::fileops;
    let d = *Box::from_raw(l as *mut Dropped);
    // dropped on from another window: this one in front, so the next key (Ctrl+Z) is ours (not a program's drop)
    if let (false, Some(m)) = (matches!(d.spot, Spot::Run(_)), with(|u| u.main)) {
        save::front(m);
    }
    let dirs: Vec<String> = d.files.iter().filter(|f| is_dir_path(f)).cloned().collect();
    match d.spot {
        Spot::Mark => side::bookmark(&d.files),
        Spot::Run(f) => shell::run(&f, &d.files),
        Spot::NewTab => {
            with(|u| {
                for f in &dirs {
                    u.open_tab(f);
                }
            });
        }
        spot => {
            let Some(Some((dest, main))) = with(|u| u.spot_dir(&spot).map(|s| (s, u.main))) else { return };
            let msg = if d.effect == DROPEFFECT_LINK {
                let made = make_links(&d.files, &dest);
                let n = made.len();
                if n > 0 {
                    did(Undo::Made(made));
                }
                t("status.copied").replace("{n}", &plural(n))
            } else {
                let copy = d.effect == DROPEFFECT_COPY;
                let to = |p: &String| std::path::Path::new(&dest).join(std::path::Path::new(p).file_name().unwrap_or_default()).to_string_lossy().into_owned();
                let pairs: Vec<(String, String)> = d.files.iter().filter(|p| !std::path::Path::new(&to(p)).exists()).map(|p| (to(p), p.clone())).collect();
                if !copy {
                    preview::release(&d.files);
                }
                match fileops::transfer(&d.files, &dest, copy, main as isize) {
                    Ok(()) => {
                        if !pairs.is_empty() {
                            did(if copy { Undo::Made(pairs.into_iter().map(|p| p.0).collect()) } else { Undo::Moved(pairs) });
                        }
                        t(if copy { "status.copied" } else { "status.cut" }).replace("{n}", &plural(d.files.len()))
                    }
                    Err(e) if e == "cancelled" => return,
                    Err(e) => t("status.failed").replace("{e}", &e),
                }
            };
            with(|u| {
                u.relist_soon();
                u.flash(msg);
                if u.tp.sounds {
                    beep();
                }
            });
        }
    }
}

#[link(name = "user32")]
extern "system" {
    fn MessageBeep(utype: u32) -> i32;
}
/// The system's default sound.
fn beep() {
    unsafe { MessageBeep(0) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_dropped_on_a_zip_goes_into_it() {
        use windows::Win32::UI::Shell::{IShellItem, SHCreateItemFromParsingName, BHID_DataObject};
        unsafe { windows_sys::Win32::System::Ole::OleInitialize(null_mut()) };
        let d = std::env::temp_dir().join(format!("mosaic-zipdrop-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let (f, z) = (d.join("note.txt"), d.join("box.zip"));
        std::fs::write(&f, "hi").unwrap();
        // an empty archive: just its end record
        std::fs::write(&z, [b"PK\x05\x06".as_slice(), &[0; 18]].concat()).unwrap();
        let (f, z) = (f.to_string_lossy().into_owned(), z.to_string_lossy().into_owned());
        let data: IDataObject = unsafe { SHCreateItemFromParsingName::<_, _, IShellItem>(windows::core::PCWSTR(wz(&f).as_ptr()), None).and_then(|i| i.BindToHandler(None, &BHID_DataObject)) }.unwrap();
        let mut bound = None;
        let t = shell_target(&z, &mut bound).expect("a .zip has a drop target");
        assert!(shell_target(&f, &mut bound).is_none(), "a .txt has none: the drop goes to its folder");
        let all = DROPEFFECT_COPY | DROPEFFECT_MOVE | DROPEFFECT_LINK;
        let pt = Pointl { x: 0, y: 0 };
        // as OLE drives it: entered and moved over with the button down, dropped with it up
        assert_ne!(unsafe { shell_over(&t, None, &data, 1, pt, all) }, DROPEFFECT_NONE);
        assert_ne!(unsafe { shell_over(&t, Some(t.clone()), &data, 1, pt, all) }, DROPEFFECT_NONE);
        let mut e = DROPEFFECT(all);
        unsafe { t.Drop(&data, MODIFIERKEYS_FLAGS(0), POINTL { x: 0, y: 0 }, &mut e) }.unwrap();
        // the copy runs on the shell's own thread, calling back into this one: its messages pumped, as the app's are
        let inside = (0..100).any(|_| {
            std::thread::sleep(Duration::from_millis(100));
            let mut m: MSG = unsafe { zeroed() };
            while unsafe { PeekMessageW(&mut m, null_mut(), 0, 0, PM_REMOVE) } != 0 {
                unsafe { DispatchMessageW(&m) };
            }
            std::fs::read(&z).is_ok_and(|b| b.windows(8).any(|w| w == b"note.txt"))
        });
        let _ = std::fs::remove_dir_all(&d);
        assert!(inside, "note.txt is in the zip");
    }
}
