use base64::prelude::*;
use image::codecs::jpeg::JpegEncoder;
use image::{ImageBuffer, Rgb};
use windows_sys::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC, GetDIBits,
    GetDeviceCaps, ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DESKTOPHORZRES,
    DESKTOPVERTRES, DIB_RGB_COLORS, SRCCOPY,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetDesktopWindow, GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN, SM_CXVIRTUALSCREEN,
    SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};

/// Raw top-down BGRA bitmap captured straight from GDI with zero JPEG/base64 overhead.
#[derive(Debug, Clone)]
pub struct RawScreenCapture {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

pub fn capture_screen_base64() -> Result<String, String> {
    capture_region_base64(None)
}

/// Captures the active target game/app window as raw BGRA pixels, falling back to full desktop.
pub fn capture_target_window_or_screen_raw(
    assistant_hwnd: Option<isize>,
) -> Result<RawScreenCapture, String> {
    let target =
        crate::modules::window_detector::detect_target_window(assistant_hwnd.map(|h| h as _));
    if let Some(ref win) = target {
        if let Some(bounds) = crate::modules::window_detector::get_window_bounds(win.hwnd as _) {
            let res = capture_raw_bgra(Some(bounds));
            if res.is_ok() {
                return res;
            }
        }
    }
    capture_raw_bgra(None)
}

/// Tangkap layar spesifik window target (game/aplikasi), atau fallback ke desktop
pub fn capture_target_window_or_screen_base64(
    assistant_hwnd: Option<isize>,
) -> (
    Result<String, String>,
    Option<crate::modules::window_detector::CurrentWindowInfo>,
) {
    let target =
        crate::modules::window_detector::detect_target_window(assistant_hwnd.map(|h| h as _));
    if let Some(ref win) = target {
        if let Some(bounds) = crate::modules::window_detector::get_window_bounds(win.hwnd as _) {
            let res = capture_region_base64(Some(bounds));
            if res.is_ok() {
                return (res, target);
            }
        }
    }
    (capture_screen_base64(), target)
}

/// Captures a screen region directly into a top-down 32-bit BGRA buffer.
pub fn capture_raw_bgra(target_region: Option<(i32, i32, i32, i32)>) -> Result<RawScreenCapture, String> {
    unsafe {
        let hwnd = GetDesktopWindow();
        let hdc_screen = GetDC(hwnd);
        if hdc_screen.is_null() {
            return Err("Failed to get desktop DC".to_string());
        }

        // Query physical desktop resolution (DPI-independent)
        let desk_w = GetDeviceCaps(hdc_screen, DESKTOPHORZRES as i32);
        let desk_h = GetDeviceCaps(hdc_screen, DESKTOPVERTRES as i32);

        let (x, y, mut width, mut height) = if let Some((rx, ry, rw, rh)) = target_region {
            (rx, ry, rw, rh)
        } else if desk_w > 0 && desk_h > 0 {
            (0, 0, desk_w, desk_h)
        } else {
            let mut vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
            let mut vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
            let mut vw = GetSystemMetrics(SM_CXVIRTUALSCREEN);
            let mut vh = GetSystemMetrics(SM_CYVIRTUALSCREEN);

            if vw <= 0 || vh <= 0 {
                vx = 0;
                vy = 0;
                vw = GetSystemMetrics(SM_CXSCREEN);
                vh = GetSystemMetrics(SM_CYSCREEN);
            }
            (vx, vy, vw, vh)
        };

        if width < 10 {
            width = 10;
        }
        if height < 10 {
            height = 10;
        }

        let hdc_mem = CreateCompatibleDC(hdc_screen);
        if hdc_mem.is_null() {
            ReleaseDC(hwnd, hdc_screen);
            return Err("Failed to create compatible DC".to_string());
        }

        let hbitmap = CreateCompatibleBitmap(hdc_screen, width, height);
        if hbitmap.is_null() {
            DeleteDC(hdc_mem);
            ReleaseDC(hwnd, hdc_screen);
            return Err("Failed to create compatible bitmap".to_string());
        }

        let old_bitmap = SelectObject(hdc_mem, hbitmap);

        // BitBlt from screen to memory DC
        let blt_res = BitBlt(hdc_mem, 0, 0, width, height, hdc_screen, x, y, SRCCOPY);
        if blt_res == 0 {
            SelectObject(hdc_mem, old_bitmap);
            DeleteObject(hbitmap);
            DeleteDC(hdc_mem);
            ReleaseDC(hwnd, hdc_screen);
            return Err("Failed to BitBlt screen bitmap".to_string());
        }

        let mut bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height, // negative for top-down DIB
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                biSizeImage: 0,
                biXPelsPerMeter: 0,
                biYPelsPerMeter: 0,
                biClrUsed: 0,
                biClrImportant: 0,
            },
            bmiColors: [windows_sys::Win32::Graphics::Gdi::RGBQUAD {
                rgbBlue: 0,
                rgbGreen: 0,
                rgbRed: 0,
                rgbReserved: 0,
            }; 1],
        };

