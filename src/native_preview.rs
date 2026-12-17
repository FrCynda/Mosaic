//! The preview pane at the right of the list (Alt+P): the one selected file, shown or played.
//! - video and audio play with Media Foundation (MFPlay), under our own play / seek / time bar
//! - documents (PDF, Office, …) use the preview handler Explorer's preview pane would, which Windows runs in its
//!   own process (prevhost), so a misbehaving handler can't take the app down and its memory isn't ours
//! - text and code are drawn here
//! - pictures, and anything else, come from the shell's thumbnail helper at the pane's size (else the file's icon)

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ptr::{null, null_mut};
use std::time::{Duration, Instant};

use windows::core::{Interface, BSTR, PCWSTR, PWSTR};
use windows::Win32::Foundation::{COLORREF, HWND as WinHwnd, RECT as WinRect};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{D3D11CreateDevice, ID3D11Multithread, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION};
use windows::Win32::Media::MediaFoundation::{
    IMFDXGIDeviceManager, IMFMediaEngine, IMFMediaEngineClassFactory, IMFMediaEngineEx, IMFMediaEngineNotify, MFCreateAttributes, MFCreateDXGIDeviceManager, MFStartup,
    CLSID_MFMediaEngineClassFactory, MF_MEDIA_ENGINE_CALLBACK, MF_MEDIA_ENGINE_DXGI_MANAGER, MF_MEDIA_ENGINE_PLAYBACK_HWND,
};
use windows::Win32::System::Com::{CLSIDFromString, CoCreateInstance, IStream, CLSCTX_INPROC_SERVER, CLSCTX_LOCAL_SERVER};
use windows::Win32::UI::Shell::PropertiesSystem::{IInitializeWithFile, IInitializeWithStream};
use windows::Win32::UI::Shell::{
    AssocQueryStringW, IInitializeWithItem, IPreviewHandler, IPreviewHandlerVisuals, IShellItem, SHCreateItemFromParsingName, SHCreateStreamOnFileEx,
    ASSOCF, ASSOCSTR_SHELLEXTENSION,
};
use windows::Win32::Graphics::DirectWrite::*;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{BeginPaint, EndPaint, GetStockObject, InvalidateRect, BLACK_BRUSH, PAINTSTRUCT};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::{SetWindowTheme, TTTOOLINFOW, WM_MOUSELEAVE};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::gfx::{self, Bitmap, Canvas, Gfx};
use super::{gdi, inside, pixels, png_pixels, put, put_mid, shell, theme, w, wz, xy};

const VIDEO: &[&str] = &["mp4", "m4v", "mkv", "webm", "avi", "wmv", "asf", "mov", "mpg", "mpeg", "m2ts", "mts", "3gp", "3g2"];
const AUDIO: &[&str] = &["mp3", "m4a", "aac", "wav", "flac", "wma", "ogg", "oga", "opus", "aif", "aiff", "amr", "ac3"];
const IMAGES: &[&str] = &["jpg", "jpeg", "jfif", "png", "bmp", "webp", "tif", "tiff", "ico", "heic", "heif", "avif", "jxr", "dds", "tga", "psd",
    "cr2", "cr3", "nef", "arw", "dng", "orf", "rw2", "raf", "srw", "pef"]; // camera RAW: the shell's codec (Raw Image Extension)
/// Shown as text even when Windows has a (white, plain) preview handler for them.
use crate::extract::{looks_text, OFFICE, TEXTS};
/// Text past this is cut, so opening a huge log stays instant.
const TEXT_MAX: usize = 256 * 1024;
const T_MEDIA: usize = 1;
const T_GIF: usize = 2;
/// A decoded GIF frame: premultiplied BGRA, width, height, delay (ms).
type GifFrame = (Vec<u8>, i32, i32, u32);
const T_AUTO: usize = 3;
const WM_ICON: u32 = WM_APP + 11;
const WM_PAGE: u32 = WM_APP + 12; // lParam: a boxed `Page`
const WM_PIC: u32 = WM_APP + 13; // lParam: a boxed (path, PNG): the picture again, bigger, for a zoom
const T_ZOOM: usize = 4;
/// A PDF's pages past this aren't drawn (a note says how many there are).
const PDF_MAX: u32 = 50;
/// Bumped when the pane shows something else: the thread drawing a PDF's pages stops.
static PDF_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// From the PDF thread: (PDF_GEN, pages in the file (0: couldn't open it), page, its PNG).
type Page = (u64, u32, usize, Option<Vec<u8>>);
/// Folder and archive listings are cut after this many entries.
const LIST_MAX: usize = 2000;
const ARCHIVES: &[&str] = &["zip", "jar", "war", "apk", "vsix", "nupkg", "whl", "7z", "rar", "tar", "gz", "tgz", "bz2", "xz", "zst", "iso", "cab"];
/// Width (CSS px) of the divider strip at the pane's left.
pub const GAP: i32 = 8;

