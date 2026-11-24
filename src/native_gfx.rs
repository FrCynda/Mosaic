//! Direct2D + DirectWrite drawing for the native window: antialiased shapes and browser-quality text. Render
//! targets run at 96 dpi, so every coordinate is a physical pixel and the UI scales its own sizes.

use std::ffi::c_void;

use windows61::core::{w, Result, PCWSTR};
use windows61::Win32::Foundation::{D2DERR_RECREATE_TARGET, HWND};
use windows61::Win32::Graphics::Direct2D::Common::*;
use windows61::Win32::Graphics::Direct2D::*;
use windows61::Win32::Graphics::DirectWrite::*;
use windows61::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows_numerics::Vector2;
use windows_sys::Win32::Foundation::RECT;

pub type Bitmap = ID2D1Bitmap;
pub type Text = IDWriteTextLayout;
pub type Brush = ID2D1SolidColorBrush;
pub type Format = IDWriteTextFormat;

/// Every render target gets a new number, so caches can tell one from the target it replaced.
static GEN: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);

pub fn color(c: u32, a: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F { r: ((c >> 16) & 255) as f32 / 255.0, g: ((c >> 8) & 255) as f32 / 255.0, b: (c & 255) as f32 / 255.0, a }
}
fn rf(r: &RECT) -> D2D_RECT_F {
    D2D_RECT_F { left: r.left as f32, top: r.top as f32, right: r.right as f32, bottom: r.bottom as f32 }
}
fn v(x: f32, y: f32) -> Vector2 {
    Vector2 { X: x, Y: y }
}

pub struct Fonts {
    pub reg: IDWriteTextFormat,
    pub semi: IDWriteTextFormat,
    pub small: IDWriteTextFormat,
    pub label: IDWriteTextFormat, // grid names: two centered lines
    pub big: IDWriteTextFormat,   // a dialog's title: 17 px semibold
    pub lh: i32,                  // line height of the 12 px text (CSS line-height 1.4)
    pub big_lh: i32,
    pub tabs: [(IDWriteTextFormat, IDWriteTextFormat, i32); 3], // the tabs' text, small / normal / large: regular, semibold, line height
}

pub struct Gfx {
    pub d2: ID2D1Factory,
    pub dw: IDWriteFactory,
    pub f: Fonts,
}

/// The process's one Direct2D factory, for every window's targets (each window has a thread of its own): one
/// factory, one GPU device under all of them, where each of its own costs ~15 MB.
fn factory() -> Result<ID2D1Factory> {
    struct Shared(ID2D1Factory);
    unsafe impl Send for Shared {}
    unsafe impl Sync for Shared {} // made multithreaded: Direct2D locks around each call
    static F: std::sync::OnceLock<Option<Shared>> = std::sync::OnceLock::new();
    let f = F.get_or_init(|| unsafe { D2D1CreateFactory(D2D1_FACTORY_TYPE_MULTI_THREADED, None).ok().map(Shared) });
    match f {
        Some(f) => Ok(f.0.clone()),
        None => unsafe { D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None) },
    }
}

impl Gfx {
    /// `rtl`: build every format with `DWRITE_READING_DIRECTION_RIGHT_TO_LEFT` set, so DirectWrite shapes and
    /// bidi-reorders text automatically wherever it's used — the caller still positions the text's box itself
    /// (see `native.rs`'s `col_positions`), this only fixes how glyphs flow *within* that box.
    pub fn new(scale: f64, rtl: bool) -> Result<Gfx> {
        unsafe {
            let d2 = factory()?;
            let dw: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            let f = fonts(&dw, scale as f32, rtl)?;
            Ok(Gfx { d2, dw, f })
        }
    }

    pub fn layout(&self, s: &[u16], f: &IDWriteTextFormat, width: f32, height: f32) -> Option<Text> {
        unsafe { self.dw.CreateTextLayout(s, f, width.max(0.0), height.max(0.0)).ok() }
    }

    /// [`Self::layout`], wrapped at word ends to `width` (whatever `f` says).
    pub fn wrapped(&self, s: &[u16], f: &IDWriteTextFormat, width: f32) -> Option<Text> {
        let t = self.layout(s, f, width, 1e4)?;
        unsafe { t.SetWordWrapping(DWRITE_WORD_WRAPPING_WRAP).ok()? };
        Some(t)
    }

    /// Advance width of `s`, rounded up to whole pixels.
    pub fn width(&self, s: &str, f: &IDWriteTextFormat) -> i32 {
        let s: Vec<u16> = s.encode_utf16().collect();
        self.layout(&s, f, 1e5, 1e5).map_or(0, |t| metrics(&t).widthIncludingTrailingWhitespace.ceil() as i32)
    }
}

pub fn metrics(t: &Text) -> DWRITE_TEXT_METRICS {
    let mut m = DWRITE_TEXT_METRICS::default();
    unsafe {
        let _ = t.GetMetrics(&mut m);
    }
    m
}

