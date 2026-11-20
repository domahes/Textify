//! Windows clipboard data transfer. Saved formats are identified by stable
//! names because registered Win32 format numbers change between sessions.

use std::mem::size_of;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use windows::core::w;
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_WICPixelFormat32bppBGRA, IWICImagingFactory,
    WICBitmapDitherTypeNone, WICBitmapPaletteTypeCustom, WICDecodeMetadataCacheOnDemand,
};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
use windows::Win32::System::DataExchange::*;
use windows::Win32::System::Memory::{
    GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE, GMEM_ZEROINIT,
};
use windows::Win32::System::Ole::{CF_DIB, CF_DIBV5, CF_HDROP, CF_UNICODETEXT};
use windows::Win32::UI::Shell::{DragQueryFileW, HDROP, SHCreateMemStream};

use crate::config::HistoryConfig;
use crate::history::{Format, Payload, MAX_ITEM};
use crate::win32;

struct OpenClipboardGuard;

impl OpenClipboardGuard {
    fn open(hwnd: HWND) -> Option<Self> {
        for _ in 0..12 {
            if unsafe { OpenClipboard(hwnd) }.is_ok() { return Some(Self); }
            thread::sleep(Duration::from_millis(15));
        }
        None
    }
}

impl Drop for OpenClipboardGuard {
    fn drop(&mut self) {
        let _ = unsafe { CloseClipboard() };
    }
}

fn format_id(format: Format) -> u32 {
    unsafe {
        match format {
            Format::Text => CF_UNICODETEXT.0 as u32,
            Format::Files => CF_HDROP.0 as u32,
            Format::Dib => CF_DIB.0 as u32,
            Format::DibV5 => CF_DIBV5.0 as u32,
            Format::Png => RegisterClipboardFormatW(w!("PNG")),
            Format::Html => RegisterClipboardFormatW(w!("HTML Format")),
            Format::Rtf => RegisterClipboardFormatW(w!("Rich Text Format")),
        }
    }
}

pub(crate) struct Captured {
    pub source: String,
    pub time: u64,
    pub payload: Payload,
}

pub(crate) fn read(sequence: u32, foreground: HWND, config: &HistoryConfig) -> Option<Captured> {
    let _open = OpenClipboardGuard::open(HWND::default())?;
    unsafe {
        if GetClipboardSequenceNumber() != sequence { return None; }

        let private = RegisterClipboardFormatW(w!("ExcludeClipboardContentFromMonitorProcessing"));
        let viewer_ignore = RegisterClipboardFormatW(w!("Clipboard Viewer Ignore"));
        let history = RegisterClipboardFormatW(w!("CanIncludeInClipboardHistory"));
        if (private != 0 && IsClipboardFormatAvailable(private).is_ok())
            || (viewer_ignore != 0 && IsClipboardFormatAvailable(viewer_ignore).is_ok())
            || read_bytes(history, 64).is_some_and(|data| data.starts_with(&[0; 4])) {
            return None;
        }

        let owner = GetClipboardOwner().ok();
        let source = owner.and_then(win32::process_name_for_window);
        let foreground = win32::process_name_for_window(foreground);
        if source.iter().chain(foreground.iter()).any(|program| {
            config.exclude.iter().any(|excluded| excluded.eq_ignore_ascii_case(program))
        }) {
            return None;
        }

        // Reject the whole item when a richest present type is excluded.
        // This prevents file paths or HTML text from bypassing the filter.
        let available = |format| {
            let id = format_id(format);
            id != 0 && IsClipboardFormatAvailable(id).is_ok()
        };
        let files = available(Format::Files);
        let image = [Format::Png, Format::DibV5, Format::Dib].into_iter().any(available);
        let rich = [Format::Html, Format::Rtf].into_iter().any(available);
        if (files && !config.files) || (image && !config.images)
            || (rich && !config.rich) || (!files && !image && !rich && !config.text) {
            return None;
        }
        let mut payload = Payload { search_text: String::new(), formats: Vec::new() };
        let mut remaining = MAX_ITEM;
        if files {
            let (bytes, names) = read_files()?;
            payload.search_text = names;
            payload.formats.push((Format::Files, bytes));
        } else {
            let formats: &[Format] = if image {
                // Retain PNG for transparency and one DIB for broad compatibility.
                if available(Format::DibV5) { &[Format::DibV5, Format::Png] }
                else { &[Format::Dib, Format::Png] }
            } else if rich && config.text {
                &[Format::Text, Format::Html, Format::Rtf]
            } else if rich {
                &[Format::Html, Format::Rtf]
            } else {
                &[Format::Text]
            };
            for &format in formats {
                if let Some(mut bytes) = read_bytes(format_id(format), remaining) {
                    if format == Format::Text && canonical_text(&mut bytes).is_none() {
                        continue;
                    }
                    remaining -= bytes.len();
                    if format == Format::Text {
                        payload.search_text = text_from_bytes(&bytes).chars().take(65536).collect();
                    }
                    payload.formats.push((format, bytes));
                }
            }
        }
        if payload.formats.is_empty() { return None; }
        Some(Captured {
            source: source.unwrap_or_else(|| "Источник неизвестен".into()),
            time: SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs(),
            payload,
        })
    }
}

