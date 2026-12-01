use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use owo_colors::OwoColorize;
use tower_lsp_server::ls_types::{Diagnostic, DiagnosticSeverity, NumberOrString};

use crate::cli::{CheckArgs, OutputFormat};
use crate::{config, linking, state::WorkspaceState};

/// Exit codes:
/// 0 — clean (no Warning/Error diagnostics)
/// 1 — at least one Warning or Error diagnostic emitted
/// 2 — usage or config error
pub async fn run(args: CheckArgs) -> i32 {
    let Ok(target) = args.path.canonicalize() else {
        eprintln!("error: path does not exist: {}", args.path.display());
        return 2;
    };

    let root = find_workspace_root(&target);
    // When PATH is a single file, only report diagnostics for that file.
    let file_scope = if target.is_file() {
        let Some(uri) = crate::uri::path_to_uri(&target) else {
            eprintln!("error: cannot form a file URI for {}", target.display());
            return 2;
        };
        Some(uri.as_str().to_owned())
    } else {
        None
    };

    let only_codes: Vec<&str> = args.only.iter().map(|c| c.0.as_str()).collect();
    let ignore_codes: Vec<&str> = args.ignore.iter().map(|c| c.0.as_str()).collect();

    let (state, mut all_diags) =
        analyze(&root, file_scope.as_deref(), &only_codes, &ignore_codes).await;

    if args.fix {
        let all_fixes = crate::fixes::collect_fixes(&state);

        // Match fixes to the filtered diagnostic set; group edits by file.
        let mut edits_by_path: HashMap<
            PathBuf,
            (Vec<(tower_lsp_server::ls_types::Range, String)>, usize),
        > = HashMap::new();
        for fix in all_fixes.iter().filter(|fix| {
            all_diags
                .iter()
                .any(|(uri, d)| uri == &fix.uri && d.range == fix.diag_range)
        }) {
            let entry = edits_by_path.entry(fix.path.clone()).or_default();
            entry.0.extend(fix.edits.iter().cloned());
            entry.1 += 1;
        }

        let mut applied = 0usize;
        for (path, (edits, count)) in &edits_by_path {
            match crate::fixes::apply_fixes_to_file(path, edits) {
                Ok(()) => applied += count,
                Err(e) => eprintln!("warning: could not apply fix to {}: {}", path.display(), e),
            }
        }

        // Fixed findings no longer exist: re-analyze the rewritten files and report what remains.
        if applied > 0 {
            eprintln!(
                "Applied {} fix{}.",
                applied,
                if applied == 1 { "" } else { "es" }
            );
            all_diags = analyze(&root, file_scope.as_deref(), &only_codes, &ignore_codes)
                .await
                .1;
        }
    }

    match args.format {
        OutputFormat::Json => print_json(&all_diags, args.fix),
        OutputFormat::Text => print_text(&all_diags),
    }

    let has_findings = all_diags.iter().any(|(_, d)| {
        matches!(
            d.severity,
            Some(DiagnosticSeverity::ERROR) | Some(DiagnosticSeverity::WARNING)
        )
    });
    if has_findings { 1 } else { 0 }
}

/// Scan `root`, link, and compute the filtered diagnostics (sorted by file, line, column,
/// code). `file_scope` restricts output to one file URI.
async fn analyze(
    root: &Path,
    file_scope: Option<&str>,
    only_codes: &[&str],
    ignore_codes: &[&str],
) -> (Arc<WorkspaceState>, Vec<(String, Diagnostic)>) {
    let cfg = config::load(root, None);
    let env_ignore = cfg.env_ignore.clone();
    let state = WorkspaceState::new(cfg);

    scan(&state, root).await;
    linking::relink(&state).await;

    let mut all_diags: Vec<(String, Diagnostic)> = vec![];

    // Collect URIs first: compute() iterates file_facts internally, so holding this
    // iterator's guard across it would nest same-map iteration (REQ-ARCH-08).
    let uris: Vec<tower_lsp_server::ls_types::Uri> =
        state.file_facts.iter().map(|e| e.key().clone()).collect();
    for uri in uris {
        if let Some(scope) = file_scope
            && uri.as_str() != scope
        {
            continue;
        }

        let raw_diags = crate::features::diagnostics::compute(&state, &uri, &env_ignore);
        let source = crate::uri::uri_to_path(&uri)
            .and_then(|p| std::fs::read_to_string(p).ok())
            .unwrap_or_default();
        let diags = crate::features::diagnostics::apply_noqa(raw_diags, &source);
        for d in diags {
            let code = match &d.code {
                Some(NumberOrString::String(s)) => s.as_str(),
                _ => "",
            };
            if !only_codes.is_empty() && !only_codes.contains(&code) {
                continue;
            }
            if ignore_codes.contains(&code) {
                continue;
            }
            all_diags.push((uri.as_str().to_owned(), d));
        }
    }

    all_diags.sort_by(|(ua, a), (ub, b)| {
        ua.cmp(ub)
            .then_with(|| a.range.start.line.cmp(&b.range.start.line))
            .then_with(|| a.range.start.character.cmp(&b.range.start.character))
            .then_with(|| code_str(&a.code).cmp(code_str(&b.code)))
    });

    (state, all_diags)
}

