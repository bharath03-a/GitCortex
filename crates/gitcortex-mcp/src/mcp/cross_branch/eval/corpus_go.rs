//! Deterministic Go two-agent scenarios (31 categories: 15 baseline + 10 structural positive + 6 adversarial hard negative).
use super::{
    capitalize, Category, ChangeKind, EvalScenario, ExpectedInteraction, FileOp, Language,
    SeededRng, CONTROL_CALLER_NAMES, EXISTING1_NAMES, EXISTING2_NAMES, FIELD_PAIRS, HELPER_NAMES,
    IFACE_SETS, NEW_CALLER1_NAMES, NEW_CALLER2_NAMES, OP_NAMES, PACKAGES, PARAM_PAIRS,
    SIBLING_OP_NAMES, STRUCT_NAMES,
};

const GO_MOD: &str = "module example.test/eval\n\ngo 1.22\n";

fn pad_lines(n: usize) -> String {
    (0..n)
        .map(|i| format!("// spacer line {}\n", i + 1))
        .collect()
}

pub(super) fn generate(rng: &mut SeededRng) -> Vec<EvalScenario> {
    vec![
        sig_new_caller(rng),
        sig_multi_caller(rng),
        sig_unique_symbol(rng),
        method_sig_new_caller(rng),
        body_new_caller(rng),
        field_change(rng),
        removal_new_caller(rng),
        move_new_caller(rng),
        existing_caller_edited(rng),
        neg_same_name_only(rng),
        neg_untouched_and_lineshift(rng),
        neg_comments_only(rng),
        neg_dynamic_dispatch(rng),
        overlap_shared_file(rng),
        neg_overlap_pure(rng),
        // Round 2: structurally varied identified-eligible scenarios
        nested_pkg_multi_layer(rng),
        intra_file_new_caller(rng),
        aliased_or_static_import_call(rng),
        call_shapes_control_flow(rng),
        multi_decl_cross_pkg_fanin(rng),
        versioned_or_scoped_pkg(rng),
        removal_multi_caller_file_delete(rng),
        body_multi_caller_error_path(rng),
        generic_fn_positive(rng),
        multi_file_pkg_siblings(rng),
        // Round 2: adversarial hard negatives targeting false `identified`
        neg_overloads(rng),
        neg_shadowed_names(rng),
        neg_aliased_imports(rng),
        neg_reexports(rng),
        neg_same_method_diff_types(rng),
        neg_generics(rng),
    ]
}

fn sig_new_caller(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, &pkg_b) = rng.pick_pair(PACKAGES);
    let (op, _) = *rng.pick(OP_NAMES);
    let (existing, _) = *rng.pick(EXISTING1_NAMES);
    let (new_caller, _) = *rng.pick(NEW_CALLER1_NAMES);
    let (ctrl_caller, _) = *rng.pick(CONTROL_CALLER_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let decl_file = format!("{pkg_a}/{pkg_a}.go");
    let ctrl_decl_file = format!("{pkg_b}/{pkg_b}.go");
    let caller_file = format!("api/{}.go", new_caller.to_lowercase());

    EvalScenario {
        id: "go_01_sig_new_caller".into(),
        language: Language::Go,
        category: Category::SigNewCaller,
        a_change: ChangeKind::Signature,
        description: format!(
            "A drops 2nd param of {pkg_a}.{op}; B adds {new_caller} -> {pkg_a}.{op} and control {ctrl_caller} -> {pkg_b}.{op}"
        ),
        base: vec![
            FileOp::write("go.mod", GO_MOD),
            FileOp::write(
                &decl_file,
                format!(
                    "package {pkg_a}\n\nfunc {op}({p1}, {p2} string) bool {{\n\treturn {p1} != \"\" && {p2} != \"\"\n}}\n"
                ),
            ),
            FileOp::write(
                &ctrl_decl_file,
                format!(
                    "package {pkg_b}\n\nfunc {op}({p1}, {p2} string) bool {{\n\treturn {p1} == {p2}\n}}\n"
                ),
            ),
            FileOp::write(
                "api/existing.go",
                format!(
                    "package api\n\nimport \"example.test/eval/{pkg_a}\"\n\nfunc {existing}({p1}, {p2} string) bool {{\n\treturn {pkg_a}.{op}({p1}, {p2})\n}}\n"
                ),
            ),
        ],
        a: vec![
            FileOp::write(
                &decl_file,
                format!("package {pkg_a}\n\nfunc {op}({p1} string) bool {{\n\treturn {p1} != \"\"\n}}\n"),
            ),
            FileOp::write(
                "api/existing.go",
                format!(
                    "package api\n\nimport \"example.test/eval/{pkg_a}\"\n\nfunc {existing}({p1}, {p2} string) bool {{\n\t_ = {p2}\n\treturn {pkg_a}.{op}({p1})\n}}\n"
                ),
            ),
        ],
        b: vec![
            FileOp::write(
                &caller_file,
                format!(
                    "package api\n\nimport \"example.test/eval/{pkg_a}\"\n\nfunc {new_caller}({p1}, {p2} string) bool {{\n\treturn {pkg_a}.{op}({p1}, {p2})\n}}\n"
                ),
            ),
            FileOp::write(
                "api/control.go",
                format!(
                    "package api\n\nimport \"example.test/eval/{pkg_b}\"\n\nfunc {ctrl_caller}({p1}, {p2} string) bool {{\n\treturn {pkg_b}.{op}({p1}, {p2})\n}}\n"
                ),
            ),
        ],
        expected: vec![ExpectedInteraction {
            caller_file,
            caller_name: new_caller.into(),
            decl_base_file: decl_file.clone(),
            decl_a_file: decl_file,
            decl_name: op.into(),
            allow_identified: true,
            note: "new call on B to A's signature-changed function".into(),
        }],
    }
}

fn sig_multi_caller(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, &pkg_b) = rng.pick_pair(PACKAGES);
    let (op, _) = *rng.pick(OP_NAMES);
    let (sib, _) = *rng.pick(SIBLING_OP_NAMES);
    let (existing, _) = *rng.pick(EXISTING1_NAMES);
    let (caller1, _) = *rng.pick(NEW_CALLER1_NAMES);
    let (caller2, _) = *rng.pick(NEW_CALLER2_NAMES);
    let (helper, _) = *rng.pick(HELPER_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let decl_file = format!("{pkg_a}/{pkg_a}.go");
    let c1_file = format!("api/{}.go", caller1.to_lowercase());
    let c2_file = format!("api/{}.go", caller2.to_lowercase());

    EvalScenario {
        id: "go_02_sig_multi_caller".into(),
        language: Language::Go,
        category: Category::SigMultiCaller,
        a_change: ChangeKind::Signature,
        description: format!(
            "A adds 3rd param to {pkg_a}.{op} (keeps {sib} unchanged); B adds 2 callers to {op} + decoy to {sib}"
        ),
        base: vec![
            FileOp::write("go.mod", GO_MOD),
            FileOp::write(
                &decl_file,
                format!(
                    "package {pkg_a}\n\nfunc {op}({p1}, {p2} string) bool {{\n\treturn {p1} != \"\" && {p2} != \"\"\n}}\n\nfunc {sib}({p1} string) string {{\n\treturn \"{pkg_a}:\" + {p1}\n}}\n"
                ),
            ),
            FileOp::write(
                format!("{pkg_b}/{pkg_b}.go"),
                format!(
                    "package {pkg_b}\n\nfunc {op}({p1}, {p2} string) bool {{\n\treturn {p1} == {p2}\n}}\n"
                ),
            ),
            FileOp::write(
                "api/existing.go",
                format!(
                    "package api\n\nimport \"example.test/eval/{pkg_a}\"\n\nfunc {existing}({p1}, {p2} string) bool {{\n\treturn {pkg_a}.{op}({p1}, {p2})\n}}\n"
                ),
            ),
        ],
        a: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "package {pkg_a}\n\nfunc {op}({p1}, {p2} string, strict bool) bool {{\n\tif strict {{\n\t\treturn len({p1}) > 2 && {p2} != \"\"\n\t}}\n\treturn {p1} != \"\" && {p2} != \"\"\n}}\n\nfunc {sib}({p1} string) string {{\n\treturn \"{pkg_a}:\" + {p1}\n}}\n"
                ),
            ),
            FileOp::write(
                "api/existing.go",
                format!(
                    "package api\n\nimport \"example.test/eval/{pkg_a}\"\n\nfunc {existing}({p1}, {p2} string) bool {{\n\treturn {pkg_a}.{op}({p1}, {p2}, true)\n}}\n"
                ),
            ),
        ],
        b: vec![
            FileOp::write(
                &c1_file,
                format!(
                    "package api\n\nimport \"example.test/eval/{pkg_a}\"\n\nfunc {caller1}({p1}, {p2} string) bool {{\n\treturn {pkg_a}.{op}({p1}, {p2})\n}}\n"
                ),
            ),
            FileOp::write(
                &c2_file,
                format!(
                    "package api\n\nimport \"example.test/eval/{pkg_a}\"\n\nfunc {caller2}({p1}, {p2} string) bool {{\n\treturn {pkg_a}.{op}({p2}, {p1})\n}}\n"
                ),
            ),
            FileOp::write(
                "api/decoy.go",
                format!(
                    "package api\n\nimport \"example.test/eval/{pkg_a}\"\n\nfunc {helper}({p1} string) string {{\n\treturn {pkg_a}.{sib}({p1})\n}}\n"
                ),
            ),
        ],
        expected: vec![
            ExpectedInteraction {
                caller_file: c1_file,
                caller_name: caller1.into(),
                decl_base_file: decl_file.clone(),
                decl_a_file: decl_file.clone(),
                decl_name: op.into(),
                allow_identified: true,
                note: "first new caller on B to signature-changed function".into(),
            },
            ExpectedInteraction {
                caller_file: c2_file,
                caller_name: caller2.into(),
                decl_base_file: decl_file.clone(),
                decl_a_file: decl_file,
                decl_name: op.into(),
                allow_identified: true,
                note: "second new caller on B to signature-changed function".into(),
            },
        ],
    }
}

fn body_new_caller(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, &pkg_b) = rng.pick_pair(PACKAGES);
    let (op, _) = *rng.pick(OP_NAMES);
    let (existing, _) = *rng.pick(EXISTING1_NAMES);
    let (new_caller, _) = *rng.pick(NEW_CALLER1_NAMES);
    let (ctrl_caller, _) = *rng.pick(CONTROL_CALLER_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let decl_file = format!("{pkg_a}/{pkg_a}.go");
    let caller_file = format!("api/{}.go", new_caller.to_lowercase());

    EvalScenario {
        id: "go_03_body_new_caller".into(),
        language: Language::Go,
        category: Category::BodyNewCaller,
        a_change: ChangeKind::Body,
        description: format!(
            "A changes body only of {pkg_a}.{op}; B adds {new_caller} -> {pkg_a}.{op} and control {ctrl_caller} -> {pkg_b}.{op}"
        ),
        base: vec![
            FileOp::write("go.mod", GO_MOD),
            FileOp::write(
                &decl_file,
                format!(
                    "package {pkg_a}\n\nfunc {op}({p1}, {p2} string) bool {{\n\treturn {p1} != \"\" && {p2} != \"\"\n}}\n"
                ),
            ),
            FileOp::write(
                format!("{pkg_b}/{pkg_b}.go"),
                format!(
                    "package {pkg_b}\n\nfunc {op}({p1}, {p2} string) bool {{\n\treturn {p1} == {p2}\n}}\n"
                ),
            ),
            FileOp::write(
                "api/existing.go",
                format!(
                    "package api\n\nimport \"example.test/eval/{pkg_a}\"\n\nfunc {existing}({p1}, {p2} string) bool {{\n\treturn {pkg_a}.{op}({p1}, {p2})\n}}\n"
                ),
            ),
        ],
        a: vec![FileOp::write(
            &decl_file,
            format!(
                "package {pkg_a}\n\nfunc {op}({p1}, {p2} string) bool {{\n\treturn len({p1}) >= 4 && len({p2}) >= 2 && {p1} != {p2}\n}}\n"
            ),
        )],
        b: vec![
            FileOp::write(
                &caller_file,
                format!(
                    "package api\n\nimport \"example.test/eval/{pkg_a}\"\n\nfunc {new_caller}({p1}, {p2} string) bool {{\n\treturn {pkg_a}.{op}({p1}, {p2})\n}}\n"
                ),
            ),
            FileOp::write(
                "api/control.go",
                format!(
                    "package api\n\nimport \"example.test/eval/{pkg_b}\"\n\nfunc {ctrl_caller}({p1}, {p2} string) bool {{\n\treturn {pkg_b}.{op}({p1}, {p2})\n}}\n"
                ),
            ),
        ],
        expected: vec![ExpectedInteraction {
            caller_file,
            caller_name: new_caller.into(),
            decl_base_file: decl_file.clone(),
            decl_a_file: decl_file,
            decl_name: op.into(),
            allow_identified: true,
            note: "new call on B to A's body-changed function".into(),
        }],
    }
}

