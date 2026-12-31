//! The visitors recurse once per syntax level, so the nesting in an indexed
//! file decides how much stack they need.
use std::path::Path;

use gitcortex_core::error::{GitCortexError, Result};
use tree_sitter::{Node as TsNode, TreeCursor};

/// Deepest syntax tree visited on the caller's stack. A Rayon worker has 2 MiB
/// and a level takes up to 8 KiB in a debug build.
const MAX_DEPTH_IN_PLACE: usize = 100;
/// Deepest syntax tree that is visited at all.
const MAX_DEPTH: usize = 2_000;
/// Address space only: memory is used for the levels that a file really has.
const DEEP_STACK_BYTES: usize = 64 * 1024 * 1024;
/// Every scope copies the names and imports of the scopes around it, so nested
/// scopes cost the square of their depth.
const MAX_SCOPES: usize = 100;
/// Bytes of all qualified names in one file. A long scope name is repeated in
/// each of its members.
const MAX_NAME_BYTES: usize = 64 * 1024 * 1024;

#[derive(Default)]
struct Level {
    is_impl: bool,
    is_enum_body: bool,
    name_bytes: usize,
    /// Bytes that this node adds to the scope of its descendants.
    scope_bytes: Option<usize>,
}

/// Levels below `root`, or why visiting them would cost too much.
fn depth(root: TsNode<'_>) -> std::result::Result<usize, String> {
    let mut cursor = root.walk();
    let mut levels = vec![Level::default()];
    let (mut deepest, mut scopes, mut scope_bytes, mut name_bytes) = (0, 0, 0usize, 0usize);
    loop {
        if cursor.goto_first_child() {
            levels.push(Level::default());
        } else {
            loop {
                if let Some(bytes) = levels.pop().and_then(|level| level.scope_bytes) {
                    scopes -= 1;
                    scope_bytes -= bytes;
                }
                if levels.is_empty() {
                    return Ok(deepest);
                }
                if cursor.goto_next_sibling() {
                    levels.push(Level::default());
                    break;
                }
                cursor.goto_parent();
            }
        }
        let depth = levels.len() - 1;
        deepest = deepest.max(depth);
        if deepest > MAX_DEPTH {
            return Err(format!(
                "its code is nested more than {MAX_DEPTH} levels deep"
            ));
        }
        let [.., parent, level] = levels.as_mut_slice() else {
            continue;
        };
        let kind = cursor.node().kind();
        level.is_impl = kind == "impl_item";
        level.is_enum_body = kind == "enum_body";
        match cursor.field_name() {
            // A TypeScript enum member without a value has no `name` field.
            None if parent.is_enum_body && kind == "property_identifier" => {}
            Some("name") => parent.name_bytes = cursor.node().byte_range().len(),
            // The members of a Rust `impl` are named after its type.
            Some("type") if parent.is_impl => {
                parent.name_bytes = cursor.node().byte_range().len();
            }
            Some("body" | "value") if parent.name_bytes > 0 => {
                level.scope_bytes = Some(parent.name_bytes);
                scopes += 1;
                scope_bytes += parent.name_bytes;
                if scopes > MAX_SCOPES {
                    return Err(format!(
                        "its code is nested more than {MAX_SCOPES} named scopes deep"
                    ));
                }
                continue;
            }
            _ => continue,
        }
        name_bytes += scope_bytes + cursor.node().byte_range().len();
        if name_bytes > MAX_NAME_BYTES {
            return Err("its nested names are too long".to_owned());
        }
    }
}

/// A cursor on `node`. Its steps up and back are cheap, while each
/// `Node::parent` starts a new walk at `root`.
pub(super) fn cursor_at<'tree>(root: TsNode<'tree>, node: TsNode<'_>) -> Option<TreeCursor<'tree>> {
    let mut cursor = root.walk();
    while cursor.node().id() != node.id() {
        cursor.goto_first_child_for_byte(node.start_byte())?;
    }
    Some(cursor)
}

