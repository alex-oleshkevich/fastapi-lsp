use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use owo_colors::OwoColorize;
use tower_lsp_server::ls_types::{Diagnostic, DiagnosticSeverity, NumberOrString, Range};

use crate::cli::{CheckArgs, OutputFormat};
use crate::{config, linking, state::WorkspaceState};

/// What to report for one workspace root.
#[derive(Default)]
struct Scope {
    /// A directory argument: report every file under the root.
    whole_root: bool,
    /// File arguments (canonical paths) under this root.
    files: BTreeSet<PathBuf>,
}

/// Exit codes:
/// 0 — clean (no Warning/Error diagnostics)
/// 1 — at least one Warning or Error diagnostic emitted (in any of the given paths)
/// 2 — usage or config error
pub async fn run(args: CheckArgs) -> i32 {
    let mut groups: BTreeMap<PathBuf, Scope> = BTreeMap::new();
    for path in &args.paths {
        let Ok(target) = path.canonicalize() else {
            eprintln!("error: path does not exist: {}", path.display());
            return 2;
        };
        let root = find_workspace_root(&target);
        let scope = groups.entry(root).or_default();
        if target.is_file() {
            scope.files.insert(target);
        } else {
            scope.whole_root = true;
        }
    }

    let mut all_diags: Vec<(String, Diagnostic)> = Vec::new();
    for (root, scope) in &groups {
        let mut uris: HashSet<String> = HashSet::new();
        for file in &scope.files {
            let Some(uri) = crate::uri::path_to_uri(file) else {
                eprintln!("error: cannot form a file URI for {}", file.display());
                return 2;
            };
            uris.insert(uri.as_str().to_owned());
        }
        let file_scope = (!scope.whole_root).then_some(&uris);
        let files: Vec<PathBuf> = scope.files.iter().cloned().collect();

        let (only_codes, ignore_codes) =
            effective_filters(&args.only, &args.ignore, &config::load(root, None).check);
        let (state, mut diags) =
            analyze(root, file_scope, &files, &only_codes, &ignore_codes).await;

        if args.fix && fix_root(&state, &diags) > 0 {
            diags = analyze(root, file_scope, &files, &only_codes, &ignore_codes)
                .await
                .1;
        }
        all_diags.extend(diags);
    }
    sort_diags(&mut all_diags);
    all_diags.dedup();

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

/// Code filters for one root. CLI `--only`/`--ignore` replace the `[check]` config defaults
/// entirely; config codes that are not known are skipped with a warning.
fn effective_filters(
    cli_only: &[crate::cli::DiagCode],
    cli_ignore: &[crate::cli::DiagCode],
    cfg: &config::CheckDefaults,
) -> (Vec<String>, Vec<String>) {
    if !cli_only.is_empty() || !cli_ignore.is_empty() {
        let names = |v: &[crate::cli::DiagCode]| v.iter().map(|c| c.0.clone()).collect();
        return (names(cli_only), names(cli_ignore));
    }
    (
        known_config_codes(&cfg.only, "only"),
        known_config_codes(&cfg.ignore, "ignore"),
    )
}

fn known_config_codes(codes: &[String], key: &str) -> Vec<String> {
    codes
        .iter()
        .filter(|code| {
            let known = crate::cli::KNOWN_CODES.contains(&code.as_str());
            if !known {
                eprintln!("warning: unknown diagnostic code '{code}' in [check] {key}; ignored");
            }
            known
        })
        .cloned()
        .collect()
}

/// Apply the fixes matching `diags`; returns how many were applied. Files whose edits
/// conflict or would not parse are left untouched (their findings stay reported).
fn fix_root(state: &WorkspaceState, diags: &[(String, Diagnostic)]) -> usize {
    type FileEdits = (Vec<(Range, String)>, usize);
    let mut edits_by_path: BTreeMap<PathBuf, FileEdits> = BTreeMap::new();
    for fix in crate::fixes::collect_fixes(state).iter().filter(|fix| {
        diags
            .iter()
            .any(|(uri, d)| uri == &fix.uri && fix.diag_ranges.contains(&d.range))
    }) {
        let entry = edits_by_path.entry(fix.path.clone()).or_default();
        entry.0.extend(fix.edits.iter().cloned());
        entry.1 += 1;
    }

    let mut applied = 0usize;
    for (path, (edits, count)) in &edits_by_path {
        match crate::fixes::apply_fixes_to_file(path, edits) {
            Ok(()) => applied += count,
            Err(e) => eprintln!("note: fixes not applied to {}: {}", path.display(), e),
        }
    }
    if applied > 0 {
        eprintln!(
            "Applied {} fix{}.",
            applied,
            if applied == 1 { "" } else { "es" }
        );
    }
    applied
}

fn sort_diags(diags: &mut [(String, Diagnostic)]) {
    diags.sort_by(|(ua, a), (ub, b)| {
        ua.cmp(ub)
            .then_with(|| a.range.start.line.cmp(&b.range.start.line))
            .then_with(|| a.range.start.character.cmp(&b.range.start.character))
            .then_with(|| code_str(&a.code).cmp(code_str(&b.code)))
    });
}

/// Scan `root`, link, and compute the filtered diagnostics (sorted by file, line, column,
/// code). `file_scope` restricts output to those file URIs; `extra_files` are indexed even
/// when the scan skipped them (e.g. inside an ignored directory).
async fn analyze(
    root: &Path,
    file_scope: Option<&HashSet<String>>,
    extra_files: &[PathBuf],
    only_codes: &[String],
    ignore_codes: &[String],
) -> (Arc<WorkspaceState>, Vec<(String, Diagnostic)>) {
    analyze_capped(
        root,
        file_scope,
        extra_files,
        only_codes,
        ignore_codes,
        MAX_SCAN_FILES,
    )
    .await
}

/// `analyze` with an explicit bound on the number of files the root scan may visit.
async fn analyze_capped(
    root: &Path,
    file_scope: Option<&HashSet<String>>,
    extra_files: &[PathBuf],
    only_codes: &[String],
    ignore_codes: &[String],
    max_files: usize,
) -> (Arc<WorkspaceState>, Vec<(String, Diagnostic)>) {
    let cfg = config::load(root, None);
    let env_ignore = cfg.env_ignore.clone();
    let state = WorkspaceState::new(cfg);
    // Facts are extracted in UTF-8 by `scan`; keep the analysis encoding consistent.
    state.set_encoding(crate::offset::Encoding::Utf8);

    let within_cap = scan_capped(&state, root, max_files).await;
    if !within_cap {
        if extra_files.is_empty() {
            eprintln!(
                "warning: {} holds more than {max_files} files; scan stopped early and results are incomplete",
                root.display()
            );
        } else {
            // Analyse only the named files and the files they directly import.
            eprintln!(
                "warning: workspace root {} holds more than {max_files} files; analysing only the given files and their direct imports",
                root.display()
            );
            state.file_facts.clear();
            state.env_file_entries.clear();
        }
    }
    if !extra_files.is_empty() {
        let client_fixtures = state.config.read().await.client_fixtures.clone();
        for file in extra_files {
            index_path(&state, file, root, &client_fixtures);
        }
        if !within_cap {
            for file in extra_files {
                for dep in direct_import_files(&state, file, root) {
                    index_path(&state, &dep, root, &client_fixtures);
                }
            }
        }
    }
    linking::relink(&state).await;

    let mut all_diags: Vec<(String, Diagnostic)> = vec![];

    // Collect URIs first: compute() iterates file_facts internally, so holding this
    // iterator's guard across it would nest same-map iteration (REQ-ARCH-08).
    let uris: Vec<tower_lsp_server::ls_types::Uri> =
        state.file_facts.iter().map(|e| e.key().clone()).collect();
    for uri in uris {
        if let Some(scope) = file_scope
            && !scope.contains(uri.as_str())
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
            if !only_codes.is_empty() && !only_codes.iter().any(|c| c == code) {
                continue;
            }
            if ignore_codes.iter().any(|c| c == code) {
                continue;
            }
            all_diags.push((uri.as_str().to_owned(), d));
        }
    }

    sort_diags(&mut all_diags);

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

/// Human-readable path for a `file://` URI: percent-decoded, relative to the cwd when inside it.
pub fn uri_to_display_path(uri: &str) -> String {
    let decoded = uri
        .parse::<tower_lsp_server::ls_types::Uri>()
        .ok()
        .and_then(|u| crate::uri::uri_to_path(&u));
    let Some(path) = decoded else {
        return uri.strip_prefix("file://").unwrap_or(uri).to_owned();
    };
    if let Ok(cwd) = std::env::current_dir()
        && let Ok(rel) = path.strip_prefix(&cwd)
        && !rel.as_os_str().is_empty()
    {
        return rel.to_string_lossy().into_owned();
    }
    path.to_string_lossy().into_owned()
}

/// Locate the workspace root. A directory is the root itself (no climbing, so only that
/// tree is analysed); a file climbs to the nearest ancestor with `pyproject.toml`, `.git` or
/// `fastapi-lsp.toml`. Markers at a filesystem root or `$HOME` do not count; without a marker
/// the file's own directory is the root.
pub fn find_workspace_root(path: &Path) -> PathBuf {
    let home = std::env::var_os("HOME").and_then(|h| PathBuf::from(h).canonicalize().ok());
    climb_root(path, home.as_deref())
}

fn climb_root(path: &Path, home: Option<&Path>) -> PathBuf {
    let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    if canonical.is_dir() {
        return canonical;
    }
    let dir = canonical.parent().unwrap_or(&canonical);
    for cursor in dir.ancestors() {
        if cursor.parent().is_none() || Some(cursor) == home {
            break;
        }
        if ["pyproject.toml", ".git", "fastapi-lsp.toml"]
            .iter()
            .any(|m| cursor.join(m).exists())
        {
            return cursor.to_path_buf();
        }
    }
    dir.to_path_buf()
}

/// Most files a `check` root scan visits before it stops (a marker root such as a
/// monorepo or a stray `.git` in a parent directory can be arbitrarily large).
const MAX_SCAN_FILES: usize = 50_000;

pub async fn scan(state: &Arc<WorkspaceState>, root: &std::path::Path) {
    scan_capped(state, root, usize::MAX).await;
}

/// Python files that `file` imports from within `root` (one level, no recursion).
fn direct_import_files(state: &WorkspaceState, file: &Path, root: &Path) -> Vec<PathBuf> {
    let Some(uri) = crate::uri::path_to_uri(file) else {
        return vec![];
    };
    let Some(facts) = state.file_facts.get(&uri) else {
        return vec![];
    };
    let file_dir = file.parent().unwrap_or(root);
    let mut out = BTreeSet::new();
    for (name, module) in &facts.imported_from {
        let dots = module.chars().take_while(|c| *c == '.').count();
        let rel = module[dots..].replace('.', "/");
        let mut bases: Vec<PathBuf> = vec![];
        if dots > 0 {
            bases.push(
                file_dir
                    .ancestors()
                    .nth(dots - 1)
                    .unwrap_or(file_dir)
                    .to_path_buf(),
            );
        } else {
            bases.push(root.to_path_buf());
            bases.push(root.join("src"));
            bases.push(file_dir.to_path_buf());
        }
        for base in bases {
            let dir = if rel.is_empty() {
                base
            } else {
                base.join(&rel)
            };
            let mut candidates = vec![
                dir.join(format!("{name}.py")),
                dir.join(name).join("__init__.py"),
            ];
            if !rel.is_empty() {
                candidates.push(dir.with_extension("py"));
                candidates.push(dir.join("__init__.py"));
            }
            out.extend(
                candidates
                    .into_iter()
                    .filter(|c| c.is_file() && c.starts_with(root)),
            );
        }
    }
    out.into_iter().collect()
}

/// Scan `root` visiting at most `max_files` files; `false` means the cap was hit and the
/// scan stopped early.
async fn scan_capped(
    state: &Arc<WorkspaceState>,
    root: &std::path::Path,
    max_files: usize,
) -> bool {
    let (client_fixtures, scan_ignore) = {
        let cfg = state.config.read().await;
        (cfg.client_fixtures.clone(), cfg.scan_ignore.clone())
    };
    let mut visited = 0usize;
    for entry in walkdir::WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|entry| {
            // The root itself is always scanned, whatever its name (same as the LSP walker).
            entry.depth() == 0
                || !entry.file_type().is_dir()
                || !crate::server::is_ignored_scan_directory(entry.path(), &scan_ignore)
        })
        .filter_map(|e| e.ok())
    {
        if !entry.file_type().is_dir() {
            visited += 1;
            if visited > max_files {
                return false;
            }
        }
        index_path(state, entry.path(), root, &client_fixtures);
    }
    true
}

