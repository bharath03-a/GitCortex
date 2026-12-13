use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use gitcortex_core::{graph::Node, store::GraphStore};
use gitcortex_mcp::mcp::coverage::Coverage;
use gitcortex_mcp::mcp::impact::{analyze, report_json, AffectedCaller};
use gitcortex_mcp::mcp::revision::{resolve_exact_revision, RevisionError};
use gitcortex_store::kuzu::KuzuGraphStore;

use crate::{
    exit::CliExit,
    inert::{code_cell, code_span, plain},
};

#[derive(clap::ValueEnum, Clone, Debug)]
pub enum BlastFormat {
    Text,
    #[value(name = "github-comment")]
    GithubComment,
    Json,
}

pub fn run(base: String, head: String, depth: u8, format: BlastFormat) -> Result<()> {
    let repo_root = repo_root()?;
    let base_oid = resolve_ref(&repo_root, &base)?;
    let head_oid = resolve_ref(&repo_root, &head)?;

    let store = KuzuGraphStore::open(&repo_root).context("failed to open graph store")?;
    let base_key = resolve_graph_key(&repo_root, &store, &base)?;
    let head_key = resolve_graph_key(&repo_root, &store, &head)?;

    for (branch, oid) in [(&base_key, &base_oid), (&head_key, &head_oid)] {
        let index = gitcortex_mcp::mcp::readiness::inspect(&repo_root, &store, branch);
        if index.state != "ready" {
            return Err(anyhow::Error::new(CliExit::NotReady).context(format!(
                "index {} on branch '{}': {}",
                index.state, index.branch, index.next_action
            )));
        }
        // A graph key that names another commit must never yield an all-clear.
        if index.indexed_revision.as_deref() != Some(oid.as_str()) {
            return Err(anyhow::Error::new(CliExit::NotReady).context(format!(
                "index on branch '{}' is at {} but the requested revision is {oid}; index the requested commit and retry",
                index.branch,
                index.indexed_revision.as_deref().unwrap_or("nothing"),
            )));
        }
        // `ready` also covers edits `gcx serve` verified; those are not `oid`.
        if store.working_tree_dirty(branch)? {
            return Err(anyhow::Error::new(CliExit::NotReady).context(format!(
                "index on branch '{branch}' includes uncommitted edits, so it does not describe {oid}; commit or revert them, run `gcx init`, and retry"
            )));
        }
    }

    let impact = analyze(&store, &base_key, &head_key, depth)?;
    let coverage = Coverage::between(&repo_root, &base_oid, &head_oid, &impact.changed)
        .context("comparing changed files failed")?;
    let risk = coverage.risk(&impact);
    let (changed, affected) = (&impact.changed, &impact.affected);
    let files = &coverage.unassessed;

    match format {
        BlastFormat::Json => {
            let mut report = report_json(changed, affected, &base_oid, &head_oid, risk);
            report["coverage"] = coverage.to_json();
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        BlastFormat::Text if changed.is_empty() => {
            println!("{}", no_symbol_changes(&base, &head, files, plain));
        }
        BlastFormat::GithubComment if changed.is_empty() => println!(
            "## Blast Radius\n\n{}",
            no_symbol_changes(&base, &head, files, code_span)
        ),
        BlastFormat::Text => {
            print_text(changed, affected, &base, &head, risk);
            if let Some(note) = not_assessed(files, plain) {
                println!("\n{note}");
            }
        }
        BlastFormat::GithubComment => {
            let note = not_assessed(files, code_span);
            print_github_comment(changed, affected, &base, &head, risk, note.as_deref());
        }
    }

    Ok(())
}

fn no_symbol_changes(
    base: &str,
    head: &str,
    files: &[String],
    render: fn(&str) -> String,
) -> String {
    let (base, head) = (render(base), render(head));
    match not_assessed(files, render) {
        None => format!("No changes between {base} and {head}."),
        Some(note) => {
            format!("No changes to indexed symbols between {base} and {head}. {note}")
        }
    }
}

/// Sentence naming the changed files a report says nothing about.
fn not_assessed(files: &[String], render: fn(&str) -> String) -> Option<String> {
    const SHOWN: usize = 5;
    if files.is_empty() {
        return None;
    }
    let mut listed = files
        .iter()
        .take(SHOWN)
        .map(|file| render(file))
        .collect::<Vec<_>>()
        .join(", ");
    if files.len() > SHOWN {
        listed.push_str(&format!(" and {} more", files.len() - SHOWN));
    }
    Some(format!("Changed files not assessed: {listed}."))
}

fn print_text(changed: &[Node], affected: &[AffectedCaller], base: &str, head: &str, risk: &str) {
    let sep = "─".repeat(52);
    println!("Blast Radius Report");
    println!("{sep}");
    println!("  {} → {}", plain(head), plain(base));
    println!(
        "  Changed: {}  |  Affected: {}  |  Risk: {risk}",
        changed.len(),
        affected.len()
    );
    println!("{sep}");

    if !changed.is_empty() {
        println!("Changed nodes:");
        for n in changed {
            println!(
                "  {:10}  {:<30}  {}:{}",
                n.kind,
                plain(&n.name),
                plain(&n.file.to_string_lossy()),
                n.span.start_line
            );
        }
    }

    if !affected.is_empty() {
        println!("\nAffected callers:");
        for caller in affected {
            let n = &caller.node;
            println!(
                "  [hop {}] [{:8}]  {:10}  {:<30}  {}:{}{}",
                caller.hop,
                caller.risk,
                n.kind,
                plain(&n.name),
                plain(&n.file.to_string_lossy()),
                n.span.start_line,
                potential_label(caller)
            );
        }
    }
}

fn print_github_comment(
    changed: &[Node],
    affected: &[AffectedCaller],
    base: &str,
    head: &str,
    risk: &str,
    note: Option<&str>,
) {
    let risk_emoji = match risk {
        "LOW" => "🟢",
        "MEDIUM" => "🟡",
        "HIGH" => "🟠",
        _ => "🔴",
    };

    println!("## {risk_emoji} Blast Radius — Risk: **{risk}**");
    println!();
    println!(
        "> {} → {} · {} changed · {} affected",
        code_span(head),
        code_span(base),
        changed.len(),
        affected.len()
    );
    println!();

    if !changed.is_empty() {
        println!("### Changed nodes");
        println!("| Kind | Name | File |");
        println!("|------|------|------|");
        for n in changed {
            println!(
                "| `{}` | {} | {} |",
                n.kind,
                code_cell(&n.name),
                code_cell(&location(n))
            );
        }
        println!();
    }

    if !affected.is_empty() {
        println!("### Affected callers");
        println!("| Hop | Item risk | Kind | Name | File |");
        println!("|-----|-----------|------|------|------|");
        for caller in affected {
            let n = &caller.node;
            println!(
                "| {} | {} | `{}` | {} | {}{} |",
                caller.hop,
                caller.risk,
                n.kind,
                code_cell(&n.name),
                code_cell(&location(n)),
                potential_label(caller)
            );
        }
        println!();
    }

    if let Some(note) = note {
        println!("{note}\n");
    }

    println!("---");
    println!("_Generated by [GitCortex](https://github.com/bharath03-a/GitCortex)_");
}

fn location(node: &Node) -> String {
    format!("{}:{}", node.file.to_string_lossy(), node.span.start_line)
}

fn potential_label(caller: &AffectedCaller) -> &'static str {
    if caller.is_potential() {
        " (potential: name match only)"
    } else {
        ""
    }
}