/// Run `visit`, which recurses over `root`, on a stack that is large enough.
pub(crate) fn with_stack<R: Send>(
    path: &Path,
    root: TsNode<'_>,
    visit: impl FnOnce() -> R + Send,
) -> Result<R> {
    let depth = depth(root).map_err(|message| GitCortexError::Parse {
        file: path.to_owned(),
        message,
    })?;
    if depth <= MAX_DEPTH_IN_PLACE {
        return Ok(visit());
    }
    std::thread::scope(|scope| {
        let visitor = std::thread::Builder::new()
            .stack_size(DEEP_STACK_BYTES)
            .spawn_scoped(scope, visit)
            .map_err(GitCortexError::Io)?;
        visitor
            .join()
            .or_else(|panic| std::panic::resume_unwind(panic))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::parser_for_path;

    /// `prefix`, then `open` and `close` repeated around `core`, then `suffix`.
    struct Shape {
        file: &'static str,
        prefix: &'static str,
        open: &'static str,
        core: &'static str,
        close: &'static str,
        suffix: &'static str,
    }

    const fn shape(
        file: &'static str,
        [prefix, open, core, close, suffix]: [&'static str; 5],
    ) -> Shape {
        Shape {
            file,
            prefix,
            open,
            core,
            close,
            suffix,
        }
    }

    const SHAPES: &[Shape] = &[
        shape("a.rs", ["", "mod m {", "fn f() {}", "}", ""]),
        shape("a.rs", ["fn f() {", "{", "g();", "}", "}"]),
        shape("a.rs", ["fn f() {", "if x {", "g();", "}", "}"]),
        shape("a.rs", ["fn f() {", "fn f() {", "g();", "}", "}"]),
        shape("a.rs", ["fn f() {", "|| ", "g()", "", "; }"]),
        shape("a.rs", ["fn f() { x = ", "(", "1", ")", "; }"]),
        shape("a.rs", ["fn f() { x = ", "g(", "1", ")", "; }"]),
        shape("a.rs", ["fn f() { x", "", "", ".g()", "; }"]),
        shape("a.rs", ["fn f() { x = 1", "", "", " + 1", "; }"]),
        shape("a.rs", ["fn f(x: ", "Vec<", "T", ">", ") {}"]),
        shape("a.py", ["x = ", "(", "1", ")", "\n"]),
        shape("a.py", ["x = ", "g(", "1", ")", "\n"]),
        shape("a.py", ["x = ", "[", "1", "]", "\n"]),
        shape("a.py", ["x = ", "lambda: ", "g()", "", "\n"]),
        shape("a.py", ["x", "", "", ".g()", "\n"]),
        shape("a.py", ["def f():\n  x = 1", "", "", " + 1", "\n"]),
        shape("a.go", ["package p\nfunc f() {", "{", "g()", "}", "}"]),
        shape("a.go", ["package p\nfunc f() { x = ", "(", "1", ")", "}"]),
        shape("a.go", ["package p\nfunc f() { x = ", "g(", "1", ")", "}"]),
        shape("a.go", ["package p\nfunc f() { x", "", "", ".g()", "}"]),
        shape(
            "a.go",
            ["package p\nfunc f() {", "func() {", "g()", "}()", "}"],
        ),
        shape(
            "a.go",
            ["package p\ntype T ", "struct { x ", "int", "}", "\n"],
        ),
        shape("A.java", ["", "class C {", "void f() {}", "}", ""]),
        shape("A.java", ["class C { void f() {", "{", "g();", "}", "}}"]),
        shape("A.java", ["class C { int x = ", "(", "1", ")", ";}"]),
        shape("A.java", ["class C { int x = ", "g(", "1", ")", ";}"]),
        shape("A.java", ["class C { int x = y", "", "", ".g()", ";}"]),
        shape("A.java", ["class C { ", "List<", "T", ">", " x;}"]),
        shape("a.ts", ["", "namespace n {", "function f() {}", "}", ""]),
        shape("a.ts", ["", "{", "g();", "}", ""]),
        shape("a.ts", ["", "function f() {", "g();", "}", ""]),
        shape("a.ts", ["x = ", "(", "1", ")", ";"]),
        shape("a.ts", ["x = ", "g(", "1", ")", ";"]),
        shape("a.ts", ["x = ", "() => ", "g()", "", ";"]),
        shape("a.ts", ["x", "", "", ".g()", ";"]),
        shape("a.ts", ["let x: ", "Array<", "T", ">", ";"]),
        shape("a.tsx", ["x = ", "<a>", "t", "</a>", ";"]),
        shape("a.js", ["x = ", "{a: ", "1", "}", ";"]),
        shape("a.jsx", ["x = ", "<a>", "t", "</a>", ";"]),
    ];

    impl Shape {
        fn source(&self, levels: usize) -> String {
            [
                self.prefix,
                &self.open.repeat(levels),
                self.core,
                &self.close.repeat(levels),
                self.suffix,
            ]
            .concat()
        }

        fn parse(&self, levels: usize) -> Result<usize> {
            let path = Path::new(self.file);
            let parser = parser_for_path(path).expect("parser");
            parser
                .parse(path, &self.source(levels))
                .map(|parsed| parsed.nodes.len())
        }

        /// The most levels that are still visited.
        fn deepest(&self) -> usize {
            let (mut visited, mut refused) = (0, MAX_DEPTH + 1);
            while refused - visited > 1 {
                let middle = (visited + refused) / 2;
                if self.fits(middle) {
                    visited = middle;
                } else {
                    refused = middle;
                }
            }
            visited
        }

        fn fits(&self, levels: usize) -> bool {
            let language = match Path::new(self.file)
                .extension()
                .and_then(|extension| extension.to_str())
            {
                Some("rs") => tree_sitter_rust::LANGUAGE,
                Some("py") => tree_sitter_python::LANGUAGE,
                Some("go") => tree_sitter_go::LANGUAGE,
                Some("java") => tree_sitter_java::LANGUAGE,
                Some("ts") => tree_sitter_typescript::LANGUAGE_TYPESCRIPT,
                Some("tsx") => tree_sitter_typescript::LANGUAGE_TSX,
                _ => tree_sitter_javascript::LANGUAGE,
            };
            let mut parser = tree_sitter::Parser::new();
            parser.set_language(&language.into()).expect("language");
            let tree = parser.parse(self.source(levels), None).expect("tree");
            depth(tree.root_node()).is_ok()
        }
    }

    #[test]
    fn the_deepest_visited_tree_fits_and_a_deeper_one_is_an_error() {
        for shape in SHAPES {
            let name = format!("{} {:?}{:?}", shape.file, shape.open, shape.close);
            let deepest = shape.deepest();
            assert!(
                (MAX_SCOPES - 1..=MAX_DEPTH).contains(&deepest),
                "{name}: {deepest}"
            );
            assert!(shape.parse(deepest).is_ok(), "{name}");
            let error = shape.parse(deepest + 1).expect_err(&name).to_string();
            assert!(error.contains("nested"), "{name}: {error}");
        }
    }

    #[test]
    fn nesting_beyond_the_callers_stack_yields_the_same_kind_of_graph() {
        let modules = &SHAPES[0];
        let nodes = |levels| modules.parse(levels).expect("parse");
        assert_eq!(nodes(10) - nodes(9), 1);
        let deepest = modules.deepest();
        assert_eq!(nodes(deepest) - nodes(10), deepest - 10);
    }

    /// Each case would take gigabytes if only the depth were limited.
    #[test]
    fn a_file_with_too_long_names_is_an_error() {
        let long = "n".repeat(250_000);
        let wide = format!("mod {long} {{ {} }}", "fn f() {}".repeat(20_000));
        let implemented = format!("impl {long} {{ {} }}", "fn f() {}".repeat(20_000));
        let name = "n".repeat(90);
        let deep = format!(
            "{}{}",
            format!("mod {name} {{").repeat(4_900),
            "}".repeat(4_900)
        );
        let members = format!("enum {long} {{ {} }}", "x,".repeat(100_000));
        let rust = [wide, implemented, deep].map(|source| ("a.rs", source));
        for (file, source) in rust.into_iter().chain([("a.ts", members)]) {
            assert!(source.len() < crate::indexer::MAX_PARSE_BYTES);
            let path = Path::new(file);
            let parser = parser_for_path(path).expect("parser");
            assert!(parser.parse(path, &source).is_err());
        }
    }

    /// Looking up the parent from the root for every level took minutes here.
    #[test]
    fn a_hostile_file_stays_cheap() {
        let functions = "function f(){}\n".repeat(2_000);
        let nested = format!(
            "function a() {{{}{functions}{}}}",
            "{".repeat(1_900),
            "}".repeat(1_900)
        );
        let flat = "function f(){}\n".repeat(20_000);
        let routes = format!("x{}", ".get('/p', y)".repeat(600));
        let attributes = "#[a]fn f(){}\n".repeat(20_000);
        let comments = format!("use a;\n{}struct S;\n", "///\n".repeat(120_000));
        let documented = "/// Doc\nfn f(){}\n".repeat(20_000);
        let scripts = [(&nested, 2_002), (&flat, 20_001), (&routes, 1)];
        for (file, sources) in [
            ("a.ts", &scripts[..]),
            ("a.js", &scripts[..]),
            (
                "a.rs",
                &[(&attributes, 20_001), (&documented, 20_001), (&comments, 2)],
            ),
        ] {
            for &(source, nodes) in sources {
                let path = Path::new(file);
                let parser = parser_for_path(path).expect("parser");
                let started = std::time::Instant::now();
                let parsed = parser.parse(path, source).expect("parse");
                assert!(parsed.nodes.len() >= nodes, "{}", parsed.nodes.len());
                assert!(started.elapsed() < std::time::Duration::from_secs(60));
            }
        }
    }

    /// Four times the input may not take much more than four times as long;
    /// quadratic work takes sixteen times.
    #[test]
    fn a_hostile_impl_grows_with_its_size() {
        let calls = |n: usize| "self.m();".repeat(n);
        let methods = |n: usize| -> String {
            (0..n)
                .map(|i| format!("#[a]fn m{i}(&self){{}}\n"))
                .collect()
        };
        let user = "fn m(&self){} fn r(&self){self.m();}";
        type Case<'a> = (&'a str, &'a str, Box<dyn Fn(usize) -> String>);
        let cases: [Case<'_>; 6] = [
            (
                "header with many calls",
                "a.rs",
                Box::new(move |n| {
                    format!(
                        "struct A<T>(T);impl<T> A<T> where T:{}C{{fn m(&self){{}} fn r(&self){{{}}}}}",
                        "B+".repeat(12 * n),
                        calls(3 * n)
                    )
                }),
            ),
            (
                "comments before an impl",
                "a.rs",
                Box::new(move |n| format!("struct A;\n{}impl A{{{user}}}", "//\n".repeat(5 * n))),
            ),
            (
                "comments before a method",
                "a.rs",
                Box::new(move |n| format!("struct A;impl A{{\n{}{user}}}", "//\n".repeat(5 * n))),
            ),
            (
                "attributes before a method",
                "a.rs",
                Box::new(move |n| format!("struct A;impl A{{\n{}{user}}}", "#[a]\n".repeat(5 * n))),
            ),
            (
                "attributed methods",
                "a.rs",
                Box::new(move |n| format!("struct A;impl A{{\n{}}}", methods(2 * n))),
            ),
            (
                "methods of one class",
                "A.java",
                Box::new(|n| format!("class A{{{}}}", "void m(){}\n".repeat(4 * n))),
            ),
        ];
        let fastest = |file: &str, source: &str| {
            let path = Path::new(file);
            let parser = parser_for_path(path).expect("parser");
            (0..3)
                .map(|_| {
                    let started = std::time::Instant::now();
                    parser.parse(path, source).expect("parse");
                    started.elapsed()
                })
                .min()
                .expect("three runs")
        };
        for (name, file, source) in cases {
            let small = fastest(file, &source(1_000)).max(std::time::Duration::from_millis(50));
            let large = fastest(file, &source(4_000));
            assert!(large < small * 10, "{name}: {small:?} then {large:?}");
        }
    }
}
