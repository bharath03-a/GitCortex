//! Wiki rendering — markdown summary for a single symbol assembled from
//! the graph store. Pure formatter: no I/O beyond the store reads.
//!
//! Output shape (markdown):
//!
//! ```text
//! # NAME (KIND)
//!
//! **Defined in** `file:start-end` · visibility=pub · async=false ...
//!
//! ## Signature
//! ~~~rust
//! fn example() { ... }
//! ~~~
//!
//! ## Doc
//! doc comment text
//!
//! ## Callers (N)
//! - name (kind) — file:line
//!
//! ## Calls (N)
//! - ...
//!
//! ## Used by (N)
//! - ...
//! ```

use std::fmt::Write;

use gitcortex_core::{
    error::Result,
    graph::Node,
    store::{GraphStore, SymbolContext, SymbolSelection, SymbolView},
};

use super::agent::{self, AgentStatus, SymbolCandidate};

const CANDIDATE_LIMIT: usize = 5;

#[derive(Debug, Clone)]
pub struct WikiPage {
    pub status: AgentStatus,
    /// The page, or the candidate list when the selector did not resolve.
    pub markdown: String,
    pub candidates: Vec<SymbolCandidate>,
    pub inferred_omitted: usize,
    pub next_action: Option<String>,
}

/// Markdown wiki for one symbol, selected by name, qualified name or node ID.
/// An ambiguous or unknown selector returns candidates instead of a page.
pub fn render_symbol<S: GraphStore + ?Sized>(
    store: &S,
    branch: &str,
    selector: &str,
    include_inferred: bool,
) -> Result<WikiPage> {
    let selection =
        agent::select_symbol(store, branch, selector, include_inferred, SymbolView::Page)?;
    Ok(match selection {
        SymbolSelection::Resolved {
            context,
            inferred_omitted,
        } => {
            let mut markdown = format(*context);
            let note = agent::omitted_note(inferred_omitted);
            if !note.is_empty() {
                let _ = writeln!(markdown, "_{}_", note.trim_start());
            }
            WikiPage {
                status: AgentStatus::Ok,
                markdown,
                candidates: Vec::new(),
                inferred_omitted,
                next_action: agent::omitted_next_action(inferred_omitted),
            }
        }
        SymbolSelection::Ambiguous(nodes) => unresolved(
            AgentStatus::Ambiguous,
            format!(
                "'{selector}' matches {} symbols; choose a qualified symbol or node id.",
                nodes.len()
            ),
            agent::candidate_head(nodes, CANDIDATE_LIMIT),
            agent::ambiguity_next_action("the wiki query (MCP: wiki_symbol)"),
        ),
        SymbolSelection::NotFound(nodes) => unresolved(
            AgentStatus::NotFound,
            format!("No exact symbol matching '{selector}' was found."),
            agent::candidate_head(nodes, CANDIDATE_LIMIT),
            "Use search_code to find the exact qualified symbol.".to_owned(),
        ),
    })
}

fn unresolved(
    status: AgentStatus,
    answer: String,
    candidates: Vec<SymbolCandidate>,
    next_action: String,
) -> WikiPage {
    let mut markdown = format!("{answer}\n\n");
    for c in &candidates {
        let _ = writeln!(
            markdown,
            "- `{}` ({})  — `{}:{}`  — node id `{}`",
            c.qualified_name, c.kind, c.file, c.start_line, c.id
        );
    }
    let _ = writeln!(markdown, "\n{next_action}");
    WikiPage {
        status,
        markdown,
        candidates,
        inferred_omitted: 0,
        next_action: Some(next_action),
    }
}

