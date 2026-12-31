use std::path::PathBuf;

use anyhow::{Context, Result};
use gitcortex_core::{schema::NodeKind, store::GraphStore};
use gitcortex_mcp::mcp::{centrality, clustering, search, tour, unindexed::lines, wiki};
use gitcortex_store::kuzu::KuzuGraphStore;
use serde_json::json;

use crate::style::{
    arrow, header_style, hint_style, kind_style, kind_style_from_str, name_style, node_line, paint,
    path_style, risk_style, score_style,
};
use crate::{AgentOutputFormat, QueryCmd};

pub fn run(cmd: QueryCmd) -> Result<()> {
    let repo_root = crate::cmd::init::helpers::repo_root()?;
    let store = KuzuGraphStore::open(&repo_root).context("failed to open graph store")?;
    let branch = match &cmd {
        QueryCmd::LookupSymbol { branch, .. }
        | QueryCmd::FindCallers { branch, .. }
        | QueryCmd::ListDefinitions { branch, .. }
        | QueryCmd::SymbolContext { branch, .. }
        | QueryCmd::FindCallees { branch, .. }
        | QueryCmd::FindImplementors { branch, .. }
        | QueryCmd::TracePath { branch, .. }
        | QueryCmd::FindUnused { branch, .. }
        | QueryCmd::GetSubgraph { branch, .. }
        | QueryCmd::Wiki { branch, .. }
        | QueryCmd::Search { branch, .. }
        | QueryCmd::Tour { branch, .. }
        | QueryCmd::FindGodNodes { branch, .. }
        | QueryCmd::FindClusters { branch, .. } => branch,
    };
    let index = gitcortex_mcp::mcp::readiness::inspect(&repo_root, &store, branch);
    let outdated = gitcortex_mcp::mcp::derivation::is_outdated(&index);
    let state = match index.reason {
        Some(reason) => format!("{} ({reason})", index.state),
        None => index.state.to_owned(),
    };
    if matches!(index.state, "missing" | "stale" | "unavailable")
        || ((index.state == "unverified" || outdated) && matches!(cmd, QueryCmd::FindUnused { .. }))
    {
        anyhow::bail!(
            "index {state} on branch '{}': {}{}",
            index.branch,
            index.next_action,
            lines(&index.unindexed_files)
        );
    }
    if index.state != "ready" {
        eprintln!(
            "index {state} on branch '{}': {}{}",
            index.branch,
            index.next_action,
            lines(&index.unindexed_files)
        );
    }

    match cmd {
        QueryCmd::LookupSymbol { name, branch } => {
            let nodes = store.lookup_symbol(&branch, &name, false)?;
            if nodes.is_empty() {
                println!(
                    "{}",
                    empty_msg(&format!("no results for '{name}'"), &branch)
                );
            }
            for n in nodes {
                println!("{}", node_line(&n));
            }
        }

        QueryCmd::FindCallers {
            name,
            depth,
            limit,
            budget_tokens,
            include_inferred,
            format,
            branch,
        } => {
            let mut response = gitcortex_mcp::mcp::agent::find_callers(
                &store,
                &branch,
                &name,
                depth,
                gitcortex_mcp::mcp::agent::AgentQueryOptions {
                    limit,
                    budget_tokens,
                    include_inferred,
                },
            )?;
            if index.state == "unverified" {
                response.risk_level = "UNKNOWN".to_owned();
                response.answer = format!(
                    "Observed graph evidence only; working-tree coverage is unverified.{}",
                    gitcortex_mcp::mcp::agent::omitted_note(
                        response.coverage.confidence_mix.inferred_omitted
                    )
                );
            }
            match format {
                AgentOutputFormat::AgentJson => {
                    print_indexed_json(
                        serde_json::to_value(&response)?,
                        &index,
                        Some(budget_tokens),
                    );
                }
                AgentOutputFormat::Text => print_agent_callers(&response),
            }
        }

        QueryCmd::ListDefinitions { file, branch } => {
            let nodes = store.list_definitions(&branch, &PathBuf::from(&file))?;
            if nodes.is_empty() {
                println!(
                    "{}",
                    empty_msg(&format!("no definitions in '{file}'"), &branch)
                );
            }
            for n in nodes {
                println!(
                    "{}  {} {}",
                    paint(hint_style(), &format!("{:>5}", n.span.start_line)),
                    paint(name_style(), &n.name),
                    paint(kind_style(&n.kind), &format!("({})", n.kind)),
                );
            }
        }

        QueryCmd::SymbolContext {
            name,
            limit,
            budget_tokens,
            include_inferred,
            format,
            branch,
        } => {
            let response = gitcortex_mcp::mcp::agent::symbol_context(
                &store,
                &branch,
                &name,
                gitcortex_mcp::mcp::agent::AgentQueryOptions {
                    limit,
                    budget_tokens,
                    include_inferred,
                },
            )?;
            match format {
                AgentOutputFormat::AgentJson => {
                    print_indexed_json(
                        serde_json::to_value(&response)?,
                        &index,
                        Some(budget_tokens),
                    );
                }
                AgentOutputFormat::Text => print_agent_symbol_context(&response),
            }
        }

        QueryCmd::FindCallees {
            name,
            depth,
            include_inferred,
            branch,
        } => {
            let response = gitcortex_mcp::mcp::agent::find_callees(
                &store,
                &branch,
                &name,
                depth,
                gitcortex_mcp::mcp::agent::AgentQueryOptions {
                    limit: 100,
                    include_inferred,
                    ..Default::default()
                },
            )?;
            print_agent_callees(&response, &branch);
        }

        QueryCmd::FindImplementors { name, branch } => {
            let nodes = store.find_implementors(&branch, &name)?;
            if nodes.is_empty() {
                println!(
                    "{}",
                    empty_msg(&format!("no implementors of '{name}'"), &branch)
                );
            }
            for n in nodes {
                println!("{}", node_line(&n));
            }
        }

        QueryCmd::TracePath {
            from,
            to,
            include_inferred,
            format,
            branch,
        } => {
            let response = gitcortex_mcp::mcp::agent::trace_path(
                &store,
                &branch,
                &from,
                &to,
                gitcortex_mcp::mcp::agent::AgentQueryOptions {
                    include_inferred,
                    ..Default::default()
                },
            )?;
            match format {
                AgentOutputFormat::AgentJson => {
                    print_indexed_json(serde_json::to_value(&response)?, &index, None);
                }
                AgentOutputFormat::Text => print_agent_trace_path(&response),
            }
        }

        QueryCmd::FindUnused { kind, branch } => {
            let kind_filter = kind.as_deref().and_then(parse_node_kind);
            let nodes = store.find_unused_symbols(&branch, kind_filter)?;
            if nodes.is_empty() {
                let qualifier = kind.as_deref().unwrap_or("symbol");
                println!("{}", empty_msg(&format!("no unused {qualifier}s"), &branch));
            }
            for n in nodes {
                println!(
                    "{}  {}",
                    node_line(&n),
                    paint(hint_style(), &format!("[{}]", n.metadata.visibility)),
                );
            }
        }

        QueryCmd::GetSubgraph {
            name,
            depth,
            direction,
            limit,
            budget_tokens,
            include_inferred,
            format,
            branch,
        } => {
            let response = gitcortex_mcp::mcp::agent::get_subgraph(
                &store,
                &branch,
                &name,
                depth,
                &direction,
                gitcortex_mcp::mcp::agent::AgentQueryOptions {
                    limit,
                    budget_tokens,
                    include_inferred,
                },
            )?;
            match format {
                AgentOutputFormat::AgentJson => {
                    print_indexed_json(
                        serde_json::to_value(&response)?,
                        &index,
                        Some(budget_tokens),
                    );
                }
                AgentOutputFormat::Text => print_agent_subgraph(&response),
            }
        }

        QueryCmd::Wiki {
            name,
            include_inferred,
            branch,
        } => {
            let page = wiki::render_symbol(&store, &branch, &name, include_inferred)?;
            print!("{}", page.markdown);
        }

        QueryCmd::Search {
            query,
            kind,
            file,
            limit,
            offset,
            include_details,
            budget_tokens,
            format,
            branch,
        } => {
            let hits =
                search::search_filtered(&store, &branch, &query, kind.as_deref(), file.as_deref())?;
            match format {
                AgentOutputFormat::AgentJson => {
                    let response = gitcortex_mcp::mcp::agent::format_search_page(
                        &store,
                        &branch,
                        &query,
                        hits,
                        false,
                        offset.min(10_000),
                        limit.clamp(1, 200),
                        if include_details {
                            gitcortex_mcp::mcp::agent::SearchDetail::Full
                        } else {
                            gitcortex_mcp::mcp::agent::SearchDetail::Compact
                        },
                        budget_tokens,
                    )?;
                    print_indexed_json(
                        serde_json::to_value(&response)?,
                        &index,
                        Some(budget_tokens),
                    );
                }
                AgentOutputFormat::Text => {
                    if hits.is_empty() {
                        println!(
                            "{}",
                            empty_msg(&format!("no matches for '{query}'"), &branch)
                        );
                    }
                    for h in hits
                        .into_iter()
                        .skip(offset.min(10_000))
                        .take(limit.clamp(1, 200))
                    {
                        println!(
                            "{}  {} {}  {}{}{}  {}",
                            paint(score_style(), &format!("{:>4}", h.score)),
                            paint(name_style(), &h.name),
                            paint(kind_style_from_str(&h.kind), &format!("({})", h.kind)),
                            paint(path_style(), &h.file),
                            paint(path_style(), ":"),
                            paint(path_style(), &h.start_line.to_string()),
                            paint(hint_style(), &format!("[{}]", h.qualified_name)),
                        );
                    }
                }
            }
        }

        QueryCmd::Tour {
            seed,
            limit,
            branch,
        } => {
            let t = tour::generate(&store, &branch, seed.as_deref(), Some(limit))?;
            print!("{}", tour::render_markdown(&t));
        }
        QueryCmd::FindGodNodes {
            min_in_degree,
            limit,
            branch,
        } => {
            let nodes =
                centrality::find_god_nodes(&store, &branch, Some(min_in_degree), Some(limit))?;
            if nodes.is_empty() {
                println!(
                    "{}",
                    paint(
                        hint_style(),
                        &format!(
                            "no symbols with ≥{min_in_degree} inbound calls on branch '{branch}'"
                        )
                    )
                );
            } else {
                println!(
                    "  {} {}",
                    paint(header_style(), "Hub symbols:"),
                    paint(hint_style(), &format!("({})", nodes.len()))
                );
                for n in &nodes {
                    println!(
                        "    {} {} {}  {}",
                        paint(kind_style_from_str(&n.kind), &n.kind),
                        paint(name_style(), &n.name),
                        paint(hint_style(), &format!("({} callers)", n.in_degree)),
                        paint(path_style(), &format!("{}:{}", n.file, n.start_line)),
                    );
                }
            }
        }
        QueryCmd::FindClusters {
            min_cluster_size,
            limit,
            branch,
        } => {
            let clusters =
                clustering::find_clusters(&store, &branch, Some(min_cluster_size), Some(limit))?;
            if clusters.is_empty() {
                println!(
                    "{}",
                    paint(
                        hint_style(),
                        &format!(
                            "no clusters of ≥{min_cluster_size} members found on branch '{branch}'"
                        )
                    )
                );
            } else {
                println!(
                    "  {} {}",
                    paint(header_style(), "Clusters:"),
                    paint(hint_style(), &format!("({})", clusters.len()))
                );
                for c in &clusters {
                    println!(
                        "\n  {} {} {}",
                        paint(header_style(), &c.label),
                        paint(hint_style(), &format!("({} members)", c.size)),
                        if c.size > c.members.len() {
                            paint(hint_style(), &format!("[showing {}]", c.members.len()))
                        } else {
                            String::new()
                        }
                    );
                    for m in &c.members {
                        println!(
                            "    {} {}  {}",
                            paint(kind_style_from_str(&m.kind), &m.kind),
                            paint(name_style(), &m.name),
                            paint(path_style(), &format!("{}:{}", m.file, m.start_line)),
                        );
                    }
                }
            }
        }
    }
    Ok(())
}

