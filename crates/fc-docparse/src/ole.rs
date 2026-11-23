//! Compound File Binary helpers shared by the legacy Office readers (DOC, XLS, PPT).

use crate::document::DocMetadata;
use crate::error::ParseError;

const MAGIC: [u8; 8] = [0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];
const END_OF_CHAIN: u32 = 0xFFFF_FFFE;
const NO_STREAM: u32 = 0xFFFF_FFFF;
/// Root-level entries followed before giving up on a corrupt directory tree.
const MAX_ROOT_ENTRIES: usize = 4096;

/// Whether `bytes` start with the compound-file signature.
pub(crate) fn is_cfb(bytes: &[u8]) -> bool {
    bytes.starts_with(&MAGIC)
}

/// A read-only compound file (the OLE2 container of DOC, XLS and PPT).
///
/// This reader is deliberately lenient: real-world writers produce files with allocation
/// tables that strict readers reject (cross-linked free sectors, unterminated chains). Only
/// the chains of the streams actually read are followed, each bounded by the file size, so a
/// corrupt or hostile table costs at most one pass over the file.
pub(crate) struct Cfb<'a> {
    bytes: &'a [u8],
    format: &'static str,
    sector_shift: u32,
    mini_shift: u32,
    mini_cutoff: u64,
    fat: Vec<u32>,
    mini_fat: Vec<u32>,
    mini_stream: Vec<u8>,
    /// Streams directly under the root storage: `(name, start sector, size)`.
    streams: Vec<(String, u32, u64)>,
}

