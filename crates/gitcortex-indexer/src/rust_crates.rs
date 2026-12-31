//! Maps a crate name in a Rust path to a library of this repository, through
//! the committed `Cargo.toml` files. Only path dependencies count: any other
//! crate may come from a registry, whatever exists here under the same name.
use std::collections::{BTreeMap, HashMap, HashSet};

use git2::{Delta, DiffOptions, Repository, Tree};
use gitcortex_core::error::{GitCortexError, Result};
use toml::Table;

use crate::{
    indexer::MAX_PARSE_BYTES,
    parser::rust::{crate_exports, MAX_PATH_BYTES},
    tree_source::read_blob,
};

const MANIFEST: &str = "Cargo.toml";
const LIBRARY: &str = "src/lib.rs";
const BINARY: &str = "src/main.rs";
/// Re-exports followed for one path.
const MAX_STEPS: usize = 4;

fn git(error: git2::Error) -> GitCortexError {
    GitCortexError::Git(error.message().to_owned())
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Package {
    /// Crate name in this package's code → directory of the library.
    dependencies: HashMap<String, String>,
    /// Names its library re-exports, with their paths. Only read for libraries
    /// that another package depends on.
    exports: HashMap<String, Vec<String>>,
}

/// Packages of one commit by repository-relative directory.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct RustCrates {
    packages: BTreeMap<String, Package>,
    /// Packages per directory name, as [`library_name`] spells it.
    same_name: HashMap<String, usize>,
    /// Directories with both a library and a binary root file.
    two_roots: HashSet<String>,
}

impl RustCrates {
    pub(crate) fn from_tree(repo: &Repository, tree: &Tree<'_>) -> Result<Self> {
        let manifests = changed_files(repo, None, tree, MANIFEST)?
            .into_iter()
            .filter_map(|(path, id)| {
                let text = read_blob(repo, id).ok()?;
                (text.len() <= MAX_PARSE_BYTES).then_some(())?;
                let text = String::from_utf8(text).ok()?;
                Some((parent(&path).to_owned(), text.parse::<Table>().ok()?))
            })
            .collect();
        let directories = |name: &str| -> Result<HashSet<String>> {
            let files = changed_files(repo, None, tree, name)?;
            let directory = |path: &String| path.strip_suffix(name).map(str::to_owned);
            Ok(files
                .iter()
                .filter_map(|(path, _)| directory(path))
                .collect())
        };
        let two_roots = &directories(LIBRARY)? & &directories(BINARY)?;
        let crates = Self::new(&manifests, |dir| {
            let entry = tree.get_path(join(dir, LIBRARY)?.as_ref()).ok()?;
            let source = read_blob(repo, entry.id()).ok()?;
            (source.len() <= MAX_PARSE_BYTES).then_some(())?;
            String::from_utf8(source).ok()
        });
        Ok(Self {
            two_roots,
            ..crates
        })
    }

    /// Whether a path may lead elsewhere in `to`: unchanged Rust files then
    /// need their calls resolved again.
    pub(crate) fn differ(repo: &Repository, from: &Tree<'_>, to: &Tree<'_>) -> Result<bool> {
        let mut unchanged = true;
        for name in [MANIFEST, LIBRARY, BINARY] {
            unchanged &= changed_files(repo, Some(from), to, name)?.is_empty();
        }
        if unchanged {
            return Ok(false);
        }
        Ok(Self::from_tree(repo, from)? != Self::from_tree(repo, to)?)
    }

    fn new(manifests: &BTreeMap<String, Table>, library: impl Fn(&str) -> Option<String>) -> Self {
        let mut packages: BTreeMap<String, Package> = manifests
            .iter()
            .filter(|(_, manifest)| manifest.contains_key("package"))
            .map(|(dir, _)| {
                let package = Package {
                    dependencies: dependencies(manifests, dir),
                    ..Package::default()
                };
                (dir.clone(), package)
            })
            .collect();
        let used: HashSet<String> = packages
            .values()
            .flat_map(|package| package.dependencies.values().cloned())
            .collect();
        for dir in used {
            if let (Some(package), Some(source)) = (packages.get_mut(&dir), library(&dir)) {
                package.exports = crate_exports(&source);
            }
        }
        let mut same_name = HashMap::new();
        for dir in packages.keys() {
            *same_name.entry(library_name(dir)).or_default() += 1;
        }
        Self {
            packages,
            same_name,
            two_roots: HashSet::new(),
        }
    }

    /// Whether `path` names an item of the root module and `file`, which is not
    /// a root itself, may belong to the library or to the binary.
    pub(crate) fn is_root_unclear(&self, file: &str, path: &str) -> bool {
        let Some((directory, module)) = file.rsplit_once("src/") else {
            return false;
        };
        path.strip_prefix("crate::")
            .is_some_and(|item| !item.contains("::"))
            && !["lib.rs", "main.rs"].contains(&module)
            && !module.starts_with("bin/")
            && self.two_roots.contains(directory)
    }

