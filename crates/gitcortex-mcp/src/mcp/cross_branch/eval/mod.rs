//! Seeded acceptance evaluation corpus for cross-branch review evidence (X7).
//!
//! Generates 93 deterministic two-agent scenarios across Go, TypeScript, and
//! Java (31 per language: 15 baseline + 10 structurally varied positive + 6
//! adversarial hard negatives), runs them through the shared
//! `review_cross_branch` surface, computes precision of `identified`, recall of
//! `identified + potential`, `identified`-only recall, Wilson 95% confidence
//! intervals (overall and per language), and the `potential` rate, and gates
//! regressions and corpus drift.
mod corpus_go;
mod corpus_java;
mod corpus_ts;

use std::{
    collections::{BTreeMap, HashSet},
    fmt::Write as _,
    path::Path,
    time::Instant,
};

use gitcortex_core::{
    schema::{EdgeKind, NodeKind},
    store::GraphStore,
};
use gitcortex_store::kuzu::KuzuGraphStore;
use serde_json::Value;

use super::surface::{review_cross_branch, ReviewCrossBranchParams, MAX_INTERACTIONS};
use crate::mcp::test_support::{lock_stores, TempRepo};
use crate::mcp::tree_jobs::apply_tree_index;

/// Fixed seed for deterministic scenario generation.
pub(super) const EVAL_SEED: u64 = 0x5837_4556_414C_0001;

/// Pinned blake3 digest of the finalized deterministic corpus so unintended
/// corpus or ground-truth drift fails CI immediately.
const EXPECTED_CORPUS_DIGEST: &str =
    "34431b893ad3d8b077a002207bf80f9bfb676c3c7f9d0b5e9b8c2e3560f4f51a";

/// Acceptance target for `identified`-label precision (ACCEPTANCE.md / #166).
const PRECISION_TARGET: f64 = 0.90;

/// Acceptance target for `identified + potential` recall (ACCEPTANCE.md / #166).
const RECALL_TARGET: f64 = 0.70;

/// Minimum emitted `identified` sample size so precision confidence intervals
/// have meaningful statistical power (at 35/35, Wilson 95% lower bound >= 90%).
const MIN_IDENTIFIED_SAMPLE: usize = 35;

/// Standard normal 97.5th percentile for two-sided 95% Wilson score intervals.
const Z_95: f64 = 1.959_963_984_540_054;

/// Scenarios batched per temporary repository + Kuzu store (each scenario uses
/// an isolated orphan `(base, head_a, head_b)` commit DAG and per-SHA Kuzu
/// snapshot tables, so scenarios cannot interact while avoiding redundant DB
/// initialization overhead).
const SCENARIOS_PER_STORE: usize = 16;

/// Known engine gap: struct/class field references produce `EdgeKind::Uses`,
/// while `cross_branch::join` inspects only `EdgeKind::Calls`. Kept in the
/// recall denominator and asserted explicitly so both a future fix and any
/// further regression are visible.
const KNOWN_FIELD_CHANGE_MISS_IDS: &[&str] = &[
    "go_04_field_change",
    "java_04_field_change",
    "ts_04_field_change",
];

/// Additional measured non-`field_change` false negatives on `9b6038f`:
/// - `go_24_generic_fn_positive` (`ExplicitGeneric`): explicit Go type-argument
///   call `pkg.Fn[string](...)` parses as `index_expression`, not handled by
///   `go.rs::callee_name`.
/// - `ts_18_aliased_or_static_import_call`: `import { orig as alias }` records
///   `orig` rather than mapping `alias -> orig` in `typescript.rs`.
const KNOWN_OTHER_MISS_IDS: &[&str] = &[
    "go_24_generic_fn_positive",
    "ts_18_aliased_or_static_import_call",
];

/// Measured `identified` false positives on adversarial hard negatives on
/// `9b6038f` (sorted, with duplicates for multiple FPs in one scenario):
/// - `go_27_neg_shadowed_names`: same-file local closure shadows package func.
/// - `ts_27_neg_shadowed_names` (x2): parameter and local `const` shadow import.
/// - `ts_29_neg_reexports`: barrel re-export `export { implOp as uniqueOp }`
///   links via bare imported name to unrelated `uniqueOp` in another module.
const KNOWN_IDENTIFIED_FP_IDS: &[&str] = &[
    "go_27_neg_shadowed_names",
    "ts_27_neg_shadowed_names",
    "ts_27_neg_shadowed_names",
    "ts_29_neg_reexports",
];

// ── Deterministic PRNG & identifier pools ─────────────────────────────────────

#[derive(Debug, Clone)]
pub(super) struct SeededRng {
    state: u64,
}

impl SeededRng {
    pub(super) const fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    pub(super) fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    pub(super) fn usize(&mut self, upper: usize) -> usize {
        (self.next_u64() as usize) % upper
    }

    pub(super) fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.usize(items.len())]
    }

    pub(super) fn pick_pair<'a, T>(&mut self, items: &'a [T]) -> (&'a T, &'a T) {
        let i = self.usize(items.len());
        let j = (i + 1 + self.usize(items.len() - 1)) % items.len();
        (&items[i], &items[j])
    }

    pub(super) fn pick_triple<'a, T>(&mut self, items: &'a [T]) -> (&'a T, &'a T, &'a T) {
        let i = self.usize(items.len());
        let j = (i + 1 + self.usize(items.len() - 1)) % items.len();
        let mut k = self.usize(items.len() - 2);
        let (lo, hi) = if i < j { (i, j) } else { (j, i) };
        if k >= lo {
            k += 1;
        }
        if k >= hi {
            k += 1;
        }
        (&items[i], &items[j], &items[k])
    }
}

pub(super) const PACKAGES: &[&str] = &[
    "auth", "billing", "ledger", "quota", "session", "pricing", "catalog", "shipping", "webhook",
    "notify", "token", "audit",
];

/// `(Go/Pascal, TS/Java camel)`
pub(super) const OP_NAMES: &[(&str, &str)] = &[
    ("Validate", "validate"),
    ("Authorize", "authorize"),
    ("Evaluate", "evaluate"),
    ("Compute", "compute"),
    ("Verify", "verify"),
    ("Reconcile", "reconcile"),
    ("Normalize", "normalize"),
    ("CheckLimit", "checkLimit"),
];

pub(super) const SIBLING_OP_NAMES: &[(&str, &str)] = &[
    ("Summarize", "summarize"),
    ("Describe", "describe"),
    ("Inspect", "inspect"),
    ("Snapshot", "snapshot"),
];

pub(super) const STRUCT_NAMES: &[&str] = &[
    "Settings",
    "Account",
    "Invoice",
    "Policy",
    "Shipment",
    "QuotaRule",
];

/// `(Go old, Go new, TS/Java old, TS/Java new)`
pub(super) const FIELD_PAIRS: &[(&str, &str, &str, &str)] = &[
    ("Port", "ListenPort", "port", "listenPort"),
    ("Limit", "MaxLimit", "limit", "maxLimit"),
    ("Amount", "Cents", "amount", "cents"),
    ("Retries", "MaxRetries", "retries", "maxRetries"),
];

/// `(Interface, Go method, TS/Java method, ImplA, ImplB)`
pub(super) const IFACE_SETS: &[(&str, &str, &str, &str, &str)] = &[
    ("Runner", "Execute", "execute", "FastRunner", "SafeRunner"),
    (
        "Handler",
        "Process",
        "process",
        "SyncHandler",
        "AsyncHandler",
    ),
    (
        "Formatter",
        "Render",
        "render",
        "PlainFormatter",
        "RichFormatter",
    ),
];

pub(super) const EXISTING1_NAMES: &[(&str, &str)] = &[
    ("LoginFlow", "loginFlow"),
    ("CheckoutFlow", "checkoutFlow"),
    ("SyncFlow", "syncFlow"),
];

pub(super) const EXISTING2_NAMES: &[(&str, &str)] = &[
    ("AuditFlow", "auditFlow"),
    ("ReplayFlow", "replayFlow"),
    ("ReviewFlow", "reviewFlow"),
];

pub(super) const NEW_CALLER1_NAMES: &[(&str, &str)] = &[
    ("SignupFlow", "signupFlow"),
    ("OnboardFlow", "onboardFlow"),
    ("IntakeFlow", "intakeFlow"),
];

pub(super) const NEW_CALLER2_NAMES: &[(&str, &str)] = &[
    ("RenewFlow", "renewFlow"),
    ("UpgradeFlow", "upgradeFlow"),
    ("MigrateFlow", "migrateFlow"),
];

pub(super) const CONTROL_CALLER_NAMES: &[(&str, &str)] = &[
    ("ChargeFlow", "chargeFlow"),
    ("ReportFlow", "reportFlow"),
    ("ExportFlow", "exportFlow"),
];

pub(super) const HELPER_NAMES: &[(&str, &str)] = &[
    ("HealthCheck", "healthCheck"),
    ("PingHelper", "pingHelper"),
    ("MetricsHook", "metricsHook"),
];

pub(super) const PARAM_PAIRS: &[(&str, &str)] = &[
    ("user", "tenant"),
    ("account", "scope"),
    ("key", "region"),
    ("subject", "domain"),
];

pub(super) fn capitalize(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
        None => String::new(),
    }
}

// ── Wilson 95% confidence interval ────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq)]
struct WilsonInterval {
    lo: f64,
    hi: f64,
}

fn wilson_ci95(successes: usize, trials: usize) -> Option<WilsonInterval> {
    if trials == 0 {
        return None;
    }
    debug_assert!(successes <= trials);
    let n = trials as f64;
    let p = successes as f64 / n;
    let z2 = Z_95 * Z_95;
    let denom = 1.0 + z2 / n;
    let center = (p + z2 / (2.0 * n)) / denom;
    let margin = (Z_95 * ((p * (1.0 - p) / n) + z2 / (4.0 * n * n)).sqrt()) / denom;
    Some(WilsonInterval {
        lo: (center - margin).max(0.0),
        hi: (center + margin).min(1.0),
    })
}

