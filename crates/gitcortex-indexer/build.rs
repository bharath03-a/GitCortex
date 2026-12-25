use std::{
    collections::BTreeMap,
    env, fs,
    path::{Path, PathBuf},
};

const TRACKED_CRATES: &[(&str, &str)] = &[
    ("pulldown-cmark", "PULLDOWN_CMARK_VERSION"),
    ("tree-sitter", "TREE_SITTER_VERSION"),
    ("tree-sitter-rust", "TREE_SITTER_RUST_VERSION"),
    ("tree-sitter-python", "TREE_SITTER_PYTHON_VERSION"),
    ("tree-sitter-typescript", "TREE_SITTER_TYPESCRIPT_VERSION"),
    ("tree-sitter-javascript", "TREE_SITTER_JAVASCRIPT_VERSION"),
    ("tree-sitter-go", "TREE_SITTER_GO_VERSION"),
    ("tree-sitter-java", "TREE_SITTER_JAVA_VERSION"),
];

fn main() {
    let manifest_dir = PathBuf::from(
        env::var_os("CARGO_MANIFEST_DIR").unwrap_or_else(|| panic!("CARGO_MANIFEST_DIR not set")),
    );
    let out_dir =
        PathBuf::from(env::var_os("OUT_DIR").unwrap_or_else(|| panic!("OUT_DIR not set")));

    println!("cargo:rerun-if-changed=build.rs");

    let resolved = resolve_workspace_build_info(&manifest_dir);
    let supported = resolved.is_some();
    let (extractor_version, markdown_version, versions) = match &resolved {
        Some((ext, md, vers)) => (ext.as_str(), md.as_str(), Some(vers)),
        None => ("unsupported", "unsupported", None),
    };

    let mut generated = String::new();
    generated.push_str(&format!(
        "pub(super) const PARSE_CACHE_SUPPORTED: bool = {supported};\n"
    ));
    generated.push_str(&format!(
        "pub(super) const EXTRACTOR_VERSION: &str = {extractor_version:?};\n"
    ));
    generated.push_str(&format!(
        "pub(super) const MARKDOWN_PARSER_VERSION: &str = {markdown_version:?};\n"
    ));
    for &(crate_name, const_name) in TRACKED_CRATES {
        let ver = versions
            .and_then(|map| map.get(crate_name))
            .map_or("unsupported", String::as_str);
        generated.push_str(&format!("pub(super) const {const_name}: &str = {ver:?};\n"));
    }

    let out_path = out_dir.join("parse_cache_build_info.rs");
    fs::write(&out_path, generated)
        .unwrap_or_else(|e| panic!("failed to write {}: {e}", out_path.display()));
}

pub(crate) fn resolve_workspace_build_info(
    manifest_dir: &Path,
) -> Option<(String, String, BTreeMap<String, String>)> {
    if manifest_dir.file_name().and_then(|n| n.to_str()) != Some("gitcortex-indexer") {
        return None;
    }
    let crates_dir = manifest_dir.parent()?;
    if crates_dir.file_name().and_then(|n| n.to_str()) != Some("crates") {
        return None;
    }
    let lock_path = crates_dir.parent()?.join("Cargo.lock");
    let core_src = crates_dir.join("gitcortex-core/src");
    if lock_path.is_file() {
        println!("cargo:rerun-if-changed={}", lock_path.display());
    }
    if !lock_path.is_file()
        || !core_src.is_dir()
        || !manifest_dir.join("src/parser").is_dir()
        || !manifest_dir.join("src/indexer.rs").is_file()
    {
        return None;
    }

    let lock_text = fs::read_to_string(&lock_path).ok()?;
    let versions = try_parse_cargo_lock_versions(&lock_text)?;
    let pulldown_version = versions.get("pulldown-cmark")?.clone();

    let (extractor_digest, rerun_paths) = compute_extractor_digest(manifest_dir);
    for path in &rerun_paths {
        println!("cargo:rerun-if-changed={path}");
    }
    Some((
        format!("parse-cache-v2-{extractor_digest}"),
        format!("pulldown-cmark-{pulldown_version}"),
        versions,
    ))
}