fn format(ctx: SymbolContext) -> String {
    let def = &ctx.definition;
    let lang = file_lang(&def.file.to_string_lossy());
    let mut out = String::with_capacity(1024);

    let _ = writeln!(out, "# {} ({})", def.name, def.kind);
    let _ = writeln!(out);
    let complexity_part = match def.metadata.lld.complexity {
        Some(c) => format!("  ·  complexity={c}"),
        None => String::new(),
    };
    let _ = writeln!(
        out,
        "**Defined in** `{}:{}-{}`  ·  visibility={}  ·  async={}  ·  loc={}{}",
        def.file.display(),
        def.span.start_line,
        def.span.end_line,
        def.metadata.visibility,
        def.metadata.is_async,
        def.metadata.loc,
        complexity_part,
    );
    if def.qualified_name != def.name {
        let _ = writeln!(out, "**Qualified** `{}`", def.qualified_name);
    }
    let _ = writeln!(out);

    let sig = def.metadata.definition.signature.trim();
    if !sig.is_empty() {
        let _ = writeln!(out, "## Signature");
        let _ = writeln!(out, "```{lang}");
        let _ = writeln!(out, "{sig}");
        let _ = writeln!(out, "```");
        let _ = writeln!(out);
    }

    if let Some(doc) = def.metadata.definition.doc_comment.as_deref() {
        let stripped = strip_doc_markers(doc);
        if !stripped.trim().is_empty() {
            let _ = writeln!(out, "## Doc");
            let _ = writeln!(out, "{}", stripped.trim());
            let _ = writeln!(out);
        }
    }

    write_neighbor_list(&mut out, "Callers", &ctx.callers);
    write_neighbor_list(&mut out, "Calls", &ctx.callees);
    write_neighbor_list(&mut out, "Used by", &ctx.used_by);

    out
}

const WIKI_NEIGHBOR_LIMIT: usize = 5;

fn write_neighbor_list(out: &mut String, label: &str, nodes: &[Node]) {
    if nodes.is_empty() {
        return;
    }
    let shown = nodes.len().min(WIKI_NEIGHBOR_LIMIT);
    let _ = writeln!(out, "## {label} ({})", nodes.len());
    for n in &nodes[..shown] {
        let _ = writeln!(
            out,
            "- `{}` ({})  — `{}:{}`",
            n.name,
            n.kind,
            n.file.display(),
            n.span.start_line
        );
    }
    if nodes.len() > shown {
        let _ = writeln!(
            out,
            "- _+{} more — use `find_callers` for the full list_",
            nodes.len() - shown
        );
    }
    let _ = writeln!(out);
}

/// Strip per-line `///`, `//!`, `// `, `# `, `*` doc-comment leaders so the
/// rendered markdown reads as prose, not as code-fence content.
fn strip_doc_markers(doc: &str) -> String {
    let mut out = String::with_capacity(doc.len());
    for line in doc.lines() {
        let trimmed = line.trim_start();
        let cleaned = trimmed
            .strip_prefix("///")
            .or_else(|| trimmed.strip_prefix("//!"))
            .or_else(|| trimmed.strip_prefix("/**"))
            .or_else(|| trimmed.strip_prefix("*/"))
            .or_else(|| trimmed.strip_prefix("//"))
            .or_else(|| trimmed.strip_prefix("# "))
            .or_else(|| trimmed.strip_prefix("#"))
            .or_else(|| trimmed.strip_prefix("* "))
            .or_else(|| trimmed.strip_prefix("*"))
            .unwrap_or(trimmed);
        // Also strip a trailing `*/` (single-line javadoc /** … */).
        let cleaned = cleaned
            .trim_end()
            .strip_suffix("*/")
            .unwrap_or(cleaned)
            .trim_end();
        out.push_str(cleaned.trim_start());
        out.push('\n');
    }
    out
}

/// Best-effort language hint from a file path, for fenced code-block tagging.
pub(crate) fn file_lang(path: &str) -> &'static str {
    let ext = path.rsplit('.').next().unwrap_or("");
    match ext {
        "rs" => "rust",
        "py" => "python",
        "ts" | "tsx" => "typescript",
        "js" | "jsx" | "mjs" | "cjs" => "javascript",
        "go" => "go",
        "java" => "java",
        _ => "",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lang_from_path() {
        assert_eq!(file_lang("src/main.rs"), "rust");
        assert_eq!(file_lang("app/foo.tsx"), "typescript");
        assert_eq!(file_lang("Makefile"), "");
    }

    #[test]
    fn strip_rust_doc_markers() {
        let input = "/// First line\n/// Second line\n";
        let out = strip_doc_markers(input);
        assert!(out.contains("First line"));
        assert!(!out.contains("///"));
    }
}
