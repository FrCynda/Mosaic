//! Extract the Windows shell icon for a file extension or folder and return it
//! as a PNG. Per-extension, so the UI caches one icon per type. Best-effort: any
//! failure returns `None` and the UI falls back to a glyph.

use std::ffi::c_void;
use std::mem::{size_of, zeroed};
use std::ptr;

use windows_sys::Win32::Graphics::Gdi::{
    DeleteObject, GetDC, GetDIBits, GetObjectW, ReleaseDC, BITMAP, BITMAPINFO,
};
use windows_sys::Win32::UI::Shell::{SHGetFileInfoW, SHFILEINFOW};
use windows_sys::Win32::UI::WindowsAndMessaging::{DestroyIcon, GetIconInfo, ICONINFO};

const SHGFI_TYPENAME: u32 = 0x0000_0400;
const SHGFI_USEFILEATTRIBUTES: u32 = 0x0000_0010;
const FILE_ATTRIBUTE_NORMAL: u32 = 0x0000_0080;
const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;
const BI_RGB: u32 = 0;
const DIB_RGB_COLORS: u32 = 0;

/// PNG of the 256 px ("jumbo") shell icon for an extension or folder, the size Explorer's thumbnails use, so a
/// grid tile's placeholder matches the thumbnail that replaces it. Needs a COM-initialised thread.
pub fn jumbo_png(ext: Option<&str>, is_dir: bool) -> Option<Vec<u8>> {
    if let Some(png) = is_dir.then(|| crate::folders10::closed(256)).flatten() {
        return Some(png); // View > Icons…: Windows 10's folders
    }
    use windows_sys::Win32::UI::Controls::ImageList_GetIcon;
    use windows_sys::Win32::UI::Shell::SHGetImageList;
    const SHGFI_SYSICONINDEX: u32 = 0x4000;
    const SHIL_JUMBO: i32 = 4;
    const ILD_TRANSPARENT: u32 = 1;
    const IID_IIMAGELIST: windows_sys::core::GUID = windows_sys::core::GUID::from_u128(0x46eb5926_582e_4017_9fdf_e8998daa0950);
    let name = if is_dir { "folder".to_string() } else { format!("x.{}", ext.unwrap_or("dat")) };
    let wide = crate::wz(&name);
    let attrs = if is_dir { FILE_ATTRIBUTE_DIRECTORY } else { FILE_ATTRIBUTE_NORMAL };
    unsafe {
        let mut info: SHFILEINFOW = zeroed();
        let r = SHGetFileInfoW(wide.as_ptr(), attrs, &mut info, size_of::<SHFILEINFOW>() as u32, SHGFI_SYSICONINDEX | SHGFI_USEFILEATTRIBUTES);
        if r == 0 {
            return None;
        }
        let mut list: *mut c_void = ptr::null_mut();
        if SHGetImageList(SHIL_JUMBO, &IID_IIMAGELIST, &mut list) < 0 || list.is_null() {
            return None;
        }
        // the IImageList pointer doubles as an HIMAGELIST; the system image list is shared, so it is not released
        let hicon = ImageList_GetIcon(list as _, info.iIcon, ILD_TRANSPARENT);
        if hicon.is_null() {
            return None;
        }
        let png = icon_to_png(hicon);
        DestroyIcon(hicon);
        png
    }
}

/// The registry's friendly type name for an extension (e.g. `"Text Document"`)
/// or `"File folder"`. Resolved from the extension alone via
/// `SHGFI_USEFILEATTRIBUTES`, so it touches the registry but never the disk.
pub fn type_name(ext: Option<&str>, is_dir: bool) -> Option<String> {
    let name = if is_dir {
        "folder".to_string()
    } else {
        format!("x.{}", ext.unwrap_or("dat"))
    };
    let wide = crate::wz(&name);
    let attrs = if is_dir {
        FILE_ATTRIBUTE_DIRECTORY
    } else {
        FILE_ATTRIBUTE_NORMAL
    };

    let mut info: SHFILEINFOW = unsafe { zeroed() };
    let res = unsafe {
        SHGetFileInfoW(
            wide.as_ptr(),
            attrs,
            &mut info,
            size_of::<SHFILEINFOW>() as u32,
            SHGFI_TYPENAME | SHGFI_USEFILEATTRIBUTES,
        )
    };
    if res == 0 {
        return None;
    }
    let len = info
        .szTypeName
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(info.szTypeName.len());
    let label = String::from_utf16_lossy(&info.szTypeName[..len]);
    (!label.is_empty()).then_some(label)
}