pub(crate) fn compute_extractor_digest(crate_dir: &Path) -> (String, Vec<String>) {
    let mut dirs = Vec::new();
    let mut files = Vec::new();

    let parser_dir = crate_dir.join("src/parser");
    collect_tree(crate_dir, &parser_dir, &mut dirs, &mut files);

    let indexer_file = crate_dir.join("src/indexer.rs");
    if !indexer_file.is_file() {
        panic!("expected extractor source {}", indexer_file.display());
    }
    files.push(("src/indexer.rs".to_owned(), indexer_file));

    for rel in [
        "src/parse_cache.rs",
        "src/tree_source.rs",
        "src/differ.rs",
        "src/lib.rs",
    ] {
        let abs = crate_dir.join(rel);
        if abs.is_file() {
            files.push((rel.to_owned(), abs));
        }
    }

    // Cached payloads serialize core Node/Edge types and their stable ids, so a
    // core change must invalidate entries too.
    let mut core_present = false;
    if let Some(workspace_crates) = crate_dir.parent() {
        let core_src = workspace_crates.join("gitcortex-core/src");
        if core_src.is_dir() {
            core_present = true;
            let (mut core_dirs, mut core_files) = (Vec::new(), Vec::new());
            collect_tree(workspace_crates, &core_src, &mut core_dirs, &mut core_files);
            dirs.extend(core_dirs.into_iter().map(|rel| format!("../{rel}")));
            files.extend(
                core_files
                    .into_iter()
                    .map(|(rel, abs)| (format!("../{rel}"), abs)),
            );
        }
    }

    dirs.sort();
    dirs.dedup();
    files.sort_by(|a, b| a.0.cmp(&b.0));

    let mut hasher = Sha256::new();
    hasher.update(b"gitcortex-indexer-extractor-v1\0");
    if !core_present {
        hasher.update(b"core-src-absent\0");
    }
    hasher.update(&(files.len() as u64).to_le_bytes());
    for (rel, abs) in &files {
        let content =
            fs::read(abs).unwrap_or_else(|e| panic!("failed to read {}: {e}", abs.display()));
        hasher.update(&(rel.len() as u64).to_le_bytes());
        hasher.update(rel.as_bytes());
        hasher.update(&(content.len() as u64).to_le_bytes());
        hasher.update(&content);
    }

    let mut rerun_paths = dirs;
    rerun_paths.extend(files.into_iter().map(|(rel, _)| rel));
    (to_hex(&hasher.finalize()), rerun_paths)
}

fn collect_tree(
    base: &Path,
    dir: &Path,
    dirs: &mut Vec<String>,
    files: &mut Vec<(String, PathBuf)>,
) {
    let rel_dir = normalized_rel(base, dir);
    dirs.push(rel_dir);

    let entries = fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("failed to read directory {}: {e}", dir.display()));
    for entry in entries {
        let entry =
            entry.unwrap_or_else(|e| panic!("failed to read entry in {}: {e}", dir.display()));
        let path = entry.path();
        let meta = fs::metadata(&path)
            .unwrap_or_else(|e| panic!("failed to stat {}: {e}", path.display()));
        if meta.is_dir() {
            collect_tree(base, &path, dirs, files);
        } else if meta.is_file() {
            files.push((normalized_rel(base, &path), path));
        }
    }
}

fn normalized_rel(base: &Path, path: &Path) -> String {
    path.strip_prefix(base)
        .unwrap_or_else(|e| {
            panic!(
                "failed to strip prefix {} from {}: {e}",
                base.display(),
                path.display()
            )
        })
        .components()
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

struct LockPackage {
    name: String,
    version: String,
    dependencies: Vec<String>,
}

#[allow(dead_code)]
pub(crate) fn parse_cargo_lock_versions(lock_text: &str) -> BTreeMap<String, String> {
    try_parse_cargo_lock_versions(lock_text)
        .unwrap_or_else(|| panic!("failed to resolve tracked crate versions from Cargo.lock"))
}

fn try_parse_cargo_lock_versions(lock_text: &str) -> Option<BTreeMap<String, String>> {
    let packages = parse_lock_packages(lock_text);
    let mut indexer_pkgs = packages
        .iter()
        .filter(|pkg| pkg.name == "gitcortex-indexer");
    let indexer_pkg = indexer_pkgs.next()?;
    if indexer_pkgs.next().is_some() {
        return None;
    }

    let mut resolved = BTreeMap::new();
    for &(crate_name, _) in TRACKED_CRATES {
        let version = resolve_dependency_version(crate_name, indexer_pkg, &packages)?;
        resolved.insert(crate_name.to_owned(), version);
    }
    Some(resolved)
}

fn parse_lock_packages(lock_text: &str) -> Vec<LockPackage> {
    let mut packages = Vec::new();
    let mut in_package = false;
    let mut in_deps = false;
    let mut name: Option<String> = None;
    let mut version: Option<String> = None;
    let mut dependencies: Vec<String> = Vec::new();

    let flush = |packages: &mut Vec<LockPackage>,
                 name: &mut Option<String>,
                 version: &mut Option<String>,
                 dependencies: &mut Vec<String>| {
        if let (Some(n), Some(v)) = (name.take(), version.take()) {
            packages.push(LockPackage {
                name: n,
                version: v,
                dependencies: std::mem::take(dependencies),
            });
        } else {
            dependencies.clear();
        }
    };

    for raw_line in lock_text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line == "[[package]]" {
            flush(&mut packages, &mut name, &mut version, &mut dependencies);
            in_package = true;
            in_deps = false;
            continue;
        }
        if line.starts_with('[') && !in_deps {
            flush(&mut packages, &mut name, &mut version, &mut dependencies);
            in_package = false;
            continue;
        }
        if !in_package {
            continue;
        }
        if in_deps {
            extract_quoted_items(line, &mut dependencies);
            if line.contains(']') {
                in_deps = false;
            }
            continue;
        }
        if let Some(val) = parse_toml_string(line, "name") {
            name = Some(val);
        } else if let Some(val) = parse_toml_string(line, "version") {
            version = Some(val);
        } else if let Some(rest) = line.strip_prefix("dependencies") {
            let rest = rest.trim_start();
            if let Some(after_eq) = rest.strip_prefix('=') {
                let after_eq = after_eq.trim_start();
                if let Some(inside) = after_eq.strip_prefix('[') {
                    extract_quoted_items(inside, &mut dependencies);
                    if !inside.contains(']') {
                        in_deps = true;
                    }
                }
            }
        }
    }
    flush(&mut packages, &mut name, &mut version, &mut dependencies);
    packages
}

