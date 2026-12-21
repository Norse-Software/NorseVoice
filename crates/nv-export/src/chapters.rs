//! Chapter metadata helpers: YouTube timestamps, ID3v2 (`CTOC` + `CHAP`) for MP3, and
//! `FFMETADATA1` for M4A/AAC.

use nv_record::EditList;

/// One chapter boundary in edited playback coordinates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChapterMark {
    /// Display title for the chapter (never blank).
    pub title: String,
    /// Inclusive start frame in the exported audio (0-based).
    pub start_frame: u64,
    /// Exclusive end frame in the exported audio.
    pub end_frame: u64,
    /// Inclusive start time in milliseconds.
    pub start_ms: u64,
    /// Exclusive end time in milliseconds.
    pub end_ms: u64,
}

fn frames_to_ms(frames: u64, rate: u32) -> u64 {
    if rate == 0 {
        return 0;
    }
    ((u128::from(frames) * 1000 + u128::from(rate) / 2) / u128::from(rate)) as u64
}

fn clean_single_line(text: &str) -> String {
    text.chars()
        .map(|c| {
            if matches!(c, '\r' | '\n' | '\t') {
                ' '
            } else {
                c
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Extract non-empty chapters from `edits` in edited playback coordinates.
///
/// Returns an empty list when the edit list has no explicit part boundaries (`edits.state().parts`
/// is empty) or when `rate == 0` / `total_frames == 0`. When `range` (`[from, to)` in edited
/// frames) is `Some`, chapters are clipped and shifted relative to `range.0`.
pub fn chapters_from_edits(
    edits: &EditList,
    total_frames: u64,
    rate: u32,
    range: Option<(u64, u64)>,
) -> Vec<ChapterMark> {
    if edits.state().parts.is_empty() || rate == 0 || total_frames == 0 {
        return Vec::new();
    }
    let edited_total = edits.edited_len(total_frames);
    let (ed_lo, ed_hi) = match range {
        Some((lo, hi)) => (lo.min(edited_total), hi.min(edited_total)),
        None => (0, edited_total),
    };
    if ed_hi <= ed_lo {
        return Vec::new();
    }

    // Each chapter in edited time, in play order (a chapter read again later in the take plays
    // in its place, D17.37).
    let spans: Vec<(u64, u64, String)> = if edits.state().reordered() {
        let mut at = 0;
        edits
            .state()
            .chapter_kept_in(0, edited_total, total_frames)
            .into_iter()
            .map(|(name, kept)| {
                let len: u64 = kept.iter().map(|r| r.end - r.start).sum();
                at += len;
                (at - len, at, name)
            })
            .collect()
    } else {
        let starts = edits.part_starts(total_frames);
        starts
            .iter()
            .enumerate()
            .map(|(i, (from_raw, name))| {
                let to_raw = starts.get(i + 1).map_or(total_frames, |s| s.0);
                (edits.out(*from_raw), edits.out(to_raw), name.clone())
            })
            .collect()
    };
    let mut out = Vec::new();
    for (part_ed_from, part_ed_to, raw_name) in &spans {
        let (part_ed_from, part_ed_to) = (*part_ed_from, *part_ed_to);
        let lo = part_ed_from.max(ed_lo);
        let hi = part_ed_to.min(ed_hi);
        if hi <= lo {
            continue;
        }
        let start_frame = lo - ed_lo;
        let end_frame = hi - ed_lo;
        let start_ms = frames_to_ms(start_frame, rate);
        let end_ms = frames_to_ms(end_frame, rate).max(start_ms + 1);
        let cleaned = clean_single_line(raw_name);
        let title = if cleaned.is_empty() {
            format!("Chapter {}", out.len() + 1)
        } else {
            cleaned
        };
        out.push(ChapterMark {
            title,
            start_frame,
            end_frame,
            start_ms,
            end_ms,
        });
    }
    out
}

/// Format seconds as `MM:SS` (`H:MM:SS` when `secs >= 3600`) for YouTube chapter timestamps.
pub fn format_youtube_timestamp(secs: u64) -> String {
    if secs >= 3600 {
        format!("{}:{:02}:{:02}", secs / 3600, (secs % 3600) / 60, secs % 60)
    } else {
        format!("{:02}:{:02}", secs / 60, secs % 60)
    }
}

/// Format chapters as YouTube-ready timestamp lines (`00:00 Intro`, `H:MM:SS Topic` >= 1 hour).
pub fn format_youtube_timestamps(chapters: &[ChapterMark], rate: u32) -> String {
    if chapters.is_empty() || rate == 0 {
        return String::new();
    }
    let mut out = String::new();
    for c in chapters {
        let secs = (c.start_frame as f64 / f64::from(rate)).round() as u64;
        let title = clean_single_line(&c.title);
        let title = if title.is_empty() {
            "Chapter".to_owned()
        } else {
            title
        };
        out.push_str(&format!("{} {title}\n", format_youtube_timestamp(secs)));
    }
    out
}

/// Encode a 28-bit synchsafe integer (4 bytes, 7 bits per byte).
fn synchsafe_u32(n: u32) -> [u8; 4] {
    [
        ((n >> 21) & 0x7F) as u8,
        ((n >> 14) & 0x7F) as u8,
        ((n >> 7) & 0x7F) as u8,
        (n & 0x7F) as u8,
    ]
}

fn decode_synchsafe_u32(b: [u8; 4]) -> Result<u32, String> {
    if b.iter().any(|&x| x & 0x80 != 0) {
        return Err("invalid synchsafe integer (high bit set)".into());
    }
    Ok(((u32::from(b[0])) << 21)
        | ((u32::from(b[1])) << 14)
        | ((u32::from(b[2])) << 7)
        | u32::from(b[3]))
}

fn push_id3v24_frame(out: &mut Vec<u8>, id: &[u8; 4], payload: &[u8]) {
    out.extend_from_slice(id);
    out.extend_from_slice(&synchsafe_u32(payload.len() as u32));
    out.extend_from_slice(&[0x00, 0x00]);
    out.extend_from_slice(payload);
}

/// Build an ID3v2.4 tag containing a top-level ordered `CTOC` frame and `CHAP` frames with UTF-8
/// `TIT2` titles.
///
/// Returns an empty `Vec` when `chapters` is empty.
pub fn build_id3v2_chapters_tag(chapters: &[ChapterMark]) -> Vec<u8> {
    if chapters.is_empty() {
        return Vec::new();
    }
    let count = chapters.len().min(u8::MAX as usize);
    let mut frames = Vec::new();

    // 1. CTOC frame ("toc", top-level | ordered = 0x03).
    let mut ctoc = Vec::new();
    ctoc.extend_from_slice(b"toc\0");
    ctoc.push(0x03);
    ctoc.push(count as u8);
    for i in 0..count {
        ctoc.extend_from_slice(format!("chp{}\0", i + 1).as_bytes());
    }
    push_id3v24_frame(&mut frames, b"CTOC", &ctoc);

    // 2. CHAP frames with embedded TIT2 UTF-8 title frame.
    for (i, ch) in chapters[..count].iter().enumerate() {
        let mut chap = Vec::new();
        chap.extend_from_slice(format!("chp{}\0", i + 1).as_bytes());
        let start_ms = ch.start_ms.min(u64::from(u32::MAX)) as u32;
        let end_ms = ch.end_ms.min(u64::from(u32::MAX)) as u32;
        chap.extend_from_slice(&start_ms.to_be_bytes());
        chap.extend_from_slice(&end_ms.to_be_bytes());
        chap.extend_from_slice(&0xFFFF_FFFFu32.to_be_bytes());
        chap.extend_from_slice(&0xFFFF_FFFFu32.to_be_bytes());

        let title = clean_single_line(&ch.title);
        let mut tit2 = Vec::with_capacity(1 + title.len());
        tit2.push(0x03); // ID3v2.4 UTF-8
        tit2.extend_from_slice(title.as_bytes());
        push_id3v24_frame(&mut chap, b"TIT2", &tit2);

        push_id3v24_frame(&mut frames, b"CHAP", &chap);
    }

    let mut tag = Vec::with_capacity(10 + frames.len());
    tag.extend_from_slice(b"ID3");
    tag.push(4); // ID3v2.4
    tag.push(0); // revision 0
    tag.push(0); // flags
    tag.extend_from_slice(&synchsafe_u32(frames.len() as u32));
    tag.extend_from_slice(&frames);
    tag
}

/// Parsed summary of an ID3v2.4 chapter tag produced by [`build_id3v2_chapters_tag`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedId3Chapters {
    /// Element IDs listed in the top-level `CTOC` frame.
    pub toc_entries: Vec<String>,
    /// Parsed `CHAP` frames: `(element_id, start_ms, end_ms, title)`.
    pub chapters: Vec<(String, u32, u32, String)>,
}

/// Parse an ID3v2.4 tag header, `CTOC`, and `CHAP` frames (for verification and tests).
pub fn parse_id3v2_chapters(data: &[u8]) -> Result<ParsedId3Chapters, String> {
    if data.len() < 10 || &data[..3] != b"ID3" {
        return Err("missing ID3 header".into());
    }
    let version = data[3];
    if version != 3 && version != 4 {
        return Err(format!("unsupported ID3v2.{version}"));
    }
    let tag_len = decode_synchsafe_u32([data[6], data[7], data[8], data[9]])? as usize;
    if data.len() < 10 + tag_len {
        return Err("truncated ID3v2 tag".into());
    }

    let frame_size = |b: [u8; 4]| -> Result<usize, String> {
        if version == 4 {
            decode_synchsafe_u32(b).map(|v| v as usize)
        } else {
            Ok(u32::from_be_bytes(b) as usize)
        }
    };

    let mut pos = 10usize;
    let end = 10 + tag_len;
    let mut toc_entries = Vec::new();
    let mut chapters = Vec::new();

    while pos + 10 <= end {
        if data[pos..pos + 4] == [0, 0, 0, 0] {
            break; // padding
        }
        let id = &data[pos..pos + 4];
        let sz = frame_size([data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]])?;
        pos += 10;
        if pos + sz > end {
            return Err("truncated ID3v2 frame".into());
        }
        let payload = &data[pos..pos + sz];
        pos += sz;

        if id == b"CTOC" {
            let Some(nul) = payload.iter().position(|&b| b == 0) else {
                return Err("CTOC missing element id terminator".into());
            };
            if payload.len() < nul + 3 {
                return Err("CTOC truncated".into());
            }
            let count = payload[nul + 2] as usize;
            let mut cur = nul + 3;
            for _ in 0..count {
                let Some(rel_nul) = payload[cur..].iter().position(|&b| b == 0) else {
                    return Err("CTOC child element id missing terminator".into());
                };
                toc_entries
                    .push(String::from_utf8_lossy(&payload[cur..cur + rel_nul]).into_owned());
                cur += rel_nul + 1;
            }
        } else if id == b"CHAP" {
            let Some(nul) = payload.iter().position(|&b| b == 0) else {
                return Err("CHAP missing element id terminator".into());
            };
            if payload.len() < nul + 17 {
                return Err("CHAP truncated".into());
            }
            let elem_id = String::from_utf8_lossy(&payload[..nul]).into_owned();
            let base = nul + 1;
            let start_ms = u32::from_be_bytes(payload[base..base + 4].try_into().unwrap());
            let end_ms = u32::from_be_bytes(payload[base + 4..base + 8].try_into().unwrap());
            let mut sub = base + 16;
            let mut title = String::new();
            while sub + 10 <= payload.len() {
                let sub_id = &payload[sub..sub + 4];
                let sub_sz = frame_size([
                    payload[sub + 4],
                    payload[sub + 5],
                    payload[sub + 6],
                    payload[sub + 7],
                ])?;
                sub += 10;
                if sub + sub_sz > payload.len() {
                    return Err("truncated CHAP subframe".into());
                }
                let sub_payload = &payload[sub..sub + sub_sz];
                sub += sub_sz;
                if sub_id == b"TIT2" && !sub_payload.is_empty() {
                    title = decode_id3_text(sub_payload[0], &sub_payload[1..]);
                }
            }
            chapters.push((elem_id, start_ms, end_ms, title));
        }
    }

    Ok(ParsedId3Chapters {
        toc_entries,
        chapters,
    })
}

fn decode_id3_text(encoding: u8, bytes: &[u8]) -> String {
    match encoding {
        0 | 3 => {
            let trimmed = bytes.strip_suffix(b"\0").unwrap_or(bytes);
            String::from_utf8_lossy(trimmed).into_owned()
        }
        1 if bytes.len() >= 2 => {
            let le = bytes[0] == 0xFF && bytes[1] == 0xFE;
            let body = if (bytes[0] == 0xFF && bytes[1] == 0xFE)
                || (bytes[0] == 0xFE && bytes[1] == 0xFF)
            {
                &bytes[2..]
            } else {
                bytes
            };
            let units: Vec<u16> = body
                .as_chunks::<2>()
                .0
                .iter()
                .map(|&[a, b]| {
                    if le {
                        u16::from_le_bytes([a, b])
                    } else {
                        u16::from_be_bytes([a, b])
                    }
                })
                .take_while(|&u| u != 0)
                .collect();
            String::from_utf16_lossy(&units)
        }
        _ => String::from_utf8_lossy(bytes).into_owned(),
    }
}

fn escape_ffmetadata(value: &str) -> String {
    let single = clean_single_line(value);
    let mut out = String::with_capacity(single.len());
    for c in single.chars() {
        if matches!(c, '\\' | '=' | ';' | '#') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Format chapters as an FFmpeg `FFMETADATA1` metadata file (`TIMEBASE=1/1000`).
pub fn format_ffmetadata(chapters: &[ChapterMark]) -> String {
    let mut out = String::from(";FFMETADATA1\n");
    for ch in chapters {
        out.push_str("\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=");
        out.push_str(&ch.start_ms.to_string());
        out.push_str("\nEND=");
        out.push_str(&ch.end_ms.to_string());
        out.push_str("\ntitle=");
        out.push_str(&escape_ffmetadata(&ch.title));
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn youtube_timestamps_format_under_and_over_one_hour() {
        let ch = vec![
            ChapterMark {
                title: "Intro".into(),
                start_frame: 0,
                end_frame: 48_000 * 125,
                start_ms: 0,
                end_ms: 125_000,
            },
            ChapterMark {
                title: "Setup & Mic".into(),
                start_frame: 48_000 * 125,
                end_frame: 48_000 * 3665,
                start_ms: 125_000,
                end_ms: 3_665_000,
            },
            ChapterMark {
                title: "Deep\nDive".into(),
                start_frame: 48_000 * 3665,
                end_frame: 48_000 * 4000,
                start_ms: 3_665_000,
                end_ms: 4_000_000,
            },
        ];
        assert_eq!(
            format_youtube_timestamps(&ch, 48_000),
            "00:00 Intro\n02:05 Setup & Mic\n1:01:05 Deep Dive\n"
        );
    }

    #[test]
    fn id3v2_chapters_tag_round_trips_ctoc_and_chap_frames() {
        let ch = vec![
            ChapterMark {
                title: "Åpning".into(),
                start_frame: 0,
                end_frame: 48_000 * 30,
                start_ms: 0,
                end_ms: 30_000,
            },
            ChapterMark {
                title: "Main Topic — Part 2".into(),
                start_frame: 48_000 * 30,
                end_frame: 48_000 * 95,
                start_ms: 30_000,
                end_ms: 95_000,
            },
        ];
        let tag = build_id3v2_chapters_tag(&ch);
        assert_eq!(&tag[..6], b"ID3\x04\x00\x00");
        let parsed = parse_id3v2_chapters(&tag).unwrap();
        assert_eq!(parsed.toc_entries, ["chp1", "chp2"]);
        assert_eq!(
            parsed.chapters,
            [
                ("chp1".into(), 0, 30_000, "Åpning".into()),
                ("chp2".into(), 30_000, 95_000, "Main Topic — Part 2".into()),
            ]
        );
    }

    #[test]
    fn ffmetadata_escapes_special_characters() {
        let ch = vec![ChapterMark {
            title: "Part = 1; #intro \\ test".into(),
            start_frame: 0,
            end_frame: 48_000 * 10,
            start_ms: 0,
            end_ms: 10_000,
        }];
        let meta = format_ffmetadata(&ch);
        assert!(meta.starts_with(";FFMETADATA1\n"), "{meta}");
        assert!(
            meta.contains("TIMEBASE=1/1000\nSTART=0\nEND=10000\n"),
            "{meta}"
        );
        assert!(
            meta.contains("title=Part \\= 1\\; \\#intro \\\\ test\n"),
            "{meta}"
        );
    }
}
