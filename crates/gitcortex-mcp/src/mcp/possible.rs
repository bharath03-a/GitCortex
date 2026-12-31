//! Name-only matches shown next to, and never inside, confirmed evidence.

use std::collections::{HashMap, HashSet};

use gitcortex_core::{
    graph::{Edge, Node},
    schema::EdgeConfidence,
};
use serde::Serialize;

use super::{
    agent::{relation_label, relation_line, relation_rank},
    helpers::is_test_file,
};

/// Rows listed whatever the number of confirmed ones.
const POSSIBLE_LIMIT: usize = 5;
/// A short confirmed list is topped up with possible rows to this many in all.
const COMBINED_TARGET: usize = 10;
/// Rows that stay while a confirmed list longer than `CONFIRMED_FLOOR` is
/// trimmed to the budget.
const POSSIBLE_RESERVED: usize = 3;
/// Confirmed rows that are never dropped in favour of possible ones.
const CONFIRMED_FLOOR: usize = 5;

#[derive(Debug, Clone, Serialize)]
pub struct PossibleMatch {
    /// `possible_` plus the relation, so a row read on its own is still marked.
    pub relation: String,
    pub qualified_name: String,
    pub file: String,
    pub line: u32,
    /// Hops from the queried symbol; all hops before the last are confirmed.
    pub hop: u8,
    /// Confirmed symbol this row was reached through, for rows past hop 1.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub via: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub is_test: bool,
}

/// A node behind a hidden name-only edge of a hop-by-hop walk.
#[derive(Debug, Clone)]
pub(super) struct Hidden {
    pub(super) node: Node,
    pub(super) hop: u8,
    pub(super) via: Option<String>,
}

impl PossibleMatch {
    pub(super) fn new(relation: &str, node: &Node, line: u32, hop: u8) -> Self {
        Self {
            relation: format!("possible_{relation}"),
            qualified_name: node.qualified_name.clone(),
            file: node.file.display().to_string(),
            line,
            hop,
            via: None,
            is_test: is_test_file(&node.file),
        }
    }
}

/// Rows for edges hidden during a hop-by-hop walk.
pub(super) fn from_hops(
    relation: &str,
    hidden: Vec<Hidden>,
    target_file: &str,
    confirmed: usize,
) -> Vec<PossibleMatch> {
    let rows = hidden
        .into_iter()
        .map(|Hidden { node, hop, via }| PossibleMatch {
            via,
            ..PossibleMatch::new(relation, &node, node.span.start_line, hop)
        })
        .collect();
    rank(rows, target_file, confirmed)
}

/// Rows for the hidden direct edges of `target`. A pair that also has a
/// confirmed edge of the same relation is not a possible match.
pub(super) fn from_edges(
    target: &Node,
    edges: &[Edge],
    by_id: &HashMap<String, &Node>,
    direction: &str,
    confirmed: usize,
) -> Vec<PossibleMatch> {
    let target_id = target.id.as_str();
    let direct = |edge: &Edge| {
        let (src, dst) = (edge.src.as_str(), edge.dst.as_str());
        let (other, way) = if src == target_id {
            (dst, "out")
        } else if dst == target_id {
            (src, "in")
        } else {
            return None;
        };
        (direction == "both" || direction == way)
            .then(|| (relation_label(&edge.kind, way), way, other))
    };
    let mut seen: HashSet<_> = edges
        .iter()
        .filter(|edge| edge.confidence != EdgeConfidence::Inferred)
        .filter_map(direct)
        .collect();
    let mut hidden: Vec<&Edge> = edges
        .iter()
        .filter(|edge| edge.confidence == EdgeConfidence::Inferred)
        .collect();
    hidden.sort_by_key(|edge| edge.line.unwrap_or(u32::MAX));
    let mut rows = Vec::new();
    for edge in hidden {
        let Some(key) = direct(edge) else { continue };
        let (relation, way, other) = (key.0, key.1, key.2.clone());
        let Some(node) = by_id.get(&other) else {
            continue;
        };
        if seen.insert(key) {
            let line = relation_line(way, edge.line, node);
            rows.push(PossibleMatch::new(relation, node, line, 1));
        }
    }
    rank(rows, &target.file.display().to_string(), confirmed)
}