/// Printed by `println!` after the payload.
const NEWLINE_BYTES: usize = 1;
/// Field that the first MCP answer of a session has and the CLI does not.
const MCP_ONLY_BYTES: usize = r#","graph_generation":0"#.len();

/// Leaves room for `MCP_ONLY_BYTES`, so that the possible matches are the ones
/// an MCP answer lists, unless that would cost a confirmed row.
fn enforce_cli_budget(data: &mut serde_json::Map<String, serde_json::Value>, budget: usize) {
    use gitcortex_mcp::mcp::agent::enforce_envelope_budget;
    let as_mcp = data.contains_key("possible_matches").then(|| {
        let mut copy = data.clone();
        enforce_envelope_budget(&mut copy, budget, MCP_ONLY_BYTES);
        copy
    });
    enforce_envelope_budget(data, budget, NEWLINE_BYTES);
    if let Some(copy) = as_mcp {
        if copy["coverage"]["returned"] == data["coverage"]["returned"] {
            *data = copy;
        }
    }
}

fn format_indexed_json(
    mut data: serde_json::Value,
    index: &gitcortex_mcp::mcp::readiness::IndexReadiness,
    budget_tokens: Option<usize>,
) -> String {
    if let Some(object) = data.as_object_mut() {
        object.insert("index".to_owned(), json!(index));
        let complete =
            index.state == "ready" && !gitcortex_mcp::mcp::guidance::hides_inferred(object);
        object.insert("evidence_complete".to_owned(), json!(complete));
        if let Some(budget) = budget_tokens {
            enforce_cli_budget(object, budget);
        }
    }
    data.to_string()
}