pub enum Target {
    Note(&'static str),
    File { path: String, name: String, detail: String },
}

enum Body {
    Note(&'static str),
    Props, // the Details tab: what Explorer's details pane lists
    Picture,
    Text,
    Dir, // a folder's contents as clickable rows with icons
    Media,
    Handler,
    Anim, // animated GIF, decoded and played frame-by-frame ourselves
    Pages, // a PDF's pages, drawn by Windows (Windows.Data.Pdf), one under another
}

pub struct Preview {
    pub hwnd: HWND,
    video: HWND, // MFPlay draws the video into this child
    gfx: Gfx,
    cv: Canvas,
    mono: Option<gfx::Format>,
    scale: f64,
    key: String, // the path shown (or the note), so re-selecting the same file changes nothing
    title: String,
    detail: String,
    body: Body,
    note: &'static str, // under a fallback picture
    png: Option<Vec<u8>>,
    pic: Option<(Bitmap, i32, i32, u32, i32)>, // decoded for canvas `gen` at box size
    text: Vec<u16>,
    layout: Option<gfx::Text>,
    text_h: f32,
    scroll: f32,
    cut: bool,
    player: Option<IMFMediaEngine>, // the media engine (Edge's player): MFPlay can't open AV1, this can
    audio: bool,
    started: Instant,
    drag: Option<Bar>, // dragging the seek or volume bar
    vol: f32,          // 0–1, kept from file to file
    muted: bool,
    icons: Option<gfx::Format>, // Segoe MDL2 Assets: play, pause, speaker
    live: bool, // its divider is being dragged: stretch the picture, keep the text's wrap, until it's let go
    grip: f32,  // how lit the divider's grip is
    handler: Option<IPreviewHandler>,
    gif: Option<GifFrame>,                                  // the frame on screen
    gif_rx: Option<std::sync::mpsc::Receiver<GifFrame>>,    // the next few, from the decoding thread
    gif_bmp: Option<(Bitmap, u32)>, // current frame's bitmap, and the canvas `gen` it was made for
    grab: i32,          // dragging the scrollbar thumb: where it was grabbed, from its top
    auto: Option<Auto>, // middle-click autoscroll
    rows: Vec<Entry>,   // Body::Dir: the folder's entries
    ent_png: HashMap<String, Vec<u8>>, // shell icons by `Entry::key`
    ent_bmp: HashMap<String, (Bitmap, u32)>,
    ent_asked: HashSet<String>,
    hot: Option<usize>,
    press: Option<usize>,
    tracking: bool,
    show: u8,                      // the bar's toggles: 1 Preview, 2 Details, 3 both (Details under the preview)
    props: Vec<(String, String)>,  // the Details: name and value
    bar_hot: Option<Btn>,          // the bar's button pointed at
    pdf: Vec<(f32, Option<Vec<u8>>)>, // Body::Pages: each page's height per unit of width, and its PNG once drawn
    pdf_bmp: HashMap<usize, (Bitmap, u32)>, // the pages on screen, decoded (canvas `gen`)
    pdf_total: u32,                // pages in the file (only the first `PDF_MAX` are drawn)
    pdf_w: u32,                    // the width they're drawn at (more once zoomed in)
    pdf_path: String,
    fmt: Option<gfx::Format>,      // Body::Text in another font than Consolas: Markdown's, a font file's own
    spans: Vec<(u32, u32, Span)>,  // … and how parts of it look (UTF-16 offsets into `text`)
    zoom: f32,                     // Ctrl+wheel on a picture or a PDF: 1 fits it
    pan: (f32, f32),               // a zoomed picture: its centre off the box's; a PDF: (its horizontal scroll, -)
    pan_from: (i32, i32, f32, f32), // dragging it about: where the press was, and `pan` (a PDF's: and `scroll`) then
    asked: i32,                    // the picture's size fetched (zooming in asks for a bigger one)
    looping: bool,                 // a video starts again at its end (its toggle under the seek bar), kept from file to file
    autoplay: bool,                // media plays as it's shown (else it waits, paused at its start)
    opt_hot: Option<Opt>,          // the media toggle pointed at
    tip: HWND,                     // the toggles' tooltip
}

/// How a part of `Preview::text` looks.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Span {
    H(u8), // a heading, level 1–6
    Bold,
    Italic,
    Code,
    Strike,
    Link,
    Size(f32), // px at 96 dpi
}

/// The pane's top bar: two toggles, Preview and Details; both on shows the details under the preview.
#[derive(Clone, Copy, PartialEq)]
enum Btn {
    Preview,
    Details,
}

struct Entry {
    name: String,
    path: String,
    dir: bool,
    size: u64,
}

impl Entry {
    /// What the icon is cached under: one per folder/extension, except types whose icon is the file's own.
    fn key(&self) -> String {
        let ext = std::path::Path::new(&self.name).extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
        if self.dir {
            "\\dir".into()
        } else if matches!(ext.as_str(), "" | "exe" | "lnk" | "ico" | "url" | "scr" | "msi" | "cur" | "appx") {
            self.path.clone()
        } else {
            format!(".{ext}")
        }
    }
}

struct Auto {
    x: i32,
    y: i32,
    t0: Instant,
    moved: bool,
    last: Instant,
}

#[derive(Clone, Copy, PartialEq)]
enum Bar {
    Seek,
    Volume,
    Thumb,
    Pan, // a zoomed picture, or a PDF's pages, held and moved
}

/// The media controls' icon toggles (a tooltip names each).
#[derive(Clone, Copy, PartialEq)]
enum Opt {
    Loop,
    Autoplay,
}

/// The media engine's event sink, by hand: an object (one a window, never freed) that only notes that the file
/// failed to open (`MF_MEDIA_ENGINE_EVENT_ERROR`, from any thread); `tick` looks at the flag.
#[repr(C)]
struct EngineNotify(*const NotifyVtbl, std::sync::atomic::AtomicBool);
unsafe impl Sync for EngineNotify {}
#[repr(C)]
struct NotifyVtbl {
    query: unsafe extern "system" fn(*mut std::ffi::c_void, *const windows::core::GUID, *mut *mut std::ffi::c_void) -> windows::core::HRESULT,
    add_ref: unsafe extern "system" fn(*mut std::ffi::c_void) -> u32,
    release: unsafe extern "system" fn(*mut std::ffi::c_void) -> u32,
    event: unsafe extern "system" fn(*mut std::ffi::c_void, u32, usize, u32) -> windows::core::HRESULT,
}
/// This window's (each window has a thread of its own, and its own video playing).
fn notify() -> &'static EngineNotify {
    // ponytail: 16 bytes kept per window ever opened, for an object the engine may still call after it is shut down
    thread_local!(static N: &'static EngineNotify = Box::leak(Box::new(EngineNotify(&NOTIFY_VTBL, std::sync::atomic::AtomicBool::new(false)))));
    N.with(|n| *n)
}
unsafe extern "system" fn notify_query(this: *mut std::ffi::c_void, iid: *const windows::core::GUID, out: *mut *mut std::ffi::c_void) -> windows::core::HRESULT {
    use windows::core::IUnknown;
    if *iid != IUnknown::IID && *iid != windows::Win32::Media::MediaFoundation::IMFMediaEngineNotify::IID {
        *out = std::ptr::null_mut();
        return windows::Win32::Foundation::E_NOINTERFACE;
    }
    *out = this;
    windows::core::HRESULT(0)
}
unsafe extern "system" fn notify_ref(_: *mut std::ffi::c_void) -> u32 {
    2 // a static: never freed
}
unsafe extern "system" fn notify_event(this: *mut std::ffi::c_void, event: u32, _: usize, _: u32) -> windows::core::HRESULT {
    if event == 5 {
        (*(this as *const EngineNotify)).1.store(true, std::sync::atomic::Ordering::Relaxed); // MF_MEDIA_ENGINE_EVENT_ERROR
    }
    windows::core::HRESULT(0)
}
static NOTIFY_VTBL: NotifyVtbl = NotifyVtbl { query: notify_query, add_ref: notify_ref, release: notify_ref, event: notify_event };

thread_local!(static PV: RefCell<Option<Preview>> = const { RefCell::new(None) });

impl Drop for Preview {
    /// The window closed with a video in it: one engine fewer (its own release does the rest).
    fn drop(&mut self) {
        if self.player.is_some() {
            ENGINES.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

/// One D3D11 device for every media engine, in every window of the process. Left to itself, each engine makes its
/// own and the GPU driver never lets go of it (measured: ~13 driver threads and ~30 MB kept per video previewed).
fn dxgi() -> Option<IMFDXGIDeviceManager> {
    shared().map(|s| s.0.clone())
}
struct Shared(IMFDXGIDeviceManager, windows::Win32::Graphics::Direct3D11::ID3D11Device);
unsafe impl Send for Shared {}
unsafe impl Sync for Shared {} // the manager is free-threaded, its device multithread-protected (below)
fn shared() -> Option<&'static Shared> {
    static M: std::sync::OnceLock<Option<Shared>> = std::sync::OnceLock::new();
    M.get_or_init(|| unsafe { new_dxgi() }).as_ref()
}
/// Media engines alive in the process, and whether the device was trimmed since the last one went.
static ENGINES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static TRIMMED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);
/// No video left playing anywhere: the driver hands back what it holds for the device, which stays (made again,
/// it would leak).
pub fn trim_video() {
    use std::sync::atomic::Ordering::*;
    if ENGINES.load(Relaxed) != 0 || TRIMMED.swap(true, Relaxed) {
        return;
    }
    if let Some(Shared(_, dev)) = shared() {
        unsafe {
            if let Ok(cx) = dev.GetImmediateContext() {
                cx.ClearState();
                cx.Flush();
            }
            if let Ok(d) = dev.cast::<windows::Win32::Graphics::Dxgi::IDXGIDevice3>() {
                d.Trim();
            }
        }
    }
}
unsafe fn new_dxgi() -> Option<Shared> {
    let mut dev = None;
    let flags = D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT;
    D3D11CreateDevice(None, D3D_DRIVER_TYPE_HARDWARE, Default::default(), flags, None, D3D11_SDK_VERSION, Some(&mut dev), None, None).ok()?;
    let dev = dev?;
    // the engines' threads share it
    if let Ok(mt) = dev.cast::<ID3D11Multithread>() {
        let _ = mt.SetMultithreadProtected(true);
    }
    let (mut token, mut mgr) = (0, None);
    MFCreateDXGIDeviceManager(&mut token, &mut mgr).ok()?;
    let mgr = mgr?;
    mgr.ResetDevice(&dev, token).ok()?;
    Some(Shared(mgr, dev))
}

/// Run `f` on the pane. `None` while it is busy further up the stack: a preview handler's cross-process call
/// pumps messages, so our window procedures can run inside it.
fn with<R>(f: impl FnOnce(&mut Preview) -> R) -> Option<R> {
    PV.with(|p| p.try_borrow_mut().ok().and_then(|mut g| g.as_mut().map(f)))
}

/// Make the (hidden) pane as a child of `parent`. Returns its window.
/// `show`: what the bar's toggles were left at (1 Preview, 2 Details, 3 both; see [`mode`]); `looping`: videos
/// start again at their end; `autoplay`: media plays as it's shown.
pub unsafe fn create(parent: HWND, scale: f64, show: u8, looping: bool, autoplay: bool) -> HWND {
    static CLASS: std::sync::Once = std::sync::Once::new();
    let (pc, vc) = (wz("MosaicPreview"), wz("MosaicVideo"));
    let inst = GetModuleHandleW(null());
    CLASS.call_once(|| {
        let mut wc: WNDCLASSEXW = std::mem::zeroed();
        wc.cbSize = size_of::<WNDCLASSEXW>() as u32;
        wc.hInstance = inst;
        wc.hCursor = LoadCursorW(null_mut(), IDC_ARROW);
        wc.lpfnWndProc = Some(preview_proc);
        wc.lpszClassName = pc.as_ptr();
        wc.style = CS_DBLCLKS; // a double-click zooms a picture in, or back
        RegisterClassExW(&wc);
        wc.style = 0;
        wc.lpfnWndProc = Some(video_proc);
        wc.hbrBackground = GetStockObject(BLACK_BRUSH);
        wc.lpszClassName = vc.as_ptr();
        RegisterClassExW(&wc);
    });
    let hwnd = CreateWindowExW(0, pc.as_ptr(), null(), WS_CHILD | WS_CLIPCHILDREN, 0, 0, 10, 10, parent, null_mut(), inst, null());
    let video = CreateWindowExW(0, vc.as_ptr(), null(), WS_CHILD, 0, 0, 10, 10, hwnd, null_mut(), inst, null());
    let tip = CreateWindowExW(WS_EX_TOPMOST, wz("tooltips_class32").as_ptr(), null(), 0x02 | 0x01, 0, 0, 0, 0, hwnd, null_mut(), inst, null()); // TTS_NOPREFIX | TTS_ALWAYSTIP
    SetWindowTheme(tip, wz("DarkMode_Explorer").as_ptr(), null());
    super::add_tip(tip, hwnd, true);
    if let Ok(gfx) = Gfx::new(scale, crate::i18n::rtl()) {
        let p = Preview {
            hwnd,
            video,
            cv: Canvas::new(hwnd, &gfx),
            mono: mono(&gfx, scale),
            icons: icons(&gfx, scale),
            gfx,
            scale,
            key: String::new(),
            title: String::new(),
            detail: String::new(),
            body: Body::Note(""),
            note: "",
            png: None,
            pic: None,
            text: Vec::new(),
            layout: None,
            text_h: 0.0,
            scroll: 0.0,
            cut: false,
            player: None,
            audio: false,
            started: Instant::now(),
            drag: None,
            vol: 1.0,
            muted: false,
            live: false,
            grip: 0.0,
            handler: None,
            gif: None,
            gif_rx: None,
            gif_bmp: None,
            grab: 0,
            auto: None,
            rows: Vec::new(),
            ent_png: HashMap::new(),
            ent_bmp: HashMap::new(),
            ent_asked: HashSet::new(),
            hot: None,
            press: None,
            tracking: false,
            show: if (1..=3).contains(&show) { show } else { 1 },
            props: Vec::new(),
            bar_hot: None,
            pdf: Vec::new(),
            pdf_bmp: HashMap::new(),
            pdf_total: 0,
            pdf_w: 0,
            pdf_path: String::new(),
            fmt: None,
            spans: Vec::new(),
            zoom: 1.0,
            pan: (0.0, 0.0),
            pan_from: (0, 0, 0.0, 0.0),
            asked: 0,
            looping,
            autoplay,
            opt_hot: None,
            tip,
        };
        PV.with(|c| *c.borrow_mut() = Some(p));
    }
    hwnd
}

/// The bar's toggles, for the settings: 1 Preview, 2 Details, 3 both.
pub fn mode() -> u8 {
    with(|p| p.show).unwrap_or(1)
}

/// Videos start again at their end (for the settings).
pub fn looping() -> bool {
    with(|p| p.looping).unwrap_or(true)
}

/// Media plays as it's shown (for the settings).
pub fn autoplay() -> bool {
    with(|p| p.autoplay).unwrap_or(true)
}

/// Show `t`. Returns (path, px) when the pane wants the shell's picture of a file at that size: the caller fetches
/// it off this thread and hands it to [`got_pic`].
pub fn show(t: Target) -> Option<(String, i32)> {
    with(|p| p.show(t)).flatten()
}

/// The picture of `path` that fits `size` (any thread): an SVG drawn here, anything else by the shell.
pub fn picture(path: &str, size: i32) -> Option<Vec<u8>> {
    let e = std::path::Path::new(path).extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    if matches!(e.as_str(), "svg" | "svgz") {
        if let Some(png) = svg_png(path, size) {
            return Some(png);
        }
    }
    super::shell::thumbnail(path, size, false)
}

/// An SVG drawn to fit `size` (on white, as a browser shows one), as PNG. Text isn't drawn (resvg built without it).
fn svg_png(path: &str, size: i32) -> Option<Vec<u8>> {
    use resvg::{tiny_skia, usvg};
    let data = std::fs::read(path).ok().filter(|d| d.len() < 32 << 20)?;
    let tree = usvg::Tree::from_data(&data, &usvg::Options::default()).ok()?;
    let (w, h) = (tree.size().width(), tree.size().height());
    let k = size as f32 / w.max(h);
    let mut pm = tiny_skia::Pixmap::new((w * k).round().max(1.0) as u32, (h * k).round().max(1.0) as u32)?;
    pm.fill(tiny_skia::Color::WHITE);
    resvg::render(&tree, tiny_skia::Transform::from_scale(k, k), &mut pm.as_mut());
    crate::infrastructure::icons::encode_png(pm.data(), pm.width(), pm.height()) // opaque: premultiplied is straight
}

/// Draw a PDF's pages `width` px wide, one by one, on a thread of its own (Windows.Data.Pdf), each posted back.
fn pdf_pages(hwnd: HWND, path: String, width: u32, gen: u64, first: u32) {
    use windows::Data::Pdf::{PdfDocument, PdfPageRenderOptions};
    use windows::Storage::Streams::{Buffer, DataReader, InMemoryRandomAccessStream, InputStreamOptions};
    let hw = hwnd as isize;
    std::thread::spawn(move || unsafe {
        let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
        let send = |n: u32, i: usize, png: Option<Vec<u8>>| {
            let b: Box<Page> = Box::new((gen, n, i, png));
            PostMessageW(hw as HWND, WM_PAGE, 0, Box::into_raw(b) as isize);
        };
        let open = || -> windows::core::Result<PdfDocument> {
            let f = windows::Storage::StorageFile::GetFileFromPathAsync(&windows::core::HSTRING::from(path.as_str()))?.get()?;
            PdfDocument::LoadFromFileAsync(&f)?.get()
        };
        let Ok(doc) = open() else { return send(0, 0, None) };
        let n = doc.PageCount().unwrap_or(0);
        if n == 0 {
            return send(0, 0, None);
        }
        for i in (first..n.min(PDF_MAX)).chain(0..first.min(n)) {
            if PDF_GEN.load(std::sync::atomic::Ordering::Relaxed) != gen {
                return;
            }
            let draw = || -> windows::core::Result<Vec<u8>> {
                let o = PdfPageRenderOptions::new()?;
                o.SetDestinationWidth(width)?;
                let st = InMemoryRandomAccessStream::new()?;
                doc.GetPage(i)?.RenderWithOptionsToStreamAsync(&st, &o)?.get()?;
                let len = st.Size()? as u32;
                st.Seek(0)?;
                let buf = st.ReadAsync(&Buffer::Create(len)?, len, InputStreamOptions::None)?.get()?;
                let mut b = vec![0; buf.Length()? as usize];
                DataReader::FromBuffer(&buf)?.ReadBytes(&mut b)?;
                Ok(b)
            };
            send(n, i as usize, draw().ok().and_then(|b| rgba_png(&b)));
        }
    });
}

/// `png` as 8-bit RGBA, which the pane's decoder takes (Windows may write a page as RGB).
fn rgba_png(png: &[u8]) -> Option<Vec<u8>> {
    let mut d = png::Decoder::new(png);
    d.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut r = d.read_info().ok()?;
    let mut px = vec![0; r.output_buffer_size()];
    let info = r.next_frame(&mut px).ok()?;
    if info.color_type == png::ColorType::Rgba {
        return Some(png.to_vec());
    }
    let rgba: Vec<u8> = match info.color_type {
        png::ColorType::Rgb => px[..info.buffer_size()].chunks(3).flat_map(|c| [c[0], c[1], c[2], 255]).collect(),
        png::ColorType::Grayscale => px[..info.buffer_size()].iter().flat_map(|&g| [g, g, g, 255]).collect(),
        png::ColorType::GrayscaleAlpha => px[..info.buffer_size()].chunks(2).flat_map(|c| [c[0], c[0], c[0], c[1]]).collect(),
        _ => return None,
    };
    crate::infrastructure::icons::encode_png(&rgba, info.width, info.height)
}

/// Markdown as text to show: its marks taken out, what they meant as spans (UTF-16 offsets into the text).
/// Headings, emphasis, code, links, lists, quotes and rules; HTML and tables are left as they are.
fn markdown(src: &str) -> (String, Vec<(u32, u32, Span)>) {
    let (mut out, mut spans, mut fence) = (String::new(), Vec::new(), false);
    for line in src.lines() {
        let t = line.trim_start();
        if t.starts_with("```") || t.starts_with("~~~") {
            fence = !fence;
            continue;
        }
        let at = n16(&out);
        let indent = &line[..line.len() - t.len()];
        let rule = t.replace(' ', "");
        if fence {
            out.push_str(line);
            spans.push((at, n16(&out) - at, Span::Code));
        } else if let Some((level, rest)) = heading(t) {
            inline(rest, &mut out, &mut spans);
            spans.push((at, n16(&out) - at, Span::H(level)));
        } else if rule.len() >= 3 && ['-', '*', '_'].iter().any(|&c| rule.chars().all(|r| r == c)) {
            out.push_str("────────────────────────");
        } else if let Some(q) = t.strip_prefix('>') {
            out.push_str("┃ ");
            let from = n16(&out);
            inline(q.trim_start(), &mut out, &mut spans);
            spans.push((from, n16(&out) - from, Span::Italic));
        } else if let Some(item) = ["- ", "* ", "+ "].iter().find_map(|m| t.strip_prefix(m)) {
            out.push_str(indent);
            let (mark, item) = match item {
                _ if item.starts_with("[ ] ") => ("☐ ", &item[4..]),
                _ if item.starts_with("[x] ") || item.starts_with("[X] ") => ("☑ ", &item[4..]),
                _ => ("• ", item),
            };
            out.push_str(mark);
            inline(item, &mut out, &mut spans);
        } else {
            inline(line, &mut out, &mut spans);
        }
        out.push('\n');
    }
    (out, spans)
}

fn n16(s: &str) -> u32 {
    s.encode_utf16().count() as u32
}

/// `## Title ##` → (2, "Title").
fn heading(t: &str) -> Option<(u8, &str)> {
    let level = t.bytes().take_while(|&c| c == b'#').count();
    let rest = t[level..].strip_prefix(' ').or_else(|| t[level..].is_empty().then_some(""))?;
    (1..=6).contains(&level).then(|| (level as u8, rest.trim().trim_end_matches('#').trim_end()))
}

/// A line's inline marks: `**bold**` `__bold__` `*italic*` `_italic_` `~~struck~~` `` `code` `` `[link](url)`
/// `![picture](src)`, `\` escapes; a mark with no closing one is plain text.
fn inline(s: &str, out: &mut String, spans: &mut Vec<(u32, u32, Span)>) {
    const MARKS: [(&str, Span); 6] = [("**", Span::Bold), ("__", Span::Bold), ("~~", Span::Strike), ("`", Span::Code), ("*", Span::Italic), ("_", Span::Italic)];
    let mut rest = s;
    while let Some(c) = rest.chars().next() {
        if c == '\\' {
            if let Some(e) = rest[1..].chars().next().filter(|e| e.is_ascii_punctuation()) {
                out.push(e);
                rest = &rest[1 + e.len_utf8()..];
                continue;
            }
        }
        let img = rest.starts_with("![");
        if let Some(r) = rest.strip_prefix(if img { "![" } else { "[" }) {
            if let Some((text, after)) = r.split_once("](").and_then(|(t, a)| Some((t, &a[a.find(')')? + 1..]))) {
                let at = n16(out);
                inline(text, out, spans);
                spans.push((at, n16(out) - at, if img { Span::Italic } else { Span::Link }));
                rest = after;
                continue;
            }
        }
        // a `_` inside a word (snake_case) isn't a mark
        let word = out.chars().last().is_some_and(|p| p.is_alphanumeric());
        let found = MARKS.iter().filter(|(m, _)| !(m.starts_with('_') && word)).find_map(|(m, sp)| {
            let r = rest.strip_prefix(m)?;
            let k = r.find(m).filter(|&k| k > 0 && !r.starts_with(' '))?;
            Some((*sp, &r[..k], &r[k + m.len()..]))
        });
        if let Some((sp, inner, after)) = found {
            let at = n16(out);
            if sp == Span::Code {
                out.push_str(inner);
            } else {
                inline(inner, out, spans);
            }
            spans.push((at, n16(out) - at, sp));
            rest = after;
            continue;
        }
        out.push(c);
        rest = &rest[c.len_utf8()..];
    }
}

/// The pane's reading font, for Markdown: Segoe UI, a little larger than the window's.
fn prose(g: &Gfx, scale: f64) -> Option<gfx::Format> {
    unsafe {
        g.dw.CreateTextFormat(windows::core::w!("Segoe UI"), None, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, (14.0 * scale) as f32, windows::core::w!(""))
            .ok()
    }
}

/// A font file's own family (loaded from the file, not installed) as a text format, and its name.
fn font_file(g: &Gfx, path: &str, scale: f64) -> Option<(gfx::Format, String)> {
    unsafe {
        let f5: IDWriteFactory5 = g.dw.cast().ok()?;
        let b = f5.CreateFontSetBuilder().ok()?;
        b.AddFontFile(&f5.CreateFontFileReference(&windows::core::HSTRING::from(path), None).ok()?).ok()?;
        let coll = f5.CreateFontCollectionFromFontSet(&b.CreateFontSet().ok()?).ok()?;
        let names = coll.GetFontFamily(0).ok()?.GetFamilyNames().ok()?;
        let mut name = vec![0u16; names.GetStringLength(0).ok()? as usize + 1];
        names.GetString(0, &mut name).ok()?;
        let f = g.dw.CreateTextFormat(PCWSTR(name.as_ptr()), &coll, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, (16.0 * scale) as f32, windows::core::w!("")).ok()?;
        name.pop();
        Some((f, String::from_utf16_lossy(&name)))
    }
}

/// What a font is shown with: its name, the alphabet, digits, then a sentence at growing sizes.
fn font_sample(name: &str) -> (String, Vec<(u32, u32, Span)>) {
    let mut out = String::new();
    let mut spans = Vec::new();
    let mut line = |t: &str, px: f32| {
        let at = n16(&out);
        out.push_str(t);
        spans.push((at, n16(t), Span::Size(px)));
        out.push('\n');
    };
    line(name, 32.0);
    line("", 12.0);
    for t in ["ABCDEFGHIJKLMNOPQRSTUVWXYZ", "abcdefghijklmnopqrstuvwxyz", "0123456789 .,;:!?&@#%*()[]{}"] {
        line(t, 20.0);
    }
    line("", 12.0);
    for px in [12.0, 16.0, 24.0, 32.0, 48.0, 72.0] {
        line("The quick brown fox jumps over the lazy dog.", px);
    }
    (out, spans)
}

/// A picture `path` again, `size` px, for a zoom: fetched by the shell's helper, posted to the pane.
fn fetch_pic(hwnd: HWND, path: String, size: i32) {
    let hw = hwnd as isize;
    shell::shell_spawn(Box::new(move |dropped| {
        if let Some(png) = (!dropped).then(|| picture(&path, size)).flatten() {
            let b: Box<(String, Vec<u8>)> = Box::new((path, png));
            unsafe { PostMessageW(hw as HWND, WM_PIC, 0, Box::into_raw(b) as isize) };
        }
    }));
}

pub fn got_pic(path: &str, png: Option<Vec<u8>>) {
    with(|p| {
        if p.key == path && matches!(p.body, Body::Picture | Body::Media) {
            if png.is_none() && matches!(p.body, Body::Picture) {
                p.body = Body::Note("No preview");
            }
            p.png = png;
            p.pic = None;
            unsafe { InvalidateRect(p.hwnd, null(), 0) };
        }
    });
}

/// How lit the divider's grip is (0–1).
pub fn grip(a: f32) {
    with(|p| {
        if p.grip != a {
            p.grip = a;
            let r = RECT { left: 0, top: 0, right: p.px(GAP), bottom: 1 << 15 };
            unsafe { InvalidateRect(p.hwnd, &r, 0) };
        }
    });
}

/// The pane's divider is being dragged (`true`) or was let go.
pub fn resizing(on: bool) {
    with(|p| {
        p.live = on;
        if !on {
            p.relayout();
        }
    });
}

/// Stop playback and let go of the file (the pane was hidden).
pub fn clear() {
    with(|p| p.clear());
}

/// About to move, delete or rename `paths`: if the pane shows one of them (or something inside one), let go of it,
/// else a playing video holds the file and the shell waits on it ("File In Use"). True if it did.
pub fn release(paths: &[String]) -> bool {
    with(|p| {
        let k = p.key.to_lowercase();
        let hit = !k.is_empty() && paths.iter().any(|f| {
            let f = f.trim_end_matches('\\').to_lowercase();
            k == f || k.starts_with(&format!("{f}\\"))
        });
        if hit {
            p.clear();
        }
        hit
    })
    .unwrap_or(false)
}

/// Redraw now: `theme()` is read fresh on every paint, but the pane is its own window, so the main
/// window's `InvalidateRect` never reaches it — a theme change needs this to show up without delay.
pub fn invalidate() {
    with(|p| unsafe { InvalidateRect(p.hwnd, null(), 0) });
}

/// Its pixels go (the window minimized), made again when it's next drawn.
pub fn release_pixels() {
    with(|p| p.cv.release());
}

pub fn rescale(scale: f64) {
    with(|p| {
        if let Ok(g) = Gfx::new(scale, crate::i18n::rtl()) {
            p.scale = scale;
            p.cv = Canvas::new(p.hwnd, &g);
            p.mono = mono(&g, scale);
            p.icons = icons(&g, scale);
            p.gfx = g;
            p.pic = None;
            p.ent_png.clear();
            p.ent_bmp.clear();
            p.ent_asked.clear();
            p.relayout();
        }
    });
}

/// Code font: Consolas 12px, wrapping at spaces (and inside words too long for a line), 4-space tabs.
fn mono(g: &Gfx, scale: f64) -> Option<gfx::Format> {
    unsafe {
        let f = g
            .dw
            .CreateTextFormat(windows::core::w!("Consolas"), None, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, (12.0 * scale) as f32, windows::core::w!(""))
            .ok()?;
        let _ = f.SetWordWrapping(DWRITE_WORD_WRAPPING_EMERGENCY_BREAK);
        let _ = f.SetIncrementalTabStop((4.0 * 12.0 * 0.55 * scale) as f32); // Consolas is 0.55 em wide
        Some(f)
    }
}

/// The icon font Windows' own media controls use.
fn icons(g: &Gfx, scale: f64) -> Option<gfx::Format> {
    unsafe {
        g.dw.CreateTextFormat(windows::core::w!("Segoe MDL2 Assets"), None, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, (14.0 * scale) as f32, windows::core::w!(""))
            .ok()
    }
}

fn wr(r: &RECT) -> WinRect {
    WinRect { left: r.left, top: r.top, right: r.right, bottom: r.bottom }
}

/// Bytes as UTF-16 for on-screen display: `extract::decode_str` does the actual decoding.
fn decode(b: &[u8], cut: bool) -> Vec<u16> {
    crate::extract::decode_str(b, cut).encode_utf16().collect()
}

/// What Explorer's details pane lists for `path`: its type's PreviewDetails properties, as the shell words them.
unsafe fn shell_details(path: &str) -> Vec<(String, String)> {
    use windows::Win32::Foundation::PROPERTYKEY;
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::PropertiesSystem::{IPropertyDescription, IPropertyDescriptionList, IPropertyStore, PSFormatForDisplayAlloc, GPS_DEFAULT, PDFF_DEFAULT};
    use windows::Win32::UI::Shell::IShellItem2;
    // PKEY_PropList_PreviewDetails
    let list_key = PROPERTYKEY { fmtid: windows::core::GUID::from_u128(0xc9944a21_a406_48fe_8225_aec7e24c211b), pid: 8 };
    let Ok(item) = SHCreateItemFromParsingName::<_, _, IShellItem2>(&windows::core::HSTRING::from(path), None) else { return Vec::new() };
    let (Ok(list), Ok(store)) = (item.GetPropertyDescriptionList::<IPropertyDescriptionList>(&list_key), item.GetPropertyStore::<IPropertyStore>(GPS_DEFAULT)) else { return Vec::new() };
    let text = |p: PWSTR| {
        let s = p.to_string().unwrap_or_default();
        CoTaskMemFree(Some(p.0 as *const _));
        s
    };
    (0..list.GetCount().unwrap_or(0))
        .filter_map(|i| {
            let d: IPropertyDescription = list.GetAt(i).ok()?;
            let mut k = PROPERTYKEY::default();
            d.GetPropertyKey(&mut k).ok()?;
            let v = text(PSFormatForDisplayAlloc(&k, &store.GetValue(&k).ok()?, PDFF_DEFAULT).ok()?);
            let n = text(d.GetDisplayName().ok()?);
            (!v.trim().is_empty() && !n.is_empty()).then_some((n, v))
        })
        .collect()
}

fn clock(s: f64) -> String {
    let s = s.max(0.0) as u64;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

/// Folders first, then files, each sorted by name (the first `LIST_MAX`).
fn folder_listing(path: &str) -> Option<Vec<Entry>> {
    let mut v: Vec<Entry> = std::fs::read_dir(path)
        .ok()?
        .flatten()
        .map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let (dir, size) = e.metadata().map_or((false, 0), |m| (m.is_dir(), m.len()));
            Entry { path: e.path().to_string_lossy().into_owned(), name, dir, size }
        })
        .collect();
    v.sort_by_cached_key(|e| (!e.dir, crate::application::index::NameKey(e.name.to_lowercase())));
    v.truncate(LIST_MAX);
    Some(v)
}

/// The first `LIST_MAX` lines, then how many were left out ("(empty)" for none).
fn capped(lines: impl Iterator<Item = String>, total: usize, exact: bool) -> String {
    if total == 0 {
        return "(empty)".into();
    }
    let mut out: String = lines.take(LIST_MAX).map(|l| l + "\n").collect();
    if total > LIST_MAX {
        out.push_str(&if exact { format!("… and {} more\n", total - LIST_MAX) } else { "… and more\n".into() });
    }
    out
}

/// An archive's entries: zip files are read in-process, everything else (7z, rar, tar.*, iso, cab…) by the `tar`
/// that ships with Windows 10+, which reads them all. Names only, as stored.
fn archive_listing(path: &str, ext: &str) -> Option<String> {
    use std::io::BufRead;
    let mut names: Vec<String> = Vec::new();
    let (mut total, mut exact) = (0, true);
    if matches!(ext, "zip" | "jar" | "war" | "apk" | "vsix" | "nupkg" | "whl") {
        if let Ok(mut z) = std::fs::File::open(path).map_err(|_| ()).and_then(|f| zip::ZipArchive::new(f).map_err(|_| ())) {
            total = z.len();
            names = (0..z.len().min(LIST_MAX)).filter_map(|i| Some(z.by_index_raw(i).ok()?.name().ok()?.to_string())).collect();
        }
    }
    if names.is_empty() {
        use std::os::windows::process::CommandExt;
        use std::process::{Command, Stdio};
        let mut child = Command::new("tar").args(["-tf", path]).creation_flags(0x0800_0000).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
        for line in std::io::BufReader::new(child.stdout.take()?).lines().map_while(Result::ok) {
            total += 1;
            if names.len() < LIST_MAX {
                names.push(line);
            } else {
                exact = false; // ponytail: past the cap the count is only "more than"; reading a huge archive to the end isn't worth it
                break;
            }
        }
        let _ = child.kill();
        let _ = child.wait();
    }
    if names.is_empty() {
        return None;
    }
    let count = if exact { total.to_string() } else { format!("{}+", LIST_MAX) };
    Some(format!("{count} {}\n\n{}", if count == "1" { "entry" } else { "entries" }, capped(names.into_iter(), total, exact)))
}

impl Preview {
    fn px(&self, v: i32) -> i32 {
        (v as f64 * self.scale).round() as i32
    }

