// GlideDesk — Copyright (C) 2026 GlideDesk Contributors. GPL-3.0, see LICENSE.
// Real Native Screen Frame Streaming Engine via OS Graphics Subsystem

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::mpsc;
use parking_lot::Mutex;

#[cfg(target_os = "macos")]
mod macos_capture {
    use std::ffi::c_void;

    pub type CGDirectDisplayID = u32;
    pub type CGImageRef = *mut c_void;
    pub type CGDataProviderRef = *mut c_void;
    pub type CFDataRef = *const c_void;

    #[link(name = "CoreGraphics", kind = "framework")]
    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        pub fn CGMainDisplayID() -> CGDirectDisplayID;
        pub fn CGDisplayCreateImage(display: CGDirectDisplayID) -> CGImageRef;
        pub fn CGImageGetWidth(image: CGImageRef) -> usize;
        pub fn CGImageGetHeight(image: CGImageRef) -> usize;
        pub fn CGImageGetBytesPerRow(image: CGImageRef) -> usize;
        pub fn CGImageGetDataProvider(image: CGImageRef) -> CGDataProviderRef;
        pub fn CGDataProviderCopyData(provider: CGDataProviderRef) -> CFDataRef;
        pub fn CGImageRelease(image: CGImageRef);
        pub fn CFDataGetBytePtr(data: CFDataRef) -> *const u8;
        pub fn CFDataGetLength(data: CFDataRef) -> isize;
        pub fn CFRelease(cf: *const c_void);
    }

    pub fn capture_primary_display() -> Result<(u32, u32, Vec<u8>), String> {
        unsafe {
            let display_id = CGMainDisplayID();
            let image_ref = CGDisplayCreateImage(display_id);
            if image_ref.is_null() {
                return Err("CGDisplayCreateImage returned NULL (screen capture permission missing or display disconnected)".to_string());
            }

            let width = CGImageGetWidth(image_ref);
            let height = CGImageGetHeight(image_ref);
            let bytes_per_row = CGImageGetBytesPerRow(image_ref);

            let provider = CGImageGetDataProvider(image_ref);
            if provider.is_null() {
                CGImageRelease(image_ref);
                return Err("Failed to get CGDataProvider from CGImage".to_string());
            }

            let data_ref = CGDataProviderCopyData(provider);
            if data_ref.is_null() {
                CGImageRelease(image_ref);
                return Err("Failed to copy CGDataProvider data".to_string());
            }

            let len = CFDataGetLength(data_ref) as usize;
            let ptr = CFDataGetBytePtr(data_ref);

            let mut rgba = vec![0u8; width * height * 4];
            if !ptr.is_null() && len >= height * bytes_per_row {
                let slice = std::slice::from_raw_parts(ptr, len);
                for y in 0..height {
                    let row_start = y * bytes_per_row;
                    let dst_row = y * width * 4;
                    let src_row = &slice[row_start..row_start + width * 4];
                    let dst_row_slice = &mut rgba[dst_row..dst_row + width * 4];
                    for (src_px, dst_px) in src_row.chunks_exact(4).zip(dst_row_slice.chunks_exact_mut(4)) {
                        dst_px[0] = src_px[2]; // R
                        dst_px[1] = src_px[1]; // G
                        dst_px[2] = src_px[0]; // B
                        dst_px[3] = src_px[3]; // A
                    }
                }
            }

            CFRelease(data_ref);
            CGImageRelease(image_ref);

            if rgba.is_empty() {
                return Err("Captured empty pixel buffer from primary display".to_string());
            }

            Ok((width as u32, height as u32, rgba))
        }
    }
}