unsafe fn read_bytes(format: u32, limit: usize) -> Option<Vec<u8>> {
    if format == 0 { return None; }
    let handle = HGLOBAL(GetClipboardData(format).ok()?.0);
    let len = GlobalSize(handle);
    if len == 0 || len > limit { return None; }
    let ptr = GlobalLock(handle).cast::<u8>();
    if ptr.is_null() { return None; }
    let bytes = std::slice::from_raw_parts(ptr, len).to_vec();
    let _ = GlobalUnlock(handle);
    Some(bytes)
}

unsafe fn read_files() -> Option<(Vec<u8>, String)> {
    let handle = HDROP(GetClipboardData(format_id(Format::Files)).ok()?.0);
    let count = DragQueryFileW(handle, u32::MAX, None);
    if !(1..=4096).contains(&count) { return None; }
    // DROPFILES as Unicode paths. Restoring sets the default COPY operation.
    let mut bytes = vec![0; 20];
    bytes[0] = 20;
    bytes[16] = 1;
    let mut paths = Vec::with_capacity(count as usize);
    for index in 0..count {
        let len = DragQueryFileW(handle, index, None) as usize;
        if !(1..=32767).contains(&len) || bytes.len() + (len + 1) * 2 > MAX_ITEM / 2 {
            return None;
        }
        let mut path = vec![0; len + 1];
        if DragQueryFileW(handle, index, Some(&mut path)) as usize != len { return None; }
        paths.push(String::from_utf16_lossy(&path[..len]));
        bytes.extend(path.iter().flat_map(|unit| unit.to_le_bytes()));
    }
    bytes.extend([0, 0]);
    Some((bytes, paths.join("\r\n")))
}

fn canonical_text(bytes: &mut Vec<u8>) -> Option<()> {
    let end = bytes.chunks_exact(2).position(|pair| pair == [0, 0])?;
    bytes.truncate((end + 1) * 2);
    Some(())
}

fn text_from_bytes(bytes: &[u8]) -> String {
    let units: Vec<u16> = bytes.chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .take_while(|&unit| unit != 0).collect();
    String::from_utf16_lossy(&units)
}

struct ClipboardAllocation(HGLOBAL);

impl ClipboardAllocation {
    fn new(bytes: &[u8], format: Format) -> Option<Self> {
        unsafe {
            // A terminating NUL is harmless for binary formats and prevents
            // imported text with a missing terminator from escaping the block.
            let padding = if matches!(format, Format::Text | Format::Html | Format::Rtf) { 2 } else { 0 };
            let data = Self(GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, bytes.len() + padding).ok()?);
            let ptr = GlobalLock(data.0).cast::<u8>();
            if ptr.is_null() { return None; }
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
            let _ = GlobalUnlock(data.0);
            Some(data)
        }
    }
}

impl Drop for ClipboardAllocation {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            let _ = unsafe { GlobalFree(self.0) };
        }
    }
}

pub(crate) fn write(owner: HWND, payload: &Payload) -> bool {
    let mut allocations = Vec::with_capacity(payload.formats.len());
    for (format, bytes) in &payload.formats {
        let id = format_id(*format);
        let Some(data) = ClipboardAllocation::new(bytes, *format).filter(|_| id != 0) else { return false; };
        allocations.push((id, data));
    }
    let Some(_open) = OpenClipboardGuard::open(owner) else { return false; };
    if unsafe { EmptyClipboard() }.is_err() { return false; }
    let mut all_written = !allocations.is_empty();
    for (id, mut data) in allocations {
        if unsafe { SetClipboardData(id, HANDLE(data.0.0)) }.is_ok() {
            data.0 = HGLOBAL::default();
        } else {
            all_written = false;
        }
    }
    all_written
}

#[derive(Clone)]
pub(crate) struct Image {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

impl Image {
    pub fn decode(payload: &Payload) -> Option<Self> {
        let from_dib = |format| payload.get(format).and_then(bmp_bytes).and_then(|bytes| Self::decode_stream(&bytes));
        payload.get(Format::Png).filter(|data| data.starts_with(b"\x89PNG\r\n\x1a\n"))
            .and_then(Self::decode_stream)
            .or_else(|| from_dib(Format::DibV5))
            .or_else(|| from_dib(Format::Dib))
    }