fn print_text(diags: &[(String, Diagnostic)]) {
    use std::io::IsTerminal;
    let color = std::io::stdout().is_terminal();

    let mut errors: u32 = 0;
    let mut warnings: u32 = 0;

    for (uri, d) in diags {
        let path = uri_to_display_path(uri);
        let code = code_str(&d.code);
        match d.severity {
            Some(DiagnosticSeverity::ERROR) => errors += 1,
            Some(DiagnosticSeverity::WARNING) => warnings += 1,
            _ => {}
        }
        if color {
            let colored_code = match d.severity {
                Some(DiagnosticSeverity::ERROR) => code.red().bold().to_string(),
                Some(DiagnosticSeverity::WARNING) => code.yellow().bold().to_string(),
                Some(DiagnosticSeverity::INFORMATION) => code.cyan().to_string(),
                Some(DiagnosticSeverity::HINT) => code.blue().to_string(),
                _ => code.to_string(),
            };
            println!(
                "{}:{}:{}: {} {}",
                path.bold(),
                d.range.start.line + 1,
                d.range.start.character + 1,
                colored_code,
                d.message,
            );
        } else {
            println!(
                "{}:{}:{}: {} {}",
                path,
                d.range.start.line + 1,
                d.range.start.character + 1,
                code,
                d.message,
            );
        }
        if let Some(related) = &d.related_information {
            for rel in related {
                let rel_path = uri_to_display_path(rel.location.uri.as_str());
                println!(
                    "  --> {}:{}:{}",
                    rel_path,
                    rel.location.range.start.line + 1,
                    rel.location.range.start.character + 1,
                );
            }
        }
    }

    let summary = if errors == 0 && warnings == 0 && diags.is_empty() {
        "All checks passed.".to_owned()
    } else if errors > 0 && warnings > 0 {
        format!(
            "Found {} error{} and {} warning{}.",
            errors,
            if errors == 1 { "" } else { "s" },
            warnings,
            if warnings == 1 { "" } else { "s" },
        )
    } else if errors > 0 {
        format!(
            "Found {} error{}.",
            errors,
            if errors == 1 { "" } else { "s" }
        )
    } else if warnings > 0 {
        format!(
            "Found {} warning{}.",
            warnings,
            if warnings == 1 { "" } else { "s" }
        )
    } else {
        let n = diags.len();
        format!("Found {} notice{}.", n, if n == 1 { "" } else { "s" })
    };

    if color {
        if errors > 0 {
            eprintln!("{}", summary.as_str().red().bold());
        } else if warnings > 0 {
            eprintln!("{}", summary.as_str().yellow().bold());
        } else {
            eprintln!("{}", summary.as_str().green().bold());
        }
    } else {
        eprintln!("{}", summary);
    }
}

