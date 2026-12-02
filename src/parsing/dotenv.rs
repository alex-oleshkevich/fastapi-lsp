/// Parse `.env` file content into a list of key-value entries.
///
/// Handles:
///   - `KEY=value`
///   - `export KEY=value`
///   - `KEY="quoted value"` and `KEY='quoted value'`
///   - `# comment lines` and inline `# trailing comments` (outside quotes)
///   - Empty lines and whitespace-only lines
///   - Lines with no value (`KEY=`)
use tower_lsp_server::ls_types::{Position, Range, Uri};

use crate::state::{EnvEntry, Location};

#[derive(Debug, Clone)]
pub struct DotenvEntry {
    pub key: String,
    pub value: String,
    pub line: u32,
}

pub fn parse(src: &str, _uri: &Uri) -> Vec<DotenvEntry> {
    let lines: Vec<&str> = src.lines().collect();
    let mut entries = Vec::new();
    let mut idx = 0usize;
    while idx < lines.len() {
        let line_num = idx as u32;
        let trimmed = lines[idx].trim();
        idx += 1;

        // Skip blank lines and comments
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }

        // Strip optional `export ` prefix
        let rest = trimmed
            .strip_prefix("export ")
            .map(str::trim_start)
            .unwrap_or(trimmed);

        let eq_pos = match rest.find('=') {
            Some(p) => p,
            None => continue, // no `=` — skip
        };

        let key = rest[..eq_pos].trim().to_owned();
        if key.is_empty() || !is_valid_key(&key) {
            continue;
        }

        let raw_value = rest[eq_pos + 1..].trim();
        let value = match multiline_value(raw_value, &lines[idx..]) {
            Some((joined, consumed)) => {
                idx += consumed;
                strip_quotes_and_comment(&joined)
            }
            None => strip_quotes_and_comment(raw_value),
        };

        entries.push(DotenvEntry {
            key,
            value,
            line: line_num,
        });
    }
    entries
}

/// A quoted value whose closing quote is on a later line: the text through that line and
/// the number of following lines it spans. Lines inside it are value text, not entries.
/// `None` when the value is not quoted, closes on its own line, or never closes.
fn multiline_value(raw_value: &str, following: &[&str]) -> Option<(String, usize)> {
    let double = raw_value.starts_with('"');
    if !double && !raw_value.starts_with('\'') {
        return None;
    }
    if quote_closes(&raw_value[1..], double) {
        return None;
    }
    let mut joined = raw_value.to_owned();
    for (n, line) in following.iter().enumerate() {
        joined.push('\n');
        joined.push_str(line);
        if quote_closes(line, double) {
            return Some((joined, n + 1));
        }
    }
    None
}

/// Does `text` (value text after an opening quote, or a continuation line) contain the
/// closing quote? Backslash escapes are honoured inside double quotes only.
fn quote_closes(text: &str, double: bool) -> bool {
    if !double {
        return text.contains('\'');
    }
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                chars.next();
            }
            '"' => return true,
            _ => {}
        }
    }
    false
}

pub fn into_env_entries(entries: &[DotenvEntry], uri: &Uri) -> Vec<(String, EnvEntry)> {
    entries
        .iter()
        .map(|e| {
            let loc = Location {
                uri: uri.clone(),
                range: Range {
                    start: Position {
                        line: e.line,
                        character: 0,
                    },
                    end: Position {
                        line: e.line,
                        character: e.key.len() as u32,
                    },
                },
            };
            (
                e.key.clone(),
                EnvEntry {
                    value: e.value.clone(),
                    locations: vec![loc],
                    from_process_env: false,
                },
            )
        })
        .collect()
}

fn is_valid_key(key: &str) -> bool {
    key.bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.')
}

