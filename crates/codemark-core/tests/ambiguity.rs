//! How well generated queries tell look-alike code apart (#350).
//!
//! Two layers share one classifier ([`codemark_core::query::classify`]), and a
//! third records what the generator writes:
//!
//! 1. **Fixture tests** check the kinds of ambiguity we know about. Each
//!    directory under `tests/fixtures/ambiguity/` is one category: where in
//!    the tree the difference between look-alikes lives. It holds a small
//!    source file per language and a `cases.toml` listing each target's lines
//!    and its expected outcome. Targets live in the sidecar file, not marker
//!    comments, because comments are tree nodes and would change the queries.
//!
//!    A case's `expect` is the goal. While a fix is pending, `today` records
//!    the current outcome, and the test checks *that*: a case that flips must
//!    have its `today` removed, so progress can't go unrecorded.
//!
//! 2. **The sweep** bookmarks every landmark declaration in the committed
//!    fixture corpus (`tests/fixtures/<lang>/`) and compares each outcome and
//!    query digest with `sweep-baseline.txt`. Any difference fails: a new
//!    ambiguity or wrong node is a regression, a fixed one is progress to
//!    commit, and a changed query for a node that was already unique is churn
//!    that would orphan users' existing bookmarks. Regenerate the baseline
//!    with `UPDATE_SWEEP=1` and review the diff.
//!
//! 3. **Snapshots** of every fixture case's query (or error), one per
//!    category under `tests/snapshots/`. Outcomes say whether look-alikes
//!    were told apart; the snapshots show how. Review changes with
//!    `cargo insta review`.
//!
//! Set `CODEMARK_SWEEP_PATHS` (colon-separated directories) to sweep real
//! repositories too. That run reports counts and failure samples only.
//!
//! Nothing here names a node kind, so the cases hold for downloaded grammars.

#![cfg(feature = "wasm")]

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use codemark_core::parser::languages::{Language, Parser};
use codemark_core::query::classify::{Classification, Outcome, classify, lands_on};
use codemark_core::query::matcher;
use serde::Deserialize;
use sha2::{Digest, Sha256};

fn repo_root() -> PathBuf {
    let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    p.pop();
    p.pop();
    p
}

fn fixtures_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/ambiguity")
}

/// The grammar for `path`, or `None` when it isn't installed.
fn language_for(path: &Path) -> Option<Language> {
    let ext = path.extension()?.to_str()?;
    Language::from_extension(ext)
}

// --- Layer 1: fixture tests -------------------------------------------------

#[derive(Deserialize)]
struct CaseFile {
    case: Vec<Case>,
}

#[derive(Deserialize)]
struct Case {
    file: String,
    /// `"12-14"` or `"7"`, 1-based and inclusive.
    lines: String,
    #[serde(default)]
    note: String,
    expect: String,
    /// The current outcome, while it differs from `expect`.
    today: Option<String>,
    /// Edit the target's body; the stored query must still find it alone.
    edit: Option<Edit>,
    /// Edit a look-alike; the stored query must still find the target alone.
    swap: Option<Swap>,
}

#[derive(Deserialize)]
struct Edit {
    find: String,
    replace: String,
}

#[derive(Deserialize)]
struct Swap {
    lines: String,
    find: String,
    replace: String,
}

fn parse_lines(spec: &str) -> (usize, usize) {
    let (a, b) = spec.split_once('-').unwrap_or((spec, spec));
    (a.trim().parse().expect("line number"), b.trim().parse().expect("line number"))
}

/// Byte range of lines `first..=last` (1-based), without the final newline.
fn line_range(source: &str, (first, last): (usize, usize)) -> (usize, usize) {
    let mut starts = vec![0];
    starts.extend(source.match_indices('\n').map(|(i, _)| i + 1));
    let start = starts[first - 1];
    let end = starts.get(last).map_or(source.len(), |&next| next - 1);
    (start, end)
}