fn print_json(diags: &[(String, Diagnostic)], fix_mode: bool) {
    for (uri, d) in diags {
        let related: Vec<serde_json::Value> = d
            .related_information
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .map(|r| {
                serde_json::json!({
                    "uri": r.location.uri.as_str(),
                    "range": {
                        "start": { "line": r.location.range.start.line, "character": r.location.range.start.character },
                        "end": { "line": r.location.range.end.line, "character": r.location.range.end.character },
                    },
                    "message": r.message,
                })
            })
            .collect();

        let mut obj = serde_json::json!({
            "file": uri,
            "range": {
                "start": { "line": d.range.start.line, "character": d.range.start.character },
                "end": { "line": d.range.end.line, "character": d.range.end.character },
            },
            "severity": severity_str(d.severity),
            "code": code_str(&d.code),
            "message": d.message,
            "related": related,
        });
        if fix_mode {
            // Fixed findings are re-analyzed away, so every reported finding is unapplied.
            obj["applied"] = serde_json::Value::Bool(false);
        }
        println!("{}", serde_json::to_string(&obj).unwrap_or_default());
    }
}

fn severity_str(sev: Option<DiagnosticSeverity>) -> &'static str {
    match sev {
        Some(DiagnosticSeverity::ERROR) => "error",
        Some(DiagnosticSeverity::WARNING) => "warning",
        Some(DiagnosticSeverity::INFORMATION) => "info",
        Some(DiagnosticSeverity::HINT) => "hint",
        _ => "note",
    }
}

fn code_str(code: &Option<NumberOrString>) -> &str {
    match code {
        Some(tower_lsp_server::ls_types::NumberOrString::String(s)) => s.as_str(),
        _ => "",
    }
}

pub fn uri_to_display_path(uri: &str) -> String {
    let abs = uri.strip_prefix("file://").unwrap_or(uri);
    if let Ok(cwd) = std::env::current_dir()
        && let Some(cwd_str) = cwd.to_str()
    {
        let prefix = format!("{}/", cwd_str);
        if let Some(rel) = abs.strip_prefix(prefix.as_str()) {
            return rel.to_owned();
        }
    }
    abs.to_owned()
}

/// Locate the workspace root. A directory is the root itself (no climbing, so only that
/// tree is analysed); a file climbs to the nearest ancestor with pyproject.toml or .git.
pub fn find_workspace_root(path: &Path) -> PathBuf {
    let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    if canonical.is_dir() {
        return canonical;
    }
    let dir = canonical.parent().unwrap_or(&canonical);
    let mut cursor = dir;
    loop {
        if cursor.join("pyproject.toml").exists() || cursor.join(".git").exists() {
            return cursor.to_path_buf();
        }
        match cursor.parent() {
            Some(p) => cursor = p,
            None => return dir.to_path_buf(),
        }
    }
}

