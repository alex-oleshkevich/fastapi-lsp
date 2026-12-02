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

    fn position(&self, src: &[u8], offset: usize, enc: Encoding) -> Position {
        let off = offset.min(src.len());
        let (line, ls) = self.line_of(off);
        Position::new(line as u32, character(&src[ls..off], enc, self.ascii))
    }
}

/// Column of the end of `after_newline` (the bytes between a line start and the offset).
fn character(after_newline: &[u8], enc: Encoding, ascii: bool) -> u32 {
    match enc {
        Encoding::Utf8 => after_newline.len() as u32,
        Encoding::Utf16 if ascii => after_newline.len() as u32,
        Encoding::Utf16 => {
            let s = std::str::from_utf8(after_newline).unwrap_or("");
            s.encode_utf16().count() as u32
        }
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

/// Line index of a buffer that is borrowed for the whole lifetime of a `with_line_index`
/// scope. Identified by address and length only, which is sound because the buffer cannot
/// be mutated or freed while the scope borrows it: any slice with the same address and length
/// views the very same unchanged bytes.
struct ScopedIndex {
    ptr: usize,
    len: usize,
    starts: Starts,
}

thread_local! {
    static SCOPED: std::cell::RefCell<Vec<ScopedIndex>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Run `f` with a line index of `src` installed for this thread, so every
/// `offset_to_position(src, ..)` inside `f` is an O(log n) lookup. Scopes nest; the index is
/// removed when `f` returns or unwinds. Use around bulk conversions of one buffer (fact
/// extraction); outside a scope conversions scan the buffer.
pub fn with_line_index<R>(src: &[u8], f: impl FnOnce() -> R) -> R {
    struct Pop;
    impl Drop for Pop {
        fn drop(&mut self) {
            SCOPED.with(|s| {
                s.borrow_mut().pop();
            });
        }
    }
    SCOPED.with(|s| {
        s.borrow_mut().push(ScopedIndex {
            ptr: src.as_ptr() as usize,
            len: src.len(),
            starts: Starts::new(src),
        });
    });
    let _pop = Pop;
    f()
}

/// Convert a byte offset in `src` to an LSP Position using the negotiated encoding.
/// O(log n) inside a `with_line_index(src, ..)` scope, otherwise a scan up to `offset`.
pub fn offset_to_position(src: &[u8], offset: usize, enc: Encoding) -> Position {
    let (ptr, len) = (src.as_ptr() as usize, src.len());
    let scoped = SCOPED.with(|s| {
        s.borrow()
            .iter()
            .rev()
            .find(|e| e.ptr == ptr && e.len == len)
            .map(|e| e.starts.position(src, offset, enc))
    });
    scoped.unwrap_or_else(|| {
        let slice = &src[..offset.min(src.len())];
        let ls = slice.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
        let line = slice[..ls].iter().filter(|&&b| b == b'\n').count();
        Position::new(line as u32, character(&slice[ls..], enc, false))
    })
}

/// Convert an LSP Position to a byte offset in `src` using the negotiated encoding.
/// An over-long `character` clamps to the end of its line, before the `\n` or `\r\n` line
/// ending (F4S-10).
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
    let mut line_len = rest.iter().position(|&b| b == b'\n').unwrap_or(rest.len());
    if line_len > 0 && rest[line_len - 1] == b'\r' {
        line_len -= 1;
    }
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
            // Snap backward like the UTF-8 branch: a position inside a surrogate pair names
            // the character the pair encodes (F4S-11).
            let mut utf16 = 0u32;
            for (i, c) in s.char_indices() {
                utf16 += c.len_utf16() as u32;
                if utf16 > character {
                    return i;
                }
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
                    let scoped = with_line_index(src, || offset_to_position(src, off, enc));
                    assert_eq!(scoped, want, "scoped {s:?} @{off} {enc:?}");
                }
            }
        }
    }

    /// H2: a same-length in-place edit that joins two lines keeps the buffer address, length
    /// and both 64-byte edges. A conversion after the edit must see the new line structure.
    #[test]
    fn same_length_line_join_in_place_is_not_served_stale() {
        let head = "#".repeat(80);
        let tail = "x".repeat(80);
        let mut buf = format!("{head}\na = 1\nb = 2\nc = 3\n{tail}").into_bytes();
        let probe = buf.len() - tail.len(); // start of the tail line
        let fresh = |b: &[u8]| reference(b, probe, Encoding::Utf16);
        // Warm every conversion path on the original buffer.
        let before = with_line_index(&buf, || offset_to_position(&buf, probe, Encoding::Utf16));
        assert_eq!(before, fresh(&buf));
        assert_eq!(offset_to_position(&buf, probe, Encoding::Utf16), before);
        let ptr = buf.as_ptr();

        let nl = buf.iter().position(|&b| b == b'\n').unwrap() + 6; // newline after "a = 1"
        assert_eq!(buf[nl], b'\n');
        buf[nl] = b';'; // join "a = 1" and "b = 2" in place
        assert_eq!(buf.as_ptr(), ptr, "edit must happen in place");

        let joined = fresh(&buf);
        assert_eq!(joined.line, before.line - 1);
        assert_eq!(offset_to_position(&buf, probe, Encoding::Utf16), joined);
        assert_eq!(
            with_line_index(&buf, || offset_to_position(&buf, probe, Encoding::Utf16)),
            joined
        );
    }

    #[test]
    fn scopes_nest_and_only_serve_their_own_buffer() {
        let outer = b"a\nb\nc\n".to_vec();
        let inner = b"x\ny\n".to_vec();
        with_line_index(&outer, || {
            with_line_index(&inner, || {
                assert_eq!(
                    offset_to_position(&outer, 4, Encoding::Utf8),
                    Position::new(2, 0)
                );
                assert_eq!(
                    offset_to_position(&inner, 2, Encoding::Utf8),
                    Position::new(1, 0)
                );
                // A prefix shares the address but not the length: not served from the index.
                assert_eq!(
                    offset_to_position(&outer[..3], 3, Encoding::Utf8),
                    Position::new(1, 1)
                );
            });
            assert_eq!(
                offset_to_position(&outer, 2, Encoding::Utf8),
                Position::new(1, 0)
            );
        });
        // The scope is gone after a panic inside it.
        let r = std::panic::catch_unwind(|| with_line_index(&outer, || panic!("boom")));
        assert!(r.is_err());
        SCOPED.with(|s| assert!(s.borrow().is_empty()));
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

    /// F4S-10: on a CRLF line an over-long character stops before the `\r`, so an edit range
    /// ending past the visible line keeps the line ending intact.
    #[test]
    fn overlong_character_clamps_before_crlf() {
        let src = b"ab\r\ncd\r\nef";
        for enc in [Encoding::Utf8, Encoding::Utf16] {
            assert_eq!(position_to_offset(src, Position::new(0, 999), enc), 2);
            assert_eq!(position_to_offset(src, Position::new(1, 999), enc), 6);
            assert_eq!(
                position_to_offset(src, Position::new(2, 999), enc),
                src.len()
            );
            // In-range characters are unchanged.
            assert_eq!(position_to_offset(src, Position::new(1, 1), enc), 5);
        }
    }

    /// F4S-11: a UTF-16 position inside a surrogate pair snaps back to the start of the
    /// character, as a mid-codepoint UTF-8 position does.
    #[test]
    fn utf16_inside_surrogate_pair_snaps_backward() {
        let src = "a\u{1F600}b".as_bytes();
        let utf16 = |c| position_to_offset(src, Position::new(0, c), Encoding::Utf16);
        let utf8 = |c| position_to_offset(src, Position::new(0, c), Encoding::Utf8);
        assert_eq!(utf16(1), 1);
        assert_eq!(utf16(2), 1, "inside the pair → emoji start");
        assert_eq!(
            utf16(2),
            utf8(3),
            "both encodings agree on mid-character positions"
        );
        assert_eq!(utf16(3), 5);
        assert_eq!(utf16(4), 6);
        // Emoji at the line start: the snap stops at 0.
        let src = "\u{1F600}x".as_bytes();
        assert_eq!(
            position_to_offset(src, Position::new(0, 1), Encoding::Utf16),
            0
        );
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
