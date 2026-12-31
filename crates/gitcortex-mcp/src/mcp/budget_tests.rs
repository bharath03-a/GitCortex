use super::*;

const CONFIRMED: usize = 25;
const HIDDEN: usize = 115;
const REVISION: &str = "af6b6c543b224d348a8876f0c06245d9ea7929c5";

fn row(relation: &str, i: usize) -> Value {
    json!({
        "relation": relation, "direction": "in", "symbol": format!("caller_{i}"),
        "qualified_name": format!("crate::Searcher::caller_{i}"), "kind": "method",
        "file": "crates/searcher/src/searcher/mod.rs", "line": 600 + i,
        "confidence": "resolved", "is_test": false,
    })
}

fn rows(relation: &str, n: usize) -> Vec<Value> {
    (0..n).map(|i| row(relation, i)).collect()
}

fn caller(i: usize) -> Value {
    json!({
        "hop": 1 + i / 20, "symbol": format!("caller_{i}"),
        "qualified_name": format!("crate::Searcher::caller_{i}"), "kind": "method",
        "file": "crates/searcher/src/searcher/mod.rs", "line": 600 + i,
        "signature": format!("fn caller_{i}<M, S>(&self, matcher: M, write_to: S) -> Result<(), S::Error>"),
        "confidence": "resolved", "is_test": i == 24,
    })
}

fn callee(i: usize) -> Value {
    json!({
        "kind": "method", "name": format!("callee_{i}"),
        "qualified_name": format!("crate::Searcher::callee_{i}"),
        "file": "crates/searcher/src/searcher/mod.rs", "start_line": 600 + i,
        "confidence": "resolved",
    })
}

/// An answer as the MCP server and the CLI pass it to `fit`.
fn answer(lists: Value, confirmed: usize, possible: usize) -> Data {
    let guesses: Vec<_> = (0..possible)
        .map(|i| {
            json!({
                "relation": "possible_called_by", "file": format!("crates/printer/src/file_{i}.rs"),
                "qualified_name": format!("crate::Printer::guess_{i}"), "line": 100 + i,
                "hop": 1 + i % 2, "via": "crate::Searcher::caller_0",
            })
        })
        .collect();
    let mut data = json!({
        "status": "ok", "query": "crate::Searcher::target", "branch": "main", "depth": 2,
        "answer": format!("{confirmed} confirmed row(s) for 'crate::Searcher::target'."),
        "symbol": {
            "id": "8f103bfc-34b8-509d-9899-c2bee5a7be97", "name": "target",
            "qualified_name": "crate::Searcher::target", "kind": "method",
            "file": "crates/searcher/src/searcher/mod.rs", "start_line": 811,
            "visibility": "pub_crate",
        },
        "coverage": {
            "total": confirmed, "returned": confirmed, "truncated": false,
            "confidence_mix": {"extracted": 0, "resolved": confirmed, "inferred": 0, "inferred_omitted": if possible > 0 { HIDDEN } else { 0 }},
        },
        "index": {
            "state": "ready", "branch": "main", "checkout_branch": "main",
            "checkout_revision": REVISION, "target_revision": REVISION,
            "indexed_revision": REVISION, "working_tree_verified": true,
            "next_action": "Verify source and tests; dynamic code can be absent from the static graph.",
        },
        "evidence_complete": possible == 0, "graph_generation": 0,
        "next": "115 name-only match(es) are not confirmed: check them in source.",
        "next_action": "Verify name-only matches in source.",
    });
    let object = data.as_object_mut().unwrap();
    if possible > 0 {
        object.insert(POSSIBLE.to_owned(), json!(guesses));
    }
    object.extend(lists.as_object().unwrap().clone());
    data.as_object().unwrap().clone()
}

