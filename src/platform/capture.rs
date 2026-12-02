//! One GDI screen capture of the rectangle behind the flyout.
use std::ffi::c_void;
use std::ptr::null_mut;

use windows::Win32::{
    Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CAPTUREBLT, CreateCompatibleDC,
        CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, ReleaseDC, SRCCOPY,
        SelectObject,
    },
    UI::WindowsAndMessaging::{
        GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
        SM_YVIRTUALSCREEN,
    },
};

use crate::ui::glass::{Pixel, fill_outside_from_edges};

/// Capture `(left, top, width, height)` in physical screen coordinates.
///
/// Parts outside the virtual screen are clamped, captured from the nearest
/// valid screen pixel, and then replicated across the missing border.
pub(super) fn capture(
    left: i32,
    top: i32,
    width: usize,
    height: usize,
) -> Result<Vec<Pixel>, String> {
    if width == 0 || height == 0 {
        return Err("empty capture rectangle".into());
    }
    let right = left.saturating_add(width as i32);
    let bottom = top.saturating_add(height as i32);
    // SAFETY: These read-only metric calls need no pointers and run on the UI thread.
    let (screen_left, screen_top, screen_width, screen_height) = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    };
    let screen_right = screen_left.saturating_add(screen_width);
    let screen_bottom = screen_top.saturating_add(screen_height);
    let capture_left = left.max(screen_left);
    let capture_top = top.max(screen_top);
    let capture_right = right.min(screen_right);
    let capture_bottom = bottom.min(screen_bottom);
    if capture_left >= capture_right || capture_top >= capture_bottom {
        return Err("capture rectangle is outside the virtual screen".into());
    }

    let mut pixels = vec![Pixel::default(); width * height];
    // SAFETY: Every GDI object created here is released before returning. The
    // DIB is 32-bit top-down BGRA and the bit copy is bounded by its allocation.
    // `bits` is only read while the selected DIB still owns it.
    unsafe {
        let screen = GetDC(None);
        if screen.is_invalid() {
            return Err("cannot open the screen device context".into());
        }
        let memory = CreateCompatibleDC(Some(screen));
        if memory.is_invalid() {
            let _ = ReleaseDC(None, screen);
            return Err("cannot create a capture device context".into());
        }
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                biHeight: -(height as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut c_void = null_mut();
        let bitmap = match CreateDIBSection(Some(screen), &info, DIB_RGB_COLORS, &mut bits, None, 0)
        {
            Ok(bitmap) => bitmap,
            Err(error) => {
                let _ = DeleteDC(memory);
                let _ = ReleaseDC(None, screen);
                return Err(format!("cannot create a capture bitmap: {error}"));
            }
        };
        let old = SelectObject(memory, bitmap.into());
        let blit = BitBlt(
            memory,
            capture_left - left,
            capture_top - top,
            capture_right - capture_left,
            capture_bottom - capture_top,
            Some(screen),
            capture_left,
            capture_top,
            SRCCOPY | CAPTUREBLT,
        );
        if blit.is_ok() && !bits.is_null() {
            let source = std::slice::from_raw_parts(bits.cast::<Pixel>(), pixels.len());
            pixels.copy_from_slice(source);
        }
        let _ = SelectObject(memory, old);
        let _ = DeleteObject(bitmap.into());
        let _ = DeleteDC(memory);
        let _ = ReleaseDC(None, screen);
        if let Err(error) = blit {
            return Err(format!("screen capture failed: {error}"));
        }
    }

    if pixels.iter().all(|pixel| pixel.is_black()) {
        return Err("screen capture was completely black".into());
    }
    fill_outside_from_edges(
        &mut pixels,
        width,
        height,
        (
            (capture_left - left) as usize,
            (capture_top - top) as usize,
            (capture_right - left) as usize,
            (capture_bottom - top) as usize,
        ),
    );
    Ok(pixels)
}