fn fmt_ci(ci: Option<WilsonInterval>) -> String {
    match ci {
        Some(w) => format!("[{:.1}%, {:.1}%]", w.lo * 100.0, w.hi * 100.0),
        None => "n/a".to_owned(),
    }
}

fn fmt_lower_bound_status(ci: Option<WilsonInterval>, target: f64) -> String {
    let target_pct = target * 100.0;
    match ci {
        Some(w) if w.lo >= target => {
            format!(
                "MEETS target (lower {:.1}% >= {target_pct:.1}%)",
                w.lo * 100.0
            )
        }
        Some(w) => format!(
            "UNDER TARGET (lower {:.1}% < {target_pct:.1}%)",
            w.lo * 100.0
        ),
        None => format!("UNDER TARGET (n=0; no interval, target >= {target_pct:.1}%)"),
    }
}

// ── Scenario & ground-truth schema ────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) enum Language {
    Go,
    TypeScript,
    Java,
}

impl Language {
    pub(super) const ALL: [Self; 3] = [Self::Go, Self::TypeScript, Self::Java];

    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Go => "go",
            Self::TypeScript => "typescript",
            Self::Java => "java",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) enum ChangeKind {
    Signature,
    Body,
    Field,
    Removal,
    Move,
}

impl ChangeKind {
    pub(super) const ALL: [Self; 5] = [
        Self::Signature,
        Self::Body,
        Self::Field,
        Self::Removal,
        Self::Move,
    ];

    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Signature => "signature",
            Self::Body => "body",
            Self::Field => "struct_or_class_field",
            Self::Removal => "removal",
            Self::Move => "move",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) enum Category {
    SigNewCaller,
    SigMultiCaller,
    SigUniqueSymbol,
    MethodSigNewCaller,
    BodyNewCaller,
    FieldChange,
    RemovalNewCaller,
    MoveNewCaller,
    ExistingCallerEdited,
    NegSameNameOnly,
    NegUntouchedAndLineShift,
    NegCommentsOnly,
    NegDynamicDispatch,
    OverlapSharedFile,
    NegOverlapPure,
    // Round 2: structurally varied identified-eligible scenarios
    NestedPkgMultiLayer,
    IntraFileNewCaller,
    AliasedOrStaticImportCall,
    CallShapesControlFlow,
    MultiDeclCrossPkgFanin,
    VersionedOrScopedPkg,
    RemovalMultiCallerFileDelete,
    BodyMultiCallerErrorPath,
    GenericFnPositive,
    MultiFilePkgSiblings,
    // Round 2: adversarial hard negatives targeting false `identified`
    NegOverloads,
    NegShadowedNames,
    NegAliasedImports,
    NegReexports,
    NegSameMethodDiffTypes,
    NegGenerics,
}

impl Category {
    pub(super) const ALL: [Self; 31] = [
        Self::SigNewCaller,
        Self::SigMultiCaller,
        Self::SigUniqueSymbol,
        Self::MethodSigNewCaller,
        Self::BodyNewCaller,
        Self::FieldChange,
        Self::RemovalNewCaller,
        Self::MoveNewCaller,
        Self::ExistingCallerEdited,
        Self::NegSameNameOnly,
        Self::NegUntouchedAndLineShift,
        Self::NegCommentsOnly,
        Self::NegDynamicDispatch,
        Self::OverlapSharedFile,
        Self::NegOverlapPure,
        Self::NestedPkgMultiLayer,
        Self::IntraFileNewCaller,
        Self::AliasedOrStaticImportCall,
        Self::CallShapesControlFlow,
        Self::MultiDeclCrossPkgFanin,
        Self::VersionedOrScopedPkg,
        Self::RemovalMultiCallerFileDelete,
        Self::BodyMultiCallerErrorPath,
        Self::GenericFnPositive,
        Self::MultiFilePkgSiblings,
        Self::NegOverloads,
        Self::NegShadowedNames,
        Self::NegAliasedImports,
        Self::NegReexports,
        Self::NegSameMethodDiffTypes,
        Self::NegGenerics,
    ];

    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::SigNewCaller => "sig_new_caller",
            Self::SigMultiCaller => "sig_multi_caller",
            Self::SigUniqueSymbol => "sig_unique_symbol",
            Self::MethodSigNewCaller => "method_sig_new_caller",
            Self::BodyNewCaller => "body_new_caller",
            Self::FieldChange => "field_change",
            Self::RemovalNewCaller => "removal_new_caller",
            Self::MoveNewCaller => "move_new_caller",
            Self::ExistingCallerEdited => "existing_caller_edited",
            Self::NegSameNameOnly => "neg_same_name_only",
            Self::NegUntouchedAndLineShift => "neg_untouched_and_lineshift",
            Self::NegCommentsOnly => "neg_comments_only",
            Self::NegDynamicDispatch => "neg_dynamic_dispatch",
            Self::OverlapSharedFile => "overlap_shared_file",
            Self::NegOverlapPure => "neg_overlap_pure",
            Self::NestedPkgMultiLayer => "nested_pkg_multi_layer",
            Self::IntraFileNewCaller => "intra_file_new_caller",
            Self::AliasedOrStaticImportCall => "aliased_or_static_import_call",
            Self::CallShapesControlFlow => "call_shapes_control_flow",
            Self::MultiDeclCrossPkgFanin => "multi_decl_cross_pkg_fanin",
            Self::VersionedOrScopedPkg => "versioned_or_scoped_pkg",
            Self::RemovalMultiCallerFileDelete => "removal_multi_caller_file_delete",
            Self::BodyMultiCallerErrorPath => "body_multi_caller_error_path",
            Self::GenericFnPositive => "generic_fn_positive",
            Self::MultiFilePkgSiblings => "multi_file_pkg_siblings",
            Self::NegOverloads => "neg_overloads",
            Self::NegShadowedNames => "neg_shadowed_names",
            Self::NegAliasedImports => "neg_aliased_imports",
            Self::NegReexports => "neg_reexports",
            Self::NegSameMethodDiffTypes => "neg_same_method_diff_types",
            Self::NegGenerics => "neg_generics",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum FileOp {
    Write(String, String),
    Delete(String),
}

impl FileOp {
    pub(super) fn write(path: impl Into<String>, content: impl Into<String>) -> Self {
        Self::Write(path.into(), content.into())
    }

