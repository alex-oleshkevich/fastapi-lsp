use tower_lsp_server::ls_types::Range;
/// Extract OAuth2 security scheme sites — `tokenUrl` and `authorizationUrl` kwargs
/// from calls to recognized OAuth2 classes (OAuth2PasswordBearer, etc.).
use tree_sitter::{Node, Tree};

use super::unquote;
use crate::offset::{Encoding, offset_to_position};
use crate::state::{FileFacts, SecuritySchemeSite, range_from_node};

const OAUTH2_CLASSES: &[&str] = &[
    "OAuth2PasswordBearer",
    "OAuth2AuthorizationCodeBearer",
    "OAuth2",
    "OAuth2ImplicitBearer",
];
const TOKEN_URL_KWARGS: &[&str] = &["tokenUrl", "authorizationUrl"];

pub fn extract(src: &[u8], tree: &Tree, facts: &mut FileFacts, enc: Encoding) {
    walk(src, tree.root_node(), facts, enc);
}

fn walk(src: &[u8], node: Node<'_>, facts: &mut FileFacts, enc: Encoding) {
    if node.kind() == "call" {
        extract_call(src, node, facts, enc);
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        walk(src, child, facts, enc);
    }
}

fn extract_call(src: &[u8], call: Node<'_>, facts: &mut FileFacts, enc: Encoding) {
    let func = match call.child_by_field_name("function") {
        Some(n) => n,
        None => return,
    };

    let class_name = match func.kind() {
        "identifier" => node_text(src, func),
        "attribute" => func
            .child_by_field_name("attribute")
            .map(|n| node_text(src, n))
            .unwrap_or(""),
        _ => return,
    };

    if !OAUTH2_CLASSES.contains(&class_name) {
        return;
    }

    let args = match call.child_by_field_name("arguments") {
        Some(a) => a,
        None => return,
    };

    let mut cursor = args.walk();
    for child in args.children(&mut cursor) {
        if child.kind() != "keyword_argument" {
            continue;
        }
        let key = child
            .child_by_field_name("name")
            .map(|n| node_text(src, n))
            .unwrap_or("");
        if !TOKEN_URL_KWARGS.contains(&key) {
            continue;
        }
        let val = match child.child_by_field_name("value") {
            Some(n) if n.kind() == "string" && !has_interpolation(n) => n,
            _ => continue,
        };
        let raw = node_text(src, val);
        let unquoted = unquote(raw);
        if unquoted.is_empty() || is_external_url(&unquoted) {
            continue;
        }
        let path = normalize_oauth2_url(&unquoted);
        let range = range_from_node(val, src, enc);
        let replace_range = string_content_range(src, val, enc);

        facts.security_scheme_sites.push(SecuritySchemeSite {
            path,
            range,
            replace_range,
        });
    }
}

/// True for f-strings with a `{...}` interpolation: the URL is only known at runtime.
fn has_interpolation(node: Node<'_>) -> bool {
    let mut cursor = node.walk();
    node.children(&mut cursor)
        .any(|c| c.kind() == "interpolation")
}

/// True for absolute URLs (`https://idp/...`) and scheme-relative ones (`//host/...`),
/// which point outside the application's routes.
fn is_external_url(url: &str) -> bool {
    url.starts_with("//") || url.contains("://")
}

/// Normalize an OAuth2 URL: prepend `/` if not already absolute.
fn normalize_oauth2_url(url: &str) -> String {
    if url.starts_with('/') {
        url.to_owned()
    } else {
        format!("/{url}")
    }
}

/// Range of the string content (excluding quotes and any string prefix).
fn string_content_range(src: &[u8], node: Node<'_>, enc: Encoding) -> Range {
    let raw = node_text(src, node);
    let after_prefix = raw.trim_start_matches(['f', 'r', 'b', 'F', 'R', 'B']);
    let prefix_bytes = raw.len() - after_prefix.len();
    let quote_bytes: usize =
        if after_prefix.starts_with("\"\"\"") || after_prefix.starts_with("'''") {
            3
        } else {
            1
        };
    Range {
        start: offset_to_position(src, node.start_byte() + prefix_bytes + quote_bytes, enc),
        end: offset_to_position(src, node.end_byte() - quote_bytes, enc),
    }
}