/// `source` with the first `find` inside `lines` replaced.
fn edit_within(source: &str, lines: (usize, usize), find: &str, replace: &str) -> String {
    let (start, end) = line_range(source, lines);
    let offset = source[start..end]
        .find(find)
        .unwrap_or_else(|| panic!("`{find}` not found in lines {lines:?}"));
    let at = start + offset;
    format!("{}{}{}", &source[..at], replace, &source[at + find.len()..])
}

fn parse(lang: &Language, source: &str) -> (tree_sitter::Tree, tree_sitter::Language) {
    let mut parser = Parser::new(lang.clone()).expect("parser");
    let tree = parser.parse(source.as_bytes()).expect("parse");
    (tree, parser.language().clone())
}

/// Run a stored query on edited source: it must still find the target, alone.
fn still_unique(
    lang: &Language,
    source: &str,
    query: &str,
    target_lines: (usize, usize),
) -> Result<(), String> {
    let (tree, ts_lang) = parse(lang, source);
    let matches =
        matcher::run_query(query, &tree, source.as_bytes(), &ts_lang).map_err(|e| e.to_string())?;
    let selection = line_range(source, target_lines);
    match matches.as_slice() {
        [m] if lands_on(source.as_bytes(), m.byte_range, selection) => Ok(()),
        [m] => Err(format!("found line {} instead", m.start_point.0 + 1)),
        _ => Err(format!("{} matches", matches.len())),
    }
}

/// One fixture case's result, kept for the summary table.
struct Ran {
    category: String,
    expect: Outcome,
    got: Outcome,
}