    fn show(&mut self, t: Target) -> Option<(String, i32)> {
        let key = match &t {
            Target::Note(m) => m.to_string(),
            Target::File { path, .. } => path.clone(),
        };
        if key == self.key {
            return None;
        }
        self.clear();
        self.key = key;
        let fetch = match t {
            Target::Note(m) => {
                self.body = Body::Note(m);
                None
            }
            Target::File { path, name, detail } => {
                self.title = name;
                self.detail = detail;
                if self.show & 2 != 0 {
                    self.props = unsafe { shell_details(&path) };
                }
                if self.show & 1 != 0 {
                    self.open(&path) // after the details: they take the foot of the pane (`split`)
                } else {
                    self.body = Body::Props;
                    None
                }
            }
        };
        self.relayout();
        fetch
    }

    fn clear(&mut self) {
        self.press = None; // a press on the last thing shown: not a click on the next
        unsafe {
            if let Some(p) = self.player.take() {
                let _ = p.Shutdown();
                ENGINES.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
            }
            if let Some(h) = self.handler.take() {
                let _ = h.Unload();
            }
            ShowWindow(self.video, SW_HIDE);
            KillTimer(self.hwnd, T_MEDIA);
            KillTimer(self.hwnd, T_GIF);
            KillTimer(self.hwnd, T_AUTO);
            InvalidateRect(self.hwnd, null(), 0);
        }
        self.auto = None;
        self.key.clear();
        self.title.clear();
        self.detail.clear();
        self.body = Body::Note("");
        self.note = "";
        self.png = None;
        self.pic = None;
        self.text.clear();
        self.rows.clear();
        self.props.clear();
        self.hot = None;
        self.opt_hot = None;
        self.layout = None;
        self.scroll = 0.0;
        self.cut = false;
        self.audio = false;
        self.gif = None;
        self.gif_rx = None; // the decoding thread stops at its next send
        self.gif_bmp = None;
        self.pdf.clear();
        self.pdf_bmp.clear();
        self.pdf_total = 0;
        self.pdf_w = 0;
        self.fmt = None;
        self.spans.clear();
        self.zoom = 1.0;
        self.pan = (0.0, 0.0);
        self.asked = 0;
        unsafe { KillTimer(self.hwnd, T_ZOOM) };
        PDF_GEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed); // a PDF still being drawn stops
    }

