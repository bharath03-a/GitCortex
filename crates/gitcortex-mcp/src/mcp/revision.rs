//! Exact Git revision resolution shared by the CLI and MCP blast radius.
use std::{collections::BTreeSet, path::Path};

use git2::{ErrorCode, Oid, Repository};

#[derive(Debug)]
pub enum RevisionError {
    Invalid(String),
    Ambiguous(String),
    Repository(git2::Error),
}

impl std::fmt::Display for RevisionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(rev) => write!(f, "invalid git revision '{rev}'"),
            Self::Ambiguous(rev) => write!(
                f,
                "ambiguous git revision '{rev}': it names more than one commit (a ref and an object ID prefix, or several refs); pass refs/heads/{rev}, refs/tags/{rev}, or the full 40-character commit ID"
            ),
            Self::Repository(e) => write!(f, "git repository unavailable: {e}"),
        }
    }
}

impl std::error::Error for RevisionError {}

impl From<git2::Error> for RevisionError {
    fn from(e: git2::Error) -> Self {
        Self::Repository(e)
    }
}

/// Resolve `rev^{commit}` to a full commit ID, rejecting names that Git would
/// silently pick one of several commits for.
pub fn resolve_exact_revision(root: &Path, rev: &str) -> Result<String, RevisionError> {
    if rev.is_empty() || rev.starts_with('-') || rev.contains('\0') {
        return Err(RevisionError::Invalid(rev.to_owned()));
    }
    let repo = Repository::open(root)?;
    // Like Git, a full object ID names that object even if a ref shares it.
    if let Some(commit) = full_object_id(&repo, rev) {
        return Ok(commit.to_string());
    }
    let commit = match repo.revparse_single(rev).and_then(|o| o.peel_to_commit()) {
        Ok(commit) => commit.id(),
        Err(e) if e.code() == ErrorCode::Ambiguous => {
            return Err(RevisionError::Ambiguous(rev.to_owned()))
        }
        Err(_) => return Err(RevisionError::Invalid(rev.to_owned())),
    };
    // Revision expressions (`main~1`, `v1^{commit}`, `@{u}`, `HEAD:path`) are
    // not bare names, so ref DWIM ambiguity does not apply.
    let expression = rev.contains(['~', '^', '@', ':']);
    if !expression && candidate_commits(&repo, rev).len() > 1 {
        return Err(RevisionError::Ambiguous(rev.to_owned()));
    }
    Ok(commit.to_string())
}

fn full_object_id(repo: &Repository, rev: &str) -> Option<Oid> {
    if rev.len() != 40 || !rev.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let oid = Oid::from_str(rev).ok()?;
    repo.find_object(oid, None)
        .and_then(|o| o.peel_to_commit())
        .ok()
        .map(|c| c.id())
}