#[test]
fn fixture_cases_get_their_recorded_outcome() {
    let mut failures = Vec::new();
    let mut ran = Vec::new();
    // Per category, what the generator writes for each case: the query, or
    // the error. Compared with insta snapshots once outcomes are checked.
    let mut snapshots = BTreeMap::<String, String>::new();

    let mut categories: Vec<_> = std::fs::read_dir(fixtures_dir())
        .expect("fixtures dir")
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.join("cases.toml").exists())
        .collect();
    categories.sort();

    for dir in categories {
        let category = dir.file_name().unwrap().to_string_lossy().into_owned();
        let cases: CaseFile =
            toml::from_str(&std::fs::read_to_string(dir.join("cases.toml")).unwrap())
                .unwrap_or_else(|e| panic!("{category}/cases.toml: {e}"));

        for case in cases.case {
            let path = dir.join(&case.file);
            let id = format!("{category}/{}:{}", case.file, case.lines);
            // Every fixture language must be installed: a skipped case would
            // let CI pass without checking it.
            let lang = language_for(&path).unwrap_or_else(|| {
                panic!(
                    "{id}: no grammar for this file. Run scripts/fetch-test-grammars.sh, and \
                     add the language there if it is new."
                )
            });
            let source = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{id}: {e}"));
            let lines = parse_lines(&case.lines);
            let (tree, ts_lang) = parse(&lang, &source);
            let result = classify(
                &tree,
                source.as_bytes(),
                line_range(&source, lines),
                &ts_lang,
                lang.profile(),
            );

            let expect = Outcome::parse(&case.expect).unwrap_or_else(|| panic!("{id}: expect"));
            let recorded = match &case.today {
                Some(t) => Outcome::parse(t).unwrap_or_else(|| panic!("{id}: today")),
                None => expect,
            };
            if case.today.is_some() && recorded == expect {
                failures.push(format!("{id}: `today` equals `expect`; remove it"));
            }
            ran.push(Ran { category: category.clone(), expect, got: result.outcome });
            let _ = writeln!(
                snapshots.entry(category.clone()).or_default(),
                "== {}:{} {}{}\n{}\n",
                case.file,
                case.lines,
                result.outcome,
                if case.note.is_empty() { String::new() } else { format!(" -- {}", case.note) },
                result.query.as_deref().unwrap_or(&result.detail).trim_end()
            );

            if result.outcome != recorded {
                let hint = if result.outcome == expect {
                    " -- reached the goal: remove `today`".to_string()
                } else {
                    format!(" -- set `today = \"{}\"` if this is intended", result.outcome)
                };
                failures.push(format!(
                    "{id}: recorded {recorded}, got {}{hint}\n    {}\n{}",
                    result.outcome,
                    describe(&result, &case.note),
                    indent(result.query.as_deref().unwrap_or("")),
                ));
                continue;
            }

            // An ambiguity error has to help: say where the look-alikes are
            // and how to get past them.
            // Every ambiguous fixture is identical code, so the error must
            // point at the duplicates by line, not only at the selection.
            if result.outcome == Outcome::Ambiguous
                && !(result.detail.contains("--query")
                    && result.detail.contains("identical to the code at line"))
            {
                failures.push(format!(
                    "{id}: the error should name the duplicate lines and suggest --query: {}",
                    result.detail
                ));
            }

            // A unique query must keep working after edits, without help from
            // the content hash.
            if result.outcome != Outcome::Unique {
                continue;
            }
            let query = result.query.as_deref().unwrap();
            if let Some(edit) = &case.edit {
                let edited = edit_within(&source, lines, &edit.find, &edit.replace);
                if let Err(e) = still_unique(&lang, &edited, query, lines) {
                    failures.push(format!("{id}: edit check failed: {e}\n{}", indent(query)));
                }
            }
            if let Some(swap) = &case.swap {
                let edited =
                    edit_within(&source, parse_lines(&swap.lines), &swap.find, &swap.replace);
                if let Err(e) = still_unique(&lang, &edited, query, lines) {
                    failures.push(format!("{id}: swap check failed: {e}\n{}", indent(query)));
                }
            }
        }
    }

    eprintln!("{}", summary(&ran));
    assert!(!ran.is_empty(), "no fixture cases ran; run scripts/fetch-test-grammars.sh");
    assert!(failures.is_empty(), "{} case(s) failed:\n\n{}", failures.len(), failures.join("\n\n"));

    // The queries themselves. Outcomes say whether a look-alike was told
    // apart; the snapshot shows *how*, so a brittle discriminator (a local
    // variable's name where a type would do) or any change to a stored query
    // shows up in review. Update with `cargo insta review`.
    for (category, text) in snapshots {
        insta::assert_snapshot!(category, text);
    }
}

fn describe(result: &Classification, note: &str) -> String {
    let mut s = format!("{} match(es)", result.matches);
    if !result.detail.is_empty() {
        let _ = write!(s, "; {}", result.detail);
    }
    if !note.is_empty() {
        let _ = write!(s, " [{note}]");
    }
    s
}

fn indent(text: &str) -> String {
    text.lines().map(|l| format!("      {l}\n")).collect()
}

/// Per category: how many cases reach their goal.
fn summary(ran: &[Ran]) -> String {
    let mut by_category = BTreeMap::<&str, (usize, usize)>::new();
    for r in ran {
        let entry = by_category.entry(&r.category).or_default();
        entry.1 += 1;
        if r.got == r.expect {
            entry.0 += 1;
        }
    }
    let mut s = String::from("ambiguity fixtures: cases at their goal\n");
    for (category, (met, total)) in by_category {
        let _ = writeln!(s, "  {category:<24} {met}/{total}");
    }
    s
}

// --- Layer 2: sweep ---------------------------------------------------------

/// One swept declaration.
struct Swept {
    /// `<path relative to the corpus root>:<line>:<column> <kind>`
    key: String,
    language: String,
    result: Classification,
}