/// Production before tests, other files before the target's own; every file
/// gets one row before any file gets a second. Each row rests on a single
/// unverified link whatever its hop, so within those groups a direct match
/// alternates with one farther away instead of hiding it.
fn rank(mut rows: Vec<PossibleMatch>, target_file: &str, confirmed: usize) -> Vec<PossibleMatch> {
    rows.sort_by_cached_key(|row| {
        (
            row.hop,
            row.is_test,
            row.file == target_file,
            relation_rank(row.relation.trim_start_matches("possible_")),
            row.file.clone(),
            row.qualified_name.clone(),
            row.line,
        )
    });
    let mut per_file: HashMap<(u8, String), usize> = HashMap::new();
    let mut ranked: Vec<_> = rows
        .into_iter()
        .map(|row| {
            let nth = per_file.entry((row.hop, row.file.clone())).or_insert(0);
            *nth += 1;
            (*nth, row)
        })
        .collect();
    let group = |row: &PossibleMatch| (row.is_test, row.file == target_file);
    ranked.sort_by_key(|(nth, row)| (group(row), row.hop, *nth));
    let mut places: HashMap<((bool, bool), bool), usize> = HashMap::new();
    let mut ranked: Vec<_> = ranked
        .into_iter()
        .map(|(_, row)| {
            let (group, farther) = (group(&row), row.hop > 1);
            let place = places.entry((group, farther)).or_insert(0);
            *place += 1;
            ((group, *place, farther), row)
        })
        .collect();
    ranked.sort_by_key(|(order, _)| *order);
    ranked.truncate(POSSIBLE_LIMIT.max(COMBINED_TARGET.saturating_sub(confirmed)));
    ranked.into_iter().map(|(_, row)| row).collect()
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Trim {
    Possible,
    Body,
    Confirmed,
    Nothing,
}

/// What to drop next from an over-budget answer. The body goes first: it can be
/// read from the file, a dropped row cannot. Only a long confirmed list makes
/// room for a few possible matches; a short one is never cut for them.
pub(super) fn next_trim(confirmed: usize, has_body: bool, possible: usize) -> Trim {
    let kept = if confirmed > CONFIRMED_FLOOR {
        POSSIBLE_RESERVED
    } else {
        0
    };
    if has_body {
        Trim::Body
    } else if possible > kept {
        Trim::Possible
    } else if confirmed > 0 {
        Trim::Confirmed
    } else {
        Trim::Nothing
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(file: &str, name: &str, hop: u8, is_test: bool) -> PossibleMatch {
        PossibleMatch {
            relation: "possible_called_by".to_owned(),
            qualified_name: name.to_owned(),
            file: file.to_owned(),
            line: 1,
            hop,
            via: None,
            is_test,
        }
    }

    #[test]
    fn rank_spreads_files_and_puts_tests_and_own_file_last() {
        let rows = vec![
            row("tests/t.rs", "t", 1, true),
            row("own.rs", "own", 1, false),
            row("a.rs", "a1", 1, false),
            row("a.rs", "a2", 1, false),
            row("b.rs", "b1", 1, false),
            row("c.rs", "far", 2, false),
        ];
        let names: Vec<_> = rank(rows, "own.rs", 5)
            .into_iter()
            .map(|r| r.qualified_name)
            .collect();
        assert_eq!(names, ["a1", "far", "b1", "a2", "own"]);
    }

    #[test]
    fn direct_matches_keep_every_second_place() {
        let direct = (0..6).map(|i| row(&format!("d{i}.rs"), "direct", 1, false));
        let second = (0..6).map(|i| row(&format!("s{i}.rs"), "second", 2, false));
        let third = (0..6).map(|i| row(&format!("t{i}.rs"), "third", 3, false));
        let tests = (0..6).map(|i| row(&format!("tests/{i}.rs"), "test", 1, true));
        let rows = tests.chain(third).chain(second).chain(direct).collect();
        let hops: Vec<_> = rank(rows, "own.rs", 5).iter().map(|r| r.hop).collect();
        assert_eq!(hops, [1, 2, 1, 2, 1]);
    }

    #[test]
    fn only_a_short_confirmed_list_is_topped_up() {
        let shown = |confirmed: usize| {
            let rows = (0..20).map(|i| row(&format!("f{i}.rs"), "f", 1, false));
            rank(rows.collect(), "own.rs", confirmed).len()
        };
        assert_eq!([0, 3, 5, 6, 40].map(shown), [10, 7, 5, 5, 5]);
    }

    #[test]
    fn trimming_never_cuts_a_short_confirmed_list_for_possible_rows() {
        assert_eq!(next_trim(10, true, 5), Trim::Body);
        assert_eq!(next_trim(0, true, 0), Trim::Body);
        assert_eq!(next_trim(10, false, 5), Trim::Possible);
        assert_eq!(next_trim(10, false, 3), Trim::Confirmed);
        assert_eq!(next_trim(5, false, 3), Trim::Possible);
        assert_eq!(next_trim(2, false, 1), Trim::Possible);
        assert_eq!(next_trim(1, false, 0), Trim::Confirmed);
        assert_eq!(next_trim(0, false, 0), Trim::Nothing);
    }
}