fn print_indexed_json(
    data: serde_json::Value,
    index: &gitcortex_mcp::mcp::readiness::IndexReadiness,
    budget_tokens: Option<usize>,
) {
    println!("{}", format_indexed_json(data, index, budget_tokens));
}

fn print_possible(matches: &[gitcortex_mcp::mcp::possible::PossibleMatch]) {
    if matches.is_empty() {
        return;
    }
    println!(
        "  {}",
        paint(
            header_style(),
            "possible matches (same name only, not confirmed):"
        )
    );
    for item in matches {
        let via = item.via.as_deref().map(|via| format!("  via {via}"));
        let via = via.unwrap_or_default();
        println!(
            "    {} {} {}  {}{}",
            paint(hint_style(), &format!("hop {}", item.hop)),
            paint(hint_style(), &item.relation),
            paint(name_style(), &item.qualified_name),
            paint(path_style(), &format!("{}:{}", item.file, item.line)),
            paint(hint_style(), &via),
        );
    }
}

fn print_agent_subgraph(response: &gitcortex_mcp::mcp::agent::AgentSubgraphResponse) {
    println!(
        "{} {}",
        paint(header_style(), "[GitCortex]"),
        paint(hint_style(), &response.answer)
    );
    print_candidates(&response.candidates);
    for item in &response.evidence {
        println!(
            "  {} {}  {}  {}",
            paint(header_style(), &item.relation),
            paint(name_style(), &item.qualified_name),
            paint(path_style(), &format!("{}:{}", item.file, item.line)),
            paint(hint_style(), &format!("[{}]", item.confidence)),
        );
    }
    if response.coverage.truncated {
        println!(
            "  {}",
            paint(
                hint_style(),
                &format!(
                    "showing {} of {} direct relationships",
                    response.coverage.returned, response.coverage.direct_relations
                )
            )
        );
    }
    print_possible(&response.possible_matches);
    if let Some(next) = &response.next_action {
        println!("  {}", paint(hint_style(), next));
    }
}

