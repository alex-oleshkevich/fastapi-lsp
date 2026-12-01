use tower_lsp_server::ls_types::Position;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Encoding {
    Utf8,
    Utf16,
}

impl Encoding {
    #[allow(dead_code)]
    pub fn from_str(s: &str) -> Self {
        if s == "utf-8" {
            Encoding::Utf8
        } else {
            Encoding::Utf16
        }
    }
}

/// Line start offsets of a source buffer, built once for O(log n) offset lookups.
struct Starts {
    starts: Vec<usize>,
    ascii: bool,
}

impl Starts {
    fn new(src: &[u8]) -> Self {
        let mut starts = vec![0];
        starts.extend(
            src.iter()
                .enumerate()
                .filter(|&(_, &b)| b == b'\n')
                .map(|(i, _)| i + 1),
        );
        Self {
            starts,
            ascii: src.is_ascii(),
        }
    }

    /// Line number and start offset for `offset` (already clamped to `src.len()`).
    fn line_of(&self, offset: usize) -> (usize, usize) {
        let line = self
            .starts
            .partition_point(|&s| s <= offset)
            .saturating_sub(1);
        (line, self.starts.get(line).copied().unwrap_or(0))
    }

    /// True when the line found for `offset` really starts after a newline (or at 0)
    /// and contains no newline before `offset` — i.e. the index still matches `src`.
    fn consistent(&self, src: &[u8], offset: usize) -> bool {
        let off = offset.min(src.len());
        let (_, ls) = self.line_of(off);
        ls <= off
            && self.starts.last().is_none_or(|&l| l <= src.len())
            && (ls == 0 || src.get(ls - 1) == Some(&b'\n'))
            && !src[ls..off].contains(&b'\n')
            && (!self.ascii || src[ls..off].is_ascii())
    }

    fn position(&self, src: &[u8], offset: usize, enc: Encoding) -> Position {
        let off = offset.min(src.len());
        let (line, ls) = self.line_of(off);
        let after_newline = &src[ls..off];
        let character = match enc {
            Encoding::Utf8 => after_newline.len() as u32,
            Encoding::Utf16 if self.ascii => after_newline.len() as u32,
            Encoding::Utf16 => {
                let s = std::str::from_utf8(after_newline).unwrap_or("");
                s.encode_utf16().count() as u32
            }
        };
        Position::new(line as u32, character)
    }
}

/// Byte-offset → Position converter over one source buffer. Build once, query many times.
#[allow(dead_code)]
pub struct LineIndex<'a> {
    src: &'a [u8],
    starts: Starts,
}

#[allow(dead_code)]
impl<'a> LineIndex<'a> {
    pub fn new(src: &'a [u8]) -> Self {
        Self {
            src,
            starts: Starts::new(src),
        }
    }

    pub fn position(&self, offset: usize, enc: Encoding) -> Position {
        self.starts.position(self.src, offset, enc)
    }
}

struct CacheEntry {
    ptr: usize,
    len: usize,
    checksum: u64,
    starts: Starts,
}

thread_local! {
    static CACHE: std::cell::RefCell<Option<CacheEntry>> = const { std::cell::RefCell::new(None) };
}

/// FNV-1a over the first and last 64 bytes (whole buffer when short).
fn checksum(src: &[u8]) -> u64 {
    let mut h = 0xcbf29ce484222325u64;
    let mut feed = |bytes: &[u8]| {
        for &b in bytes {
            h = (h ^ u64::from(b)).wrapping_mul(0x100000001b3);
        }
    };
    if src.len() <= 128 {
        feed(src);
    } else {
        feed(&src[..64]);
        feed(&src[src.len() - 64..]);
    }
    h
}

/// Convert a byte offset in `src` to an LSP Position using the negotiated encoding.
///
/// Callers typically convert many offsets of the same buffer; the line index of the last
/// buffer is cached per thread and revalidated on every call (pointer, length, edge
/// checksum, and local line consistency), rebuilding whenever anything disagrees.
pub fn offset_to_position(src: &[u8], offset: usize, enc: Encoding) -> Position {
    CACHE.with(|cell| {
        let mut cache = cell.borrow_mut();
        let ptr = src.as_ptr() as usize;
        let sum = checksum(src);
        if let Some(e) = cache.as_ref()
            && e.ptr == ptr
            && e.len == src.len()
            && e.checksum == sum
            && e.starts.consistent(src, offset)
        {
            return e.starts.position(src, offset, enc);
        }
        let starts = Starts::new(src);
        let pos = starts.position(src, offset, enc);
        *cache = Some(CacheEntry {
            ptr,
            len: src.len(),
            checksum: sum,
            starts,
        });
        pos
    })
}