/// Characters `a..b` of `t` bold and drawn with `brush` (a search match).
pub fn emphasize(t: &Text, a: usize, b: usize, brush: &Brush) {
    let r = DWRITE_TEXT_RANGE { startPosition: a as u32, length: (b - a) as u32 };
    unsafe {
        let _ = t.SetFontWeight(DWRITE_FONT_WEIGHT_BOLD, r);
        let _ = t.SetDrawingEffect(brush, r);
    }
}

unsafe fn fonts(dw: &IDWriteFactory, s: f32, rtl: bool) -> Result<Fonts> {
    let mk_in = |family: PCWSTR, px: f32, weight: i32, wrap: bool, segoe: bool| -> Result<IDWriteTextFormat> {
        let f = dw.CreateTextFormat(family, None, DWRITE_FONT_WEIGHT(weight), DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, px * s, w!(""))?;
        f.SetWordWrapping(if wrap { DWRITE_WORD_WRAPPING_EMERGENCY_BREAK } else { DWRITE_WORD_WRAPPING_NO_WRAP })?;
        if rtl {
            f.SetReadingDirection(DWRITE_READING_DIRECTION_RIGHT_TO_LEFT)?;
        }
        let sign = dw.CreateEllipsisTrimmingSign(&f)?;
        f.SetTrimming(&DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, delimiter: 0, delimiterCount: 0 }, &sign)?;
        if segoe {
            // CSS line-height 1.4 with the glyphs centered in the line box, as the web page lays them out
            let (size, lh) = (px * s, (px * 1.4 * s).round());
            let (asc, desc) = (size * 2210.0 / 2048.0, size * 514.0 / 2048.0); // Segoe UI's ascent/descent
            f.SetLineSpacing(DWRITE_LINE_SPACING_METHOD_UNIFORM, lh, (lh - asc - desc) / 2.0 + asc)?;
        }
        Ok(f)
    };
    let mk = |family: PCWSTR, px: f32, weight: i32, wrap: bool| mk_in(family, px, weight, wrap, true);
    let label = mk(w!("Segoe UI"), 12.0, 400, true)?;
    label.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
    Ok(Fonts {
        reg: mk(w!("Segoe UI"), 12.0, 400, false)?, // = Everything: Segoe UI 9 pt
        semi: mk(w!("Segoe UI"), 12.0, 600, false)?,
        small: mk(w!("Segoe UI"), 9.0, 400, false)?,
        label,
        big: mk(w!("Segoe UI"), 17.0, 600, false)?,
        lh: (12.0 * 1.4 * s).round() as i32,
        big_lh: (17.0 * 1.4 * s).round() as i32,
        tabs: [
            (mk(w!("Segoe UI"), 10.5, 400, false)?, mk(w!("Segoe UI"), 10.5, 600, false)?, (10.5 * 1.4 * s).round() as i32),
            (mk(w!("Segoe UI"), 12.0, 400, false)?, mk(w!("Segoe UI"), 12.0, 600, false)?, (12.0 * 1.4 * s).round() as i32),
            (mk(w!("Segoe UI"), 14.0, 400, false)?, mk(w!("Segoe UI"), 14.0, 600, false)?, (14.0 * 1.4 * s).round() as i32),
        ],
    })
}

/// One window's render target and the brushes drawn with it. Bitmaps and text effects belong to a target: when
/// the GPU resets, `gen` changes and whoever cached them drops theirs.
pub struct Canvas {
    hwnd: *mut c_void,
    d2: ID2D1Factory,
    rt: Option<ID2D1HwndRenderTarget>,
    /// Instead of `rt`, for a layered window: drawn into a bitmap ([`Canvas::begin_dc`]).
    dc_rt: Option<ID2D1DCRenderTarget>,
    brush: Option<Brush>,
    pub accent: Option<Brush>,
    round: Option<ID2D1StrokeStyle>,
    pub gen: u32,
    kept: bool,                     // let go of (`release`): the next target keeps `gen`, so the bitmaps stand
    pub banded: bool,               // drawn a piece at a time ([`Canvas::banded`])
    clip: RECT,                     // the piece being drawn ([`Canvas::shows`])
    mem: Option<Mem>,               // what a banded canvas draws into, `dc_rt` bound to it
    gdi: bool,                      // no monitor plugged in ([`headless`]): drawn whole into `mem`, then copied out
}