fn field_change(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, &pkg_b) = rng.pick_pair(PACKAGES);
    let struct_name = *rng.pick(STRUCT_NAMES);
    let (old_field, new_field, _, _) = *rng.pick(FIELD_PAIRS);
    let (existing, _) = *rng.pick(EXISTING1_NAMES);
    let (new_caller, _) = *rng.pick(NEW_CALLER1_NAMES);
    let (ctrl_caller, _) = *rng.pick(CONTROL_CALLER_NAMES);

    let decl_file = format!("{pkg_a}/{pkg_a}.go");
    let caller_file = format!("api/{}.go", new_caller.to_lowercase());

    EvalScenario {
        id: "go_04_field_change".into(),
        language: Language::Go,
        category: Category::FieldChange,
        a_change: ChangeKind::Field,
        description: format!(
            "A renames struct field {pkg_a}.{struct_name}.{old_field} -> {new_field}; B constructs {pkg_a}.{struct_name} literal"
        ),
        base: vec![
            FileOp::write("go.mod", GO_MOD),
            FileOp::write(
                &decl_file,
                format!(
                    "package {pkg_a}\n\ntype {struct_name} struct {{\n\tLabel string\n\t{old_field} int\n}}\n"
                ),
            ),
            FileOp::write(
                format!("{pkg_b}/{pkg_b}.go"),
                format!(
                    "package {pkg_b}\n\ntype {struct_name} struct {{\n\tLabel string\n\t{old_field} int\n}}\n"
                ),
            ),
            FileOp::write(
                "api/existing.go",
                format!(
                    "package api\n\nimport \"example.test/eval/{pkg_a}\"\n\nfunc {existing}(label string, v int) {pkg_a}.{struct_name} {{\n\treturn {pkg_a}.{struct_name}{{Label: label, {old_field}: v}}\n}}\n"
                ),
            ),
        ],
        a: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "package {pkg_a}\n\ntype {struct_name} struct {{\n\tLabel string\n\t{new_field} int\n}}\n"
                ),
            ),
            FileOp::write(
                "api/existing.go",
                format!(
                    "package api\n\nimport \"example.test/eval/{pkg_a}\"\n\nfunc {existing}(label string, v int) {pkg_a}.{struct_name} {{\n\treturn {pkg_a}.{struct_name}{{Label: label, {new_field}: v}}\n}}\n"
                ),
            ),
        ],
        b: vec![
            FileOp::write(
                &caller_file,
                format!(
                    "package api\n\nimport \"example.test/eval/{pkg_a}\"\n\nfunc {new_caller}(label string, v int) {pkg_a}.{struct_name} {{\n\treturn {pkg_a}.{struct_name}{{Label: label, {old_field}: v}}\n}}\n"
                ),
            ),
            FileOp::write(
                "api/control.go",
                format!(
                    "package api\n\nimport \"example.test/eval/{pkg_b}\"\n\nfunc {ctrl_caller}(label string, v int) {pkg_b}.{struct_name} {{\n\treturn {pkg_b}.{struct_name}{{Label: label, {old_field}: v}}\n}}\n"
                ),
            ),
        ],
        expected: vec![ExpectedInteraction {
            caller_file,
            caller_name: new_caller.into(),
            decl_base_file: decl_file.clone(),
            decl_a_file: decl_file,
            decl_name: struct_name.into(),
            allow_identified: true,
            note: "B constructs struct literal using renamed field of A's struct".into(),
        }],
    }
}

fn removal_new_caller(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, &pkg_b) = rng.pick_pair(PACKAGES);
    let (op, _) = *rng.pick(OP_NAMES);
    let (sib, _) = *rng.pick(SIBLING_OP_NAMES);
    let (existing, _) = *rng.pick(EXISTING1_NAMES);
    let (new_caller, _) = *rng.pick(NEW_CALLER1_NAMES);
    let (ctrl_caller, _) = *rng.pick(CONTROL_CALLER_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let decl_file = format!("{pkg_a}/{pkg_a}.go");
    let caller_file = format!("api/{}.go", new_caller.to_lowercase());

    EvalScenario {
        id: "go_05_removal_new_caller".into(),
        language: Language::Go,
        category: Category::RemovalNewCaller,
        a_change: ChangeKind::Removal,
        description: format!(
            "A removes {pkg_a}.{op}; B adds {new_caller} calling {pkg_a}.{op} and control {ctrl_caller} -> {pkg_b}.{op}"
        ),
        base: vec![
            FileOp::write("go.mod", GO_MOD),
            FileOp::write(
                &decl_file,
                format!(
                    "package {pkg_a}\n\nfunc {op}({p1}, {p2} string) bool {{\n\treturn {p1} != \"\" && {p2} != \"\"\n}}\n\nfunc {sib}({p1} string) bool {{\n\treturn {p1} != \"\"\n}}\n"
                ),
            ),
            FileOp::write(
                format!("{pkg_b}/{pkg_b}.go"),
                format!(
                    "package {pkg_b}\n\nfunc {op}({p1}, {p2} string) bool {{\n\treturn {p1} == {p2}\n}}\n"
                ),
            ),
            FileOp::write(
                "api/existing.go",
                format!(
                    "package api\n\nimport \"example.test/eval/{pkg_a}\"\n\nfunc {existing}({p1}, {p2} string) bool {{\n\treturn {pkg_a}.{op}({p1}, {p2})\n}}\n"
                ),
            ),
        ],
        a: vec![
            FileOp::write(
                &decl_file,
                format!("package {pkg_a}\n\nfunc {sib}({p1} string) bool {{\n\treturn {p1} != \"\"\n}}\n"),
            ),
            FileOp::write(
                "api/existing.go",
                format!(
                    "package api\n\nimport \"example.test/eval/{pkg_a}\"\n\nfunc {existing}({p1}, {p2} string) bool {{\n\t_ = {p2}\n\treturn {pkg_a}.{sib}({p1})\n}}\n"
                ),
            ),
        ],
        b: vec![
            FileOp::write(
                &caller_file,
                format!(
                    "package api\n\nimport \"example.test/eval/{pkg_a}\"\n\nfunc {new_caller}({p1}, {p2} string) bool {{\n\treturn {pkg_a}.{op}({p1}, {p2})\n}}\n"
                ),
            ),
            FileOp::write(
                "api/control.go",
                format!(
                    "package api\n\nimport \"example.test/eval/{pkg_b}\"\n\nfunc {ctrl_caller}({p1}, {p2} string) bool {{\n\treturn {pkg_b}.{op}({p1}, {p2})\n}}\n"
                ),
            ),
        ],
        expected: vec![ExpectedInteraction {
            caller_file,
            caller_name: new_caller.into(),
            decl_base_file: decl_file.clone(),
            decl_a_file: decl_file,
            decl_name: op.into(),
            allow_identified: true,
            note: "new call on B to function A removed".into(),
        }],
    }
}

fn move_new_caller(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, &pkg_b) = rng.pick_pair(PACKAGES);
    let (op, _) = *rng.pick(OP_NAMES);
    let (sib, _) = *rng.pick(SIBLING_OP_NAMES);
    let (existing, _) = *rng.pick(EXISTING1_NAMES);
    let (new_caller, _) = *rng.pick(NEW_CALLER1_NAMES);
    let (ctrl_caller, _) = *rng.pick(CONTROL_CALLER_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let base_decl_file = format!("{pkg_a}/{pkg_a}.go");
    let moved_decl_file = format!("{pkg_a}/moved_op.go");
    let caller_file = format!("api/{}.go", new_caller.to_lowercase());

    EvalScenario {
        id: "go_06_move_new_caller".into(),
        language: Language::Go,
        category: Category::MoveNewCaller,
        a_change: ChangeKind::Move,
        description: format!(
            "A moves {pkg_a}.{op} from {base_decl_file} to {moved_decl_file}; B adds {new_caller} -> {pkg_a}.{op}"
        ),
        base: vec![
            FileOp::write("go.mod", GO_MOD),
            FileOp::write(
                &base_decl_file,
                format!(
                    "package {pkg_a}\n\nfunc {op}({p1}, {p2} string) bool {{\n\treturn {p1} != \"\" && {p2} != \"\"\n}}\n\nfunc {sib}({p1} string) bool {{\n\treturn {p1} != \"\"\n}}\n"
                ),
            ),
            FileOp::write(
                format!("{pkg_b}/{pkg_b}.go"),
                format!(
                    "package {pkg_b}\n\nfunc {op}({p1}, {p2} string) bool {{\n\treturn {p1} == {p2}\n}}\n"
                ),
            ),
            FileOp::write(
                "api/existing.go",
                format!(
                    "package api\n\nimport \"example.test/eval/{pkg_a}\"\n\nfunc {existing}({p1}, {p2} string) bool {{\n\treturn {pkg_a}.{op}({p1}, {p2})\n}}\n"
                ),
            ),
        ],
        a: vec![
            FileOp::write(
                &base_decl_file,
                format!("package {pkg_a}\n\nfunc {sib}({p1} string) bool {{\n\treturn {p1} != \"\"\n}}\n"),
            ),
            FileOp::write(
                &moved_decl_file,
                format!(
                    "package {pkg_a}\n\nfunc {op}({p1}, {p2} string) bool {{\n\treturn {p1} != \"\" && {p2} != \"\"\n}}\n"
                ),
            ),
        ],
        b: vec![
            FileOp::write(
                &caller_file,
                format!(
                    "package api\n\nimport \"example.test/eval/{pkg_a}\"\n\nfunc {new_caller}({p1}, {p2} string) bool {{\n\treturn {pkg_a}.{op}({p1}, {p2})\n}}\n"
                ),
            ),
            FileOp::write(
                "api/control.go",
                format!(
                    "package api\n\nimport \"example.test/eval/{pkg_b}\"\n\nfunc {ctrl_caller}({p1}, {p2} string) bool {{\n\treturn {pkg_b}.{op}({p1}, {p2})\n}}\n"
                ),
            ),
        ],
        expected: vec![ExpectedInteraction {
            caller_file,
            caller_name: new_caller.into(),
            decl_base_file: base_decl_file,
            decl_a_file: moved_decl_file,
            decl_name: op.into(),
            allow_identified: true,
            note: "new call on B to function A moved to another file".into(),
        }],
    }
}

fn existing_caller_edited(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, _) = rng.pick_pair(PACKAGES);
    let (op, _) = *rng.pick(OP_NAMES);
    let (existing1, _) = *rng.pick(EXISTING1_NAMES);
    let (existing2, _) = *rng.pick(EXISTING2_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let decl_file = format!("{pkg_a}/{pkg_a}.go");

    EvalScenario {
        id: "go_07_existing_caller_edited".into(),
        language: Language::Go,
        category: Category::ExistingCallerEdited,
        a_change: ChangeKind::Signature,
        description: format!(
            "A drops 2nd param of {pkg_a}.{op}; B modifies existing caller {existing2} (adds 2nd call), leaves {existing1} untouched"
        ),
        base: vec![
            FileOp::write("go.mod", GO_MOD),
            FileOp::write(
                &decl_file,
                format!(
                    "package {pkg_a}\n\nfunc {op}({p1}, {p2} string) bool {{\n\treturn {p1} != \"\" && {p2} != \"\"\n}}\n"
                ),
            ),
            FileOp::write(
                "api/existing_one.go",
                format!(
                    "package api\n\nimport \"example.test/eval/{pkg_a}\"\n\nfunc {existing1}({p1}, {p2} string) bool {{\n\treturn {pkg_a}.{op}({p1}, {p2})\n}}\n"
                ),
            ),
            FileOp::write(
                "api/existing_two.go",
                format!(
                    "package api\n\nimport \"example.test/eval/{pkg_a}\"\n\nfunc {existing2}({p1}, {p2} string) bool {{\n\treturn {pkg_a}.{op}({p1}, {p2})\n}}\n"
                ),
            ),
        ],
        a: vec![
            FileOp::write(
                &decl_file,
                format!("package {pkg_a}\n\nfunc {op}({p1} string) bool {{\n\treturn {p1} != \"\"\n}}\n"),
            ),
            FileOp::write(
                "api/existing_one.go",
                format!(
                    "package api\n\nimport \"example.test/eval/{pkg_a}\"\n\nfunc {existing1}({p1}, {p2} string) bool {{\n\t_ = {p2}\n\treturn {pkg_a}.{op}({p1})\n}}\n"
                ),
            ),
        ],
        b: vec![FileOp::write(
            "api/existing_two.go",
            format!(
                "package api\n\nimport \"example.test/eval/{pkg_a}\"\n\nfunc {existing2}({p1}, {p2} string) bool {{\n\treturn {pkg_a}.{op}({p1}, {p2}) && {pkg_a}.{op}({p2}, {p1})\n}}\n"
            ),
        )],
        expected: vec![ExpectedInteraction {
            caller_file: "api/existing_two.go".into(),
            caller_name: existing2.into(),
            decl_base_file: decl_file.clone(),
            decl_a_file: decl_file,
            decl_name: op.into(),
            allow_identified: true,
            note: "B edited an existing caller of A's changed declaration".into(),
        }],
    }
}