    fn decode_stream(bytes: &[u8]) -> Option<Self> {
        unsafe {
            let factory: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
            let stream = SHCreateMemStream(Some(bytes))?;
            let decoder = factory.CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand).ok()?;
            let frame = decoder.GetFrame(0).ok()?;
            let (mut width, mut height) = (0, 0);
            frame.GetSize(&mut width, &mut height).ok()?;
            let len = width.checked_mul(height)?.checked_mul(4)? as usize;
            if len == 0 || len > MAX_ITEM - 124 { return None; }
            let converter = factory.CreateFormatConverter().ok()?;
            converter.Initialize(&frame, &GUID_WICPixelFormat32bppBGRA, WICBitmapDitherTypeNone,
                None, 0.0, WICBitmapPaletteTypeCustom).ok()?;
            let mut pixels = vec![0; len];
            converter.CopyPixels(std::ptr::null(), width * 4, &mut pixels).ok()?;
            Some(Self { width, height, pixels })
        }
    }

    pub fn rotate(&mut self) {
        let mut pixels = vec![0; self.pixels.len()];
        for y in 0..self.height {
            for x in 0..self.width {
                let from = ((y * self.width + x) * 4) as usize;
                let to = ((x * self.height + self.height - 1 - y) * 4) as usize;
                pixels[to..to + 4].copy_from_slice(&self.pixels[from..from + 4]);
            }
        }
        self.pixels = pixels;
        std::mem::swap(&mut self.width, &mut self.height);
    }

    pub fn flip(&mut self) {
        for row in self.pixels.chunks_exact_mut(self.width as usize * 4) {
            for x in 0..self.width as usize / 2 {
                for channel in 0..4 {
                    row.swap(x * 4 + channel, (self.width as usize - 1 - x) * 4 + channel);
                }
            }
        }
    }

    pub fn crop(&mut self, left: u32, top: u32, right: u32, bottom: u32) -> bool {
        if left >= right || top >= bottom || right > self.width || bottom > self.height {
            return false;
        }
        let pitch = self.width as usize * 4;
        let mut pixels = Vec::with_capacity(((right - left) * (bottom - top) * 4) as usize);
        for y in top as usize..bottom as usize {
            pixels.extend_from_slice(&self.pixels[y * pitch + left as usize * 4..y * pitch + right as usize * 4]);
        }
        self.width = right - left;
        self.height = bottom - top;
        self.pixels = pixels;
        true
    }

    pub fn payload(&self) -> Payload {
        let mut bytes = vec![0; 124];
        put_u32(&mut bytes, 0, 124);
        put_u32(&mut bytes, 4, self.width);
        put_u32(&mut bytes, 8, (-(self.height as i32)) as u32);
        bytes[12] = 1;
        bytes[14] = 32;
        put_u32(&mut bytes, 16, 3); // BI_BITFIELDS
        put_u32(&mut bytes, 20, self.pixels.len() as u32);
        for (index, mask) in [0x00ff0000, 0x0000ff00, 0x000000ff, 0xff000000].into_iter().enumerate() {
            put_u32(&mut bytes, 40 + index * 4, mask);
        }
        put_u32(&mut bytes, 56, 0x73524742); // LCS_sRGB
        bytes.extend_from_slice(&self.pixels);
        Payload {
            search_text: format!("{} × {}", self.width, self.height),
            formats: vec![(Format::DibV5, bytes)],
        }
    }
}

fn put_u32(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + size_of::<u32>()].copy_from_slice(&value.to_le_bytes());
}

fn bmp_bytes(dib: &[u8]) -> Option<Vec<u8>> {
    let value = |offset| -> Option<u32> {
        Some(u32::from_le_bytes(dib.get(offset..offset + 4)?.try_into().ok()?))
    };
    let header = value(0)? as usize;
    if ![40, 52, 56, 108, 124].contains(&header) || dib.len() < header { return None; }
    let bits = u16::from_le_bytes(dib.get(14..16)?.try_into().ok()?) as usize;
    let colors = value(32)? as usize;
    let palette = if colors == 0 && (1..=8).contains(&bits) { 1 << bits } else { colors };
    let masks = if header == 40 { match value(16)? { 3 => 12, 6 => 16, _ => 0 } } else { 0 };
    let offset = header.checked_add(masks)?.checked_add(palette.checked_mul(4)?)?;
    if offset >= dib.len() { return None; }
    let mut bytes = vec![0; 14];
    bytes[..2].copy_from_slice(b"BM");
    put_u32(&mut bytes, 2, (dib.len() + 14) as u32);
    put_u32(&mut bytes, 10, (offset + 14) as u32);
    bytes.extend_from_slice(dib);
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

    #[test]
    fn image_edits_preserve_pixels_in_a_clipboard_bitmap() {
        let mut image = Image {
            width: 2, height: 2,
            pixels: vec![1, 2, 3, 100, 4, 5, 6, 110, 7, 8, 9, 120, 10, 11, 12, 130],
        };
        image.rotate();
        image.flip();
        assert!(image.crop(0, 0, 2, 1));
        assert_eq!(image.pixels, [1, 2, 3, 100, 7, 8, 9, 120]);
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok().unwrap(); }
        let decoded = Image::decode(&image.payload());
        unsafe { CoUninitialize(); }
        let decoded = decoded.expect("edited bitmap must be readable");
        assert_eq!((decoded.width, decoded.height), (2, 1));
        assert_eq!(decoded.pixels, image.pixels);
    }
}