        let mut bgra: Vec<u8> = vec![0u8; (width * height * 4) as usize];
        let lines = GetDIBits(
            hdc_mem,
            hbitmap,
            0,
            height as u32,
            bgra.as_mut_ptr() as *mut _,
            &mut bmi,
            DIB_RGB_COLORS,
        );

        // Cleanup GDI objects
        SelectObject(hdc_mem, old_bitmap);
        DeleteObject(hbitmap);
        DeleteDC(hdc_mem);
        ReleaseDC(hwnd, hdc_screen);

        if lines == 0 {
            return Err("Failed to extract DIBits from screen".to_string());
        }

        Ok(RawScreenCapture {
            width: width as u32,
            height: height as u32,
            bgra,
        })
    }
}

/// Converts a raw top-down BGRA screenshot directly into a JPEG byte buffer,
/// optionally downscaling proportionally when the longest edge exceeds `max_edge`.
pub fn encode_bgra_to_jpeg(
    raw: &RawScreenCapture,
    max_edge: u32,
    quality: u8,
) -> Result<Vec<u8>, String> {
    if raw.width == 0 || raw.height == 0 {
        return Err("Empty screenshot dimensions".to_string());
    }
    let expected = (raw.width as usize)
        .saturating_mul(raw.height as usize)
        .saturating_mul(4);
    if raw.bgra.len() < expected {
        return Err("Screenshot buffer shorter than dimensions".to_string());
    }

    let longest = raw.width.max(raw.height);
    let (out_w, out_h) = if max_edge > 0 && longest > max_edge {
        let scale = max_edge as f64 / longest as f64;
        (
            ((raw.width as f64 * scale).round() as u32).max(1),
            ((raw.height as f64 * scale).round() as u32).max(1),
        )
    } else {
        (raw.width, raw.height)
    };

    let mut rgb_buf: ImageBuffer<Rgb<u8>, Vec<u8>> = ImageBuffer::new(out_w, out_h);
    let src_w = raw.width as usize;
    let src_h = raw.height as usize;
    if out_w == raw.width && out_h == raw.height {
        for (i, pixel) in rgb_buf.pixels_mut().enumerate() {
            let off = i * 4;
            *pixel = Rgb([raw.bgra[off + 2], raw.bgra[off + 1], raw.bgra[off]]);
        }
    } else {
        // Fixed-point 2x2 bilinear interpolation keeps small game subtitles crisp.
        let max_sx = src_w.saturating_sub(1);
        let max_sy = src_h.saturating_sub(1);
        let scale_x = ((src_w as u64) << 16) / (out_w as u64);
        let scale_y = ((src_h as u64) << 16) / (out_h as u64);
        for dy in 0..out_h {
            let fy = ((dy as u64 * scale_y) + (scale_y >> 1)).saturating_sub(32768);
            let y0 = (fy >> 16) as usize;
            let wy = (fy & 0xFFFF) as u32;
            let y0 = y0.min(max_sy);
            let y1 = (y0 + 1).min(max_sy);
            let row0 = y0 * src_w;
            let row1 = y1 * src_w;
            let iwy = 65536 - wy;
            for dx in 0..out_w {
                let fx = ((dx as u64 * scale_x) + (scale_x >> 1)).saturating_sub(32768);
                let x0 = (fx >> 16) as usize;
                let wx = (fx & 0xFFFF) as u32;
                let x0 = x0.min(max_sx);
                let x1 = (x0 + 1).min(max_sx);
                let iwx = 65536 - wx;

                let p00 = (row0 + x0) * 4;
                let p10 = (row0 + x1) * 4;
                let p01 = (row1 + x0) * 4;
                let p11 = (row1 + x1) * 4;

                let w00 = ((iwx as u64) * (iwy as u64)) >> 16;
                let w10 = ((wx as u64) * (iwy as u64)) >> 16;
                let w01 = ((iwx as u64) * (wy as u64)) >> 16;
                let w11 = ((wx as u64) * (wy as u64)) >> 16;

                let r = (raw.bgra[p00 + 2] as u64 * w00
                    + raw.bgra[p10 + 2] as u64 * w10
                    + raw.bgra[p01 + 2] as u64 * w01
                    + raw.bgra[p11 + 2] as u64 * w11
                    + 32768)
                    >> 16;
                let g = (raw.bgra[p00 + 1] as u64 * w00
                    + raw.bgra[p10 + 1] as u64 * w10
                    + raw.bgra[p01 + 1] as u64 * w01
                    + raw.bgra[p11 + 1] as u64 * w11
                    + 32768)
                    >> 16;
                let b = (raw.bgra[p00] as u64 * w00
                    + raw.bgra[p10] as u64 * w10
                    + raw.bgra[p01] as u64 * w01
                    + raw.bgra[p11] as u64 * w11
                    + 32768)
                    >> 16;
                rgb_buf.put_pixel(dx, dy, Rgb([r.min(255) as u8, g.min(255) as u8, b.min(255) as u8]));
            }
        }
    }

    let mut jpeg_bytes = Vec::new();
    let mut encoder = JpegEncoder::new_with_quality(&mut jpeg_bytes, quality.clamp(45, 95));
    encoder
        .encode(
            rgb_buf.as_raw(),
            out_w,
            out_h,
            image::ExtendedColorType::Rgb8,
        )
        .map_err(|e| format!("Failed to encode JPEG: {e}"))?;
    Ok(jpeg_bytes)
}