fn neg_same_name_only(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, &pkg_b) = rng.pick_pair(PACKAGES);
    let (op, _) = *rng.pick(OP_NAMES);
    let (existing, _) = *rng.pick(EXISTING1_NAMES);
    let (ctrl_caller, _) = *rng.pick(CONTROL_CALLER_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let decl_file = format!("{pkg_a}/{pkg_a}.go");

    EvalScenario {
        id: "go_08_neg_same_name_only".into(),
        language: Language::Go,
        category: Category::NegSameNameOnly,
        a_change: ChangeKind::Signature,
        description: format!(
            "Hard negative: A changes {pkg_a}.{op}; B calls only same-named {pkg_b}.{op}"
        ),
        base: vec![
            FileOp::write("go.mod", GO_MOD),
            FileOp::write(
                &decl_file,
                format!(
                    "package {pkg_a}\n\nfunc {op}({p1}, {p2} string) bool {{\n\treturn {p1} != \"\" && {p2} != \"\"\n}}\n"
                ),
            ),
            FileOp::write(
                format!("{pkg_b}/{pkg_b}.go"),
                format!(
                    "package {pkg_b}\n\nfunc {op}({p1}, {p2} string) bool {{\n\treturn {p1} == {p2}\n}}\n"
                ),
            ),
            FileOp::write(
                "api/existing.go",
                format!(
                    "package api\n\nimport \"example.test/eval/{pkg_a}\"\n\nfunc {existing}({p1}, {p2} string) bool {{\n\treturn {pkg_a}.{op}({p1}, {p2})\n}}\n"
                ),
            ),
        ],
        a: vec![
            FileOp::write(
                &decl_file,
                format!("package {pkg_a}\n\nfunc {op}({p1} string) bool {{\n\treturn {p1} != \"\"\n}}\n"),
            ),
            FileOp::write(
                "api/existing.go",
                format!(
                    "package api\n\nimport \"example.test/eval/{pkg_a}\"\n\nfunc {existing}({p1}, {p2} string) bool {{\n\t_ = {p2}\n\treturn {pkg_a}.{op}({p1})\n}}\n"
                ),
            ),
        ],
        b: vec![FileOp::write(
            "api/control.go",
            format!(
                "package api\n\nimport \"example.test/eval/{pkg_b}\"\n\nfunc {ctrl_caller}({p1}, {p2} string) bool {{\n\treturn {pkg_b}.{op}({p1}, {p2})\n}}\n"
            ),
        )],
        expected: vec![],
    }
}

fn neg_untouched_and_lineshift(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, _) = rng.pick_pair(PACKAGES);
    let (op, _) = *rng.pick(OP_NAMES);
    let (existing1, _) = *rng.pick(EXISTING1_NAMES);
    let (existing2, _) = *rng.pick(EXISTING2_NAMES);
    let (helper, _) = *rng.pick(HELPER_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);
    let pad = pad_lines(rng.usize(4) + 3);

    let decl_file = format!("{pkg_a}/{pkg_a}.go");

    EvalScenario {
        id: "go_09_neg_untouched_and_lineshift".into(),
        language: Language::Go,
        category: Category::NegUntouchedAndLineShift,
        a_change: ChangeKind::Signature,
        description: format!(
            "Hard negative: {existing1} untouched; {existing2} shifted down by unrelated {helper} and blank lines"
        ),
        base: vec![
            FileOp::write("go.mod", GO_MOD),
            FileOp::write(
                &decl_file,
                format!(
                    "package {pkg_a}\n\nfunc {op}({p1}, {p2} string) bool {{\n\treturn {p1} != \"\" && {p2} != \"\"\n}}\n"
                ),
            ),
            FileOp::write(
                "api/existing_one.go",
                format!(
                    "package api\n\nimport \"example.test/eval/{pkg_a}\"\n\nfunc {existing1}({p1}, {p2} string) bool {{\n\treturn {pkg_a}.{op}({p1}, {p2})\n}}\n"
                ),
            ),
            FileOp::write(
                "api/existing_two.go",
                format!(
                    "package api\n\nimport \"example.test/eval/{pkg_a}\"\n\nfunc {existing2}({p1}, {p2} string) bool {{\n\treturn {pkg_a}.{op}({p1}, {p2})\n}}\n"
                ),
            ),
        ],
        a: vec![
            FileOp::write(
                &decl_file,
                format!("package {pkg_a}\n\nfunc {op}({p1} string) bool {{\n\treturn {p1} != \"\"\n}}\n"),
            ),
            FileOp::write(
                "api/existing_one.go",
                format!(
                    "package api\n\nimport \"example.test/eval/{pkg_a}\"\n\nfunc {existing1}({p1}, {p2} string) bool {{\n\t_ = {p2}\n\treturn {pkg_a}.{op}({p1})\n}}\n"
                ),
            ),
        ],
        b: vec![FileOp::write(
            "api/existing_two.go",
            format!(
                "package api\n\nimport \"example.test/eval/{pkg_a}\"\n\n{pad}func {helper}() string {{\n\treturn \"ok\"\n}}\n\nfunc {existing2}({p1}, {p2} string) bool {{\n\treturn {pkg_a}.{op}({p1}, {p2})\n}}\n"
            ),
        )],
        expected: vec![],
    }
}

fn neg_comments_only(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, _) = rng.pick_pair(PACKAGES);
    let (op, _) = *rng.pick(OP_NAMES);
    let (existing1, _) = *rng.pick(EXISTING1_NAMES);
    let (existing2, _) = *rng.pick(EXISTING2_NAMES);
    let (helper, _) = *rng.pick(HELPER_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let decl_file = format!("{pkg_a}/{pkg_a}.go");

    EvalScenario {
        id: "go_10_neg_comments_only".into(),
        language: Language::Go,
        category: Category::NegCommentsOnly,
        a_change: ChangeKind::Signature,
        description: format!(
            "Hard negative: B mentions {pkg_a}.{op} only in comments and doc comments, no call added or changed"
        ),
        base: vec![
            FileOp::write("go.mod", GO_MOD),
            FileOp::write(
                &decl_file,
                format!(
                    "package {pkg_a}\n\nfunc {op}({p1}, {p2} string) bool {{\n\treturn {p1} != \"\" && {p2} != \"\"\n}}\n"
                ),
            ),
            FileOp::write(
                "api/existing.go",
                format!(
                    "package api\n\nimport \"example.test/eval/{pkg_a}\"\n\nfunc {existing1}({p1}, {p2} string) bool {{\n\treturn {pkg_a}.{op}({p1}, {p2})\n}}\n"
                ),
            ),
            FileOp::write(
                "api/notes.go",
                format!(
                    "package api\n\nimport \"example.test/eval/{pkg_a}\"\n\nfunc {existing2}({p1}, {p2} string) bool {{\n\treturn {pkg_a}.{op}({p1}, {p2})\n}}\n"
                ),
            ),
        ],
        a: vec![
            FileOp::write(
                &decl_file,
                format!("package {pkg_a}\n\nfunc {op}({p1} string) bool {{\n\treturn {p1} != \"\"\n}}\n"),
            ),
            FileOp::write(
                "api/existing.go",
                format!(
                    "package api\n\nimport \"example.test/eval/{pkg_a}\"\n\nfunc {existing1}({p1}, {p2} string) bool {{\n\t_ = {p2}\n\treturn {pkg_a}.{op}({p1})\n}}\n"
                ),
            ),
        ],
        b: vec![
            FileOp::write(
                "api/comment_only.go",
                format!(
                    "package api\n\n// Note: callers may later consider {pkg_a}.{op}({p1}, {p2}).\nfunc {helper}({p1}, {p2} string) bool {{\n\t// {pkg_a}.{op}({p1}, {p2})\n\t/* {pkg_a}.{op}(\"a\", \"b\") */\n\treturn {p1} != \"\" || {p2} != \"\"\n}}\n"
                ),
            ),
            FileOp::write(
                "api/notes.go",
                format!(
                    "package api\n\nimport \"example.test/eval/{pkg_a}\"\n\n// {existing2} delegates to {pkg_a}.{op}.\nfunc {existing2}({p1}, {p2} string) bool {{\n\treturn {pkg_a}.{op}({p1}, {p2})\n}}\n"
                ),
            ),
        ],
        expected: vec![],
    }
}

fn neg_dynamic_dispatch(rng: &mut SeededRng) -> EvalScenario {
    let (iface, method, _, impl_a, impl_b) = *rng.pick(IFACE_SETS);
    let (caller, _) = *rng.pick(NEW_CALLER1_NAMES);

    EvalScenario {
        id: "go_11_neg_dynamic_dispatch".into(),
        language: Language::Go,
        category: Category::NegDynamicDispatch,
        a_change: ChangeKind::Body,
        description: format!(
            "Dynamic dispatch: A changes alpha.{impl_a}.{method} body (beta.{impl_b} unchanged); B calls x.{method}() via dispatch.{iface}"
        ),
        base: vec![
            FileOp::write("go.mod", GO_MOD),
            FileOp::write(
                "dispatch/contract.go",
                format!("package dispatch\n\ntype {iface} interface {{\n\t{method}(input string) string\n}}\n"),
            ),
            FileOp::write(
                "alpha/impl.go",
                format!(
                    "package alpha\n\ntype {impl_a} struct{{}}\n\nfunc (r *{impl_a}) {method}(input string) string {{\n\treturn \"alpha:\" + input\n}}\n"
                ),
            ),
            FileOp::write(
                "beta/impl.go",
                format!(
                    "package beta\n\ntype {impl_b} struct{{}}\n\nfunc (r *{impl_b}) {method}(input string) string {{\n\treturn \"beta:\" + input\n}}\n"
                ),
            ),
        ],
        a: vec![FileOp::write(
            "alpha/impl.go",
            format!(
                "package alpha\n\ntype {impl_a} struct{{}}\n\nfunc (r *{impl_a}) {method}(input string) string {{\n\treturn \"alpha-v2:\" + input\n}}\n"
            ),
        )],
        b: vec![FileOp::write(
            "api/dispatch.go",
            format!(
                "package api\n\nimport \"example.test/eval/dispatch\"\n\nfunc {caller}(target dispatch.{iface}, input string) string {{\n\treturn target.{method}(input)\n}}\n"
            ),
        )],
        expected: vec![ExpectedInteraction {
            caller_file: "api/dispatch.go".into(),
            caller_name: caller.into(),
            decl_base_file: "alpha/impl.go".into(),
            decl_a_file: "alpha/impl.go".into(),
            decl_name: method.into(),
            allow_identified: false,
            note: "interface call target between ImplA and ImplB is statically unknowable; must be potential, never identified".into(),
        }],
    }
}

fn overlap_shared_file(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, &pkg_b) = rng.pick_pair(PACKAGES);
    let (op, _) = *rng.pick(OP_NAMES);
    let (existing1, _) = *rng.pick(EXISTING1_NAMES);
    let (existing2, _) = *rng.pick(EXISTING2_NAMES);
    let (helper, _) = *rng.pick(HELPER_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);
    let pad = pad_lines(rng.usize(3) + 4);

    let decl_file = format!("{pkg_a}/{pkg_a}.go");

    EvalScenario {
        id: "go_12_overlap_shared_file".into(),
        language: Language::Go,
        category: Category::OverlapSharedFile,
        a_change: ChangeKind::Signature,
        description: format!(
            "Shared file api/shared.go: A edits {existing1} for {pkg_a}.{op}; B rebinds {existing2} from {pkg_b}.{op} to {pkg_a}.{op}"
        ),
        base: vec![
            FileOp::write("go.mod", GO_MOD),
            FileOp::write(
                &decl_file,
                format!(
                    "package {pkg_a}\n\nfunc {op}({p1}, {p2} string) bool {{\n\treturn {p1} != \"\" && {p2} != \"\"\n}}\n"
                ),
            ),
            FileOp::write(
                format!("{pkg_b}/{pkg_b}.go"),
                format!(
                    "package {pkg_b}\n\nfunc {op}({p1}, {p2} string) bool {{\n\treturn {p1} == {p2}\n}}\n"
                ),
            ),
            FileOp::write(
                "api/shared.go",
                format!(
                    "package api\n\nimport (\n\t\"example.test/eval/{pkg_a}\"\n\t\"example.test/eval/{pkg_b}\"\n)\n\nfunc {existing1}({p1}, {p2} string) bool {{\n\treturn {pkg_a}.{op}({p1}, {p2})\n}}\n\n{pad}func {helper}() string {{\n\treturn \"shared\"\n}}\n\nfunc {existing2}({p1}, {p2} string) bool {{\n\treturn {pkg_b}.{op}({p1}, {p2})\n}}\n"
                ),
            ),
        ],
        a: vec![
            FileOp::write(
                &decl_file,
                format!("package {pkg_a}\n\nfunc {op}({p1} string) bool {{\n\treturn {p1} != \"\"\n}}\n"),
            ),
            FileOp::write(
                "api/shared.go",
                format!(
                    "package api\n\nimport (\n\t\"example.test/eval/{pkg_a}\"\n\t\"example.test/eval/{pkg_b}\"\n)\n\nfunc {existing1}({p1}, {p2} string) bool {{\n\t_ = {p2}\n\treturn {pkg_a}.{op}({p1})\n}}\n\n{pad}func {helper}() string {{\n\treturn \"shared\"\n}}\n\nfunc {existing2}({p1}, {p2} string) bool {{\n\treturn {pkg_b}.{op}({p1}, {p2})\n}}\n"
                ),
            ),
        ],
        b: vec![FileOp::write(
            "api/shared.go",
            format!(
                "package api\n\nimport (\n\t\"example.test/eval/{pkg_a}\"\n)\n\nfunc {existing1}({p1}, {p2} string) bool {{\n\treturn {pkg_a}.{op}({p1}, {p2})\n}}\n\n{pad}func {helper}() string {{\n\treturn \"shared\"\n}}\n\nfunc {existing2}({p1}, {p2} string) bool {{\n\treturn {pkg_a}.{op}({p1}, {p2})\n}}\n"
            ),
        )],
        expected: vec![ExpectedInteraction {
            caller_file: "api/shared.go".into(),
            caller_name: existing2.into(),
            decl_base_file: decl_file.clone(),
            decl_a_file: decl_file,
            decl_name: op.into(),
            allow_identified: true,
            note: "B rebound existing2 to A's changed function in a shared file".into(),
        }],
    }
}