/// Render an `HICON`'s colour bitmap to a top-down RGBA buffer and PNG-encode it.
unsafe fn icon_to_png(hicon: *mut c_void) -> Option<Vec<u8>> {
    let (rgba, w, h) = icon_rgba(hicon)?;
    encode_png(&rgba, w, h)
}

/// An `HICON`'s pixels as top-down RGBA (straight alpha) with its size.
pub unsafe fn icon_rgba(hicon: *mut c_void) -> Option<(Vec<u8>, u32, u32)> {
    let mut icon_info: ICONINFO = zeroed();
    if GetIconInfo(hicon, &mut icon_info) == 0 {
        return None;
    }
    let hbm_color = icon_info.hbmColor;
    let hbm_mask = icon_info.hbmMask;

    let result = (|| {
        let mut bitmap: BITMAP = zeroed();
        if GetObjectW(
            hbm_color,
            size_of::<BITMAP>() as i32,
            &mut bitmap as *mut _ as *mut c_void,
        ) == 0
        {
            return None;
        }
        let (w, h) = (bitmap.bmWidth, bitmap.bmHeight);
        if w <= 0 || h <= 0 {
            return None;
        }
        let (wu, hu) = (w as usize, h as usize);

        let mut bmi: BITMAPINFO = zeroed();
        bmi.bmiHeader.biSize =
            size_of::<windows_sys::Win32::Graphics::Gdi::BITMAPINFOHEADER>() as u32;
        bmi.bmiHeader.biWidth = w;
        bmi.bmiHeader.biHeight = -h; // top-down
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 32;
        bmi.bmiHeader.biCompression = BI_RGB;

        let hdc = GetDC(ptr::null_mut());
        let mut color = vec![0u8; wu * hu * 4];
        let got = GetDIBits(
            hdc,
            hbm_color,
            0,
            hu as u32,
            color.as_mut_ptr() as *mut c_void,
            &mut bmi,
            DIB_RGB_COLORS,
        );
        let mut mask = vec![0u8; wu * hu * 4];
        GetDIBits(
            hdc,
            hbm_mask,
            0,
            hu as u32,
            mask.as_mut_ptr() as *mut c_void,
            &mut bmi,
            DIB_RGB_COLORS,
        );
        ReleaseDC(ptr::null_mut(), hdc);
        if got == 0 {
            return None;
        }

        // 32-bpp icons carry alpha; older ones are flat, so fall back to the
        // AND mask (white = transparent) when no alpha is present.
        let has_alpha = color.chunks_exact(4).any(|px| px[3] != 0);
        let mut rgba = vec![0u8; wu * hu * 4];
        for i in 0..wu * hu {
            let b = color[i * 4];
            let g = color[i * 4 + 1];
            let r = color[i * 4 + 2];
            let a = if has_alpha {
                color[i * 4 + 3]
            } else if mask[i * 4] == 0 {
                255
            } else {
                0
            };
            rgba[i * 4] = r;
            rgba[i * 4 + 1] = g;
            rgba[i * 4 + 2] = b;
            rgba[i * 4 + 3] = a;
        }
        Some((rgba, wu as u32, hu as u32))
    })();

    DeleteObject(hbm_color);
    if !hbm_mask.is_null() {
        DeleteObject(hbm_mask);
    }
    result
}

/// PNG of straight-alpha RGBA. Shell icons all come through here: a small one padded out to a big square is
/// first scaled up to fill it (`fill_square`).
pub fn encode_png(rgba: &[u8], width: u32, height: u32) -> Option<Vec<u8>> {
    let filled = (width == height).then(|| fill_square(rgba, width as usize)).flatten();
    let rgba = filled.as_deref().unwrap_or(rgba);
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().ok()?;
        writer.write_image_data(rgba).ok()?;
    }
    Some(out)
}

