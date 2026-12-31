//! Maps Go import paths to repository directories through committed `go.mod`
//! files, so a call is tied to a local package only when its import proves it.
use std::path::Path;

use git2::{Delta, DiffOptions, Repository, Tree};
use gitcortex_core::{
    error::{GitCortexError, Result},
    graph::UnindexedFile,
};

use crate::tree_source::read_blob;

const GO_MOD: &str = "go.mod";
const GO_WORK: &str = "go.work";

fn git(error: git2::Error) -> GitCortexError {
    GitCortexError::Git(error.message().to_owned())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct GoModule {
    /// Repository-relative directory, empty for the root.
    dir: String,
    path: String,
    /// `replace <path> => <target>`, as `(path, repository-relative dir)`; no
    /// directory when the target is another module or outside the repository.
    replaces: Vec<(String, Option<String>)>,
}

/// Every module declared in one commit. Vendored copies are packages of the
/// vendoring module, not modules of their own.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct GoModules {
    modules: Vec<GoModule>,
    /// `(go.work directory, path)` of every `go.work` replacement.
    workspace_replaces: Vec<(String, String)>,
    /// Module files left out because Git does not have their content. Calls
    /// into those modules match by name only.
    pub(crate) unreadable: Vec<UnindexedFile>,
}

impl GoModules {
    pub(crate) fn from_tree(repo: &Repository, tree: &Tree<'_>) -> Result<Self> {
        let mut files = Vec::new();
        let mut unreadable = Vec::new();
        for (path, id) in go_mod_changes(repo, None, tree)? {
            match read_blob(repo, id) {
                Ok(bytes) => files.push((path, String::from_utf8_lossy(&bytes).into_owned())),
                Err(reason) => unreadable.push(UnindexedFile {
                    path: path.into(),
                    reason,
                    retry: true,
                }),
            }
        }
        Ok(Self {
            unreadable,
            ..Self::parse(&files)
        })
    }

    /// Modules of HEAD, matching the commit an index is certified against. An
    /// uncommitted `go.mod` takes effect when it is committed.
    pub(crate) fn from_head(root: &Path) -> Result<Self> {
        read_head(root, Self::from_tree)
    }

    /// Whether any import may map differently in `to`: unchanged Go files then
    /// need their calls resolved again.
    pub(crate) fn differ(repo: &Repository, from: &Tree<'_>, to: &Tree<'_>) -> Result<bool> {
        if go_mod_changes(repo, Some(from), to)?.is_empty() {
            return Ok(false);
        }
        Ok(Self::from_tree(repo, from)? != Self::from_tree(repo, to)?)
    }

    fn parse(files: &[(String, String)]) -> Self {
        let mut found = Self::default();
        for (file, text) in files {
            let dir = parent(file);
            let (module, replaces) = directives(text);
            if file.ends_with(GO_WORK) {
                let paths = replaces.into_iter().map(|(path, _)| (dir.to_owned(), path));
                found.workspace_replaces.extend(paths);
            } else if let Some(path) = module {
                found.modules.push(GoModule {
                    dir: dir.to_owned(),
                    path,
                    replaces: replaces
                        .into_iter()
                        .map(|(path, target)| (path, local_dir(dir, &target)))
                        .collect(),
                });
            }
        }
        found
    }