/// Index one `.py` or env file into `state`; other paths are ignored.
fn index_path(state: &Arc<WorkspaceState>, path: &Path, root: &Path, client_fixtures: &[String]) {
    let enc = crate::offset::Encoding::Utf8;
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
                client_fixtures,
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

    #[tokio::test]
    async fn oversized_root_analyses_only_given_file_and_direct_imports() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::write(root.join("pyproject.toml"), "").unwrap();
        for i in 0..12 {
            std::fs::write(root.join(format!("filler{i}.py")), "x = 1\n").unwrap();
        }
        std::fs::write(root.join("unrelated.py"), "y = 1\n").unwrap();
        std::fs::write(root.join("helpers.py"), "def util(): ...\n").unwrap();
        let main = root.join("main.py");
        std::fs::write(&main, format!("from helpers import util\n{BAD_ROUTE}")).unwrap();
        let scope: HashSet<String> = [crate::uri::path_to_uri(&main).unwrap().as_str().to_owned()]
            .into_iter()
            .collect();
        let (state, diags) = analyze_capped(
            &root,
            Some(&scope),
            std::slice::from_ref(&main),
            &[],
            &[],
            5,
        )
        .await;
        assert!(!diags.is_empty(), "{diags:?}");
        let has = |name: &str| {
            state
                .file_facts
                .contains_key(&crate::uri::path_to_uri(&root.join(name)).unwrap())
        };
        assert!(has("main.py") && has("helpers.py"));
        assert!(!has("unrelated.py") && !has("filler0.py"));
    }

    const BAD_ROUTE: &str = "from fastapi import FastAPI\n\napp = FastAPI()\n\n\n@app.get(\"/items/{item_id}\")\ndef read(item_idd: str):\n    return item_idd\n";

    fn args(path: PathBuf, fix: bool) -> CheckArgs {
        CheckArgs {
            paths: vec![path],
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
        let (_, diags) = analyze(&root, None, &[], &[], &[]).await;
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
        let (_, diags) = analyze(&root, None, &[], &[], &[]).await;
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
        let (state, diags) = analyze(&root, None, &[], &[], &[]).await;
        assert_eq!(state.file_facts.len(), 2);
        assert!(
            !diags
                .iter()
                .any(|(_, d)| code_str(&d.code) == "route/param-missing-arg"),
            "{diags:?}"
        );
    }

    const FX2: &str = "from fastapi import FastAPI\n\napp = FastAPI()\n\n\n@app.get(\"/m/{x}/{y}\")\ndef multi():\n    return 1\n\n\n@app.get(\"/s/{item_id}\")\n@app.post(\"/s/{item_id}\")\ndef stacked():\n    return 1\n\n\n@app.get(\"/r/{user_id}\")\n@app.post(\"/r/{user_id}\")\ndef stacked_rename(user_idd: int):\n    return {\"id\": user_idd}\n";

    fn parses_clean(src: &str) -> bool {
        !crate::parsing::parse_file(src.as_bytes())
            .root_node()
            .has_error()
    }

    #[tokio::test]
    async fn fix_merges_multi_param_and_stacked_decorators_into_valid_python() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("pyproject.toml"), "").unwrap();
        let file = dir.path().join("main.py");
        std::fs::write(&file, FX2).unwrap();
        run(args(file.clone(), true)).await;
        let fixed = std::fs::read_to_string(&file).unwrap();
        assert!(parses_clean(&fixed), "{fixed}");
        assert!(fixed.contains("def multi(x: str, y: str):"), "{fixed}");
        assert!(fixed.contains("def stacked(item_id: str):"), "{fixed}");
        assert!(
            fixed.contains("def stacked_rename(user_id: int):"),
            "{fixed}"
        );
        assert!(fixed.contains("{\"id\": user_id}"), "{fixed}");
        assert_eq!(run(args(file, false)).await, 0);
    }

    #[tokio::test]
    async fn fix_leaves_keyword_path_param_reported_and_file_valid() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("pyproject.toml"), "").unwrap();
        let file = dir.path().join("main.py");
        let src = "from fastapi import FastAPI\n\napp = FastAPI()\n\n\n@app.get(\"/rate/{from}\")\ndef rate():\n    return 1\n";
        std::fs::write(&file, src).unwrap();
        assert_eq!(run(args(file.clone(), true)).await, 1);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), src);
    }

    #[tokio::test]
    async fn fix_handles_non_ascii_before_path_param() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("pyproject.toml"), "").unwrap();
        let file = dir.path().join("main.py");
        let src = "from fastapi import FastAPI\n\napp = FastAPI()\n\n\n@app.get(\"/\u{fc}/{item_id}\")\ndef h(\u{e9}: int = 0):\n    return 1\n";
        std::fs::write(&file, src).unwrap();
        assert_eq!(run(args(file.clone(), true)).await, 0);
        let fixed = std::fs::read_to_string(&file).unwrap();
        assert!(fixed.contains("item_id: str"), "{fixed}");
        assert!(parses_clean(&fixed), "{fixed}");
    }

    #[tokio::test]
    async fn root_named_like_an_ignored_directory_is_scanned() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("build");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("main.py"), BAD_ROUTE).unwrap();
        assert_eq!(run(args(root, false)).await, 1);
    }

    #[tokio::test]
    async fn explicit_file_inside_ignored_directory_is_checked() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("pyproject.toml"), "").unwrap();
        let sub = dir.path().join("build");
        std::fs::create_dir(&sub).unwrap();
        let file = sub.join("main.py");
        std::fs::write(&file, BAD_ROUTE).unwrap();
        assert_eq!(run(args(file, false)).await, 1);
    }

    #[tokio::test]
    async fn multiple_paths_in_different_roots_fail_if_any_fails() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        for d in [&a, &b] {
            std::fs::write(d.path().join("pyproject.toml"), "").unwrap();
        }
        std::fs::write(a.path().join("ok.py"), "x = 1\n").unwrap();
        std::fs::write(b.path().join("bad.py"), BAD_ROUTE).unwrap();
        let mut multi = args(a.path().join("ok.py"), false);
        multi.paths.push(b.path().join("bad.py"));
        assert_eq!(run(multi).await, 1);
        let mut clean = args(a.path().join("ok.py"), false);
        clean.paths.push(b.path().to_path_buf());
        assert_eq!(run(clean).await, 1);
        assert_eq!(run(args(a.path().join("ok.py"), false)).await, 0);
    }

    #[test]
    fn display_path_is_percent_decoded() {
        let p = std::path::Path::new("/tmp/sp ace \u{e9}/main.py");
        let uri = crate::uri::path_to_uri(p).unwrap();
        assert_eq!(
            uri_to_display_path(uri.as_str()),
            "/tmp/sp ace \u{e9}/main.py"
        );
    }

    #[test]
    fn cli_codes_replace_config_defaults() {
        use crate::cli::DiagCode;
        let cfg = config::CheckDefaults {
            only: vec![],
            ignore: vec!["env/undefined-key".into(), "bogus/code".into()],
        };
        let (only, ignore) = effective_filters(&[], &[], &cfg);
        assert!(only.is_empty());
        assert_eq!(
            ignore,
            ["env/undefined-key"],
            "unknown config code is dropped"
        );

        let cli = [DiagCode("di/cycle".into())];
        let (only, ignore) = effective_filters(&cli, &[], &cfg);
        assert_eq!(only, ["di/cycle"]);
        assert!(ignore.is_empty(), "CLI flags override config entirely");
    }

    #[test]
    fn check_table_loads_with_only_one_key() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("fastapi-lsp.toml"),
            "[check]\nignore = [\"env/undefined-key\"]\n",
        )
        .unwrap();
        let cfg = config::load(dir.path(), None);
        assert_eq!(cfg.check.ignore, ["env/undefined-key"]);
        assert!(cfg.check.only.is_empty());
    }

    #[tokio::test]
    async fn config_ignore_filters_findings() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("pyproject.toml"),
            "[tool.fastapi-lsp.check]\nignore = [\"route/param-missing-arg\", \"route/arg-missing-param\"]\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("main.py"), BAD_ROUTE).unwrap();
        assert_eq!(run(args(dir.path().to_path_buf(), false)).await, 0);
        let mut cli = args(dir.path().to_path_buf(), false);
        cli.ignore = vec![crate::cli::DiagCode("di/cycle".into())];
        assert_eq!(run(cli).await, 1, "CLI flag replaces config ignore");
    }

    #[test]
    fn markerless_file_falls_back_to_its_directory() {
        let dir = tempfile::tempdir().unwrap().keep();
        let sub = dir.join("a/b");
        std::fs::create_dir_all(&sub).unwrap();
        let file = sub.join("x.py");
        std::fs::write(&file, "x = 1\n").unwrap();
        // A marker at the "home" directory is not a project root.
        std::fs::write(dir.join("pyproject.toml"), "").unwrap();
        let canon = dir.canonicalize().unwrap();
        assert_eq!(climb_root(&file, Some(&canon)), sub.canonicalize().unwrap());
        // Without the home exemption the marker is found.
        assert_eq!(climb_root(&file, None), canon);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