#[cfg(target_os = "windows")]
mod windows_capture {
    use windows::Win32::Graphics::Gdi::{
        BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC,
        GetDIBits, ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
        SRCCOPY,
    };
    use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};

    pub fn capture_primary_display() -> Result<(u32, u32, Vec<u8>), String> {
        unsafe {
            let width = GetSystemMetrics(SM_CXSCREEN);
            let height = GetSystemMetrics(SM_CYSCREEN);
            if width <= 0 || height <= 0 {
                return Err("Failed to get Windows display dimensions".to_string());
            }

            let hdc_screen = GetDC(None);
            if hdc_screen.is_invalid() {
                return Err("GetDC failed".to_string());
            }

            let hdc_mem = CreateCompatibleDC(hdc_screen);
            let hbm = CreateCompatibleBitmap(hdc_screen, width, height);
            let old_obj = SelectObject(hdc_mem, hbm);

            let ok = BitBlt(hdc_mem, 0, 0, width, height, hdc_screen, 0, 0, SRCCOPY);
            if ok.is_err() {
                SelectObject(hdc_mem, old_obj);
                let _ = DeleteObject(hbm);
                let _ = DeleteDC(hdc_mem);
                ReleaseDC(None, hdc_screen);
                return Err("BitBlt failed".to_string());
            }

            let mut bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width,
                    biHeight: -height, // top-down
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };

            let mut bgra = vec![0u8; (width * height * 4) as usize];
            GetDIBits(
                hdc_mem,
                hbm,
                0,
                height as u32,
                Some(bgra.as_mut_ptr() as *mut _),
                &mut bmi,
                DIB_RGB_COLORS,
            );

            SelectObject(hdc_mem, old_obj);
            let _ = DeleteObject(hbm);
            let _ = DeleteDC(hdc_mem);
            ReleaseDC(None, hdc_screen);

            // Convert BGRA to RGBA in place
            for chunk in bgra.chunks_exact_mut(4) {
                chunk.swap(0, 2);
            }

            Ok((width as u32, height as u32, bgra))
        }
    }
}

#[cfg(any(test, target_os = "linux"))]
pub fn convert_x11_image_to_rgba(
    width: u32,
    height: u32,
    depth: u8,
    data: &[u8],
) -> Result<Vec<u8>, String> {
    let expected_len = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| "Screen dimensions overflow buffer calculation".to_string())?;

    if data.len() < expected_len {
        return Err(format!(
            "X11 ZPixmap data length {} is smaller than expected {} for {}x{} (depth {})",
            data.len(),
            expected_len,
            width,
            height,
            depth
        ));
    }

    let mut rgba = vec![0u8; expected_len];
    for (src_chunk, dst_chunk) in data[..expected_len].chunks_exact(4).zip(rgba.chunks_exact_mut(4)) {
        dst_chunk[0] = src_chunk[2];
        dst_chunk[1] = src_chunk[1];
        dst_chunk[2] = src_chunk[0];
        dst_chunk[3] = if depth == 32 && src_chunk[3] > 0 { src_chunk[3] } else { 255 };
    }

    Ok(rgba)
}

#[cfg(target_os = "linux")]
mod linux_capture {
    use super::convert_x11_image_to_rgba;
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto;

    /// Captures the primary X11 root window display using x11rb `get_image`.
    /// Note: Wayland compositors restrict global root window capture without PipeWire or portal permissions.
    /// Under X11 or XWayland, full desktop frame readback is supported.
    pub fn capture_primary_display() -> Result<(u32, u32, Vec<u8>), String> {
        let display = std::env::var("DISPLAY").ok();
        if display.as_deref().map_or(true, |d| d.trim().is_empty()) {
            return Err("Screen capture unavailable on Linux: headless session (DISPLAY not set)".to_string());
        }

        if let Ok(session) = std::env::var("XDG_SESSION_TYPE") {
            if session.eq_ignore_ascii_case("wayland") {
                log::warn!("[ScreenCapture] Wayland session detected; root-window capture may be blocked by compositor without PipeWire portal");
            }
        }

        let (conn, screen_num) = x11rb::connect(display.as_deref())
            .map_err(|e| format!("Screen capture failed to open X display: {}", e))?;

        let setup = conn.setup();
        let screen = setup.roots.get(screen_num)
            .ok_or_else(|| format!("Invalid X screen index {}", screen_num))?;

        let root = screen.root;
        let width = screen.width_in_pixels;
        let height = screen.height_in_pixels;

        if width == 0 || height == 0 {
            return Err("Captured X screen has 0 width or height".to_string());
        }

        let reply = xproto::get_image(
            &conn,
            xproto::ImageFormat::Z_PIXMAP,
            root,
            0,
            0,
            width,
            height,
            !0,
        )
        .map_err(|e| format!("X11 get_image request failed: {}", e))?
        .reply()
        .map_err(|e| format!("X11 get_image reply failed: {}", e))?;

        let rgba = convert_x11_image_to_rgba(width as u32, height as u32, reply.depth, &reply.data)?;
        Ok((width as u32, height as u32, rgba))
    }
}