fn print_agent_callers(response: &gitcortex_mcp::mcp::agent::AgentCallersResponse) {
    use gitcortex_mcp::mcp::agent::AgentStatus;

    println!(
        "{} {}",
        paint(header_style(), "[GitCortex]"),
        paint(
            if response.status == AgentStatus::Ok {
                risk_style(&response.risk_level)
            } else {
                hint_style()
            },
            &response.answer,
        )
    );
    print_candidates(&response.candidates);
    for item in &response.evidence {
        println!(
            "  {} {} {}  {}  {}",
            paint(hint_style(), &format!("hop {}", item.hop)),
            paint(name_style(), &item.qualified_name),
            paint(kind_style_from_str(&item.kind), &format!("({})", item.kind)),
            paint(path_style(), &format!("{}:{}", item.file, item.line)),
            paint(hint_style(), &format!("[{}]", item.confidence)),
        );
    }
    if response.coverage.truncated {
        println!(
            "  {}",
            paint(
                hint_style(),
                &format!(
                    "showing {} of {} ranked callers",
                    response.coverage.returned, response.coverage.total
                )
            )
        );
    }
    print_possible(&response.possible_matches);
    if let Some(next) = &response.next_action {
        println!("  {}", paint(hint_style(), next));
    }
}

fn print_agent_trace_path(response: &gitcortex_mcp::mcp::agent::AgentTracePathResponse) {
    println!(
        "{} {}",
        paint(header_style(), "[GitCortex]"),
        paint(hint_style(), &response.answer)
    );
    print_candidates(&response.candidates);
    for (i, step) in response.path.iter().enumerate() {
        let lead = if i == 0 {
            " ".to_owned()
        } else {
            arrow().to_string()
        };
        println!(
            "  {} {} {}  {}{}",
            lead,
            paint(name_style(), &step.qualified_name),
            paint(kind_style_from_str(&step.kind), &format!("({})", step.kind)),
            paint(path_style(), &format!("{}:{}", step.file, step.line)),
            step.confidence
                .as_deref()
                .map(|c| format!("  {}", paint(hint_style(), &format!("[{c}]"))))
                .unwrap_or_default(),
        );
    }
    if let Some(next) = &response.next_action {
        println!("  {}", paint(hint_style(), next));
    }
}