/// Every kind of graph answer with that many rows.
fn answers(confirmed: usize, possible: usize) -> Vec<(&'static str, Data)> {
    let callers: Vec<_> = (0..confirmed).map(caller).collect();
    let callees: Vec<_> = (0..confirmed).map(callee).collect();
    let (near, far) = callees.split_at(confirmed.div_ceil(2));
    let body = "x".repeat(300);
    let split = confirmed / 3;
    [
        (
            "callers",
            json!({"risk_level": "HIGH", "evidence": callers}),
        ),
        (
            "callees",
            json!({"hops": [{"hop": 1, "callees": near}, {"hop": 2, "callees": far}]}),
        ),
        (
            "context",
            json!({
                "depth": null,
                "body": body,
                "used_by": rows("used_by", split), "callees": rows("calls", split),
                "callers": rows("called_by", confirmed - 2 * split),
            }),
        ),
        (
            "subgraph",
            json!({
                "body": body, "relation_counts": {"called_by": confirmed}, "direction": "in",
                "evidence": rows("called_by", confirmed),
            }),
        ),
    ]
    .map(|(name, lists)| (name, answer(lists, confirmed, possible)))
    .to_vec()
}

/// The same answer later in a session, with less to save: the index block is
/// already short and the question is a short name.
fn later_call(data: &Data) -> Data {
    let mut data = data.clone();
    data["index"] = json!({
        "state": "ready", "unchanged": true, "branch": "main", "working_tree_verified": true,
    });
    data["query"] = json!("target");
    data
}

fn size(data: &Data) -> usize {
    serde_json::to_string(data).unwrap().len()
}

fn fit_to(data: &Data, bytes: usize) -> Data {
    let mut fitted = data.clone();
    fit(&mut fitted, bytes, 0);
    fitted
}

fn confirmed_rows(data: &Data) -> Vec<Value> {
    let mut data = data.clone();
    let shape = shape(&data).unwrap();
    row_lists(&mut data, &shape)
        .into_iter()
        .flat_map(|list| list.clone())
        .collect()
}

/// Confirmed rows that fit with all their metadata, next to the three possible
/// rows that a long list used to share its place with.
fn rows_with_metadata(data: &Data, bytes: usize) -> usize {
    let mut data = data.clone();
    let shape = shape(&data).unwrap();
    data.remove("next");
    data.remove("body");
    loop {
        let confirmed = confirmed_len(&mut data, &shape);
        let reserved = if confirmed > 5 { 3 } else { 0 };
        while list_len(&data, POSSIBLE) > reserved {
            pop_possible(&mut data);
        }
        if confirmed == 0 || size(&data) <= bytes {
            return confirmed;
        }
        pop_confirmed(&mut data, &shape);
    }
}

#[test]
fn no_budget_hides_all_possible_rows_or_costs_a_confirmed_one() {
    let shapes = [(CONFIRMED, 5), (5, 5), (3, 2), (1, 9), (0, 10), (12, 0)];
    for (confirmed, possible) in shapes {
        let first = answers(confirmed, possible);
        let later = first.iter().map(|(name, data)| (*name, later_call(data)));
        for (name, data) in later.collect::<Vec<_>>().into_iter().chain(first) {
            for bytes in (1600..=size(&data)).step_by(29) {
                let fitted = fit_to(&data, bytes);
                let at = format!("{name} {confirmed}+{possible} in {bytes}: {fitted:?}");
                assert!(size(&fitted) <= bytes, "{at}");

                let kept = confirmed_rows(&fitted);
                let guesses = list_len(&fitted, POSSIBLE);
                assert!(kept.len() >= rows_with_metadata(&data, bytes), "{at}");
                assert!(guesses >= possible.min(1), "{at}");
                assert!(kept.len() <= 5 || guesses >= possible.min(3), "{at}");
                assert_eq!(fitted["coverage"]["returned"], kept.len(), "{at}");
                assert_eq!(
                    fitted["coverage"]["truncated"],
                    kept.len() < confirmed,
                    "{at}"
                );
            }
        }
    }
}