    /// Repository directory of the package `import` names in `caller_file`.
    /// Packages outside every local module map to the vendor directory, where
    /// a copy may exist. `None` when no `go.mod` settles the question.
    pub(crate) fn package_dir(&self, caller_file: &str, import: &str) -> Option<String> {
        if import.starts_with('.') || import.starts_with('/') {
            return None;
        }
        let caller_dir = parent(caller_file);
        let own = self.governing(caller_dir)?;
        let replaced = longest_prefix(
            own.replaces
                .iter()
                .map(|(path, dir)| (path.as_str(), dir.as_deref())),
            import,
        );
        let declared = longest_prefix(
            self.modules
                .iter()
                .map(|module| (module.path.as_str(), Some(module.dir.as_str()))),
            import,
        );
        let overridden = longest_prefix(
            self.workspace_replaces
                .iter()
                .filter(|(dir, _)| dir.is_empty() || has_path_prefix(caller_dir, dir))
                .map(|(_, path)| (path.as_str(), None)),
            import,
        );
        let len = |found: &[(&str, Option<&str>)]| found.first().map_or(0, |(path, _)| path.len());
        // Whether a `go.work` applies depends on the build, so its replacement
        // leaves the import unsettled.
        if len(&overridden) > 0 && len(&overridden) >= len(&replaced).max(len(&declared)) {
            return None;
        }
        let found = if len(&replaced) >= len(&declared) {
            replaced
        } else {
            declared
        };
        let target: Option<(&str, &str)> = match found.as_slice() {
            [] => self
                .standard_library(own)
                .filter(|_| !import.split('/').next().unwrap_or_default().contains('.'))
                .map(|dir| ("", dir)),
            [(path, dir)] => dir.map(|dir| (*path, dir)),
            several => {
                let (path, dir) = several
                    .iter()
                    .find(|(_, dir)| *dir == Some(own.dir.as_str()))?;
                dir.map(|dir| (*path, dir))
            }
        };
        if let Some((path, module_dir)) = target {
            let dir = join(module_dir, import[path.len()..].trim_start_matches('/'));
            // A nested module is not part of the module around it.
            if self.governing(&dir) == self.governing(module_dir) {
                return Some(dir);
            }
        }
        Some(join(&join(&own.dir, "vendor"), import))
    }

    /// Directory of the standard library when `own` is the `std` or `cmd` module
    /// of a Go source tree: `module std` with `module cmd` in its `cmd`
    /// directory. Elsewhere `errors` is the toolchain's, whatever exists here.
    fn standard_library(&self, own: &GoModule) -> Option<&str> {
        let is_cmd = |dir: &str| {
            self.modules
                .iter()
                .any(|module| module.path == "cmd" && module.dir == dir)
        };
        self.modules
            .iter()
            .filter(|module| module.path == "std")
            .find(|std| {
                let cmd = join(&std.dir, "cmd");
                (own.dir == std.dir || own.dir == cmd) && is_cmd(&cmd)
            })
            .map(|std| std.dir.as_str())
    }

    /// The module whose `go.mod` is nearest above `dir`.
    fn governing(&self, dir: &str) -> Option<&GoModule> {
        self.modules
            .iter()
            .filter(|module| module.dir.is_empty() || has_path_prefix(dir, &module.dir))
            .max_by_key(|module| module.dir.len())
    }
}

/// `read` applied to the tree of HEAD, or the default without a commit.
pub(crate) fn read_head<T: Default>(
    root: &Path,
    read: fn(&Repository, &Tree<'_>) -> Result<T>,
) -> Result<T> {
    let repo = match Repository::discover(root) {
        Ok(repo) => repo,
        Err(e) if e.code() == git2::ErrorCode::NotFound => return Ok(T::default()),
        Err(e) => return Err(git(e)),
    };
    let tree = match repo.head() {
        Ok(head) => head.peel_to_tree().map_err(git)?,
        Err(e) if e.code() == git2::ErrorCode::UnbornBranch => return Ok(T::default()),
        Err(e) => return Err(git(e)),
    };
    read(&repo, &tree)
}

/// Entries whose path is the longest one covering `import`.
fn longest_prefix<'a>(
    entries: impl Iterator<Item = (&'a str, Option<&'a str>)>,
    import: &str,
) -> Vec<(&'a str, Option<&'a str>)> {
    let mut found: Vec<_> = entries
        .filter(|(path, _)| has_path_prefix(import, path))
        .collect();
    let longest = found.iter().map(|(path, _)| path.len()).max();
    found.retain(|(path, _)| Some(path.len()) == longest);
    found
}

