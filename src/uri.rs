use std::path::{Path, PathBuf};
use tower_lsp_server::ls_types::Uri;

/// RFC 3986 `pchar` minus `%`: unreserved, sub-delims, `:` and `@`. `/` is kept as separator.
fn is_path_safe(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'-' | b'.'
                | b'_'
                | b'~'
                | b'!'
                | b'$'
                | b'&'
                | b'\''
                | b'('
                | b')'
                | b'*'
                | b'+'
                | b','
                | b';'
                | b'='
                | b':'
                | b'@'
                | b'/'
        )
}

fn has_drive_prefix(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b.len() == 2 || b[2] == b'/')
}

/// Build a `file://` URI string from a path string (percent-encoding every unsafe byte).
fn encode_file_uri(path: &str) -> String {
    let mut out = String::with_capacity(path.len() + 8);
    out.push_str("file://");
    if has_drive_prefix(path) {
        out.push('/');
    }
    for &b in path.as_bytes() {
        if is_path_safe(b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_decode(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let hi = hex_val(*b.get(i + 1)?)?;
            let lo = hex_val(*b.get(i + 2)?)?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Decode a `file://` URI string into a path string. Accepts an empty or `localhost`
/// authority and the Windows drive form `file:///C:/x` (→ `C:/x`).
fn decode_file_uri(uri: &str) -> Option<String> {
    let rest = uri.strip_prefix("file://")?;
    let path_start = rest.find('/').unwrap_or(rest.len());
    let (authority, path) = rest.split_at(path_start);
    if !(authority.is_empty() || authority.eq_ignore_ascii_case("localhost")) {
        return None;
    }
    let decoded = percent_decode(path)?;
    match decoded.strip_prefix('/') {
        Some(tail) if has_drive_prefix(tail) => Some(tail.to_owned()),
        _ => Some(decoded),
    }
}

pub fn path_to_uri(path: &Path) -> Option<Uri> {
    let s = path.to_string_lossy();
    let s = if cfg!(windows) {
        s.replace('\\', "/")
    } else {
        s.into_owned()
    };
    encode_file_uri(&s).parse().ok()
}

pub fn uri_to_path(uri: &Uri) -> Option<PathBuf> {
    decode_file_uri(uri.as_str()).map(PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_ascii_path() {
        let path = std::path::Path::new("/home/user/project/app.py");
        let uri = path_to_uri(path).unwrap();
        assert_eq!(
            uri_to_path(&uri),
            Some(PathBuf::from("/home/user/project/app.py"))
        );
    }

    #[test]
    fn roundtrip_path_with_space() {
        let path = std::path::Path::new("/home/user/my project/app.py");
        let uri = path_to_uri(path).unwrap();
        assert_eq!(
            uri_to_path(&uri),
            Some(PathBuf::from("/home/user/my project/app.py"))
        );
    }

    #[test]
    fn roundtrip_path_with_hash() {
        let path = std::path::Path::new("/home/user/my#project/app.py");
        let uri = path_to_uri(path).unwrap();
        assert_eq!(
            uri_to_path(&uri),
            Some(PathBuf::from("/home/user/my#project/app.py"))
        );
    }

    #[test]
    fn uri_without_file_scheme_returns_none() {
        let uri: Uri = "https://example.com/file.py".parse().unwrap();
        assert!(uri_to_path(&uri).is_none());
    }

    #[test]
    fn roundtrip_multibyte_path() {
        let path = std::path::Path::new("/home/usér/😀 proj/app.py");
        let uri = path_to_uri(path).unwrap();
        assert_eq!(
            uri.as_str(),
            "file:///home/us%C3%A9r/%F0%9F%98%80%20proj/app.py"
        );
        assert_eq!(uri_to_path(&uri), Some(path.to_path_buf()));
    }

    #[test]
    fn roundtrip_percent_and_question_mark() {
        let path = std::path::Path::new("/a/100%/b?c#d/x.py");
        let uri = path_to_uri(path).unwrap();
        assert_eq!(uri_to_path(&uri), Some(path.to_path_buf()));
    }

    #[test]
    fn decodes_arbitrary_percent_sequences() {
        let uri: Uri = "file:///a/%7Euser/%c3%a9.py".parse().unwrap();
        assert_eq!(uri_to_path(&uri), Some(PathBuf::from("/a/~user/é.py")));
    }

    #[test]
    fn invalid_percent_sequences_are_rejected() {
        assert_eq!(decode_file_uri("file:///a/%zz"), None);
        assert_eq!(decode_file_uri("file:///a/%4"), None);
        assert_eq!(decode_file_uri("file:///a/%FF"), None); // not UTF-8
    }

    #[test]
    fn windows_drive_and_localhost_forms() {
        assert_eq!(
            decode_file_uri("file:///C:/x/y.py").as_deref(),
            Some("C:/x/y.py")
        );
        assert_eq!(decode_file_uri("file:///c%3A/x").as_deref(), Some("c:/x"));
        assert_eq!(
            decode_file_uri("file://localhost/a/b").as_deref(),
            Some("/a/b")
        );
        assert_eq!(decode_file_uri("file://server/a/b"), None);
        assert_eq!(encode_file_uri("C:/x y"), "file:///C:/x%20y");
    }
}