#[test]
fn metadata_goes_before_rows_and_what_an_agent_needs_stays() {
    for (name, data) in answers(CONFIRMED, 5) {
        for bytes in (1600..=size(&data)).step_by(29) {
            let fitted = fit_to(&data, bytes);
            let at = format!("{name} in {bytes}: {fitted:?}");
            let kept = confirmed_rows(&fitted);
            let line = if name == "callees" {
                "start_line"
            } else {
                "line"
            };
            for row in &kept {
                for key in ["qualified_name", "file", line, "confidence"] {
                    assert!(row.get(key).is_some(), "{key}: {at}");
                }
                assert_eq!(name == "callers", row.get("hop").is_some(), "{at}");
            }
            let all_rows = kept.len() == CONFIRMED && list_len(&fitted, POSSIBLE) == 5;
            if !all_rows {
                let keys = ["symbol", "name", "signature", "kind", "direction"];
                assert!(
                    kept.iter().all(|r| keys.iter().all(|k| r.get(k).is_none())),
                    "{at}"
                );
                assert!(!fitted.contains_key("body") && !fitted.contains_key("next"));
                assert_eq!(fitted["index"].as_object().unwrap().len(), 4, "{at}");
            }
            assert_eq!(fitted["index"]["indexed_revision"], REVISION);
            assert_eq!(fitted["evidence_complete"], false);
            assert_eq!(
                fitted["symbol"]["qualified_name"],
                "crate::Searcher::target"
            );
        }
    }
}

#[test]
fn a_cut_confirmed_list_says_how_many_rows_are_missing_and_where_they_are() {
    for (name, data) in answers(CONFIRMED, 5) {
        let fitted = fit_to(&data, 2400);
        let cut = CONFIRMED - confirmed_rows(&fitted).len();
        assert!(cut > 0);
        let action = fitted["next_action"].as_str().unwrap();
        let command = match name {
            "callers" => "find-callers <name> --depth 2 --limit 100 --budget-tokens 8000",
            "callees" => "find-callees <name> --depth 2",
            "context" => "symbol-context <name> --limit 100 --budget-tokens 8000",
            _ => "get-subgraph <name> --depth 2 --direction in --limit 100 --budget-tokens 8000",
        };
        let note =
            format!("{cut} confirmed row(s) not shown: `gcx query {command}` lists up to 100. ");
        assert!(action.starts_with(&note), "{action}");
        assert!(action.ends_with(" Verify name-only matches in source."));
        assert_eq!(action.matches("not shown").count(), 1, "{action}");

        // A second pass, as after the wrapper metadata is added, agrees.
        assert_eq!(fit_to(&fitted, 2400), fitted);
        let whole = fit_to(&data, size(&data));
        assert_eq!(whole, data, "an answer that fits is not changed");
    }
}

#[test]
fn an_index_that_is_not_ready_keeps_its_warning() {
    let (_, mut data) = answers(CONFIRMED, 5).remove(0);
    let warning = "Run gcx init: files are missing.";
    data["index"]["state"] = json!("unverified");
    data["index"]["next_action"] = json!(warning);
    data["index"]["checkout_revision"] = json!("0000000000000000000000000000000000000000");
    let fitted = fit_to(&data, 2400);
    assert_eq!(fitted["index"]["next_action"], warning);
    assert_eq!(
        fitted["index"]["checkout_revision"],
        data["index"]["checkout_revision"]
    );

    data.insert("warning".to_owned(), json!(warning));
    let fitted = fit_to(&data, 2400);
    assert_eq!(fitted["warning"], warning);
    assert_eq!(fitted["index"]["state"], "unverified");
    assert!(fitted["index"].get("next_action").is_none());
}

