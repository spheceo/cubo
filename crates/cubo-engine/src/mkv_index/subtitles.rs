//! Text subtitles share the MKV playback clock. Read a small window from
//! already verified pieces, jumping over video and audio payloads by size.
//! No second demux process, sequential scan from zero or new peer demand.

use super::{
    block_header, children, parse_header, read_size, read_uint, BLOCK, BLOCK_GROUP, CLUSTER,
    CLUSTER_TIMESTAMP, SIMPLE_BLOCK,
};
use serde::{Deserialize, Serialize};

const BLOCK_DURATION: u32 = 0x9B;
const MAX_BLOCK: usize = 16 * 1024;
const LOOK_BEHIND: f64 = 12.0;
const LOOK_AHEAD: f64 = 30.0;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TextTrack {
    pub number: u32,
    pub language: String,
    pub hearing_impaired: bool,
    /// These cues transcribe the dubbed dialogue, which often differs
    /// from the translation of the original dialogue in the same file.
    pub dub: bool,
    ass: bool,
}

impl TextTrack {
    pub(super) fn parse(entry: &[u8], number: Option<u64>, codec: Option<&str>) -> Option<Self> {
        let number = u32::try_from(number.filter(|n| *n != 0)?).ok()?;
        let ass = match codec? {
            "S_TEXT/UTF8" => false,
            "S_TEXT/ASS" | "S_TEXT/SSA" => true,
            _ => return None,
        };
        let mut language = "eng";
        let mut bcp47 = None;
        let mut hearing_impaired = false;
        let mut dub = false;
        for field in children(entry) {
            let (id, value) = field.ok()?;
            let tag = || {
                std::str::from_utf8(value.get(..value.len().min(256))?)
                    .ok()
                    .map(|text| text.trim_end_matches('\0').trim())
            };
            match id {
                0x22_B59C => language = tag()?,
                0x22_B59D => bcp47 = Some(tag()?),
                0x55AB => hearing_impaired |= read_uint(value) != 0,
                // Forced, commentary, disabled or encoded (incl. compression).
                0x55AA | 0x55AF if read_uint(value) != 0 => return None,
                0xB9 if read_uint(value) == 0 => return None,
                0x6D80 => return None,
                0x536E => {
                    let name = tag()?.to_ascii_lowercase();
                    let words = name
                        .split(|ch: char| !ch.is_ascii_alphanumeric())
                        .collect::<Vec<_>>();
                    if words.contains(&"forced")
                        || words.contains(&"commentary")
                        || (words.contains(&"signs") && !words.contains(&"full"))
                        || name.contains("foreign parts")
                    {
                        return None;
                    }
                    hearing_impaired |= words.contains(&"sdh")
                        || words.contains(&"cc")
                        || name.contains("hearing impaired");
                    dub |= words
                        .iter()
                        .any(|word| matches!(*word, "dub" | "dubbed" | "dubtitles"));
                }
                _ => {}
            }
        }
        let primary = bcp47.unwrap_or(language).split(['-', '_']).next()?;
        if !(2..=3).contains(&primary.len()) || !primary.bytes().all(|b| b.is_ascii_alphabetic()) {
            return None;
        }
        let language = crate::transcode::language_code(primary)
            .unwrap_or(primary)
            .to_ascii_lowercase();
        Some(Self {
            number,
            language,
            hearing_impaired,
            dub,
            ass,
        })
    }
}

#[derive(Debug, Serialize)]
pub struct Cue {
    pub start: f64,
    pub end: f64,
    pub text: String,
}

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Window {
    pub start_seconds: Option<f64>,
    pub end_seconds: Option<f64>,
    pub cues: Vec<Cue>,
}

pub struct CaptionIndex {
    pub tracks: Vec<TextTrack>,
    pub positions: Vec<(f64, u64)>,
    pub scale: f64,
    pub origin: f64,
}

// The callback reads at most one verified piece at a time. Limit both
// page faults and element count even for corrupted or adversarial files.
struct Reader<F> {
    read: F,
    page: [u8; 8192],
    offset: u64,
    len: usize,
    pages_left: usize,
}

impl<F: FnMut(u64, &mut [u8]) -> usize> Reader<F> {
    fn exact(&mut self, mut offset: u64, mut dest: &mut [u8]) -> Option<()> {
        while !dest.is_empty() {
            if offset < self.offset || offset - self.offset >= self.len as u64 {
                self.pages_left = self.pages_left.checked_sub(1)?;
                self.len = (self.read)(offset, &mut self.page);
                self.offset = offset;
                if self.len == 0 {
                    return None;
                }
            }
            let available = &self.page[(offset - self.offset) as usize..self.len];
            let n = available.len().min(dest.len());
            dest[..n].copy_from_slice(&available[..n]);
            dest = &mut dest[n..];
            offset = offset.checked_add(n as u64)?;
        }
        Some(())
    }
}

