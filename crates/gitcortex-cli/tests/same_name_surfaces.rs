//! `gcx wiki` and the viz symbol endpoints keep same-name symbols apart.
mod common;
use common::*;

use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    process::{Child, ChildStderr, Command, Stdio},
    time::Duration,
};

use serde_json::Value;

struct Server {
    child: Child,
    _stderr: BufReader<ChildStderr>,
    port: u16,
}

impl Server {
    fn start(f: &Fixture) -> Self {
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let mut child = Command::new(GCX)
            .args(["viz", "--port", &port.to_string()])
            .current_dir(f.repo.path())
            .env("GCX_STORE_PATH", f.data.path())
            .env("HOME", f.home.path())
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
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn indexed() -> Fixture {
    let f = Fixture::new();
    for side in ["alpha", "beta"] {
        std::fs::write(
            f.repo.path().join(format!("{side}.py")),
            format!(
                "def dispatch():\n    return {side}_end()\n\ndef {side}_end():\n    return 1\n\ndef {side}_start():\n    return dispatch()\n"
            ),
        )
        .unwrap();
    }
    f.git(&["add", "."]);
    f.git(&[
        "-c",
        "user.name=Test",
        "-c",
        "user.email=t@t",
        "commit",
        "-m",
        "same names",
    ]);
    f.init();
    f
}

fn names(value: &Value) -> Vec<&str> {
    value
        .as_array()
        .unwrap_or_else(|| panic!("not a list: {value}"))
        .iter()
        .map(|n| n["name"].as_str().unwrap())
        .collect()
}

fn candidate_id<'a>(body: &'a Value, file: &str) -> &'a str {
    assert_eq!(body["status"], "ambiguous", "{body}");
    let candidates = body["candidates"].as_array().unwrap();
    assert_eq!(candidates.len(), 2, "{body}");
    let found = candidates.iter().find(|c| c["file"] == file).unwrap();
    found["id"].as_str().unwrap()
}

#[test]
fn viz_never_merges_same_name_symbols() {
    let f = indexed();
    let server = Server::start(&f);

    let context = server.get("/api/symbol-context/dispatch");
    assert!(context.get("definition").is_none(), "{context}");
    let id = candidate_id(&context, "beta.py").to_owned();
    let context = server.get(&format!("/api/symbol-context/{id}"));
    assert_eq!(context["status"], "ok", "{context}");
    assert_eq!(context["definition"]["file"], "beta.py");
    assert_eq!(names(&context["callers"]), ["beta_start"]);
    assert_eq!(names(&context["callees"]), ["beta_end"]);

    let callers = server.get("/api/callers/dispatch");
    assert!(callers.get("hops").is_none(), "{callers}");
    let id = candidate_id(&callers, "alpha.py").to_owned();
    let callers = server.get(&format!("/api/callers/{id}?depth=1"));
    assert_eq!(callers["status"], "ok", "{callers}");
    assert_eq!(names(&callers["hops"][0]["nodes"]), ["alpha_start"]);

    let missing = server.get("/api/callers/no_such_symbol");
    assert_eq!(missing["status"], "not_found", "{missing}");
}

#[test]
fn cli_wiki_lists_candidates_then_accepts_a_node_id() {
    let f = indexed();
    let out = f.run(&["query", "wiki", "dispatch"]);
    let text = message(&out);
    assert!(out.status.success(), "{text}");
    for needle in ["alpha.py", "beta.py", "node id"] {
        assert!(text.contains(needle), "missing {needle:?}:\n{text}");
    }
    let id = text
        .lines()
        .find(|line| line.contains("alpha.py"))
        .and_then(|line| line.rsplit('`').nth(1))
        .unwrap_or_else(|| panic!("no node id:\n{text}"));
    let page = message(&f.run(&["query", "wiki", id]));
    assert!(page.contains("`alpha_start`"), "{page}");
    assert!(!page.contains("beta"), "{page}");
}

#[test]
fn viz_page_rules_apply_to_symbol_context_only() {
    let f = indexed();
    std::fs::write(
        f.repo.path().join("Gson.java"),
        "public class Gson {\n    public Gson() {}\n}\n",
    )
    .unwrap();
    std::fs::write(f.repo.path().join("guide.md"), "## Install\n\ntext\n").unwrap();
    f.git(&["add", "."]);
    f.git(&[
        "-c",
        "user.name=Test",
        "-c",
        "user.email=t@t",
        "commit",
        "-m",
        "pages",
    ]);
    f.init();
    let server = Server::start(&f);

    for (name, kind) in [("Gson", "struct"), ("Install", "section")] {
        let body = server.get(&format!("/api/symbol-context/{name}"));
        assert_eq!(body["status"], "ok", "{body}");
        assert_eq!(body["definition"]["kind"], kind, "{body}");
    }
    assert_eq!(server.get("/api/callers/Gson")["status"], "ambiguous");
    assert_eq!(server.get("/api/callers/Install")["status"], "not_found");
}

#[test]
fn inferred_callers_are_opt_in_on_wiki_and_viz() {
    let f = Fixture::new();
    std::fs::write(
        f.repo.path().join("app.py"),
        "class A:\n    def smear(self): return 1\n\nclass B:\n    def smear(self): return 2\n\ndef guess(obj):\n    return obj.smear()\n",
    )
    .unwrap();
    f.git(&["add", "."]);
    f.git(&[
        "-c",
        "user.name=Test",
        "-c",
        "user.email=t@t",
        "commit",
        "-m",
        "inferred",
    ]);
    f.init();

    let page = message(&f.run(&["query", "wiki", "guess"]));
    assert!(!page.contains("smear`"), "{page}");
    assert!(page.contains("possible match(es) by name only"), "{page}");
    let page = message(&f.run(&["query", "wiki", "guess", "--include-inferred"]));
    assert!(page.contains("smear`"), "{page}");

    let server = Server::start(&f);
    let ambiguous = server.get("/api/callers/smear");
    let id = ambiguous["candidates"][0]["id"].as_str().unwrap();
    for route in ["callers", "callers-by-id"] {
        let body = server.get(&format!("/api/{route}/{id}"));
        assert!(names(&body["hops"][0]["nodes"]).is_empty(), "{body}");
        assert_eq!(body["inferred_omitted"], 1, "{body}");
        let body = server.get(&format!("/api/{route}/{id}?include_inferred=true"));
        assert_eq!(names(&body["hops"][0]["nodes"]), ["guess"], "{body}");
        assert_eq!(body["hops"][0]["nodes"][0]["confidence"], "inferred");
        assert_eq!(body["inferred_omitted"], 0, "{body}");
    }
    let context = server.get(&format!("/api/symbol-context/{id}"));
    assert!(names(&context["callers"]).is_empty(), "{context}");
    let context = server.get(&format!("/api/symbol-context/{id}?include_inferred=true"));
    assert_eq!(names(&context["callers"]), ["guess"], "{context}");
}