/// Convert an LSP Position to a byte offset in `src` using the negotiated encoding.
/// An over-long `character` clamps to the end of its line (excluding the `\n`).
pub fn position_to_offset(src: &[u8], pos: Position, enc: Encoding) -> usize {
    let mut line_start = 0;
    for _ in 0..pos.line {
        match src[line_start..].iter().position(|&b| b == b'\n') {
            Some(i) => line_start += i + 1,
            // pos.line >= number of lines: clamp to end
            None => return src.len(),
        }
    }
    let rest = &src[line_start..];
    let line_len = rest.iter().position(|&b| b == b'\n').unwrap_or(rest.len());
    line_start + char_to_byte(&rest[..line_len], pos.character, enc)
}

fn char_to_byte(line_bytes: &[u8], character: u32, enc: Encoding) -> usize {
    match enc {
        Encoding::Utf8 => {
            let Ok(s) = std::str::from_utf8(line_bytes) else {
                // Invalid UTF-8 (shouldn't happen for Rust Strings): clamp to byte length
                return (character as usize).min(line_bytes.len());
            };
            // Snap backward to codepoint start — backward preserves the codepoint the
            // client pointed into; forward would silently skip it
            let mut i = (character as usize).min(s.len());
            while i > 0 && !s.is_char_boundary(i) {
                i -= 1;
            }
            i
        }
        Encoding::Utf16 => {
            let s = std::str::from_utf8(line_bytes).unwrap_or("");
            let mut utf16 = 0u32;
            for (i, c) in s.char_indices() {
                if utf16 >= character {
                    return i;
                }
                utf16 += c.len_utf16() as u32;
            }
            s.len()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii_roundtrip() {
        let src = b"hello\nworld\n";
        let pos = Position::new(1, 3);
        let off = position_to_offset(src, pos, Encoding::Utf8);
        assert_eq!(off, 9); // 'l' in "world"
        assert_eq!(offset_to_position(src, off, Encoding::Utf8), pos);
    }

    #[test]
    fn utf16_surrogate_pair() {
        // U+1F600 (emoji) encodes as 2 UTF-16 code units
        let src = "a\u{1F600}b".as_bytes();
        // In UTF-16 encoding: 'a'=0, emoji=1+2=3, 'b'=3
        let pos_b_utf16 = Position::new(0, 3);
        let off = position_to_offset(src, pos_b_utf16, Encoding::Utf16);
        // "a\u{1F600}" = 1 + 4 = 5 bytes, so 'b' is at byte 5
        assert_eq!(off, 5);
    }

    #[test]
    fn utf8_emoji() {
        // U+1F600 = 4 bytes in UTF-8
        let src = "a\u{1F600}b".as_bytes();
        // UTF-8 character position: 'b' is at char offset 2 (0-indexed)
        // but Position.character is byte offset in UTF-8 mode
        let pos_b = Position::new(0, 5); // 'a'=1 byte, emoji=4 bytes, total=5
        let off = position_to_offset(src, pos_b, Encoding::Utf8);
        assert_eq!(off, 5);
    }

    #[test]
    fn utf8_mid_codepoint_snaps_to_boundary() {
        // "a\u{1F600}b": byte layout = [0x61, 0xF0, 0x9F, 0x98, 0x80, 0x62]
        // Bytes 2, 3, 4 are continuation bytes inside the emoji.
        // A cursor at byte 2, 3, or 4 should snap backward to byte 1 (start of emoji).
        let src = "a\u{1F600}b".as_bytes();
        for mid in 2u32..=4u32 {
            let off = position_to_offset(src, Position::new(0, mid), Encoding::Utf8);
            assert_eq!(off, 1, "byte {mid} should snap to emoji start (byte 1)");
            // Verify the returned offset is actually a char boundary
            let text = std::str::from_utf8(src).unwrap();
            assert!(
                text.is_char_boundary(off),
                "offset {off} must be a char boundary"
            );
        }
    }

    #[test]
    fn utf8_mid_codepoint_at_byte_zero_snaps_to_zero() {
        // Emoji at byte 0 — the while loop's i>0 guard must stop at 0, not underflow
        let src = "\u{1F600}x".as_bytes();
        for mid in 1u32..=3u32 {
            let off = position_to_offset(src, Position::new(0, mid), Encoding::Utf8);
            assert_eq!(off, 0, "byte {mid} inside emoji-at-0 should snap to 0");
        }
    }

    #[test]
    fn inverted_range_does_not_panic() {
        // After sorting start/end in server.rs, position_to_offset must return
        // values that, when min/max-ed, produce a valid replace_range call.
        let src = "hello world".as_bytes();
        let start = position_to_offset(src, Position::new(0, 8), Encoding::Utf8);
        let end = position_to_offset(src, Position::new(0, 3), Encoding::Utf8);
        // Simulate the guard added in server.rs
        let (s, e) = (start.min(end), start.max(end));
        let mut text = "hello world".to_string();
        text.replace_range(s..e, "X"); // must not panic
        assert_eq!(text, "helXrld"); // replaced "lo wo"
    }
}

#[cfg(test)]
mod index_tests {
    use super::*;

    /// The original linear implementation, kept as the reference oracle.
    fn reference(src: &[u8], offset: usize, enc: Encoding) -> Position {
        let slice = &src[..offset.min(src.len())];
        let mut line = 0u32;
        let mut last_newline = 0;
        for (i, &b) in slice.iter().enumerate() {
            if b == b'\n' {
                line += 1;
                last_newline = i + 1;
            }
        }
        let after = &slice[last_newline..];
        let character = match enc {
            Encoding::Utf8 => after.len() as u32,
            Encoding::Utf16 => std::str::from_utf8(after)
                .unwrap_or("")
                .encode_utf16()
                .count() as u32,
        };
        Position::new(line, character)
    }

    const SAMPLES: &[&str] = &[
        "",
        "\n",
        "abc",
        "abc\n",
        "a\n\nb\n",
        "é = '😀'\nx = 1\n",
        "😀😀\né\n\n😀",
        "line1\r\nline2\r\n",
    ];

    #[test]
    fn line_index_matches_linear_reference() {
        for s in SAMPLES {
            let src = s.as_bytes();
            let idx = LineIndex::new(src);
            for off in 0..=src.len() + 2 {
                for enc in [Encoding::Utf8, Encoding::Utf16] {
                    let want = reference(src, off, enc);
                    assert_eq!(idx.position(off, enc), want, "{s:?} @{off} {enc:?}");
                    assert_eq!(offset_to_position(src, off, enc), want, "{s:?} @{off}");
                }
            }
        }
    }

    #[test]
    fn cached_conversion_survives_same_length_edit_in_place() {
        let mut buf = b"ab\ncd\nef\n".to_vec();
        assert_eq!(
            offset_to_position(&buf, 7, Encoding::Utf8),
            Position::new(2, 1)
        );
        buf[2] = b'x'; // newline removed, same ptr and len
        buf[3] = b'\n';
        assert_eq!(
            offset_to_position(&buf, 7, Encoding::Utf8),
            reference(&buf, 7, Encoding::Utf8)
        );
    }

    #[test]
    fn overlong_character_clamps_to_line_end() {
        let src = b"ab\ncd\n";
        for enc in [Encoding::Utf8, Encoding::Utf16] {
            assert_eq!(position_to_offset(src, Position::new(0, 999), enc), 2);
            assert_eq!(position_to_offset(src, Position::new(1, 999), enc), 5);
            assert_eq!(position_to_offset(src, Position::new(9, 0), enc), src.len());
        }
    }

    #[test]
    fn multibyte_lines_convert_in_both_encodings() {
        let src = "é😀x\nq".as_bytes();
        // é=2 bytes/1 unit, 😀=4 bytes/2 units; x at byte 6
        assert_eq!(
            offset_to_position(src, 6, Encoding::Utf8),
            Position::new(0, 6)
        );
        assert_eq!(
            offset_to_position(src, 6, Encoding::Utf16),
            Position::new(0, 3)
        );
        assert_eq!(
            position_to_offset(src, Position::new(0, 3), Encoding::Utf16),
            6
        );
        assert_eq!(
            position_to_offset(src, Position::new(0, 6), Encoding::Utf8),
            6
        );
        assert_eq!(
            position_to_offset(src, Position::new(1, 0), Encoding::Utf16),
            8
        );
    }
}
