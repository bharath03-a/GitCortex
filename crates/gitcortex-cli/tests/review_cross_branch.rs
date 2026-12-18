#![cfg(unix)]
mod common;

use std::{
    io::{BufRead, BufReader, Write},
    process::{Command, Stdio},
    sync::mpsc,
    time::Duration,
};

use common::*;
use serde_json::{json, Value};

const BASE: &[(&str, &str)] = &[
    ("go.mod", "module example.test/review\n\ngo 1.22\n"),
    (
        "auth/auth.go",
        "package auth\n\nfunc Validate(user, tenant string) bool {\n\treturn user != \"\" && tenant != \"\"\n}\n",
    ),
    (
        "billing/billing.go",
        "package billing\n\nfunc Validate(user, tenant string) bool {\n\treturn user == tenant\n}\n",
    ),
    (
        "api/login.go",
        "package api\n\nimport \"example.test/review/auth\"\n\nfunc Login(user, tenant string) bool {\n\treturn auth.Validate(user, tenant)\n}\n",
    ),
];
const A: &[(&str, &str)] = &[
    (
        "auth/auth.go",
        "package auth\n\nfunc Validate(user string) bool {\n\treturn user != \"\"\n}\n",
    ),
    (
        "api/login.go",
        "package api\n\nimport \"example.test/review/auth\"\n\nfunc Login(user, tenant string) bool {\n\treturn auth.Validate(user)\n}\n",
    ),
];
const B: &[(&str, &str)] = &[
    (
        "api/signup.go",
        "package api\n\nimport \"example.test/review/auth\"\n\nfunc Signup(user, tenant string) bool {\n\treturn auth.Validate(user, tenant)\n}\n",
    ),
    (
        "api/charge.go",
        "package api\n\nimport \"example.test/review/billing\"\n\nfunc Charge(user, tenant string) bool {\n\treturn billing.Validate(user, tenant)\n}\n",
    ),
];

fn commit(f: &Fixture, files: &[(&str, &str)], msg: &str) -> String {
    for (rel, contents) in files {
        let path = f.repo.path().join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }
    f.git(&["add", "-A"]);
    f.git(&[
        "-c",
        "user.name=T",
        "-c",
        "user.email=t@t",
        "commit",
        "-m",
        msg,
    ]);
    f.git(&["rev-parse", "HEAD"])
}

struct Revs {
    base: String,
    head_a: String,
    head_b: String,
}

fn scenario(f: &Fixture) -> Revs {
    f.git(&["config", "core.hooksPath", "/dev/null"]);
    let base = commit(f, BASE, "base");
    f.git(&["switch", "-c", "agent-a"]);
    let head_a = commit(f, A, "A drops a parameter");
    f.git(&["switch", "-c", "agent-b", &base]);
    let head_b = commit(f, B, "B adds callers");
    f.git(&["switch", "main"]);
    Revs {
        base,
        head_a,
        head_b,
    }
}

fn review(
    f: &Fixture,
    base: &str,
    head_a: &str,
    head_b: &str,
    format: &str,
) -> std::process::Output {
    f.run(&[
        "review",
        "cross-branch",
        "--base",
        base,
        "--head-a",
        head_a,
        "--head-b",
        head_b,
        "--format",
        format,
    ])
}

fn review_v1(f: &Fixture, r: &Revs) -> std::process::Output {
    f.run(&[
        "review",
        "cross-branch",
        "--base",
        &r.base,
        "--head-a",
        &r.head_a,
        "--head-b",
        &r.head_b,
        "--schema",
        "gcx.evidence.v1",
        "--format",
        "json",
    ])
}

fn stdout_json(o: &std::process::Output) -> Value {
    serde_json::from_slice(&o.stdout).unwrap_or_else(|e| panic!("{e}: {}", message(o)))
}

fn index_commit(f: &Fixture, sha: &str) {
    let o = f.run(&["index", "--commit", sha]);
    assert!(o.status.success(), "{}", message(&o));
}

