use std::path::Path;

use gitcortex_core::schema::{EdgeConfidence, NodeKind, Visibility};

/// First line of a node's captured signature, trimmed and length-capped, for
/// embedding in tool results so the model can judge a symbol without opening
/// its file. Empty string when no signature was captured.
pub(crate) fn sig_line(n: &gitcortex_core::graph::Node) -> String {
    const MAX: usize = 120;
    let first = n
        .metadata
        .definition
        .signature
        .lines()
        .next()
        .unwrap_or("")
        .trim();
    if first.chars().count() > MAX {
        let truncated: String = first.chars().take(MAX).collect();
        format!("{truncated}…")
    } else {
        first.to_owned()
    }
}

/// Parse a NodeKind from its snake_case string form (matches `NodeKind::Display`).
pub(crate) fn parse_node_kind(s: &str) -> Option<NodeKind> {
    s.parse().ok()
}

/// Parse a Visibility from its snake_case string form.
pub(crate) fn parse_visibility(s: &str) -> Option<Visibility> {
    s.parse().ok()
}

/// Sort key for edge confidence: lower = higher quality caller.
pub(crate) fn confidence_rank(c: &EdgeConfidence) -> u8 {
    match c {
        EdgeConfidence::Extracted => 0,
        EdgeConfidence::Resolved => 1,
        EdgeConfidence::Inferred => 2,
    }
}

/// True when a file path looks like a test file (demote in ranked heads).
pub(crate) fn is_test_file(path: &Path) -> bool {
    let s = path.to_string_lossy();
    // directory components: /tests/, /test/, /spec/, /__tests__/
    if s.contains("/tests/")
        || s.contains("/test/")
        || s.contains("/spec/")
        || s.contains("/__tests__/")
        || s.starts_with("tests/")
        || s.starts_with("test/")
        || s.starts_with("spec/")
        || s.starts_with("__tests__/")
    {
        return true;
    }
    // filename patterns: test_*.rs, *_test.rs, *_spec.rs, *.test.ts, *.spec.ts, etc.
    if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
        if name.starts_with("test_")
            || name.ends_with("_test.rs")
            || name.ends_with("_test.py")
            || name.ends_with("_spec.rs")
            || name.ends_with(".test.ts")
            || name.ends_with(".test.tsx")
            || name.ends_with(".spec.ts")
            || name.ends_with(".spec.tsx")
            || name.ends_with(".test.js")
            || name.ends_with(".test.jsx")
            || name.ends_with(".spec.js")
            || name.ends_with(".spec.jsx")
            || name.ends_with("_test.go")
            || name.ends_with("Test.java")
            || name.ends_with("Spec.java")
        {
            return true;
        }
        // Test-support modules shipped alongside production code, e.g. ripgrep's
        // crates/searcher/src/testutil.rs. Matched on the stem so the extension
        // stays language-agnostic.
        let stem = name.rsplit_once('.').map_or(name, |(stem, _)| stem);
        if matches!(
            stem,
            "testutil" | "testutils" | "test_util" | "test_utils" | "testing" | "conftest"
        ) {
            return true;
        }
    }
    false
}

/// `git` for `repo_root` itself, whatever repository the environment names.
pub(crate) fn git_in(repo_root: &Path) -> std::process::Command {
    let mut command = std::process::Command::new("git");
    for name in gitcortex_store::branch::AMBIENT_GIT_DIR_ENV_VARS {
        command.env_remove(name);
    }
    command.current_dir(repo_root);
    command
}

pub(crate) fn detect_current_branch(repo_root: &Path) -> Option<String> {
    let git = |args: &[&str]| git_in(repo_root).args(args).output().ok();
    let mut out = git(&["symbolic-ref", "--short", "HEAD"])?;
    if !out.status.success() {
        // Match the CLI's detached-HEAD storage identity, rather than silently
        // querying an unrelated branch called main.
        out = git(&["rev-parse", "--short", "HEAD"]).filter(|out| out.status.success())?;
    }
    let name = String::from_utf8(out.stdout).ok()?.trim().to_owned();
    (!name.is_empty()).then_some(name)
}
