//! What an over-budget graph answer leaves out, and in which order.
//!
//! Repeated and optional metadata goes before any row: it can be read
//! elsewhere in the answer or in the source, a dropped row cannot.

use serde::Serialize;
use serde_json::{json, Map, Value};

use super::{
    agent::{confirmed_word, fits_byte_budget},
    guidance::{hint_is_optional, omitted_inferred},
};

type Data = Map<String, Value>;

/// Rows kept as (confirmed, possible) while the other list still has more.
/// Three possible rows show the nearest other files next to one farther hop.
/// A confirmed row is a certain break, so a short confirmed list goes before
/// all possible rows but one: that one says there is more than the list shows.
const ROW_FLOORS: [(usize, usize); 5] = [(5, 3), (5, 1), (1, 1), (1, 0), (0, 0)];

/// The highest `--limit` that `gcx query` takes.
const MAX_ROWS: usize = 100;

const POSSIBLE: &str = "possible_matches";

/// In `coverage`: files that only cut confirmed rows name, nearest first.
const OMITTED_FILES: &str = "omitted_files";
const MAX_OMITTED_FILES: usize = 3;

/// Where an answer keeps its confirmed rows.
struct Shape {
    /// In the order in which they lose rows.
    lists: &'static [&'static str],
    /// Rows sit one level down, in the `callees` of each entry of `hops`.
    by_hop: bool,
    /// The `gcx query` command that answers the same question.
    command: &'static str,
}

fn shape(data: &Data) -> Option<Shape> {
    let has = |key: &str| data.get(key).is_some_and(Value::is_array);
    let (lists, by_hop, command): (&'static [_], _, _) = if has("evidence") {
        let subgraph = data.contains_key("relation_counts");
        let command = if subgraph {
            "get-subgraph"
        } else {
            "find-callers"
        };
        (&["evidence"], false, command)
    } else if has("hops") {
        (&["hops"], true, "find-callees")
    } else if has("callers") && has("callees") && has("used_by") {
        (&["used_by", "callees", "callers"], false, "symbol-context")
    } else {
        return None;
    };
    Some(Shape {
        lists,
        by_hop,
        command,
    })
}

/// The confirmed lists, first the one that loses rows first.
fn row_lists<'a>(data: &'a mut Data, shape: &Shape) -> Vec<&'a mut Vec<Value>> {
    if shape.by_hop {
        let hops = data.get_mut("hops").and_then(Value::as_array_mut);
        return hops
            .into_iter()
            .flatten()
            .rev()
            .filter_map(|hop| hop.get_mut("callees")?.as_array_mut())
            .collect();
    }
    let mut lists: Vec<_> = data
        .iter_mut()
        .filter_map(|(key, value)| {
            let place = shape.lists.iter().position(|list| list == key)?;
            Some((place, value.as_array_mut()?))
        })
        .collect();
    lists.sort_by_key(|(place, _)| *place);
    lists.into_iter().map(|(_, list)| list).collect()
}

fn confirmed_len(data: &mut Data, shape: &Shape) -> usize {
    row_lists(data, shape).iter().map(|list| list.len()).sum()
}

/// Removes the last confirmed row and returns its file.
fn pop_confirmed(data: &mut Data, shape: &Shape) -> Option<Value> {
    let mut lists = row_lists(data, shape);
    let ends_in_guess = |list: &&mut Vec<Value>| {
        list.last()
            .and_then(|row| row.get("confidence"))
            .is_some_and(|confidence| confidence == "inferred")
    };
    let at = lists
        .iter()
        .position(ends_in_guess)
        .or_else(|| lists.iter().position(|list| !list.is_empty()));
    lists[at?].pop()?.get("file").cloned()
}

fn drop_omitted_files(data: &mut Data) -> bool {
    data.get_mut("coverage")
        .and_then(Value::as_object_mut)
        .is_some_and(|coverage| coverage.remove(OMITTED_FILES).is_some())
}

/// Names the files in `cut`, last cut row first, that no confirmed row shows.
/// A list that is down to its floor keeps the space for its rows.
fn name_omitted_files(data: &mut Data, shape: &Shape, cut: &[Value]) {
    let lists = row_lists(data, shape);
    let shown: Vec<&Value> = lists.iter().flat_map(|list| list.iter()).collect();
    let mut files: Vec<Value> = Vec::new();
    if shown.len() >= ROW_FLOORS[0].0 {
        for file in cut.iter().rev() {
            let is_shown = shown.iter().any(|row| row.get("file") == Some(file));
            if files.len() < MAX_OMITTED_FILES && !is_shown && !files.contains(file) {
                files.push(file.clone());
            }
        }
    }
    if let Some(coverage) = data.get_mut("coverage").and_then(Value::as_object_mut) {
        coverage.remove(OMITTED_FILES);
        if !files.is_empty() {
            coverage.insert(OMITTED_FILES.to_owned(), Value::Array(files));
        }
    }
}