fn git_output(root: &Path, args: &[&str]) -> Result<std::process::Output> {
    std::process::Command::new("git")
        .args(args)
        .current_dir(root)
        .output()
        .with_context(|| format!("git {} failed", args.first().copied().unwrap_or("")))
}

fn resolve_ref(root: &Path, reference: &str) -> Result<String> {
    resolve_exact_revision(root, reference).map_err(|err| match err {
        RevisionError::Repository(_) => anyhow::Error::new(err),
        RevisionError::Invalid(_) | RevisionError::Ambiguous(_) | RevisionError::Unsupported(_) => {
            anyhow::Error::new(CliExit::InvalidInput).context(err.to_string())
        }
    })
}

/// Chase chained symbolic refs (up to 8 hops) to their canonical target ref.
fn chase_symbolic_ref(root: &Path, start: &str) -> Option<String> {
    let mut current = start.to_owned();
    let mut resolved_any = false;
    for _ in 0..8 {
        let out = git_output(root, &["symbolic-ref", "--quiet", &current]).ok()?;
        if !out.status.success() {
            break;
        }
        let next = String::from_utf8(out.stdout).ok()?.trim().to_owned();
        if next.is_empty() || next == current {
            break;
        }
        current = next;
        resolved_any = true;
    }
    resolved_any.then_some(current)
}