impl CaptionIndex {
    pub fn window(
        &self,
        track: &TextTrack,
        position: f64,
        file_len: u64,
        read: impl FnMut(u64, &mut [u8]) -> usize,
    ) -> Window {
        let mut reader = Reader {
            read,
            page: [0; 8192],
            offset: 0,
            len: 0,
            pages_left: 3072,
        };
        let mut result = Window::default();
        let first = self
            .positions
            .partition_point(|&(t, _)| t <= position + self.origin - LOOK_BEHIND)
            .saturating_sub(1);
        let mut next = 0;
        let mut budget = 24_000;
        let mut text_bytes = 0;
        let mut group = Vec::new();
        // On a seek, pieces immediately before the new position can be
        // missing. Try the next indexed cluster without crossing a hole
        // in the reported continuous coverage.
        for &(time, start) in self.positions.iter().skip(first).take(96) {
            if time > position + self.origin + LOOK_AHEAD || start >= file_len || start < next {
                continue;
            }
            if result.end_seconds.is_some_and(|end| end >= position) {
                break;
            }
            // An earlier island may contain dialogue that has already
            // finished. Keep only lines that can still span the gap.
            result.cues.retain(|cue| cue.end > position);
            result.start_seconds = None;
            result.end_seconds = None;
            let mut offset = start;
            let mut base = None;
            let mut limit = file_len;
            while offset < file_len
                && budget > 0
                && result.cues.len() < 256
                && text_bytes < 128 * 1024
            {
                budget -= 1;
                let mut header = [0u8; 12];
                let n = (file_len - offset).min(header.len() as u64) as usize;
                if reader.exact(offset, &mut header[..n]).is_none() {
                    break;
                }
                let Ok(Some((element, _))) = parse_header(&header[..n], offset) else {
                    break;
                };
                let data = element.data_start;
                let Some(end) = data.checked_add(element.size.unwrap_or(file_len - data)) else {
                    break;
                };
                if end > file_len {
                    break;
                }
                if element.id == CLUSTER {
                    limit = end;
                    base = None;
                    offset = data;
                    next = offset;
                    continue;
                }
                if end > limit || element.size.is_none() {
                    break;
                }
                let size = (end - data).min(MAX_BLOCK as u64 + 1) as usize;
                let mut small = [0u8; 12];
                let observed = match element.id {
                    CLUSTER_TIMESTAMP if size <= 8 => {
                        if reader.exact(data, &mut small[..size]).is_none() {
                            break;
                        }
                        let ticks = read_uint(&small[..size]);
                        base = Some(ticks);
                        Some(ticks as f64 * self.scale - self.origin)
                    }
                    SIMPLE_BLOCK if base.is_some() => {
                        let len = size.min(small.len());
                        if reader.exact(data, &mut small[..len]).is_none() {
                            break;
                        }
                        block_header(&small[..len]).map(|(_, relative)| {
                            (base.unwrap() as f64 + f64::from(relative)) * self.scale - self.origin
                        })
                    }
                    BLOCK_GROUP if size <= MAX_BLOCK && base.is_some() => {
                        group.resize(size, 0);
                        if reader.exact(data, &mut group).is_none() {
                            break;
                        }
                        if let Some(cue) = self.cue(&group, base.unwrap(), track) {
                            text_bytes += cue.text.len();
                            result.cues.push(cue);
                        }
                        None
                    }
                    _ => None,
                };
                if let Some(seconds) = observed {
                    result.start_seconds.get_or_insert(seconds.max(0.0));
                    result.end_seconds = Some(result.end_seconds.unwrap_or(0.0).max(seconds));
                    if seconds >= position + LOOK_AHEAD {
                        break;
                    }
                }
                offset = end;
                next = offset;
            }
        }
        result
            .cues
            .sort_by(|a, b| a.start.total_cmp(&b.start).then(b.end.total_cmp(&a.end)));
        result
    }

    fn cue(&self, group: &[u8], base: u64, track: &TextTrack) -> Option<Cue> {
        let mut block = None;
        let mut duration = None;
        for child in children(group) {
            let (id, value) = child.ok()?;
            match id {
                BLOCK => block = Some(value),
                BLOCK_DURATION => duration = Some(read_uint(value) as f64 * self.scale),
                _ => {}
            }
        }
        let block = block?;
        let (number, relative) = block_header(block)?;
        let (_, used) = read_size(block).ok()??;
        if number != u64::from(track.number) || block.get(used + 2)? & 0x06 != 0 {
            return None;
        }
        let start = (base as f64 + f64::from(relative)) * self.scale - self.origin;
        let duration = duration.filter(|v| *v > 0.0 && *v <= 300.0)?;
        let text = std::str::from_utf8(block.get(used + 3..)?)
            .ok()?
            .trim_end_matches('\0');
        // Matroska stores ASS as ReadOrder,Layer,Style,Name,MarginL,
        // MarginR,MarginV,Effect,Text. Text itself can contain commas.
        let text = if track.ass {
            text.splitn(9, ',').nth(8)?
        } else {
            text
        };
        if text.trim().is_empty() {
            return None;
        }
        Some(Cue {
            start,
            end: start + duration,
            text: text.to_owned(),
        })
    }
}