pub fn capture_display() -> Result<(u32, u32, Vec<u8>), String> {
    if !crate::console_lock::capture_allowed() {
        return Err("Screen capture is not allowed while the console is locked".to_string());
    }
    #[cfg(target_os = "macos")]
    {
        macos_capture::capture_primary_display()
    }
    #[cfg(target_os = "windows")]
    {
        windows_capture::capture_primary_display()
    }
    #[cfg(target_os = "linux")]
    {
        linux_capture::capture_primary_display()
    }
}

pub struct ScreenEngine {
    is_capturing: Arc<AtomicBool>,
    frame_tx: Arc<Mutex<Option<mpsc::Sender<Vec<u8>>>>>,
    /// The Picture settings the Share screen page offers: how large a frame is and
    /// how much detail it keeps. The capture thread reads this for every frame.
    settings: Arc<Mutex<CaptureSettings>>,
}

/// How much of the screen to send, and how hard to compress it.
#[derive(Debug, Clone)]
pub struct CaptureSettings {
    pub max_width: u32,
    pub max_height: u32,
    pub quality: u8,
}

impl Default for CaptureSettings {
    fn default() -> Self {
        // 1080p and a middle quality: small enough to send every frame, sharp enough
        // to read text on the other computer.
        Self { max_width: 1600, max_height: 900, quality: 65 }
    }
}

impl CaptureSettings {
    /// Turn the page's Resolution and Quality choices into a frame size and a
    /// JPEG quality. 0 means "Full size": keep every pixel the screen has.
    pub fn from_choices(max_height: u32, mbps: u32) -> Self {
        let (w, h) = match max_height {
            0 => (u32::MAX, u32::MAX),
            720 => (1280, 720),
            1080 => (1920, 1080),
            1440 => (2560, 1440),
            2160 => (3840, 2160),
            _ => (1920, 1080),
        };
        let quality = match mbps {
            0..=10 => 50,
            11..=20 => 65,
            21..=30 => 80,
            _ => 90,
        };
        Self { max_width: w, max_height: h, quality }
    }
}

impl ScreenEngine {
    pub fn new() -> (Self, mpsc::Receiver<Vec<u8>>) {
        let (tx, rx) = mpsc::channel(30);
        (
            Self {
                is_capturing: Arc::new(AtomicBool::new(false)),
                frame_tx: Arc::new(Mutex::new(Some(tx))),
                settings: Arc::new(Mutex::new(CaptureSettings::default())),
            },
            rx,
        )
    }

    /// Change the frame size and quality for the next frames.
    pub fn set_settings(&self, settings: CaptureSettings) {
        *self.settings.lock() = settings;
    }

