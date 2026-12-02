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
/// A UNC path `//server/share/x` becomes `file://server/share/x`.
fn encode_file_uri(path: &str) -> String {
    let mut out = String::with_capacity(path.len() + 8);
    let (authority, path) = match unc_parts(path) {
        Some((host, rest)) => (host, rest),
        None => ("", path),
    };
    out.push_str("file://");
    out.push_str(authority);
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

/// `//server/share/x` → (`server`, `/share/x`); `None` for anything else.
fn unc_parts(path: &str) -> Option<(&str, &str)> {
    let rest = path.strip_prefix("//")?;
    let slash = rest.find('/')?;
    let host = &rest[..slash];
    (!host.is_empty()
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._".contains(&b)))
    .then(|| (host, &rest[slash..]))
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
/// authority, the Windows drive form `file:///C:/x` (→ `C:/x`) and the network form
/// `file://server/share/x` (→ the UNC path `//server/share/x`). A URI with a raw `?query` or
/// `#fragment` (a diff, history or other view of a file) names no file of its own and must
/// not alias the plain document (F4S-6): `None`. Spec-conformant clients percent-encode `?`
/// and `#` in paths.
fn decode_file_uri(uri: &str) -> Option<String> {
    let rest = uri.strip_prefix("file://")?;
    if rest.contains(['?', '#']) {
        return None;
    }
    let path_start = rest.find('/').unwrap_or(rest.len());
    let (authority, path) = rest.split_at(path_start);
    let decoded = percent_decode(path)?;
    if !(authority.is_empty() || authority.eq_ignore_ascii_case("localhost")) {
        let host = percent_decode(authority)?;
        let unc = format!("//{host}{decoded}");
        return unc_parts(&unc).is_some().then_some(unc);
    }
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

/// Local path of a `file:` URI. Network (UNC) URIs only map to a path on Windows; elsewhere
/// they are not file-backed and yield `None`, as do URIs with a query or fragment.
pub fn uri_to_path(uri: &Uri) -> Option<PathBuf> {
    let path = decode_file_uri(uri.as_str())?;
    if path.starts_with("//") && !cfg!(windows) {
        return None;
    }
    Some(PathBuf::from(path))
}

/// True for a `file:` URI string (scheme matched case-insensitively).
pub fn is_file_uri(uri: &str) -> bool {
    uri.get(..5)
        .is_some_and(|s| s.eq_ignore_ascii_case("file:"))
}

/// The one spelling this server uses for the file a `file:` URI string names: decoded, then
/// re-encoded the way `path_to_uri` does. Clients encode differently (VS Code escapes `@`,
/// `(`, `+`, `:`…, the `url` crate leaves `[`, `]`, `^`, `|` raw), and every spelling must
/// map to the same index key. `None` for other schemes, undecodable URIs and URIs with a
/// query or fragment (those stay as sent, a document distinct from the file).
pub fn canonical_file_uri(uri: &str) -> Option<String> {
    if !is_file_uri(uri) {
        return None;
    }
    let uri = format!("file:{}", &uri[5..]);
    let path = decode_file_uri(&uri)?;
    Some(encode_file_uri(&path))
}

/// Where a JSON string sits in its message: an object key, or the direct value of `key`.
pub enum JsonSlot<'a> {
    Key,
    ValueOf(&'a str),
}

/// Object keys whose direct string values are document URIs in LSP messages.
pub fn is_uri_key(key: &str) -> bool {
    key == "uri" || key == "target" || key.ends_with("Uri")
}

/// Rewrite selected strings of one JSON text without re-serializing the rest of it.
/// `wants` picks the slots to look at (string contents are only decoded for those); `f`
/// returns a replacement or `None` to keep the string. Strings that are array elements are
/// never offered. Returns `None` when nothing changed (or the text is not well-formed enough
/// to tokenize).
pub fn rewrite_json_strings(
    body: &[u8],
    wants: impl Fn(&JsonSlot<'_>) -> bool,
    mut f: impl FnMut(&JsonSlot<'_>, &str) -> Option<String>,
) -> Option<Vec<u8>> {
    let mut out: Option<Vec<u8>> = None;
    let mut copied = 0;
    let mut i = 0;
    // Raw bytes of the key whose value comes next (set after `"key" :`).
    let mut value_of: Option<(usize, usize)> = None;
    while i < body.len() {
        let b = body[i];
        if b != b'"' {
            if !b.is_ascii_whitespace() {
                value_of = None;
            }
            i += 1;
            continue;
        }
        // String token: [start, end) including both quotes.
        let start = i;
        let mut j = i + 1;
        let mut escaped = false;
        loop {
            match body.get(j)? {
                b'\\' => {
                    escaped = true;
                    j += 2;
                }
                b'"' => break,
                _ => j += 1,
            }
        }
        let end = j + 1;
        let mut k = end;
        while body.get(k).is_some_and(|c| c.is_ascii_whitespace()) {
            k += 1;
        }
        let is_key = body.get(k) == Some(&b':');
        let key_text = value_of.and_then(|(s, e)| std::str::from_utf8(&body[s..e]).ok());
        let slot = if is_key {
            Some(JsonSlot::Key)
        } else {
            key_text.map(JsonSlot::ValueOf)
        };
        if let Some(slot) = slot.filter(|s| wants(s)) {
            let text: Option<std::borrow::Cow<'_, str>> = if escaped {
                serde_json::from_slice::<String>(&body[start..end])
                    .ok()
                    .map(std::borrow::Cow::Owned)
            } else {
                std::str::from_utf8(&body[start + 1..end - 1])
                    .ok()
                    .map(std::borrow::Cow::Borrowed)
            };
            if let Some(new) = text.and_then(|t| f(&slot, &t))
                && let Ok(quoted) = serde_json::to_string(&new)
            {
                let buf = out.get_or_insert_with(|| Vec::with_capacity(body.len() + 64));
                buf.extend_from_slice(&body[copied..start]);
                buf.extend_from_slice(quoted.as_bytes());
                copied = end;
            }
        }
        if is_key {
            value_of = Some((start + 1, end - 1));
            i = k + 1; // past the ':'
        } else {
            value_of = None;
            i = end;
        }
    }
    let mut buf = out?;
    buf.extend_from_slice(&body[copied..]);
    Some(buf)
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
        assert_eq!(encode_file_uri("C:/x y"), "file:///C:/x%20y");
    }

    #[test]
    fn network_form_maps_to_unc_and_back() {
        assert_eq!(
            decode_file_uri("file://server/share/a b.py").as_deref(),
            Some("//server/share/a b.py")
        );
        assert_eq!(
            encode_file_uri("//server/share/a b.py"),
            "file://server/share/a%20b.py"
        );
        assert_eq!(
            canonical_file_uri("file://server/share/x.py").as_deref(),
            Some("file://server/share/x.py")
        );
        // Not a local file off Windows: ignored rather than read from `/share/x.py`.
        let uri: Uri = "file://server/share/x.py".parse().unwrap();
        assert_eq!(uri_to_path(&uri).is_none(), !cfg!(windows));
    }

    /// F4S-6: a `?query`/`#fragment` view of a file is not the file. It names no path and
    /// keeps its own spelling, so it can never replace or close the plain document.
    #[test]
    fn query_and_fragment_uris_name_no_file() {
        assert_eq!(decode_file_uri("file:///a/b.py?x=1"), None);
        assert_eq!(decode_file_uri("file:///a/b.py#L3"), None);
        assert_eq!(
            decode_file_uri("file:///a/b%3F.py").as_deref(),
            Some("/a/b?.py"),
            "an encoded `?` is part of the path"
        );
        let uri: Uri = "file:///a/b.py?x#y".parse().unwrap();
        assert_eq!(uri_to_path(&uri), None);
        assert_eq!(canonical_file_uri("file:///a/b.py#frag"), None);
        assert_eq!(canonical_file_uri("file:///a%28b%29.py?ref=HEAD~1"), None);
        assert!(is_file_uri("FILE:///a/b.py?x"));
        assert!(!is_file_uri("git:/a/b.py"));
    }

    /// Every client spelling of one file collapses to the `path_to_uri` form.
    #[test]
    fn client_spellings_share_one_canonical_form() {
        let dir = "/tmp/w (copy)@x/a+b,c;d=e!f$g&h'i*j:k [l]^m|n";
        let canonical = path_to_uri(Path::new(&format!("{dir}/main.py")))
            .unwrap()
            .as_str()
            .to_owned();
        let vscode = "file:///tmp/w%20%28copy%29%40x/a%2Bb%2Cc%3Bd%3De%21f%24g%26h%27i%2Aj%3Ak%20%5Bl%5D%5Em%7Cn/main.py";
        let url_crate = "file:///tmp/w%20(copy)@x/a+b,c;d=e!f$g&h'i*j:k%20[l]^m|n/main.py";
        let lowercase_hex = "file:///tmp/w%20%28copy%29%40x/a%2bb%2cc%3bd%3de%21f%24g%26h%27i%2aj%3ak%20%5bl%5d%5em%7cn/main.py";
        for form in [vscode, url_crate, lowercase_hex, canonical.as_str()] {
            assert_eq!(
                canonical_file_uri(form).as_deref(),
                Some(canonical.as_str()),
                "{form}"
            );
        }
        assert_eq!(
            canonical_file_uri("file://localhost/a/b.py").as_deref(),
            Some("file:///a/b.py")
        );
        assert_eq!(canonical_file_uri("untitled:Untitled-1"), None);
        assert_eq!(canonical_file_uri("file:///a/%zz"), None);
        // The canonical form is a valid URI for the protocol types.
        assert!(canonical.parse::<Uri>().is_ok());
    }

    fn rewrite_uris(body: &str, f: impl Fn(&str) -> Option<String>) -> String {
        let out = rewrite_json_strings(
            body.as_bytes(),
            |slot| matches!(slot, JsonSlot::ValueOf(k) if is_uri_key(k)),
            |_, s| f(s),
        );
        out.map_or_else(|| body.to_owned(), |b| String::from_utf8(b).unwrap())
    }

    #[test]
    fn json_rewrite_touches_only_uri_valued_keys() {
        let body = r#"{"textDocument":{"uri":"file:///a%28b%29.py","text":"file:///a%28b%29.py \"q\" {\"uri\": 1}"},"files":[{"oldUri":"file:///x%40y","newUri" : "file:///z"}],"arguments":["file:///a%28b%29.py"]}"#;
        let out = rewrite_uris(body, |s| canonical_file_uri(s).filter(|c| c != s));
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["textDocument"]["uri"], "file:///a(b).py");
        assert_eq!(
            v["textDocument"]["text"], "file:///a%28b%29.py \"q\" {\"uri\": 1}",
            "document text is never rewritten"
        );
        assert_eq!(v["files"][0]["oldUri"], "file:///x@y");
        assert_eq!(v["files"][0]["newUri"], "file:///z");
        assert_eq!(
            v["arguments"][0], "file:///a%28b%29.py",
            "array elements are kept"
        );
        // Nothing to change → no new buffer.
        assert!(rewrite_json_strings(br#"{"uri":"file:///z"}"#, |_| true, |_, _| None).is_none());
    }

    #[test]
    fn json_rewrite_maps_object_keys_and_escaped_strings() {
        let body =
            r#"{"changes":{"file:///a(b).py":[{"newText":"x"}]},"uri":"file:\/\/\/a(b).py"}"#;
        let out = rewrite_json_strings(
            body.as_bytes(),
            |slot| match slot {
                JsonSlot::Key => true,
                JsonSlot::ValueOf(k) => is_uri_key(k),
            },
            |_, s| (s == "file:///a(b).py").then(|| "file:///a%28b%29.py".to_owned()),
        )
        .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert!(v["changes"].get("file:///a%28b%29.py").is_some(), "{v}");
        assert_eq!(v["uri"], "file:///a%28b%29.py");
        // Truncated JSON is left alone.
        assert!(
            rewrite_json_strings(br#"{"uri":"file:///a"#, |_| true, |_, _| Some("x".into()))
                .is_none()
        );
    }
}