/// No monitor plugged in (a PC used only over Chrome Remote Desktop): the desktop's adapter has no active monitor.
/// There a window render target's frames never reach the screen (GDI's do), so canvases draw into a bitmap instead.
/// Asked once: plugging a monitor in later keeps the bitmap path until the next start, which still draws fine.
fn headless() -> bool {
    use windows_sys::Win32::Graphics::Gdi::{EnumDisplayDevicesW, DISPLAY_DEVICEW, DISPLAY_DEVICE_ACTIVE, DISPLAY_DEVICE_ATTACHED_TO_DESKTOP};
    static H: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *H.get_or_init(|| unsafe {
        let new = || DISPLAY_DEVICEW { cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32, ..std::mem::zeroed() };
        let (mut i, mut attached) = (0, false);
        let mut a = new();
        while EnumDisplayDevicesW(std::ptr::null(), i, &mut a, 0) != 0 {
            if a.StateFlags & DISPLAY_DEVICE_ATTACHED_TO_DESKTOP != 0 {
                attached = true;
                let mut m = new();
                if EnumDisplayDevicesW(a.DeviceName.as_ptr(), 0, &mut m, 0) != 0 && m.StateFlags & DISPLAY_DEVICE_ACTIVE != 0 {
                    return false;
                }
            }
            (i, a) = (i + 1, new());
        }
        attached // nothing attached at all: no answer, so the usual path
    })
}

/// A memory DC with a bitmap of its own, `w`×`h`: a banded canvas's pieces are drawn there, then copied out.
/// Bound once: binding a DC render target costs its next `BeginDraw` ~2 ns a pixel (it reads the DC in), and a
/// window's paint DC is new at every paint.
struct Mem {
    dc: windows_sys::Win32::Graphics::Gdi::HDC,
    bmp: windows_sys::Win32::Graphics::Gdi::HBITMAP,
    old: windows_sys::Win32::Graphics::Gdi::HGDIOBJ,
    w: i32,
    h: i32,
}

impl Drop for Mem {
    fn drop(&mut self) {
        use windows_sys::Win32::Graphics::Gdi::*;
        unsafe {
            SelectObject(self.dc, self.old);
            DeleteObject(self.bmp);
            DeleteDC(self.dc);
        }
    }
}

impl Canvas {
    pub fn new(hwnd: *mut c_void, gfx: &Gfx) -> Canvas {
        let props = D2D1_STROKE_STYLE_PROPERTIES { startCap: D2D1_CAP_STYLE_ROUND, endCap: D2D1_CAP_STYLE_ROUND, lineJoin: D2D1_LINE_JOIN_ROUND, ..Default::default() };
        let round = unsafe { gfx.d2.CreateStrokeStyle(&props, None).ok() };
        Canvas { hwnd, d2: gfx.d2.clone(), rt: None, dc_rt: None, brush: None, accent: None, round, gen: 0, kept: false, banded: false, clip: RECT { left: i32::MIN, top: i32::MIN, right: i32::MAX, bottom: i32::MAX }, mem: None, gdi: headless() }
    }

    /// A canvas for a window mostly covered by its child windows (the main window): drawn one piece of what's
    /// left at a time ([`Canvas::begin_band`]), into a buffer the biggest piece's size. A whole-window target would
    /// hold a window-sized buffer (8 MB at 1920x1080) for the header, status bar and gaps between the panes.
    pub fn banded(hwnd: *mut c_void, gfx: &Gfx) -> Canvas {
        Canvas { banded: true, ..Canvas::new(hwnd, gfx) }
    }

    /// The pieces of the window `dc` (from `BeginPaint`) paints: its update region, less the child windows.
    pub fn bands(&self, dc: *mut c_void, paint: &RECT) -> Vec<RECT> {
        use windows_sys::Win32::Graphics::Gdi::*;
        let mut out = Vec::new();
        unsafe {
            let rgn = CreateRectRgn(0, 0, 0, 0);
            if GetRandomRgn(dc, rgn, 4) == 1 {
                // SYSRGN: screen coordinates
                let mut o = windows_sys::Win32::Foundation::POINT { x: 0, y: 0 };
                ClientToScreen(self.hwnd, &mut o);
                OffsetRgn(rgn, -o.x, -o.y);
                let n = GetRegionData(rgn, 0, std::ptr::null_mut());
                let mut buf = vec![0u64; (n as usize).div_ceil(8)];
                if n > 0 && GetRegionData(rgn, n, buf.as_mut_ptr().cast()) == n {
                    let d = &*(buf.as_ptr() as *const RGNDATA);
                    let rects = std::slice::from_raw_parts(d.Buffer.as_ptr() as *const RECT, d.rdh.nCount as usize);
                    out.extend(rects.iter().filter(|r| r.right > r.left && r.bottom > r.top));
                }
            }
            DeleteObject(rgn);
        }
        if out.is_empty() && paint.right > paint.left && paint.bottom > paint.top {
            out.push(*paint);
        }
        // Each piece costs a bind and a copy (~0.6 ms, what painting ~300k pixels costs): pieces near each other
        // are drawn as one, as long as that spares more than it paints over (the children cut it from the screen).
        let area = |r: &RECT| (r.right - r.left) as i64 * (r.bottom - r.top) as i64;
        let mut merged: Vec<RECT> = Vec::new();
        for r in out {
            if let Some(m) = merged.last_mut() {
                let u = RECT { left: m.left.min(r.left), top: m.top.min(r.top), right: m.right.max(r.right), bottom: m.bottom.max(r.bottom) };
                if area(&u) - area(m) - area(&r) <= 1 << 18 {
                    *m = u;
                    continue;
                }
            }
            merged.push(r);
        }
        merged
    }

