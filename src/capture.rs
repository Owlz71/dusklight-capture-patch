use std::ffi::c_void;
use std::path::Path;
use std::ptr::{null, null_mut};

use crate::win32::*;

#[derive(Debug, Clone)]
pub struct CaptureResult {
    pub width: i32,
    pub height: i32,
    pub method: &'static str,
    pub non_black_ratio: f32,
}

struct EnumState {
    target_pid: u32,
    best_hwnd: HWND,
    best_area: i64,
    best_owned_hwnd: HWND,
    best_owned_area: i64,
}

unsafe extern "system" fn enum_windows_proc(hwnd: HWND, lparam: isize) -> BOOL {
    let state = &mut *(lparam as *mut EnumState);
    let mut pid: u32 = 0;
    GetWindowThreadProcessId(hwnd, &mut pid);
    if pid != state.target_pid {
        return 1;
    }
    if IsWindowVisible(hwnd) == 0 {
        return 1;
    }
    let mut rect = RECT::default();
    if GetClientRect(hwnd, &mut rect) == 0 {
        return 1;
    }
    let w = rect.right - rect.left;
    let h = rect.bottom - rect.top;
    if w <= 100 || h <= 100 {
        return 1;
    }
    let area = (w as i64) * (h as i64);
    let owner = GetWindow(hwnd, GW_OWNER);
    if owner == 0 {
        if area > state.best_area {
            state.best_area = area;
            state.best_hwnd = hwnd;
        }
    } else if area > state.best_owned_area {
        state.best_owned_area = area;
        state.best_owned_hwnd = hwnd;
    }
    1
}

pub fn find_main_window_for_pid(pid: u32) -> Option<HWND> {
    let mut state = EnumState {
        target_pid: pid,
        best_hwnd: 0,
        best_area: 0,
        best_owned_hwnd: 0,
        best_owned_area: 0,
    };
    unsafe {
        EnumWindows(Some(enum_windows_proc), &mut state as *mut EnumState as isize);
    }
    if state.best_hwnd != 0 {
        Some(state.best_hwnd)
    } else if state.best_owned_hwnd != 0 {
        Some(state.best_owned_hwnd)
    } else {
        None
    }
}

/// Samples a grid across a 24-bit BGR DIB buffer and returns the ratio of non-black pixels.
unsafe fn sample_non_black_ratio(bits: *const u8, width: i32, height: i32) -> f32 {
    if bits.is_null() || width <= 0 || height <= 0 {
        return 0.0;
    }
    let stride = ((width * 3 + 3) & !3) as usize;
    let step_x = (width / 40).max(1) as usize;
    let step_y = (height / 40).max(1) as usize;
    let mut total = 0u32;
    let mut non_black = 0u32;
    let mut y = 0usize;
    while y < height as usize {
        let row = bits.add(y * stride);
        let mut x = 0usize;
        while x < width as usize {
            let b = *row.add(x * 3);
            let g = *row.add(x * 3 + 1);
            let r = *row.add(x * 3 + 2);
            if r > 2 || g > 2 || b > 2 {
                non_black += 1;
            }
            total += 1;
            x += step_x;
        }
        y += step_y;
    }
    if total == 0 {
        0.0
    } else {
        non_black as f32 / total as f32
    }
}