/// Every distinct commit a bare name can mean: Git's ref DWIM rules plus, for
/// hex names, the object ID prefix.
fn candidate_commits(repo: &Repository, name: &str) -> BTreeSet<Oid> {
    let mut commits = BTreeSet::new();
    for pattern in [
        "{}",
        "refs/{}",
        "refs/tags/{}",
        "refs/heads/{}",
        "refs/remotes/{}",
        "refs/remotes/{}/HEAD",
    ] {
        let full = pattern.replace("{}", name);
        if let Ok(commit) = repo
            .find_reference(&full)
            .and_then(|r| r.resolve())
            .and_then(|r| r.peel_to_commit())
        {
            commits.insert(commit.id());
        }
    }
    let hex = name.len() >= 4 && name.len() < 40 && name.bytes().all(|b| b.is_ascii_hexdigit());
    if hex {
        if let Ok(commit) = repo
            .find_object_by_prefix(name, None)
            .and_then(|o| o.peel_to_commit())
        {
            commits.insert(commit.id());
        }
    }
    commits
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::test_support::{commit_file, git, TempRepo};

    struct Repo {
        repo: TempRepo,
        base: String,
        head: String,
    }

    fn two_commits() -> Repo {
        let repo = TempRepo::init();
        let base = commit_file(repo.path(), "a.go", "package a\n", "base");
        let head = commit_file(repo.path(), "a.go", "package a\nfunc A() {}\n", "head");
        Repo { repo, base, head }
    }

    #[test]
    fn full_ids_short_ids_and_branches_resolve_to_full_ids() {
        let r = two_commits();
        let root = r.repo.path();
        for (rev, want) in [
            (r.base.as_str(), &r.base),
            (&r.base[..12], &r.base),
            ("main", &r.head),
            ("HEAD~1", &r.base),
        ] {
            assert_eq!(&resolve_exact_revision(root, rev).expect(rev), want);
        }
    }

    #[test]
    fn ref_named_like_a_different_short_id_is_ambiguous() {
        let r = two_commits();
        let short = &r.base[..7];
        git(r.repo.path(), &["branch", short, &r.head]);
        let err = resolve_exact_revision(r.repo.path(), short).expect_err("ambiguous");
        assert!(matches!(err, RevisionError::Ambiguous(_)), "{err}");
        assert!(err.to_string().contains("full 40-character"), "{err}");
        assert_eq!(
            resolve_exact_revision(r.repo.path(), &r.base).expect("full id"),
            r.base
        );
    }

    #[test]
    fn branch_and_tag_naming_different_commits_are_ambiguous() {
        let r = two_commits();
        git(r.repo.path(), &["tag", "main", &r.base]);
        let err = resolve_exact_revision(r.repo.path(), "main").expect_err("ambiguous");
        assert!(matches!(err, RevisionError::Ambiguous(_)), "{err}");
    }

    #[test]
    fn ref_and_prefix_meaning_the_same_commit_is_not_ambiguous() {
        let r = two_commits();
        let short = &r.head[..7];
        git(r.repo.path(), &["branch", short, &r.head]);
        assert_eq!(
            resolve_exact_revision(r.repo.path(), short).expect("same"),
            r.head
        );
    }

    #[test]
    fn full_object_id_wins_over_a_branch_with_that_name() {
        let r = two_commits();
        git(r.repo.path(), &["branch", &r.base, &r.head]);
        let root = r.repo.path();
        assert_eq!(resolve_exact_revision(root, &r.base).expect("oid"), r.base);
        let qualified = format!("refs/heads/{}", r.base);
        assert_eq!(
            resolve_exact_revision(root, &qualified).expect("ref"),
            r.head
        );
    }

    #[test]
    fn ambiguous_short_name_suggests_qualified_refs_that_resolve() {
        let r = two_commits();
        let short = &r.base[..7];
        git(r.repo.path(), &["branch", short, &r.head]);
        let err = resolve_exact_revision(r.repo.path(), short).expect_err("ambiguous");
        let text = err.to_string();
        assert!(text.contains(&format!("refs/heads/{short}")), "{text}");
        assert!(text.contains(&format!("refs/tags/{short}")), "{text}");
        let qualified = format!("refs/heads/{short}");
        assert_eq!(
            resolve_exact_revision(r.repo.path(), &qualified).expect("qualified"),
            r.head
        );
    }

    #[test]
    fn hex_like_branch_without_a_matching_object_resolves() {
        let r = two_commits();
        let name = if r.base.starts_with("deadbeef") || r.head.starts_with("deadbeef") {
            "facefeed"
        } else {
            "deadbeef"
        };
        git(r.repo.path(), &["branch", name, &r.base]);
        assert_eq!(
            resolve_exact_revision(r.repo.path(), name).expect("branch"),
            r.base
        );
    }

    #[test]
    fn unknown_and_option_like_revisions_are_invalid() {
        let r = two_commits();
        for rev in ["no-such-ref", "--all", "", &"0".repeat(40)] {
            let err = resolve_exact_revision(r.repo.path(), rev).expect_err(rev);
            assert!(matches!(err, RevisionError::Invalid(_)), "{rev}: {err}");
        }
    }
}