impl<'a> Cfb<'a> {
    pub(crate) fn open(bytes: &'a [u8], format: &'static str) -> Result<Self, ParseError> {
        let bad = |detail: &str| ParseError::malformed(format, format!("compound file: {detail}"));
        if !is_cfb(bytes) || bytes.len() < 512 {
            return Err(bad("missing or truncated header"));
        }
        let sector_shift = u32::from(u16_at(bytes, 0x1E).unwrap_or(9));
        let mini_shift = u32::from(u16_at(bytes, 0x20).unwrap_or(6));
        if !(sector_shift == 9 || sector_shift == 12) || mini_shift >= sector_shift {
            return Err(bad("unsupported sector size"));
        }
        let header = |at: usize| u32_at(bytes, at).unwrap_or(END_OF_CHAIN);
        let mut cfb = Cfb {
            bytes,
            format,
            sector_shift,
            mini_shift,
            mini_cutoff: u64::from(header(0x38)),
            fat: Vec::new(),
            mini_fat: Vec::new(),
            mini_stream: Vec::new(),
            streams: Vec::new(),
        };
        let sector_size = 1usize << sector_shift;
        let max_sectors = bytes.len() / sector_size + 1;

        // FAT sector numbers: 109 in the header, the rest in a chain of DIFAT sectors.
        let mut fat_sectors: Vec<u32> = (0..109)
            .map(|i| header(0x4C + i * 4))
            .filter(|s| *s < END_OF_CHAIN - 2)
            .collect();
        let mut difat = header(0x44);
        let mut hops = 0;
        while difat < END_OF_CHAIN - 2 && hops < max_sectors {
            let Some(sector) = cfb.sector(difat) else {
                break;
            };
            let entries = sector_size / 4 - 1;
            for i in 0..entries {
                if let Some(s) = u32_at(sector, i * 4).filter(|s| *s < END_OF_CHAIN - 2) {
                    fat_sectors.push(s);
                }
            }
            difat = u32_at(sector, entries * 4).unwrap_or(END_OF_CHAIN);
            hops += 1;
        }
        fat_sectors.truncate(max_sectors);
        for number in fat_sectors {
            match cfb.sector(number) {
                Some(sector) => cfb.fat.extend(
                    sector
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]])),
                ),
                // Keep sector numbering aligned even when a FAT sector is out of range.
                None => cfb
                    .fat
                    .extend(std::iter::repeat_n(NO_STREAM, sector_size / 4)),
            }
        }

        let directory = cfb.chain(header(0x30), u64::MAX);
        let entry = |index: u32| directory.get(index as usize * 128..index as usize * 128 + 128);
        let root = entry(0).ok_or_else(|| bad("no root directory entry"))?;
        let mini_fat_bytes = cfb.chain(header(0x3C), u64::MAX);
        cfb.mini_fat = mini_fat_bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
            .collect();
        let root_size = u64_at(root, 0x78).unwrap_or(0);
        cfb.mini_stream = cfb.chain(u32_at(root, 0x74).unwrap_or(END_OF_CHAIN), root_size);

        // The root's children form a binary tree linked by sibling ids. Walk it iteratively,
        // visiting each entry at most once.
        let mut pending = vec![u32_at(root, 0x4C).unwrap_or(NO_STREAM)];
        let mut seen: Vec<u32> = Vec::new();
        while let Some(index) = pending.pop() {
            if index == NO_STREAM || seen.contains(&index) || seen.len() >= MAX_ROOT_ENTRIES {
                continue;
            }
            seen.push(index);
            let Some(e) = entry(index) else { continue };
            pending.push(u32_at(e, 0x44).unwrap_or(NO_STREAM));
            pending.push(u32_at(e, 0x48).unwrap_or(NO_STREAM));
            if e[0x42] != 2 {
                continue;
            }
            let name_len = usize::from(u16_at(e, 0x40).unwrap_or(0)).clamp(2, 64) - 2;
            let name = utf16le(&e[..name_len]);
            let mut size = u64_at(e, 0x78).unwrap_or(0);
            if sector_shift == 9 {
                // Version 3 files only define the low 32 bits.
                size &= 0xFFFF_FFFF;
            }
            cfb.streams
                .push((name, u32_at(e, 0x74).unwrap_or(END_OF_CHAIN), size));
        }
        Ok(cfb)
    }

    fn sector(&self, number: u32) -> Option<&'a [u8]> {
        let size = 1usize << self.sector_shift;
        let start = (number as usize).checked_add(1)?.checked_mul(size)?;
        self.bytes.get(start..start.checked_add(size)?)
    }

    /// Follow a FAT chain, reading at most `limit` bytes and never more sectors than the
    /// file holds (which also ends a cyclic chain).
    fn chain(&self, start: u32, limit: u64) -> Vec<u8> {
        let size = 1usize << self.sector_shift;
        let max_sectors = self.bytes.len() / size + 1;
        let mut out = Vec::new();
        let mut sector = start;
        let mut hops = 0;
        while sector < END_OF_CHAIN - 2 && hops < max_sectors && (out.len() as u64) < limit {
            let Some(data) = self.sector(sector) else {
                break;
            };
            out.extend_from_slice(data);
            sector = self
                .fat
                .get(sector as usize)
                .copied()
                .unwrap_or(END_OF_CHAIN);
            hops += 1;
        }
        out.truncate(usize::try_from(limit).unwrap_or(usize::MAX).min(out.len()));
        out
    }

    fn mini_chain(&self, start: u32, limit: u64) -> Vec<u8> {
        let size = 1usize << self.mini_shift;
        let max_sectors = self.mini_stream.len() / size + 1;
        let mut out = Vec::new();
        let mut sector = start;
        let mut hops = 0;
        while sector < END_OF_CHAIN - 2 && hops < max_sectors && (out.len() as u64) < limit {
            let at = sector as usize * size;
            let Some(data) = self.mini_stream.get(at..at + size) else {
                break;
            };
            out.extend_from_slice(data);
            sector = self
                .mini_fat
                .get(sector as usize)
                .copied()
                .unwrap_or(END_OF_CHAIN);
            hops += 1;
        }
        out.truncate(usize::try_from(limit).unwrap_or(usize::MAX).min(out.len()));
        out
    }

    /// Whether the root storage has a stream called `name`.
    pub(crate) fn has_stream(&self, name: &str) -> bool {
        self.streams.iter().any(|(n, _, _)| n == name)
    }

    /// Read a root-level stream. Compound files store streams uncompressed, so the result is
    /// never larger than the input.
    pub(crate) fn read_stream(&self, name: &str) -> Result<Vec<u8>, ParseError> {
        let (_, start, size) = self
            .streams
            .iter()
            .find(|(n, _, _)| n == name)
            .ok_or_else(|| ParseError::malformed(self.format, format!("no `{name}` stream")))?;
        let size = (*size).min(self.bytes.len() as u64);
        Ok(if size < self.mini_cutoff {
            self.mini_chain(*start, size)
        } else {
            self.chain(*start, size)
        })
    }
}