fn print_agent_callees(response: &gitcortex_mcp::mcp::agent::AgentCalleesResponse, branch: &str) {
    print_candidates(&response.candidates);
    if response.hops.iter().all(|h| h.callees.is_empty()) {
        println!("{}", empty_msg(&response.answer, branch));
    } else {
        println!(
            "{} {}",
            paint(header_style(), "callees of"),
            paint(name_style(), &format!("'{}'", response.function)),
        );
        println!("  {}", paint(hint_style(), &response.answer));
        for hop in &response.hops {
            if hop.callees.is_empty() {
                continue;
            }
            println!("  {} {}:", paint(hint_style(), "hop"), hop.hop);
            for c in &hop.callees {
                println!(
                    "    {} {} {}  {}",
                    paint(name_style(), &c.qualified_name),
                    paint(kind_style_from_str(&c.kind), &format!("({})", c.kind)),
                    paint(path_style(), &format!("{}:{}", c.file, c.start_line)),
                    paint(hint_style(), &format!("[{}]", c.confidence)),
                );
            }
        }
    }
    print_possible(&response.possible_matches);
    if let Some(next) = &response.next_action {
        println!("  {}", paint(hint_style(), next));
    }
}

/// One candidate row; the node id lets a user disambiguate symbols that share
/// a qualified name.
pub(crate) fn candidate_line(c: &gitcortex_mcp::mcp::agent::SymbolCandidate) -> String {
    format!(
        "{} {}  {}  id={}",
        c.kind,
        c.qualified_name,
        format_args!("{}:{}", c.file, c.start_line),
        c.id
    )
}

fn print_candidates(candidates: &[gitcortex_mcp::mcp::agent::SymbolCandidate]) {
    if candidates.is_empty() {
        return;
    }
    println!("  {}", paint(header_style(), "qualified candidates:"));
    for candidate in candidates {
        println!("    {}", paint(name_style(), &candidate_line(candidate)));
    }
}

fn empty_msg(prefix: &str, branch: &str) -> String {
    format!(
        "{} {}",
        paint(hint_style(), prefix),
        paint(hint_style(), &format!("on branch '{branch}'"))
    )
}

fn print_agent_symbol_context(response: &gitcortex_mcp::mcp::agent::AgentSymbolContextResponse) {
    println!(
        "{} {}",
        paint(header_style(), "[GitCortex]"),
        paint(hint_style(), &response.answer)
    );
    if let Some(symbol) = &response.symbol {
        println!(
            "  {} {} {}  {}",
            paint(header_style(), "definition:"),
            paint(kind_style_from_str(&symbol.kind), &symbol.kind),
            paint(name_style(), &symbol.qualified_name),
            paint(
                path_style(),
                &format!("{}:{}", symbol.file, symbol.start_line)
            )
        );
    }
    print_candidates(&response.candidates);
    for (label, relations) in [
        ("callers", &response.callers),
        ("callees", &response.callees),
        ("used_by", &response.used_by),
    ] {
        if relations.is_empty() {
            continue;
        }
        println!(
            "  {} {}",
            paint(header_style(), &format!("{label}:")),
            paint(hint_style(), &format!("({})", relations.len()))
        );
        for item in relations {
            println!(
                "    {} {}  {}",
                paint(kind_style_from_str(&item.kind), &item.qualified_name),
                paint(path_style(), &format!("{}:{}", item.file, item.line)),
                paint(hint_style(), &format!("[{}]", item.confidence)),
            );
        }
    }
    if response.coverage.truncated {
        println!(
            "  {}",
            paint(
                hint_style(),
                &format!(
                    "showing {} of {} related symbols",
                    response.coverage.returned, response.coverage.total
                )
            )
        );
    }
    print_possible(&response.possible_matches);
}