fn neg_overlap_pure(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, _) = rng.pick_pair(PACKAGES);
    let (op, _) = *rng.pick(OP_NAMES);
    let (existing1, _) = *rng.pick(EXISTING1_NAMES);
    let (helper, _) = *rng.pick(HELPER_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);
    let pad = pad_lines(rng.usize(3) + 4);

    let decl_file = format!("{pkg_a}/{pkg_a}.go");

    EvalScenario {
        id: "go_13_neg_overlap_pure".into(),
        language: Language::Go,
        category: Category::NegOverlapPure,
        a_change: ChangeKind::Signature,
        description: format!(
            "Hard negative shared file: A edits {existing1} in api/shared.go; B edits only unrelated {helper} in api/shared.go"
        ),
        base: vec![
            FileOp::write("go.mod", GO_MOD),
            FileOp::write(
                &decl_file,
                format!(
                    "package {pkg_a}\n\nfunc {op}({p1}, {p2} string) bool {{\n\treturn {p1} != \"\" && {p2} != \"\"\n}}\n"
                ),
            ),
            FileOp::write(
                "api/shared.go",
                format!(
                    "package api\n\nimport \"example.test/eval/{pkg_a}\"\n\nfunc {existing1}({p1}, {p2} string) bool {{\n\treturn {pkg_a}.{op}({p1}, {p2})\n}}\n\n{pad}func {helper}() string {{\n\treturn \"v1\"\n}}\n"
                ),
            ),
        ],
        a: vec![
            FileOp::write(
                &decl_file,
                format!("package {pkg_a}\n\nfunc {op}({p1} string) bool {{\n\treturn {p1} != \"\"\n}}\n"),
            ),
            FileOp::write(
                "api/shared.go",
                format!(
                    "package api\n\nimport \"example.test/eval/{pkg_a}\"\n\nfunc {existing1}({p1}, {p2} string) bool {{\n\t_ = {p2}\n\treturn {pkg_a}.{op}({p1})\n}}\n\n{pad}func {helper}() string {{\n\treturn \"v1\"\n}}\n"
                ),
            ),
        ],
        b: vec![FileOp::write(
            "api/shared.go",
            format!(
                "package api\n\nimport \"example.test/eval/{pkg_a}\"\n\nfunc {existing1}({p1}, {p2} string) bool {{\n\treturn {pkg_a}.{op}({p1}, {p2})\n}}\n\n{pad}func {helper}() string {{\n\treturn \"v2\"\n}}\n\nfunc ExtraStatus() int {{\n\treturn 200\n}}\n"
            ),
        )],
        expected: vec![],
    }
}

fn sig_unique_symbol(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, _) = rng.pick_pair(PACKAGES);
    let (op, _) = *rng.pick(OP_NAMES);
    let (sib, _) = *rng.pick(SIBLING_OP_NAMES);
    let (existing, _) = *rng.pick(EXISTING1_NAMES);
    let (new_caller, _) = *rng.pick(NEW_CALLER1_NAMES);
    let (helper, _) = *rng.pick(HELPER_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let unique_op = format!("{}{op}", capitalize(pkg_a));
    let decl_file = format!("{pkg_a}/{pkg_a}.go");
    let caller_file = format!("api/{}.go", new_caller.to_lowercase());

    EvalScenario {
        id: "go_14_sig_unique_symbol".into(),
        language: Language::Go,
        category: Category::SigUniqueSymbol,
        a_change: ChangeKind::Signature,
        description: format!(
            "Unique symbol (no name collision): A drops 2nd param of {pkg_a}.{unique_op}; B adds {new_caller} -> {unique_op} and decoy {helper} -> {sib}"
        ),
        base: vec![
            FileOp::write("go.mod", GO_MOD),
            FileOp::write(
                &decl_file,
                format!(
                    "package {pkg_a}\n\nfunc {unique_op}({p1}, {p2} string) bool {{\n\treturn {p1} != \"\" && {p2} != \"\"\n}}\n\nfunc {sib}({p1} string) string {{\n\treturn \"{pkg_a}:\" + {p1}\n}}\n"
                ),
            ),
            FileOp::write(
                "api/existing.go",
                format!(
                    "package api\n\nimport \"example.test/eval/{pkg_a}\"\n\nfunc {existing}({p1}, {p2} string) bool {{\n\treturn {pkg_a}.{unique_op}({p1}, {p2})\n}}\n"
                ),
            ),
        ],
        a: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "package {pkg_a}\n\nfunc {unique_op}({p1} string) bool {{\n\treturn {p1} != \"\"\n}}\n\nfunc {sib}({p1} string) string {{\n\treturn \"{pkg_a}:\" + {p1}\n}}\n"
                ),
            ),
            FileOp::write(
                "api/existing.go",
                format!(
                    "package api\n\nimport \"example.test/eval/{pkg_a}\"\n\nfunc {existing}({p1}, {p2} string) bool {{\n\t_ = {p2}\n\treturn {pkg_a}.{unique_op}({p1})\n}}\n"
                ),
            ),
        ],
        b: vec![
            FileOp::write(
                &caller_file,
                format!(
                    "package api\n\nimport \"example.test/eval/{pkg_a}\"\n\nfunc {new_caller}({p1}, {p2} string) bool {{\n\treturn {pkg_a}.{unique_op}({p1}, {p2})\n}}\n"
                ),
            ),
            FileOp::write(
                "api/decoy.go",
                format!(
                    "package api\n\nimport \"example.test/eval/{pkg_a}\"\n\nfunc {helper}({p1} string) string {{\n\treturn {pkg_a}.{sib}({p1})\n}}\n"
                ),
            ),
        ],
        expected: vec![ExpectedInteraction {
            caller_file,
            caller_name: new_caller.into(),
            decl_base_file: decl_file.clone(),
            decl_a_file: decl_file,
            decl_name: unique_op,
            allow_identified: true,
            note: "new call on B to uniquely named changed function".into(),
        }],
    }
}

fn method_sig_new_caller(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, &pkg_b) = rng.pick_pair(PACKAGES);
    let (op, _) = *rng.pick(OP_NAMES);
    let (existing, _) = *rng.pick(EXISTING1_NAMES);
    let (new_caller, _) = *rng.pick(NEW_CALLER1_NAMES);
    let (ctrl_caller, _) = *rng.pick(CONTROL_CALLER_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let cls_a = format!("{}Client", capitalize(pkg_a));
    let cls_b = format!("{}Client", capitalize(pkg_b));
    let decl_file = format!("{pkg_a}/client.go");
    let ctrl_decl_file = format!("{pkg_b}/client.go");
    let caller_file = format!("api/{}.go", new_caller.to_lowercase());

    EvalScenario {
        id: "go_15_method_sig_new_caller".into(),
        language: Language::Go,
        category: Category::MethodSigNewCaller,
        a_change: ChangeKind::Signature,
        description: format!(
            "Concrete receiver method: A drops 2nd param of (*{pkg_a}.{cls_a}).{op}; B constructs {cls_a} + control {cls_b}"
        ),
        base: vec![
            FileOp::write("go.mod", GO_MOD),
            FileOp::write(
                &decl_file,
                format!(
                    "package {pkg_a}\n\ntype {cls_a} struct{{}}\n\nfunc (c *{cls_a}) {op}({p1}, {p2} string) bool {{\n\treturn {p1} != \"\" && {p2} != \"\"\n}}\n"
                ),
            ),
            FileOp::write(
                &ctrl_decl_file,
                format!(
                    "package {pkg_b}\n\ntype {cls_b} struct{{}}\n\nfunc (c *{cls_b}) {op}({p1}, {p2} string) bool {{\n\treturn {p1} == {p2}\n}}\n"
                ),
            ),
            FileOp::write(
                "api/existing.go",
                format!(
                    "package api\n\nimport \"example.test/eval/{pkg_a}\"\n\nfunc {existing}({p1}, {p2} string) bool {{\n\tc := &{pkg_a}.{cls_a}{{}}\n\treturn c.{op}({p1}, {p2})\n}}\n"
                ),
            ),
        ],
        a: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "package {pkg_a}\n\ntype {cls_a} struct{{}}\n\nfunc (c *{cls_a}) {op}({p1} string) bool {{\n\treturn {p1} != \"\"\n}}\n"
                ),
            ),
            FileOp::write(
                "api/existing.go",
                format!(
                    "package api\n\nimport \"example.test/eval/{pkg_a}\"\n\nfunc {existing}({p1}, {p2} string) bool {{\n\t_ = {p2}\n\tc := &{pkg_a}.{cls_a}{{}}\n\treturn c.{op}({p1})\n}}\n"
                ),
            ),
        ],
        b: vec![
            FileOp::write(
                &caller_file,
                format!(
                    "package api\n\nimport \"example.test/eval/{pkg_a}\"\n\nfunc {new_caller}({p1}, {p2} string) bool {{\n\tc := &{pkg_a}.{cls_a}{{}}\n\treturn c.{op}({p1}, {p2})\n}}\n"
                ),
            ),
            FileOp::write(
                "api/control.go",
                format!(
                    "package api\n\nimport \"example.test/eval/{pkg_b}\"\n\nfunc {ctrl_caller}({p1}, {p2} string) bool {{\n\tc := &{pkg_b}.{cls_b}{{}}\n\treturn c.{op}({p1}, {p2})\n}}\n"
                ),
            ),
        ],
        expected: vec![ExpectedInteraction {
            caller_file,
            caller_name: new_caller.into(),
            decl_base_file: decl_file.clone(),
            decl_a_file: decl_file,
            decl_name: op.into(),
            allow_identified: true,
            note: "new concrete receiver method call on B to A's changed method".into(),
        }],
    }
}

// ── Round 2: structurally varied identified-eligible scenarios ────────────────