/// The shell hands over an icon with no image as big as asked for padded out to the size asked (the jumbo list
/// in the square's top-left corner, `IShellItemImageFactory` in its middle): a 48 px .ahk icon was a speck in a
/// 256 px tile. That icon cut out and scaled up to fill the `n`×`n` square, as Explorer draws it; `None` when
/// `rgba` isn't such a square.
fn fill_square(rgba: &[u8], n: usize) -> Option<Vec<u8>> {
    if rgba.len() != n * n * 4 {
        return None;
    }
    // what isn't transparent: its bounds (x0, y0, x1, y1), with and without an edge strip, where the image
    // factory draws a faint frame round its square (the jumbo list, which pads into the corner, draws none)
    let edge = n / 32;
    let (mut all, mut inner) = ([n, n, 0, 0], [n, n, 0, 0]);
    for (i, _) in rgba.chunks_exact(4).enumerate().filter(|(_, p)| p[3] > 0) {
        let (x, y) = (i % n, i / n);
        let grow = |b: &mut [usize; 4]| *b = [b[0].min(x), b[1].min(y), b[2].max(x + 1), b[3].max(y + 1)];
        grow(&mut all);
        if x.min(y) >= edge && x.max(y) < n - edge {
            grow(&mut inner);
        }
    }
    // the smallest icon size holding it, in the corner or the middle (the icon's own margins kept)
    let fits = |b: [usize; 4], o: usize, s: usize| b[2] > 0 && b[0] >= o && b[1] >= o && b[2] <= o + s && b[3] <= o + s;
    let (s, o) = [16, 20, 24, 32, 40, 48, 64, 96, 128].into_iter().filter(|&s| s < n).find_map(|s| {
        let c = (n - s) / 2;
        if fits(all, 0, s) { Some((s, 0)) } else { fits(inner, c, s).then_some((s, c)) }
    })?;
    let (ox, oy) = (o, o);
    // bilinear, on premultiplied colour (no dark fringe where it meets the transparent edge)
    let at = |x: usize, y: usize| {
        let p = &rgba[((oy + y) * n + ox + x) * 4..][..4];
        let a = p[3] as f32 / 255.0;
        [p[0] as f32 * a, p[1] as f32 * a, p[2] as f32 * a, p[3] as f32]
    };
    let k = s as f32 / n as f32;
    let mut out = vec![0u8; n * n * 4];
    for y in 0..n {
        let fy = ((y as f32 + 0.5) * k - 0.5).clamp(0.0, (s - 1) as f32);
        let (iy, ty) = (fy as usize, fy.fract());
        for x in 0..n {
            let fx = ((x as f32 + 0.5) * k - 0.5).clamp(0.0, (s - 1) as f32);
            let (ix, tx) = (fx as usize, fx.fract());
            let (jx, jy) = ((ix + 1).min(s - 1), (iy + 1).min(s - 1));
            let (a, b, c, d) = (at(ix, iy), at(jx, iy), at(ix, jy), at(jx, jy));
            let v: [f32; 4] = std::array::from_fn(|i| (a[i] * (1.0 - tx) + b[i] * tx) * (1.0 - ty) + (c[i] * (1.0 - tx) + d[i] * tx) * ty);
            if v[3] >= 0.5 {
                let m = 255.0 / v[3];
                out[(y * n + x) * 4..][..4].copy_from_slice(&[(v[0] * m).round().min(255.0) as u8, (v[1] * m).round().min(255.0) as u8, (v[2] * m).round().min(255.0) as u8, v[3].round() as u8]);
            }
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    #[test]
    fn fill_square_scales_up_a_padded_small_icon_and_leaves_a_full_one() {
        let n = 256;
        let mut px = vec![0u8; n * n * 4];
        // a 48 px opaque red square in the middle, as IShellItemImageFactory pads one
        for y in 104..152 {
            for x in 104..152 {
                px[(y * n + x) * 4..][..4].copy_from_slice(&[255, 0, 0, 255]);
            }
        }
        let out = super::fill_square(&px, n).unwrap();
        assert_eq!(&out[..4], &[255, 0, 0, 255]); // the corner is the icon's now
        assert_eq!(&out[(n * n - 1) * 4..], &[255, 0, 0, 255]);
        // in the top-left corner, as the jumbo image list puts one
        let mut px = vec![0u8; n * n * 4];
        px[(5 * n + 5) * 4..][..4].copy_from_slice(&[0, 0, 255, 255]);
        assert!(super::fill_square(&px, n).is_some());
        // an icon that already fills its square, or an empty one, is left alone
        assert!(super::fill_square(&vec![255u8; n * n * 4], n).is_none());
        assert!(super::fill_square(&vec![0u8; n * n * 4], n).is_none());
    }
}
