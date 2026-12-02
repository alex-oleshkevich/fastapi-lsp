pub mod annotated;
pub mod clients;
pub mod deps;
pub mod dotenv;
pub mod env;
pub mod middleware;
pub mod models;
pub mod python;
pub mod routes;
pub mod security;
pub mod templates;
pub mod url_for;

pub use python::parse_file;

/// Maximum nesting followed by the few helpers that must recurse along the tree (dotted
/// chains, operand flattening). Real code stays far below this; machine-generated
/// `a+b+c+…` / `a.b.c…` chains of thousands of links must not overflow the stack.
pub(crate) const MAX_AST_DEPTH: usize = 256;

/// Pre-order walk over the subtree of `root` without recursion, so the stack use is
/// independent of the tree depth. `visit` returns whether to descend into the node.
pub(crate) fn walk_preorder<'t>(
    root: tree_sitter::Node<'t>,
    mut visit: impl FnMut(tree_sitter::Node<'t>) -> bool,
) {
    let mut cursor = root.walk();
    loop {
        if visit(cursor.node()) && cursor.goto_first_child() {
            continue;
        }
        loop {
            if cursor.node().id() == root.id() {
                return;
            }
            if cursor.goto_next_sibling() {
                break;
            }
            if !cursor.goto_parent() {
                return;
            }
        }
    }
}

/// Strip Python string prefixes (f/r/b/u and uppercase variants) and surrounding
/// quotes. Returns the inner content, or the input unchanged if no quotes are
/// detected. Guards against bare `"""` / `'''` (length == 3) which would
/// otherwise produce a reversed slice range and panic.
pub(crate) fn unquote(s: &str) -> String {
    let s = s.trim();
    // Only letters directly before the opening quote are a prefix; `user` stays `user`.
    let prefix_len = s
        .find(['"', '\''])
        .filter(|&i| i <= 2 && s[..i].chars().all(|c| "frbuFRBU".contains(c)))
        .unwrap_or(0);
    let s = &s[prefix_len..];
    if s.len() >= 6
        && ((s.starts_with("\"\"\"") && s.ends_with("\"\"\""))
            || (s.starts_with("'''") && s.ends_with("'''")))
    {
        s[3..s.len() - 3].to_owned()
    } else if s.len() >= 2
        && !s.starts_with("\"\"\"")
        && !s.starts_with("'''")
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        s[1..s.len() - 1].to_owned()
    } else {
        s.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unquote_bare_triple_double_quote_does_not_panic() {
        assert_eq!(unquote("\"\"\""), "\"\"\"");
    }

    #[test]
    fn unquote_bare_triple_single_quote_does_not_panic() {
        assert_eq!(unquote("'''"), "'''");
    }

    #[test]
    fn unquote_valid_triple_double_quote() {
        assert_eq!(unquote("\"\"\"hello\"\"\""), "hello");
    }

    #[test]
    fn unquote_valid_triple_single_quote() {
        assert_eq!(unquote("'''world'''"), "world");
    }

    #[test]
    fn unquote_single_quote() {
        assert_eq!(unquote("\"hi\""), "hi");
    }

    #[test]
    fn unquote_strips_f_prefix() {
        assert_eq!(unquote("f\"hello\""), "hello");
    }

    #[test]
    fn unquote_empty_string_literal() {
        assert_eq!(unquote("\"\""), "");
    }

    #[test]
    fn unquote_strips_u_and_combined_prefixes() {
        assert_eq!(unquote("u\"hi\""), "hi");
        assert_eq!(unquote("U'hi'"), "hi");
        assert_eq!(unquote("rb\"hi\""), "hi");
    }

    #[test]
    fn unquote_keeps_unquoted_text_intact() {
        assert_eq!(unquote("user"), "user");
        assert_eq!(unquote("b"), "b");
    }

    /// Machine-generated chains must not overflow the stack of a worker thread: every
    /// extractor walks them without recursing per link (or stops at `MAX_AST_DEPTH`).
    #[test]
    fn deep_chains_do_not_overflow_small_stacks() {
        let plus = vec!["1"; 5000].join("+");
        let strs = vec!["\"x\""; 5000].join("+");
        let attrs = format!("a{}.b", ".a".repeat(20000));
        let src = format!(
            "import os\nfrom fastapi import FastAPI\nfrom starlette.testclient import TestClient\n\
             app = FastAPI()\nclient = TestClient(app)\n\
             x = {plus}\ny = {attrs}\n\
             def f(d=Depends({attrs})):\n    return {plus}\n\
             r = client.get(\"/\" + {strs})\n\
             v = os.environ['AFTER']\n"
        );
        let handle = std::thread::Builder::new()
            .stack_size(512 * 1024)
            .spawn(move || {
                let bytes = src.as_bytes();
                let tree = parse_file(bytes);
                let enc = crate::offset::Encoding::Utf8;
                let uri = "file:///app/main.py".parse().unwrap();
                let mut facts = crate::state::FileFacts::new(uri);
                deps::extract(bytes, &tree, &mut facts, enc);
                templates::extract(bytes, &tree, &mut facts, enc);
                middleware::extract(bytes, &tree, &mut facts, enc);
                clients::extract(bytes, &tree, &mut facts, true, &[], enc);
                url_for::extract(bytes, &tree, &mut facts, enc);
                env::extract(bytes, &tree, &mut facts, enc);
                annotated::extract(bytes, &tree, &mut facts, enc);
                security::extract(bytes, &tree, &mut facts, enc);
                (facts.env_lookups.len(), facts.client_calls.len())
            })
            .unwrap();
        // Both walks reached the statements after the deep expressions.
        assert_eq!(handle.join().unwrap(), (1, 1));
    }

    /// The route and model extractors survive deep expressions in decorator arguments,
    /// returns, `response_model=` and nested scopes, and still see what follows them.
    #[test]
    fn deep_expressions_do_not_overflow_routes_and_models() {
        let plus = vec!["1"; 5000].join("+");
        let strs = vec!["\"/x\""; 5000].join("+");
        let attrs = format!("a{}.b", ".a".repeat(5000));
        let parens = format!("{}1{}", "(".repeat(3000), ")".repeat(3000));
        let src = format!(
            "from fastapi import FastAPI, Depends\napp = FastAPI()\n\
             @app.get({strs}, response_model={attrs}, dependencies=[Depends({attrs})])\n\
             def f(d=Depends({attrs})):\n    return {plus}\n\
             @app.delete(\"/p\", status_code=204)\n\
             def g():\n    return {parens}\n\
             def outer():\n    x = {plus}\n    from m import late\n\
             @app.get(\"/after\")\ndef h(): ...\n"
        );
        let handle = std::thread::Builder::new()
            .stack_size(512 * 1024)
            .spawn(move || {
                let bytes = src.as_bytes();
                let tree = parse_file(bytes);
                let enc = crate::offset::Encoding::Utf8;
                let uri: tower_lsp_server::ls_types::Uri = "file:///app/main.py".parse().unwrap();
                let mut facts = routes::extract(bytes, &tree, &uri, enc);
                models::extract(bytes, &tree, &mut facts, enc);
                facts.routes.iter().any(|r| r.handler_name == "h")
            })
            .unwrap();
        assert!(handle.join().unwrap());
    }
}