/// Bookmark every landmark declaration in `files`.
fn sweep(root: &Path, files: &[PathBuf]) -> Vec<Swept> {
    let mut out = Vec::new();
    for path in files {
        let Some(lang) = language_for(path) else { continue };
        let Ok(source) = std::fs::read_to_string(path) else { continue };
        let (tree, ts_lang) = parse(&lang, &source);
        let landmarks = &lang.profile().landmark_kinds;
        let rel = path.strip_prefix(root).unwrap_or(path).to_string_lossy().replace('\\', "/");

        let mut cursor = tree.walk();
        let mut stack = vec![tree.root_node()];
        while let Some(node) = stack.pop() {
            if node.is_named() && landmarks.iter().any(|k| k == node.kind()) {
                let result = classify(
                    &tree,
                    source.as_bytes(),
                    (node.start_byte(), node.end_byte()),
                    &ts_lang,
                    lang.profile(),
                );
                out.push(Swept {
                    key: format!(
                        "{rel}:{}:{} {}",
                        node.start_position().row + 1,
                        node.start_position().column + 1,
                        node.kind()
                    ),
                    language: lang.name().to_string(),
                    result,
                });
            }
            stack.extend(node.children(&mut cursor).collect::<Vec<_>>().into_iter().rev());
        }
    }
    out.sort_by(|a, b| a.key.cmp(&b.key));
    out
}

fn files_under(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut entries: Vec<_> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| Some((e.path(), e.file_type().ok()?)))
        .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    for (path, file_type) in entries {
        let name = path.file_name().unwrap().to_string_lossy();
        if name.starts_with('.') || name == "target" || name == "node_modules" {
            continue;
        }
        // Symlinks are not followed: a link to another checkout would sweep
        // it too, or sweep the same files twice.
        if file_type.is_dir() {
            files_under(&path, out);
        } else if file_type.is_file() {
            out.push(path);
        }
    }
}

/// `language × outcome` counts.
fn counts(swept: &[Swept]) -> String {
    let mut table = BTreeMap::<&str, BTreeMap<Outcome, usize>>::new();
    for s in swept {
        *table.entry(&s.language).or_default().entry(s.result.outcome).or_default() += 1;
    }
    let mut s = format!("{:<12}", "language");
    for o in Outcome::ALL {
        let _ = write!(s, "{:>11}", o.as_str());
    }
    s.push('\n');
    for (lang, row) in table {
        let _ = write!(s, "{lang:<12}");
        for o in Outcome::ALL {
            let _ = write!(s, "{:>11}", row.get(&o).copied().unwrap_or(0));
        }
        s.push('\n');
    }
    s
}

/// One baseline line: key, outcome, and a digest of the query's exact bytes.
/// (Not `content_hash`, which normalizes whitespace: a re-indented query is
/// still churn.)
fn baseline_line(s: &Swept) -> String {
    let digest = s.result.query.as_deref().map_or_else(
        || "-".to_string(),
        |q| Sha256::digest(q.as_bytes()).iter().take(8).map(|b| format!("{b:02x}")).collect(),
    );
    format!("{} {} {}", s.key, s.result.outcome, digest)
}