pub(super) fn list_len(data: &Data, key: &str) -> usize {
    data.get(key).and_then(Value::as_array).map_or(0, Vec::len)
}

fn pop_possible(data: &mut Data) {
    if let Some(rows) = data.get_mut(POSSIBLE).and_then(Value::as_array_mut) {
        rows.pop();
    }
    if list_len(data, POSSIBLE) == 0 {
        data.remove(POSSIBLE);
    }
}

/// The options that make `gcx query` list the rows of this answer in full.
fn full_command(data: &Data, shape: &Shape) -> String {
    let mut command = format!("gcx query {} <name>", shape.command);
    let depth = data.get("depth").and_then(Value::as_u64);
    if let Some(depth) = depth.filter(|depth| *depth > 1) {
        command.push_str(&format!(" --depth {depth}"));
    }
    if let Some(direction) = data.get("direction").and_then(Value::as_str) {
        command.push_str(&format!(" --direction {direction}"));
    }
    let mix = data.get("coverage").and_then(|c| c.get("confidence_mix"));
    let guesses = mix.and_then(|mix| mix.get("inferred")?.as_u64());
    if guesses.is_some_and(|count| count > 0) {
        command.push_str(" --include-inferred");
    }
    // `find-callees` has no budget and lists the most rows by itself.
    if !shape.by_hop {
        command.push_str(&format!(" --limit {MAX_ROWS} --budget-tokens 8000"));
    }
    command
}

fn cut_note(data: &Data, total: usize, returned: usize, shape: &Shape) -> String {
    if returned >= total {
        return String::new();
    }
    let cut = total - returned;
    let confirmed = confirmed_word(omitted_inferred(data));
    if returned >= MAX_ROWS {
        return format!("{cut} {confirmed}row(s) not shown: {MAX_ROWS} is the most.");
    }
    let command = full_command(data, shape);
    format!("{cut} {confirmed}row(s) not shown: `{command}` lists up to {MAX_ROWS}.")
}

/// Brings the row counts, and the note about cut rows in `next_action`, in
/// step with the rows that are left.
fn sync_counts(data: &mut Data, shape: &Shape) {
    let returned = confirmed_len(data, shape);
    let Some(coverage) = data.get("coverage").and_then(Value::as_object) else {
        return;
    };
    let count = |coverage: &Data, key: &str| coverage.get(key).and_then(Value::as_u64);
    let total = count(coverage, "total")
        .or_else(|| count(coverage, "direct_relations"))
        .unwrap_or(0) as usize;
    let before = count(coverage, "returned").unwrap_or(0) as usize;
    let old_note = cut_note(data, total, before, shape);
    let note = cut_note(data, total, returned, shape);
    if let Some(coverage) = data.get_mut("coverage").and_then(Value::as_object_mut) {
        coverage.insert("returned".to_owned(), json!(returned));
        coverage.insert("truncated".to_owned(), json!(returned < total));
    }
    let action = data.get("next_action").and_then(Value::as_str);
    let action = action.unwrap_or_default();
    let rest = action.strip_prefix(&old_note).unwrap_or(action).trim();
    let action = format!("{note} {rest}").trim().to_owned();
    if action.is_empty() {
        data.remove("next_action");
    } else {
        data.insert("next_action".to_owned(), json!(action));
    }
}

fn drop_optional_hint(data: &mut Data, _: &Shape) {
    if hint_is_optional(data) {
        data.remove("next");
    }
}

fn remove_copy(object: &mut Data, key: &str, of: &Value) {
    if !of.is_null() && object.get(key) == Some(of) {
        object.remove(key);
    }
}

fn drop_index_copies(data: &mut Data, _: &Shape) {
    let warning = data.get("warning").cloned().unwrap_or_default();
    let Some(index) = data.get_mut("index").and_then(Value::as_object_mut) else {
        return;
    };
    let revision = index.get("indexed_revision").cloned().unwrap_or_default();
    remove_copy(index, "target_revision", &revision);
    remove_copy(index, "checkout_revision", &revision);
    let branch = index.get("branch").cloned().unwrap_or_default();
    remove_copy(index, "checkout_branch", &branch);
    remove_copy(index, "next_action", &warning);
    if index.get("state").is_some_and(|state| state == "ready") {
        index.remove("next_action");
    }
    remove_copy(data, "branch", &branch);
}