fn nested_pkg_multi_layer(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, &pkg_b) = rng.pick_pair(PACKAGES);
    let (op, _) = *rng.pick(OP_NAMES);
    let (existing, _) = *rng.pick(EXISTING1_NAMES);
    let (ctrl_caller, _) = *rng.pick(CONTROL_CALLER_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let decl_file = format!("internal/domain/{pkg_a}/engine.go");
    let ctrl_decl_file = format!("internal/domain/{pkg_b}/engine.go");

    EvalScenario {
        id: "go_16_nested_pkg_multi_layer".into(),
        language: Language::Go,
        category: Category::NestedPkgMultiLayer,
        a_change: ChangeKind::Signature,
        description: format!(
            "Nested internal/domain/{pkg_a}: A changes return type bool -> (bool, error) of {op}; B adds callers in cmd/cli, workers/sync, http/handler + control"
        ),
        base: vec![
            FileOp::write("go.mod", GO_MOD),
            FileOp::write(
                &decl_file,
                format!(
                    "package {pkg_a}\n\nfunc {op}({p1}, {p2} string) bool {{\n\treturn {p1} != \"\" && {p2} != \"\"\n}}\n"
                ),
            ),
            FileOp::write(
                &ctrl_decl_file,
                format!(
                    "package {pkg_b}\n\nfunc {op}({p1}, {p2} string) bool {{\n\treturn {p1} == {p2}\n}}\n"
                ),
            ),
            FileOp::write(
                "api/existing.go",
                format!(
                    "package api\n\nimport \"example.test/eval/internal/domain/{pkg_a}\"\n\nfunc {existing}({p1}, {p2} string) bool {{\n\treturn {pkg_a}.{op}({p1}, {p2})\n}}\n"
                ),
            ),
        ],
        a: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "package {pkg_a}\n\nfunc {op}({p1}, {p2} string) (bool, error) {{\n\treturn {p1} != \"\" && {p2} != \"\", nil\n}}\n"
                ),
            ),
            FileOp::write(
                "api/existing.go",
                format!(
                    "package api\n\nimport \"example.test/eval/internal/domain/{pkg_a}\"\n\nfunc {existing}({p1}, {p2} string) bool {{\n\tok, _ := {pkg_a}.{op}({p1}, {p2})\n\treturn ok\n}}\n"
                ),
            ),
        ],
        b: vec![
            FileOp::write(
                "cmd/cli/run.go",
                format!(
                    "package cli\n\nimport \"example.test/eval/internal/domain/{pkg_a}\"\n\nfunc RunCli({p1}, {p2} string) int {{\n\tif {pkg_a}.{op}({p1}, {p2}) {{\n\t\treturn 0\n\t}}\n\treturn 1\n}}\n"
                ),
            ),
            FileOp::write(
                "workers/sync/job.go",
                format!(
                    "package sync\n\nimport \"example.test/eval/internal/domain/{pkg_a}\"\n\nfunc RunJob({p1}, {p2} string) bool {{\n\tok := {pkg_a}.{op}({p1}, {p2})\n\treturn ok\n}}\n"
                ),
            ),
            FileOp::write(
                "http/handler/route.go",
                format!(
                    "package handler\n\nimport \"example.test/eval/internal/domain/{pkg_a}\"\n\nfunc HandleRoute({p1}, {p2} string) bool {{\n\treturn {pkg_a}.{op}({p1}, {p2})\n}}\n"
                ),
            ),
            FileOp::write(
                "http/handler/ctrl.go",
                format!(
                    "package handler\n\nimport \"example.test/eval/internal/domain/{pkg_b}\"\n\nfunc {ctrl_caller}({p1}, {p2} string) bool {{\n\treturn {pkg_b}.{op}({p1}, {p2})\n}}\n"
                ),
            ),
        ],
        expected: vec![
            ExpectedInteraction {
                caller_file: "cmd/cli/run.go".into(),
                caller_name: "RunCli".into(),
                decl_base_file: decl_file.clone(),
                decl_a_file: decl_file.clone(),
                decl_name: op.into(),
                allow_identified: true,
                note: "cli package caller invoking return-type-changed nested package function".into(),
            },
            ExpectedInteraction {
                caller_file: "workers/sync/job.go".into(),
                caller_name: "RunJob".into(),
                decl_base_file: decl_file.clone(),
                decl_a_file: decl_file.clone(),
                decl_name: op.into(),
                allow_identified: true,
                note: "worker package caller invoking return-type-changed nested package function".into(),
            },
            ExpectedInteraction {
                caller_file: "http/handler/route.go".into(),
                caller_name: "HandleRoute".into(),
                decl_base_file: decl_file.clone(),
                decl_a_file: decl_file,
                decl_name: op.into(),
                allow_identified: true,
                note: "http handler caller invoking return-type-changed nested package function".into(),
            },
        ],
    }
}

fn intra_file_new_caller(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, _) = rng.pick_pair(PACKAGES);
    let (existing, _) = *rng.pick(EXISTING1_NAMES);
    let (helper, _) = *rng.pick(HELPER_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);
    let pad = pad_lines(6);

    let decl_file = format!("{pkg_a}/pipeline.go");

    EvalScenario {
        id: "go_17_intra_file_new_caller".into(),
        language: Language::Go,
        category: Category::IntraFileNewCaller,
        a_change: ChangeKind::Signature,
        description: format!(
            "Intra-file call in {decl_file}: A changes normalizeStep param type string -> int; B appends RunPipeline & RunBatch calling normalizeStep"
        ),
        base: vec![
            FileOp::write("go.mod", GO_MOD),
            FileOp::write(
                &decl_file,
                format!(
                    "package {pkg_a}\n\nfunc normalizeStep({p1} string, {p2} string) string {{\n\treturn {p1} + \":\" + {p2}\n}}\n\nfunc {existing}({p1}, {p2} string) string {{\n\treturn normalizeStep({p1}, {p2})\n}}\n\n{pad}func {helper}() string {{\n\treturn \"alive\"\n}}\n"
                ),
            ),
        ],
        a: vec![FileOp::write(
            &decl_file,
            format!(
                "package {pkg_a}\n\nfunc normalizeStep({p1} string, {p2} int) string {{\n\tif {p2} > 0 {{\n\t\treturn {p1}\n\t}}\n\treturn \"\"\n}}\n\nfunc {existing}({p1}, {p2} string) string {{\n\treturn normalizeStep({p1}, len({p2}))\n}}\n\n{pad}func {helper}() string {{\n\treturn \"alive\"\n}}\n"
            ),
        )],
        b: vec![FileOp::write(
            &decl_file,
            format!(
                "package {pkg_a}\n\nfunc normalizeStep({p1} string, {p2} string) string {{\n\treturn {p1} + \":\" + {p2}\n}}\n\nfunc {existing}({p1}, {p2} string) string {{\n\treturn normalizeStep({p1}, {p2})\n}}\n\n{pad}func {helper}() string {{\n\treturn \"alive\"\n}}\n\nfunc RunPipeline({p1}, {p2} string) string {{\n\treturn normalizeStep({p1}, {p2})\n}}\n\nfunc RunBatch({p1}, {p2} string) string {{\n\treturn normalizeStep({p2}, {p1})\n}}\n"
            ),
        )],
        expected: vec![
            ExpectedInteraction {
                caller_file: decl_file.clone(),
                caller_name: "RunPipeline".into(),
                decl_base_file: decl_file.clone(),
                decl_a_file: decl_file.clone(),
                decl_name: "normalizeStep".into(),
                allow_identified: true,
                note: "same-file new caller RunPipeline calling A's signature-changed helper".into(),
            },
            ExpectedInteraction {
                caller_file: decl_file.clone(),
                caller_name: "RunBatch".into(),
                decl_base_file: decl_file.clone(),
                decl_a_file: decl_file,
                decl_name: "normalizeStep".into(),
                allow_identified: true,
                note: "same-file new caller RunBatch calling A's signature-changed helper".into(),
            },
        ],
    }
}

fn aliased_or_static_import_call(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, &pkg_b) = rng.pick_pair(PACKAGES);
    let (op, _) = *rng.pick(OP_NAMES);
    let (existing, _) = *rng.pick(EXISTING1_NAMES);
    let (c1, _) = *rng.pick(NEW_CALLER1_NAMES);
    let (c2, _) = *rng.pick(NEW_CALLER2_NAMES);
    let (ctrl, _) = *rng.pick(CONTROL_CALLER_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let decl_file = format!("{pkg_a}/{pkg_a}.go");
    let ctrl_decl_file = format!("{pkg_b}/{pkg_b}.go");

    EvalScenario {
        id: "go_18_aliased_or_static_import_call".into(),
        language: Language::Go,
        category: Category::AliasedOrStaticImportCall,
        a_change: ChangeKind::Signature,
        description: format!(
            "Aliased Go imports: A changes {pkg_a}.{op} to variadic; B calls via aliased imports targetsvc/primary in api & worker + altsvc control"
        ),
        base: vec![
            FileOp::write("go.mod", GO_MOD),
            FileOp::write(
                &decl_file,
                format!(
                    "package {pkg_a}\n\nfunc {op}({p1}, {p2} string) bool {{\n\treturn {p1} != \"\" && {p2} != \"\"\n}}\n"
                ),
            ),
            FileOp::write(
                &ctrl_decl_file,
                format!(
                    "package {pkg_b}\n\nfunc {op}({p1}, {p2} string) bool {{\n\treturn {p1} == {p2}\n}}\n"
                ),
            ),
            FileOp::write(
                "api/existing.go",
                format!(
                    "package api\n\nimport svc \"example.test/eval/{pkg_a}\"\n\nfunc {existing}({p1}, {p2} string) bool {{\n\treturn svc.{op}({p1}, {p2})\n}}\n"
                ),
            ),
        ],
        a: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "package {pkg_a}\n\nfunc {op}({p1} string, tags ...string) bool {{\n\treturn {p1} != \"\" && len(tags) > 0\n}}\n"
                ),
            ),
            FileOp::write(
                "api/existing.go",
                format!(
                    "package api\n\nimport svc \"example.test/eval/{pkg_a}\"\n\nfunc {existing}({p1}, {p2} string) bool {{\n\treturn svc.{op}({p1}, {p2}, \"v2\")\n}}\n"
                ),
            ),
        ],
        b: vec![
            FileOp::write(
                "api/aliased.go",
                format!(
                    "package api\n\nimport targetsvc \"example.test/eval/{pkg_a}\"\n\nfunc {c1}({p1}, {p2} string) bool {{\n\treturn targetsvc.{op}({p1}, {p2})\n}}\n"
                ),
            ),
            FileOp::write(
                "worker/aliased.go",
                format!(
                    "package worker\n\nimport primary \"example.test/eval/{pkg_a}\"\n\nfunc {c2}({p1}, {p2} string) bool {{\n\treturn primary.{op}({p1}, {p2})\n}}\n"
                ),
            ),
            FileOp::write(
                "api/ctrl_aliased.go",
                format!(
                    "package api\n\nimport altsvc \"example.test/eval/{pkg_b}\"\n\nfunc {ctrl}({p1}, {p2} string) bool {{\n\treturn altsvc.{op}({p1}, {p2})\n}}\n"
                ),
            ),
        ],
        expected: vec![
            ExpectedInteraction {
                caller_file: "api/aliased.go".into(),
                caller_name: c1.into(),
                decl_base_file: decl_file.clone(),
                decl_a_file: decl_file.clone(),
                decl_name: op.into(),
                allow_identified: true,
                note: "aliased import call targetsvc.op on B to A's changed function".into(),
            },
            ExpectedInteraction {
                caller_file: "worker/aliased.go".into(),
                caller_name: c2.into(),
                decl_base_file: decl_file.clone(),
                decl_a_file: decl_file,
                decl_name: op.into(),
                allow_identified: true,
                note: "aliased import call primary.op on B to A's changed function".into(),
            },
        ],
    }
}

fn call_shapes_control_flow(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, &pkg_b) = rng.pick_pair(PACKAGES);
    let (&(op1, _), &(op2, _)) = rng.pick_pair(OP_NAMES);
    let (ctrl, _) = *rng.pick(CONTROL_CALLER_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let decl_file = format!("{pkg_a}/ops.go");
    let ctrl_decl_file = format!("{pkg_b}/ops.go");

    EvalScenario {
        id: "go_19_call_shapes_control_flow".into(),
        language: Language::Go,
        category: Category::CallShapesControlFlow,
        a_change: ChangeKind::Body,
        description: format!(
            "Varied Go call shapes (defer, goroutine, nested arg): A changes {pkg_a}.{op1} & {op2} bodies; B adds DeferredFlow, GoroutineFlow, NestedFlow"
        ),
        base: vec![
            FileOp::write("go.mod", GO_MOD),
            FileOp::write(
                &decl_file,
                format!(
                    "package {pkg_a}\n\nfunc {op1}({p1}, {p2} string) bool {{\n\treturn {p1} != \"\" && {p2} != \"\"\n}}\n\nfunc {op2}({p1}, {p2} string) bool {{\n\treturn len({p1}) > len({p2})\n}}\n"
                ),
            ),
            FileOp::write(
                &ctrl_decl_file,
                format!(
                    "package {pkg_b}\n\nfunc {op1}({p1}, {p2} string) bool {{\n\treturn {p1} == {p2}\n}}\n\nfunc {op2}({p1}, {p2} string) bool {{\n\treturn {p1} != {p2}\n}}\n"
                ),
            ),
        ],
        a: vec![FileOp::write(
            &decl_file,
            format!(
                "package {pkg_a}\n\nfunc {op1}({p1}, {p2} string) bool {{\n\treturn len({p1}) > 3 && len({p2}) > 3\n}}\n\nfunc {op2}({p1}, {p2} string) bool {{\n\treturn len({p1}) >= len({p2}) + 2\n}}\n"
            ),
        )],
        b: vec![
            FileOp::write(
                "api/deferred.go",
                format!(
                    "package api\n\nimport \"example.test/eval/{pkg_a}\"\n\nfunc DeferredFlow({p1}, {p2} string) {{\n\tdefer {pkg_a}.{op1}({p1}, {p2})\n}}\n"
                ),
            ),
            FileOp::write(
                "worker/async_job.go",
                format!(
                    "package worker\n\nimport \"example.test/eval/{pkg_a}\"\n\nfunc GoroutineFlow({p1}, {p2} string) {{\n\tgo {pkg_a}.{op1}({p1}, {p2})\n}}\n"
                ),
            ),
            FileOp::write(
                "api/nested.go",
                format!(
                    "package api\n\nimport \"example.test/eval/{pkg_a}\"\n\nfunc wrapResult(v bool) bool {{\n\treturn !v\n}}\n\nfunc NestedFlow({p1}, {p2} string) bool {{\n\treturn wrapResult({pkg_a}.{op2}({p1}, {p2}))\n}}\n"
                ),
            ),
            FileOp::write(
                "api/ctrl.go",
                format!(
                    "package api\n\nimport \"example.test/eval/{pkg_b}\"\n\nfunc {ctrl}({p1}, {p2} string) {{\n\tdefer {pkg_b}.{op1}({p1}, {p2})\n}}\n"
                ),
            ),
        ],
        expected: vec![
            ExpectedInteraction {
                caller_file: "api/deferred.go".into(),
                caller_name: "DeferredFlow".into(),
                decl_base_file: decl_file.clone(),
                decl_a_file: decl_file.clone(),
                decl_name: op1.into(),
                allow_identified: true,
                note: "defer statement calling A's body-changed function".into(),
            },
            ExpectedInteraction {
                caller_file: "worker/async_job.go".into(),
                caller_name: "GoroutineFlow".into(),
                decl_base_file: decl_file.clone(),
                decl_a_file: decl_file.clone(),
                decl_name: op1.into(),
                allow_identified: true,
                note: "go statement calling A's body-changed function".into(),
            },
            ExpectedInteraction {
                caller_file: "api/nested.go".into(),
                caller_name: "NestedFlow".into(),
                decl_base_file: decl_file.clone(),
                decl_a_file: decl_file,
                decl_name: op2.into(),
                allow_identified: true,
                note: "nested call expression in argument position calling A's body-changed function".into(),
            },
        ],
    }
}