pub async fn scan(state: &Arc<WorkspaceState>, root: &std::path::Path) {
    let (client_fixtures, scan_ignore) = {
        let cfg = state.config.read().await;
        (cfg.client_fixtures.clone(), cfg.scan_ignore.clone())
    };
    let enc = crate::offset::Encoding::Utf8;
    for entry in walkdir::WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|entry| {
            !entry.file_type().is_dir()
                || !crate::server::is_ignored_scan_directory(entry.path(), &scan_ignore)
        })
        .filter_map(|e| e.ok())
    {
        let path = entry.path();
        let ext = path.extension().and_then(|x| x.to_str()).unwrap_or("");
        let filename = path.file_name().and_then(|x| x.to_str()).unwrap_or("");

        if ext == "py" {
            if let Ok(bytes) = std::fs::read(path)
                && let Some(uri) = crate::uri::path_to_uri(path)
            {
                let is_test = crate::server::is_test_file(&uri, root);
                let tree = crate::parsing::parse_file(&bytes);
                let facts = crate::server::extract_all_facts(
                    &bytes,
                    &tree,
                    &uri,
                    is_test,
                    &client_fixtures,
                    enc,
                );
                state.file_facts.insert(uri, facts);
                state.bump_generation();
            }
        } else if crate::server::is_env_filename(filename)
            && let Ok(src) = std::fs::read_to_string(path)
            && let Some(uri) = crate::uri::path_to_uri(path)
        {
            let entries = crate::parsing::dotenv::parse(&src, &uri);
            state.env_file_entries.insert(uri, entries);
            state.bump_generation();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::is_ignored_scan_directory;
    use tower_lsp_server::ls_types::{
        Diagnostic, DiagnosticSeverity, NumberOrString, Position, Range,
    };

    fn make_diag(sev: DiagnosticSeverity, code: &str) -> Diagnostic {
        Diagnostic {
            range: Range {
                start: Position::new(0, 0),
                end: Position::new(0, 10),
            },
            severity: Some(sev),
            code: Some(NumberOrString::String(code.to_owned())),
            source: Some("fastapi-lsp".to_owned()),
            message: format!("test diagnostic for {code}"),
            ..Default::default()
        }
    }

    #[test]
    fn scan_skips_generated_and_dependency_directories() {
        let ignore = crate::config::DEFAULT_IGNORED_SCAN_DIRECTORIES
            .iter()
            .map(|s| (*s).to_owned())
            .collect::<Vec<_>>();
        assert!(is_ignored_scan_directory(
            std::path::Path::new("/project/frontend/node_modules"),
            &ignore
        ));
        assert!(is_ignored_scan_directory(
            std::path::Path::new("/project/.claude"),
            &ignore
        ));
        assert!(!is_ignored_scan_directory(
            std::path::Path::new("/project/src"),
            &ignore
        ));
    }

    #[test]
    fn scan_respects_configured_worktree_ignore() {
        let ignore = vec![".worktrees".to_owned()];
        assert!(is_ignored_scan_directory(
            std::path::Path::new("/project/.worktrees"),
            &ignore
        ));
        assert!(!is_ignored_scan_directory(
            std::path::Path::new("/project/.git"),
            &ignore
        ));
    }

    #[test]
    fn severity_str_mapping() {
        assert_eq!(severity_str(Some(DiagnosticSeverity::ERROR)), "error");
        assert_eq!(severity_str(Some(DiagnosticSeverity::WARNING)), "warning");
        assert_eq!(severity_str(Some(DiagnosticSeverity::INFORMATION)), "info");
        assert_eq!(severity_str(Some(DiagnosticSeverity::HINT)), "hint");
        assert_eq!(severity_str(None), "note");
    }

    #[test]
    fn code_str_extracts_string_code() {
        let d = make_diag(DiagnosticSeverity::WARNING, "route/duplicate");
        assert_eq!(code_str(&d.code), "route/duplicate");
    }

    #[test]
    fn code_str_empty_for_number_code() {
        let code = Some(NumberOrString::Number(42));
        assert_eq!(code_str(&code), "");
    }

    #[test]
    fn uri_to_display_path_strips_file_prefix() {
        assert_eq!(
            uri_to_display_path("file:///project/app/main.py"),
            "/project/app/main.py"
        );
    }

    #[test]
    fn has_findings_true_for_warning() {
        let diags = [(
            "file:///a.py".to_owned(),
            make_diag(DiagnosticSeverity::WARNING, "route/duplicate"),
        )];
        let has = diags.iter().any(|(_, d)| {
            matches!(
                d.severity,
                Some(DiagnosticSeverity::ERROR) | Some(DiagnosticSeverity::WARNING)
            )
        });
        assert!(has);
    }

    #[test]
    fn has_findings_false_for_info_only() {
        let diags = [(
            "file:///a.py".to_owned(),
            make_diag(DiagnosticSeverity::INFORMATION, "env/undefined-key"),
        )];
        let has = diags.iter().any(|(_, d)| {
            matches!(
                d.severity,
                Some(DiagnosticSeverity::ERROR) | Some(DiagnosticSeverity::WARNING)
            )
        });
        assert!(!has, "Info-only diags should not set has_findings");
    }

    #[test]
    fn has_findings_false_for_hint_only() {
        let diags = [(
            "file:///a.py".to_owned(),
            make_diag(DiagnosticSeverity::HINT, "route/arg-missing-param"),
        )];
        let has = diags.iter().any(|(_, d)| {
            matches!(
                d.severity,
                Some(DiagnosticSeverity::ERROR) | Some(DiagnosticSeverity::WARNING)
            )
        });
        assert!(!has, "Hint-only diags should not set has_findings");
    }

    #[test]
    fn json_output_is_one_object_per_line() {
        // Capture is hard in unit tests; verify the structure is valid JSON.
        let diags = vec![
            (
                "file:///a.py".to_owned(),
                make_diag(DiagnosticSeverity::WARNING, "route/duplicate"),
            ),
            (
                "file:///b.py".to_owned(),
                make_diag(DiagnosticSeverity::ERROR, "di/cycle"),
            ),
        ];
        // Build the JSON manually for each entry and verify it parses.
        for (uri, d) in &diags {
            let related: Vec<serde_json::Value> = vec![];
            let obj = serde_json::json!({
                "file": uri,
                "range": {
                    "start": { "line": d.range.start.line, "character": d.range.start.character },
                    "end": { "line": d.range.end.line, "character": d.range.end.character },
                },
                "severity": severity_str(d.severity),
                "code": code_str(&d.code),
                "message": d.message,
                "related": related,
            });
            let line = serde_json::to_string(&obj).unwrap();
            // Each line is a single, compact JSON object (no newlines inside)
            assert!(
                !line.contains('\n'),
                "JSON output must be single-line per entry"
            );
            // Parses back correctly
            let parsed: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_eq!(parsed["code"].as_str().unwrap(), code_str(&d.code));
        }
    }

    const BAD_ROUTE: &str = "from fastapi import FastAPI\n\napp = FastAPI()\n\n\n@app.get(\"/items/{item_id}\")\ndef read(item_idd: str):\n    return item_idd\n";

    fn args(path: PathBuf, fix: bool) -> CheckArgs {
        CheckArgs {
            path,
            format: OutputFormat::Text,
            only: vec![],
            ignore: vec![],
            fix,
        }
    }

    #[tokio::test]
    async fn single_file_with_dot_segments_matches_scan_uri() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("pyproject.toml"), "").unwrap();
        std::fs::write(dir.path().join("main.py"), BAD_ROUTE).unwrap();
        let path = dir.path().join(".").join("main.py");
        assert_eq!(run(args(path, false)).await, 1);
    }

    #[tokio::test]
    async fn missing_path_exits_two() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(run(args(dir.path().join("nope.py"), false)).await, 2);
    }

    #[tokio::test]
    async fn fix_renames_parameter_in_signature_and_body_then_exits_clean() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("pyproject.toml"), "").unwrap();
        let file = dir.path().join("main.py");
        std::fs::write(&file, BAD_ROUTE).unwrap();
        assert_eq!(run(args(file.clone(), true)).await, 0);
        let fixed = std::fs::read_to_string(&file).unwrap();
        assert!(fixed.contains("def read(item_id: str):"), "{fixed}");
        assert!(fixed.contains("return item_id\n"), "{fixed}");
    }

    #[tokio::test]
    async fn directory_argument_is_the_workspace_root() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("pyproject.toml"), "").unwrap();
        let sub = dir.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(dir.path().join("outside.py"), BAD_ROUTE).unwrap();
        std::fs::write(sub.join("inside.py"), "x = 1\n").unwrap();

        let root = find_workspace_root(&sub);
        assert_eq!(root, sub.canonicalize().unwrap());
        let (_, diags) = analyze(&root, None, &[], &[]).await;
        assert!(diags.is_empty(), "{diags:?}");
        assert_eq!(run(args(sub, false)).await, 0);
    }

    #[tokio::test]
    async fn diagnostics_are_sorted_by_file_line_column_code() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["b.py", "a.py", "c.py"] {
            std::fs::write(dir.path().join(name), BAD_ROUTE).unwrap();
        }
        let root = dir.path().canonicalize().unwrap();
        let (_, diags) = analyze(&root, None, &[], &[]).await;
        assert!(diags.len() >= 3, "{diags:?}");
        let keys: Vec<_> = diags
            .iter()
            .map(|(u, d)| {
                (
                    u.clone(),
                    d.range.start.line,
                    d.range.start.character,
                    code_str(&d.code).to_owned(),
                )
            })
            .collect();
        let mut sorted = keys.clone();
        sorted.sort();
        assert_eq!(keys, sorted);
    }

    #[tokio::test]
    async fn dependency_module_without_fastapi_import_is_indexed() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("dep.py"),
            "def get_db(item_id: str):\n    return item_id\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("main.py"),
            "from fastapi import FastAPI, Depends\nfrom dep import get_db\n\napp = FastAPI()\n\n\n@app.get(\"/items/{item_id}\")\ndef read(db=Depends(get_db)):\n    return db\n",
        )
        .unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (state, diags) = analyze(&root, None, &[], &[]).await;
        assert_eq!(state.file_facts.len(), 2);
        assert!(
            !diags
                .iter()
                .any(|(_, d)| code_str(&d.code) == "route/param-missing-arg"),
            "{diags:?}"
        );
    }
}