fn node_text<'a>(src: &'a [u8], node: Node<'_>) -> &'a str {
    node.utf8_text(src).unwrap_or("")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parsing::parse_file;

    fn extract_sites_enc(src: &str, enc: Encoding) -> Vec<SecuritySchemeSite> {
        let bytes = src.as_bytes();
        let tree = parse_file(bytes);
        let uri: tower_lsp_server::ls_types::Uri = "file:///app.py".parse().unwrap();
        let mut facts = FileFacts::new(uri);
        extract(bytes, &tree, &mut facts, enc);
        facts.security_scheme_sites
    }

    fn extract_sites(src: &str) -> Vec<SecuritySchemeSite> {
        extract_sites_enc(src, Encoding::Utf8)
    }

    #[test]
    fn oauth2_password_bearer_extracts_token_url() {
        let sites = extract_sites(r#"oauth2_scheme = OAuth2PasswordBearer(tokenUrl="token")"#);
        assert_eq!(sites.len(), 1);
        assert_eq!(sites[0].path, "/token");
    }

    #[test]
    fn absolute_token_url_not_double_prefixed() {
        let sites = extract_sites(r#"oauth2_scheme = OAuth2PasswordBearer(tokenUrl="/api/token")"#);
        assert_eq!(sites.len(), 1);
        assert_eq!(sites[0].path, "/api/token");
    }

    #[test]
    fn authorization_url_extracted() {
        let sites = extract_sites(
            r#"scheme = OAuth2AuthorizationCodeBearer(authorizationUrl="/auth/authorize", tokenUrl="/auth/token")"#,
        );
        assert_eq!(sites.len(), 2);
        let paths: Vec<&str> = sites.iter().map(|s| s.path.as_str()).collect();
        assert!(paths.contains(&"/auth/authorize"));
        assert!(paths.contains(&"/auth/token"));
    }

    #[test]
    fn non_oauth2_call_ignored() {
        let sites = extract_sites(r#"x = SomeClass(tokenUrl="token")"#);
        assert!(sites.is_empty(), "SomeClass is not an OAuth2 class");
    }

    #[test]
    fn fstring_token_url_skipped() {
        let sites = extract_sites(
            r#"oauth2_scheme = OAuth2PasswordBearer(tokenUrl=f"{API_V1_STR}/login/access-token")"#,
        );
        assert!(
            sites.is_empty(),
            "runtime-interpolated URL has no static route"
        );
    }

    #[test]
    fn external_token_url_skipped() {
        for src in [
            r#"s = OAuth2PasswordBearer(tokenUrl="https://idp.example.com/auth")"#,
            r#"s = OAuth2PasswordBearer(tokenUrl="http://idp.example.com/auth")"#,
            r#"s = OAuth2PasswordBearer(tokenUrl="//idp.example.com/auth")"#,
        ] {
            assert!(extract_sites(src).is_empty(), "{src}");
        }
    }

    #[test]
    fn replace_range_excludes_quotes() {
        let src = r#"oauth2_scheme = OAuth2PasswordBearer(tokenUrl="token")"#;
        let sites = extract_sites(src);
        assert_eq!(sites.len(), 1);
        let r = sites[0].replace_range;
        // "token" starts at col 46 (after `tokenUrl="`), ends at col 51
        assert_eq!(r.start.line, 0);
        // The opening quote of "token" is at col 46, content starts at 47
        let snippet = &src[r.start.character as usize..r.end.character as usize];
        assert_eq!(snippet, "token");
    }

    #[test]
    fn replace_range_is_encoding_aware_on_non_ascii_line() {
        // `é` is 2 UTF-8 bytes / 1 UTF-16 unit; `😀` is 4 bytes / 2 units.
        let prefix = "é😀 = OAuth2PasswordBearer(tokenUrl=\"";
        let src = format!("{prefix}tok\")");

        let utf8 = extract_sites_enc(&src, Encoding::Utf8);
        assert_eq!(utf8[0].replace_range.start.character, prefix.len() as u32);
        assert_eq!(utf8[0].replace_range.end.character, prefix.len() as u32 + 3);

        let utf16 = extract_sites_enc(&src, Encoding::Utf16);
        let start16 = prefix.encode_utf16().count() as u32;
        assert_eq!(utf16[0].replace_range.start.character, start16);
        assert_eq!(utf16[0].replace_range.end.character, start16 + 3);
    }

    #[test]
    fn normalize_relative_url() {
        assert_eq!(normalize_oauth2_url("token"), "/token");
        assert_eq!(normalize_oauth2_url("/api/token"), "/api/token");
        assert_eq!(normalize_oauth2_url("auth/login"), "/auth/login");
    }
}