/// Captures strictly the client area of `hwnd` and saves it as PNG to `output_path`.
/// Tries `PrintWindow(PW_CLIENTONLY | PW_RENDERFULLCONTENT)` first (captures D3D12/DWM
/// client area without overlapping windows); if it fails or produces an all-black image,
/// falls back to screen `BitBlt` strictly clipped to the window's client rectangle.
pub fn capture_client_to_png(hwnd: HWND, output_path: &Path) -> Result<CaptureResult, String> {
    unsafe {
        if IsIconic(hwnd) != 0 {
            return Err("target window is minimized".to_string());
        }

        let mut client_rect = RECT::default();
        if GetClientRect(hwnd, &mut client_rect) == 0 {
            return Err("GetClientRect failed".to_string());
        }
        let width = client_rect.right - client_rect.left;
        let height = client_rect.bottom - client_rect.top;
        if width <= 0 || height <= 0 {
            return Err(format!("invalid client size {}x{}", width, height));
        }

        let screen_dc = GetDC(0);
        if screen_dc == 0 {
            return Err("GetDC(NULL) failed".to_string());
        }
        let mem_dc = CreateCompatibleDC(screen_dc);
        if mem_dc == 0 {
            ReleaseDC(0, screen_dc);
            return Err("CreateCompatibleDC failed".to_string());
        }

        let mut bmi = BITMAPINFO::default();
        bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        bmi.bmiHeader.biWidth = width;
        bmi.bmiHeader.biHeight = -height; // top-down DIB
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 24;
        bmi.bmiHeader.biCompression = BI_RGB;

        let mut bits_ptr: *mut c_void = null_mut();
        let hbitmap = CreateDIBSection(
            mem_dc,
            &bmi,
            DIB_RGB_COLORS,
            &mut bits_ptr,
            0,
            0,
        );
        if hbitmap == 0 || bits_ptr.is_null() {
            DeleteDC(mem_dc);
            ReleaseDC(0, screen_dc);
            return Err("CreateDIBSection failed".to_string());
        }

        let old_obj = SelectObject(mem_dc, hbitmap);

        // Method 1: PrintWindow with PW_CLIENTONLY | PW_RENDERFULLCONTENT
        let mut method = "PrintWindow(PW_CLIENTONLY|PW_RENDERFULLCONTENT)";
        let pw_ok = PrintWindow(hwnd, mem_dc, PW_CLIENTONLY | PW_RENDERFULLCONTENT) != 0;
        let mut ratio = if pw_ok {
            sample_non_black_ratio(bits_ptr as *const u8, width, height)
        } else {
            0.0
        };

        // Method 2: Fallback to exact client-rect BitBlt if PrintWindow failed or returned black
        if !pw_ok || ratio < 0.001 {
            let mut origin = POINT { x: 0, y: 0 };
            if ClientToScreen(hwnd, &mut origin) != 0 {
                let blt_ok = BitBlt(
                    mem_dc,
                    0,
                    0,
                    width,
                    height,
                    screen_dc,
                    origin.x,
                    origin.y,
                    SRCCOPY,
                ) != 0;
                if blt_ok {
                    let blt_ratio = sample_non_black_ratio(bits_ptr as *const u8, width, height);
                    if !pw_ok || blt_ratio > ratio {
                        method = "BitBlt(ClientRect)";
                        ratio = blt_ratio;
                    }
                }
            }
        }

        SelectObject(mem_dc, old_obj);
        DeleteDC(mem_dc);
        ReleaseDC(0, screen_dc);

        let save_res = save_hbitmap_to_png(hbitmap, output_path);
        DeleteObject(hbitmap);

        save_res?;
        Ok(CaptureResult {
            width,
            height,
            method,
            non_black_ratio: ratio,
        })
    }
}

unsafe fn save_hbitmap_to_png(hbitmap: HBITMAP, output_path: &Path) -> Result<(), String> {
    let dll_name = to_wide_null("gdiplus.dll");
    let hgdip = LoadLibraryW(dll_name.as_ptr());
    if hgdip == 0 {
        return Err(format!("LoadLibraryW(gdiplus.dll) failed: {}", GetLastError()));
    }

    let load_sym = |name: &[u8]| -> Result<*const c_void, String> {
        let p = GetProcAddress(hgdip, name.as_ptr());
        if p.is_null() {
            Err(format!(
                "GetProcAddress({}) failed",
                String::from_utf8_lossy(&name[..name.len() - 1])
            ))
        } else {
            Ok(p)
        }
    };

    let res = (|| -> Result<(), String> {
        let startup: GdiplusStartupFn = std::mem::transmute(load_sym(b"GdiplusStartup\0")?);
        let shutdown: GdiplusShutdownFn = std::mem::transmute(load_sym(b"GdiplusShutdown\0")?);
        let create_bmp: GdipCreateBitmapFromHBITMAPFn =
            std::mem::transmute(load_sym(b"GdipCreateBitmapFromHBITMAP\0")?);
        let save_file: GdipSaveImageToFileFn =
            std::mem::transmute(load_sym(b"GdipSaveImageToFile\0")?);
        let dispose: GdipDisposeImageFn = std::mem::transmute(load_sym(b"GdipDisposeImage\0")?);

        let mut token: usize = 0;
        let input = GdiplusStartupInput {
            gdiplus_version: 1,
            debug_event_callback: 0,
            suppress_background_thread: 0,
            suppress_external_codecs: 0,
        };
        let st = startup(&mut token, &input, null_mut());
        if st != 0 {
            return Err(format!("GdiplusStartup failed with status {}", st));
        }

        let mut gdip_bitmap: *mut c_void = null_mut();
        let inner_res = (|| -> Result<(), String> {
            let st_bmp = create_bmp(hbitmap, 0, &mut gdip_bitmap);
            if st_bmp != 0 || gdip_bitmap.is_null() {
                return Err(format!("GdipCreateBitmapFromHBITMAP failed: {}", st_bmp));
            }
            let path_str = output_path.to_string_lossy();
            let wide_path = to_wide_null(&path_str);
            let st_save = save_file(
                gdip_bitmap,
                wide_path.as_ptr(),
                &CLSID_PNG_ENCODER,
                null(),
            );
            if st_save != 0 {
                return Err(format!("GdipSaveImageToFile failed: {}", st_save));
            }
            Ok(())
        })();

        if !gdip_bitmap.is_null() {
            dispose(gdip_bitmap);
        }
        shutdown(token);
        inner_res
    })();

    FreeLibrary(hgdip);
    res
}