#[test]
fn a_node_id_in_the_question_stays() {
    let (_, mut data) = answers(CONFIRMED, 5).remove(0);
    data["query"] = data["symbol"]["id"].clone();
    let fitted = fit_to(&data, 2400);
    assert_eq!(fitted["symbol"]["id"], data["query"]);
    assert_eq!(fitted["query"], data["query"]);
}

#[test]
fn guesses_that_were_asked_for_go_before_confirmed_rows() {
    let mut far = callee(0);
    far["confidence"] = json!("resolved");
    let near: Vec<_> = (1..20)
        .map(|i| {
            let mut row = callee(i);
            row["confidence"] = json!("inferred");
            row
        })
        .collect();
    let hops = json!({"hops": [{"hop": 1, "callees": near}, {"hop": 2, "callees": [far]}]});
    let fitted = fit_to(&answer(hops, 20, 0), 1800);
    assert!(confirmed_rows(&fitted).len() < 20);
    assert_eq!(
        list_len(fitted["hops"][1].as_object().unwrap(), "callees"),
        1
    );
}

#[test]
fn an_oversized_possible_row_gives_way_to_a_confirmed_one() {
    let (_, mut data) = answers(1, 1).remove(0);
    data[POSSIBLE][0]["qualified_name"] = json!("x".repeat(2000));
    let fitted = fit_to(&data, 1600);
    assert_eq!(confirmed_rows(&fitted).len(), 1);
    assert!(!fitted.contains_key(POSSIBLE));
}

#[test]
fn the_command_for_cut_rows_asks_for_guesses_that_were_asked_for() {
    let (_, mut data) = answers(CONFIRMED, 0).remove(0);
    data["coverage"]["confidence_mix"]["inferred"] = json!(9);
    let fitted = fit_to(&data, 1600);
    let action = fitted["next_action"].as_str().unwrap();
    assert!(action.contains(" --include-inferred "), "{action}");
}

#[test]
fn no_command_is_named_when_it_lists_no_more_rows() {
    let (_, mut data) = answers(100, 0).remove(1);
    data["coverage"]["total"] = json!(130);
    let fitted = fit_to(&data, 100_000);
    let action = fitted["next_action"].as_str().unwrap();
    assert!(action.starts_with("30 row(s) not shown: 100 is the most."));
}

#[test]
fn the_note_about_cut_rows_never_exceeds_the_limit() {
    let (_, data) = answers(1, 0).remove(0);
    let mut empty = data.clone();
    empty["evidence"] = json!([]);
    let empty = fit_to(&fit_to(&empty, 1), usize::MAX);
    let base = size(&empty);
    for bytes in base..base + 200 {
        assert!(size(&fit_to(&data, bytes)) <= bytes, "{bytes}");
    }
}

#[test]
fn files_that_only_cut_rows_name_are_listed_nearest_first() {
    let (_, mut data) = answers(CONFIRMED, 5).remove(0);
    let files = [
        (12, "core/search.rs"),
        (13, "cli/main.rs"),
        (14, "a.rs"),
        (15, "b.rs"),
    ];
    for (row, file) in files {
        data["evidence"][row]["file"] = json!(file);
    }
    let fitted = fit_to(&data, 2400);
    assert!((5..12).contains(&confirmed_rows(&fitted).len()));
    assert_eq!(
        fitted["coverage"][OMITTED_FILES],
        json!(["core/search.rs", "cli/main.rs", "a.rs"])
    );
    assert_eq!(fit_to(&fitted, 2400), fitted);
    // A later, tighter pass keeps the names; rows go before names only down to five.
    let tighter = fit_to(&fitted, size(&fitted) - 60);
    assert_eq!(tighter["coverage"][OMITTED_FILES][0], "core/search.rs");
    for bytes in (1600..=size(&data)).step_by(29) {
        let fitted = fit_to(&data, bytes);
        assert!(size(&fitted) <= bytes);
        assert!(confirmed_rows(&fitted).len() >= rows_with_metadata(&data, bytes).min(5));
    }
}