/// Resolve a user-supplied Git ref into the canonical graph key stored in Kuzu:
/// - Attached `HEAD` and symbolic ref aliases -> canonical local branch name.
/// - Distinct local branches pointing at the same commit keep their own branch name.
/// - Detached `HEAD` and commit SHAs -> full 40-char SHA if indexed under full SHA,
///   else matching short SHA if indexed under the detached checkout convention,
///   else full 40-char SHA (never certifying an unindexed key).
fn resolve_graph_key(root: &Path, store: &dyn GraphStore, reference: &str) -> Result<String> {
    if reference == "HEAD" {
        if let Some(target) = chase_symbolic_ref(root, "HEAD") {
            if let Some(branch) = target.strip_prefix("refs/heads/") {
                return Ok(branch.to_owned());
            }
        }
        return resolve_commit_graph_key(root, store, "HEAD");
    }

    let local_ref = if reference.starts_with("refs/heads/") {
        Some(reference.to_owned())
    } else {
        let candidate = format!("refs/heads/{reference}");
        let exists = git_output(root, &["show-ref", "--verify", "--quiet", &candidate])
            .map(|o| o.status.success())
            .unwrap_or(false);
        let is_sym = git_output(root, &["symbolic-ref", "--quiet", &candidate])
            .map(|o| o.status.success())
            .unwrap_or(false);
        (exists || is_sym).then_some(candidate)
    };

    if let Some(full_ref) = local_ref {
        let canonical = chase_symbolic_ref(root, &full_ref).unwrap_or(full_ref);
        if let Some(branch) = canonical.strip_prefix("refs/heads/") {
            return Ok(branch.to_owned());
        }
    }

    resolve_commit_graph_key(root, store, reference)
}

fn resolve_commit_graph_key(
    root: &Path,
    store: &dyn GraphStore,
    reference: &str,
) -> Result<String> {
    let full_out = git_output(
        root,
        &[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{reference}^{{commit}}"),
        ],
    )?;
    if !full_out.status.success() {
        return Err(anyhow::Error::new(CliExit::InvalidInput)
            .context(format!("invalid git ref '{reference}'")));
    }
    let full_sha = String::from_utf8(full_out.stdout)?.trim().to_owned();
    if matches!(store.last_indexed_sha(&full_sha), Ok(Some(_))) {
        return Ok(full_sha);
    }
    let short_out = git_output(root, &["rev-parse", "--short", &full_sha])?;
    if short_out.status.success() {
        let short_sha = String::from_utf8(short_out.stdout)?.trim().to_owned();
        if !short_sha.is_empty()
            && matches!(store.last_indexed_sha(&short_sha), Ok(Some(ref sha)) if sha == &full_sha)
        {
            return Ok(short_sha);
        }
    }
    Ok(full_sha)
}

fn repo_root() -> Result<PathBuf> {
    let out = std::process::Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .context("git rev-parse failed")?;
    let root = String::from_utf8(out.stdout)?.trim().to_owned();
    if !out.status.success() || root.is_empty() {
        anyhow::bail!("not inside a git repository; cd <repository> and retry");
    }
    Ok(PathBuf::from(root))
}
