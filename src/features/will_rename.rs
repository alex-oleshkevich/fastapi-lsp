use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use tower_lsp_server::ls_types::{Range, TextEdit, Uri, WorkspaceEdit};

use super::linked_editing::string_content_range;
use crate::offset::{Encoding, offset_to_position};
use crate::state::{TemplateRef, WorkspaceState};

const TEMPLATE_EXTENSIONS: &[&str] = &["html", "jinja", "jinja2", "j2"];
const REFERENCING_TAGS: &[&str] = &["extends", "include", "import", "from"];

fn is_template_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| TEMPLATE_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()))
}

/// One renamed template file (or folder), expressed relative to its template root.
struct Remap {
    old: String,
    new: String,
    is_dir: bool,
}

impl Remap {
    fn new(roots: &[PathBuf], old: &Uri, new: &Uri) -> Option<Self> {
        let old_path = crate::uri::uri_to_path(old)?;
        let new_path = crate::uri::uri_to_path(new)?;
        let is_dir = old_path.is_dir();
        if !is_dir && !is_template_path(&old_path) {
            return None;
        }
        roots.iter().find_map(|root| {
            let rel = |p: &Path| -> Option<String> {
                Some(
                    p.strip_prefix(root)
                        .ok()?
                        .to_string_lossy()
                        .replace('\\', "/"),
                )
            };
            Some(Self {
                old: rel(&old_path)?,
                new: rel(&new_path)?,
                is_dir,
            })
        })
    }

    fn apply(&self, name: &str) -> Option<String> {
        if self.is_dir {
            let rest = name.strip_prefix(&self.old)?.strip_prefix('/')?;
            Some(format!("{}/{rest}", self.new))
        } else {
            (name == self.old).then(|| self.new.clone())
        }
    }
}

fn remap(remaps: &[Remap], name: &str) -> Option<String> {
    remaps.iter().find_map(|r| r.apply(name))
}

/// Rewrite template names (`TemplateResponse("x.html")`, `get_template(..)`,
/// `{% extends/include/import/from "x.html" %}`) affected by renaming template files.
pub fn will_rename_files(state: &WorkspaceState, renames: &[(Uri, Uri)]) -> Option<WorkspaceEdit> {
    let mut roots = state.linked.load().template_roots.clone();
    for r in state.config.try_read().ok()?.template_roots.iter() {
        if !roots.contains(r) {
            roots.push(r.clone());
        }
    }
    let remaps: Vec<Remap> = renames
        .iter()
        .filter_map(|(old, new)| Remap::new(&roots, old, new))
        .collect();
    if remaps.is_empty() {
        return None;
    }
    let enc = state.get_encoding();
    let mut changes: HashMap<Uri, Vec<TextEdit>> = HashMap::new();

    let python: Vec<(Uri, Vec<TemplateRef>)> = state
        .file_facts
        .iter()
        .filter(|e| !e.value().templates.is_empty())
        .map(|e| (e.key().clone(), e.value().templates.clone()))
        .collect();
    for (uri, refs) in python {
        let Some(src) = super::linked_editing::source(state, &uri) else {
            continue;
        };
        for tpl in refs {
            if let Some(new_name) = remap(&remaps, &tpl.path)
                && let Some(range) = string_content_range(&src, tpl.range, enc)
            {
                changes.entry(uri.clone()).or_default().push(TextEdit {
                    range,
                    new_text: new_name,
                });
            }
        }
    }

    for (uri, text) in template_files(state, &roots) {
        for (name, range) in template_references(&text, enc) {
            if let Some(new_name) = remap(&remaps, &name) {
                changes.entry(uri.clone()).or_default().push(TextEdit {
                    range,
                    new_text: new_name,
                });
            }
        }
    }

    (!changes.is_empty()).then(|| WorkspaceEdit {
        changes: Some(changes),
        ..Default::default()
    })
}

/// Template files under the configured roots: open buffers win over disk content.
fn template_files(state: &WorkspaceState, roots: &[PathBuf]) -> Vec<(Uri, String)> {
    let mut out: Vec<(Uri, String)> = state
        .file_sources
        .iter()
        .filter(|e| is_template_path(Path::new(e.key().path().as_str())))
        .map(|e| (e.key().clone(), e.value().clone()))
        .collect();
    let mut seen: HashSet<Uri> = out.iter().map(|(u, _)| u.clone()).collect();

    for root in roots {
        for entry in walkdir::WalkDir::new(root)
            .follow_links(true)
            .into_iter()
            .filter_map(Result::ok)
            .filter(|e| e.file_type().is_file() && is_template_path(e.path()))
        {
            let Some(uri) = crate::uri::path_to_uri(entry.path()) else {
                continue;
            };
            if !seen.insert(uri.clone()) {
                continue;
            }
            if let Ok(text) = std::fs::read_to_string(entry.path()) {
                out.push((uri, text));
            }
        }
    }
    out
}