fn multi_decl_cross_pkg_fanin(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, &pkg_b, &pkg_c) = rng.pick_triple(PACKAGES);
    let (&(op1, _), &(op2, _)) = rng.pick_pair(OP_NAMES);
    let (ctrl, _) = *rng.pick(CONTROL_CALLER_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let decl_a = format!("{pkg_a}/service.go");
    let decl_c = format!("{pkg_c}/rules.go");
    let ctrl_b = format!("{pkg_b}/service.go");

    EvalScenario {
        id: "go_20_multi_decl_cross_pkg_fanin".into(),
        language: Language::Go,
        category: Category::MultiDeclCrossPkgFanin,
        a_change: ChangeKind::Signature,
        description: format!(
            "Multi-package fan-in: A changes {pkg_a}.{op1} (sig) & {pkg_c}.{op2} (body); B adds RunOrchestrator calling both + CheckRule -> {pkg_c}.{op2}"
        ),
        base: vec![
            FileOp::write("go.mod", GO_MOD),
            FileOp::write(
                &decl_a,
                format!(
                    "package {pkg_a}\n\nfunc {op1}({p1}, {p2} string) bool {{\n\treturn {p1} != \"\" && {p2} != \"\"\n}}\n"
                ),
            ),
            FileOp::write(
                &decl_c,
                format!(
                    "package {pkg_c}\n\nfunc {op2}({p1}, {p2} string) bool {{\n\treturn len({p1}) > 0 && len({p2}) > 0\n}}\n"
                ),
            ),
            FileOp::write(
                &ctrl_b,
                format!(
                    "package {pkg_b}\n\nfunc {op1}({p1}, {p2} string) bool {{\n\treturn {p1} == {p2}\n}}\n\nfunc {op2}({p1}, {p2} string) bool {{\n\treturn {p1} != {p2}\n}}\n"
                ),
            ),
        ],
        a: vec![
            FileOp::write(
                &decl_a,
                format!("package {pkg_a}\n\nfunc {op1}({p1} string) bool {{\n\treturn {p1} != \"\"\n}}\n"),
            ),
            FileOp::write(
                &decl_c,
                format!(
                    "package {pkg_c}\n\nfunc {op2}({p1}, {p2} string) bool {{\n\treturn len({p1}) >= 4 && len({p2}) >= 4\n}}\n"
                ),
            ),
        ],
        b: vec![
            FileOp::write(
                "orchestrator/flow.go",
                format!(
                    "package orchestrator\n\nimport (\n\t\"example.test/eval/{pkg_a}\"\n\t\"example.test/eval/{pkg_c}\"\n)\n\nfunc RunOrchestrator({p1}, {p2} string) bool {{\n\treturn {pkg_a}.{op1}({p1}, {p2}) && {pkg_c}.{op2}({p1}, {p2})\n}}\n"
                ),
            ),
            FileOp::write(
                "api/check.go",
                format!(
                    "package api\n\nimport \"example.test/eval/{pkg_c}\"\n\nfunc CheckRule({p1}, {p2} string) bool {{\n\treturn {pkg_c}.{op2}({p1}, {p2})\n}}\n"
                ),
            ),
            FileOp::write(
                "api/ctrl.go",
                format!(
                    "package api\n\nimport \"example.test/eval/{pkg_b}\"\n\nfunc {ctrl}({p1}, {p2} string) bool {{\n\treturn {pkg_b}.{op1}({p1}, {p2}) && {pkg_b}.{op2}({p1}, {p2})\n}}\n"
                ),
            ),
        ],
        expected: vec![
            ExpectedInteraction {
                caller_file: "orchestrator/flow.go".into(),
                caller_name: "RunOrchestrator".into(),
                decl_base_file: decl_a.clone(),
                decl_a_file: decl_a,
                decl_name: op1.into(),
                allow_identified: true,
                note: "orchestrator caller invoking first changed package function".into(),
            },
            ExpectedInteraction {
                caller_file: "orchestrator/flow.go".into(),
                caller_name: "RunOrchestrator".into(),
                decl_base_file: decl_c.clone(),
                decl_a_file: decl_c.clone(),
                decl_name: op2.into(),
                allow_identified: true,
                note: "orchestrator caller invoking second changed package function".into(),
            },
            ExpectedInteraction {
                caller_file: "api/check.go".into(),
                caller_name: "CheckRule".into(),
                decl_base_file: decl_c.clone(),
                decl_a_file: decl_c,
                decl_name: op2.into(),
                allow_identified: true,
                note: "api caller invoking second changed package function".into(),
            },
        ],
    }
}

fn versioned_or_scoped_pkg(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, &pkg_b) = rng.pick_pair(PACKAGES);
    let (op, _) = *rng.pick(OP_NAMES);
    let (ctrl, _) = *rng.pick(CONTROL_CALLER_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let decl_file = format!("{pkg_a}/v2/{pkg_a}.go");
    let ctrl_decl_file = format!("{pkg_b}/v2/{pkg_b}.go");

    EvalScenario {
        id: "go_21_versioned_or_scoped_pkg".into(),
        language: Language::Go,
        category: Category::VersionedOrScopedPkg,
        a_change: ChangeKind::Signature,
        description: format!(
            "Go major-version package {pkg_a}/v2: A drops 2nd param of {op}; B adds api/v2_handler & jobs/v2_worker importing {pkg_a}/v2"
        ),
        base: vec![
            FileOp::write("go.mod", GO_MOD),
            FileOp::write(
                &decl_file,
                format!(
                    "package {pkg_a}\n\nfunc {op}({p1}, {p2} string) bool {{\n\treturn {p1} != \"\" && {p2} != \"\"\n}}\n"
                ),
            ),
            FileOp::write(
                &ctrl_decl_file,
                format!(
                    "package {pkg_b}\n\nfunc {op}({p1}, {p2} string) bool {{\n\treturn {p1} == {p2}\n}}\n"
                ),
            ),
        ],
        a: vec![FileOp::write(
            &decl_file,
            format!("package {pkg_a}\n\nfunc {op}({p1} string) bool {{\n\treturn {p1} != \"\"\n}}\n"),
        )],
        b: vec![
            FileOp::write(
                "api/v2_handler.go",
                format!(
                    "package api\n\nimport \"example.test/eval/{pkg_a}/v2\"\n\nfunc V2Handler({p1}, {p2} string) bool {{\n\treturn {pkg_a}.{op}({p1}, {p2})\n}}\n"
                ),
            ),
            FileOp::write(
                "jobs/v2_worker.go",
                format!(
                    "package jobs\n\nimport \"example.test/eval/{pkg_a}/v2\"\n\nfunc V2Worker({p1}, {p2} string) bool {{\n\treturn {pkg_a}.{op}({p2}, {p1})\n}}\n"
                ),
            ),
            FileOp::write(
                "api/v2_ctrl.go",
                format!(
                    "package api\n\nimport \"example.test/eval/{pkg_b}/v2\"\n\nfunc {ctrl}({p1}, {p2} string) bool {{\n\treturn {pkg_b}.{op}({p1}, {p2})\n}}\n"
                ),
            ),
        ],
        expected: vec![
            ExpectedInteraction {
                caller_file: "api/v2_handler.go".into(),
                caller_name: "V2Handler".into(),
                decl_base_file: decl_file.clone(),
                decl_a_file: decl_file.clone(),
                decl_name: op.into(),
                allow_identified: true,
                note: "v2 package import call from api/v2_handler.go".into(),
            },
            ExpectedInteraction {
                caller_file: "jobs/v2_worker.go".into(),
                caller_name: "V2Worker".into(),
                decl_base_file: decl_file.clone(),
                decl_a_file: decl_file,
                decl_name: op.into(),
                allow_identified: true,
                note: "v2 package import call from jobs/v2_worker.go".into(),
            },
        ],
    }
}

fn removal_multi_caller_file_delete(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, &pkg_b) = rng.pick_pair(PACKAGES);
    let (op, _) = *rng.pick(OP_NAMES);
    let (sib, _) = *rng.pick(SIBLING_OP_NAMES);
    let (ctrl, _) = *rng.pick(CONTROL_CALLER_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let decl_file = format!("{pkg_a}/legacy.go");
    let ctrl_decl_file = format!("{pkg_b}/legacy.go");

    EvalScenario {
        id: "go_22_removal_multi_caller_file_delete".into(),
        language: Language::Go,
        category: Category::RemovalMultiCallerFileDelete,
        a_change: ChangeKind::Removal,
        description: format!(
            "Whole-file deletion: A deletes {decl_file}; B adds api/legacy_api & batch/legacy_job calling {pkg_a}.{op} + control"
        ),
        base: vec![
            FileOp::write("go.mod", GO_MOD),
            FileOp::write(
                format!("{pkg_a}/core.go"),
                format!("package {pkg_a}\n\nfunc {sib}({p1} string) bool {{\n\treturn {p1} != \"\"\n}}\n"),
            ),
            FileOp::write(
                &decl_file,
                format!(
                    "package {pkg_a}\n\nfunc {op}({p1}, {p2} string) bool {{\n\treturn {p1} != \"\" && {p2} != \"\"\n}}\n"
                ),
            ),
            FileOp::write(
                &ctrl_decl_file,
                format!(
                    "package {pkg_b}\n\nfunc {op}({p1}, {p2} string) bool {{\n\treturn {p1} == {p2}\n}}\n"
                ),
            ),
        ],
        a: vec![FileOp::delete(&decl_file)],
        b: vec![
            FileOp::write(
                "api/legacy_api.go",
                format!(
                    "package api\n\nimport \"example.test/eval/{pkg_a}\"\n\nfunc LegacyApi({p1}, {p2} string) bool {{\n\treturn {pkg_a}.{op}({p1}, {p2})\n}}\n"
                ),
            ),
            FileOp::write(
                "batch/legacy_job.go",
                format!(
                    "package batch\n\nimport \"example.test/eval/{pkg_a}\"\n\nfunc LegacyJob({p1}, {p2} string) bool {{\n\treturn {pkg_a}.{op}({p2}, {p1})\n}}\n"
                ),
            ),
            FileOp::write(
                "api/ctrl.go",
                format!(
                    "package api\n\nimport \"example.test/eval/{pkg_b}\"\n\nfunc {ctrl}({p1}, {p2} string) bool {{\n\treturn {pkg_b}.{op}({p1}, {p2})\n}}\n"
                ),
            ),
        ],
        expected: vec![
            ExpectedInteraction {
                caller_file: "api/legacy_api.go".into(),
                caller_name: "LegacyApi".into(),
                decl_base_file: decl_file.clone(),
                decl_a_file: decl_file.clone(),
                decl_name: op.into(),
                allow_identified: true,
                note: "new api caller invoking function from file deleted on A".into(),
            },
            ExpectedInteraction {
                caller_file: "batch/legacy_job.go".into(),
                caller_name: "LegacyJob".into(),
                decl_base_file: decl_file.clone(),
                decl_a_file: decl_file,
                decl_name: op.into(),
                allow_identified: true,
                note: "new batch caller invoking function from file deleted on A".into(),
            },
        ],
    }
}