    /// `path`, which starts with a crate name in `caller_file`, spelled from the
    /// directory of the library that defines it: `grep_searcher::Searcher` →
    /// `searcher::searcher::Searcher`.
    pub(crate) fn definition_path(&self, caller_file: &str, path: &str) -> Option<String> {
        let mut path: Vec<&str> = path.split("::").collect();
        let mut dir = self.package_of(caller_file)?;
        for _ in 0..MAX_STEPS {
            let library = self.packages.get(dir)?.dependencies.get(path[0])?;
            path[0] = "crate";
            if let Some(export) = path
                .get(1)
                .and_then(|name| self.packages.get(library)?.exports.get(*name))
            {
                let rest = path.split_off(2);
                path = export.iter().map(String::as_str).chain(rest).collect();
            }
            if path.first() == Some(&"crate") {
                let name = library_name(library);
                let unique = !name.is_empty() && self.same_name.get(&name) == Some(&1);
                path[0] = &name;
                let path = path.join("::");
                return (unique && path.len() <= MAX_PATH_BYTES).then_some(path);
            }
            dir = library;
        }
        None
    }

    fn package_of(&self, file: &str) -> Option<&str> {
        let mut dir = parent(file);
        loop {
            if let Some((dir, _)) = self.packages.get_key_value(dir) {
                return Some(dir);
            }
            if dir.is_empty() {
                return None;
            }
            dir = parent(dir);
        }
    }
}

/// Crate name of the library in `dir` as the resolver spells it.
fn library_name(dir: &str) -> String {
    crate_name(dir.rsplit('/').next().unwrap_or_default())
}

fn dependencies(manifests: &BTreeMap<String, Table>, dir: &str) -> HashMap<String, String> {
    const KINDS: [&str; 3] = ["dependencies", "dev-dependencies", "build-dependencies"];
    let manifest = &manifests[dir];
    let targets = manifest
        .get("target")
        .and_then(|targets| targets.as_table())
        .into_iter()
        .flat_map(|targets| targets.values().filter_map(|target| target.as_table()));
    let mut found: HashMap<String, Option<String>> = HashMap::new();
    for (key, value) in std::iter::once(manifest)
        .chain(targets)
        .flat_map(|table| KINDS.iter().filter_map(|kind| table.get(*kind)))
        .filter_map(|table| table.as_table())
        .flatten()
    {
        let resolved = local_library(manifests, dir, key, value);
        let (name, library) = match resolved {
            Some((name, library)) => (name, Some(library)),
            None => (crate_name(key), None),
        };
        found
            .entry(name)
            .and_modify(|known| {
                if *known != library {
                    *known = None;
                }
            })
            .or_insert(library);
    }
    found
        .into_iter()
        .filter_map(|(name, library)| Some((name, library?)))
        .collect()
}

/// Crate name and directory of the path dependency `key` of the package in `dir`.
fn local_library(
    manifests: &BTreeMap<String, Table>,
    dir: &str,
    key: &str,
    value: &toml::Value,
) -> Option<(String, String)> {
    let mut base = dir;
    let mut spec = value.as_table()?;
    if spec.get("workspace").and_then(toml::Value::as_bool) == Some(true) {
        let workspace = |dir: &str| manifests.get(dir)?.get("workspace")?.as_table();
        while workspace(base).is_none() {
            if base.is_empty() {
                return None;
            }
            base = parent(base);
        }
        spec = workspace(base)?.get("dependencies")?.get(key)?.as_table()?;
    }
    let library = join(base, spec.get("path")?.as_str()?)?;
    let manifest = manifests.get(&library)?;
    let package = manifest.get("package")?.get("name")?.as_str()?;
    let lib = manifest.get("lib");
    let text = |field: &str| lib?.get(field)?.as_str();
    if text("path").is_some_and(|path| path != LIBRARY) {
        return None;
    }
    let name = match spec.get("package") {
        Some(renamed) => (renamed.as_str() == Some(package)).then_some(key)?,
        None => (key == package).then(|| text("name").unwrap_or(package))?,
    };
    Some((crate_name(name), library))
}

fn crate_name(name: &str) -> String {
    name.replace('-', "_")
}

fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

/// `path` as seen from `dir`, or `None` outside the repository.
fn join(dir: &str, path: &str) -> Option<String> {
    if path.starts_with('/') {
        return None;
    }
    let mut parts: Vec<&str> = dir.split('/').filter(|part| !part.is_empty()).collect();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            part => parts.push(part),
        }
    }
    Some(parts.join("/"))
}