fn drop_symbol_copies(data: &mut Data, _: &Shape) {
    let asked = ["query", "function"]
        .iter()
        .find_map(|key| data.get(*key).cloned())
        .unwrap_or_default();
    let Some(symbol) = data.get_mut("symbol").and_then(Value::as_object_mut) else {
        return;
    };
    // An ID in the question means that the qualified name is not unique.
    if symbol.get("id") != Some(&asked) {
        symbol.remove("id");
    }
    drop_short_name(symbol, "name");
    symbol.remove("visibility");
    let qualified_name = symbol.get("qualified_name").cloned().unwrap_or_default();
    remove_copy(data, "query", &qualified_name);
    remove_copy(data, "function", &qualified_name);
}

fn drop_short_name(row: &mut Data, key: &str) {
    let text = |key: &str| row.get(key).and_then(Value::as_str);
    if let (Some(name), Some(qualified)) = (text(key), text("qualified_name")) {
        if qualified.ends_with(name) {
            row.remove(key);
        }
    }
}

fn edit_rows(data: &mut Data, shape: &Shape, edit: impl Fn(&mut Data)) {
    row_lists(data, shape)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object_mut)
        .for_each(edit);
}

fn drop_row_copies(data: &mut Data, shape: &Shape) {
    edit_rows(data, shape, |row| {
        drop_short_name(row, "symbol");
        drop_short_name(row, "name");
        remove_copy(row, "is_test", &json!(false));
        // `called_by` and `calls` already tell the direction, `related` does not.
        if row.get("relation").is_some_and(|name| name != "related") {
            row.remove("direction");
        }
    });
}

fn drop_row_details(data: &mut Data, shape: &Shape) {
    edit_rows(data, shape, |row| {
        row.remove("signature");
        row.remove("kind");
    });
}

fn drop_body(data: &mut Data, _: &Shape) {
    data.remove("body");
}

const METADATA_STEPS: [fn(&mut Data, &Shape); 6] = [
    drop_optional_hint,
    drop_index_copies,
    drop_symbol_copies,
    drop_row_copies,
    drop_row_details,
    drop_body,
];

/// Drops metadata, then rows, until `data` fits. Other payloads are untouched.
pub(super) fn fit(data: &mut Data, budget_bytes: usize, trailing_bytes: usize) {
    let Some(shape) = shape(data) else { return };
    sync_counts(data, &shape);
    for step in METADATA_STEPS {
        if fits_byte_budget(data, budget_bytes, trailing_bytes) {
            return;
        }
        step(data, &shape);
    }
    let named = data.get("coverage").and_then(|c| c.get(OMITTED_FILES));
    let mut cut = named.and_then(Value::as_array).cloned().unwrap_or_default();
    cut.reverse();
    while !fits_byte_budget(data, budget_bytes, trailing_bytes) {
        let confirmed = confirmed_len(data, &shape);
        let possible = list_len(data, POSSIBLE);
        let (few, some) = ROW_FLOORS[0];
        if confirmed <= few && possible <= some && drop_omitted_files(data) {
            continue;
        }
        let Some(floor) = ROW_FLOORS
            .iter()
            .find(|floor| confirmed > floor.0 || possible > floor.1)
        else {
            // `coverage` still says that rows are missing.
            data.remove("next_action");
            return;
        };
        if possible > floor.1 {
            pop_possible(data);
        } else {
            cut.extend(pop_confirmed(data, &shape));
            name_omitted_files(data, &shape, &cut);
        }
        sync_counts(data, &shape);
    }
}

/// `response` as it is after `fit`, before any wrapper metadata is added.
/// `None` when it is not a JSON object.
pub(super) fn fitted<T: Serialize>(response: &T, budget_tokens: usize) -> Option<Data> {
    let Ok(Value::Object(mut data)) = serde_json::to_value(response) else {
        return None;
    };
    fit(&mut data, budget_tokens.saturating_mul(4), 0);
    Some(data)
}

pub(super) fn omitted_files(data: &Data) -> Vec<String> {
    data.get("coverage")
        .and_then(|coverage| coverage.get(OMITTED_FILES)?.as_array())
        .into_iter()
        .flatten()
        .filter_map(|file| file.as_str().map(str::to_owned))
        .collect()
}

pub(super) fn next_action(data: &Data) -> Option<String> {
    let action = data.get("next_action")?.as_str()?;
    Some(action.to_owned())
}

#[cfg(test)]
#[path = "budget_tests.rs"]
mod tests;