fn parse_node_kind(s: &str) -> Option<NodeKind> {
    match s {
        "file" => Some(NodeKind::File),
        "folder" => Some(NodeKind::Folder),
        "module" => Some(NodeKind::Module),
        "struct" => Some(NodeKind::Struct),
        "enum" => Some(NodeKind::Enum),
        "enum_member" | "enum-member" => Some(NodeKind::EnumMember),
        "trait" => Some(NodeKind::Trait),
        "interface" => Some(NodeKind::Interface),
        "type_alias" | "type-alias" => Some(NodeKind::TypeAlias),
        "function" => Some(NodeKind::Function),
        "method" => Some(NodeKind::Method),
        "property" => Some(NodeKind::Property),
        "constant" => Some(NodeKind::Constant),
        "macro" => Some(NodeKind::Macro),
        "annotation" => Some(NodeKind::Annotation),
        "section" => Some(NodeKind::Section),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gitcortex_mcp::mcp::readiness::IndexReadiness;

    fn sample_index(state: &'static str) -> IndexReadiness {
        IndexReadiness {
            state,
            branch: "gcx-bench".to_owned(),
            checkout_branch: Some("gcx-bench".to_owned()),
            checkout_revision: Some("227381db0ee83dfa4341f1e27ff9617c0f5ad992".to_owned()),
            target_revision: Some("227381db0ee83dfa4341f1e27ff9617c0f5ad992".to_owned()),
            indexed_revision: Some("227381db0ee83dfa4341f1e27ff9617c0f5ad992".to_owned()),
            working_tree_verified: state == "ready",
            reason: None,
            unindexed_files: Vec::new(),
            next_action: "Verify source and tests; ignored, oversized, unsupported, and dynamic code can be absent from the static graph.".to_owned(),
            only_uncommitted_edits: false,
        }
    }

    #[test]
    fn possible_matches_are_the_same_as_in_an_mcp_answer() {
        const BUDGET_TOKENS: usize = 600;
        let index = sample_index("ready");
        let rows: Vec<_> = (0..10)
            .map(|i| json!({"relation": "possible_called_by", "qualified_name": format!("m::f{i}"), "file": "src/adapters/collections.rs", "line": i, "hop": 1}))
            .collect();
        for pad in 0..150 {
            let raw = json!({
                "answer": "x".repeat(1100 + pad),
                "evidence": [],
                "possible_matches": rows,
                "coverage": {"total": 0, "confidence_mix": {"inferred_omitted": 10}},
                "next_action": "Verify in source.",
            });
            let mut mcp = raw.as_object().unwrap().clone();
            mcp.insert("index".to_owned(), json!(index));
            mcp.insert("evidence_complete".to_owned(), json!(false));
            mcp.insert("graph_generation".to_owned(), json!(0));
            mcp.insert("next".to_owned(), json!("Check them in source."));
            gitcortex_mcp::mcp::agent::enforce_envelope_budget(&mut mcp, BUDGET_TOKENS, 0);

            let cli = format_indexed_json(raw, &index, Some(BUDGET_TOKENS));
            let cli: serde_json::Value = serde_json::from_str(&cli).unwrap();
            assert!(cli["possible_matches"].as_array().unwrap().len() < 10);
            assert_eq!(
                cli["possible_matches"], mcp["possible_matches"],
                "pad={pad}"
            );
        }
    }

    #[test]
    fn room_for_mcp_fields_never_costs_a_confirmed_row() {
        const BUDGET_TOKENS: usize = 600;
        let index = sample_index("ready");
        let rows = |n: usize| -> Vec<_> {
            (0..n)
                .map(|i| json!({"relation": "called_by", "qualified_name": format!("m::f{i}"), "file": "src/adapters/collections.rs", "line": i}))
                .collect()
        };
        for (confirmed, possible) in [(5, 5), (20, 5)] {
            let mut reserve_would_cost_a_row = false;
            for pad in (0..1300).step_by(5) {
                let raw = json!({
                    "answer": "x".repeat(400 + pad),
                    "evidence": rows(confirmed),
                    "possible_matches": rows(possible),
                    "coverage": {"total": confirmed, "confidence_mix": {"inferred_omitted": possible}},
                });
                let trimmed = |reserve: usize| {
                    let mut data = raw.as_object().unwrap().clone();
                    data.insert("index".to_owned(), json!(index));
                    data.insert("evidence_complete".to_owned(), json!(false));
                    gitcortex_mcp::mcp::agent::enforce_envelope_budget(
                        &mut data,
                        BUDGET_TOKENS,
                        reserve,
                    );
                    data["evidence"].clone()
                };
                let kept = trimmed(NEWLINE_BYTES);
                reserve_would_cost_a_row |= trimmed(MCP_ONLY_BYTES) != kept;
                let cli = format_indexed_json(raw, &index, Some(BUDGET_TOKENS));
                assert!(cli.len() < BUDGET_TOKENS * 4);
                let cli: serde_json::Value = serde_json::from_str(&cli).unwrap();
                assert_eq!(cli["evidence"], kept, "pad={pad}");
            }
            assert!(reserve_would_cost_a_row, "the sweep misses the boundary");
        }
    }

    #[test]
    fn format_indexed_json_enforces_budget_including_envelope_and_newline() {
        let evidence: Vec<_> = (0..30)
            .map(|i| {
                json!({
                    "hop": 1,
                    "symbol": format!("caller_{i}"),
                    "qualified_name": format!("crate::tests::caller_{i}"),
                    "kind": "function",
                    "file": "crates/searcher/src/searcher/glue.rs",
                    "line": 100 + i,
                    "signature": format!("fn caller_{i}(searcher: &Searcher) -> Result<()>"),
                    "confidence": "inferred",
                    "is_test": false,
                })
            })
            .collect();
        let raw = json!({
            "status": "ok",
            "answer": "30 caller(s) within 2 hop(s) of 'crate::Searcher::line_number' — change risk HIGH.",
            "query": "crate::Searcher::line_number",
            "branch": "gcx-bench",
            "depth": 2,
            "risk_level": "HIGH",
            "evidence": evidence,
            "coverage": {
                "total": 30,
                "returned": 30,
                "truncated": false,
                "confidence_mix": { "extracted": 1, "resolved": 0, "inferred": 29 }
            }
        });

        for (state, budget_tokens) in [("ready", 1200usize), ("ready", 400), ("unverified", 600)] {
            let index = sample_index(state);
            let rendered = format_indexed_json(raw.clone(), &index, Some(budget_tokens));
            // `println!` appends 1 trailing newline byte.
            let payload_bytes = rendered.len() + 1;
            let tokens_est = payload_bytes.div_ceil(4);
            assert!(
                tokens_est <= budget_tokens,
                "state={state} budget={budget_tokens}: payload_bytes={payload_bytes} tokens_est={tokens_est}"
            );
            let parsed: serde_json::Value = serde_json::from_str(&rendered).unwrap();
            assert_eq!(parsed["index"]["state"], state);
            assert_eq!(parsed["evidence_complete"], state == "ready");
            let returned = parsed["evidence"].as_array().unwrap().len();
            assert!(returned >= 1, "must retain at least 1 evidence item");
            assert_eq!(parsed["coverage"]["returned"], returned);
            assert_eq!(parsed["coverage"]["truncated"], returned < 30);
        }
    }
}

#[cfg(test)]
mod candidate_tests {
    use super::candidate_line;
    use gitcortex_mcp::mcp::agent::SymbolCandidate;

    #[test]
    fn candidate_line_carries_the_node_id() {
        let c = SymbolCandidate {
            id: "0b9f9e2c-0000-5000-8000-000000000001".to_owned(),
            name: "dispatch".to_owned(),
            qualified_name: "dispatch".to_owned(),
            kind: "function".to_owned(),
            file: "pkg/alpha.py".to_owned(),
            start_line: 4,
            visibility: "pub".to_owned(),
        };
        let line = candidate_line(&c);
        assert!(
            line.contains("id=0b9f9e2c-0000-5000-8000-000000000001"),
            "{line}"
        );
        assert!(line.contains("pkg/alpha.py:4"), "{line}");
    }
}
