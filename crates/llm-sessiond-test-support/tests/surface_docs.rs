//! Port of `test/surface-docs.test.ts`: the surface contracts describe the current behavior
//! without archival references and without links to deleted feature contracts.

use std::fs;
use std::path::{Path, PathBuf};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn surfaces_dir() -> PathBuf {
    repo_root().join("docs/contracts/surfaces")
}

/// The JS word class `\w`.
fn is_word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// The TS guard matches `/\bgit\s+show\b/i`.
fn mentions_git_show(text: &str) -> bool {
    let lower: Vec<char> = text
        .chars()
        .map(|c| c.to_lowercase().next().unwrap_or(c))
        .collect();
    for (start, window) in lower.windows(3).enumerate() {
        if *window != ['g', 'i', 't'] {
            continue;
        }
        if start > 0 && is_word_char(lower[start - 1]) {
            continue;
        }
        let mut cursor = start + 3;
        let mut spaces = 0;
        while cursor < lower.len() && lower[cursor].is_whitespace() {
            cursor += 1;
            spaces += 1;
        }
        if spaces == 0 || cursor + 4 > lower.len() {
            continue;
        }
        if lower[cursor..cursor + 4] != ['s', 'h', 'o', 'w'] {
            continue;
        }
        let after = cursor + 4;
        if after == lower.len() || !is_word_char(lower[after]) {
            return true;
        }
    }
    false
}

/// The end of the longest `[\w.-]+\.md` name inside `name`, honouring the trailing `\b`.
fn md_end(text: &str, name_start: usize, name: &str) -> Option<usize> {
    let bytes = name.as_bytes();
    let mut best: Option<usize> = None;
    for end in 3..=bytes.len() {
        if &bytes[end - 3..end] != b".md" {
            continue;
        }
        let boundary = if end < bytes.len() {
            !is_word_char(bytes[end] as char)
        } else {
            let after = name_start + end;
            match text[after..].chars().next() {
                Some(c) => !is_word_char(c),
                None => true,
            }
        };
        if boundary {
            best = Some(end);
        }
    }
    best
}

/// The TS guard matches `/(?:docs\/contracts\/|\.\.\/)features\/[\w.-]+\.md\b/g`.
fn feature_references(text: &str) -> Vec<String> {
    let mut references = Vec::new();
    for prefix in ["docs/contracts/features/", "../features/"] {
        let mut from = 0usize;
        while let Some(position) = text[from..].find(prefix) {
            let start = from + position;
            let name_start = start + prefix.len();
            let name: String = text[name_start..]
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '.' || *c == '-')
                .collect();
            match md_end(text, name_start, &name) {
                Some(end) => {
                    references.push(text[start..name_start + end].to_string());
                    from = name_start + end;
                }
                None => from = name_start,
            }
        }
    }
    references.sort();
    references.dedup();
    references
}

fn surface_violations(text: &str, exists: &dyn Fn(&Path) -> bool) -> Vec<String> {
    let mut violations = Vec::new();
    if mentions_git_show(text) {
        violations.push("git show archive".to_string());
    }
    for reference in feature_references(text) {
        let target = if reference.starts_with("docs/") {
            repo_root().join(&reference)
        } else {
            surfaces_dir().join(&reference)
        };
        if !exists(&target) {
            violations.push(format!("deleted feature contract: {reference}"));
        }
    }
    violations
}

fn surface_files() -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(surfaces_dir())
        .expect("the surface contracts directory")
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".md"))
        .collect();
    names.sort();
    names
}

#[test]
fn surface_docs_files_describe_current_behavior_without_archival_references() {
    for name in surface_files() {
        let text =
            fs::read_to_string(surfaces_dir().join(&name)).expect("a readable surface contract");
        let violations = surface_violations(&text, &|target: &Path| target.is_file());
        assert!(
            violations.is_empty(),
            "surface-docs: {name} describes current behavior without archival references: {violations:?}"
        );
    }
}

#[test]
fn surface_docs_guard_accepts_current_links() {
    let text = "[core](../../../crates/llm-sessiond-core/src/core.rs), [meta](../meta-contract.md), [Pi](pi-text-harness.md)";
    let violations = surface_violations(text, &|target: &Path| target.is_file());
    assert!(violations.is_empty(), "{violations:?}");
}

#[test]
fn surface_docs_guard_accepts_current_compatibility() {
    let text = "Native Pi 1.5; current code revision abc1234; Rust 1.100.";
    let violations = surface_violations(text, &|target: &Path| target.is_file());
    assert!(violations.is_empty(), "{violations:?}");
}

#[test]
fn surface_docs_guard_resolves_an_existing_temporary_feature_reference() {
    let active = surfaces_dir().join("../features/active.md");
    let violations = surface_violations("[active](../features/active.md)", &|target: &Path| {
        assert_eq!(target, active.as_path());
        true
    });
    assert!(violations.is_empty(), "{violations:?}");
}

#[test]
fn surface_docs_guard_rejects_archival_references() {
    let deleted = "docs/contracts/features/deleted.md";
    let fixtures = [
        format!("`git show abc123:{deleted}`"),
        "`git show abc123:README.md`".to_string(),
        "git\nshow abc123".to_string(),
        "[old](../features/deleted.md)".to_string(),
        format!("`{deleted}`"),
        format!("[old](https://github.com/owner/repo/blob/abc123/{deleted})"),
    ];
    for text in fixtures {
        let violations = surface_violations(&text, &|_target: &Path| false);
        assert!(
            !violations.is_empty(),
            "surface-docs guard rejects archival reference: {text}"
        );
    }
}