    /// Pick how to show `path`; returns a picture to fetch, if one is wanted.
    fn open(&mut self, path: &str) -> Option<(String, i32)> {
        let ext = std::path::Path::new(path).extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
        let (body, _) = self.rects();
        let fetch = Some((path.to_string(), (body.right - body.left).max(body.bottom - body.top).clamp(64, 1600)));
        let e = ext.as_str();
        if std::path::Path::new(path).is_dir() {
            match folder_listing(path) {
                Some(v) => {
                    self.rows = v;
                    self.hot = None;
                    self.body = Body::Dir;
                    self.text_h = self.rows.len() as f32 * self.row_h() as f32;
                }
                None => {
                    self.note = "Can't read this folder";
                    self.body = Body::Picture;
                    return fetch;
                }
            }
            return None;
        }
        if e == "gif" {
            // Media Foundation has no real GIF source, so this is decoded and animated by hand
            if self.load_gif(path) {
                return None;
            }
            self.body = Body::Picture;
            return fetch;
        }
        if VIDEO.contains(&e) || AUDIO.contains(&e) {
            self.audio = AUDIO.contains(&e);
            if self.play(path) {
                return if self.audio { fetch } else { None }; // audio: the album art (or the file's icon)
            }
            self.note = "This file can't be played";
            self.body = Body::Picture;
            return fetch;
        }
        if IMAGES.contains(&e) || e == "svg" || e == "svgz" {
            self.body = Body::Picture;
            self.asked = fetch.as_ref().map_or(0, |f| f.1);
            return fetch;
        }
        if e == "pdf" {
            self.body = Body::Pages;
            self.text_h = 0.0;
            self.pdf_w = (body.right - body.left - self.px(14)).clamp(200, 1600) as u32;
            self.pdf_path = path.to_string();
            pdf_pages(self.hwnd, path.to_string(), self.pdf_w, PDF_GEN.load(std::sync::atomic::Ordering::Relaxed), 0);
            return None;
        }
        if matches!(e, "md" | "markdown" | "mdown" | "mkd") && self.load_text(path, true) {
            (self.fmt, self.cut) = (prose(&self.gfx, self.scale), false);
            let src = String::from_utf16_lossy(&self.text);
            let (text, spans) = markdown(&src);
            (self.text, self.spans) = (text.encode_utf16().collect(), spans);
            return None;
        }
        if matches!(e, "ttf" | "otf" | "ttc") {
            if let Some((f, name)) = font_file(&self.gfx, path, self.scale) {
                let (text, spans) = font_sample(&name);
                (self.fmt, self.text, self.spans, self.cut) = (Some(f), text.encode_utf16().collect(), spans, false);
                self.body = Body::Text;
                return None;
            }
        }
        if ARCHIVES.contains(&e) {
            if let Some(t) = archive_listing(path, e) {
                self.list(t);
                return None;
            }
        }
        if (TEXTS.contains(&e) && self.load_text(path, true)) || self.open_handler(path, e) || (OFFICE.contains(&e) && self.load_office_text(path, e)) || self.load_text(path, false) {
            return None;
        }
        self.note = "No preview for this type of file";
        self.body = Body::Picture;
        fetch
    }

    /// Show generated text (a folder's or an archive's contents) as a scrollable page.
    fn list(&mut self, text: String) {
        self.text = text.encode_utf16().collect();
        self.cut = false;
        self.body = Body::Text;
    }

    fn load_text(&mut self, path: &str, force: bool) -> bool {
        use std::io::Read;
        let mut b = Vec::new();
        let Ok(f) = std::fs::File::open(path) else { return false };
        if f.take(TEXT_MAX as u64 + 1).read_to_end(&mut b).is_err() || (!force && !looks_text(&b)) {
            return false;
        }
        self.cut = b.len() > TEXT_MAX;
        b.truncate(TEXT_MAX);
        self.text = decode(&b, self.cut);
        self.body = Body::Text;
        true
    }

    /// Falls back to plain text pulled out of an Office/OpenDocument zip when Windows has no real preview
    /// handler for it registered (no Office or LibreOffice installed) — a rough read beats "no preview".
    fn load_office_text(&mut self, path: &str, ext: &str) -> bool {
        let Some(text) = crate::extract::office_text(path, ext) else { return false };
        self.text = text.encode_utf16().collect();
        self.cut = false;
        self.body = Body::Text;
        true
    }

    /// Plays a GIF from a decoding thread that stays a few frames ahead (a bounded channel), looping by decoding the
    /// file again: memory is a handful of frames whatever the length. Decoding every frame up front held 1.5 GB for
    /// a 1800-frame 480x432 GIF (twice that while converting) and froze the window until it was done.
    /// `image` composites each frame per its disposal method, so each is a full frame at the GIF's own size.
    fn load_gif(&mut self, path: &str) -> bool {
        let (tx, rx) = std::sync::mpsc::sync_channel::<GifFrame>(3);
        let path = path.to_string();
        std::thread::spawn(move || loop {
            let Ok(f) = std::fs::File::open(&path) else { return };
            let Ok(dec) = image::codecs::gif::GifDecoder::new(std::io::BufReader::new(f)) else { return };
            let mut n = 0;
            for fr in image::AnimationDecoder::into_frames(dec) {
                let Ok(fr) = fr else { break };
                let (num, den) = fr.delay().numer_denom_ms();
                // GIF delay is stored in centiseconds; 0 (and, by the convention every major browser follows, any
                // value under ~2 cs) means "as fast as the format allows" and is shown at a 10 fps default instead
                let ms = if den == 0 { 0 } else { num / den };
                let buf = fr.buffer();
                let (w, h) = (buf.width() as usize, buf.height() as usize);
                let (px, dw, dh) = pixels(buf.as_raw(), w, h, w.max(h)); // premultiplies to BGRA; size = no downscale
                if tx.send((px, dw, dh, if ms < 20 { 100 } else { ms })).is_err() {
                    return; // preview moved on
                }
                n += 1;
            }
            if n <= 1 {
                return; // a still (or broken) GIF: nothing to loop
            }
        });
        let Ok(first) = rx.recv_timeout(Duration::from_secs(3)) else { return false };
        unsafe { SetTimer(self.hwnd, T_GIF, first.3, None) };
        self.gif = Some(first);
        self.gif_rx = Some(rx);
        self.gif_bmp = None;
        self.body = Body::Anim;
        true
    }

    /// Every frame's delay, once it's shown: take the next one from the decoder and repaint.
    fn gif_tick(&mut self) {
        use std::sync::mpsc::TryRecvError;
        let next = self.gif_rx.as_ref().map(|rx| rx.try_recv());
        unsafe {
            match next {
                Some(Ok(f)) => {
                    SetTimer(self.hwnd, T_GIF, f.3, None);
                    self.gif = Some(f);
                    self.gif_bmp = None;
                    InvalidateRect(self.hwnd, null(), 0);
                }
                Some(Err(TryRecvError::Empty)) => {
                    SetTimer(self.hwnd, T_GIF, 10, None); // decoder a little behind: try again shortly
                }
                _ => {
                    KillTimer(self.hwnd, T_GIF); // ended (a still image) or gone: keep the last frame
                }
            }
        }
    }

    /// The preview handler registered for `.ext`, run by Windows in its preview host process.
    fn open_handler(&mut self, path: &str, ext: &str) -> bool {
        unsafe {
            let (dot, iid) = (wz(&format!(".{ext}")), wz("{8895b1c6-b41f-4c1c-a562-0d564250836f}"));
            let mut buf = [0u16; 64];
            let mut n = buf.len() as u32;
            if AssocQueryStringW(ASSOCF(0), ASSOCSTR_SHELLEXTENSION, PCWSTR(dot.as_ptr()), PCWSTR(iid.as_ptr()), Some(PWSTR(buf.as_mut_ptr())), &mut n).is_err() {
                return false;
            }
            let Ok(clsid) = CLSIDFromString(PCWSTR(buf.as_ptr())) else { return false };
            // out of process only: an in-process handler that crashes would take the app with it
            let Ok(h) = CoCreateInstance::<_, IPreviewHandler>(&clsid, None, CLSCTX_LOCAL_SERVER) else { return false };
            let p = wz(path);
            let file = PCWSTR(p.as_ptr());
            let init = h.cast::<IInitializeWithItem>().is_ok_and(|i| SHCreateItemFromParsingName::<_, _, IShellItem>(file, None).and_then(|it| i.Initialize(&it, 0)).is_ok())
                || h.cast::<IInitializeWithFile>().is_ok_and(|i| i.Initialize(file, 0).is_ok())
                || h.cast::<IInitializeWithStream>().is_ok_and(|i| {
                    // STGM_READ | STGM_SHARE_DENY_NONE: the file stays usable while it is previewed
                    SHCreateStreamOnFileEx(file, 0x40, 0, false, None::<&IStream>).and_then(|s| i.Initialize(&s, 0)).is_ok()
                });
            if !init {
                return false;
            }
            if let Ok(v) = h.cast::<IPreviewHandlerVisuals>() {
                let _ = v.SetBackgroundColor(COLORREF(gdi(theme().card)));
                let _ = v.SetTextColor(COLORREF(gdi(theme().text)));
            }
            self.body = Body::Handler;
            let (body, _) = self.rects();
            if h.SetWindow(WinHwnd(self.hwnd as _), &wr(&body)).is_err() || h.DoPreview().is_err() {
                let _ = h.Unload();
                return false;
            }
            self.handler = Some(h);
            true
        }
    }

    fn play(&mut self, path: &str) -> bool {
        static MF: std::sync::Once = std::sync::Once::new();
        unsafe {
            MF.call_once(|| {
                let _ = MFStartup(0x0002_0070, 0); // MF_VERSION, MFSTARTUP_FULL
            });
            notify().1.store(false, std::sync::atomic::Ordering::Relaxed);
            let make = || -> windows::core::Result<IMFMediaEngine> {
                let mut at = None;
                MFCreateAttributes(&mut at, 3)?;
                let at = at.ok_or_else(windows::core::Error::empty)?;
                let notify = IMFMediaEngineNotify::from_raw(notify() as *const EngineNotify as *mut std::ffi::c_void);
                at.SetUnknown(&MF_MEDIA_ENGINE_CALLBACK, &notify)?;
                at.SetUINT64(&MF_MEDIA_ENGINE_PLAYBACK_HWND, self.video as usize as u64)?;
                if let Some(m) = dxgi() {
                    at.SetUnknown(&MF_MEDIA_ENGINE_DXGI_MANAGER, &m)?;
                }
                let factory: IMFMediaEngineClassFactory = CoCreateInstance(&CLSID_MFMediaEngineClassFactory, None, CLSCTX_INPROC_SERVER)?;
                let engine = factory.CreateInstance(0, &at)?;
                engine.SetSource(&BSTR::from(path))?;
                let _ = engine.SetLoop(!self.audio && self.looping); // a video repeats (unless told not to), audio just ends
                let _ = engine.SetVolume(self.vol as f64);
                let _ = engine.SetMuted(self.muted);
                if self.autoplay {
                    engine.Play()?;
                } else {
                    let _ = engine.Pause(); // loads it, to wait at its first frame
                }
                Ok(engine)
            };
            let Ok(engine) = make() else { return false };
            self.player = Some(engine);
            ENGINES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            TRIMMED.store(false, std::sync::atomic::Ordering::Relaxed);
            self.body = Body::Media;
            self.started = Instant::now();
            SetTimer(self.hwnd, T_MEDIA, 250, None);
        }
        true
    }

    /// Seconds played and in total, once the file is open.
    fn times(&self) -> Option<(f64, f64)> {
        let pl = self.player.as_ref()?;
        unsafe {
            let d = pl.GetDuration();
            (d.is_finite() && d > 0.0).then(|| (pl.GetCurrentTime().min(d), d)) // NaN until the metadata is read
        }
    }

    fn playing(&self) -> bool {
        self.player.as_ref().is_some_and(|p| unsafe { !p.IsPaused().as_bool() && !p.IsEnded().as_bool() })
    }

    /// Distinct from a user's pause: played to the end (audio only: a video loops).
    fn stopped(&self) -> bool {
        self.player.as_ref().is_some_and(|p| unsafe { p.IsEnded().as_bool() })
    }

    fn toggle(&mut self) {
        if let Some(p) = &self.player {
            unsafe {
                if p.IsEnded().as_bool() {
                    let _ = p.SetCurrentTime(0.0);
                }
                let _ = if self.playing() { p.Pause() } else { p.Play() };
                InvalidateRect(self.hwnd, null(), 0);
            }
        }
    }

    fn seek(&mut self, x: i32) {
        let (Some(p), Some((_, d))) = (&self.player, self.times()) else { return };
        let t = self.track();
        let f = ((x - t.left) as f64 / (t.right - t.left).max(1) as f64).clamp(0.0, 1.0);
        unsafe {
            let _ = p.SetCurrentTime(f * d);
            InvalidateRect(self.hwnd, null(), 0);
        }
    }