    /// Draw the piece `r` (client coordinates) of the window, with the window's own coordinates; then
    /// [`Self::end_band`] puts it on the window's paint DC.
    pub fn begin_band(&mut self, r: &RECT) -> bool {
        use windows_sys::Win32::Graphics::Gdi::*;
        if !self.ensure() {
            return false;
        }
        let (w, h) = (r.right - r.left, r.bottom - r.top);
        if self.mem.as_ref().is_none_or(|m| m.w < w || m.h < h) {
            // grows to hold every piece (the header, the status bar: wide and short), unless that's much bigger
            // than any one (a wide header and a tall side strip): then it's this piece's own size, bound anew.
            // Goes with the target when idle.
            let a = |w: i32, h: i32| w as i64 * h as i64;
            let (w, h) = match &self.mem {
                Some(m) if a(m.w.max(w), m.h.max(h)) <= 2 * a(m.w, m.h).max(a(w, h)) => (m.w.max(w), m.h.max(h)),
                _ => (w, h),
            };
            self.mem = None;
            unsafe {
                let screen = GetDC(std::ptr::null_mut());
                let (dc, bmp) = (CreateCompatibleDC(screen), CreateCompatibleBitmap(screen, w, h));
                ReleaseDC(std::ptr::null_mut(), screen);
                if dc.is_null() || bmp.is_null() {
                    if !dc.is_null() { DeleteDC(dc); }
                    if !bmp.is_null() { DeleteObject(bmp); }
                    return false;
                }
                let m = Mem { dc, bmp, old: SelectObject(dc, bmp), w, h };
                let b = windows61::Win32::Foundation::RECT { left: 0, top: 0, right: w, bottom: h };
                if self.dc_rt.as_ref().unwrap().BindDC(windows61::Win32::Graphics::Gdi::HDC(m.dc), &b).is_err() {
                    return false;
                }
                self.mem = Some(m);
            }
        }
        let rt = self.dc_rt.as_ref().unwrap();
        unsafe {
            rt.SetTransform(&windows_numerics::Matrix3x2::translation(-r.left as f32, -r.top as f32));
            rt.BeginDraw();
        }
        self.clip = *r;
        true
    }
    /// Whether `r` reaches into the piece being drawn: what lies wholly outside is skipped, not laid out for nothing.
    pub fn shows(&self, r: &RECT) -> bool {
        r.left < self.clip.right && r.right > self.clip.left && r.top < self.clip.bottom && r.bottom > self.clip.top
    }
    pub fn end_band(&mut self, dc: *mut c_void) {
        self.end_dc();
        if let Some(m) = &self.mem {
            let r = self.clip;
            unsafe {
                windows_sys::Win32::Graphics::Gdi::BitBlt(dc, r.left, r.top, r.right - r.left, r.bottom - r.top, m.dc, 0, 0, windows_sys::Win32::Graphics::Gdi::SRCCOPY);
                // out now: GDI batches a BitBlt, and the frame could reach the screen a frame or more late
                windows_sys::Win32::Graphics::Gdi::GdiFlush();
            }
        }
    }

    /// Draw into `dc`'s 32-bit premultiplied bitmap, `w`×`h` from its top left, cleared to transparent: a layered
    /// window's picture, for `UpdateLayeredWindow`. Text is grayscale (ClearType needs an opaque background).
    pub fn begin_dc(&mut self, dc: *mut c_void, w: i32, h: i32) -> bool {
        unsafe {
            if self.dc_rt.is_none() {
                let props = D2D1_RENDER_TARGET_PROPERTIES {
                    r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
                    pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
                    dpiX: 96.0,
                    dpiY: 96.0,
                    ..Default::default()
                };
                let Ok(rt) = self.d2.CreateDCRenderTarget(&props) else { return false };
                rt.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
                self.brush = rt.CreateSolidColorBrush(&color(0, 1.0), None).ok();
                self.dc_rt = Some(rt);
            }
            let rt = self.dc_rt.as_ref().unwrap();
            let r = windows61::Win32::Foundation::RECT { left: 0, top: 0, right: w, bottom: h };
            if rt.BindDC(windows61::Win32::Graphics::Gdi::HDC(dc), &r).is_err() {
                return false;
            }
            rt.BeginDraw();
            rt.Clear(Some(&color(0, 0.0)));
        }
        true
    }
    pub fn end_dc(&mut self) {
        if let Some(rt) = &self.dc_rt {
            if unsafe { rt.EndDraw(None, None) }.is_err() {
                self.dc_rt = None; // made anew next time
            }
        }
    }