fn body_multi_caller_error_path(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, &pkg_b) = rng.pick_pair(PACKAGES);
    let (op, _) = *rng.pick(OP_NAMES);
    let (ctrl, _) = *rng.pick(CONTROL_CALLER_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let decl_file = format!("pkg/{pkg_a}/validator.go");
    let ctrl_decl_file = format!("pkg/{pkg_b}/validator.go");

    EvalScenario {
        id: "go_23_body_multi_caller_error_path".into(),
        language: Language::Go,
        category: Category::BodyMultiCallerErrorPath,
        a_change: ChangeKind::Body,
        description: format!(
            "Body-only change in pkg/{pkg_a}: B adds function caller, receiver method caller Processor.Handle, and cron guard caller"
        ),
        base: vec![
            FileOp::write("go.mod", GO_MOD),
            FileOp::write(
                &decl_file,
                format!(
                    "package {pkg_a}\n\nfunc {op}({p1}, {p2} string) bool {{\n\treturn {p1} != \"\" && {p2} != \"\"\n}}\n"
                ),
            ),
            FileOp::write(
                &ctrl_decl_file,
                format!(
                    "package {pkg_b}\n\nfunc {op}({p1}, {p2} string) bool {{\n\treturn {p1} == {p2}\n}}\n"
                ),
            ),
        ],
        a: vec![FileOp::write(
            &decl_file,
            format!(
                "package {pkg_a}\n\nfunc {op}({p1}, {p2} string) bool {{\n\tif len({p1}) < 5 {{\n\t\treturn false\n\t}}\n\treturn {p1} != {p2}\n}}\n"
            ),
        )],
        b: vec![
            FileOp::write(
                "api/intake.go",
                format!(
                    "package api\n\nimport \"example.test/eval/pkg/{pkg_a}\"\n\nfunc IntakeCheck({p1}, {p2} string) bool {{\n\treturn {pkg_a}.{op}({p1}, {p2})\n}}\n"
                ),
            ),
            FileOp::write(
                "worker/processor.go",
                format!(
                    "package worker\n\nimport \"example.test/eval/pkg/{pkg_a}\"\n\ntype Processor struct{{}}\n\nfunc (p *Processor) Handle({p1}, {p2} string) bool {{\n\treturn {pkg_a}.{op}({p1}, {p2})\n}}\n"
                ),
            ),
            FileOp::write(
                "cron/sweep.go",
                format!(
                    "package cron\n\nimport \"example.test/eval/pkg/{pkg_a}\"\n\nfunc SweepCheck({p1}, {p2} string) int {{\n\tif {pkg_a}.{op}({p1}, {p2}) {{\n\t\treturn 1\n\t}}\n\treturn 0\n}}\n"
                ),
            ),
            FileOp::write(
                "api/ctrl.go",
                format!(
                    "package api\n\nimport \"example.test/eval/pkg/{pkg_b}\"\n\nfunc {ctrl}({p1}, {p2} string) bool {{\n\treturn {pkg_b}.{op}({p1}, {p2})\n}}\n"
                ),
            ),
        ],
        expected: vec![
            ExpectedInteraction {
                caller_file: "api/intake.go".into(),
                caller_name: "IntakeCheck".into(),
                decl_base_file: decl_file.clone(),
                decl_a_file: decl_file.clone(),
                decl_name: op.into(),
                allow_identified: true,
                note: "api function caller invoking body-changed validator".into(),
            },
            ExpectedInteraction {
                caller_file: "worker/processor.go".into(),
                caller_name: "Handle".into(),
                decl_base_file: decl_file.clone(),
                decl_a_file: decl_file.clone(),
                decl_name: op.into(),
                allow_identified: true,
                note: "receiver method caller Processor.Handle invoking body-changed validator".into(),
            },
            ExpectedInteraction {
                caller_file: "cron/sweep.go".into(),
                caller_name: "SweepCheck".into(),
                decl_base_file: decl_file.clone(),
                decl_a_file: decl_file,
                decl_name: op.into(),
                allow_identified: true,
                note: "cron guard caller invoking body-changed validator".into(),
            },
        ],
    }
}

fn generic_fn_positive(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, &pkg_b) = rng.pick_pair(PACKAGES);
    let (op, _) = *rng.pick(OP_NAMES);
    let (ctrl, _) = *rng.pick(CONTROL_CALLER_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let decl_file = format!("{pkg_a}/codec.go");
    let ctrl_decl_file = format!("{pkg_b}/codec.go");

    EvalScenario {
        id: "go_24_generic_fn_positive".into(),
        language: Language::Go,
        category: Category::GenericFnPositive,
        a_change: ChangeKind::Signature,
        description: format!(
            "Go generic function {pkg_a}.{op}[T]: A drops tag param; B adds type-inferred and explicit [string] generic callers + control"
        ),
        base: vec![
            FileOp::write("go.mod", GO_MOD),
            FileOp::write(
                &decl_file,
                format!(
                    "package {pkg_a}\n\nfunc {op}[T comparable](item T, tag string) bool {{\n\tvar zero T\n\treturn item != zero && tag != \"\"\n}}\n"
                ),
            ),
            FileOp::write(
                &ctrl_decl_file,
                format!(
                    "package {pkg_b}\n\nfunc {op}[T comparable](item T, tag string) bool {{\n\tvar zero T\n\treturn item == zero || tag != \"\"\n}}\n"
                ),
            ),
        ],
        a: vec![FileOp::write(
            &decl_file,
            format!(
                "package {pkg_a}\n\nfunc {op}[T comparable](item T) bool {{\n\tvar zero T\n\treturn item != zero\n}}\n"
            ),
        )],
        b: vec![
            FileOp::write(
                "api/inferred_generic.go",
                format!(
                    "package api\n\nimport \"example.test/eval/{pkg_a}\"\n\nfunc InferredGeneric({p1}, {p2} string) bool {{\n\treturn {pkg_a}.{op}({p1}, {p2})\n}}\n"
                ),
            ),
            FileOp::write(
                "api/explicit_generic.go",
                format!(
                    "package api\n\nimport \"example.test/eval/{pkg_a}\"\n\nfunc ExplicitGeneric({p1}, {p2} string) bool {{\n\treturn {pkg_a}.{op}[string]({p1}, {p2})\n}}\n"
                ),
            ),
            FileOp::write(
                "api/ctrl_generic.go",
                format!(
                    "package api\n\nimport \"example.test/eval/{pkg_b}\"\n\nfunc {ctrl}({p1}, {p2} string) bool {{\n\treturn {pkg_b}.{op}({p1}, {p2})\n}}\n"
                ),
            ),
        ],
        expected: vec![
            ExpectedInteraction {
                caller_file: "api/inferred_generic.go".into(),
                caller_name: "InferredGeneric".into(),
                decl_base_file: decl_file.clone(),
                decl_a_file: decl_file.clone(),
                decl_name: op.into(),
                allow_identified: true,
                note: "type-inferred generic call to A's changed generic function".into(),
            },
            ExpectedInteraction {
                caller_file: "api/explicit_generic.go".into(),
                caller_name: "ExplicitGeneric".into(),
                decl_base_file: decl_file.clone(),
                decl_a_file: decl_file,
                decl_name: op.into(),
                allow_identified: true,
                note: "explicit type-argument [string] call to A's changed generic function".into(),
            },
        ],
    }
}

fn multi_file_pkg_siblings(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, &pkg_b) = rng.pick_pair(PACKAGES);
    let (op, _) = *rng.pick(OP_NAMES);
    let (ctrl, _) = *rng.pick(CONTROL_CALLER_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let read_op = format!("Read{op}");
    let write_op = format!("Write{op}");
    let read_file = format!("{pkg_a}/read.go");
    let write_file = format!("{pkg_a}/write.go");

    EvalScenario {
        id: "go_25_multi_file_pkg_siblings".into(),
        language: Language::Go,
        category: Category::MultiFilePkgSiblings,
        a_change: ChangeKind::Signature,
        description: format!(
            "Multi-file Go package {pkg_a} (read.go & write.go): A changes {read_op} & {write_op}; B adds ReadFlow, WriteFlow, and SyncFlow calling both"
        ),
        base: vec![
            FileOp::write("go.mod", GO_MOD),
            FileOp::write(
                &read_file,
                format!(
                    "package {pkg_a}\n\nfunc {read_op}({p1}, {p2} string) bool {{\n\treturn {p1} != \"\" && {p2} != \"\"\n}}\n"
                ),
            ),
            FileOp::write(
                &write_file,
                format!(
                    "package {pkg_a}\n\nfunc {write_op}({p1}, {p2} string) bool {{\n\treturn len({p1}) > 0 && len({p2}) > 0\n}}\n"
                ),
            ),
            FileOp::write(
                format!("{pkg_b}/read.go"),
                format!(
                    "package {pkg_b}\n\nfunc {read_op}({p1}, {p2} string) bool {{\n\treturn {p1} == {p2}\n}}\n"
                ),
            ),
            FileOp::write(
                format!("{pkg_b}/write.go"),
                format!(
                    "package {pkg_b}\n\nfunc {write_op}({p1}, {p2} string) bool {{\n\treturn {p1} != {p2}\n}}\n"
                ),
            ),
        ],
        a: vec![
            FileOp::write(
                &read_file,
                format!("package {pkg_a}\n\nfunc {read_op}({p1} string) bool {{\n\treturn {p1} != \"\"\n}}\n"),
            ),
            FileOp::write(
                &write_file,
                format!("package {pkg_a}\n\nfunc {write_op}({p1} string) bool {{\n\treturn len({p1}) > 0\n}}\n"),
            ),
        ],
        b: vec![
            FileOp::write(
                "api/reader.go",
                format!(
                    "package api\n\nimport \"example.test/eval/{pkg_a}\"\n\nfunc ReadFlow({p1}, {p2} string) bool {{\n\treturn {pkg_a}.{read_op}({p1}, {p2})\n}}\n"
                ),
            ),
            FileOp::write(
                "api/writer.go",
                format!(
                    "package api\n\nimport \"example.test/eval/{pkg_a}\"\n\nfunc WriteFlow({p1}, {p2} string) bool {{\n\treturn {pkg_a}.{write_op}({p1}, {p2})\n}}\n"
                ),
            ),
            FileOp::write(
                "jobs/sync.go",
                format!(
                    "package jobs\n\nimport \"example.test/eval/{pkg_a}\"\n\nfunc SyncFlow({p1}, {p2} string) bool {{\n\treturn {pkg_a}.{read_op}({p1}, {p2}) && {pkg_a}.{write_op}({p1}, {p2})\n}}\n"
                ),
            ),
            FileOp::write(
                "api/ctrl.go",
                format!(
                    "package api\n\nimport \"example.test/eval/{pkg_b}\"\n\nfunc {ctrl}({p1}, {p2} string) bool {{\n\treturn {pkg_b}.{read_op}({p1}, {p2}) && {pkg_b}.{write_op}({p1}, {p2})\n}}\n"
                ),
            ),
        ],
        expected: vec![
            ExpectedInteraction {
                caller_file: "api/reader.go".into(),
                caller_name: "ReadFlow".into(),
                decl_base_file: read_file.clone(),
                decl_a_file: read_file.clone(),
                decl_name: read_op.clone(),
                allow_identified: true,
                note: "api reader calling changed function in multi-file package read.go".into(),
            },
            ExpectedInteraction {
                caller_file: "api/writer.go".into(),
                caller_name: "WriteFlow".into(),
                decl_base_file: write_file.clone(),
                decl_a_file: write_file.clone(),
                decl_name: write_op.clone(),
                allow_identified: true,
                note: "api writer calling changed function in multi-file package write.go".into(),
            },
            ExpectedInteraction {
                caller_file: "jobs/sync.go".into(),
                caller_name: "SyncFlow".into(),
                decl_base_file: read_file.clone(),
                decl_a_file: read_file,
                decl_name: read_op,
                allow_identified: true,
                note: "sync job calling changed read.go function".into(),
            },
            ExpectedInteraction {
                caller_file: "jobs/sync.go".into(),
                caller_name: "SyncFlow".into(),
                decl_base_file: write_file.clone(),
                decl_a_file: write_file,
                decl_name: write_op,
                allow_identified: true,
                note: "sync job calling changed write.go function".into(),
            },
        ],
    }
}

// ── Round 2: adversarial hard negatives targeting false `identified` ──────────

fn neg_overloads(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, _) = rng.pick_pair(PACKAGES);
    let (op, _) = *rng.pick(OP_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);
    let pad = pad_lines(6);

    let decl_file = format!("{pkg_a}/{pkg_a}.go");

    EvalScenario {
        id: "go_26_neg_overloads".into(),
        language: Language::Go,
        category: Category::NegOverloads,
        a_change: ChangeKind::Signature,
        description: format!(
            "Hard negative (Go func vs method overload analogue): A changes package func {pkg_a}.{op}(string,string); B calls unchanged method (*Client).{op}(int) both cross-pkg and same-file"
        ),
        base: vec![
            FileOp::write("go.mod", GO_MOD),
            FileOp::write(
                &decl_file,
                format!(
                    "package {pkg_a}\n\nfunc {op}({p1}, {p2} string) bool {{\n\treturn {p1} != \"\" && {p2} != \"\"\n}}\n\n{pad}type Client struct{{}}\n\nfunc (c *Client) {op}(n int) bool {{\n\treturn n > 0\n}}\n"
                ),
            ),
        ],
        a: vec![FileOp::write(
            &decl_file,
            format!(
                "package {pkg_a}\n\nfunc {op}({p1} string) bool {{\n\treturn {p1} != \"\"\n}}\n\n{pad}type Client struct{{}}\n\nfunc (c *Client) {op}(n int) bool {{\n\treturn n > 0\n}}\n"
            ),
        )],
        b: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "package {pkg_a}\n\nfunc {op}({p1}, {p2} string) bool {{\n\treturn {p1} != \"\" && {p2} != \"\"\n}}\n\n{pad}type Client struct{{}}\n\nfunc (c *Client) {op}(n int) bool {{\n\treturn n > 0\n}}\n\nfunc RunClientLocal(n int) bool {{\n\tc := &Client{{}}\n\treturn c.{op}(n)\n}}\n"
                ),
            ),
            FileOp::write(
                "api/client_flow.go",
                format!(
                    "package api\n\nimport \"example.test/eval/{pkg_a}\"\n\nfunc RunClientCross(n int) bool {{\n\tc := &{pkg_a}.Client{{}}\n\treturn c.{op}(n)\n}}\n"
                ),
            ),
        ],
        expected: vec![],
    }
}