    fn volume(&mut self, x: i32) {
        let t = self.vol_track();
        self.vol = ((x - t.left) as f32 / (t.right - t.left).max(1) as f32).clamp(0.0, 1.0);
        self.muted = false;
        self.apply_volume();
    }
    fn mute(&mut self) {
        self.muted = !self.muted;
        self.apply_volume();
    }
    fn apply_volume(&self) {
        if let Some(p) = &self.player {
            unsafe {
                let _ = p.SetVolume(self.vol as f64);
                let _ = p.SetMuted(self.muted);
            }
        }
        unsafe { InvalidateRect(self.hwnd, null(), 0) };
    }

    /// Every 250 ms while media is open: move the time along; give up on files Media Foundation can't open.
    fn tick(&mut self) {
        if self.player.is_none() {
            unsafe { KillTimer(self.hwnd, T_MEDIA) };
            return;
        }
        match self.times() {
            None if notify().1.load(std::sync::atomic::Ordering::Relaxed) || self.started.elapsed() > Duration::from_secs(8) => {
                if let Some(p) = self.player.take() {
                    unsafe {
                        let _ = p.Shutdown();
                        ENGINES.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
                        ShowWindow(self.video, SW_HIDE);
                    }
                }
                self.body = Body::Note("This file can't be played");
            }
            // a video that ended despite looping (some sources): restart it; audio just stops
            Some((_, dur)) if !self.audio && self.looping && dur > 0.0 && self.stopped() => {
                if let Some(p) = &self.player {
                    unsafe {
                        let _ = p.SetCurrentTime(0.0);
                        let _ = p.Play();
                    }
                }
            }
            _ => {}
        }
        unsafe { InvalidateRect(self.hwnd, null(), 0) };
    }

    /// The pane's card: the window less the divider strip at its left (part of this window, so the grip moves in
    /// the same frame as the pane; its mouse input goes through to the main window).
    fn card(&self) -> RECT {
        let mut c: RECT = unsafe { std::mem::zeroed() };
        unsafe { GetClientRect(self.hwnd, &mut c) };
        RECT { left: self.px(GAP), ..c }
    }

    /// Where the content ends, and the Details' box under it when both toggles are on: as tall as its rows, up
    /// to 45% of the pane.
    fn split(&self) -> (i32, Option<RECT>) {
        let c = self.card();
        let (pad, lh) = (self.px(12), self.gfx.f.lh);
        let bottom = c.bottom - pad;
        if self.show != 3 || self.props.is_empty() || matches!(self.body, Body::Props | Body::Note(_)) {
            return (bottom, None);
        }
        let top = self.bar_h() + pad + 2 * lh + self.px(10);
        let h = (self.props.len() as i32 * (lh + self.px(8))).min((bottom - top) * 45 / 100).max(0);
        let info = RECT { left: c.left + pad, top: bottom - h, right: (c.right - pad).max(c.left + pad + 1), bottom };
        (info.top - self.px(16), Some(info))
    }

    /// The content box and (for media) the control bar under it.
    fn rects(&self) -> (RECT, RECT) {
        let c = self.card();
        let (pad, lh) = (self.px(12), self.gfx.f.lh);
        let top = self.bar_h() + pad + 2 * lh + self.px(10);
        let mut body = RECT { left: c.left + pad, top, right: (c.right - pad).max(c.left + pad + 1), bottom: self.split().0.max(top + 1) };
        let mut ctl = RECT { left: 0, top: 0, right: 0, bottom: 0 };
        if matches!(self.body, Body::Media) {
            // the controls keep their height in a short pane: the video gives way, then the title
            let h = self.ctl_h();
            let at = (body.bottom - h).max(self.bar_h() + self.px(4));
            ctl = RECT { top: at, bottom: at + h, ..body };
            body.bottom = (ctl.top - self.px(8)).max(body.top + 1);
        }
        (body, ctl)
    }
    /// The media controls: the seek bar across the pane, under it ▶, the time, the toggles, the speaker and the volume.
    fn ctl_h(&self) -> i32 {
        self.px(18) + self.gfx.f.lh + self.px(12)
    }
    fn bar_h(&self) -> i32 {
        self.gfx.f.lh + self.px(20)
    }
    /// The bar's toggles and where they are, from the near end: an icon and its name each, or only the icon when
    /// the pane is too narrow for both names.
    fn bar_btns(&self) -> Vec<(Btn, RECT)> {
        let c = self.card();
        let (h, pad, rtl) = (self.bar_h(), self.px(8), crate::i18n::rtl());
        let (top, bottom) = (self.px(6), h - self.px(6));
        let names = [crate::i18n::t("preview.tab"), crate::i18n::t("preview.details")];
        let full: Vec<i32> = names.iter().map(|s| self.px(10 + 16 + 8 + 12) + self.gfx.width(s, &self.gfx.f.reg)).collect();
        let named = c.left + pad + full[0] + full[1] + self.px(4) <= c.right - pad;
        let wd = |k: usize| if named { full[k] } else { bottom - top + self.px(8) };
        let mut v = vec![(Btn::Preview, c.left + pad, wd(0)), (Btn::Details, c.left + pad + wd(0) + self.px(4), wd(1))];
        if rtl {
            v.iter_mut().for_each(|(_, x, w)| *x = c.left + c.right - *x - *w);
        }
        v.into_iter().map(|(k, x, w)| (k, RECT { left: x, top, right: x + w, bottom })).collect()
    }
    /// The pointer is over the content box.
    fn under_pointer(&self) -> bool {
        let mut pt = windows_sys::Win32::Foundation::POINT { x: 0, y: 0 };
        unsafe {
            GetCursorPos(&mut pt);
            windows_sys::Win32::Graphics::Gdi::ScreenToClient(self.hwnd, &mut pt);
        }
        inside(&self.rects().0, pt.x, pt.y)
    }
    fn btn_at(&self, x: i32, y: i32) -> Option<Btn> {
        self.bar_btns().into_iter().find(|(_, r)| inside(r, x, y)).map(|b| b.0)
    }
    /// The controls' lower row: ▶ at its start, the speaker and the volume at its end.
    fn ctl_row(&self) -> RECT {
        let (_, c) = self.rects();
        RECT { top: c.top + self.px(18), ..c }
    }
    fn play_btn(&self) -> RECT {
        let r = self.ctl_row();
        RECT { right: r.left + (r.bottom - r.top), ..r }
    }
    /// Speaker (mute) button, left of the volume bar (at the row's end when that's left out).
    fn mute_btn(&self) -> RECT {
        let r = self.ctl_row();
        let v = self.vol_track();
        let x = if v.right > v.left { v.left - self.px(12) } else { r.right };
        RECT { left: x - (r.bottom - r.top), right: x, ..r }
    }
    /// The volume bar: only where the row has room for it after ▶, the time and the speaker (else empty).
    fn vol_track(&self) -> RECT {
        let r = self.ctl_row();
        let sq = r.bottom - r.top;
        if r.right - r.left < 4 * sq + self.time_w() + self.px(64 + 12 + 12 + 12 + 8) {
            return RECT { left: 0, top: 0, right: 0, bottom: 0 };
        }
        RECT { left: r.right - self.px(64), right: r.right - self.px(6), ..r }
    }
    /// The icon toggles, left of the speaker: Loop (videos only) and Autoplay; none when the row has no room.
    fn opt_btns(&self) -> Vec<(Opt, RECT)> {
        if !matches!(self.body, Body::Media) {
            return Vec::new();
        }
        let (r, gap) = (self.ctl_row(), self.px(4));
        let sq = r.bottom - r.top;
        let opts: &[Opt] = if self.audio { &[Opt::Autoplay] } else { &[Opt::Loop, Opt::Autoplay] };
        let mut x = self.mute_btn().left - gap - opts.len() as i32 * (sq + gap);
        if x < self.play_btn().right + gap {
            return Vec::new();
        }
        opts.iter()
            .map(|&o| {
                x += sq + gap;
                (o, RECT { left: x - sq - gap, right: x - gap, ..r })
            })
            .collect()
    }
    fn opt_at(&self, x: i32, y: i32) -> Option<Opt> {
        self.opt_btns().into_iter().find(|(_, r)| inside(r, x, y)).map(|b| b.0)
    }
    fn flip(&mut self, o: Opt) {
        if o == Opt::Loop {
            self.looping = !self.looping;
            if let Some(e) = &self.player {
                let _ = unsafe { e.SetLoop(self.looping) };
            }
        } else {
            self.autoplay = !self.autoplay; // from the next file on
        }
        unsafe { InvalidateRect(self.hwnd, null(), 0) };
    }
    /// The tooltip follows the toggle pointed at: its name.
    fn set_tip(&self) {
        let mut ti: TTTOOLINFOW = unsafe { std::mem::zeroed() };
        ti.cbSize = size_of::<TTTOOLINFOW>() as u32;
        ti.hwnd = self.hwnd;
        ti.uId = 1;
        let mut text = vec![0u16];
        if let Some((o, r)) = self.opt_btns().into_iter().find(|b| Some(b.0) == self.opt_hot) {
            ti.rect = r;
            text = wz(crate::i18n::t(if o == Opt::Loop { "preview.loop" } else { "preview.autoplay" }));
        }
        ti.lpszText = text.as_mut_ptr();
        unsafe {
            SendMessageW(self.tip, WM_USER + 52, 0, &ti as *const _ as isize); // TTM_NEWTOOLRECTW
            SendMessageW(self.tip, WM_USER + 57, 0, &ti as *const _ as isize); // TTM_UPDATETIPTEXTW
        }
    }
    fn time_w(&self) -> i32 {
        self.gfx.width("0:00:00 / 0:00:00", &self.gfx.f.reg)
    }
    /// The seek bar's clickable box: the controls' top row, the whole width (its knob's half in from each end).
    fn track(&self) -> RECT {
        let (_, c) = self.rects();
        RECT { left: c.left + self.px(6), right: c.right - self.px(6), top: c.top, bottom: c.top + self.px(16) }
    }

    /// The pane changed size: move the video / handler, re-wrap text.
    fn relayout(&mut self) {
        let (body, _) = self.rects();
        unsafe {
            if self.player.is_some() && !self.audio && body.bottom - body.top >= self.px(16) {
                MoveWindow(self.video, body.left, body.top, body.right - body.left, body.bottom - body.top, 1);
                ShowWindow(self.video, SW_SHOWNA);
                if let Some(ex) = self.player.as_ref().and_then(|p| p.cast::<IMFMediaEngineEx>().ok()) {
                    let dst = WinRect { left: 0, top: 0, right: body.right - body.left, bottom: body.bottom - body.top };
                    let _ = ex.UpdateVideoStream(None, Some(&dst), None);
                }
            } else {
                ShowWindow(self.video, SW_HIDE);
            }
            if let Some(h) = &self.handler {
                let _ = h.SetRect(&wr(&body));
            }
            InvalidateRect(self.hwnd, null(), 0);
        }
        self.clamp_pan();
        if !self.live {
            self.layout = None; // re-wrapped at the new width when painted (a long file takes a moment: not per drag step)
        }
    }

    /// Where each of the PDF's pages is (before scrolling): the content's width less the scrollbar (times the zoom),
    /// a gap between.
    fn page_rects(&self, body: &RECT) -> Vec<RECT> {
        let pw = ((body.right - body.left - self.px(14)) as f32 * self.zoom) as i32;
        let mut y = body.top;
        self.pdf
            .iter()
            .map(|(a, _)| {
                let r = RECT { left: body.left, top: y, right: body.left + pw, bottom: y + (pw as f32 * a) as i32 };
                y = r.bottom + self.px(10);
                r
            })
            .collect()
    }

    /// How tall the pages are, with the note after them.
    fn pages_h(&self, body: &RECT) -> f32 {
        let more = if self.pdf_total > PDF_MAX { self.px(10) + 2 * self.gfx.f.lh } else { 0 };
        self.page_rects(body).last().map_or(0, |r| r.bottom - body.top + more) as f32
    }

    /// A picture (not a fallback icon) or a PDF: Ctrl+wheel and a double-click zoom it, a drag moves it.
    fn zoomable(&self) -> bool {
        matches!(self.body, Body::Pages) || matches!(self.body, Body::Picture) && self.pic.is_some() && self.note.is_empty()
    }

    /// The picture's size fitted to `bx` (never past its own), before any zoom.
    fn pic_fit(&self, bx: &RECT) -> Option<(f32, f32)> {
        let (_, pw, ph, _, _) = self.pic.as_ref()?;
        let k = ((bx.right - bx.left) as f32 / *pw as f32).min((bx.bottom - bx.top) as f32 / *ph as f32).min(1.0);
        Some((*pw as f32 * k, *ph as f32 * k))
    }

    /// Ctrl+wheel: zoom in or out (1–8×) about the pointer.
    fn zoom_at(&mut self, delta: i32, x: i32, y: i32) {
        if self.zoomable() {
            self.zoom_to((self.zoom * 1.25f32.powf(delta as f32 / 120.0)).clamp(1.0, 8.0), x, y);
        }
    }
    fn zoom_to(&mut self, z: f32, x: i32, y: i32) {
        let (body, _) = self.rects();
        let k = z / self.zoom;
        if matches!(self.body, Body::Pages) {
            let (cx, cy) = ((x - body.left) as f32, (y - body.top) as f32);
            self.pan.0 = (self.pan.0 + cx) * k - cx;
            self.scroll = (self.scroll + cy) * k - cy;
        } else {
            let (cx, cy) = ((x - (body.left + body.right) / 2) as f32, (y - (body.top + body.bottom) / 2) as f32);
            self.pan = ((self.pan.0 - cx) * k + cx, (self.pan.1 - cy) * k + cy);
        }
        self.zoom = z;
        self.clamp_pan();
        unsafe {
            SetTimer(self.hwnd, T_ZOOM, 250, None); // settled: drawn again sharp, at the new size
            InvalidateRect(self.hwnd, null(), 0);
        }
    }