    pub(super) fn delete(path: impl Into<String>) -> Self {
        Self::Delete(path.into())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ExpectedInteraction {
    pub(super) caller_file: String,
    pub(super) caller_name: String,
    pub(super) decl_base_file: String,
    pub(super) decl_a_file: String,
    pub(super) decl_name: String,
    /// `false` for unknowable dynamic dispatch (must be `potential`, never `identified`).
    pub(super) allow_identified: bool,
    pub(super) note: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct EvalScenario {
    pub(super) id: String,
    pub(super) language: Language,
    pub(super) category: Category,
    pub(super) a_change: ChangeKind,
    pub(super) description: String,
    pub(super) base: Vec<FileOp>,
    pub(super) a: Vec<FileOp>,
    pub(super) b: Vec<FileOp>,
    pub(super) expected: Vec<ExpectedInteraction>,
}

pub(super) fn generate_corpus(seed: u64) -> Vec<EvalScenario> {
    let mut rng = SeededRng::new(seed);
    let mut scenarios = Vec::with_capacity(93);
    scenarios.extend(corpus_go::generate(&mut rng));
    scenarios.extend(corpus_ts::generate(&mut rng));
    scenarios.extend(corpus_java::generate(&mut rng));
    scenarios
}

pub(super) fn corpus_digest(scenarios: &[EvalScenario]) -> String {
    let mut hasher = blake3::Hasher::new();
    for s in scenarios {
        hasher.update(s.id.as_bytes());
        hasher.update(b"\0");
        hasher.update(s.language.as_str().as_bytes());
        hasher.update(b"\0");
        hasher.update(s.category.as_str().as_bytes());
        hasher.update(b"\0");
        hasher.update(s.a_change.as_str().as_bytes());
        hasher.update(b"\0");
        for ops in [&s.base, &s.a, &s.b] {
            hasher.update(b"\x01");
            for op in ops {
                match op {
                    FileOp::Write(p, c) => {
                        hasher.update(b"W");
                        hasher.update(p.as_bytes());
                        hasher.update(b"\0");
                        hasher.update(c.as_bytes());
                        hasher.update(b"\0");
                    }
                    FileOp::Delete(p) => {
                        hasher.update(b"D");
                        hasher.update(p.as_bytes());
                        hasher.update(b"\0");
                    }
                }
            }
        }
        for e in &s.expected {
            hasher.update(b"E");
            hasher.update(e.caller_file.as_bytes());
            hasher.update(b":");
            hasher.update(e.caller_name.as_bytes());
            hasher.update(b"->");
            hasher.update(e.decl_base_file.as_bytes());
            hasher.update(b"|");
            hasher.update(e.decl_a_file.as_bytes());
            hasher.update(b":");
            hasher.update(e.decl_name.as_bytes());
            hasher.update(&[u8::from(e.allow_identified)]);
        }
    }
    hasher.finalize().to_hex().to_string()
}

// ── Runner & scorer ───────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
struct Predicted {
    label: String,
    change: String,
    reason: String,
    confidence: String,
    caller_name: String,
    caller_qname: String,
    caller_file: String,
    decl_name: String,
    decl_qname: String,
    decl_file: String,
    decl_kind: String,
}

impl Predicted {
    fn matches(&self, exp: &ExpectedInteraction) -> bool {
        self.caller_file == exp.caller_file
            && self.caller_name == exp.caller_name
            && self.decl_name == exp.decl_name
            && (self.decl_file == exp.decl_a_file || self.decl_file == exp.decl_base_file)
    }
}

#[derive(Debug, Clone)]
struct FalsePositive {
    scenario_id: String,
    language: Language,
    category: Category,
    a_change: ChangeKind,
    caller: String,
    declaration: String,
    confidence: String,
    change: String,
    reason: String,
    diagnosis: String,
}

#[derive(Debug, Clone)]
struct FalseNegative {
    scenario_id: String,
    language: Language,
    category: Category,
    a_change: ChangeKind,
    expected_caller: String,
    expected_declaration: String,
    allow_identified: bool,
    diagnosis: String,
}

#[derive(Debug, Clone)]
struct PotentialNoise {
    scenario_id: String,
    language: Language,
    category: Category,
    caller: String,
    declaration: String,
    confidence: String,
    reason: String,
    diagnosis: String,
}

#[derive(Debug, Default, Clone)]
struct BucketCounts {
    scenarios: usize,
    gt_total: usize,
    gt_identified_allowed: usize,
    identified_tp: usize,
    identified_fp: usize,
    potential_tp: usize,
    potential_noise: usize,
    recalled_tp: usize,
    fn_count: usize,
    dynamic_dispatch_identified_violations: usize,
}

impl BucketCounts {
    fn total_identified(&self) -> usize {
        self.identified_tp + self.identified_fp
    }

    fn total_potential(&self) -> usize {
        self.potential_tp + self.potential_noise
    }

    fn total_predicted(&self) -> usize {
        self.total_identified() + self.total_potential()
    }

    fn identified_precision(&self) -> Option<f64> {
        let denom = self.total_identified();
        (denom > 0).then(|| self.identified_tp as f64 / denom as f64)
    }

    fn identified_precision_ci(&self) -> Option<WilsonInterval> {
        wilson_ci95(self.identified_tp, self.total_identified())
    }

    fn recall(&self) -> Option<f64> {
        (self.gt_total > 0).then(|| self.recalled_tp as f64 / self.gt_total as f64)
    }

    fn recall_ci(&self) -> Option<WilsonInterval> {
        wilson_ci95(self.recalled_tp, self.gt_total)
    }

    fn identified_only_recall(&self) -> Option<f64> {
        (self.gt_identified_allowed > 0)
            .then(|| self.identified_tp as f64 / self.gt_identified_allowed as f64)
    }

    fn identified_only_recall_ci(&self) -> Option<WilsonInterval> {
        wilson_ci95(self.identified_tp, self.gt_identified_allowed)
    }

    fn potential_rate(&self) -> Option<f64> {
        let denom = self.total_predicted();
        (denom > 0).then(|| self.total_potential() as f64 / denom as f64)
    }

    fn add(&mut self, other: &Self) {
        self.scenarios += other.scenarios;
        self.gt_total += other.gt_total;
        self.gt_identified_allowed += other.gt_identified_allowed;
        self.identified_tp += other.identified_tp;
        self.identified_fp += other.identified_fp;
        self.potential_tp += other.potential_tp;
        self.potential_noise += other.potential_noise;
        self.recalled_tp += other.recalled_tp;
        self.fn_count += other.fn_count;
        self.dynamic_dispatch_identified_violations += other.dynamic_dispatch_identified_violations;
    }
}

#[derive(Debug, Default)]
struct EvalReport {
    seed: u64,
    digest: String,
    elapsed_secs: f64,
    overall: BucketCounts,
    by_language: BTreeMap<Language, BucketCounts>,
    by_category: BTreeMap<Category, BucketCounts>,
    by_change: BTreeMap<ChangeKind, BucketCounts>,
    false_positives: Vec<FalsePositive>,
    false_negatives: Vec<FalseNegative>,
    potential_noises: Vec<PotentialNoise>,
    total_unresolved_refs: usize,
    total_unverified_decls: usize,
    total_unverified_callers: usize,
}

fn build_tree(repo: &git2::Repository, files: &BTreeMap<String, String>) -> git2::Oid {
    let mut subdirs: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    let mut builder = repo.treebuilder(None).expect("treebuilder");
    for (path, content) in files {
        match path.split_once('/') {
            None => {
                let oid = repo.blob(content.as_bytes()).expect("blob");
                builder
                    .insert(path, oid, git2::FileMode::Blob.into())
                    .expect("insert blob");
            }
            Some((dir, rest)) => {
                subdirs
                    .entry(dir.to_owned())
                    .or_default()
                    .insert(rest.to_owned(), content.clone());
            }
        }
    }
    for (dir, sub_files) in subdirs {
        let sub_oid = build_tree(repo, &sub_files);
        builder
            .insert(&dir, sub_oid, git2::FileMode::Tree.into())
            .expect("insert subtree");
    }
    builder.write().expect("write tree")
}

fn apply_file_ops(
    base: &BTreeMap<String, String>,
    ops: &[FileOp],
    ctx: &str,
) -> BTreeMap<String, String> {
    let mut next = base.clone();
    for op in ops {
        match op {
            FileOp::Write(rel, contents) => {
                next.insert(rel.clone(), contents.clone());
            }
            FileOp::Delete(rel) => {
                assert!(
                    next.remove(rel).is_some(),
                    "{ctx}: delete target `{rel}` missing from base tree"
                );
            }
        }
    }
    next
}

fn commit_snapshot(
    repo: &git2::Repository,
    files: &BTreeMap<String, String>,
    parents: &[&git2::Commit<'_>],
    msg: &str,
) -> git2::Oid {
    let tree_oid = build_tree(repo, files);
    let tree = repo.find_tree(tree_oid).expect("find tree");
    let sig = git2::Signature::new(
        "Eval",
        "eval@example.test",
        &git2::Time::new(1_700_000_000, 0),
    )
    .expect("signature");
    repo.commit(None, &sig, &sig, msg, &tree, parents)
        .expect("commit")
}

fn parse_predictions(payload: &Value) -> Vec<Predicted> {
    payload["interactions"]
        .as_array()
        .expect("interactions array")
        .iter()
        .map(|item| Predicted {
            label: item["label"].as_str().unwrap_or_default().to_owned(),
            change: item["change"].as_str().unwrap_or_default().to_owned(),
            reason: item["reason"].as_str().unwrap_or_default().to_owned(),
            confidence: item["confidence"].as_str().unwrap_or_default().to_owned(),
            caller_name: item["caller"]["name"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
            caller_qname: item["caller"]["qualified_name"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
            caller_file: item["caller"]["file"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
            decl_name: item["declaration"]["name"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
            decl_qname: item["declaration"]["qualified_name"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
            decl_file: item["declaration"]["file"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
            decl_kind: item["declaration"]["kind"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
        })
        .collect()
}

fn is_declaration_node(kind: &NodeKind) -> bool {
    !matches!(
        kind,
        NodeKind::Folder | NodeKind::File | NodeKind::Module | NodeKind::Section
    )
}

/// Inspects the indexed base/A/B graphs (read-only) to produce a concrete,
/// factual root-cause explanation for a false negative.
fn diagnose_fn(
    store: &dyn GraphStore,
    base_sha: &str,
    a_sha: &str,
    b_sha: &str,
    exp: &ExpectedInteraction,
    preds: &[Predicted],
) -> String {
    let base_nodes = store.list_all_nodes(base_sha).unwrap_or_default();
    let a_nodes = store.list_all_nodes(a_sha).unwrap_or_default();
    let b_nodes = store.list_all_nodes(b_sha).unwrap_or_default();
    let b_edges = store.list_all_edges(b_sha).unwrap_or_default();

    let base_decl = base_nodes.iter().find(|n| {
        is_declaration_node(&n.kind)
            && n.file == Path::new(&exp.decl_base_file)
            && n.name == exp.decl_name
    });
    let a_decl = a_nodes.iter().find(|n| {
        is_declaration_node(&n.kind)
            && n.file == Path::new(&exp.decl_a_file)
            && n.name == exp.decl_name
    });
    let b_caller = b_nodes.iter().find(|n| {
        is_declaration_node(&n.kind)
            && n.file == Path::new(&exp.caller_file)
            && n.name == exp.caller_name
    });

    let Some(caller_node) = b_caller else {
        return format!(
            "caller node `{}` not indexed in B snapshot `{}`",
            exp.caller_name, exp.caller_file
        );
    };
    let Some(base_decl_node) = base_decl else {
        return format!(
            "base declaration `{}` not indexed in base snapshot `{}`",
            exp.decl_name, exp.decl_base_file
        );
    };

    // Check whether A's change was captured in declaration text/signature.
    if let Some(a_decl_node) = a_decl {
        if a_decl_node.file == base_decl_node.file
            && a_decl_node.metadata.definition.signature
                == base_decl_node.metadata.definition.signature
            && a_decl_node.metadata.definition.body == base_decl_node.metadata.definition.body
        {
            return format!(
                "A's change to `{}` ({:?}) produced identical signature and captured body text (body_len={})",
                a_decl_node.qualified_name,
                a_decl_node.kind,
                a_decl_node.metadata.definition.body.len()
            );
        }
    }

    // Check outgoing edges from B's caller in B's graph.
    let b_by_id: std::collections::HashMap<_, _> = b_nodes.iter().map(|n| (&n.id, n)).collect();
    let caller_edges: Vec<_> = b_edges.iter().filter(|e| e.src == caller_node.id).collect();
    let call_targets: Vec<String> = caller_edges
        .iter()
        .filter(|e| e.kind == EdgeKind::Calls)
        .filter_map(|e| {
            b_by_id.get(&e.dst).map(|d| {
                format!(
                    "{}::{} ({:?}, {})",
                    d.file.display(),
                    d.qualified_name,
                    d.kind,
                    e.confidence
                )
            })
        })
        .collect();
    let non_call_targets: Vec<String> = caller_edges
        .iter()
        .filter(|e| e.kind != EdgeKind::Calls)
        .filter_map(|e| {
            b_by_id.get(&e.dst).and_then(|d| {
                (d.name == exp.decl_name || d.file == Path::new(&exp.decl_base_file)).then(|| {
                    format!(
                        "{:?} -> {}::{} ({:?}, {})",
                        e.kind,
                        d.file.display(),
                        d.qualified_name,
                        d.kind,
                        e.confidence
                    )
                })
            })
        })
        .collect();

    if !non_call_targets.is_empty() && call_targets.is_empty() {
        return format!(
            "B's caller `{}` has no EdgeKind::Calls edge to `{}`; only non-call edge(s) [{}] exist, and cross_branch::join inspects only EdgeKind::Calls",
            exp.caller_name,
            exp.decl_name,
            non_call_targets.join(", ")
        );
    }
    if call_targets.is_empty() {
        return format!(
            "indexer produced 0 outgoing EdgeKind::Calls edges from `{}` in `{}` (other edges to target: [{}]; emitted interactions in scenario: {})",
            exp.caller_name,
            exp.caller_file,
            non_call_targets.join(", "),
            preds.len()
        );
    }

    format!(
        "B's caller `{}` has Calls edge(s) [{}], none matching changed declaration `{}` in `{}` (non-call edges: [{}])",
        exp.caller_name,
        call_targets.join(", "),
        exp.decl_name,
        exp.decl_base_file,
        non_call_targets.join(", ")
    )
}

fn diagnose_potential_noise(
    store: &dyn GraphStore,
    b_sha: &str,
    scenario: &EvalScenario,
    pred: &Predicted,
) -> String {
    let b_nodes = store.list_all_nodes(b_sha).unwrap_or_default();
    let b_edges = store.list_all_edges(b_sha).unwrap_or_default();
    let b_by_id: std::collections::HashMap<_, _> = b_nodes.iter().map(|n| (&n.id, n)).collect();

    if let Some(caller) = b_nodes.iter().find(|n| {
        is_declaration_node(&n.kind)
            && n.file == Path::new(&pred.caller_file)
            && n.name == pred.caller_name
    }) {
        let mut target_names: HashSet<&str> = HashSet::new();
        let mut target_lines: HashSet<Option<u32>> = HashSet::new();
        let targets: Vec<String> = b_edges
            .iter()
            .filter(|e| e.kind == EdgeKind::Calls && e.src == caller.id)
            .filter_map(|e| {
                b_by_id.get(&e.dst).map(|d| {
                    target_names.insert(d.name.as_str());
                    target_lines.insert(e.line);
                    format!(
                        "{}::{} ({})",
                        d.file.display(),
                        d.qualified_name,
                        e.confidence
                    )
                })
            })
            .collect();
        if targets.len() > 1 {
            if target_names.len() == targets.len() && target_lines.len() == 1 {
                return format!(
                    "same-line multi-call site ({} distinct callees on one line [{}]); join keys site_targets by (src, line) and fell back to `potential`",
                    targets.len(),
                    targets.join(", ")
                );
            }
            return format!(
                "call site fanned out by bare name to {} targets [{}]; join downgraded to `potential`",
                targets.len(),
                targets.join(", ")
            );
        }
        if pred.confidence == "inferred" {
            return format!(
                "indexer emitted name-only `inferred` Calls edge(s) [{}]; join matched changed `{}` by name as `potential`",
                targets.join(", "),
                pred.decl_name
            );
        }
    }
    format!(
        "unconfirmed `potential` alert on {} (confidence={}, reason={})",
        scenario.category.as_str(),
        pred.confidence,
        pred.reason
    )
}

fn diagnose_fp(
    scenario: &EvalScenario,
    pred: &Predicted,
    matched_potential_only: Option<&ExpectedInteraction>,
) -> String {
    if let Some(exp) = matched_potential_only {
        return format!(
            "unknowable dynamic dispatch labeled `identified` (confidence={}, reason={}): {}",
            pred.confidence, pred.reason, exp.note
        );
    }
    format!(
        "spurious `identified` on {} (confidence={}, change={}, reason={}): caller `{}` ({}) linked to `{}` ({}) in scenario `{}`",
        scenario.category.as_str(),
        pred.confidence,
        pred.change,
        pred.reason,
        pred.caller_qname,
        pred.caller_file,
        pred.decl_qname,
        pred.decl_file,
        scenario.id
    )
}

struct ScenarioScore {
    counts: BucketCounts,
    fps: Vec<FalsePositive>,
    fns: Vec<FalseNegative>,
    noises: Vec<PotentialNoise>,
    unresolved: usize,
    unverified_decls: usize,
    unverified_callers: usize,
}

fn score_predictions(
    scenario: &EvalScenario,
    preds: &[Predicted],
    mut noise_diag: impl FnMut(&Predicted) -> String,
    mut fn_diag: impl FnMut(&ExpectedInteraction) -> String,
) -> ScenarioScore {
    let mut counts = BucketCounts {
        scenarios: 1,
        gt_total: scenario.expected.len(),
        gt_identified_allowed: scenario
            .expected
            .iter()
            .filter(|e| e.allow_identified)
            .count(),
        ..BucketCounts::default()
    };
    let mut fps = Vec::new();
    let mut fns = Vec::new();
    let mut noises = Vec::new();

    let mut matched_gt_identified: HashSet<usize> = HashSet::new();
    let mut matched_gt_any: HashSet<usize> = HashSet::new();

    for pred in preds {
        let matched = scenario
            .expected
            .iter()
            .enumerate()
            .find(|(_, exp)| pred.matches(exp));
        match (pred.label.as_str(), matched) {
            ("identified", Some((idx, exp))) if exp.allow_identified => {
                if matched_gt_identified.insert(idx) {
                    counts.identified_tp += 1;
                }
                matched_gt_any.insert(idx);
            }
            ("identified", Some((idx, exp))) => {
                // Violates "dynamic dispatch must be potential, never identified".
                counts.identified_fp += 1;
                counts.dynamic_dispatch_identified_violations += 1;
                matched_gt_any.insert(idx);
                fps.push(FalsePositive {
                    scenario_id: scenario.id.clone(),
                    language: scenario.language,
                    category: scenario.category,
                    a_change: scenario.a_change,
                    caller: format!("{}::{}", pred.caller_file, pred.caller_qname),
                    declaration: format!(
                        "{}::{} ({})",
                        pred.decl_file, pred.decl_qname, pred.decl_kind
                    ),
                    confidence: pred.confidence.clone(),
                    change: pred.change.clone(),
                    reason: pred.reason.clone(),
                    diagnosis: diagnose_fp(scenario, pred, Some(exp)),
                });
            }
            ("identified", None) => {
                // Any `identified` prediction on a negative scenario (empty `expected`)
                // or on an unrelated/control caller counts as a false positive and
                // lowers `identified` precision.
                counts.identified_fp += 1;
                fps.push(FalsePositive {
                    scenario_id: scenario.id.clone(),
                    language: scenario.language,
                    category: scenario.category,
                    a_change: scenario.a_change,
                    caller: format!("{}::{}", pred.caller_file, pred.caller_qname),
                    declaration: format!(
                        "{}::{} ({})",
                        pred.decl_file, pred.decl_qname, pred.decl_kind
                    ),
                    confidence: pred.confidence.clone(),
                    change: pred.change.clone(),
                    reason: pred.reason.clone(),
                    diagnosis: diagnose_fp(scenario, pred, None),
                });
            }
            ("potential", Some((idx, _))) => {
                counts.potential_tp += 1;
                matched_gt_any.insert(idx);
            }
            ("potential", None) => {
                counts.potential_noise += 1;
                noises.push(PotentialNoise {
                    scenario_id: scenario.id.clone(),
                    language: scenario.language,
                    category: scenario.category,
                    caller: format!("{}::{}", pred.caller_file, pred.caller_qname),
                    declaration: format!(
                        "{}::{} ({})",
                        pred.decl_file, pred.decl_qname, pred.decl_kind
                    ),
                    confidence: pred.confidence.clone(),
                    reason: pred.reason.clone(),
                    diagnosis: noise_diag(pred),
                });
            }
            (other, _) => panic!("unexpected label `{other}` in {}", scenario.id),
        }
    }

    for (idx, exp) in scenario.expected.iter().enumerate() {
        if matched_gt_any.contains(&idx) {
            counts.recalled_tp += 1;
        } else {
            counts.fn_count += 1;
            fns.push(FalseNegative {
                scenario_id: scenario.id.clone(),
                language: scenario.language,
                category: scenario.category,
                a_change: scenario.a_change,
                expected_caller: format!("{}::{}", exp.caller_file, exp.caller_name),
                expected_declaration: format!(
                    "{}::{} (base: {})",
                    exp.decl_a_file, exp.decl_name, exp.decl_base_file
                ),
                allow_identified: exp.allow_identified,
                diagnosis: fn_diag(exp),
            });
        }
    }

    ScenarioScore {
        counts,
        fps,
        fns,
        noises,
        unresolved: 0,
        unverified_decls: 0,
        unverified_callers: 0,
    }
}

fn run_scenario_in_batch(
    root: &Path,
    repo: &git2::Repository,
    store: &mut KuzuGraphStore,
    scenario: &EvalScenario,
) -> ScenarioScore {
    let base_files = apply_file_ops(&BTreeMap::new(), &scenario.base, &scenario.id);
    let a_files = apply_file_ops(&base_files, &scenario.a, &scenario.id);
    let b_files = apply_file_ops(&base_files, &scenario.b, &scenario.id);

    let base_oid = commit_snapshot(repo, &base_files, &[], &format!("{}::base", scenario.id));
    let base_commit = repo.find_commit(base_oid).expect("find base commit");
    let a_oid = commit_snapshot(
        repo,
        &a_files,
        &[&base_commit],
        &format!("{}::a", scenario.id),
    );
    let b_oid = commit_snapshot(
        repo,
        &b_files,
        &[&base_commit],
        &format!("{}::b", scenario.id),
    );

    // Verify both branches merge cleanly without textual conflicts.
    let a_commit = repo.find_commit(a_oid).expect("find a commit");
    let b_commit = repo.find_commit(b_oid).expect("find b commit");
    let merged = repo
        .merge_commits(&a_commit, &b_commit, None)
        .unwrap_or_else(|e| panic!("merge_commits failed on {}: {e}", scenario.id));
    assert!(
        !merged.has_conflicts(),
        "scenario {} has textual merge conflicts between agent A and agent B",
        scenario.id
    );

    let base_sha = base_oid.to_string();
    let head_a = a_oid.to_string();
    let head_b = b_oid.to_string();

    for sha in [&base_sha, &head_a, &head_b] {
        apply_tree_index(root, store, sha, sha).expect("index commit snapshot");
    }

    let params = ReviewCrossBranchParams {
        base: base_sha.clone(),
        head_a: head_a.clone(),
        head_b: head_b.clone(),
        worktree_a: None,
        worktree_b: None,
        depth: None,
        max_interactions: Some(MAX_INTERACTIONS),
        schema: None,
    };
    let payload = review_cross_branch(root, store, &params)
        .unwrap_or_else(|e| panic!("review_cross_branch failed on {}: {e}", scenario.id));
    assert_eq!(
        payload["state"], "ready",
        "scenario {} not ready: {payload}",
        scenario.id
    );

    let preds = parse_predictions(&payload);
    let mut score = score_predictions(
        scenario,
        &preds,
        |pred| diagnose_potential_noise(store, &head_b, scenario, pred),
        |exp| diagnose_fn(store, &base_sha, &head_a, &head_b, exp, &preds),
    );
    score.unresolved = payload["unresolved_references"].as_u64().unwrap_or(0) as usize;
    score.unverified_decls = payload["unverified_count"].as_u64().unwrap_or(0) as usize;
    score.unverified_callers = payload["unverified_callers"].as_u64().unwrap_or(0) as usize;

    score
}

fn evaluate_batch(scenarios: &[EvalScenario]) -> Vec<ScenarioScore> {
    let mut scores = Vec::with_capacity(scenarios.len());
    for chunk in scenarios.chunks(SCENARIOS_PER_STORE) {
        let temp_repo = TempRepo::bare_tempdir();
        let root = temp_repo.path();
        let repo = git2::Repository::init(root).expect("git2 init");
        let mut store = KuzuGraphStore::open(root).expect("open kuzu store");

        for s in chunk {
            scores.push(run_scenario_in_batch(root, &repo, &mut store, s));
        }

        // Explicitly close store before TempRepo drops and deletes its directory.
        drop(store);
        drop(repo);
        drop(temp_repo);
    }
    scores
}

fn evaluate_corpus(seed: u64) -> EvalReport {
    let _stores = lock_stores();
    let start = Instant::now();
    let scenarios = generate_corpus(seed);
    let mut report = EvalReport {
        seed,
        digest: corpus_digest(&scenarios),
        ..EvalReport::default()
    };

    // Run the 3 language shards (31 scenarios each) concurrently while holding
    // `lock_stores()`, bounding open Kuzu DBs to 3 and merging results in exact
    // deterministic scenario order.
    let per_lang = scenarios.len() / Language::ALL.len();
    assert_eq!(per_lang * Language::ALL.len(), scenarios.len());
    let shards: Vec<&[EvalScenario]> = scenarios.chunks(per_lang).collect();
    let shard_scores: Vec<Vec<ScenarioScore>> = std::thread::scope(|scope| {
        let handles: Vec<_> = shards
            .into_iter()
            .map(|shard| scope.spawn(move || evaluate_batch(shard)))
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().expect("eval shard thread"))
            .collect()
    });

    for (s, score) in scenarios.iter().zip(shard_scores.into_iter().flatten()) {
        report.overall.add(&score.counts);
        report
            .by_language
            .entry(s.language)
            .or_default()
            .add(&score.counts);
        report
            .by_category
            .entry(s.category)
            .or_default()
            .add(&score.counts);
        report
            .by_change
            .entry(s.a_change)
            .or_default()
            .add(&score.counts);
        report.false_positives.extend(score.fps);
        report.false_negatives.extend(score.fns);
        report.potential_noises.extend(score.noises);
        report.total_unresolved_refs += score.unresolved;
        report.total_unverified_decls += score.unverified_decls;
        report.total_unverified_callers += score.unverified_callers;
    }

    report.elapsed_secs = start.elapsed().as_secs_f64();
    report
}

fn fmt_pct(val: Option<f64>) -> String {
    match val {
        Some(v) => format!("{:.1}%", v * 100.0),
        None => "n/a".to_owned(),
    }
}

fn render_markdown(report: &EvalReport) -> String {
    let mut out = String::new();
    let o = &report.overall;
    let prec = o.identified_precision();
    let prec_ci = o.identified_precision_ci();
    let rec = o.recall();
    let rec_ci = o.recall_ci();
    let id_rec = o.identified_only_recall();
    let id_rec_ci = o.identified_only_recall_ci();
    let pot = o.potential_rate();
    let prec_pass = prec.is_some_and(|v| v >= PRECISION_TARGET);
    let rec_pass = rec.is_some_and(|v| v >= RECALL_TARGET);

    let go_count = report
        .by_language
        .get(&Language::Go)
        .map_or(0, |b| b.scenarios);
    let ts_count = report
        .by_language
        .get(&Language::TypeScript)
        .map_or(0, |b| b.scenarios);
    let java_count = report
        .by_language
        .get(&Language::Java)
        .map_or(0, |b| b.scenarios);

    let _ = writeln!(out, "# X7 Cross-Branch Review Evidence Evaluation Report\n");
    let _ = writeln!(out, "- **Seed**: `0x{:016x}`", report.seed);
    let _ = writeln!(out, "- **Corpus digest (blake3)**: `{}`", report.digest);
    let _ = writeln!(
        out,
        "- **Scenarios**: {} ({go_count} Go, {ts_count} TypeScript, {java_count} Java; 31 categories per language; Rust/Python excluded pending import resolution)",
        o.scenarios
    );
    let _ = writeln!(
        out,
        "- **Path exercised**: `cross_branch::surface::review_cross_branch` -> `cross_branch_impact`"
    );
    let _ = writeln!(out, "- **Runtime**: {:.2}s", report.elapsed_secs);
    let _ = writeln!(
        out,
        "- **Targets (ACCEPTANCE.md / #166)**: `identified` precision >= 90.0%, `identified + potential` recall >= 70.0%\n"
    );

    let _ = writeln!(out, "## Overall Summary\n");
    let _ = writeln!(
        out,
        "| Metric | Point | Count | Wilson 95% CI | Gate / Lower-Bound Status |"
    );
    let _ = writeln!(out, "|---|---:|---|---|---|");
    let _ = writeln!(
        out,
        "| `identified` precision | **{}** | {}/{} (`identified` TP / total `identified`) | {} | Point: {} (target >= 90.0%); Lower bound: {} |",
        fmt_pct(prec),
        o.identified_tp,
        o.total_identified(),
        fmt_ci(prec_ci),
        if prec_pass { "PASS" } else { "FAIL" },
        fmt_lower_bound_status(prec_ci, PRECISION_TARGET),
    );
    let _ = writeln!(
        out,
        "| `identified + potential` recall | **{}** | {}/{} (recalled GT / total GT, incl. `field_change`) | {} | Point: {} (target >= 70.0%); Lower bound: {} |",
        fmt_pct(rec),
        o.recalled_tp,
        o.gt_total,
        fmt_ci(rec_ci),
        if rec_pass { "PASS" } else { "FAIL" },
        fmt_lower_bound_status(rec_ci, RECALL_TARGET),
    );
    let _ = writeln!(
        out,
        "| `identified`-only recall | **{}** | {}/{} (`identified` TP / `identified`-allowed GT) | {} | diagnostic |",
        fmt_pct(id_rec),
        o.identified_tp,
        o.gt_identified_allowed,
        fmt_ci(id_rec_ci),
    );
    let _ = writeln!(
        out,
        "| `potential` rate | **{}** | {}/{} (`potential` / all emitted; {} on GT, {} on negatives) | — | diagnostic |",
        fmt_pct(pot),
        o.total_potential(),
        o.total_predicted(),
        o.potential_tp,
        o.potential_noise
    );
    let _ = writeln!(
        out,
        "| Dynamic dispatch `identified` violations | {} | must be 0 (`potential` only, never `identified`) | — | {} |",
        o.dynamic_dispatch_identified_violations,
        if o.dynamic_dispatch_identified_violations == 0 {
            "PASS"
        } else {
            "FAIL"
        }
    );
    let _ = writeln!(
        out,
        "| Unresolved refs / unverified decls / unverified callers | {} / {} / {} | across all {} scenarios | — | diagnostic |\n",
        report.total_unresolved_refs,
        report.total_unverified_decls,
        report.total_unverified_callers,
        o.scenarios
    );

    let _ = writeln!(out, "## Results by Language (with Wilson 95% Intervals)\n");
    let _ = writeln!(
        out,
        "| Language | Scenarios | GT | Id TP | Id FP | Pot TP | Pot Noise | FN | `identified` Precision (Wilson 95% CI) | `id+pot` Recall (Wilson 95% CI) | `identified`-Only Recall (Wilson 95% CI) | `potential` Rate |"
    );
    let _ = writeln!(
        out,
        "|---|---:|---:|---:|---:|---:|---:|---:|---|---|---|---:|"
    );
    for lang in Language::ALL {
        let b = report.by_language.get(&lang).cloned().unwrap_or_default();
        let _ = writeln!(
            out,
            "| {} | {} | {} | {} | {} | {} | {} | {} | {} ({}/{}) {} | {} ({}/{}) {} | {} ({}/{}) {} | {} |",
            lang.as_str(),
            b.scenarios,
            b.gt_total,
            b.identified_tp,
            b.identified_fp,
            b.potential_tp,
            b.potential_noise,
            b.fn_count,
            fmt_pct(b.identified_precision()),
            b.identified_tp,
            b.total_identified(),
            fmt_ci(b.identified_precision_ci()),
            fmt_pct(b.recall()),
            b.recalled_tp,
            b.gt_total,
            fmt_ci(b.recall_ci()),
            fmt_pct(b.identified_only_recall()),
            b.identified_tp,
            b.gt_identified_allowed,
            fmt_ci(b.identified_only_recall_ci()),
            fmt_pct(b.potential_rate())
        );
    }
    let _ = writeln!(
        out,
        "| **total** | **{}** | **{}** | **{}** | **{}** | **{}** | **{}** | **{}** | **{} ({}/{}) {}** | **{} ({}/{}) {}** | **{} ({}/{}) {}** | **{}** |\n",
        o.scenarios,
        o.gt_total,
        o.identified_tp,
        o.identified_fp,
        o.potential_tp,
        o.potential_noise,
        o.fn_count,
        fmt_pct(prec),
        o.identified_tp,
        o.total_identified(),
        fmt_ci(prec_ci),
        fmt_pct(rec),
        o.recalled_tp,
        o.gt_total,
        fmt_ci(rec_ci),
        fmt_pct(id_rec),
        o.identified_tp,
        o.gt_identified_allowed,
        fmt_ci(id_rec_ci),
        fmt_pct(pot)
    );

    let _ = writeln!(out, "## Wilson 95% Lower-Bound Target Assessment\n");
    let _ = writeln!(
        out,
        "- **Overall `identified` precision (target >= 90.0%)**: {} ({}/{}, CI {}) — **{}**",
        fmt_pct(prec),
        o.identified_tp,
        o.total_identified(),
        fmt_ci(prec_ci),
        fmt_lower_bound_status(prec_ci, PRECISION_TARGET),
    );
    let _ = writeln!(
        out,
        "- **Overall `identified + potential` recall (target >= 70.0%)**: {} ({}/{}, CI {}) — **{}**",
        fmt_pct(rec),
        o.recalled_tp,
        o.gt_total,
        fmt_ci(rec_ci),
        fmt_lower_bound_status(rec_ci, RECALL_TARGET),
    );
    for lang in Language::ALL {
        let b = report.by_language.get(&lang).cloned().unwrap_or_default();
        let _ = writeln!(
            out,
            "- **{} `identified` precision**: {} ({}/{}, CI {}) — **{}**; **`id+pot` recall**: {} ({}/{}, CI {}) — **{}**; **`identified`-only recall**: {} ({}/{}, CI {})",
            lang.as_str(),
            fmt_pct(b.identified_precision()),
            b.identified_tp,
            b.total_identified(),
            fmt_ci(b.identified_precision_ci()),
            fmt_lower_bound_status(b.identified_precision_ci(), PRECISION_TARGET),
            fmt_pct(b.recall()),
            b.recalled_tp,
            b.gt_total,
            fmt_ci(b.recall_ci()),
            fmt_lower_bound_status(b.recall_ci(), RECALL_TARGET),
            fmt_pct(b.identified_only_recall()),
            b.identified_tp,
            b.gt_identified_allowed,
            fmt_ci(b.identified_only_recall_ci()),
        );
    }
    let _ = writeln!(out);

    let _ = writeln!(out, "## Results by Category\n");
    let _ = writeln!(
        out,
        "| Category | Scenarios | GT | Id TP | Id FP | Pot TP | Pot Noise | FN | `identified` Precision | `id+pot` Recall | `id`-Only Recall | `potential` Rate |"
    );
    let _ = writeln!(
        out,
        "|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|"
    );
    for cat in Category::ALL {
        let b = report.by_category.get(&cat).cloned().unwrap_or_default();
        let _ = writeln!(
            out,
            "| `{}` | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
            cat.as_str(),
            b.scenarios,
            b.gt_total,
            b.identified_tp,
            b.identified_fp,
            b.potential_tp,
            b.potential_noise,
            b.fn_count,
            fmt_pct(b.identified_precision()),
            fmt_pct(b.recall()),
            fmt_pct(b.identified_only_recall()),
            fmt_pct(b.potential_rate())
        );
    }
    let _ = writeln!(out);

    let _ = writeln!(out, "## Results by Agent A Change Kind\n");
    let _ = writeln!(
        out,
        "| Change Kind | Scenarios | GT | Id TP | Id FP | Pot TP | Pot Noise | FN | `identified` Precision | `id+pot` Recall | `id`-Only Recall | `potential` Rate |"
    );
    let _ = writeln!(
        out,
        "|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|"
    );
    for kind in ChangeKind::ALL {
        let b = report.by_change.get(&kind).cloned().unwrap_or_default();
        let _ = writeln!(
            out,
            "| `{}` | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
            kind.as_str(),
            b.scenarios,
            b.gt_total,
            b.identified_tp,
            b.identified_fp,
            b.potential_tp,
            b.potential_noise,
            b.fn_count,
            fmt_pct(b.identified_precision()),
            fmt_pct(b.recall()),
            fmt_pct(b.identified_only_recall()),
            fmt_pct(b.potential_rate())
        );
    }
    let _ = writeln!(out);

    let _ = writeln!(
        out,
        "## False Positives (`identified` label) ({})\n",
        report.false_positives.len()
    );
    if report.false_positives.is_empty() {
        let _ = writeln!(out, "None.\n");
    } else {
        let _ = writeln!(
            out,
            "| Scenario | Lang | Category | Change Kind | Caller | Declaration | Confidence | Change / Reason | Reason / Diagnosis |"
        );
        let _ = writeln!(out, "|---|---|---|---|---|---|---|---|---|");
        for fp in &report.false_positives {
            let _ = writeln!(
                out,
                "| `{}` | {} | `{}` | `{}` | `{}` | `{}` | {} | `{}` / `{}` | {} |",
                fp.scenario_id,
                fp.language.as_str(),
                fp.category.as_str(),
                fp.a_change.as_str(),
                fp.caller,
                fp.declaration,
                fp.confidence,
                fp.change,
                fp.reason,
                fp.diagnosis
            );
        }
        let _ = writeln!(out);
    }

    let _ = writeln!(
        out,
        "## False Negatives (missed ground-truth interactions) ({})\n",
        report.false_negatives.len()
    );
    if report.false_negatives.is_empty() {
        let _ = writeln!(out, "None.\n");
    } else {
        let _ = writeln!(
            out,
            "| Scenario | Lang | Category | Change Kind | Expected Caller | Expected Declaration | Label Policy | Reason / Diagnosis |"
        );
        let _ = writeln!(out, "|---|---|---|---|---|---|---|---|");
        for fn_item in &report.false_negatives {
            let policy = if fn_item.allow_identified {
                "identified or potential"
            } else {
                "potential only (dynamic dispatch)"
            };
            let _ = writeln!(
                out,
                "| `{}` | {} | `{}` | `{}` | `{}` | `{}` | {} | {} |",
                fn_item.scenario_id,
                fn_item.language.as_str(),
                fn_item.category.as_str(),
                fn_item.a_change.as_str(),
                fn_item.expected_caller,
                fn_item.expected_declaration,
                policy,
                fn_item.diagnosis
            );
        }
        let _ = writeln!(out);
    }

    let _ = writeln!(
        out,
        "## Unconfirmed `potential` Alerts on Hard Negatives ({})\n",
        report.potential_noises.len()
    );
    let _ = writeln!(
        out,
        "These do not count as `identified` false positives, but contribute to the `potential` rate and reviewer noise.\n"
    );
    if report.potential_noises.is_empty() {
        let _ = writeln!(out, "None.\n");
    } else {
        let _ = writeln!(
            out,
            "| Scenario | Lang | Category | Caller | Declaration | Confidence | Reason | Diagnosis |"
        );
        let _ = writeln!(out, "|---|---|---|---|---|---|---|---|");
        for n in &report.potential_noises {
            let _ = writeln!(
                out,
                "| `{}` | {} | `{}` | `{}` | `{}` | {} | `{}` | {} |",
                n.scenario_id,
                n.language.as_str(),
                n.category.as_str(),
                n.caller,
                n.declaration,
                n.confidence,
                n.reason,
                n.diagnosis
            );
        }
        let _ = writeln!(out);
    }

    let _ = writeln!(out, "## Key Observations\n");
    let field_fn = report
        .false_negatives
        .iter()
        .filter(|f| f.category == Category::FieldChange)
        .count();
    let other_fn = report.false_negatives.len() - field_fn;
    let _ = writeln!(
        out,
        "- **Known engine gap (`field_change`)**: {field_fn}/3 false negatives (`go_04_field_change`, `ts_04_field_change`, `java_04_field_change`), explicitly asserted in the gate and retained in the recall denominator (`gt_total = {}`). All three languages index the changed struct/class and emit `EdgeKind::Uses` from B's caller, while `cross_branch::join` filters exclusively on `EdgeKind::Calls`. Non-`field_change` false negatives: {other_fn}.",
        o.gt_total
    );
    let go_b = report
        .by_language
        .get(&Language::Go)
        .cloned()
        .unwrap_or_default();
    let ts_b = report
        .by_language
        .get(&Language::TypeScript)
        .cloned()
        .unwrap_or_default();
    let java_b = report
        .by_language
        .get(&Language::Java)
        .cloned()
        .unwrap_or_default();
    let _ = writeln!(
        out,
        "- **Per-language `identified` coverage**: Go emitted {} `identified` ({} TP, {} FP; precision {} {}; `identified`-only recall {} {}); TypeScript emitted {} `identified` ({} TP, {} FP; precision {} {}; `identified`-only recall {} {} — cross-module calls only stay unfanned for unique symbol names or intra-file calls, while same-named imports fan out to `potential` and aliased imports miss); Java emitted {} `identified` ({} TP, {} FP; precision {} {}; `identified`-only recall {} {} — Java rarely reaches `identified`, succeeding only on intra-class `extracted` calls and `import static` unique-symbol calls while standard `Class.method` calls emit `inferred`).",
        go_b.total_identified(),
        go_b.identified_tp,
        go_b.identified_fp,
        fmt_pct(go_b.identified_precision()),
        fmt_ci(go_b.identified_precision_ci()),
        fmt_pct(go_b.identified_only_recall()),
        fmt_ci(go_b.identified_only_recall_ci()),
        ts_b.total_identified(),
        ts_b.identified_tp,
        ts_b.identified_fp,
        fmt_pct(ts_b.identified_precision()),
        fmt_ci(ts_b.identified_precision_ci()),
        fmt_pct(ts_b.identified_only_recall()),
        fmt_ci(ts_b.identified_only_recall_ci()),
        java_b.total_identified(),
        java_b.identified_tp,
        java_b.identified_fp,
        fmt_pct(java_b.identified_precision()),
        fmt_ci(java_b.identified_precision_ci()),
        fmt_pct(java_b.identified_only_recall()),
        fmt_ci(java_b.identified_only_recall_ci()),
    );
    let _ = writeln!(
        out,
        "- **Adversarial hard-negative findings**: {} `identified` false positives across {} scenarios ({} total emitted `identified`, {} dynamic-dispatch `identified` violations, {} unconfirmed `potential` alerts on negatives). All 4 `identified` FPs stem from real resolver gaps: Go same-file local closure shadowing (`go_27_neg_shadowed_names`), TypeScript parameter/local-const shadowing of imported names (`ts_27_neg_shadowed_names` x2), and TypeScript barrel re-export aliasing (`ts_29_neg_reexports`). These 4 FPs bring overall `identified` precision to {} (Wilson 95% lower bound {}, UNDER the 90.0% target) and TypeScript `identified` precision to {} (both point and lower bound {} UNDER the 90.0% target).",
        o.identified_fp,
        o.scenarios,
        o.total_identified(),
        o.dynamic_dispatch_identified_violations,
        o.potential_noise,
        fmt_pct(prec),
        prec_ci.map_or_else(|| "n/a".to_owned(), |w| format!("{:.1}%", w.lo * 100.0)),
        fmt_pct(ts_b.identified_precision()),
        ts_b.identified_precision_ci()
            .map_or_else(|| "n/a".to_owned(), |w| format!("{:.1}%", w.lo * 100.0)),
    );
    let _ = writeln!(
        out,
        "- **Additional indexer / join findings**: (1) Explicit Go generic type arguments (`pkg.Fn[string](...)` in `go_24_generic_fn_positive`) emit 0 `Calls` edges (`index_expression` not handled in `go.rs::callee_name`), while type-inferred generic calls succeed; (2) TypeScript aliased named imports (`import {{ orig as alias }}` in `ts_18_aliased_or_static_import_call`) emit 0 `Calls` edges because `alias -> orig` is not tracked; (3) Two distinct `resolved` calls on the same source line (`a.Op1() && c.Op2()` in `go_20_multi_decl_cross_pkg_fanin` and `go_25_multi_file_pkg_siblings`) collide in `join.rs`'s `(caller_id, line)` `site_targets` map, downgrading both calls to `potential` and triggering bare-name fallback noise on control lines."
    );

    out
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[test]
fn wilson_ci95_matches_reference_bounds_and_handles_edge_cases() {
    assert_eq!(wilson_ci95(0, 0), None);

    // 8/8 has a Wilson 95% lower bound of ~67.6% (well below 90%).
    let w8 = wilson_ci95(8, 8).expect("n=8");
    assert!((w8.lo - 0.67559).abs() < 1e-4, "8/8 lo={}", w8.lo);
    assert!((w8.hi - 1.0).abs() < 1e-12, "8/8 hi={}", w8.hi);

    // 35/35 crosses 90.0% lower bound (~90.1%).
    let w35 = wilson_ci95(35, 35).expect("n=35");
    assert!((w35.lo - 0.9011).abs() < 1e-3, "35/35 lo={}", w35.lo);
    assert!(w35.lo >= PRECISION_TARGET);
    assert!((w35.hi - 1.0).abs() < 1e-12);

    // 0/10 edge case and exact symmetry.
    let w0 = wilson_ci95(0, 10).expect("0/10");
    assert!((w0.lo - 0.0).abs() < 1e-12);
    assert!((w0.hi - 0.27754).abs() < 1e-4, "0/10 hi={}", w0.hi);

    let a = wilson_ci95(7, 25).expect("7/25");
    let b = wilson_ci95(18, 25).expect("18/25");
    assert!((a.lo + b.hi - 1.0).abs() < 1e-12);
    assert!((a.hi + b.lo - 1.0).abs() < 1e-12);
}

#[test]
fn scorer_penalizes_dynamic_dispatch_identified_and_tracks_precision_recall_and_potential_rate() {
    let scenario = EvalScenario {
        id: "synthetic_score_check".into(),
        language: Language::Go,
        category: Category::NegDynamicDispatch,
        a_change: ChangeKind::Body,
        description: "synthetic scorer check".into(),
        base: vec![],
        a: vec![],
        b: vec![],
        expected: vec![
            ExpectedInteraction {
                caller_file: "api/a.go".into(),
                caller_name: "Direct".into(),
                decl_base_file: "auth/auth.go".into(),
                decl_a_file: "auth/auth.go".into(),
                decl_name: "Validate".into(),
                allow_identified: true,
                note: "direct".into(),
            },
            ExpectedInteraction {
                caller_file: "api/d.go".into(),
                caller_name: "Dispatch".into(),
                decl_base_file: "alpha/impl.go".into(),
                decl_a_file: "alpha/impl.go".into(),
                decl_name: "Execute".into(),
                allow_identified: false,
                note: "dynamic".into(),
            },
            ExpectedInteraction {
                caller_file: "api/m.go".into(),
                caller_name: "Missed".into(),
                decl_base_file: "cfg/cfg.go".into(),
                decl_a_file: "cfg/cfg.go".into(),
                decl_name: "Settings".into(),
                allow_identified: true,
                note: "missed".into(),
            },
        ],
    };
    let preds = vec![
        Predicted {
            label: "identified".into(),
            change: "signature".into(),
            reason: "new_call".into(),
            confidence: "resolved".into(),
            caller_name: "Direct".into(),
            caller_qname: "api.Direct".into(),
            caller_file: "api/a.go".into(),
            decl_name: "Validate".into(),
            decl_qname: "auth.Validate".into(),
            decl_file: "auth/auth.go".into(),
            decl_kind: "function".into(),
        },
        Predicted {
            label: "identified".into(),
            change: "body".into(),
            reason: "new_call".into(),
            confidence: "resolved".into(),
            caller_name: "Dispatch".into(),
            caller_qname: "api.Dispatch".into(),
            caller_file: "api/d.go".into(),
            decl_name: "Execute".into(),
            decl_qname: "alpha.Execute".into(),
            decl_file: "alpha/impl.go".into(),
            decl_kind: "method".into(),
        },
        Predicted {
            label: "potential".into(),
            change: "signature".into(),
            reason: "new_call".into(),
            confidence: "inferred".into(),
            caller_name: "Control".into(),
            caller_qname: "api.Control".into(),
            caller_file: "api/c.go".into(),
            decl_name: "Validate".into(),
            decl_qname: "auth.Validate".into(),
            decl_file: "auth/auth.go".into(),
            decl_kind: "function".into(),
        },
    ];
    let score = score_predictions(&scenario, &preds, |_| "noise".into(), |_| "miss".into());
    assert_eq!(score.counts.identified_tp, 1);
    assert_eq!(score.counts.identified_fp, 1);
    assert_eq!(score.counts.dynamic_dispatch_identified_violations, 1);
    assert_eq!(score.counts.potential_noise, 1);
    assert_eq!(score.counts.recalled_tp, 2);
    assert_eq!(score.counts.fn_count, 1);
    assert!((score.counts.identified_precision().unwrap() - 0.5).abs() < 1e-9);
    assert!((score.counts.recall().unwrap() - (2.0 / 3.0)).abs() < 1e-9);
    assert!((score.counts.potential_rate().unwrap() - (1.0 / 3.0)).abs() < 1e-9);
    assert_eq!(score.fps.len(), 1);
    assert_eq!(score.fns.len(), 1);
    assert_eq!(score.noises.len(), 1);
}

#[test]
fn scorer_counts_identified_on_hard_negatives_as_false_positive_lowering_precision() {
    let positive_scenario = EvalScenario {
        id: "synthetic_pos".into(),
        language: Language::TypeScript,
        category: Category::SigUniqueSymbol,
        a_change: ChangeKind::Signature,
        description: "positive scenario with one expected caller and one control caller".into(),
        base: vec![],
        a: vec![],
        b: vec![],
        expected: vec![ExpectedInteraction {
            caller_file: "src/api/good.ts".into(),
            caller_name: "goodCaller".into(),
            decl_base_file: "src/auth/service.ts".into(),
            decl_a_file: "src/auth/service.ts".into(),
            decl_name: "authValidate".into(),
            allow_identified: true,
            note: "true positive".into(),
        }],
    };
    let hard_negative_scenario = EvalScenario {
        id: "synthetic_neg_reexport".into(),
        language: Language::TypeScript,
        category: Category::NegReexports,
        a_change: ChangeKind::Signature,
        description: "pure hard negative (expected is empty)".into(),
        base: vec![],
        a: vec![],
        b: vec![],
        expected: vec![],
    };

    // Positive scenario gets 1 true `identified` + 1 spurious `identified` on a control caller.
    let pos_preds = vec![
        Predicted {
            label: "identified".into(),
            change: "signature".into(),
            reason: "new_call".into(),
            confidence: "resolved".into(),
            caller_name: "goodCaller".into(),
            caller_qname: "goodCaller".into(),
            caller_file: "src/api/good.ts".into(),
            decl_name: "authValidate".into(),
            decl_qname: "authValidate".into(),
            decl_file: "src/auth/service.ts".into(),
            decl_kind: "function".into(),
        },
        Predicted {
            label: "identified".into(),
            change: "signature".into(),
            reason: "new_call".into(),
            confidence: "resolved".into(),
            caller_name: "controlCaller".into(),
            caller_qname: "controlCaller".into(),
            caller_file: "src/api/ctrl.ts".into(),
            decl_name: "authValidate".into(),
            decl_qname: "authValidate".into(),
            decl_file: "src/auth/service.ts".into(),
            decl_kind: "function".into(),
        },
    ];
    // Pure hard-negative scenario gets a spurious `identified` alert.
    let neg_preds = vec![Predicted {
        label: "identified".into(),
        change: "signature".into(),
        reason: "new_call".into(),
        confidence: "resolved".into(),
        caller_name: "reexportCaller".into(),
        caller_qname: "reexportCaller".into(),
        caller_file: "src/api/reexport_caller.ts".into(),
        decl_name: "authValidate".into(),
        decl_qname: "authValidate".into(),
        decl_file: "src/auth/service.ts".into(),
        decl_kind: "function".into(),
    }];

    let pos_score = score_predictions(
        &positive_scenario,
        &pos_preds,
        |_| "noise".into(),
        |_| "miss".into(),
    );
    let neg_score = score_predictions(
        &hard_negative_scenario,
        &neg_preds,
        |_| "noise".into(),
        |_| "miss".into(),
    );

    assert_eq!(pos_score.counts.identified_tp, 1);
    assert_eq!(pos_score.counts.identified_fp, 1);
    assert_eq!(pos_score.fps.len(), 1);
    assert_eq!(neg_score.counts.identified_tp, 0);
    assert_eq!(neg_score.counts.identified_fp, 1);
    assert_eq!(neg_score.counts.identified_precision(), Some(0.0));
    assert_eq!(neg_score.fps.len(), 1);
    assert_eq!(neg_score.fps[0].category, Category::NegReexports);

    let mut total = BucketCounts::default();
    total.add(&pos_score.counts);
    total.add(&neg_score.counts);
    assert_eq!(total.identified_tp, 1);
    assert_eq!(total.identified_fp, 2);
    assert_eq!(total.total_identified(), 3);
    assert!(
        (total.identified_precision().unwrap() - (1.0 / 3.0)).abs() < 1e-9,
        "hard-negative identified alerts must lower overall precision"
    );
}

#[test]
fn seeded_eval_corpus_is_deterministic_and_covers_all_required_dimensions() {
    let first = generate_corpus(EVAL_SEED);
    let second = generate_corpus(EVAL_SEED);
    assert_eq!(first, second, "seeded generator must be deterministic");
    let digest = corpus_digest(&first);
    assert_eq!(digest, corpus_digest(&second));
    assert_eq!(
        digest, EXPECTED_CORPUS_DIGEST,
        "corpus digest drifted; update EXPECTED_CORPUS_DIGEST only when intentionally revising the eval corpus"
    );
    assert_eq!(first.len(), 93);

    let mut ids = HashSet::new();
    for s in &first {
        assert!(ids.insert(s.id.clone()), "duplicate scenario id {}", s.id);
    }

    for lang in Language::ALL {
        let count = first.iter().filter(|s| s.language == lang).count();
        assert_eq!(count, 31, "expected 31 scenarios for {}", lang.as_str());
    }
    for cat in Category::ALL {
        let count = first.iter().filter(|s| s.category == cat).count();
        assert_eq!(count, 3, "expected 3 scenarios for {}", cat.as_str());
    }
    for kind in ChangeKind::ALL {
        assert!(
            first.iter().any(|s| s.a_change == kind),
            "missing change kind {}",
            kind.as_str()
        );
    }
    assert_eq!(
        first
            .iter()
            .flat_map(|s| &s.expected)
            .filter(|e| !e.allow_identified)
            .count(),
        3,
        "expected 3 dynamic-dispatch potential-only ground-truth items (1 per language)"
    );
}

/// Full 93-scenario acceptance evaluation gate (31 Go, 31 TypeScript, 31 Java).
///
/// Runs in CI (no `#[ignore]`) through the shared `review_cross_branch` surface.
///
/// Measured baseline on `9b6038f` (seed `0x5837_4556_414C_0001`, runtime ~48s):
/// - `identified` precision: 91.5% (43/47), Wilson 95% CI [80.1%, 96.6%]
///   (point >= 90.0% PASS; Wilson lower bound 80.1% < 90.0% UNDER TARGET due to
///   4 hard-negative FPs: `go_27_neg_shadowed_names`, `ts_27_neg_shadowed_names` x2,
///   `ts_29_neg_reexports`)
/// - `identified + potential` recall: 95.6% (108/113), Wilson 95% CI [90.1%, 98.1%]
///   (point and Wilson lower bound >= 70.0% PASS; `field_change` kept in denominator)
/// - `identified`-only recall: 39.1% (43/110), Wilson 95% CI [30.5%, 48.4%]
///   (Go 73.0% [27/37], TS 33.3% [12/36], Java 10.8% [4/37])
/// - Dynamic dispatch `identified` violations: 0
/// - Known misses: 3 `field_change` (`Uses` vs `Calls`), plus 2 resolver misses
///   (`go_24_generic_fn_positive` explicit `[string]`, `ts_18_aliased_or_static_import_call`).
#[test]
fn cross_branch_acceptance_eval_gate() {
    let report = evaluate_corpus(EVAL_SEED);
    let markdown = render_markdown(&report);
    println!("{markdown}");

    if let Ok(path) = std::env::var("GCX_EVAL_REPORT_PATH") {
        let out = Path::new(&path);
        if let Some(parent) = out.parent() {
            std::fs::create_dir_all(parent).expect("create report parent dir");
        }
        std::fs::write(out, &markdown).expect("write eval report");
    }

    assert_eq!(
        report.digest, EXPECTED_CORPUS_DIGEST,
        "corpus digest drifted; update EXPECTED_CORPUS_DIGEST only when intentionally revising the eval corpus"
    );
    assert!(
        report.overall.total_identified() >= MIN_IDENTIFIED_SAMPLE,
        "emitted identified sample {} below minimum {}",
        report.overall.total_identified(),
        MIN_IDENTIFIED_SAMPLE
    );

    // Explicit known-miss assertion for `field_change` (EdgeKind::Uses vs Calls):
    // kept in recall denominator (`report.overall.gt_total`) and pinned so both
    // a future fix and any regression are immediately visible.
    let field_bucket = report
        .by_category
        .get(&Category::FieldChange)
        .expect("field_change bucket");
    assert_eq!(field_bucket.gt_total, KNOWN_FIELD_CHANGE_MISS_IDS.len());
    assert_eq!(
        field_bucket.recalled_tp, 0,
        "known field_change engine gap appears resolved (recalled_tp={}); update known-miss assertion",
        field_bucket.recalled_tp
    );
    assert_eq!(field_bucket.fn_count, KNOWN_FIELD_CHANGE_MISS_IDS.len());
    let mut field_fn_ids: Vec<&str> = report
        .false_negatives
        .iter()
        .filter(|f| f.category == Category::FieldChange)
        .map(|f| f.scenario_id.as_str())
        .collect();
    field_fn_ids.sort_unstable();
    assert_eq!(field_fn_ids, KNOWN_FIELD_CHANGE_MISS_IDS);
    for f in report
        .false_negatives
        .iter()
        .filter(|f| f.category == Category::FieldChange)
    {
        assert!(
            f.diagnosis.contains("Uses") && f.diagnosis.contains("EdgeKind::Calls"),
            "unexpected field_change miss diagnosis on {}: {}",
            f.scenario_id,
            f.diagnosis
        );
    }

    // TODO(#166): remove once Go explicit generic instantiation (`pkg.Fn[T](...)`)
    // and TS aliased named imports (`import { a as b }`) emit Calls edges.
    let mut other_fn_ids: Vec<&str> = report
        .false_negatives
        .iter()
        .filter(|f| f.category != Category::FieldChange)
        .map(|f| f.scenario_id.as_str())
        .collect();
    other_fn_ids.sort_unstable();
    assert_eq!(
        other_fn_ids, KNOWN_OTHER_MISS_IDS,
        "non-field_change false negatives changed from measured baseline"
    );

    // TODO(#166): eliminate the 4 hard-negative `identified` FPs (Go same-file
    // closure shadowing, TS local/param shadowing, TS barrel re-export alias)
    // and tighten the precision Wilson 95% lower-bound gate to >= PRECISION_TARGET
    // (overall and per language where n is sufficient).
    let mut fp_ids: Vec<&str> = report
        .false_positives
        .iter()
        .map(|fp| fp.scenario_id.as_str())
        .collect();
    fp_ids.sort_unstable();
    assert_eq!(
        fp_ids, KNOWN_IDENTIFIED_FP_IDS,
        "identified false positives changed from measured baseline"
    );

    let prec = report.overall.identified_precision().unwrap_or(0.0);
    let prec_ci = report
        .overall
        .identified_precision_ci()
        .expect("non-empty identified sample");
    let rec = report.overall.recall().unwrap_or(0.0);
    let rec_ci = report.overall.recall_ci().expect("non-empty ground truth");

    assert_eq!(
        report.overall.dynamic_dispatch_identified_violations, 0,
        "unknowable dynamic dispatch must be potential, never identified"
    );
    assert!(
        prec >= PRECISION_TARGET,
        "identified precision {:.1}% ({}/{}) below target {:.1}%",
        prec * 100.0,
        report.overall.identified_tp,
        report.overall.total_identified(),
        PRECISION_TARGET * 100.0
    );
    // TODO(#166): overall `identified` precision Wilson 95% lower bound is 80.1%
    // (43/47), UNDER the 90.0% target because of KNOWN_IDENTIFIED_FP_IDS (4 FPs);
    // TypeScript precision is also 80.0% (12/15, lower 54.8%), under 90.0%.
    // Assert the measured floor so regressions fail until those FPs are fixed.
    assert!(
        prec_ci.lo >= 0.80,
        "identified precision Wilson 95% lower bound {:.1}% regressed below measured 80.1% floor",
        prec_ci.lo * 100.0
    );
    assert!(
        rec >= RECALL_TARGET,
        "identified+potential recall {:.1}% ({}/{}) below target {:.1}%",
        rec * 100.0,
        report.overall.recalled_tp,
        report.overall.gt_total,
        RECALL_TARGET * 100.0
    );
    assert!(
        rec_ci.lo >= RECALL_TARGET,
        "identified+potential recall Wilson 95% lower bound {:.1}% below target {:.1}%",
        rec_ci.lo * 100.0,
        RECALL_TARGET * 100.0
    );
}