fn has_path_prefix(path: &str, prefix: &str) -> bool {
    path.strip_prefix(prefix)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

fn parent(file: &str) -> &str {
    file.rsplit_once('/').map_or("", |(dir, _)| dir)
}

fn join(dir: &str, rest: &str) -> String {
    match (dir.is_empty(), rest.is_empty()) {
        (true, _) => rest.to_owned(),
        (_, true) => dir.to_owned(),
        _ => format!("{dir}/{rest}"),
    }
}

/// Whether `path` decides where Go imports lead. Git holds the content that counts.
pub fn is_go_module_file(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| name == GO_MOD || name == GO_WORK)
}

/// `go.mod` and `go.work` files that differ between two trees, with their blob
/// in `to` (zero when deleted). Diffs because `Tree::walk` rejects non-UTF-8 names.
fn go_mod_changes(
    repo: &Repository,
    from: Option<&Tree<'_>>,
    to: &Tree<'_>,
) -> Result<Vec<(String, git2::Oid)>> {
    let mut options = DiffOptions::new();
    options.pathspec("*go.mod").map_err(git)?;
    options.pathspec("*go.work").map_err(git)?;
    let diff = repo
        .diff_tree_to_tree(from, Some(to), Some(&mut options))
        .map_err(git)?;
    Ok(diff
        .deltas()
        .filter_map(|delta| {
            let file = if delta.status() == Delta::Deleted {
                delta.old_file()
            } else {
                delta.new_file()
            };
            let path = file.path()?;
            let vendored = path.components().any(|c| c.as_os_str() == "vendor");
            let regular = matches!(
                file.mode(),
                git2::FileMode::Blob | git2::FileMode::BlobExecutable
            );
            (is_go_module_file(path) && regular && !vendored).then(|| {
                let path = path.to_string_lossy().into_owned();
                (path, delta.new_file().id())
            })
        })
        .collect())
}

/// The `module` path and the `replace` directives, as `(path, target)`, of a
/// `go.mod` or `go.work`.
fn directives(text: &str) -> (Option<String>, Vec<(String, String)>) {
    let mut module = None;
    let mut replaces = Vec::new();
    let mut block = String::new();
    for line in text.lines() {
        let words = words(line);
        let (verb, args) = match words.as_slice() {
            [] => continue,
            [close] if close == ")" => {
                block.clear();
                continue;
            }
            [verb, open] if open == "(" => {
                block = verb.clone();
                continue;
            }
            [verb, args @ ..] if block.is_empty() => (verb.as_str(), args),
            args => (block.as_str(), args),
        };
        match verb {
            "module" => module = args.first().filter(|path| !path.is_empty()).cloned(),
            "replace" => {
                let target = args
                    .iter()
                    .position(|word| word == "=>")
                    .and_then(|arrow| args.get(arrow + 1));
                replaces.extend(args.first().cloned().zip(target.cloned()));
            }
            _ => {}
        }
    }
    (module, replaces)
}

/// Words of one line without its comment. Quoted words may contain spaces and
/// `//`; escape sequences are kept as written.
fn words(line: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut rest = line.trim_start();
    while !rest.is_empty() && !rest.starts_with("//") {
        let (word, after) = match rest.chars().next() {
            Some(quote @ ('"' | '`')) => rest[1..].split_once(quote).unwrap_or((&rest[1..], "")),
            Some('(' | ')') => rest.split_at(1),
            _ => {
                let delimiter = |c: char| c.is_whitespace() || matches!(c, '(' | ')');
                let end = [rest.find(delimiter), rest.find("//")]
                    .into_iter()
                    .flatten()
                    .min()
                    .unwrap_or(rest.len());
                rest.split_at(end)
            }
        };
        words.push(word.to_owned());
        rest = after.trim_start();
    }
    words
}