    /// Keep what's zoomed covering the box (centred where it's smaller).
    fn clamp_pan(&mut self) {
        let (body, _) = self.rects();
        let (bw, bh) = ((body.right - body.left) as f32, (body.bottom - body.top) as f32);
        if matches!(self.body, Body::Pages) {
            self.text_h = self.pages_h(&body);
            let pw = self.page_rects(&body).first().map_or(0, |r| r.right - r.left + self.px(14)) as f32;
            self.pan = (self.pan.0.clamp(0.0, (pw - bw).max(0.0)), 0.0);
            self.scroll = self.scroll.clamp(0.0, self.max_scroll());
        } else if let Some((fw, fh)) = self.pic_fit(&body) {
            let (mx, my) = (((fw * self.zoom - bw) / 2.0).max(0.0), ((fh * self.zoom - bh) / 2.0).max(0.0));
            self.pan = (self.pan.0.clamp(-mx, mx), self.pan.1.clamp(-my, my));
        }
    }

    /// A drag on what's zoomed (or on a PDF's pages): moved with the pointer.
    fn pan_to(&mut self, x: i32, y: i32) {
        let (x0, y0, a, b) = self.pan_from;
        let (dx, dy) = ((x - x0) as f32, (y - y0) as f32);
        if matches!(self.body, Body::Pages) {
            (self.pan.0, self.scroll) = (a - dx, b - dy);
        } else {
            self.pan = (a + dx, b + dy);
        }
        self.clamp_pan();
        unsafe { InvalidateRect(self.hwnd, null(), 0) };
    }

    /// The zoom settled: a picture fetched bigger, a PDF's pages drawn again at their new width (the one on screen
    /// first), so neither is a blur of the fitted one.
    fn zoom_settled(&mut self) {
        unsafe { KillTimer(self.hwnd, T_ZOOM) };
        let (body, _) = self.rects();
        match self.body {
            Body::Picture => {
                let want = (((body.right - body.left).max(body.bottom - body.top)) as f32 * self.zoom) as i32;
                if want > self.asked && self.asked < 2560 {
                    self.asked = want.min(2560);
                    fetch_pic(self.hwnd, self.key.clone(), self.asked);
                }
            }
            Body::Pages => {
                let w = (((body.right - body.left - self.px(14)) as f32 * self.zoom) as u32).clamp(200, 2400);
                if w > self.pdf_w + self.pdf_w / 8 {
                    self.pdf_w = w;
                    let off = self.scroll.round() as i32;
                    let first = self.page_rects(&body).iter().position(|r| r.bottom - off > body.top).unwrap_or(0);
                    let gen = PDF_GEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                    pdf_pages(self.hwnd, self.pdf_path.clone(), w, gen, first as u32);
                }
            }
            _ => {}
        }
    }

    fn got_page(&mut self, (gen, n, i, png): Page) {
        if gen != PDF_GEN.load(std::sync::atomic::Ordering::Relaxed) || !matches!(self.body, Body::Pages) {
            return;
        }
        if n == 0 {
            self.body = Body::Note("Can't preview this PDF");
            self.relayout();
            return;
        }
        // its height per unit of width, from the PNG's header (A4 until it comes)
        let a = png.as_ref().filter(|p| p.len() > 24).map_or(1.414, |p| {
            let be = |o: usize| u32::from_be_bytes([p[o], p[o + 1], p[o + 2], p[o + 3]]) as f32;
            be(20) / be(16).max(1.0)
        });
        self.pdf_total = n;
        if self.pdf.len() <= i {
            self.pdf.resize(i + 1, (1.414, None));
        }
        self.pdf[i] = (a, png);
        self.pdf_bmp.remove(&i); // drawn again, bigger
        unsafe { InvalidateRect(self.hwnd, null(), 0) };
    }

    /// Decode the pages on screen for this canvas, let go of the rest; and how tall they all are.
    fn page_bitmaps(&mut self, body: &RECT) {
        let rs = self.page_rects(body);
        self.text_h = self.pages_h(body);
        let off = self.scroll.round() as i32;
        let gen = self.cv.gen;
        for (i, r) in rs.iter().enumerate() {
            let seen = r.bottom - off > body.top && r.top - off < body.bottom;
            if !seen {
                self.pdf_bmp.remove(&i);
            } else if self.pdf_bmp.get(&i).is_none_or(|b| b.1 != gen) {
                // whole: the page is drawn at the width it's shown (zooming draws it again)
                if let Some((px, w, h)) = self.pdf[i].1.as_ref().and_then(|p| png_pixels(p, i32::MAX)) {
                    if let Some(bm) = self.cv.make_bitmap(&px, w, h) {
                        self.pdf_bmp.insert(i, (bm, gen));
                    }
                }
            }
        }
    }

    fn text_layout(&mut self, width: i32) -> Option<gfx::Text> {
        if self.layout.is_none() && !self.text.is_empty() {
            let f = self.fmt.as_ref().or(self.mono.as_ref())?;
            let l = self.gfx.layout(&self.text, f, width as f32, 1e7)?;
            let base = unsafe { f.GetFontSize() };
            for &(at, len, sp) in &self.spans {
                let r = DWRITE_TEXT_RANGE { startPosition: at, length: len };
                unsafe {
                    let _ = match sp {
                        Span::H(n) => {
                            let _ = l.SetFontWeight(if n <= 2 { DWRITE_FONT_WEIGHT_BOLD } else { DWRITE_FONT_WEIGHT_SEMI_BOLD }, r);
                            l.SetFontSize(base * [1.75, 1.45, 1.2, 1.05, 1.0, 0.95][(n as usize).clamp(1, 6) - 1], r)
                        }
                        Span::Bold => l.SetFontWeight(DWRITE_FONT_WEIGHT_BOLD, r),
                        Span::Italic => l.SetFontStyle(DWRITE_FONT_STYLE_ITALIC, r),
                        Span::Code => l.SetFontFamilyName(windows::core::w!("Consolas"), r).and_then(|_| l.SetFontSize(base * 0.9, r)),
                        Span::Strike => l.SetStrikethrough(true, r),
                        Span::Link => l.SetUnderline(true, r),
                        Span::Size(px) => l.SetFontSize(px * self.scale as f32, r),
                    };
                }
            }
            self.text_h = gfx::metrics(&l).height;
            self.layout = Some(l);
        }
        self.layout.clone()
    }

    fn line(&self) -> f32 {
        match self.body {
            Body::Dir => self.row_h() as f32,
            Body::Pages => self.px(40) as f32,
            _ => (12.0 * 1.17 * self.scale) as f32, // Consolas' line
        }
    }

    fn row_h(&self) -> i32 {
        self.gfx.f.lh + self.px(8)
    }

    fn max_scroll(&self) -> f32 {
        let (body, _) = self.rects();
        let slack = if matches!(self.body, Body::Text) { self.line() } else { 0.0 };
        (self.text_h - (body.bottom - body.top) as f32 + slack).max(0.0)
    }

    /// The row under a client point, for `Body::Dir`.
    fn row_at(&self, x: i32, y: i32) -> Option<usize> {
        let (body, _) = self.rects();
        if !matches!(self.body, Body::Dir) || x < body.left || x >= body.right || y < body.top || y >= body.bottom {
            return None;
        }
        let i = ((y - body.top) as f32 + self.scroll) / self.row_h() as f32;
        (i >= 0.0).then_some(i as usize).filter(|&i| i < self.rows.len())
    }

    /// Ask the shell helper for the icons of the rows on screen (once per kind), decode what has arrived.
    fn dir_icons(&mut self, body: &RECT) {
        let rh = self.row_h() as f32;
        let a = ((self.scroll / rh) as usize).min(self.rows.len());
        let b = (((self.scroll + (body.bottom - body.top) as f32) / rh).ceil() as usize + 1).min(self.rows.len());
        let (size, hw, gen) = (self.px(16), self.hwnd as isize, self.cv.gen);
        for i in a..b.max(a) {
            let key = self.rows[i].key();
            if !self.ent_png.contains_key(&key) && self.ent_asked.insert(key.clone()) {
                let (path, k) = (self.rows[i].path.clone(), key.clone());
                shell::shell_spawn(Box::new(move |dropped| {
                    // dropped (never asked): None, asked again; no icon to be had: empty, not asked again
                    let png = if dropped { None } else { Some(shell::thumbnail(&path, size, true).unwrap_or_default()) };
                    let m: Box<(String, Option<Vec<u8>>)> = Box::new((k, png));
                    unsafe { PostMessageW(hw as HWND, WM_ICON, 0, Box::into_raw(m) as isize) };
                }));
            }
            if self.ent_bmp.get(&key).is_none_or(|x| x.1 != gen) {
                if let Some((px, w, h)) = self.ent_png.get(&key).and_then(|p| png_pixels(p, size)) {
                    if let Some(bm) = self.cv.make_bitmap(&px, w, h) {
                        self.ent_bmp.insert(key, (bm, gen));
                    }
                }
            }
        }
    }

    fn got_icon(&mut self, (key, png): (String, Option<Vec<u8>>)) {
        match png {
            Some(p) if p.is_empty() => return, // none to be had: asking again (each repaint) would never stop
            Some(p) => {
                self.ent_png.insert(key.clone(), p);
                self.ent_bmp.remove(&key);
            }
            None => {}
        }
        self.ent_asked.remove(&key);
        unsafe { InvalidateRect(self.hwnd, null(), 0) };
    }

    fn thumb_len(&self, bh: f32) -> f32 {
        (bh * bh / self.text_h).max(self.px(24) as f32)
    }

    /// The scrollbar's thumb: only for text that doesn't fit, wider while it's dragged.
    fn thumb(&self) -> Option<RECT> {
        let (body, _) = self.rects();
        let bh = (body.bottom - body.top) as f32;
        if !matches!(self.body, Body::Text | Body::Dir | Body::Pages) || self.text_h <= bh {
            return None;
        }
        let len = self.thumb_len(bh);
        let top = body.top as f32 + (bh - len) * self.scroll / self.max_scroll().max(1.0);
        let right = self.card().right - self.px(3);
        let w = self.px(if self.drag == Some(Bar::Thumb) { 7 } else { 4 });
        Some(RECT { left: right - w, top: top as i32, right, bottom: (top + len) as i32 })
    }

    /// A press on the scrollbar's strip (wider than the thumb): grab the thumb, or page towards the pointer.
    fn sb_down(&mut self, x: i32, y: i32) -> bool {
        let Some(t) = self.thumb() else { return false };
        let (body, _) = self.rects();
        if x < self.card().right - self.px(16) || y < body.top || y >= body.bottom {
            return false;
        }
        if y >= t.top && y < t.bottom {
            self.grab = y - t.top;
            self.drag = Some(Bar::Thumb);
            unsafe { SetCapture(self.hwnd) };
        } else {
            let page = (body.bottom - body.top) as f32 - self.line();
            self.scroll = (self.scroll + if y < t.top { -page } else { page }).clamp(0.0, self.max_scroll());
        }
        unsafe { InvalidateRect(self.hwnd, null(), 0) };
        true
    }

    fn drag_thumb(&mut self, y: i32) {
        let (body, _) = self.rects();
        let bh = (body.bottom - body.top) as f32;
        let free = (bh - self.thumb_len(bh)).max(1.0);
        let t = ((y - self.grab - body.top) as f32 / free).clamp(0.0, 1.0);
        self.scroll = t * self.max_scroll();
        unsafe { InvalidateRect(self.hwnd, null(), 0) };
    }

    fn wheel(&mut self, delta: i32) {
        self.stop_auto();
        if !matches!(self.body, Body::Text | Body::Dir | Body::Pages) {
            return;
        }
        self.scroll = (self.scroll - delta as f32 / 120.0 * 3.0 * self.line()).clamp(0.0, self.max_scroll());
        unsafe { InvalidateRect(self.hwnd, null(), 0) };
    }

    // -- middle-click autoscroll, as in the list: press to start, the pointer's distance from the anchor is the speed
    fn stop_auto(&mut self) {
        if self.auto.take().is_some() {
            unsafe {
                KillTimer(self.hwnd, T_AUTO);
                ReleaseCapture();
                InvalidateRect(self.hwnd, null(), 0);
            }
        }
    }

    fn mdown(&mut self, x: i32, y: i32) {
        if self.auto.is_some() {
            return self.stop_auto();
        }
        if self.thumb().is_some() {
            let now = Instant::now();
            self.auto = Some(Auto { x, y, t0: now, moved: false, last: now });
            unsafe {
                SetCapture(self.hwnd);
                SetTimer(self.hwnd, T_AUTO, 15, None);
                InvalidateRect(self.hwnd, null(), 0);
            }
        }
    }

    /// Held and dragged: stop on release. A quick click keeps scrolling until the next click.
    fn mup(&mut self) {
        if self.auto.as_ref().is_some_and(|a| a.moved || a.t0.elapsed() > Duration::from_millis(400)) {
            self.stop_auto();
        }
    }

    fn auto_tick(&mut self) {
        let Some(a) = &mut self.auto else { return };
        let now = Instant::now();
        let dt = (now - a.last).as_secs_f32().min(0.05);
        a.last = now;
        let mut pt = windows_sys::Win32::Foundation::POINT { x: 0, y: 0 };
        unsafe {
            GetCursorPos(&mut pt);
            windows_sys::Win32::Graphics::Gdi::ScreenToClient(self.hwnd, &mut pt);
        }
        let d = (pt.y - a.y) as f32 / self.scale as f32;
        let e = if d.abs() < 12.0 { 0.0 } else { d - 12.0 * d.signum() };
        a.moved |= e != 0.0;
        let v = (e * e.abs() * 0.05 + e * 4.0) * self.scale as f32 * dt;
        self.scroll = (self.scroll + v).clamp(0.0, self.max_scroll());
        unsafe { InvalidateRect(self.hwnd, null(), 0) };
    }

