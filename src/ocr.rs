//! Local OCR of the visible line nearest to the capture point.

use std::ffi::c_void;
use std::mem::size_of;

use windows::core::Result;
use windows::Graphics::Imaging::{BitmapAlphaMode, BitmapPixelFormat, SoftwareBitmap};
use windows::Media::Ocr::{OcrEngine, OcrResult};
use windows::Storage::Streams::DataWriter;
use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GdiFlush, GetDC,
    GetMonitorInfoW, MonitorFromPoint, ReleaseDC, SelectObject, StretchBlt, BITMAPINFO,
    BITMAPINFOHEADER, BI_RGB, CAPTUREBLT, DIB_RGB_COLORS, HDC, MONITORINFO,
    MONITOR_DEFAULTTONULL, SRCCOPY,
};
use windows::Win32::System::WinRT::{RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED};

use crate::capture::{finish_with, Capture};
use crate::config::RetrievalMethod;
use crate::win32;

const SCALE: i32 = 2;
const HALF_WIDTH: i32 = 480;
const HALF_HEIGHT: i32 = 100;

pub(crate) fn capture(point: POINT, target: HWND) -> Option<Capture> {
    let bounds = crop_at(point, target)?;
    let (text, rect) = unsafe {
        RoInitialize(RO_INIT_MULTITHREADED).ok()?;
        let result = screen_bitmap(bounds)
            .and_then(|bitmap| recognize(&bitmap).ok())
            .and_then(|ocr| nearest_line(&ocr, bounds, point));
        RoUninitialize();
        result
    }?;
    finish_with(vec![text], rect, target, RetrievalMethod::Ocr, false)
}

fn crop_at(point: POINT, target: HWND) -> Option<RECT> {
    let mut monitor = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    unsafe {
        let handle = MonitorFromPoint(point, MONITOR_DEFAULTTONULL);
        if !GetMonitorInfoW(handle, &mut monitor).as_bool() {
            return None;
        }
    }
    let window = win32::get_window_rect(target);
    let bounds = RECT {
        left: window.left.max(monitor.rcMonitor.left).max(point.x - HALF_WIDTH),
        top: window.top.max(monitor.rcMonitor.top).max(point.y - HALF_HEIGHT),
        right: window.right.min(monitor.rcMonitor.right).min(point.x + HALF_WIDTH),
        bottom: window.bottom.min(monitor.rcMonitor.bottom).min(point.y + HALF_HEIGHT),
    };
    (!win32::rect_is_empty(&bounds)).then_some(bounds)
}

unsafe fn screen_bitmap(bounds: RECT) -> Option<SoftwareBitmap> {
    let width = win32::rect_width(&bounds);
    let height = win32::rect_height(&bounds);
    let screen = GetDC(None);
    if screen.0.is_null() {
        return None;
    }
    let bitmap = with_bitmap(screen, width * SCALE, height * SCALE, |memory| {
        StretchBlt(
            memory, 0, 0, width * SCALE, height * SCALE,
            screen, bounds.left, bounds.top, width, height, SRCCOPY | CAPTUREBLT,
        ).as_bool()
    });
    let _ = ReleaseDC(None, screen);
    bitmap
}

unsafe fn with_bitmap(
    source: HDC,
    width: i32,
    height: i32,
    paint: impl FnOnce(HDC) -> bool,
) -> Option<SoftwareBitmap> {
    let memory = CreateCompatibleDC(source);
    if memory.0.is_null() {
        return None;
    }
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits: *mut c_void = std::ptr::null_mut();
    let result = CreateDIBSection(source, &info, DIB_RGB_COLORS, &mut bits, None, 0)
        .ok()
        .and_then(|dib| {
            let previous = SelectObject(memory, dib);
            let bitmap = if !previous.0.is_null() && !bits.is_null() && paint(memory) {
                let _ = GdiFlush();
                let pixels = std::slice::from_raw_parts(bits.cast(), (width * height * 4) as usize);
                software_bitmap(pixels, width, height).ok()
            } else {
                None
            };
            if !previous.0.is_null() {
                SelectObject(memory, previous);
            }
            let _ = DeleteObject(dib);
            bitmap
        });
    let _ = DeleteDC(memory);
    result
}

fn software_bitmap(pixels: &[u8], width: i32, height: i32) -> Result<SoftwareBitmap> {
    let writer = DataWriter::new()?;
    writer.WriteBytes(pixels)?;
    SoftwareBitmap::CreateCopyWithAlphaFromBuffer(
        &writer.DetachBuffer()?,
        BitmapPixelFormat::Bgra8,
        width,
        height,
        BitmapAlphaMode::Ignore,
    )
}

fn recognize(bitmap: &SoftwareBitmap) -> Result<OcrResult> {
    let engine = OcrEngine::TryCreateFromUserProfileLanguages().or_else(|_| {
        let language = OcrEngine::AvailableRecognizerLanguages()?.GetAt(0)?;
        OcrEngine::TryCreateFromLanguage(&language)
    })?;
    engine.RecognizeAsync(bitmap)?.get()
}

fn nearest_line(result: &OcrResult, bounds: RECT, point: POINT) -> Option<(String, RECT)> {
    result.Lines().ok()?.into_iter().filter_map(|line| {
        let text = line.Text().ok()?.to_string();
        let mut words = line.Words().ok()?.into_iter().filter_map(|word| {
            let r = word.BoundingRect().ok()?;
            Some(RECT {
                left: bounds.left + (r.X / SCALE as f32).floor() as i32,
                top: bounds.top + (r.Y / SCALE as f32).floor() as i32,
                right: bounds.left + ((r.X + r.Width) / SCALE as f32).ceil() as i32,
                bottom: bounds.top + ((r.Y + r.Height) / SCALE as f32).ceil() as i32,
            })
        });
        let first = words.next()?;
        let rect = words.fold(first, |line, word| RECT {
            left: line.left.min(word.left),
            top: line.top.min(word.top),
            right: line.right.max(word.right),
            bottom: line.bottom.max(word.bottom),
        });
        let dx = (rect.left - point.x).max(point.x - rect.right).max(0);
        let dy = (rect.top - point.y).max(point.y - rect.bottom).max(0);
        (dx <= 32 && dy <= 16 && !text.trim().is_empty()).then_some((dx + dy * 2, text, rect))
    })
    .min_by_key(|(distance, _, _)| *distance)
    .map(|(_, text, rect)| (text, rect))
}