pub fn capture_region_base64(target_region: Option<(i32, i32, i32, i32)>) -> Result<String, String> {
    let raw = capture_raw_bgra(target_region)?;
    let jpeg_bytes = encode_bgra_to_jpeg(&raw, 0, 82)?;

    // Save a copy to %TEMP%/mini_assistant_cache for caching and system access
    let temp_dir = std::env::temp_dir().join("mini_assistant_cache");
    if std::fs::create_dir_all(&temp_dir).is_ok() {
        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let temp_file = temp_dir.join(format!("screenshot_{timestamp}.jpg"));
        let _ = std::fs::write(&temp_file, &jpeg_bytes);

        // Auto-prune: Keep only the latest 12 screenshots (FIFO) to prevent disk clutter
        prune_old_screenshots(&temp_dir, 12);
    }

    let encoded = BASE64_STANDARD.encode(&jpeg_bytes);
    Ok(format!("data:image/jpeg;base64,{encoded}"))
}

fn prune_old_screenshots(dir: &std::path::Path, max_keep: usize) {
    if let Ok(entries) = std::fs::read_dir(dir) {
        let mut files: Vec<(std::time::SystemTime, std::path::PathBuf)> = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file() && path.extension().map(|e| e == "jpg").unwrap_or(false) {
                if let Ok(meta) = entry.metadata() {
                    if let Ok(modified) = meta.modified() {
                        files.push((modified, path));
                    }
                }
            }
        }
        // Sort descending by modification time (newest first)
        files.sort_by(|a, b| b.0.cmp(&a.0));
        // Prune older files exceeding threshold
        for (_, path) in files.iter().skip(max_keep) {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_bgra_to_jpeg_downscales_cleanly_to_valid_jpeg() {
        let width = 2000u32;
        let height = 1000u32;
        let mut bgra = vec![0u8; (width * height * 4) as usize];
        for px in bgra.chunks_exact_mut(4) {
            px[0] = 220; // B
            px[1] = 140; // G
            px[2] = 60; // R
            px[3] = 255; // A
        }
        let raw = RawScreenCapture {
            width,
            height,
            bgra,
        };
        let jpeg = encode_bgra_to_jpeg(&raw, 1000, 78).expect("encode jpeg");
        assert!(jpeg.starts_with(&[0xFF, 0xD8, 0xFF]));

        let decoded = image::load_from_memory(&jpeg).expect("decode jpeg");
        assert_eq!(decoded.width(), 1000);
        assert_eq!(decoded.height(), 500);
    }
}