    fn paint(&mut self) {
        let (body, ctl) = self.rects();
        // decode the picture for this canvas and box (after a resize or a GPU reset, again)
        if let Some(png) = &self.png {
            // zoomed: the whole picture fetched (a bigger one comes once the zoom settles)
            let size = if self.zoom > 1.0 { i32::MAX } else { (body.right - body.left).max(body.bottom - body.top) };
            if self.pic.as_ref().is_none_or(|p| p.3 != self.cv.gen || (p.4 != size && !self.live)) {
                self.pic = png_pixels(png, size).and_then(|(px, w, h)| self.cv.make_bitmap(&px, w, h).map(|b| (b, w, h, self.cv.gen, size)));
            }
        }
        if matches!(self.body, Body::Anim) && self.gif_bmp.as_ref().is_none_or(|b| b.1 != self.cv.gen) {
            if let Some((px, w, h, _)) = &self.gif {
                self.gif_bmp = self.cv.make_bitmap(px, *w, *h).map(|b| (b, self.cv.gen));
            }
        }
        if matches!(self.body, Body::Dir) {
            self.dir_icons(&body);
        }
        if matches!(self.body, Body::Pages) {
            self.page_bitmaps(&body);
        }
        let layout = if matches!(self.body, Body::Text) { self.text_layout(body.right - body.left) } else { None };
        if !self.cv.begin() {
            return;
        }
        let (g, cv, lh, s) = (&self.gfx, &self.cv, self.gfx.f.lh, self.scale);
        let px = |v: i32| (v as f64 * s).round() as i32;
        let rad = |v: f64| (v * s) as f32;
        let c = self.card();
        let mid = |r: &RECT| (r.top + r.bottom - lh) / 2;
        let glyph = |s: &str, fallback: &str, r: &RECT, c: u32| match &self.icons {
            Some(f) => {
                if let Some(t) = g.layout(&w(s), f, 1e4, 1e4) {
                    let m = gfx::metrics(&t);
                    cv.text(&t, r.left + (r.right - r.left - m.width.round() as i32) / 2, r.top + (r.bottom - r.top - m.height.round() as i32) / 2, c);
                }
            }
            None => put_mid(g, cv, fallback, &g.f.reg, r, mid(r), c),
        };
        // flush against the window's right edge: a panel, a hairline along its left (the divider strip is its own)
        cv.clear(theme().card);
        cv.fill(&RECT { left: 0, top: c.top, right: 1, bottom: c.bottom }, theme().line, 1.0);
        if self.grip > 0.0 {
            // the divider's grip: the middle quarter of the strip, lit by the main window (hover, drag)
            let (x, y, half) = (c.left / 2, (c.top + c.bottom) / 2, (c.bottom - c.top) / 8);
            cv.rrect_a(&RECT { left: x - px(2), top: y - half, right: x + px(2), bottom: y + half }, rad(2.0), Some(theme().accent), None, self.grip);
        }
        // the bar: the Preview and Details toggles (an eye, an i; their names when there's room), a hairline under it
        let bar = self.bar_h();
        cv.fill(&RECT { left: c.left, top: bar - 1, right: c.right, bottom: bar }, theme().line, 1.0);
        for (k, r) in self.bar_btns() {
            let on = self.show & if k == Btn::Preview { 1 } else { 2 } != 0;
            if on || self.bar_hot == Some(k) {
                cv.rrect(&r, rad(6.0), Some(if on { theme().sel } else { theme().row }), None);
            }
            let fg = if on { theme().text } else { theme().muted };
            let (icon, alt, name) = match k {
                Btn::Preview => ("\u{E890}", "◉", crate::i18n::t("preview.tab")),
                Btn::Details => ("\u{E946}", "i", crate::i18n::t("preview.details")),
            };
            let named = r.right - r.left > r.bottom - r.top + px(8);
            let ir = if named { RECT { left: r.left + px(10), right: r.left + px(26), ..r } } else { r };
            glyph(icon, alt, &ir, fg);
            if named {
                put(g, cv, name, &g.f.reg, ir.right + px(8), mid(&r), fg);
            }
        }
        // the name and the size / type line, unless the media controls had to come up over them
        let bw = (body.right - body.left) as f32;
        if ctl.bottom == 0 || ctl.top >= bar + px(12) + 2 * lh {
            if let Some(t) = g.layout(&w(&self.title), &g.f.semi, bw, lh as f32) {
                cv.text(&t, body.left, bar + px(12), theme().text);
            }
            let detail = if self.cut { format!("{} - first {} KB shown", self.detail, TEXT_MAX / 1024) } else { self.detail.clone() };
            if let Some(t) = g.layout(&w(&detail), &g.f.reg, bw, lh as f32) {
                cv.text(&t, body.left, bar + px(12) + lh, theme().muted);
            }
        }
        // both toggles on: the details under the preview, a hairline between
        if let (Some(info), false) = (self.split().1, matches!(self.body, Body::Props)) {
            let y = info.top - px(8);
            cv.fill(&RECT { left: c.left + px(12), top: y, right: c.right - px(12), bottom: y + 1 }, theme().line, 1.0);
            self.paint_props(&info);
        }
        match self.body {
            Body::Note(m) => put_mid(g, cv, m, &g.f.reg, &body, mid(&body), theme().muted),
            Body::Props => self.paint_props(&body),
            Body::Text => {
                if let Some(l) = &layout {
                    cv.clip(&body);
                    cv.text(l, body.left, body.top - self.scroll.round() as i32, theme().text);
                    cv.unclip();
                }
                if let Some(r) = self.thumb() {
                    let a = if self.drag == Some(Bar::Thumb) { 0.9 } else { 0.45 };
                    cv.rrect_a(&r, (r.right - r.left) as f32 / 2.0, Some(theme().muted), None, a);
                }
            }
            Body::Dir => {
                cv.clip(&body);
                if self.rows.is_empty() {
                    put_mid(g, cv, "(empty)", &g.f.reg, &body, body.top + px(8), theme().muted);
                }
                let (rh, off) = (self.row_h(), self.scroll.round() as i32);
                let first = (off / rh).max(0) as usize;
                for (i, e) in self.rows.iter().enumerate().skip(first) {
                    let top = body.top + i as i32 * rh - off;
                    if top >= body.bottom {
                        break;
                    }
                    let r = RECT { left: body.left, top, right: body.right - px(10), bottom: top + rh };
                    if self.hot == Some(i) {
                        cv.rrect(&r, rad(5.0), Some(theme().hl), None);
                    }
                    let ty = top + (rh - lh) / 2;
                    if let Some((bm, _)) = self.ent_bmp.get(&e.key()) {
                        let iy = top + (rh - px(16)) / 2;
                        cv.bitmap(bm, &RECT { left: r.left + px(6), top: iy, right: r.left + px(22), bottom: iy + px(16) }, 1.0);
                    }
                    let size = if e.dir { String::new() } else { super::fmt_size(e.size as i64) };
                    let sw = if size.is_empty() { 0 } else { g.layout(&w(&size), &g.f.reg, 1e4, 1e4).map_or(0, |t| gfx::metrics(&t).width.ceil() as i32) };
                    if sw > 0 {
                        put(g, cv, &size, &g.f.reg, r.right - px(8) - sw, ty, theme().muted);
                    }
                    cv.clip(&RECT { left: r.left + px(28), right: r.right - px(16) - sw, ..r });
                    put(g, cv, &e.name, &g.f.reg, r.left + px(30), ty, theme().text);
                    cv.unclip();
                }
                cv.unclip();
                if let Some(r) = self.thumb() {
                    let a = if self.drag == Some(Bar::Thumb) { 0.9 } else { 0.45 };
                    cv.rrect_a(&r, (r.right - r.left) as f32 / 2.0, Some(theme().muted), None, a);
                }
            }
            Body::Picture | Body::Media => {
                // the picture, contained and centered (for audio: the album art, else the file's icon)
                let bx = if self.note.is_empty() { body } else { RECT { bottom: body.bottom - 2 * lh, ..body } };
                if let (Some((b, ..)), Some((fw, fh))) = (&self.pic, self.pic_fit(&bx)) {
                    if matches!(self.body, Body::Picture) || self.audio {
                        let (dw, dh) = ((fw * self.zoom).round() as i32, (fh * self.zoom).round() as i32);
                        let x = bx.left + (bx.right - bx.left - dw) / 2 + self.pan.0.round() as i32;
                        let y = bx.top + (bx.bottom - bx.top - dh) / 2 + self.pan.1.round() as i32;
                        cv.clip(&body);
                        cv.bitmap(b, &RECT { left: x, top: y, right: x + dw, bottom: y + dh }, 1.0);
                        cv.unclip();
                    }
                }
                if !self.note.is_empty() {
                    put_mid(g, cv, self.note, &g.f.reg, &body, body.bottom - lh - px(4), theme().muted);
                }
            }
            Body::Handler => {}
            Body::Pages => {
                let off = self.scroll.round() as i32;
                cv.clip(&body);
                let rs = self.page_rects(&body);
                let dx = self.pan.0.round() as i32;
                for (i, r) in rs.iter().enumerate() {
                    let r = RECT { left: r.left - dx, top: r.top - off, right: r.right - dx, bottom: r.bottom - off };
                    if r.bottom <= body.top || r.top >= body.bottom {
                        continue;
                    }
                    match self.pdf_bmp.get(&i) {
                        Some((b, _)) => cv.bitmap(b, &r, 1.0),
                        None => cv.fill(&r, 0xffffff, 1.0), // still being drawn (or couldn't be)
                    }
                    cv.rrect(&r, 0.0, None, Some(theme().line));
                }
                match rs.last() {
                    None => put_mid(g, cv, "…", &g.f.reg, &body, mid(&body), theme().muted),
                    Some(r) if self.pdf_total > PDF_MAX => {
                        let note = format!("First {PDF_MAX} of {} pages shown", self.pdf_total);
                        put_mid(g, cv, &note, &g.f.reg, &RECT { right: r.right, ..body }, r.bottom - off + px(10), theme().muted);
                    }
                    _ => {}
                }
                cv.unclip();
                if let Some(r) = self.thumb() {
                    let a = if self.drag == Some(Bar::Thumb) { 0.9 } else { 0.45 };
                    cv.rrect_a(&r, (r.right - r.left) as f32 / 2.0, Some(theme().muted), None, a);
                }
            }
            Body::Anim => {
                if let (Some((b, _)), Some((_, pw, ph, _))) = (&self.gif_bmp, &self.gif) {
                    let k = ((body.right - body.left) as f64 / *pw as f64).min((body.bottom - body.top) as f64 / *ph as f64).min(1.0);
                    let (dw, dh) = ((*pw as f64 * k).round() as i32, (*ph as f64 * k).round() as i32);
                    let (x, y) = (body.left + (body.right - body.left - dw) / 2, body.top + (body.bottom - body.top - dh) / 2);
                    cv.bitmap(b, &RECT { left: x, top: y, right: x + dw, bottom: y + dh }, 1.0);
                }
            }
        }
        if let Some(a) = &self.auto {
            let (x, y) = (a.x as f32, a.y as f32);
            cv.circle(x, y, rad(13.0), theme().card, 0.95);
            cv.circle_line(x, y, rad(13.0), theme().muted, 1.0);
            cv.chevron(x, y - rad(5.0), rad(4.0), false, theme().text, rad(1.5));
            cv.chevron(x, y + rad(5.0), rad(4.0), true, theme().text, rad(1.5));
        }
        if matches!(self.body, Body::Media) {
            // the seek bar across; under it ▶ / ❚❚ and the time, the toggles, the speaker (mute) and the volume at the end
            let bar = |t: &RECT, f: f64| {
                let y = (t.top + t.bottom) / 2;
                let x = t.left + ((t.right - t.left) as f64 * f.clamp(0.0, 1.0)) as i32;
                cv.rrect_a(&RECT { left: t.left, top: y - px(2), right: t.right, bottom: y + px(2) }, rad(2.0), Some(theme().muted), None, 0.35);
                cv.rrect(&RECT { left: t.left, top: y - px(2), right: x.max(t.left + px(4)), bottom: y + px(2) }, rad(2.0), Some(theme().accent), None);
                cv.circle(x as f32, y as f32, rad(6.0), theme().accent, 1.0);
            };
            let (pos, dur) = self.times().unwrap_or((0.0, 0.0));
            bar(&self.track(), if dur > 0.0 { pos / dur } else { 0.0 });
            let b = self.play_btn();
            cv.rrect(&b, rad(6.0), Some(theme().bg), Some(theme().line));
            let playing = self.playing();
            glyph(if playing { "\u{E769}" } else { "\u{E768}" }, if playing { "❚❚" } else { "▶" }, &b, theme().text);
            let m = self.mute_btn();
            let opts = self.opt_btns();
            let time = if dur > 0.0 { format!("{} / {}", clock(pos), clock(dur)) } else { "…".into() };
            if b.right + px(12) + g.width(&time, &g.f.reg) <= opts.first().map_or(m.left, |o| o.1.left) - px(4) {
                super::put(g, cv, &time, &g.f.reg, b.right + px(12), mid(&b), theme().muted);
            }
            for (o, r) in opts {
                let on = if o == Opt::Loop { self.looping } else { self.autoplay };
                if on || self.opt_hot == Some(o) {
                    cv.rrect(&r, rad(6.0), Some(if on { theme().sel } else { theme().row }), None);
                }
                let (icon, alt) = if o == Opt::Loop { ("\u{E8EE}", "⟳") } else { ("\u{EC57}", "A") }; // repeat all, play in a ring
                glyph(icon, alt, &r, if on { theme().text } else { theme().muted });
            }
            let v = if self.muted { 0.0 } else { self.vol };
            let speaker = if v <= 0.0 { "\u{E74F}" } else if v < 0.34 { "\u{E993}" } else if v < 0.67 { "\u{E994}" } else { "\u{E995}" }; // mute, volume 1–3
            glyph(speaker, if v == 0.0 { "×" } else { "♪" }, &m, if self.muted { theme().muted } else { theme().text });
            let vt = self.vol_track();
            if vt.right > vt.left {
                bar(&vt, v as f64);
            }
        }
        self.cv.end();
    }