    /// Let go of the pixels (the target's buffer, as big as the window, on the CPU): made again at the next draw.
    /// The bitmaps made on it stay good: a software target's draw on any other of the same factory.
    pub fn release(&mut self) {
        self.kept |= self.rt.is_some() || (self.banded || self.gdi) && self.dc_rt.is_some();
        (self.rt, self.dc_rt, self.brush, self.accent, self.mem) = (None, None, None, None, None);
    }

    /// Make (or resize) the render target. False when there is none to draw with.
    pub fn ensure(&mut self) -> bool {
        if self.banded || self.gdi {
            if self.dc_rt.is_none() {
                let props = D2D1_RENDER_TARGET_PROPERTIES {
                    r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
                    pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_IGNORE },
                    dpiX: 96.0,
                    dpiY: 96.0,
                    ..Default::default()
                };
                let Ok(rt) = (unsafe { self.d2.CreateDCRenderTarget(&props) }) else { return false };
                unsafe { rt.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_CLEARTYPE) };
                self.brush = unsafe { rt.CreateSolidColorBrush(&color(0, 1.0), None).ok() };
                self.accent = unsafe { rt.CreateSolidColorBrush(&color(0x7aa2ff, 1.0), None).ok() };
                self.dc_rt = Some(rt);
                self.mem = None; // bound to the target gone
                if !std::mem::take(&mut self.kept) {
                    self.gen = GEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
            }
            return true;
        }
        let mut c: RECT = unsafe { std::mem::zeroed() };
        unsafe { windows_sys::Win32::UI::WindowsAndMessaging::GetClientRect(self.hwnd, &mut c) };
        let size = D2D_SIZE_U { width: c.right.max(1) as u32, height: c.bottom.max(1) as u32 };
        unsafe {
            if let Some(rt) = &self.rt {
                let now = rt.GetPixelSize();
                if now.width != size.width || now.height != size.height {
                    let _ = rt.Resize(&size);
                }
                return true;
            }
            let props = D2D1_RENDER_TARGET_PROPERTIES {
                // on the CPU: same antialiasing, and the GPU driver (~50 MB per process) never loads
                // (measured: GPU costs +66 MB private for no clear CPU gain when scrolling)
                r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
                pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_IGNORE },
                dpiX: 96.0,
                dpiY: 96.0,
                ..Default::default()
            };
            // IMMEDIATELY: don't block on vsync here, the animation loop already paces frames with DwmFlush
            let hp = D2D1_HWND_RENDER_TARGET_PROPERTIES { hwnd: HWND(self.hwnd), pixelSize: size, presentOptions: D2D1_PRESENT_OPTIONS_IMMEDIATELY };
            let Ok(rt) = self.d2.CreateHwndRenderTarget(&props, &hp) else { return false };
            rt.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_CLEARTYPE);
            self.brush = rt.CreateSolidColorBrush(&color(0, 1.0), None).ok();
            self.accent = rt.CreateSolidColorBrush(&color(0x7aa2ff, 1.0), None).ok();
            self.rt = Some(rt);
            if !std::mem::take(&mut self.kept) {
                self.gen = GEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        }
        true
    }

    pub fn begin(&mut self) -> bool {
        if self.gdi && !self.banded {
            // the whole window as one piece ([`Self::end`] copies it out)
            let mut c: RECT = unsafe { std::mem::zeroed() };
            unsafe { windows_sys::Win32::UI::WindowsAndMessaging::GetClientRect(self.hwnd, &mut c) };
            c.right = c.right.max(1);
            c.bottom = c.bottom.max(1);
            return self.begin_band(&c);
        }
        if !self.ensure() {
            return false;
        }
        unsafe { self.rt().BeginDraw() };
        true
    }

    pub fn end(&mut self) {
        if self.gdi && !self.banded {
            unsafe {
                let dc = windows_sys::Win32::Graphics::Gdi::GetDC(self.hwnd);
                self.end_band(dc);
                windows_sys::Win32::Graphics::Gdi::ReleaseDC(self.hwnd, dc);
            }
            return;
        }
        let Some(rt) = &self.rt else { return };
        if let Err(e) = unsafe { rt.EndDraw(None, None) } {
            if e.code() == D2DERR_RECREATE_TARGET {
                // the GPU was reset: start over with a new target (and new bitmaps) on the next paint
                self.rt = None;
                self.brush = None;
                self.accent = None;
                unsafe { windows_sys::Win32::Graphics::Gdi::InvalidateRect(self.hwnd, std::ptr::null(), 0) };
            }
        }
    }

    fn rt(&self) -> &ID2D1RenderTarget {
        match &self.rt {
            Some(rt) => rt,
            None => self.dc_rt.as_ref().unwrap(),
        }
    }
    fn b(&self, c: u32, a: f32) -> &Brush {
        let b = self.brush.as_ref().unwrap();
        unsafe { b.SetColor(&color(c, a)) };
        b
    }

    pub fn clear(&self, c: u32) {
        unsafe { self.rt().Clear(Some(&color(c, 1.0))) };
    }

    pub fn fill(&self, r: &RECT, c: u32, a: f32) {
        unsafe { self.rt().FillRectangle(&rf(r), self.b(c, a)) };
    }

    /// Rounded box like a CSS one: background over the whole box, a 1 px border inside its edge.
    pub fn rrect(&self, r: &RECT, rad: f32, fill: Option<u32>, border: Option<u32>) {
        self.rrect_a(r, rad, fill, border, 1.0);
    }
    pub fn rrect_a(&self, r: &RECT, rad: f32, fill: Option<u32>, border: Option<u32>, a: f32) {
        unsafe {
            let rt = self.rt();
            if let Some(c) = fill {
                rt.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: rf(r), radiusX: rad, radiusY: rad }, self.b(c, a));
            }
            if let Some(c) = border {
                let mut i = rf(r);
                (i.left, i.top, i.right, i.bottom) = (i.left + 0.5, i.top + 0.5, i.right - 0.5, i.bottom - 0.5);
                let rad = (rad - 0.5).max(0.0);
                rt.DrawRoundedRectangle(&D2D1_ROUNDED_RECT { rect: i, radiusX: rad, radiusY: rad }, self.b(c, a), 1.0, None);
            }
        }
    }

    /// Box with its own radius per corner (top-left, top-right, bottom-right, bottom-left): a segmented control.
    pub fn corners(&self, r: &RECT, radii: [f32; 4], fill: u32, border: u32) {
        unsafe {
            if let Some(g) = self.path(rf(r), radii) {
                self.rt().FillGeometry(&g, self.b(fill, 1.0), None);
            }
            let mut i = rf(r);
            (i.left, i.top, i.right, i.bottom) = (i.left + 0.5, i.top + 0.5, i.right - 0.5, i.bottom - 0.5);
            if let Some(g) = self.path(i, radii.map(|x| (x - 0.5).max(0.0))) {
                self.rt().DrawGeometry(&g, self.b(border, 1.0), 1.0, None);
            }
        }
    }

    unsafe fn path(&self, r: D2D_RECT_F, [tl, tr, br, bl]: [f32; 4]) -> Option<ID2D1PathGeometry> {
        let g = self.d2.CreatePathGeometry().ok()?;
        let s = g.Open().ok()?;
        let arc = |x: f32, y: f32, rad: f32| {
            if rad > 0.0 {
                s.AddArc(&D2D1_ARC_SEGMENT { point: v(x, y), size: D2D_SIZE_F { width: rad, height: rad }, rotationAngle: 0.0, sweepDirection: D2D1_SWEEP_DIRECTION_CLOCKWISE, arcSize: D2D1_ARC_SIZE_SMALL });
            }
        };
        s.BeginFigure(v(r.left + tl, r.top), D2D1_FIGURE_BEGIN_FILLED);
        s.AddLine(v(r.right - tr, r.top));
        arc(r.right, r.top + tr, tr);
        s.AddLine(v(r.right, r.bottom - br));
        arc(r.right - br, r.bottom, br);
        s.AddLine(v(r.left + bl, r.bottom));
        arc(r.left, r.bottom - bl, bl);
        s.AddLine(v(r.left, r.top + tl));
        arc(r.left + tl, r.top, tl);
        s.EndFigure(D2D1_FIGURE_END_CLOSED);
        s.Close().ok()?;
        Some(g)
    }

    /// A browser tab: rounded top corners, and at its foot concave flares of radius `flare` that run out into the
    /// line under the tab strip. `border` outlines the sides and the top (not the foot: the tab opens onto what's below).
    pub fn tab(&self, r: &RECT, rad: f32, flare: f32, fill: u32, border: Option<u32>) {
        let r = rf(r);
        let shape = |closed: bool, inset: f32| -> Option<ID2D1PathGeometry> {
            unsafe {
                let g = self.d2.CreatePathGeometry().ok()?;
                let s = g.Open().ok()?;
                let arc = |x: f32, y: f32, rad: f32, cw: bool| {
                    let dir = if cw { D2D1_SWEEP_DIRECTION_CLOCKWISE } else { D2D1_SWEEP_DIRECTION_COUNTER_CLOCKWISE };
                    s.AddArc(&D2D1_ARC_SEGMENT { point: v(x, y), size: D2D_SIZE_F { width: rad, height: rad }, rotationAngle: 0.0, sweepDirection: dir, arcSize: D2D1_ARC_SIZE_SMALL });
                };
                let (l, t, rr, b) = (r.left + inset, r.top + inset, r.right - inset, r.bottom);
                let (rad, fl) = ((rad - inset).max(0.0), flare + inset);
                s.BeginFigure(v(l - fl, b), if closed { D2D1_FIGURE_BEGIN_FILLED } else { D2D1_FIGURE_BEGIN_HOLLOW });
                arc(l, b - fl, fl, false);
                s.AddLine(v(l, t + rad));
                arc(l + rad, t, rad, true);
                s.AddLine(v(rr - rad, t));
                arc(rr, t + rad, rad, true);
                s.AddLine(v(rr, b - fl));
                arc(rr + fl, b, fl, false);
                s.EndFigure(if closed { D2D1_FIGURE_END_CLOSED } else { D2D1_FIGURE_END_OPEN });
                s.Close().ok()?;
                Some(g)
            }
        };
        unsafe {
            if let Some(g) = shape(true, 0.0) {
                self.rt().FillGeometry(&g, self.b(fill, 1.0), None);
            }
            if let (Some(c), Some(g)) = (border, shape(false, 0.5)) {
                self.rt().DrawGeometry(&g, self.b(c, 1.0), 1.0, None);
            }
        }
    }

    pub fn circle(&self, x: f32, y: f32, rad: f32, fill: u32, a: f32) {
        unsafe { self.rt().FillEllipse(&D2D1_ELLIPSE { point: v(x, y), radiusX: rad, radiusY: rad }, self.b(fill, a)) };
    }
    pub fn circle_line(&self, x: f32, y: f32, rad: f32, c: u32, width: f32) {
        unsafe { self.rt().DrawEllipse(&D2D1_ELLIPSE { point: v(x, y), radiusX: rad, radiusY: rad }, self.b(c, 1.0), width, None) };
    }

    /// A small chevron pointing down (or up), centered on (x, y), `half` px wide on each side.
    pub fn chevron(&self, x: f32, y: f32, half: f32, down: bool, c: u32, width: f32) {
        let d = if down { half / 2.0 } else { -half / 2.0 };
        unsafe {
            let Ok(g) = self.d2.CreatePathGeometry() else { return };
            let Ok(s) = g.Open() else { return };
            s.BeginFigure(v(x - half, y - d), D2D1_FIGURE_BEGIN_HOLLOW);
            s.AddLine(v(x, y + d));
            s.AddLine(v(x + half, y - d));
            s.EndFigure(D2D1_FIGURE_END_OPEN);
            if s.Close().is_ok() {
                self.rt().DrawGeometry(&g, self.b(c, 1.0), width, self.round.as_ref());
            }
        }
    }

    /// A × centred on (x, y), `half` from the middle to each corner.
    pub fn cross(&self, x: f32, y: f32, half: f32, c: u32, width: f32) {
        unsafe {
            let Ok(g) = self.d2.CreatePathGeometry() else { return };
            let Ok(s) = g.Open() else { return };
            for (a, b) in [((x - half, y - half), (x + half, y + half)), ((x - half, y + half), (x + half, y - half))] {
                s.BeginFigure(v(a.0, a.1), D2D1_FIGURE_BEGIN_HOLLOW);
                s.AddLine(v(b.0, b.1));
                s.EndFigure(D2D1_FIGURE_END_OPEN);
            }
            if s.Close().is_ok() {
                self.rt().DrawGeometry(&g, self.b(c, 1.0), width, self.round.as_ref());
            }
        }
    }

    /// An open line through `pts`, round-capped.
    pub fn lines(&self, pts: &[(f32, f32)], c: u32, width: f32) {
        let Some(&(x0, y0)) = pts.first() else { return };
        unsafe {
            let Ok(g) = self.d2.CreatePathGeometry() else { return };
            let Ok(s) = g.Open() else { return };
            s.BeginFigure(v(x0, y0), D2D1_FIGURE_BEGIN_HOLLOW);
            for &(x, y) in &pts[1..] {
                s.AddLine(v(x, y));
            }
            s.EndFigure(D2D1_FIGURE_END_OPEN);
            if s.Close().is_ok() {
                self.rt().DrawGeometry(&g, self.b(c, 1.0), width, self.round.as_ref());
            }
        }
    }

    /// A check mark centred on (x, y), `half` wide on each side.
    pub fn check(&self, x: f32, y: f32, half: f32, c: u32, width: f32) {
        unsafe {
            let Ok(g) = self.d2.CreatePathGeometry() else { return };
            let Ok(s) = g.Open() else { return };
            s.BeginFigure(v(x - half, y), D2D1_FIGURE_BEGIN_HOLLOW);
            s.AddLine(v(x - half * 0.3, y + half * 0.7));
            s.AddLine(v(x + half, y - half * 0.7));
            s.EndFigure(D2D1_FIGURE_END_OPEN);
            if s.Close().is_ok() {
                self.rt().DrawGeometry(&g, self.b(c, 1.0), width, self.round.as_ref());
            }
        }
    }

    /// A horizontal arrow centred on (x, y), `half` from the middle to either end: a shaft and a round-capped head.
    pub fn arrow(&self, x: f32, y: f32, half: f32, right: bool, c: u32, width: f32) {
        let k = if right { 1.0 } else { -1.0 };
        let (tip, head) = (x + k * half, half * 0.62);
        unsafe {
            let Ok(g) = self.d2.CreatePathGeometry() else { return };
            let Ok(s) = g.Open() else { return };
            s.BeginFigure(v(x - k * half, y), D2D1_FIGURE_BEGIN_HOLLOW);
            s.AddLine(v(tip, y));
            s.EndFigure(D2D1_FIGURE_END_OPEN);
            s.BeginFigure(v(tip - k * head, y - head), D2D1_FIGURE_BEGIN_HOLLOW);
            s.AddLine(v(tip, y));
            s.AddLine(v(tip - k * head, y + head));
            s.EndFigure(D2D1_FIGURE_END_OPEN);
            if s.Close().is_ok() {
                self.rt().DrawGeometry(&g, self.b(c, 1.0), width, self.round.as_ref());
            }
        }
    }

    /// Text at a whole-pixel origin (crisp ClearType), clipped to its layout box.
    pub fn text(&self, t: &Text, x: i32, y: i32, c: u32) {
        self.text_a(t, x, y, c, 1.0);
    }

    /// [`Canvas::text`] at opacity `a`.
    pub fn text_a(&self, t: &Text, x: i32, y: i32, c: u32, a: f32) {
        let opts = D2D1_DRAW_TEXT_OPTIONS_CLIP | D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT;
        unsafe { self.rt().DrawTextLayout(v(x as f32, y as f32), t, self.b(c, a), opts) };
    }

    /// Draw only inside `r` until [`Canvas::unclip`].
    pub fn clip(&self, r: &RECT) {
        unsafe { self.rt().PushAxisAlignedClip(&rf(r), D2D1_ANTIALIAS_MODE_ALIASED) };
    }
    pub fn unclip(&self) {
        unsafe { self.rt().PopAxisAlignedClip() };
    }

    pub fn bitmap(&self, b: &Bitmap, dst: &RECT, a: f32) {
        unsafe { self.rt().DrawBitmap(b, Some(&rf(dst)), a, D2D1_BITMAP_INTERPOLATION_MODE_LINEAR, None) };
    }

    /// Premultiplied BGRA pixels as a bitmap of this target.
    pub fn make_bitmap(&mut self, px: &[u8], w: i32, h: i32) -> Option<Bitmap> {
        if !self.ensure() || w <= 0 || h <= 0 {
            return None;
        }
        let props = D2D1_BITMAP_PROPERTIES { pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED }, dpiX: 96.0, dpiY: 96.0 };
        unsafe { self.rt().CreateBitmap(D2D_SIZE_U { width: w as u32, height: h as u32 }, Some(px.as_ptr() as *const c_void), (w * 4) as u32, &props).ok() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    /// `Canvas::release` keeps its bitmaps on this: one software target's bitmap draws on another of the factory.
    #[test]
    fn bitmap_outlives_its_software_target() {
        unsafe {
            use windows61::Win32::Graphics::Gdi::*;
            let f = factory().unwrap();
            let props = D2D1_RENDER_TARGET_PROPERTIES {
                r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
                pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
                dpiX: 96.0,
                dpiY: 96.0,
                ..Default::default()
            };
            let dc = CreateCompatibleDC(None);
            let bm = CreateCompatibleBitmap(GetDC(None), 64, 64);
            SelectObject(dc, bm.into());
            let r = windows61::Win32::Foundation::RECT { left: 0, top: 0, right: 64, bottom: 64 };
            let a = f.CreateDCRenderTarget(&props).unwrap();
            a.BindDC(dc, &r).unwrap();
            let px = vec![255u8; 16 * 16 * 4];
            let bp = D2D1_BITMAP_PROPERTIES { pixelFormat: props.pixelFormat, dpiX: 96.0, dpiY: 96.0 };
            let b = a.CreateBitmap(D2D_SIZE_U { width: 16, height: 16 }, Some(px.as_ptr() as *const c_void), 64, &bp).unwrap();
            drop(a);
            let t = f.CreateDCRenderTarget(&props).unwrap();
            t.BindDC(dc, &r).unwrap();
            t.BeginDraw();
            t.DrawBitmap(&b, None, 1.0, D2D1_BITMAP_INTERPOLATION_MODE_LINEAR, None);
            let e = t.EndDraw(None, None);
            assert!(e.is_ok());
            assert_eq!((GetPixel(dc, 5, 5).0, GetPixel(dc, 40, 40).0), (0xffffff, 0));
        }
    }

}