fn neg_shadowed_names(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, _) = rng.pick_pair(PACKAGES);
    let (op, _) = *rng.pick(OP_NAMES);
    let (sib, _) = *rng.pick(SIBLING_OP_NAMES);
    let (existing, _) = *rng.pick(EXISTING1_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);
    let pad = pad_lines(6);

    let decl_file = format!("{pkg_a}/{pkg_a}.go");

    EvalScenario {
        id: "go_27_neg_shadowed_names".into(),
        language: Language::Go,
        category: Category::NegShadowedNames,
        a_change: ChangeKind::Signature,
        description: format!(
            "Hard negative (shadowed names): A changes {pkg_a}.{op}; B shadows import name `{pkg_a}` via parameter and shadows `{op}` via local closure in same file"
        ),
        base: vec![
            FileOp::write("go.mod", GO_MOD),
            FileOp::write(
                &decl_file,
                format!(
                    "package {pkg_a}\n\nfunc {op}({p1}, {p2} string) bool {{\n\treturn {p1} != \"\" && {p2} != \"\"\n}}\n\n{pad}func {sib}({p1} string) bool {{\n\treturn {p1} != \"\"\n}}\n"
                ),
            ),
            FileOp::write(
                "api/shadow.go",
                format!(
                    "package api\n\nimport \"example.test/eval/{pkg_a}\"\n\ntype localChecker struct{{}}\n\nfunc (l *localChecker) {op}({p1}, {p2} string) bool {{\n\treturn {p1} == {p2}\n}}\n\nfunc {existing}({p1} string) bool {{\n\treturn {pkg_a}.{sib}({p1})\n}}\n"
                ),
            ),
        ],
        a: vec![FileOp::write(
            &decl_file,
            format!(
                "package {pkg_a}\n\nfunc {op}({p1} string) bool {{\n\treturn {p1} != \"\"\n}}\n\n{pad}func {sib}({p1} string) bool {{\n\treturn {p1} != \"\"\n}}\n"
            ),
        )],
        b: vec![
            FileOp::write(
                "api/shadow.go",
                format!(
                    "package api\n\nimport \"example.test/eval/{pkg_a}\"\n\ntype localChecker struct{{}}\n\nfunc (l *localChecker) {op}({p1}, {p2} string) bool {{\n\treturn {p1} == {p2}\n}}\n\nfunc {existing}({p1} string) bool {{\n\treturn {pkg_a}.{sib}({p1})\n}}\n\nfunc ShadowParam({pkg_a} *localChecker, {p1}, {p2} string) bool {{\n\treturn {pkg_a}.{op}({p1}, {p2})\n}}\n"
                ),
            ),
            FileOp::write(
                &decl_file,
                format!(
                    "package {pkg_a}\n\nfunc {op}({p1}, {p2} string) bool {{\n\treturn {p1} != \"\" && {p2} != \"\"\n}}\n\n{pad}func {sib}({p1} string) bool {{\n\treturn {p1} != \"\"\n}}\n\nfunc LocalClosure({p1} string) bool {{\n\t{op} := func(s string) bool {{\n\t\treturn s != \"\"\n\t}}\n\treturn {op}({p1})\n}}\n"
                ),
            ),
        ],
        expected: vec![],
    }
}

fn neg_aliased_imports(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, &pkg_b) = rng.pick_pair(PACKAGES);
    let (op, _) = *rng.pick(OP_NAMES);
    let (ctrl, _) = *rng.pick(CONTROL_CALLER_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let decl_file = format!("{pkg_a}/{pkg_a}.go");
    let ctrl_decl_file = format!("{pkg_b}/{pkg_b}.go");

    EvalScenario {
        id: "go_28_neg_aliased_imports".into(),
        language: Language::Go,
        category: Category::NegAliasedImports,
        a_change: ChangeKind::Signature,
        description: format!(
            "Hard negative (misleading import alias): A changes {pkg_a}.{op}; B writes `import {pkg_a} \"example.test/eval/{pkg_b}\"` and calls {pkg_a}.{op}"
        ),
        base: vec![
            FileOp::write("go.mod", GO_MOD),
            FileOp::write(
                &decl_file,
                format!(
                    "package {pkg_a}\n\nfunc {op}({p1}, {p2} string) bool {{\n\treturn {p1} != \"\" && {p2} != \"\"\n}}\n"
                ),
            ),
            FileOp::write(
                &ctrl_decl_file,
                format!(
                    "package {pkg_b}\n\nfunc {op}({p1}, {p2} string) bool {{\n\treturn {p1} == {p2}\n}}\n"
                ),
            ),
        ],
        a: vec![FileOp::write(
            &decl_file,
            format!("package {pkg_a}\n\nfunc {op}({p1} string) bool {{\n\treturn {p1} != \"\"\n}}\n"),
        )],
        b: vec![FileOp::write(
            "api/aliased_neg.go",
            format!(
                "package api\n\nimport {pkg_a} \"example.test/eval/{pkg_b}\"\n\nfunc {ctrl}({p1}, {p2} string) bool {{\n\treturn {pkg_a}.{op}({p1}, {p2})\n}}\n"
            ),
        )],
        expected: vec![],
    }
}

fn neg_reexports(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, &pkg_b) = rng.pick_pair(PACKAGES);
    let (op, _) = *rng.pick(OP_NAMES);
    let (ctrl, _) = *rng.pick(CONTROL_CALLER_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let unique_op = format!("{}{op}", capitalize(pkg_a));
    let decl_file = format!("{pkg_a}/{pkg_a}.go");

    EvalScenario {
        id: "go_29_neg_reexports".into(),
        language: Language::Go,
        category: Category::NegReexports,
        a_change: ChangeKind::Signature,
        description: format!(
            "Hard negative (re-export via package var): A changes {pkg_a}.{unique_op}; facade re-exports {pkg_b}.ImplOp as facade.{unique_op}; B calls facade.{unique_op}"
        ),
        base: vec![
            FileOp::write("go.mod", GO_MOD),
            FileOp::write(
                &decl_file,
                format!(
                    "package {pkg_a}\n\nfunc {unique_op}({p1}, {p2} string) bool {{\n\treturn {p1} != \"\" && {p2} != \"\"\n}}\n"
                ),
            ),
            FileOp::write(
                format!("{pkg_b}/{pkg_b}.go"),
                format!(
                    "package {pkg_b}\n\nfunc ImplOp({p1}, {p2} string) bool {{\n\treturn {p1} == {p2}\n}}\n"
                ),
            ),
            FileOp::write(
                "facade/facade.go",
                format!(
                    "package facade\n\nimport \"example.test/eval/{pkg_b}\"\n\nvar {unique_op} = {pkg_b}.ImplOp\n"
                ),
            ),
        ],
        a: vec![FileOp::write(
            &decl_file,
            format!(
                "package {pkg_a}\n\nfunc {unique_op}({p1} string) bool {{\n\treturn {p1} != \"\"\n}}\n"
            ),
        )],
        b: vec![FileOp::write(
            "api/facade_caller.go",
            format!(
                "package api\n\nimport \"example.test/eval/facade\"\n\nfunc {ctrl}({p1}, {p2} string) bool {{\n\treturn facade.{unique_op}({p1}, {p2})\n}}\n"
            ),
        )],
        expected: vec![],
    }
}

fn neg_same_method_diff_types(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, _) = rng.pick_pair(PACKAGES);
    let (op, _) = *rng.pick(OP_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);
    let pad = pad_lines(6);

    let decl_file = format!("{pkg_a}/clients.go");

    EvalScenario {
        id: "go_30_neg_same_method_diff_types".into(),
        language: Language::Go,
        category: Category::NegSameMethodDiffTypes,
        a_change: ChangeKind::Signature,
        description: format!(
            "Hard negative (same-named method on different types): A changes (*PrimaryClient).{op} only; B calls (*FallbackClient).{op} cross-pkg and same-file"
        ),
        base: vec![
            FileOp::write("go.mod", GO_MOD),
            FileOp::write(
                &decl_file,
                format!(
                    "package {pkg_a}\n\ntype PrimaryClient struct{{}}\n\nfunc (c *PrimaryClient) {op}({p1}, {p2} string) bool {{\n\treturn {p1} != \"\" && {p2} != \"\"\n}}\n\n{pad}type FallbackClient struct{{}}\n\nfunc (c *FallbackClient) {op}({p1}, {p2} string) bool {{\n\treturn {p1} == {p2}\n}}\n"
                ),
            ),
        ],
        a: vec![FileOp::write(
            &decl_file,
            format!(
                "package {pkg_a}\n\ntype PrimaryClient struct{{}}\n\nfunc (c *PrimaryClient) {op}({p1} string) bool {{\n\treturn {p1} != \"\"\n}}\n\n{pad}type FallbackClient struct{{}}\n\nfunc (c *FallbackClient) {op}({p1}, {p2} string) bool {{\n\treturn {p1} == {p2}\n}}\n"
            ),
        )],
        b: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "package {pkg_a}\n\ntype PrimaryClient struct{{}}\n\nfunc (c *PrimaryClient) {op}({p1}, {p2} string) bool {{\n\treturn {p1} != \"\" && {p2} != \"\"\n}}\n\n{pad}type FallbackClient struct{{}}\n\nfunc (c *FallbackClient) {op}({p1}, {p2} string) bool {{\n\treturn {p1} == {p2}\n}}\n\nfunc RunFallbackLocal({p1}, {p2} string) bool {{\n\tc := &FallbackClient{{}}\n\treturn c.{op}({p1}, {p2})\n}}\n"
                ),
            ),
            FileOp::write(
                "api/fallback_flow.go",
                format!(
                    "package api\n\nimport \"example.test/eval/{pkg_a}\"\n\nfunc RunFallbackCross({p1}, {p2} string) bool {{\n\tc := &{pkg_a}.FallbackClient{{}}\n\treturn c.{op}({p1}, {p2})\n}}\n"
                ),
            ),
        ],
        expected: vec![],
    }
}

fn neg_generics(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, &pkg_b) = rng.pick_pair(PACKAGES);
    let (op, _) = *rng.pick(OP_NAMES);
    let (ctrl, _) = *rng.pick(CONTROL_CALLER_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let decl_file = format!("{pkg_a}/codec.go");
    let ctrl_decl_file = format!("{pkg_b}/codec.go");

    EvalScenario {
        id: "go_31_neg_generics".into(),
        language: Language::Go,
        category: Category::NegGenerics,
        a_change: ChangeKind::Signature,
        description: format!(
            "Hard negative (generics): A changes generic {pkg_a}.{op}[T] & Box[T].Unwrap; B calls unchanged {pkg_b}.{op}[string] & {pkg_b}.Box[string].Unwrap"
        ),
        base: vec![
            FileOp::write("go.mod", GO_MOD),
            FileOp::write(
                &decl_file,
                format!(
                    "package {pkg_a}\n\nfunc {op}[T comparable](item T, tag string) bool {{\n\tvar zero T\n\treturn item != zero && tag != \"\"\n}}\n\ntype Box[T any] struct{{}}\n\nfunc (b *Box[T]) Unwrap(v T, tag string) T {{\n\t_ = tag\n\treturn v\n}}\n"
                ),
            ),
            FileOp::write(
                &ctrl_decl_file,
                format!(
                    "package {pkg_b}\n\nfunc {op}[T comparable](item T, tag string) bool {{\n\tvar zero T\n\treturn item == zero || tag != \"\"\n}}\n\ntype Box[T any] struct{{}}\n\nfunc (b *Box[T]) Unwrap(v T, tag string) T {{\n\t_ = tag\n\treturn v\n}}\n"
                ),
            ),
        ],
        a: vec![FileOp::write(
            &decl_file,
            format!(
                "package {pkg_a}\n\nfunc {op}[T comparable](item T) bool {{\n\tvar zero T\n\treturn item != zero\n}}\n\ntype Box[T any] struct{{}}\n\nfunc (b *Box[T]) Unwrap(v T) T {{\n\treturn v\n}}\n"
            ),
        )],
        b: vec![FileOp::write(
            "api/generic_neg.go",
            format!(
                "package api\n\nimport \"example.test/eval/{pkg_b}\"\n\nfunc {ctrl}({p1}, {p2} string) bool {{\n\tb := &{pkg_b}.Box[string]{{}}\n\tv := b.Unwrap({p1}, {p2})\n\treturn {pkg_b}.{op}[string](v, {p2})\n}}\n"
            ),
        )],
        expected: vec![],
    }
}