    /// The Details: each name in a column as wide as the widest (up to 40%), its value beside it, wrapped.
    fn paint_props(&self, body: &RECT) {
        let (g, cv, lh) = (&self.gfx, &self.cv, self.gfx.f.lh);
        cv.clip(body);
        let nw = self.props.iter().map(|(n, _)| g.width(n, &g.f.reg)).max().unwrap_or(0).min((body.right - body.left) * 2 / 5);
        let vw = (body.right - body.left - nw - self.px(16)).max(1);
        let rtl = crate::i18n::rtl();
        let (nx, vx) = if rtl { (body.right - nw, body.left) } else { (body.left, body.left + nw + self.px(16)) };
        let mut y = body.top;
        for (n, v) in &self.props {
            if y + lh > body.bottom {
                break; // whole rows only
            }
            if let Some(t) = g.layout(&w(n), &g.f.reg, nw as f32, lh as f32) {
                cv.text(&t, nx, y, theme().muted);
            }
            let mut h = lh;
            if let Some(t) = g.layout(&w(v), &g.f.reg, vw as f32, 1e4) {
                h = h.max(gfx::metrics(&t).height.ceil() as i32);
                cv.text(&t, vx, y, theme().text);
            }
            y += h + self.px(8);
        }
        cv.unclip();
    }
}

unsafe extern "system" fn preview_proc(h: HWND, m: u32, wp: WPARAM, l: LPARAM) -> LRESULT {
    match m {
        WM_ERASEBKGND => return 1,
        WM_NCHITTEST => {
            // the divider strip: the main window handles it (hover, drag)
            let mut pt = windows_sys::Win32::Foundation::POINT { x: (l & 0xffff) as i16 as i32, y: ((l >> 16) & 0xffff) as i16 as i32 };
            windows_sys::Win32::Graphics::Gdi::ScreenToClient(h, &mut pt);
            let gap = (GAP as f64 * windows_sys::Win32::UI::HiDpi::GetDpiForWindow(h) as f64 / 96.0).round() as i32;
            return if pt.x < gap { HTTRANSPARENT as LRESULT } else { HTCLIENT as LRESULT };
        }
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            BeginPaint(h, &mut ps);
            with(|p| p.paint());
            EndPaint(h, &ps);
            return 0;
        }
        WM_SIZE => {
            with(|p| p.relayout());
            return 0;
        }
        WM_TIMER if wp == T_MEDIA => {
            with(|p| p.tick());
            return 0;
        }
        WM_TIMER if wp == T_GIF => {
            with(|p| p.gif_tick());
            return 0;
        }
        WM_TIMER if wp == T_AUTO => {
            with(|p| p.auto_tick());
            return 0;
        }
        WM_ICON => {
            let p = l as *mut (String, Option<Vec<u8>>);
            if with(|p2| p2.got_icon(*Box::from_raw(p))).is_none() {
                PostMessageW(h, m, wp, l); // busy: try again in a moment
            }
            return 0;
        }
        WM_PAGE => {
            let p = l as *mut Page;
            if with(|p2| p2.got_page(*Box::from_raw(p))).is_none() {
                PostMessageW(h, m, wp, l); // busy: try again in a moment
            }
            return 0;
        }
        WM_MOUSELEAVE => {
            with(|p| {
                p.tracking = false;
                if p.hot.take().is_some() | p.bar_hot.take().is_some() | p.opt_hot.take().is_some() {
                    InvalidateRect(p.hwnd, null(), 0);
                }
            });
            return 0;
        }
        WM_SETCURSOR if (l & 0xffff) as u32 == HTCLIENT && with(|p| p.hot.is_some() && p.auto.is_none()) == Some(true) => {
            SetCursor(LoadCursorW(null_mut(), IDC_HAND));
            return 1;
        }
        WM_MOUSEWHEEL => {
            let d = ((wp >> 16) & 0xffff) as i16 as i32;
            if wp & 0x0008 != 0 {
                // MK_CONTROL: zoom about the pointer
                let mut pt = windows_sys::Win32::Foundation::POINT { x: (l & 0xffff) as i16 as i32, y: ((l >> 16) & 0xffff) as i16 as i32 };
                windows_sys::Win32::Graphics::Gdi::ScreenToClient(h, &mut pt);
                with(|p| p.zoom_at(d, pt.x, pt.y));
            } else {
                with(|p| p.wheel(d));
            }
            return 0;
        }
        WM_MBUTTONDOWN => {
            let (x, y) = xy(l);
            with(|p| p.mdown(x, y));
            return 0;
        }
        WM_MBUTTONUP => {
            with(|p| p.mup());
            return 0;
        }
        WM_RBUTTONDOWN => {
            with(|p| p.stop_auto());
            return 0;
        }
        WM_TIMER if wp == T_ZOOM => {
            with(|p| p.zoom_settled());
            return 0;
        }
        WM_PIC => {
            let b = Box::from_raw(l as *mut (String, Vec<u8>));
            got_pic(&b.0, Some(b.1));
            return 0;
        }
        WM_LBUTTONDBLCLK => {
            // on a picture: in to 2.5× about the pointer, or back to fitting; on a zoomed PDF: back; else a click
            let (x, y) = xy(l);
            let zoomed = with(|p| {
                let on = p.zoomable() && inside(&p.rects().0, x, y) && (p.zoom > 1.0 || matches!(p.body, Body::Picture));
                if on {
                    p.zoom_to(if p.zoom > 1.0 { 1.0 } else { 2.5 }, x, y);
                }
                on
            });
            if zoomed == Some(true) {
                return 0;
            }
            return preview_proc(h, WM_LBUTTONDOWN, wp, l);
        }
        WM_SETCURSOR if (l & 0xffff) as u32 == HTCLIENT && with(|p| p.drag == Some(Bar::Pan) || p.zoom > 1.0 && p.zoomable() && p.under_pointer()) == Some(true) => {
            SetCursor(LoadCursorW(null_mut(), IDC_SIZEALL)); // what's zoomed can be moved about
            return 1;
        }
        WM_SETCURSOR if with(|p| p.auto.is_some()) == Some(true) => {
            SetCursor(LoadCursorW(null_mut(), IDC_SIZENS));
            return 1;
        }
        WM_LBUTTONDOWN => {
            let (x, y) = xy(l);
            // a toggle: the item is shown again, the new way (from the main window, which picks it); one stays on
            if let Some(b) = with(|p| p.btn_at(x, y)).flatten() {
                let flip = |p: &mut Preview| {
                    let n = p.show ^ if b == Btn::Preview { 1 } else { 2 };
                    (n != 0).then(|| (p.show, p.key) = (n, String::new())).is_some()
                };
                if with(flip) == Some(true) {
                    SetTimer(GetParent(h), super::T_PREVIEW, 0, None);
                    InvalidateRect(h, null(), 0);
                    super::with(|u| u.save_settings());
                }
                return 0;
            }
            let mut save = false;
            with(|p| {
                p.stop_auto();
                if p.sb_down(x, y) {
                    return;
                }
                p.press = p.row_at(x, y);
                if p.zoomable() && (p.zoom > 1.0 || matches!(p.body, Body::Pages)) && inside(&p.rects().0, x, y) {
                    p.pan_from = (x, y, p.pan.0, if matches!(p.body, Body::Pages) { p.scroll } else { p.pan.1 });
                    p.drag = Some(Bar::Pan);
                    SetCapture(h);
                    return;
                }
                if p.player.is_none() {
                    return;
                }
                let wide = |t: RECT| RECT { left: t.left - p.px(8), right: t.right + p.px(8), ..t };
                if inside(&p.play_btn(), x, y) {
                    p.toggle();
                } else if let Some(o) = p.opt_at(x, y) {
                    p.flip(o);
                    save = true;
                } else if inside(&p.mute_btn(), x, y) {
                    p.mute();
                } else if let Some(b) = [(Bar::Seek, p.track()), (Bar::Volume, p.vol_track())].into_iter().find(|(_, t)| inside(&wide(*t), x, y)).map(|b| b.0) {
                    p.drag = Some(b);
                    SetCapture(h);
                    if b == Bar::Seek { p.seek(x) } else { p.volume(x) }
                }
            });
            if save {
                super::with(|u| u.save_settings()); // outside `with`: it reads the pane's settings
            }
            return 0;
        }
        WM_MOUSEMOVE => {
            let (x, y) = xy(l);
            with(|p| match p.drag {
                Some(Bar::Seek) => p.seek(x),
                Some(Bar::Volume) => p.volume(x),
                Some(Bar::Thumb) => p.drag_thumb(y),
                Some(Bar::Pan) => p.pan_to(x, y),
                None => {
                    let hot = p.row_at(x, y);
                    let bar = p.btn_at(x, y);
                    let opt = p.opt_at(x, y);
                    if hot != p.hot || bar != p.bar_hot || opt != p.opt_hot {
                        (p.hot, p.bar_hot, p.opt_hot) = (hot, bar, opt);
                        p.set_tip();
                        InvalidateRect(p.hwnd, null(), 0);
                    }
                    if (hot.is_some() || bar.is_some() || opt.is_some()) && !p.tracking {
                        p.tracking = true;
                        let mut t = TRACKMOUSEEVENT { cbSize: size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: p.hwnd, dwHoverTime: 0 };
                        TrackMouseEvent(&mut t);
                    }
                }
            });
            return 0;
        }
        WM_LBUTTONUP | WM_CAPTURECHANGED => {
            if m == WM_LBUTTONUP {
                let (x, y) = xy(l);
                // a click on the row that was pressed opens it, outside `with`: it may start a search, which re-enters the pane
                if let Some(path) = with(|p| p.press.take().filter(|&i| p.row_at(x, y) == Some(i)).map(|i| p.rows[i].path.clone())).flatten() {
                    super::open_item(&path);
                    return 0;
                }
            }
            if with(|p| p.drag.take().is_some()) == Some(true) {
                if m == WM_LBUTTONUP {
                    ReleaseCapture();
                }
                with(|p| unsafe { InvalidateRect(p.hwnd, null(), 0) }); // the thumb narrows again
            }
            if m == WM_CAPTURECHANGED {
                with(|p| {
                    if p.auto.take().is_some() {
                        KillTimer(p.hwnd, T_AUTO); // something else took the pointer
                        InvalidateRect(p.hwnd, null(), 0);
                    }
                });
            }
            return 0;
        }
        _ => {}
    }
    DefWindowProcW(h, m, wp, l)
}

/// The video's window: the media engine draws into it; a click pauses or plays.
unsafe extern "system" fn video_proc(h: HWND, m: u32, wp: WPARAM, l: LPARAM) -> LRESULT {
    match m {
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            BeginPaint(h, &mut ps);
            EndPaint(h, &ps);
            return 0;
        }
        WM_LBUTTONDOWN => {
            with(|p| p.toggle());
            return 0;
        }
        _ => {}
    }
    DefWindowProcW(h, m, wp, l)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_is_told_from_binary_and_decoded() {
        assert!(looks_text(b"fn main() {}\n"));
        assert!(looks_text(&[0xff, 0xfe, b'h', 0, b'i', 0]));
        assert!(!looks_text(b"MZ\x90\0\x03\0"));
        assert_eq!(String::from_utf16_lossy(&decode(&[0xff, 0xfe, b'h', 0, b'i', 0], false)), "hi");
        assert_eq!(String::from_utf16_lossy(&decode("\u{feff}é".as_bytes(), false)), "é");
        assert_eq!(String::from_utf16_lossy(&decode(&[b'a', 0xe9], false)), "aé"); // not UTF-8: Latin-1
        assert_eq!(String::from_utf16_lossy(&decode(&"ab€".as_bytes()[..4], true)), "ab"); // cut inside the €
        assert_eq!(clock(75.0), "1:15");
        assert_eq!(clock(3725.0), "1:02:05");
    }

    #[test]
    fn markdown_marks_become_spans() {
        let (t, s) = markdown("# Title #\n**bold** and `a*b` in snake_case_name\n- [x] done\n> said\n```\n*raw*\n```\n[link](http://x) \\*lit\\*");
        assert_eq!(t, "Title\nbold and a*b in snake_case_name\n☑ done\n┃ said\n*raw*\nlink *lit*\n");
        let at = |w: &str| t.encode_utf16().collect::<Vec<_>>().windows(w.len()).position(|x| String::from_utf16_lossy(x) == w).unwrap() as u32;
        assert!(s.contains(&(0, 5, Span::H(1))));
        assert!(s.contains(&(at("bold"), 4, Span::Bold)));
        assert!(s.contains(&(at("a*b"), 3, Span::Code)));
        assert!(s.contains(&(at("said"), 4, Span::Italic)));
        assert!(s.contains(&(at("*raw*"), 5, Span::Code)));
        assert!(s.contains(&(at("link"), 4, Span::Link)));
        assert_eq!(s.len(), 6); // nothing in snake_case_name, the code or the escapes
    }

    #[test]
    fn svg_is_drawn_to_fit_and_pages_come_out_rgba() {
        let f = std::env::temp_dir().join("mosaic-test-wide.svg");
        std::fs::write(&f, r#"<svg xmlns="http://www.w3.org/2000/svg" width="20" height="10"><rect width="10" height="10" fill="red"/></svg>"#).unwrap();
        let png = svg_png(f.to_str().unwrap(), 200).unwrap();
        let _ = std::fs::remove_file(&f);
        let (px, w, h) = super::super::png_pixels(&png, 200).unwrap();
        assert_eq!((w, h), (200, 100));
        assert_eq!(&px[..4], &[0, 0, 255, 255]); // BGRA: red on the left
        assert_eq!(&px[px.len() - 4..], &[255, 255, 255, 255]); // white on the right
        let rgb = {
            let mut out = Vec::new();
            let mut e = png::Encoder::new(&mut out, 1, 1);
            e.set_color(png::ColorType::Rgb);
            e.write_header().unwrap().write_image_data(&[1, 2, 3]).unwrap();
            out
        };
        let (px, _, _) = super::super::png_pixels(&rgba_png(&rgb).unwrap(), 1).unwrap();
        assert_eq!(px, [3, 2, 1, 255]);
    }
}
