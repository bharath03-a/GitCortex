//! Maps Go import paths to repository directories through committed `go.mod`
//! files, so a call is tied to a local package only when its import proves it.
use std::path::Path;

use git2::{Delta, DiffOptions, Repository, Tree};
use gitcortex_core::error::{GitCortexError, Result};

const GO_MOD: &str = "go.mod";

fn git(error: git2::Error) -> GitCortexError {
    GitCortexError::Git(error.message().to_owned())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct GoModule {
    /// Repository-relative directory, empty for the root.
    dir: String,
    path: String,
    /// `replace <path> => ./dir`, as `(path, repository-relative dir)`.
    replaces: Vec<(String, String)>,
}

/// Every module declared in one commit. Vendored copies are packages of the
/// vendoring module, not modules of their own.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct GoModules(Vec<GoModule>);

impl GoModules {
    pub(crate) fn from_tree(repo: &Repository, tree: &Tree<'_>) -> Result<Self> {
        let mut files = Vec::new();
        for (path, id) in go_mod_changes(repo, None, tree)? {
            let blob = repo.find_blob(id).map_err(git)?;
            files.push((path, String::from_utf8_lossy(blob.content()).into_owned()));
        }
        Ok(Self::parse(&files))
    }

    /// Modules of HEAD, matching the commit an index is certified against. An
    /// uncommitted `go.mod` takes effect when it is committed.
    pub(crate) fn from_head(root: &Path) -> Result<Self> {
        let repo = match Repository::discover(root) {
            Ok(repo) => repo,
            Err(e) if e.code() == git2::ErrorCode::NotFound => return Ok(Self::default()),
            Err(e) => return Err(git(e)),
        };
        let tree = match repo.head() {
            Ok(head) => head.peel_to_tree().map_err(git)?,
            Err(e) if e.code() == git2::ErrorCode::UnbornBranch => return Ok(Self::default()),
            Err(e) => return Err(git(e)),
        };
        Self::from_tree(&repo, &tree)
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
        Self(
            files
                .iter()
                .filter_map(|(file, text)| parse_go_mod(parent(file), text))
                .collect(),
        )
    }

    /// Repository directory of the package `import` names in `caller_file`.
    /// Packages outside every local module map to the vendor directory, where
    /// a copy may exist. `None` when no `go.mod` settles the question.
    pub(crate) fn package_dir(&self, caller_file: &str, import: &str) -> Option<String> {
        if import.starts_with('.') || import.starts_with('/') {
            return None;
        }
        let own = self.governing(parent(caller_file))?;
        let replaced = longest_prefix(own.replaces.iter().map(|(p, d)| (p, d)), import);
        let declared = longest_prefix(self.0.iter().map(|m| (&m.path, &m.dir)), import);
        let len = |found: &[(&str, &str)]| found.first().map_or(0, |(path, _)| path.len());
        let found = if len(&replaced) >= len(&declared) {
            replaced
        } else {
            declared
        };
        let target = match found.as_slice() {
            [] => None,
            [only] => Some(*only),
            several => Some(*several.iter().find(|(_, dir)| *dir == own.dir)?),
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

    /// The module whose `go.mod` is nearest above `dir`.
    fn governing(&self, dir: &str) -> Option<&GoModule> {
        self.0
            .iter()
            .filter(|module| module.dir.is_empty() || has_path_prefix(dir, &module.dir))
            .max_by_key(|module| module.dir.len())
    }
}

/// Entries whose path is the longest one covering `import`.
fn longest_prefix<'a>(
    entries: impl Iterator<Item = (&'a String, &'a String)>,
    import: &str,
) -> Vec<(&'a str, &'a str)> {
    let mut found: Vec<(&str, &str)> = entries
        .filter(|(path, _)| has_path_prefix(import, path))
        .map(|(path, dir)| (path.as_str(), dir.as_str()))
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

/// `go.mod` files that differ between two trees, with their blob in `to`
/// (zero when deleted). Diffs because `Tree::walk` rejects non-UTF-8 names.
fn go_mod_changes(
    repo: &Repository,
    from: Option<&Tree<'_>>,
    to: &Tree<'_>,
) -> Result<Vec<(String, git2::Oid)>> {
    let mut options = DiffOptions::new();
    options.pathspec("*go.mod");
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
            (path.file_name()? == GO_MOD && regular && !vendored).then(|| {
                let path = path.to_string_lossy().into_owned();
                (path, delta.new_file().id())
            })
        })
        .collect())
}

fn parse_go_mod(dir: &str, text: &str) -> Option<GoModule> {
    let mut path = None;
    let mut replaces = Vec::new();
    let mut block = String::new();
    for line in text.lines() {
        let line = line.split("//").next().unwrap_or_default().trim();
        if line == ")" {
            block.clear();
            continue;
        }
        if let Some(verb) = line.strip_suffix('(') {
            block = verb.trim().to_owned();
            continue;
        }
        let (verb, rest) = if block.is_empty() {
            line.split_once(char::is_whitespace).unwrap_or((line, ""))
        } else {
            (block.as_str(), line)
        };
        let unquote = |word: &str| word.trim_matches(['"', '`']).to_owned();
        match verb {
            "module" => path = rest.split_whitespace().next().map(unquote),
            "replace" => {
                let Some((from, to)) = rest.split_once("=>") else {
                    continue;
                };
                let from = from.split_whitespace().next().map(unquote);
                let to = to.split_whitespace().next().map(unquote);
                let local = to.and_then(|to| local_dir(dir, &to));
                replaces.extend(from.zip(local));
            }
            _ => {}
        }
    }
    Some(GoModule {
        dir: dir.to_owned(),
        path: path.filter(|path| !path.is_empty())?,
        replaces,
    })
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