fn strip_quotes_and_comment(s: &str) -> String {
    if s.is_empty() {
        return String::new();
    }

    // Quoted: consume until matching close quote, ignoring escaped chars
    if let Some(rest) = s.strip_prefix('"') {
        let mut out = String::new();
        let mut chars = rest.chars();
        loop {
            match chars.next() {
                None | Some('"') => break,
                Some('\\') => {
                    if let Some(c) = chars.next() {
                        match c {
                            'n' => out.push('\n'),
                            't' => out.push('\t'),
                            'r' => out.push('\r'),
                            other => out.push(other),
                        }
                    }
                }
                Some(c) => out.push(c),
            }
        }
        return out;
    }
    if let Some(rest) = s.strip_prefix('\'') {
        return rest
            .split_once('\'')
            .map(|(v, _)| v)
            .unwrap_or(rest)
            .to_owned();
    }

    // Unquoted: strip inline comment (first unescaped `#` preceded by whitespace)
    let mut result = String::new();
    let chars = s.chars().peekable();
    for c in chars {
        if c == '#' {
            // Inline comment only if preceded by whitespace
            if result.ends_with(|c: char| c.is_whitespace()) {
                break;
            }
        }
        result.push(c);
    }
    result.trim_end().to_owned()
}

// ── Unit tests ────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn uri() -> Uri {
        "file:///.env".parse().unwrap()
    }

    fn keys(src: &str) -> Vec<String> {
        parse(src, &uri()).into_iter().map(|e| e.key).collect()
    }

    fn kv(src: &str) -> Vec<(String, String)> {
        parse(src, &uri())
            .into_iter()
            .map(|e| (e.key, e.value))
            .collect()
    }

    #[test]
    fn simple_key_value() {
        let entries = kv("APP_NAME=bookshop\nDEBUG=true");
        assert_eq!(
            entries,
            vec![
                ("APP_NAME".to_owned(), "bookshop".to_owned()),
                ("DEBUG".to_owned(), "true".to_owned()),
            ]
        );
    }

    #[test]
    fn export_prefix_stripped() {
        let entries = kv("export SECRET=abc123");
        assert_eq!(entries[0], ("SECRET".to_owned(), "abc123".to_owned()));
    }

    #[test]
    fn comment_lines_skipped() {
        let k = keys("# comment\nKEY=val\n# another");
        assert_eq!(k, vec!["KEY"]);
    }

    #[test]
    fn double_quoted_value() {
        let entries = kv(r#"MSG="hello world""#);
        assert_eq!(entries[0].1, "hello world");
    }

    #[test]
    fn single_quoted_value() {
        let entries = kv("MSG='hello world'");
        assert_eq!(entries[0].1, "hello world");
    }

    #[test]
    fn inline_comment_stripped() {
        let entries = kv("KEY=value # comment");
        assert_eq!(entries[0].1, "value");
    }

    #[test]
    fn empty_value() {
        let entries = kv("EMPTY=");
        assert_eq!(entries[0], ("EMPTY".to_owned(), "".to_owned()));
    }

    #[test]
    fn blank_lines_and_whitespace_ignored() {
        let k = keys("\n  \nKEY=val\n\n");
        assert_eq!(k, vec!["KEY"]);
    }

    #[test]
    fn line_numbers_correct() {
        let src = "# header\nA=1\nB=2";
        let entries = parse(src, &uri());
        assert_eq!(entries[0].line, 1);
        assert_eq!(entries[1].line, 2);
    }

    #[test]
    fn escape_sequences_in_double_quotes() {
        let entries = kv(r#"MSG="line1\nline2""#);
        assert_eq!(entries[0].1, "line1\nline2");
    }

    #[test]
    fn keys_inside_multiline_quoted_values_are_not_entries() {
        let entries = kv("A=1\nMULTI=\"line1\nINNER_KEY=3\nline3\"\nB=2\nS='x\nINNER2=4\n'\nC=3\n");
        let keys: Vec<_> = entries.iter().map(|e| e.0.as_str()).collect();
        assert_eq!(keys, ["A", "MULTI", "B", "S", "C"]);
        assert_eq!(entries[1].1, "line1\nINNER_KEY=3\nline3");
        assert_eq!(entries[3].1, "x\nINNER2=4\n");
        // Line numbers stay those of the source.
        let parsed = parse("MULTI=\"a\nb\"\nB=2\n", &uri());
        assert_eq!(parsed[1].line, 2);
    }

    #[test]
    fn unterminated_quote_does_not_swallow_following_entries() {
        let keys: Vec<_> = kv("A=\"oops\nB=2\nC=3\n")
            .into_iter()
            .map(|e| e.0)
            .collect();
        assert_eq!(keys, ["A", "B", "C"]);
    }
}