fn parse_toml_string(line: &str, key: &str) -> Option<String> {
    let rest = line.strip_prefix(key)?.trim_start();
    let val = rest.strip_prefix('=')?.trim();
    let val = val.strip_prefix('"')?.strip_suffix('"')?;
    Some(val.to_owned())
}

fn extract_quoted_items(mut slice: &str, out: &mut Vec<String>) {
    while let Some(start) = slice.find('"') {
        let after_start = &slice[start + 1..];
        let Some(end) = after_start.find('"') else {
            break;
        };
        out.push(after_start[..end].to_owned());
        slice = &after_start[end + 1..];
    }
}

fn resolve_dependency_version(
    crate_name: &str,
    indexer_pkg: &LockPackage,
    packages: &[LockPackage],
) -> Option<String> {
    let dep_entry = indexer_pkg
        .dependencies
        .iter()
        .find(|dep| dep.split_ascii_whitespace().next() == Some(crate_name))?;

    let mut parts = dep_entry.split_ascii_whitespace();
    let _ = parts.next();
    if let Some(pinned_version) = parts.next() {
        let matched = packages
            .iter()
            .find(|pkg| pkg.name == crate_name && pkg.version == pinned_version)?;
        return Some(matched.version.clone());
    }

    let mut matching = packages.iter().filter(|pkg| pkg.name == crate_name);
    let first = matching.next()?;
    if matching.next().is_some() {
        return None;
    }
    Some(first.version.clone())
}

pub(crate) fn to_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

pub(crate) struct Sha256 {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_len: u64,
}

impl Sha256 {
    pub(crate) fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            buf: [0u8; 64],
            buf_len: 0,
            total_len: 0,
        }
    }

    pub(crate) fn update(&mut self, mut data: &[u8]) {
        self.total_len = self.total_len.wrapping_add(data.len() as u64);
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                self.compress(&block);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            self.compress(&block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    pub(crate) fn finalize(mut self) -> [u8; 32] {
        let bit_len = self.total_len.wrapping_mul(8);
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            for slot in &mut self.buf[self.buf_len..64] {
                *slot = 0;
            }
            let block = self.buf;
            self.compress(&block);
            self.buf = [0u8; 64];
        } else {
            for slot in &mut self.buf[self.buf_len..56] {
                *slot = 0;
            }
        }
        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buf;
        self.compress(&block);

        let mut out = [0u8; 32];
        for (i, word) in self.state.iter().enumerate() {
            out[4 * i..4 * i + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    fn compress(&mut self, block: &[u8; 64]) {
        const K: [u32; 64] = [
            0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
            0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
            0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
            0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
            0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
            0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
            0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
            0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
            0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
            0xc67178f2,
        ];
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[4 * i],
                block[4 * i + 1],
                block[4 * i + 2],
                block[4 * i + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        for (slot, delta) in self.state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *slot = slot.wrapping_add(delta);
        }
    }
}