/// Files named `name` that differ between two trees, with their blob in `to`.
/// Diffs because `Tree::walk` rejects non-UTF-8 names.
fn changed_files(
    repo: &Repository,
    from: Option<&Tree<'_>>,
    to: &Tree<'_>,
    name: &str,
) -> Result<Vec<(String, git2::Oid)>> {
    let mut options = DiffOptions::new();
    options.pathspec(format!("*{name}")).map_err(git)?;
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
            let path = file.path()?.to_str()?;
            let rest = path.strip_suffix(name)?;
            (rest.is_empty() || rest.ends_with('/'))
                .then(|| (path.to_owned(), delta.new_file().id()))
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn crates(manifests: &[(&str, &str)], libraries: &[(&str, &str)]) -> RustCrates {
        let manifests = manifests
            .iter()
            .map(|(dir, text)| ((*dir).to_owned(), text.parse().expect("manifest")))
            .collect();
        RustCrates::new(&manifests, |dir| {
            let found = libraries.iter().find(|(name, _)| *name == dir)?;
            Some(found.1.to_owned())
        })
    }

    const SEARCHER: (&str, &str) = (
        "crates/searcher",
        "[package]\nname = \"grep-searcher\"\nversion = \"1.0.0\"",
    );

    fn printer(dependency: &str) -> String {
        format!("[package]\nname = \"p\"\n[dependencies]\n{dependency}")
    }

    fn from_printer(dependency: &str, library: &str, path: &str) -> Option<String> {
        crates(
            &[
                (
                    "",
                    "[workspace.dependencies]\ngrep-searcher = { path = \"crates/searcher\" }",
                ),
                SEARCHER,
                ("crates/printer", &printer(dependency)),
            ],
            &[("crates/searcher", library)],
        )
        .definition_path("crates/printer/src/lib.rs", path)
    }

    const EXPORTED: &str = "pub use crate::{searcher::{Searcher}};\nmod searcher;";
    const PATH: &str = "grep_searcher::Searcher";
    const FOUND: Option<&str> = Some("searcher::searcher::Searcher");

    #[test]
    fn a_path_dependency_and_its_reexport_lead_to_the_definition() {
        for dependency in [
            "grep-searcher = { version = \"1\", path = \"../searcher\" }",
            "grep-searcher.workspace = true",
        ] {
            assert_eq!(from_printer(dependency, EXPORTED, PATH).as_deref(), FOUND);
        }
        let renamed = "s = { package = \"grep-searcher\", path = \"../searcher\" }";
        assert_eq!(
            from_printer(renamed, EXPORTED, "s::Searcher").as_deref(),
            FOUND
        );
        assert_eq!(from_printer(renamed, EXPORTED, PATH), None);
    }

    #[test]
    fn a_registry_crate_is_never_a_local_one() {
        for dependency in [
            "grep-searcher = \"1\"",
            "grep-searcher = { path = \"../../../searcher\" }",
            "other = { path = \"../searcher\" }",
            "",
            "grep-searcher = { path = \"../searcher\" }\n[target.'cfg(unix)'.dependencies]\ngrep-searcher = \"1\"",
        ] {
            assert_eq!(from_printer(dependency, EXPORTED, PATH), None, "{dependency}");
        }
    }

    #[test]
    fn unclear_exports_are_not_followed() {
        let dependency = "grep-searcher = { path = \"../searcher\" }";
        for library in [
            "use crate::searcher::Searcher;",
            "pub(crate) use crate::searcher::Searcher;",
            "#[cfg(a)]\npub use crate::a::Searcher;\n#[cfg(b)]\npub use crate::b::Searcher;",
            "pub use crate::a::Searcher;\npub struct Searcher;",
            "pub use crate::searcher::*;",
        ] {
            assert_eq!(
                from_printer(dependency, library, PATH).as_deref(),
                Some("searcher::Searcher"),
                "{library}"
            );
        }
        assert_eq!(
            from_printer(dependency, "pub use regex::Searcher;", PATH),
            None
        );
        let long = format!("pub use crate::{}::Searcher;", "a".repeat(300));
        for library in [
            "use crate::a::sub; pub use sub::Searcher;",
            "pub use ::sub::Searcher;",
            "#[cfg(a)]\npub use crate::a::Searcher;\npub use crate::b::*;",
            &long,
        ] {
            assert_eq!(
                from_printer(dependency, library, PATH).as_deref(),
                Some("searcher::Searcher"),
                "{library}"
            );
        }
    }

    #[test]
    fn a_facade_crate_is_followed() {
        let found = crates(
            &[
                SEARCHER,
                (
                    "crates/grep",
                    "[package]\nname = \"grep\"\n[dependencies]\ngrep-searcher = { path = \"../searcher\" }",
                ),
                (
                    "",
                    "[package]\nname = \"rg\"\n[dependencies]\ngrep = { path = \"crates/grep\" }",
                ),
            ],
            &[
                ("crates/searcher", EXPORTED),
                ("crates/grep", "pub extern crate grep_searcher as searcher;"),
            ],
        );
        let path = "grep::searcher::Searcher";
        assert_eq!(
            found
                .definition_path("crates/core/main.rs", path)
                .as_deref(),
            FOUND
        );
    }

    #[test]
    fn libraries_in_directories_of_the_same_name_are_unclear() {
        let found = crates(
            &[
                ("a/util", "[package]\nname = \"a-util\""),
                ("b/util", "[package]\nname = \"b-util\""),
                (
                    "app",
                    "[package]\nname = \"app\"\n[dependencies]\na-util = { path = \"../a/util\" }",
                ),
            ],
            &[],
        );
        assert_eq!(found.definition_path("app/src/main.rs", "a_util::T"), None);
    }
}