#[test]
fn sweep_matches_the_committed_baseline() {
    let root = repo_root().join("tests/fixtures");
    let mut files = Vec::new();
    files_under(&root, &mut files);
    files.retain(|p| !p.starts_with(root.join("grammars")));
    let swept = sweep(&root, &files);
    assert!(!swept.is_empty(), "the sweep found no declarations");
    eprintln!("sweep over tests/fixtures:\n{}", counts(&swept));

    let actual: String = swept.iter().map(|s| baseline_line(s) + "\n").collect();
    let baseline_path = fixtures_dir().join("sweep-baseline.txt");
    let wrong: Vec<_> = swept
        .iter()
        .filter(|s| s.result.outcome == Outcome::WrongNode)
        .map(|s| format!("{}: {}", s.key, s.result.detail))
        .collect();
    // Never record a wrong node as the baseline, even when regenerating.
    assert!(wrong.is_empty(), "wrong nodes (must be zero):\n  {}", wrong.join("\n  "));
    if std::env::var_os("UPDATE_SWEEP").is_some() {
        let header = "# Generated by `UPDATE_SWEEP=1 cargo test -p codemark-core --test ambiguity`.\n\
                      # <file>:<line>:<column> <kind> <outcome> <query digest>\n";
        std::fs::write(&baseline_path, format!("{header}{actual}")).unwrap();
        return;
    }
    let expected = std::fs::read_to_string(&baseline_path).unwrap_or_default();
    let parse = |text: &str| -> BTreeMap<String, (String, String)> {
        text.lines()
            .filter(|l| !l.starts_with('#') && !l.is_empty())
            .filter_map(|l| {
                let mut parts = l.rsplitn(3, ' ');
                let digest = parts.next()?.to_string();
                let outcome = parts.next()?.to_string();
                Some((parts.next()?.to_string(), (outcome, digest)))
            })
            .collect()
    };
    let (before, after) = (parse(&expected), parse(&actual));

    let mut regressions = Vec::new();
    let mut improvements = Vec::new();
    let mut churn = Vec::new();
    for key in before.keys().chain(after.keys()).collect::<std::collections::BTreeSet<_>>() {
        let (old, new) = (before.get(key), after.get(key));
        if old == new {
            continue;
        }
        let rank = |o: Option<&(String, String)>| {
            o.and_then(|(o, _)| Outcome::parse(o)).map_or(9, |o| match o {
                Outcome::Unique => 0,
                Outcome::Fallback => 1,
                Outcome::Ambiguous | Outcome::Error => 2,
                Outcome::WrongNode => 3,
            })
        };
        let show = |o: Option<&(String, String)>| {
            o.map_or_else(|| "absent".to_string(), |(o, _)| o.clone())
        };
        let line = format!("{key}: {} -> {}", show(old), show(new));
        match rank(new).cmp(&rank(old)) {
            std::cmp::Ordering::Greater => regressions.push(line),
            std::cmp::Ordering::Less => improvements.push(line),
            std::cmp::Ordering::Equal => churn.push(format!("{line} (query changed)")),
        }
    }
    let mut report = String::new();
    for (title, lines) in [
        ("regressions", &regressions),
        ("improvements (commit them)", &improvements),
        ("query churn on already-unique nodes", &churn),
    ] {
        if !lines.is_empty() {
            let _ = writeln!(report, "{title}:\n  {}", lines.join("\n  "));
        }
    }
    assert!(
        report.is_empty(),
        "sweep differs from sweep-baseline.txt. Rerun with UPDATE_SWEEP=1 and review the diff.\n\n{report}"
    );
}

/// Exploratory sweep over real repositories: `CODEMARK_SWEEP_PATHS=a:b`.
#[test]
fn sweep_extra_paths() {
    let Some(paths) = std::env::var_os("CODEMARK_SWEEP_PATHS") else { return };
    for dir in std::env::split_paths(&paths) {
        let mut files = Vec::new();
        files_under(&dir, &mut files);
        let started = std::time::Instant::now();
        let swept = sweep(&dir, &files);
        let elapsed = started.elapsed();
        eprintln!(
            "sweep over {} ({} landmarks, {:.1} ms each):\n{}",
            dir.display(),
            swept.len(),
            elapsed.as_secs_f64() * 1000.0 / swept.len().max(1) as f64,
            counts(&swept)
        );
        let mut by_kind = BTreeMap::<(&str, Outcome), usize>::new();
        for s in swept.iter().filter(|s| s.result.outcome != Outcome::Unique) {
            let kind = s.key.rsplit(' ').next().unwrap_or("");
            *by_kind.entry((kind, s.result.outcome)).or_default() += 1;
        }
        for ((kind, outcome), n) in &by_kind {
            eprintln!("  {n:>5} {kind} {outcome}");
        }
        for s in swept.iter().filter(|s| s.result.outcome != Outcome::Unique).take(40) {
            eprintln!("  {} {}: {}", s.key, s.result.outcome, s.result.detail);
        }
    }
}