/// Repository-relative target of a `./` or `../` replacement; `None` for module
/// replacements and directories outside the repository.
fn local_dir(base: &str, target: &str) -> Option<String> {
    if !matches!(target.split('/').next(), Some("." | "..")) {
        return None;
    }
    let mut parts: Vec<&str> = base.split('/').filter(|part| !part.is_empty()).collect();
    for part in target.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            name => parts.push(name),
        }
    }
    Some(parts.join("/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn modules(files: &[(&str, &str)]) -> GoModules {
        let files: Vec<(String, String)> = files
            .iter()
            .map(|(file, text)| ((*file).to_owned(), (*text).to_owned()))
            .collect();
        GoModules::parse(&files)
    }

    #[test]
    fn imports_map_to_directories_of_declared_modules() {
        let m = modules(&[
            ("go.mod", "// app\nmodule \"example.com/fx\" // root\n"),
            ("tools/go.mod", "module example.com/fx/tools\n"),
            ("lib/v2/go.mod", "module example.com/lib/v2\n"),
            ("other/go.mod", "module example.org/other\n"),
        ]);
        let dir = |import: &str| m.package_dir("cmd/app/main.go", import);
        for (import, want) in [
            ("example.com/fx", ""),
            ("example.com/fx/internal/auth", "internal/auth"),
            ("example.com/fx/billing/v2", "billing/v2"),
            ("example.com/fx/yaml.v3", "yaml.v3"),
            ("example.com/fx/tools/gen", "tools/gen"),
            ("example.com/lib/v2/x", "lib/v2/x"),
            ("example.org/other", "other"),
            // `other/` is a different module, so this is not `other/x`.
            ("example.com/fx/other/x", "vendor/example.com/fx/other/x"),
            ("example.com/fxtra", "vendor/example.com/fxtra"),
            ("errors", "vendor/errors"),
            ("github.com/okta/auth", "vendor/github.com/okta/auth"),
        ] {
            assert_eq!(dir(import).as_deref(), Some(want), "{import}");
        }
        assert_eq!(
            m.package_dir("tools/gen/g.go", "errors").as_deref(),
            Some("tools/vendor/errors")
        );
    }

    #[test]
    fn local_replacements_apply_to_the_replacing_module_only() {
        let m = modules(&[
            (
                "app/go.mod",
                "module example.com/app\nreplace example.com/a v1.0.0 => ../forks/a\nreplace (\n\texample.com/b => ../../outside\n\texample.com/c => example.com/d v1.2.3\n)\n",
            ),
            ("svc/go.mod", "module example.com/svc\n"),
        ]);
        let dir = |file: &str, import: &str| m.package_dir(file, import);
        assert_eq!(
            dir("app/m.go", "example.com/a/x").as_deref(),
            Some("forks/a/x")
        );
        for (file, import, want) in [
            ("svc/m.go", "example.com/a/x", "svc/vendor/example.com/a/x"),
            ("app/m.go", "example.com/b", "app/vendor/example.com/b"),
            ("app/m.go", "example.com/c", "app/vendor/example.com/c"),
        ] {
            assert_eq!(dir(file, import).as_deref(), Some(want));
        }
    }

    #[test]
    fn non_local_replacements_never_reach_a_local_namesake() {
        for target in ["example.com/fork v1.2.3", "../../a", "/abs/a"] {
            let app = format!("module example.com/app\nreplace example.com/a => {target}\n");
            let m = modules(&[
                ("app/go.mod", &app),
                ("libs/a/go.mod", "module example.com/a\n"),
            ]);
            assert_eq!(
                m.package_dir("app/m.go", "example.com/a/x").as_deref(),
                Some("app/vendor/example.com/a/x"),
                "{target}"
            );
            assert_eq!(
                m.package_dir("libs/a/a.go", "example.com/a/x").as_deref(),
                Some("libs/a/x")
            );
        }
    }

    #[test]
    fn quoted_words_keep_spaces_and_slashes() {
        let m = modules(&[(
            "go.mod",
            "module `example.com/app` // c\nreplace(\n\"example.com/a\" v1.0.0 => \"./my forks//a\" // c\n)\n",
        )]);
        let dir = |import: &str| m.package_dir("m.go", import);
        assert_eq!(dir("example.com/a/x").as_deref(), Some("my forks/a/x"));
        assert_eq!(dir("example.com/app/y").as_deref(), Some("y"));
    }

    #[test]
    fn workspace_replacements_leave_imports_unsettled() {
        let m = modules(&[
            (
                "ws/go.work",
                "go 1.21\nuse (\n\t./app\n\t./a\n)\nreplace \"example.com/a/sub\" => ../fork\n",
            ),
            ("ws/app/go.mod", "module example.com/app\n"),
            ("ws/a/go.mod", "module example.com/a\n"),
            ("out/go.mod", "module example.com/out\n"),
        ]);
        let dir = |file: &str, import: &str| m.package_dir(file, import);
        assert_eq!(dir("ws/app/m.go", "example.com/a/sub/x"), None);
        assert_eq!(
            dir("ws/app/m.go", "example.com/a/x").as_deref(),
            Some("ws/a/x")
        );
        assert_eq!(
            dir("out/m.go", "example.com/a/sub/x").as_deref(),
            Some("ws/a/sub/x")
        );
    }

    #[test]
    fn standard_library_imports_need_a_go_source_tree() {
        for prefix in ["", "src/"] {
            let (std, cmd) = (format!("{prefix}go.mod"), format!("{prefix}cmd/go.mod"));
            let m = modules(&[
                (&std, "module std\n"),
                (&cmd, "module cmd\n"),
                ("tools/go.mod", "module example.com/tools\n"),
            ]);
            for (file, import, want) in [
                ("fmt/p.go", "errors", "errors"),
                ("cmd/go/m.go", "internal/abi", "internal/abi"),
                ("cmd/go/m.go", "cmd/internal/obj", "cmd/internal/obj"),
                ("net/n.go", "golang.org/x/net", "vendor/golang.org/x/net"),
                (
                    "cmd/go/m.go",
                    "golang.org/x/mod",
                    "cmd/vendor/golang.org/x/mod",
                ),
            ] {
                let dir = m.package_dir(&format!("{prefix}{file}"), import);
                assert_eq!(dir, Some(format!("{prefix}{want}")), "{file} {import}");
            }
            assert_eq!(
                m.package_dir("tools/t.go", "errors").as_deref(),
                Some("tools/vendor/errors")
            );
        }
        let lookalikes = modules(&[
            ("a/go.mod", "module std\n"),
            ("b/cmd/go.mod", "module cmd\n"),
        ]);
        for (file, want) in [
            ("a/fmt/p.go", "a/vendor/errors"),
            ("b/cmd/m.go", "b/cmd/vendor/errors"),
        ] {
            let dir = lookalikes.package_dir(file, "errors");
            assert_eq!(dir.as_deref(), Some(want));
        }
    }

    #[test]
    fn unsettled_imports_have_no_directory() {
        assert_eq!(GoModules::default().package_dir("a/a.go", "errors"), None);
        let m = modules(&[
            ("a/go.mod", "module example.com/same\n"),
            ("b/go.mod", "module example.com/same\n"),
            ("c/go.mod", "module example.com/c\n"),
        ]);
        assert_eq!(m.package_dir("c/c.go", "example.com/same/x"), None);
        assert_eq!(m.package_dir("c/c.go", "./x"), None);
        assert_eq!(m.package_dir("top.go", "example.com/c"), None);
        assert_eq!(
            m.package_dir("a/a.go", "example.com/same/x").as_deref(),
            Some("a/x")
        );
    }
}