pub(crate) fn u64_at(data: &[u8], at: usize) -> Option<u64> {
    let b = data.get(at..at.checked_add(8)?)?;
    Some(u64::from_le_bytes([
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
    ]))
}

pub(crate) fn u16_at(data: &[u8], at: usize) -> Option<u16> {
    data.get(at..at.checked_add(2)?)
        .map(|b| u16::from_le_bytes([b[0], b[1]]))
}

pub(crate) fn u32_at(data: &[u8], at: usize) -> Option<u32> {
    data.get(at..at.checked_add(4)?)
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

/// Decode UTF-16LE bytes (lossy).
pub(crate) fn utf16le(bytes: &[u8]) -> String {
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|b| u16::from_le_bytes([b[0], b[1]]))
        .collect();
    String::from_utf16_lossy(&units)
}

/// Title, subject, author and keywords from the `\x05SummaryInformation` property set, when
/// the file has one. Never fails: properties are optional decoration.
pub(crate) fn summary_information(bytes: &[u8]) -> DocMetadata {
    let mut meta = DocMetadata::default();
    let Ok(cfb) = Cfb::open(bytes, "ole") else {
        return meta;
    };
    let Ok(data) = cfb.read_stream("\u{5}SummaryInformation") else {
        return meta;
    };
    // Header (28 bytes), then FMTID (16) + section offset (4).
    let Some(section) = u32_at(&data, 44).map(|o| o as usize) else {
        return meta;
    };
    let Some(count) = u32_at(&data, section + 4) else {
        return meta;
    };
    let mut props: Vec<(u32, usize)> = Vec::new();
    for i in 0..count.min(64) as usize {
        let entry = section + 8 + i * 8;
        if let (Some(id), Some(offset)) = (u32_at(&data, entry), u32_at(&data, entry + 4)) {
            props.push((id, section + offset as usize));
        }
    }
    // Property 1 is the code page of the 8-bit strings.
    let code_page = props
        .iter()
        .find(|(id, _)| *id == 1)
        .and_then(|(_, at)| u16_at(&data, at + 4))
        .unwrap_or(1252);
    let encoding = match code_page {
        65001 => encoding_rs::UTF_8,
        1200 => encoding_rs::UTF_16LE,
        cp => encoding_rs::Encoding::for_label(format!("windows-{cp}").as_bytes())
            .unwrap_or(encoding_rs::WINDOWS_1252),
    };
    let string = |at: usize| -> Option<String> {
        let kind = u32_at(&data, at)?;
        let len = u32_at(&data, at + 4)? as usize;
        let text = match kind {
            // VT_LPSTR: byte count including the terminator.
            0x1E => encoding
                .decode(data.get(at + 8..at + 8 + len)?)
                .0
                .into_owned(),
            // VT_LPWSTR: character count including the terminator.
            0x1F => utf16le(data.get(at + 8..at + 8 + len.checked_mul(2)?)?),
            _ => return None,
        };
        let text = text.trim_matches(['\0', ' ']).to_owned();
        (!text.is_empty()).then_some(text)
    };
    for (id, at) in &props {
        match id {
            2 => meta.title = string(*at),
            3 => meta.description = string(*at),
            4 => meta.author = string(*at),
            5 => meta.keywords = string(*at),
            _ => {}
        }
    }
    meta
}