/// `{% extends|include|import|from "name" ... %}` references: name and content range.
fn template_references(text: &str, enc: Encoding) -> Vec<(String, Range)> {
    let bytes = text.as_bytes();
    let offset_of = |sub: &str| sub.as_ptr() as usize - text.as_ptr() as usize;
    let mut out = vec![];
    let mut from = 0;
    while let Some(open) = text[from..].find("{%") {
        let tag_start = from + open + 2;
        let tag_end = text[tag_start..]
            .find("%}")
            .map_or(text.len(), |i| tag_start + i);
        let tag = text[tag_start..tag_end].trim_start_matches(['-', '+']);
        let tag = tag.trim_start();
        from = tag_end.max(tag_start);

        let word_end = tag.find(char::is_whitespace).unwrap_or(tag.len());
        if !REFERENCING_TAGS.contains(&&tag[..word_end]) {
            continue;
        }
        let arg = tag[word_end..].trim_start();
        let Some(quote) = arg.chars().next().filter(|c| matches!(c, '"' | '\'')) else {
            continue;
        };
        let content = &arg[1..];
        let Some(close) = content.find(quote) else {
            continue;
        };
        let name = &content[..close];
        let start = offset_of(content);
        out.push((
            name.to_owned(),
            Range {
                start: offset_to_position(bytes, start, enc),
                end: offset_to_position(bytes, start + name.len(), enc),
            },
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::super::linked_editing::testing::*;
    use super::*;
    use crate::offset::Encoding;
    use tower_lsp_server::ls_types::Position;

    fn state_with_root(root: &Path) -> std::sync::Arc<WorkspaceState> {
        let mut cfg = crate::config::ResolvedConfig::default_for_root(root.to_path_buf());
        cfg.template_roots = vec![root.join("templates")];
        WorkspaceState::new(cfg)
    }

    fn file_uri(path: &Path) -> Uri {
        crate::uri::path_to_uri(path).expect("uri")
    }

    #[test]
    fn rewrites_python_refs_and_template_tags() {
        let dir = tempfile::tempdir().expect("tempdir");
        let tpl_dir = dir.path().join("templates");
        std::fs::create_dir_all(tpl_dir.join("pages")).expect("mkdir");
        let old = tpl_dir.join("pages/old.html");
        let base = tpl_dir.join("base.html");
        std::fs::write(&old, "<p>old</p>").expect("write");
        std::fs::write(&base, "x").expect("write");
        let child = tpl_dir.join("child.html");
        std::fs::write(
            &child,
            "{% extends \"base.html\" %}\n{%- include 'pages/old.html' -%}\n{% from \"pages/old.html\" import m %}\n",
        )
        .expect("write");

        let state = state_with_root(dir.path());
        let app = uri("file:///app.py");
        let py = "t = Jinja2Templates(directory=\"templates\")\ndef h(request):\n    return t.TemplateResponse(\"pages/old.html\", {})\n";
        index_python(&state, &app, py, Encoding::Utf16);
        assert_eq!(
            state.file_facts.get(&app).expect("facts").templates.len(),
            1,
            "extractor must see the TemplateResponse call"
        );

        let new = tpl_dir.join("pages/new.html");
        let edit = will_rename_files(&state, &[(file_uri(&old), file_uri(&new))]).expect("edit");
        let changes = edit.changes.expect("changes");

        let py_edits = changes.get(&app).expect("python edits");
        assert_eq!(py_edits.len(), 1);
        assert_eq!(py_edits[0].new_text, "pages/new.html");
        assert_eq!(py_edits[0].range.start, Position::new(2, 31));

        let tpl_edits = changes.get(&file_uri(&child)).expect("template edits");
        assert_eq!(tpl_edits.len(), 2, "extends base.html must be left alone");
        assert!(tpl_edits.iter().all(|e| e.new_text == "pages/new.html"));
        assert!(!changes.contains_key(&file_uri(&base)));
    }

    #[test]
    fn folder_rename_remaps_prefix() {
        let dir = tempfile::tempdir().expect("tempdir");
        let tpl_dir = dir.path().join("templates");
        std::fs::create_dir_all(tpl_dir.join("pages")).expect("mkdir");
        let child = tpl_dir.join("child.html");
        std::fs::write(
            &child,
            "{% include \"pages/a.html\" %}{% include \"pagesx/a.html\" %}",
        )
        .expect("write");
        let state = state_with_root(dir.path());
        let edit = will_rename_files(
            &state,
            &[(
                file_uri(&tpl_dir.join("pages")),
                file_uri(&tpl_dir.join("views")),
            )],
        )
        .expect("edit");
        let changes = edit.changes.expect("changes");
        let edits = changes.get(&file_uri(&child)).expect("edits");
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].new_text, "views/a.html");
    }

    #[test]
    fn non_template_and_out_of_root_renames_yield_nothing() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join("templates")).expect("mkdir");
        let state = state_with_root(dir.path());
        let py_old = dir.path().join("a.py");
        let py_new = dir.path().join("b.py");
        std::fs::write(&py_old, "").expect("write");
        assert!(will_rename_files(&state, &[(file_uri(&py_old), file_uri(&py_new))]).is_none());

        let outside_old = dir.path().join("outside.html");
        std::fs::write(&outside_old, "").expect("write");
        let outside_new = dir.path().join("moved.html");
        assert!(
            will_rename_files(&state, &[(file_uri(&outside_old), file_uri(&outside_new))])
                .is_none()
        );
    }

    #[test]
    fn template_references_columns_respect_encoding() {
        let text = "é{% extends \"base.html\" %}";
        let utf16 = template_references(text, Encoding::Utf16);
        let utf8 = template_references(text, Encoding::Utf8);
        assert_eq!(utf16[0].0, "base.html");
        assert_eq!(utf16[0].1.start.character, 13);
        assert_eq!(utf8[0].1.start.character, 14);
    }

    #[test]
    fn dynamic_includes_are_ignored() {
        let refs = template_references(
            "{% include name %}{% include [\"a.html\"] %}",
            Encoding::Utf8,
        );
        assert!(refs.is_empty());
    }
}
