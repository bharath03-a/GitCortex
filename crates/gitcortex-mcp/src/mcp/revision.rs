//! Exact Git revision resolution shared by the CLI and MCP blast radius.
use std::{collections::BTreeSet, path::Path};

use git2::{ErrorCode, Oid, Repository};

#[derive(Debug)]
pub enum RevisionError {
    Invalid(String),
    Ambiguous(String),
    Unsupported(String),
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
            Self::Unsupported(rev) => write!(
                f,
                "unsupported git revision '{rev}': its starting commit cannot be checked for ambiguity; start from a ref name or commit ID"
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
    check_base(&repo, rev)?;
    let commit = repo.revparse_single(rev).and_then(|o| o.peel_to_commit());
    match commit {
        Ok(commit) => Ok(commit.id().to_string()),
        Err(e) if e.code() == ErrorCode::Ambiguous => Err(RevisionError::Ambiguous(rev.to_owned())),
        Err(_) => Err(RevisionError::Invalid(rev.to_owned())),
    }
}

/// Git applies `~`, `^` and `@{...}` to whatever the leading name resolves to,
/// so that name must have a single meaning first.
fn check_base(repo: &Repository, rev: &str) -> Result<(), RevisionError> {
    // Ref names cannot contain any of these, so the base ends at the first one.
    let end = [rev.find(['~', '^']), rev.find("@{")]
        .into_iter()
        .flatten()
        .min()
        .unwrap_or(rev.len());
    let (base, suffix) = rev.split_at(end);
    let reflog = suffix.strip_prefix("@{");
    // `:/text` searches every commit, and `@{-N}` looks up a past branch by its
    // bare name.
    let previous_branch = reflog.is_some_and(|n| n.trim_start().starts_with('-'));
    if base.contains(':') || previous_branch {
        return Err(RevisionError::Unsupported(rev.to_owned()));
    }
    if base.is_empty() || base == "@" {
        return Ok(());
    }
    let object_id = full_object_id(repo, base).is_some();
    let (candidates, prefix_ambiguous) = candidates(repo, base);
    let commits: BTreeSet<&Oid> = candidates.iter().collect();
    // A reflog or upstream belongs to one ref, even if others share its tip.
    let ref_or_prefix = prefix_ambiguous && !candidates.is_empty();
    let ambiguous = ref_or_prefix
        || if reflog.is_some() {
            object_id || candidates.len() > 1
        } else {
            !object_id && commits.len() > 1
        };
    if ambiguous {
        return Err(RevisionError::Ambiguous(rev.to_owned()));
    }
    Ok(())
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

/// The commit behind every meaning of a bare name, repeats included: Git's ref DWIM rules plus, for
/// hex names, the object ID prefix. Also whether that prefix matches several
/// objects, one of which may be the intended commit.
fn candidates(repo: &Repository, name: &str) -> (Vec<Oid>, bool) {
    let mut found = Vec::new();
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
            found.push(commit.id());
        }
    }
    let hex = name.len() >= 4 && name.len() < 40 && name.bytes().all(|b| b.is_ascii_hexdigit());
    let mut prefix_ambiguous = false;
    if hex {
        match repo.find_object_by_prefix(name, None) {
            Ok(object) => found.extend(object.peel_to_commit().map(|commit| commit.id())),
            Err(e) => prefix_ambiguous = e.code() == ErrorCode::Ambiguous,
        }
    }
    (found, prefix_ambiguous)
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
    fn ref_named_like_an_ambiguous_object_prefix_is_ambiguous() {
        let r = two_commits();
        let root = r.repo.path();
        let prefix = &r.base[..4];
        let twin = (0u32..)
            .map(|n| n.to_string())
            .find(|text| {
                Oid::hash_object(git2::ObjectType::Blob, text.as_bytes())
                    .is_ok_and(|oid| oid.to_string().starts_with(prefix))
            })
            .expect("colliding blob");
        Repository::open(root)
            .and_then(|repo| repo.blob(twin.as_bytes()))
            .expect("write blob");
        git(root, &["branch", prefix, &r.head]);
        for rev in [prefix.to_owned(), format!("{prefix}~0")] {
            let err = resolve_exact_revision(root, &rev).expect_err(&rev);
            assert!(matches!(err, RevisionError::Ambiguous(_)), "{rev}: {err}");
        }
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
    fn suffixes_do_not_hide_an_ambiguous_base() {
        let r = two_commits();
        let root = r.repo.path();
        let short = r.base[..7].to_owned();
        git(root, &["branch", &short, &r.head]);
        git(root, &["branch", "user@x", &r.head]);
        git(root, &["tag", "user@x", &r.base]);
        for base in [short.as_str(), "user@x"] {
            for suffix in ["", "~0", "^0", "~1", "^{commit}", "^{/head}", "@{0}"] {
                let rev = format!("{base}{suffix}");
                let err = resolve_exact_revision(root, &rev).expect_err(&rev);
                assert!(matches!(err, RevisionError::Ambiguous(_)), "{rev}: {err}");
            }
        }
        for (rev, want) in [
            (format!("refs/heads/{short}~0"), &r.head),
            (format!("refs/heads/{short}^"), &r.base),
            (format!("heads/{short}~1"), &r.base),
            (format!("{}~0", r.base), &r.base),
            (format!("{}^{{commit}}", r.head), &r.head),
        ] {
            assert_eq!(&resolve_exact_revision(root, &rev).expect(&rev), want);
        }
    }

    #[test]
    fn full_id_with_a_suffix_wins_over_a_branch_with_that_name() {
        let r = two_commits();
        let root = r.repo.path();
        git(root, &["branch", &r.base, &r.head]);
        let rev = format!("{}~0", r.base);
        assert_eq!(resolve_exact_revision(root, &rev).expect("oid"), r.base);
        // A reflog belongs to a ref, so this would leave the object ID behind.
        let rev = format!("{}@{{0}}", r.base);
        assert!(resolve_exact_revision(root, &rev).is_err());
    }

    #[test]
    fn reflog_suffix_needs_a_single_ref_even_when_tips_agree() {
        let r = two_commits();
        let root = r.repo.path();
        git(root, &["tag", "main", &r.head]);
        assert_eq!(resolve_exact_revision(root, "main").expect("same"), r.head);
        let err = resolve_exact_revision(root, "main@{1}").expect_err("two refs");
        assert!(matches!(err, RevisionError::Ambiguous(_)), "{err}");
    }

    #[test]
    fn unambiguous_expressions_still_resolve() {
        let r = two_commits();
        let root = r.repo.path();
        for (rev, want) in [
            ("HEAD~1", &r.base),
            ("HEAD^", &r.base),
            ("@", &r.head),
            ("@~1", &r.base),
            ("main^{commit}", &r.head),
            ("main^{/base}", &r.base),
            ("main@{1}", &r.base),
            ("@{1}", &r.base),
        ] {
            assert_eq!(&resolve_exact_revision(root, rev).expect(rev), want);
        }
    }

    #[test]
    fn forms_without_a_checkable_base_are_rejected() {
        let r = two_commits();
        let root = r.repo.path();
        git(root, &["switch", "-c", "other"]);
        git(root, &["switch", "main"]);
        for rev in [":/base", "HEAD:a.go", "@{-1}", "@{ -1}", "@{-1}~0"] {
            let err = resolve_exact_revision(root, rev).expect_err(rev);
            assert!(matches!(err, RevisionError::Unsupported(_)), "{rev}: {err}");
        }
        for rev in ["~1", "^main", "main~1:a.go", "main..other"] {
            assert!(resolve_exact_revision(root, rev).is_err(), "{rev}");
        }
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
