mod common;
use common::*;

use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    process::{Child, ChildStderr, Command, Output, Stdio},
    time::{Duration, Instant},
};

use serde_json::Value;

fn commit_without_hooks(f: &Fixture) {
    f.git(&["add", "sample.rs"]);
    f.git(&[
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "user.name=Test",
        "-c",
        "user.email=t@t",
        "commit",
        "-m",
        "advance head without reindex",
    ]);
}

fn edit_source(f: &Fixture) {
    std::fs::write(f.repo.path().join("sample.rs"), "pub fn newer() {}\n").unwrap();
}

fn make_stale(f: &Fixture) {
    edit_source(f);
    commit_without_hooks(f);
}

/// Leaves the marker a failed apply leaves: clean checkout, indexed SHA at HEAD.
fn make_dirty(f: &Fixture) {
    let sha = std::fs::read_dir(f.data.path())
        .unwrap()
        .map(|entry| entry.unwrap().path().join("main.sha"))
        .find(|path| path.is_file())
        .expect("indexed sha sidecar");
    std::fs::write(sha.with_extension("dirty"), b"").unwrap();
}

/// Indexes the current uncommitted edits the way an editor session does.
fn index_edits_with_serve(f: &Fixture) {
    let mut serve = Command::new(GCX)
        .arg("serve")
        .current_dir(f.repo.path())
        .env("GCX_STORE_PATH", f.data.path())
        .env("GCX_CACHE_PATH", f.home.path())
        .env("HOME", f.home.path())
        .env("GCX_DISABLE_SEMANTIC", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let initialize = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}"#;
    writeln!(serve.stdin.as_mut().unwrap(), "{initialize}").unwrap();
    let checkpoint = || {
        std::fs::read_dir(f.data.path())
            .unwrap()
            .any(|entry| entry.unwrap().path().join("main.overlay").is_file())
    };
    wait_for("overlay checkpoint", checkpoint);
    drop(serve.stdin.take());
    serve.wait().unwrap();
    wait_for("released graph lock", || {
        !message(&f.run(&["status"])).contains("busy")
    });
}

