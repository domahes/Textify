//! Bounded local clipboard history and its portable backup format.

use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::Path;
use std::sync::Arc;

pub(crate) const MAX_BYTES: usize = 48 * 1024 * 1024;
pub(crate) const MAX_ITEM: usize = 20 * 1024 * 1024;
const MAX_ENTRIES: usize = 200;
const MAGIC: &[u8; 8] = b"TXCLIP01";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub(crate) enum Format {
    Text = 1,
    Files = 2,
    Dib = 3,
    DibV5 = 4,
    Png = 5,
    Html = 6,
    Rtf = 7,
}

impl Format {
    fn from_byte(value: u8) -> io::Result<Self> {
        [Self::Text, Self::Files, Self::Dib, Self::DibV5, Self::Png, Self::Html, Self::Rtf]
            .into_iter().find(|format| *format as u8 == value).ok_or_else(invalid)
    }

    fn valid_content(self, bytes: &[u8]) -> bool {
        match self {
            Self::Text => bytes.len() >= 2 && bytes.len() % 2 == 0 && bytes.ends_with(&[0, 0]),
            Self::Files => {
                bytes.len() >= 26 && bytes.len() % 2 == 0 && bytes[..4] == 20u32.to_le_bytes()
                    && bytes[16..20] == 1u32.to_le_bytes() && bytes.ends_with(&[0, 0, 0, 0])
            }
            Self::Dib | Self::DibV5 => {
                let Some(header) = bytes.get(..4).and_then(|header| header.try_into().ok()) else {
                    return false;
                };
                let header = u32::from_le_bytes(header) as usize;
                [12, 40, 52, 56, 108, 124].contains(&header) && header < bytes.len()
            }
            Self::Png => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
            Self::Html | Self::Rtf => !bytes.is_empty(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Kind { Text, Image, Files, Rich }

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Text => "Текст", Self::Image => "Изображение",
            Self::Files => "Файлы", Self::Rich => "Форматированный текст",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Payload {
    pub formats: Vec<(Format, Vec<u8>)>,
    pub search_text: String,
}

impl Payload {
    pub fn kind(&self) -> Kind {
        if self.get(Format::Files).is_some() {
            Kind::Files
        } else if [Format::Dib, Format::DibV5, Format::Png].iter().any(|&f| self.get(f).is_some()) {
            Kind::Image
        } else if self.get(Format::Html).is_some() || self.get(Format::Rtf).is_some() {
            Kind::Rich
        } else {
            Kind::Text
        }
    }

    pub fn get(&self, format: Format) -> Option<&[u8]> {
        self.formats.iter().find(|(f, _)| *f == format).map(|(_, data)| data.as_slice())
    }

    fn size(&self) -> usize {
        self.search_text.len() + self.formats.iter().map(|(_, data)| data.len()).sum::<usize>()
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Entry {
    pub id: u64,
    pub captured: u64,
    pub source: String,
    pub favorite: bool,
    pub payload: Arc<Payload>,
}

#[derive(Clone, Default)]
pub(crate) struct History {
    pub entries: Vec<Entry>,
    next_id: u64,
}

impl History {
    pub fn insert(&mut self, source: String, captured: u64, payload: Payload) -> bool {
        if payload.size() > MAX_ITEM || payload.formats.is_empty()
            || payload.formats.iter().any(|(format, bytes)| !format.valid_content(bytes)) {
            return false;
        }
        let existing = self.entries.iter().position(|entry| *entry.payload == payload)
            .map(|index| self.entries.remove(index));
        let entry = match existing {
            Some(mut entry) => {
                entry.source = source;
                entry.captured = captured;
                entry
            }
            None => {
                self.next_id = self.next_id.wrapping_add(1);
                Entry { id: self.next_id, captured, source, favorite: false, payload: Arc::new(payload) }
            }
        };
        let id = entry.id;
        self.entries.insert(0, entry);
        let mut size: usize = self.entries.iter().map(entry_size).sum();
        while size > MAX_BYTES || self.entries.len() > MAX_ENTRIES {
            let Some(index) = self.entries.iter().rposition(|entry| !entry.favorite) else {
                break;
            };
            size -= entry_size(&self.entries.remove(index));
        }
        self.entries.iter().any(|entry| entry.id == id)
    }

    pub fn matching(&self, query: &str, favorites: bool) -> impl Iterator<Item = &Entry> {
        let query = query.trim().to_lowercase();
        self.entries.iter().filter(move |entry| {
            (!favorites || entry.favorite) && (query.is_empty()
                || entry.source.to_lowercase().contains(&query)
                || entry.payload.kind().label().to_lowercase().contains(&query)
                || entry.payload.search_text.to_lowercase().contains(&query))
        })
    }

    pub fn load(path: &Path) -> io::Result<Self> {
        let file = File::open(path)?;
        if file.metadata()?.len() > (MAX_BYTES + 4096) as u64 {
            return Err(invalid());
        }
        read_backup(BufReader::new(file))
    }

    /// Write a complete snapshot and atomically replace the destination.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut name = path.as_os_str().to_os_string();
        name.push(format!(".{}.tmp", std::process::id()));
        let temporary = std::path::PathBuf::from(name);
        let result = (|| {
            let mut writer = BufWriter::new(File::create(&temporary)?);
            self.write_backup(&mut writer)?;
            writer.flush()?;
            writer.get_ref().sync_all()?;
            drop(writer);
            fs::rename(&temporary, path)
        })();
        if result.is_err() {
            let _ = fs::remove_file(temporary);
        }
        result
    }

    fn write_backup(&self, mut writer: impl Write) -> io::Result<()> {
        writer.write_all(MAGIC)?;
        writer.write_all(&(self.entries.len() as u32).to_le_bytes())?;
        for entry in &self.entries {
            writer.write_all(&entry.captured.to_le_bytes())?;
            writer.write_all(&[u8::from(entry.favorite), entry.payload.formats.len() as u8])?;
            write_block(&mut writer, entry.source.as_bytes())?;
            write_block(&mut writer, entry.payload.search_text.as_bytes())?;
            for (format, bytes) in &entry.payload.formats {
                writer.write_all(&[*format as u8])?;
                write_block(&mut writer, bytes)?;
            }
        }
        Ok(())
    }
}

fn entry_size(entry: &Entry) -> usize {
    entry.payload.size() + entry.source.len() + 64
}

fn read_backup(mut reader: impl Read) -> io::Result<History> {
    if read_array::<8>(&mut reader)? != *MAGIC {
        return Err(invalid());
    }
    let count = u32::from_le_bytes(read_array(&mut reader)?) as usize;
    if count > MAX_ENTRIES { return Err(invalid()); }
    let mut history = History::default();
    let mut remaining = MAX_BYTES;
    for id in 1..=count as u64 {
        let captured = u64::from_le_bytes(read_array(&mut reader)?);
        let [favorite, count] = read_array(&mut reader)?;
        if favorite > 1 || !(1..=7).contains(&count) { return Err(invalid()); }
        remaining = remaining.checked_sub(64).ok_or_else(invalid)?;
        let source = String::from_utf8(read_block(&mut reader, &mut remaining, 4096)?)
            .map_err(|_| invalid())?;
        let search_text = String::from_utf8(read_block(&mut reader, &mut remaining, MAX_ITEM)?)
            .map_err(|_| invalid())?;
        let mut payload = Payload { search_text, formats: Vec::with_capacity(count as usize) };
        let mut item_left = MAX_ITEM.checked_sub(payload.search_text.len()).ok_or_else(invalid)?;
        for _ in 0..count {
            let [code] = read_array(&mut reader)?;
            let format = Format::from_byte(code)?;
            if payload.get(format).is_some() { return Err(invalid()); }
            let bytes = read_block(&mut reader, &mut remaining, item_left)?;
            if !format.valid_content(&bytes) { return Err(invalid()); }
            item_left -= bytes.len();
            payload.formats.push((format, bytes));
        }
        history.entries.push(Entry { id, captured, source, favorite: favorite != 0, payload: Arc::new(payload) });
        history.next_id = id;
    }
    if reader.read(&mut [0])? != 0 {
        return Err(invalid());
    }
    Ok(history)
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "Неверный формат резервной копии")
}

fn read_array<const N: usize>(reader: &mut impl Read) -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    reader.read_exact(&mut bytes)?;
    Ok(bytes)
}

fn read_block(reader: &mut impl Read, remaining: &mut usize, limit: usize) -> io::Result<Vec<u8>> {
    let len = u32::from_le_bytes(read_array(reader)?) as usize;
    if len > limit || len > *remaining {
        return Err(invalid());
    }
    *remaining -= len;
    let mut bytes = vec![0; len];
    reader.read_exact(&mut bytes)?;
    Ok(bytes)
}

fn write_block(writer: &mut impl Write, bytes: &[u8]) -> io::Result<()> {
    writer.write_all(&(bytes.len() as u32).to_le_bytes())?;
    writer.write_all(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backup_round_trip_preserves_favorite_and_rejects_truncation() {
        let text = "Привет\0".encode_utf16().flat_map(u16::to_le_bytes).collect();
        let payload = Payload { formats: vec![(Format::Text, text)], search_text: "Привет".into() };
        let mut history = History::default();
        assert!(history.insert("editor.exe".into(), 1, payload.clone()));
        history.entries[0].favorite = true;
        assert!(history.insert("other.exe".into(), 2, payload));
        assert_eq!(history.entries.len(), 1);
        let mut bytes = Vec::new();
        history.write_backup(&mut bytes).unwrap();
        let restored = read_backup(bytes.as_slice()).unwrap();
        assert_eq!(restored.matching("ПРИВЕТ", true).count(), 1);
        assert_eq!(restored.entries[0].source, "other.exe");
        assert!(read_backup(&bytes[..bytes.len() - 1]).is_err());
    }
}