#[test]
fn cli_reports_not_ready_rejects_ambiguity_and_matches_mcp() {
    let f = Fixture::new();
    let r = scenario(&f);

    let o = review(&f, &r.base, "agent-a", "agent-b", "json");
    assert_eq!(o.status.code(), Some(3), "{}", message(&o));
    let missing = stdout_json(&o);
    assert_eq!(missing["state"], "not_ready", "{missing}");
    assert_eq!(missing["missing"].as_array().unwrap().len(), 3, "{missing}");
    assert_eq!(missing["stability"], "experimental", "{missing}");
    let o = review_v1(&f, &r);
    assert_eq!(o.status.code(), Some(3), "{}", message(&o));
    let missing = stdout_json(&o);
    assert_eq!(missing["state"], "not_ready", "{missing}");
    assert_eq!(missing["stability"], "experimental", "{missing}");
    let o = review(&f, &r.base, "agent-a", "agent-b", "text");
    assert_eq!(o.status.code(), Some(3), "{}", message(&o));
    let text = String::from_utf8_lossy(&o.stdout);
    for needle in ["experimental", "Stop active GitCortex sessions"] {
        assert!(text.contains(needle), "{needle}: {text}");
    }

    index_commit(&f, &r.base);
    index_commit(&f, "agent-a");
    let o = review(&f, &r.base, &r.head_a, &r.head_b, "json");
    assert_eq!(o.status.code(), Some(3), "{}", message(&o));
    let missing = stdout_json(&o);
    assert_eq!(missing["missing"], json!([r.head_b]), "{missing}");
    assert!(missing.get("interactions").is_none(), "{missing}");

    index_commit(&f, &r.head_b);
    let short = &r.base[..7];
    f.git(&["branch", short, &r.head_a]);
    let o = review(&f, short, &r.head_a, &r.head_b, "json");
    assert_eq!(o.status.code(), Some(2), "{}", message(&o));
    assert!(message(&o).contains("ambiguous"), "{}", message(&o));
    assert!(o.stdout.is_empty(), "{}", message(&o));

    let unsupported = "HEAD:auth/auth.go";
    for o in [
        review(&f, unsupported, &r.head_a, &r.head_b, "json"),
        f.run(&["index", "--commit", unsupported]),
    ] {
        assert_eq!(o.status.code(), Some(2), "{}", message(&o));
        assert!(
            message(&o).contains("unsupported git revision"),
            "{}",
            message(&o)
        );
        assert!(o.stdout.is_empty(), "{}", message(&o));
    }

    let o = review(&f, &r.base, "agent-a", "agent-b", "json");
    assert!(o.status.success(), "{}", message(&o));
    let cli = stdout_json(&o);
    assert_eq!(cli["state"], "ready", "{cli}");
    assert_eq!(cli["stability"], "experimental", "{cli}");
    assert_eq!(cli["head_b"], json!(r.head_b), "{cli}");
    let interactions = cli["interactions"].as_array().unwrap();
    assert_eq!(interactions.len(), 1, "{cli}");
    assert_eq!(interactions[0]["label"], "identified", "{cli}");
    assert_eq!(interactions[0]["caller"]["name"], "Signup", "{cli}");
    assert!(interactions.iter().all(|i| i["caller"]["name"] != "Charge"));

    let o = review(&f, &r.base, "agent-a", "agent-b", "text");
    assert!(o.status.success(), "{}", message(&o));
    let text = String::from_utf8_lossy(&o.stdout);
    for needle in [
        "identified",
        "Signup",
        "auth/auth.go",
        "not a safety verdict",
        "Cross-branch review (experimental)",
        "not an index-completeness measure",
    ] {
        assert!(text.contains(needle), "{needle}: {text}");
    }

    let o = review_v1(&f, &r);
    assert!(o.status.success(), "{}", message(&o));
    let cli_v1 = stdout_json(&o);
    assert_eq!(cli_v1["state"], "ready", "{cli_v1}");
    assert_eq!(cli_v1["stability"], "experimental", "{cli_v1}");

    let mcp = mcp_calls(
        &f,
        &[
            json!({"base": r.base, "head_a": "agent-a", "head_b": "agent-b"}),
            json!({
                "base": r.base, "head_a": r.head_a, "head_b": r.head_b,
                "schema": "gcx.evidence.v1",
            }),
        ],
    );
    assert_eq!(mcp, [cli, cli_v1], "MCP and CLI evidence differ");
}

#[test]
fn help_labels_the_review_experimental() {
    let f = Fixture::new();
    for args in [
        &["--help"][..],
        &["review", "--help"],
        &["review", "cross-branch", "--help"],
    ] {
        let o = f.run(args);
        assert!(o.status.success(), "{}", message(&o));
        let text = message(&o);
        assert!(text.contains("Experimental"), "{args:?}: {text}");
    }
}

/// `tools/list` must list the tool and `tools/call` must answer from it.
fn mcp_calls(f: &Fixture, calls: &[Value]) -> Vec<Value> {
    let cache = tempfile::tempdir().unwrap();
    let mut child = Command::new(GCX)
        .args(["serve", "--full"])
        .current_dir(f.repo.path())
        .env("GCX_STORE_PATH", f.data.path())
        .env("GCX_CACHE_PATH", cache.path())
        .env("GCX_DISABLE_SEMANTIC", "1")
        .env("HOME", f.home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let mut send = |value: Value| {
        writeln!(stdin, "{value}").unwrap();
        stdin.flush().unwrap();
    };
    let receive = |id: u64| loop {
        let line = rx.recv_timeout(Duration::from_secs(30)).expect("MCP reply");
        let value: Value = serde_json::from_str(&line).unwrap();
        if value["id"] == id {
            return value;
        }
    };
    send(
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": {"name": "review-test", "version": "1"}
        }}),
    );
    receive(1);
    send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
    send(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}}));
    let tools = receive(2);
    assert!(
        tools["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["name"] == "review_cross_branch"),
        "{tools}"
    );
    let mut replies = Vec::new();
    for (id, arguments) in (3..).zip(calls) {
        send(
            json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {
                "name": "review_cross_branch", "arguments": arguments
            }}),
        );
        let reply = receive(id);
        assert_ne!(reply["result"]["isError"], true, "{reply}");
        replies.push(reply["result"]["structuredContent"].clone());
    }
    drop(stdin);
    let _ = child.wait();
    replies
}