    pub fn start_streaming(&self, fps: u32) -> Result<(), String> {
        if self.is_capturing.load(Ordering::SeqCst) {
            return Ok(());
        }

        log::info!("Starting native desktop screen capture engine at {} FPS", fps);
        self.is_capturing.store(true, Ordering::SeqCst);
        let capturing = self.is_capturing.clone();
        let tx = self.frame_tx.lock().clone();
        let settings = self.settings.clone();

        std::thread::spawn(move || {
            let interval = std::time::Duration::from_millis(1000 / (fps.max(1) as u64));
            let mut logged_error = false;
            let mut consecutive_failures = 0usize;
            const MAX_CONSECUTIVE_FAILURES: usize = 5;

            while capturing.load(Ordering::SeqCst) {
                let start_time = std::time::Instant::now();
                if let Some(ref sender) = tx {
                    match capture_display() {
                        Ok((width, height, rgba_data)) => {
                            consecutive_failures = 0;
                            logged_error = false;
                            if let Some(rgba) = image::RgbaImage::from_raw(width, height, rgba_data) {
                                // Shrink big screens to the size chosen on the page and
                                // send JPEG: a frame has to fit in one message many
                                // times a second, and a PNG of a whole desktop does not.
                                let cfg = settings.lock().clone();
                                let dyn_img = if width > cfg.max_width || height > cfg.max_height {
                                    image::DynamicImage::ImageRgba8(rgba)
                                        .thumbnail(cfg.max_width, cfg.max_height)
                                } else {
                                    image::DynamicImage::ImageRgba8(rgba)
                                };
                                let mut frame_data = Vec::new();
                                let mut cursor = std::io::Cursor::new(&mut frame_data);
                                let mut encoder =
                                    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut cursor, cfg.quality);
                                if encoder.encode_image(&dyn_img).is_ok() {
                                    let _ = sender.try_send(frame_data);
                                }
                            }
                        }
                        Err(e) => {
                            consecutive_failures += 1;
                            if !logged_error {
                                log::warn!("[ScreenCapture] Native display capture error: {}", e);
                                logged_error = true;
                            }
                            if consecutive_failures >= MAX_CONSECUTIVE_FAILURES {
                                log::error!(
                                    "[ScreenCapture] Display capture stopped cleanly after {} consecutive errors: {}",
                                    consecutive_failures,
                                    e
                                );
                                capturing.store(false, Ordering::SeqCst);
                                break;
                            }
                        }
                    }
                }
                let elapsed = start_time.elapsed();
                if interval > elapsed {
                    std::thread::sleep(interval - elapsed);
                }
            }
            log::info!("Screen streaming capture thread exited");
        });

        Ok(())
    }

    pub fn stop_streaming(&self) {
        self.is_capturing.store(false, Ordering::SeqCst);
        log::info!("Stopped native screen capture engine");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_x11_image_conversion_to_rgba() {
        // 2x1 pixel test:
        // Pixel 0: B=10, G=20, R=30, pad=0
        // Pixel 1: B=255, G=128, R=64, pad=100
        let bgr_data = vec![10, 20, 30, 0, 255, 128, 64, 100];
        let rgba_24 = convert_x11_image_to_rgba(2, 1, 24, &bgr_data).expect("valid conversion");
        assert_eq!(rgba_24, vec![30, 20, 10, 255, 64, 128, 255, 255]);

        let rgba_32 = convert_x11_image_to_rgba(2, 1, 32, &bgr_data).expect("valid conversion");
        assert_eq!(rgba_32, vec![30, 20, 10, 255, 64, 128, 255, 100]);

        // Error path: insufficient buffer length
        let short_data = vec![10, 20, 30];
        let err = convert_x11_image_to_rgba(2, 1, 24, &short_data);
        assert!(err.is_err());
    }

    #[test]
    fn picture_choices_set_frame_size_and_quality() {
        // The Resolution picker is named by the height it keeps, so each choice has
        // to give a frame of that height, in 16:9, and a sharper frame for a higher
        // Quality (Mbps) choice.
        let p1080 = CaptureSettings::from_choices(1080, 20);
        assert_eq!((p1080.max_width, p1080.max_height), (1920, 1080));
        let p1440 = CaptureSettings::from_choices(1440, 20);
        assert_eq!((p1440.max_width, p1440.max_height), (2560, 1440));
        // "Full size" keeps the screen as it is.
        let full = CaptureSettings::from_choices(0, 20);
        assert!(full.max_width >= 3840 && full.max_height >= 2160);
        let low = CaptureSettings::from_choices(1080, 10).quality;
        let mid = CaptureSettings::from_choices(1080, 20).quality;
        let high = CaptureSettings::from_choices(1080, 100).quality;
        assert!(low < mid && mid < high, "quality must rise with the Mbps choice");
        // An unknown height falls back to the default frame size rather than 0.
        let unknown = CaptureSettings::from_choices(1234, 20);
        assert!(unknown.max_width > 0 && unknown.max_height > 0);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn test_linux_capture_handles_headless_gracefully() {
        if std::env::var("DISPLAY").map_or(true, |d| d.trim().is_empty()) {
            let res = linux_capture::capture_primary_display();
            assert!(res.is_err());
            assert!(res.unwrap_err().contains("headless session"));
        }
    }
}