fn wait_for(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

struct Server {
    child: Child,
    _stderr: BufReader<ChildStderr>,
    port: u16,
    startup: String,
}

impl Server {
    fn start(f: &Fixture, extra: &[&str]) -> Self {
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let mut child = Command::new(GCX)
            .args(["viz", "--port", &port.to_string()])
            .args(extra)
            .current_dir(f.repo.path())
            .env("GCX_STORE_PATH", f.data.path())
            .env("HOME", f.home.path())
            .env("NO_COLOR", "1")
            .env("GCX_NO_BROWSER", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stderr = BufReader::new(child.stderr.take().unwrap());
        let mut startup = String::new();
        while !startup.contains("GitCortex Viz") {
            if stderr.read_line(&mut startup).unwrap() == 0 {
                let _ = child.wait();
                panic!("viz exited before serving:\n{startup}");
            }
        }
        Self {
            child,
            _stderr: stderr,
            port,
            startup,
        }
    }

    fn get(&self, path: &str) -> Value {
        let mut stream = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(30)))
            .unwrap();
        write!(
            stream,
            "GET {path} HTTP/1.0\r\nHost: 127.0.0.1:{}\r\n\r\n",
            self.port
        )
        .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        let (_, body) = response.split_once("\r\n\r\n").expect("http response");
        serde_json::from_str(body).unwrap_or_else(|e| panic!("{e}:\n{response}"))
    }

    fn assert_state(&self, expected: &str) {
        for path in ["/api/graph/manifest", "/data"] {
            let body = self.get(path);
            assert_eq!(body["readiness"]["state"], expected, "{path}: {body}");
            assert!(body["readiness"]["next_action"].is_string(), "{path}");
        }
    }

    fn edits_only(&self) -> Value {
        self.get("/api/graph/manifest")["readiness"]["only_uncommitted_edits"].clone()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The port is occupied, so a server that skips the check fails to bind instead of hanging.
fn run_web_on_busy_port(f: &Fixture) -> Output {
    let busy = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = busy.local_addr().unwrap().port().to_string();
    f.run(&["viz", "--port", &port])
}

fn assert_refused(out: &Output, state: &str, fix: &str) {
    let m = message(out);
    assert_eq!(out.status.code(), Some(3), "{m}");
    assert!(out.stdout.is_empty(), "refusal must not emit a graph:\n{m}");
    for needle in [state, fix, "--allow-stale"] {
        assert!(m.contains(needle), "missing {needle:?}:\n{m}");
    }
}

#[test]
fn current_graph_is_served_as_ready_with_or_without_flag() {
    let f = Fixture::new();
    f.init();
    for extra in [&[][..], &["--allow-stale"][..]] {
        let server = Server::start(&f, extra);
        assert!(!server.startup.contains("warning"), "{}", server.startup);
        server.assert_state("ready");
    }
    let dot = f.run(&["viz", "--format", "dot"]);
    assert!(dot.status.success(), "{}", message(&dot));
    assert!(dot.stderr.is_empty(), "{}", message(&dot));
}

#[test]
fn stale_graph_is_refused_unless_allowed() {
    let f = Fixture::new();
    f.init();
    let current = f.run(&["viz", "--format", "dot"]);
    make_stale(&f);

    assert_refused(&run_web_on_busy_port(&f), "stale", "gcx hook");
    assert_refused(&f.run(&["viz", "--format", "dot"]), "stale", "gcx hook");

    let allowed = f.run(&["viz", "--format", "dot", "--allow-stale"]);
    assert!(allowed.status.success(), "{}", message(&allowed));
    assert_eq!(allowed.stdout, current.stdout);
    assert!(String::from_utf8_lossy(&allowed.stderr).contains("stale"));

    let server = Server::start(&f, &["--allow-stale"]);
    assert!(server.startup.contains("stale"), "{}", server.startup);
    server.assert_state("stale");
}

#[test]
fn dirty_graph_is_refused_unless_allowed_and_init_repairs_it() {
    let f = Fixture::new();
    f.init();
    make_dirty(&f);

    assert_refused(&run_web_on_busy_port(&f), "unverified", "gcx init");
    {
        let server = Server::start(&f, &["--allow-stale"]);
        assert!(server.startup.contains("unverified"), "{}", server.startup);
        server.assert_state("unverified");
    }

    f.init();
    Server::start(&f, &[]).assert_state("ready");
}

#[test]
fn running_server_reports_graph_that_stops_being_current() {
    let f = Fixture::new();
    f.init();
    let server = Server::start(&f, &[]);
    server.assert_state("ready");
    edit_source(&f);
    server.assert_state("unverified");
    assert_eq!(server.edits_only(), true);
    commit_without_hooks(&f);
    server.assert_state("stale");
    assert_eq!(server.edits_only(), false);
}

#[test]
fn uncommitted_edits_alone_open_the_viewer_with_a_warning() {
    let f = Fixture::new();
    f.init();
    edit_source(&f);

    let server = Server::start(&f, &[]);
    for needle in ["warning", "Uncommitted edits are not included"] {
        assert!(server.startup.contains(needle), "{}", server.startup);
    }
    server.assert_state("unverified");
    assert_eq!(server.edits_only(), true);
}

#[test]
fn static_formats_refuse_uncommitted_edits() {
    let f = Fixture::new();
    f.init();
    edit_source(&f);
    for format in ["html", "dot", "svg", "graphml", "cypher"] {
        let refused = f.run(&["viz", "--format", format]);
        assert_refused(&refused, "unverified", "Commit or revert");
    }
    let allowed = f.run(&["viz", "--format", "dot", "--allow-stale"]);
    assert!(allowed.status.success(), "{}", message(&allowed));
}

#[test]
fn viewer_refuses_uncommitted_edits_combined_with_another_problem() {
    let dirty = Fixture::new();
    dirty.init();
    make_dirty(&dirty);
    edit_source(&dirty);
    assert_refused(&run_web_on_busy_port(&dirty), "unverified", "gcx init");
    {
        let server = Server::start(&dirty, &["--allow-stale"]);
        server.assert_state("unverified");
        assert_eq!(server.edits_only(), false);
    }

    let behind = Fixture::new();
    behind.init();
    make_stale(&behind);
    std::fs::write(behind.repo.path().join("sample.rs"), "pub fn third() {}\n").unwrap();
    assert_refused(&run_web_on_busy_port(&behind), "stale", "gcx hook");

    let missing = Fixture::new();
    edit_source(&missing);
    assert_refused(&run_web_on_busy_port(&missing), "missing", "gcx init");
}

#[test]
fn tag_named_like_the_branch_does_not_hide_a_stale_graph() {
    let f = Fixture::new();
    f.init();
    f.git(&["tag", "main"]);
    let server = Server::start(&f, &["--branch", "main"]);
    server.assert_state("ready");
    edit_source(&f);
    server.assert_state("unverified");
    commit_without_hooks(&f);
    server.assert_state("stale");
}

#[test]
fn reindexing_the_same_commit_changes_the_graph_epoch() {
    let f = Fixture::new();
    f.init();
    let before = Server::start(&f, &[]).get("/api/graph/manifest");
    make_dirty(&f);
    f.init();
    let server = Server::start(&f, &[]);
    let after = server.get("/api/graph/manifest");
    assert_eq!(after["snapshot"], before["snapshot"]);
    assert!(after["epoch"].is_u64(), "{after}");
    assert_ne!(after["epoch"], before["epoch"]);
    for path in ["/api/graph/nodes", "/api/graph/edges"] {
        assert_eq!(server.get(path)["epoch"], after["epoch"], "{path}");
    }
}

#[test]
fn indexed_uncommitted_edits_open_the_viewer_with_a_warning() {
    let f = Fixture::new();
    f.init();
    edit_source(&f);
    index_edits_with_serve(&f);

    for format in ["html", "dot", "svg", "graphml", "cypher"] {
        let refused = f.run(&["viz", "--format", format]);
        assert_refused(&refused, "unverified", "gcx init");
    }
    let server = Server::start(&f, &[]);
    for needle in ["warning", "includes uncommitted edits"] {
        assert!(server.startup.contains(needle), "{}", server.startup);
    }
    server.assert_state("unverified");
    let readiness = server.get("/api/graph/manifest")["readiness"].clone();
    assert_eq!(readiness["includes_uncommitted_edits"], true);
    assert_eq!(readiness["only_uncommitted_edits"], false);

    std::fs::write(f.repo.path().join("sample.rs"), "pub fn third() {}\n").unwrap();
    let readiness = server.get("/api/graph/manifest")["readiness"].clone();
    assert_eq!(readiness["includes_uncommitted_edits"], false);
}
