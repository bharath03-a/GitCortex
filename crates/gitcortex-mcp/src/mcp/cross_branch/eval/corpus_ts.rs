//! Deterministic TypeScript two-agent scenarios (31 categories: 15 baseline + 10 structural positive + 6 adversarial hard negative).
use super::{
    capitalize, Category, ChangeKind, EvalScenario, ExpectedInteraction, FileOp, Language,
    SeededRng, CONTROL_CALLER_NAMES, EXISTING1_NAMES, EXISTING2_NAMES, FIELD_PAIRS, HELPER_NAMES,
    IFACE_SETS, NEW_CALLER1_NAMES, NEW_CALLER2_NAMES, OP_NAMES, PACKAGES, PARAM_PAIRS,
    SIBLING_OP_NAMES, STRUCT_NAMES,
};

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
    let (_, op) = *rng.pick(OP_NAMES);
    let (_, existing) = *rng.pick(EXISTING1_NAMES);
    let (_, new_caller) = *rng.pick(NEW_CALLER1_NAMES);
    let (_, ctrl_caller) = *rng.pick(CONTROL_CALLER_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let decl_file = format!("src/{pkg_a}/service.ts");
    let ctrl_decl_file = format!("src/{pkg_b}/service.ts");
    let caller_file = format!("src/api/{}.ts", new_caller.to_lowercase());

    EvalScenario {
        id: "ts_01_sig_new_caller".into(),
        language: Language::TypeScript,
        category: Category::SigNewCaller,
        a_change: ChangeKind::Signature,
        description: format!(
            "A drops 2nd param of {pkg_a}.{op}; B adds {new_caller} -> {pkg_a}.{op} and control {ctrl_caller} -> {pkg_b}.{op}"
        ),
        base: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "export function {op}({p1}: string, {p2}: string): boolean {{\n  return {p1}.length > 0 && {p2}.length > 0;\n}}\n"
                ),
            ),
            FileOp::write(
                &ctrl_decl_file,
                format!(
                    "export function {op}({p1}: string, {p2}: string): boolean {{\n  return {p1} === {p2};\n}}\n"
                ),
            ),
            FileOp::write(
                "src/api/existing.ts",
                format!(
                    "import {{ {op} }} from \"../{pkg_a}/service\";\n\nexport function {existing}({p1}: string, {p2}: string): boolean {{\n  return {op}({p1}, {p2});\n}}\n"
                ),
            ),
        ],
        a: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "export function {op}({p1}: string): boolean {{\n  return {p1}.length > 0;\n}}\n"
                ),
            ),
            FileOp::write(
                "src/api/existing.ts",
                format!(
                    "import {{ {op} }} from \"../{pkg_a}/service\";\n\nexport function {existing}({p1}: string, _{p2}: string): boolean {{\n  return {op}({p1});\n}}\n"
                ),
            ),
        ],
        b: vec![
            FileOp::write(
                &caller_file,
                format!(
                    "import {{ {op} }} from \"../{pkg_a}/service\";\n\nexport function {new_caller}({p1}: string, {p2}: string): boolean {{\n  return {op}({p1}, {p2});\n}}\n"
                ),
            ),
            FileOp::write(
                "src/api/control.ts",
                format!(
                    "import {{ {op} }} from \"../{pkg_b}/service\";\n\nexport function {ctrl_caller}({p1}: string, {p2}: string): boolean {{\n  return {op}({p1}, {p2});\n}}\n"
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
    let (_, op) = *rng.pick(OP_NAMES);
    let (_, sib) = *rng.pick(SIBLING_OP_NAMES);
    let (_, existing) = *rng.pick(EXISTING1_NAMES);
    let (_, caller1) = *rng.pick(NEW_CALLER1_NAMES);
    let (_, caller2) = *rng.pick(NEW_CALLER2_NAMES);
    let (_, helper) = *rng.pick(HELPER_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let decl_file = format!("src/{pkg_a}/service.ts");
    let c1_file = format!("src/api/{}.ts", caller1.to_lowercase());
    let c2_file = format!("src/api/{}.ts", caller2.to_lowercase());

    EvalScenario {
        id: "ts_02_sig_multi_caller".into(),
        language: Language::TypeScript,
        category: Category::SigMultiCaller,
        a_change: ChangeKind::Signature,
        description: format!(
            "A adds 3rd param to {pkg_a}.{op} (keeps {sib} unchanged); B adds 2 callers to {op} + decoy to {sib}"
        ),
        base: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "export function {op}({p1}: string, {p2}: string): boolean {{\n  return {p1}.length > 0 && {p2}.length > 0;\n}}\n\nexport function {sib}({p1}: string): string {{\n  return `{pkg_a}:${{{p1}}}`;\n}}\n"
                ),
            ),
            FileOp::write(
                format!("src/{pkg_b}/service.ts"),
                format!(
                    "export function {op}({p1}: string, {p2}: string): boolean {{\n  return {p1} === {p2};\n}}\n"
                ),
            ),
            FileOp::write(
                "src/api/existing.ts",
                format!(
                    "import {{ {op} }} from \"../{pkg_a}/service\";\n\nexport function {existing}({p1}: string, {p2}: string): boolean {{\n  return {op}({p1}, {p2});\n}}\n"
                ),
            ),
        ],
        a: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "export function {op}({p1}: string, {p2}: string, strict: boolean): boolean {{\n  if (strict) {{\n    return {p1}.length > 2 && {p2}.length > 0;\n  }}\n  return {p1}.length > 0 && {p2}.length > 0;\n}}\n\nexport function {sib}({p1}: string): string {{\n  return `{pkg_a}:${{{p1}}}`;\n}}\n"
                ),
            ),
            FileOp::write(
                "src/api/existing.ts",
                format!(
                    "import {{ {op} }} from \"../{pkg_a}/service\";\n\nexport function {existing}({p1}: string, {p2}: string): boolean {{\n  return {op}({p1}, {p2}, true);\n}}\n"
                ),
            ),
        ],
        b: vec![
            FileOp::write(
                &c1_file,
                format!(
                    "import {{ {op} }} from \"../{pkg_a}/service\";\n\nexport function {caller1}({p1}: string, {p2}: string): boolean {{\n  return {op}({p1}, {p2});\n}}\n"
                ),
            ),
            FileOp::write(
                &c2_file,
                format!(
                    "import {{ {op} }} from \"../{pkg_a}/service\";\n\nexport function {caller2}({p1}: string, {p2}: string): boolean {{\n  return {op}({p2}, {p1});\n}}\n"
                ),
            ),
            FileOp::write(
                "src/api/decoy.ts",
                format!(
                    "import {{ {sib} }} from \"../{pkg_a}/service\";\n\nexport function {helper}({p1}: string): string {{\n  return {sib}({p1});\n}}\n"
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
    let (_, op) = *rng.pick(OP_NAMES);
    let (_, existing) = *rng.pick(EXISTING1_NAMES);
    let (_, new_caller) = *rng.pick(NEW_CALLER1_NAMES);
    let (_, ctrl_caller) = *rng.pick(CONTROL_CALLER_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let decl_file = format!("src/{pkg_a}/service.ts");
    let caller_file = format!("src/api/{}.ts", new_caller.to_lowercase());

    EvalScenario {
        id: "ts_03_body_new_caller".into(),
        language: Language::TypeScript,
        category: Category::BodyNewCaller,
        a_change: ChangeKind::Body,
        description: format!(
            "A changes body only of {pkg_a}.{op}; B adds {new_caller} -> {pkg_a}.{op} and control {ctrl_caller} -> {pkg_b}.{op}"
        ),
        base: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "export function {op}({p1}: string, {p2}: string): boolean {{\n  return {p1}.length > 0 && {p2}.length > 0;\n}}\n"
                ),
            ),
            FileOp::write(
                format!("src/{pkg_b}/service.ts"),
                format!(
                    "export function {op}({p1}: string, {p2}: string): boolean {{\n  return {p1} === {p2};\n}}\n"
                ),
            ),
            FileOp::write(
                "src/api/existing.ts",
                format!(
                    "import {{ {op} }} from \"../{pkg_a}/service\";\n\nexport function {existing}({p1}: string, {p2}: string): boolean {{\n  return {op}({p1}, {p2});\n}}\n"
                ),
            ),
        ],
        a: vec![FileOp::write(
            &decl_file,
            format!(
                "export function {op}({p1}: string, {p2}: string): boolean {{\n  return {p1}.length >= 4 && {p2}.length >= 2 && {p1} !== {p2};\n}}\n"
            ),
        )],
        b: vec![
            FileOp::write(
                &caller_file,
                format!(
                    "import {{ {op} }} from \"../{pkg_a}/service\";\n\nexport function {new_caller}({p1}: string, {p2}: string): boolean {{\n  return {op}({p1}, {p2});\n}}\n"
                ),
            ),
            FileOp::write(
                "src/api/control.ts",
                format!(
                    "import {{ {op} }} from \"../{pkg_b}/service\";\n\nexport function {ctrl_caller}({p1}: string, {p2}: string): boolean {{\n  return {op}({p1}, {p2});\n}}\n"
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
    let class_name = *rng.pick(STRUCT_NAMES);
    let (_, _, old_field, new_field) = *rng.pick(FIELD_PAIRS);
    let (_, existing) = *rng.pick(EXISTING1_NAMES);
    let (_, new_caller) = *rng.pick(NEW_CALLER1_NAMES);
    let (_, ctrl_caller) = *rng.pick(CONTROL_CALLER_NAMES);

    let decl_file = format!("src/{pkg_a}/model.ts");
    let caller_file = format!("src/api/{}.ts", new_caller.to_lowercase());

    EvalScenario {
        id: "ts_04_field_change".into(),
        language: Language::TypeScript,
        category: Category::FieldChange,
        a_change: ChangeKind::Field,
        description: format!(
            "A renames class field {pkg_a}.{class_name}.{old_field} -> {new_field}; B instantiates new {class_name}() and sets .{old_field}"
        ),
        base: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "export class {class_name} {{\n  label: string = \"default\";\n  {old_field}: number = 1;\n}}\n"
                ),
            ),
            FileOp::write(
                format!("src/{pkg_b}/model.ts"),
                format!(
                    "export class {class_name} {{\n  label: string = \"default\";\n  {old_field}: number = 1;\n}}\n"
                ),
            ),
            FileOp::write(
                "src/api/existing.ts",
                format!(
                    "import {{ {class_name} }} from \"../{pkg_a}/model\";\n\nexport function {existing}(label: string, v: number): {class_name} {{\n  const item = new {class_name}();\n  item.label = label;\n  item.{old_field} = v;\n  return item;\n}}\n"
                ),
            ),
        ],
        a: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "export class {class_name} {{\n  label: string = \"default\";\n  {new_field}: number = 1;\n}}\n"
                ),
            ),
            FileOp::write(
                "src/api/existing.ts",
                format!(
                    "import {{ {class_name} }} from \"../{pkg_a}/model\";\n\nexport function {existing}(label: string, v: number): {class_name} {{\n  const item = new {class_name}();\n  item.label = label;\n  item.{new_field} = v;\n  return item;\n}}\n"
                ),
            ),
        ],
        b: vec![
            FileOp::write(
                &caller_file,
                format!(
                    "import {{ {class_name} }} from \"../{pkg_a}/model\";\n\nexport function {new_caller}(label: string, v: number): {class_name} {{\n  const item = new {class_name}();\n  item.label = label;\n  item.{old_field} = v;\n  return item;\n}}\n"
                ),
            ),
            FileOp::write(
                "src/api/control.ts",
                format!(
                    "import {{ {class_name} }} from \"../{pkg_b}/model\";\n\nexport function {ctrl_caller}(label: string, v: number): {class_name} {{\n  const item = new {class_name}();\n  item.label = label;\n  item.{old_field} = v;\n  return item;\n}}\n"
                ),
            ),
        ],
        expected: vec![ExpectedInteraction {
            caller_file,
            caller_name: new_caller.into(),
            decl_base_file: decl_file.clone(),
            decl_a_file: decl_file,
            decl_name: class_name.into(),
            allow_identified: true,
            note: "B constructs A's class and writes renamed field".into(),
        }],
    }
}

fn removal_new_caller(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, &pkg_b) = rng.pick_pair(PACKAGES);
    let (_, op) = *rng.pick(OP_NAMES);
    let (_, sib) = *rng.pick(SIBLING_OP_NAMES);
    let (_, existing) = *rng.pick(EXISTING1_NAMES);
    let (_, new_caller) = *rng.pick(NEW_CALLER1_NAMES);
    let (_, ctrl_caller) = *rng.pick(CONTROL_CALLER_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let decl_file = format!("src/{pkg_a}/service.ts");
    let caller_file = format!("src/api/{}.ts", new_caller.to_lowercase());

    EvalScenario {
        id: "ts_05_removal_new_caller".into(),
        language: Language::TypeScript,
        category: Category::RemovalNewCaller,
        a_change: ChangeKind::Removal,
        description: format!(
            "A removes {pkg_a}.{op}; B adds {new_caller} calling {pkg_a}.{op} and control {ctrl_caller} -> {pkg_b}.{op}"
        ),
        base: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "export function {op}({p1}: string, {p2}: string): boolean {{\n  return {p1}.length > 0 && {p2}.length > 0;\n}}\n\nexport function {sib}({p1}: string): boolean {{\n  return {p1}.length > 0;\n}}\n"
                ),
            ),
            FileOp::write(
                format!("src/{pkg_b}/service.ts"),
                format!(
                    "export function {op}({p1}: string, {p2}: string): boolean {{\n  return {p1} === {p2};\n}}\n"
                ),
            ),
            FileOp::write(
                "src/api/existing.ts",
                format!(
                    "import {{ {op} }} from \"../{pkg_a}/service\";\n\nexport function {existing}({p1}: string, {p2}: string): boolean {{\n  return {op}({p1}, {p2});\n}}\n"
                ),
            ),
        ],
        a: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "export function {sib}({p1}: string): boolean {{\n  return {p1}.length > 0;\n}}\n"
                ),
            ),
            FileOp::write(
                "src/api/existing.ts",
                format!(
                    "import {{ {sib} }} from \"../{pkg_a}/service\";\n\nexport function {existing}({p1}: string, _{p2}: string): boolean {{\n  return {sib}({p1});\n}}\n"
                ),
            ),
        ],
        b: vec![
            FileOp::write(
                &caller_file,
                format!(
                    "import {{ {op} }} from \"../{pkg_a}/service\";\n\nexport function {new_caller}({p1}: string, {p2}: string): boolean {{\n  return {op}({p1}, {p2});\n}}\n"
                ),
            ),
            FileOp::write(
                "src/api/control.ts",
                format!(
                    "import {{ {op} }} from \"../{pkg_b}/service\";\n\nexport function {ctrl_caller}({p1}: string, {p2}: string): boolean {{\n  return {op}({p1}, {p2});\n}}\n"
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
    let (_, op) = *rng.pick(OP_NAMES);
    let (_, sib) = *rng.pick(SIBLING_OP_NAMES);
    let (_, existing) = *rng.pick(EXISTING1_NAMES);
    let (_, new_caller) = *rng.pick(NEW_CALLER1_NAMES);
    let (_, ctrl_caller) = *rng.pick(CONTROL_CALLER_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let base_decl_file = format!("src/{pkg_a}/service.ts");
    let moved_decl_file = format!("src/{pkg_a}/moved_op.ts");
    let caller_file = format!("src/api/{}.ts", new_caller.to_lowercase());

    EvalScenario {
        id: "ts_06_move_new_caller".into(),
        language: Language::TypeScript,
        category: Category::MoveNewCaller,
        a_change: ChangeKind::Move,
        description: format!(
            "A moves {op} from {base_decl_file} to {moved_decl_file}; B adds {new_caller} importing from {base_decl_file}"
        ),
        base: vec![
            FileOp::write(
                &base_decl_file,
                format!(
                    "export function {op}({p1}: string, {p2}: string): boolean {{\n  return {p1}.length > 0 && {p2}.length > 0;\n}}\n\nexport function {sib}({p1}: string): boolean {{\n  return {p1}.length > 0;\n}}\n"
                ),
            ),
            FileOp::write(
                format!("src/{pkg_b}/service.ts"),
                format!(
                    "export function {op}({p1}: string, {p2}: string): boolean {{\n  return {p1} === {p2};\n}}\n"
                ),
            ),
            FileOp::write(
                "src/api/existing.ts",
                format!(
                    "import {{ {op} }} from \"../{pkg_a}/service\";\n\nexport function {existing}({p1}: string, {p2}: string): boolean {{\n  return {op}({p1}, {p2});\n}}\n"
                ),
            ),
        ],
        a: vec![
            FileOp::write(
                &base_decl_file,
                format!(
                    "export function {sib}({p1}: string): boolean {{\n  return {p1}.length > 0;\n}}\n"
                ),
            ),
            FileOp::write(
                &moved_decl_file,
                format!(
                    "export function {op}({p1}: string, {p2}: string): boolean {{\n  return {p1}.length > 0 && {p2}.length > 0;\n}}\n"
                ),
            ),
            FileOp::write(
                "src/api/existing.ts",
                format!(
                    "import {{ {op} }} from \"../{pkg_a}/moved_op\";\n\nexport function {existing}({p1}: string, {p2}: string): boolean {{\n  return {op}({p1}, {p2});\n}}\n"
                ),
            ),
        ],
        b: vec![
            FileOp::write(
                &caller_file,
                format!(
                    "import {{ {op} }} from \"../{pkg_a}/service\";\n\nexport function {new_caller}({p1}: string, {p2}: string): boolean {{\n  return {op}({p1}, {p2});\n}}\n"
                ),
            ),
            FileOp::write(
                "src/api/control.ts",
                format!(
                    "import {{ {op} }} from \"../{pkg_b}/service\";\n\nexport function {ctrl_caller}({p1}: string, {p2}: string): boolean {{\n  return {op}({p1}, {p2});\n}}\n"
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
            note: "new call on B importing function A moved to another module".into(),
        }],
    }
}

fn existing_caller_edited(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, _) = rng.pick_pair(PACKAGES);
    let (_, op) = *rng.pick(OP_NAMES);
    let (_, existing1) = *rng.pick(EXISTING1_NAMES);
    let (_, existing2) = *rng.pick(EXISTING2_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let decl_file = format!("src/{pkg_a}/service.ts");

    EvalScenario {
        id: "ts_07_existing_caller_edited".into(),
        language: Language::TypeScript,
        category: Category::ExistingCallerEdited,
        a_change: ChangeKind::Signature,
        description: format!(
            "A drops 2nd param of {pkg_a}.{op}; B edits existing caller {existing2}, leaves {existing1} untouched"
        ),
        base: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "export function {op}({p1}: string, {p2}: string): boolean {{\n  return {p1}.length > 0 && {p2}.length > 0;\n}}\n"
                ),
            ),
            FileOp::write(
                "src/api/existing_one.ts",
                format!(
                    "import {{ {op} }} from \"../{pkg_a}/service\";\n\nexport function {existing1}({p1}: string, {p2}: string): boolean {{\n  return {op}({p1}, {p2});\n}}\n"
                ),
            ),
            FileOp::write(
                "src/api/existing_two.ts",
                format!(
                    "import {{ {op} }} from \"../{pkg_a}/service\";\n\nexport function {existing2}({p1}: string, {p2}: string): boolean {{\n  return {op}({p1}, {p2});\n}}\n"
                ),
            ),
        ],
        a: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "export function {op}({p1}: string): boolean {{\n  return {p1}.length > 0;\n}}\n"
                ),
            ),
            FileOp::write(
                "src/api/existing_one.ts",
                format!(
                    "import {{ {op} }} from \"../{pkg_a}/service\";\n\nexport function {existing1}({p1}: string, _{p2}: string): boolean {{\n  return {op}({p1});\n}}\n"
                ),
            ),
        ],
        b: vec![FileOp::write(
            "src/api/existing_two.ts",
            format!(
                "import {{ {op} }} from \"../{pkg_a}/service\";\n\nexport function {existing2}({p1}: string, {p2}: string): boolean {{\n  return {op}({p1}, {p2}) && {op}({p2}, {p1});\n}}\n"
            ),
        )],
        expected: vec![ExpectedInteraction {
            caller_file: "src/api/existing_two.ts".into(),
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
    let (_, op) = *rng.pick(OP_NAMES);
    let (_, existing) = *rng.pick(EXISTING1_NAMES);
    let (_, ctrl_caller) = *rng.pick(CONTROL_CALLER_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let decl_file = format!("src/{pkg_a}/service.ts");

    EvalScenario {
        id: "ts_08_neg_same_name_only".into(),
        language: Language::TypeScript,
        category: Category::NegSameNameOnly,
        a_change: ChangeKind::Signature,
        description: format!(
            "Hard negative: A changes {pkg_a}.{op}; B calls only same-named {pkg_b}.{op}"
        ),
        base: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "export function {op}({p1}: string, {p2}: string): boolean {{\n  return {p1}.length > 0 && {p2}.length > 0;\n}}\n"
                ),
            ),
            FileOp::write(
                format!("src/{pkg_b}/service.ts"),
                format!(
                    "export function {op}({p1}: string, {p2}: string): boolean {{\n  return {p1} === {p2};\n}}\n"
                ),
            ),
            FileOp::write(
                "src/api/existing.ts",
                format!(
                    "import {{ {op} }} from \"../{pkg_a}/service\";\n\nexport function {existing}({p1}: string, {p2}: string): boolean {{\n  return {op}({p1}, {p2});\n}}\n"
                ),
            ),
        ],
        a: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "export function {op}({p1}: string): boolean {{\n  return {p1}.length > 0;\n}}\n"
                ),
            ),
            FileOp::write(
                "src/api/existing.ts",
                format!(
                    "import {{ {op} }} from \"../{pkg_a}/service\";\n\nexport function {existing}({p1}: string, _{p2}: string): boolean {{\n  return {op}({p1});\n}}\n"
                ),
            ),
        ],
        b: vec![FileOp::write(
            "src/api/control.ts",
            format!(
                "import {{ {op} }} from \"../{pkg_b}/service\";\n\nexport function {ctrl_caller}({p1}: string, {p2}: string): boolean {{\n  return {op}({p1}, {p2});\n}}\n"
            ),
        )],
        expected: vec![],
    }
}

fn neg_untouched_and_lineshift(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, _) = rng.pick_pair(PACKAGES);
    let (_, op) = *rng.pick(OP_NAMES);
    let (_, existing1) = *rng.pick(EXISTING1_NAMES);
    let (_, existing2) = *rng.pick(EXISTING2_NAMES);
    let (_, helper) = *rng.pick(HELPER_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);
    let pad = pad_lines(rng.usize(4) + 3);

    let decl_file = format!("src/{pkg_a}/service.ts");

    EvalScenario {
        id: "ts_09_neg_untouched_and_lineshift".into(),
        language: Language::TypeScript,
        category: Category::NegUntouchedAndLineShift,
        a_change: ChangeKind::Signature,
        description: format!(
            "Hard negative: {existing1} untouched; {existing2} shifted down by unrelated {helper} and spacer lines"
        ),
        base: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "export function {op}({p1}: string, {p2}: string): boolean {{\n  return {p1}.length > 0 && {p2}.length > 0;\n}}\n"
                ),
            ),
            FileOp::write(
                "src/api/existing_one.ts",
                format!(
                    "import {{ {op} }} from \"../{pkg_a}/service\";\n\nexport function {existing1}({p1}: string, {p2}: string): boolean {{\n  return {op}({p1}, {p2});\n}}\n"
                ),
            ),
            FileOp::write(
                "src/api/existing_two.ts",
                format!(
                    "import {{ {op} }} from \"../{pkg_a}/service\";\n\nexport function {existing2}({p1}: string, {p2}: string): boolean {{\n  return {op}({p1}, {p2});\n}}\n"
                ),
            ),
        ],
        a: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "export function {op}({p1}: string): boolean {{\n  return {p1}.length > 0;\n}}\n"
                ),
            ),
            FileOp::write(
                "src/api/existing_one.ts",
                format!(
                    "import {{ {op} }} from \"../{pkg_a}/service\";\n\nexport function {existing1}({p1}: string, _{p2}: string): boolean {{\n  return {op}({p1});\n}}\n"
                ),
            ),
        ],
        b: vec![FileOp::write(
            "src/api/existing_two.ts",
            format!(
                "import {{ {op} }} from \"../{pkg_a}/service\";\n\n{pad}export function {helper}(): string {{\n  return \"ok\";\n}}\n\nexport function {existing2}({p1}: string, {p2}: string): boolean {{\n  return {op}({p1}, {p2});\n}}\n"
            ),
        )],
        expected: vec![],
    }
}

fn neg_comments_only(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, _) = rng.pick_pair(PACKAGES);
    let (_, op) = *rng.pick(OP_NAMES);
    let (_, existing1) = *rng.pick(EXISTING1_NAMES);
    let (_, existing2) = *rng.pick(EXISTING2_NAMES);
    let (_, helper) = *rng.pick(HELPER_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let decl_file = format!("src/{pkg_a}/service.ts");

    EvalScenario {
        id: "ts_10_neg_comments_only".into(),
        language: Language::TypeScript,
        category: Category::NegCommentsOnly,
        a_change: ChangeKind::Signature,
        description: format!(
            "Hard negative: B mentions {op} only in comments and JSDoc comments, no call added or changed"
        ),
        base: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "export function {op}({p1}: string, {p2}: string): boolean {{\n  return {p1}.length > 0 && {p2}.length > 0;\n}}\n"
                ),
            ),
            FileOp::write(
                "src/api/existing.ts",
                format!(
                    "import {{ {op} }} from \"../{pkg_a}/service\";\n\nexport function {existing1}({p1}: string, {p2}: string): boolean {{\n  return {op}({p1}, {p2});\n}}\n"
                ),
            ),
            FileOp::write(
                "src/api/notes.ts",
                format!(
                    "import {{ {op} }} from \"../{pkg_a}/service\";\n\nexport function {existing2}({p1}: string, {p2}: string): boolean {{\n  return {op}({p1}, {p2});\n}}\n"
                ),
            ),
        ],
        a: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "export function {op}({p1}: string): boolean {{\n  return {p1}.length > 0;\n}}\n"
                ),
            ),
            FileOp::write(
                "src/api/existing.ts",
                format!(
                    "import {{ {op} }} from \"../{pkg_a}/service\";\n\nexport function {existing1}({p1}: string, _{p2}: string): boolean {{\n  return {op}({p1});\n}}\n"
                ),
            ),
        ],
        b: vec![
            FileOp::write(
                "src/api/comment_only.ts",
                format!(
                    "// TODO: consider wiring {op}({p1}, {p2}) from {pkg_a}/service\nexport function {helper}({p1}: string, {p2}: string): boolean {{\n  // {op}({p1}, {p2});\n  /* {op}(\"a\", \"b\") */\n  return {p1}.length > 0 || {p2}.length > 0;\n}}\n"
                ),
            ),
            FileOp::write(
                "src/api/notes.ts",
                format!(
                    "import {{ {op} }} from \"../{pkg_a}/service\";\n\n/** Delegates to {op} in {pkg_a}. */\nexport function {existing2}({p1}: string, {p2}: string): boolean {{\n  return {op}({p1}, {p2});\n}}\n"
                ),
            ),
        ],
        expected: vec![],
    }
}

fn neg_dynamic_dispatch(rng: &mut SeededRng) -> EvalScenario {
    let (iface, _, method, impl_a, impl_b) = *rng.pick(IFACE_SETS);
    let (_, caller) = *rng.pick(NEW_CALLER1_NAMES);

    EvalScenario {
        id: "ts_11_neg_dynamic_dispatch".into(),
        language: Language::TypeScript,
        category: Category::NegDynamicDispatch,
        a_change: ChangeKind::Body,
        description: format!(
            "Dynamic dispatch: A changes {impl_a}.{method} body ({impl_b} unchanged); B calls target.{method}() via {iface}"
        ),
        base: vec![
            FileOp::write(
                "src/dispatch/contract.ts",
                format!("export interface {iface} {{\n  {method}(input: string): string;\n}}\n"),
            ),
            FileOp::write(
                "src/alpha/impl.ts",
                format!(
                    "import {{ {iface} }} from \"../dispatch/contract\";\n\nexport class {impl_a} implements {iface} {{\n  {method}(input: string): string {{\n    return `alpha:${{input}}`;\n  }}\n}}\n"
                ),
            ),
            FileOp::write(
                "src/beta/impl.ts",
                format!(
                    "import {{ {iface} }} from \"../dispatch/contract\";\n\nexport class {impl_b} implements {iface} {{\n  {method}(input: string): string {{\n    return `beta:${{input}}`;\n  }}\n}}\n"
                ),
            ),
        ],
        a: vec![FileOp::write(
            "src/alpha/impl.ts",
            format!(
                "import {{ {iface} }} from \"../dispatch/contract\";\n\nexport class {impl_a} implements {iface} {{\n  {method}(input: string): string {{\n    return `alpha-v2:${{input}}`;\n  }}\n}}\n"
            ),
        )],
        b: vec![FileOp::write(
            "src/api/dispatch.ts",
            format!(
                "import {{ {iface} }} from \"../dispatch/contract\";\n\nexport function {caller}(target: {iface}, input: string): string {{\n  return target.{method}(input);\n}}\n"
            ),
        )],
        expected: vec![ExpectedInteraction {
            caller_file: "src/api/dispatch.ts".into(),
            caller_name: caller.into(),
            decl_base_file: "src/alpha/impl.ts".into(),
            decl_a_file: "src/alpha/impl.ts".into(),
            decl_name: method.into(),
            allow_identified: false,
            note: "interface call target between ImplA and ImplB is statically unknowable; must be potential, never identified".into(),
        }],
    }
}

fn overlap_shared_file(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, &pkg_b) = rng.pick_pair(PACKAGES);
    let (_, op) = *rng.pick(OP_NAMES);
    let (_, existing1) = *rng.pick(EXISTING1_NAMES);
    let (_, existing2) = *rng.pick(EXISTING2_NAMES);
    let (_, helper) = *rng.pick(HELPER_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);
    let pad = pad_lines(rng.usize(3) + 4);

    let decl_file = format!("src/{pkg_a}/service.ts");

    EvalScenario {
        id: "ts_12_overlap_shared_file".into(),
        language: Language::TypeScript,
        category: Category::OverlapSharedFile,
        a_change: ChangeKind::Signature,
        description: format!(
            "Shared file src/api/shared.ts: A edits {existing1} for {pkg_a}.{op}; B rebinds {existing2} from {pkg_b}.{op} to {pkg_a}.{op}"
        ),
        base: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "export function {op}({p1}: string, {p2}: string): boolean {{\n  return {p1}.length > 0 && {p2}.length > 0;\n}}\n"
                ),
            ),
            FileOp::write(
                format!("src/{pkg_b}/service.ts"),
                format!(
                    "export function {op}({p1}: string, {p2}: string): boolean {{\n  return {p1} === {p2};\n}}\n"
                ),
            ),
            FileOp::write(
                "src/api/shared.ts",
                format!(
                    "import * as {pkg_a} from \"../{pkg_a}/service\";\nimport * as {pkg_b} from \"../{pkg_b}/service\";\n\nexport function {existing1}({p1}: string, {p2}: string): boolean {{\n  return {pkg_a}.{op}({p1}, {p2});\n}}\n\n{pad}export function {helper}(): string {{\n  return \"shared\";\n}}\n\nexport function {existing2}({p1}: string, {p2}: string): boolean {{\n  return {pkg_b}.{op}({p1}, {p2});\n}}\n"
                ),
            ),
        ],
        a: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "export function {op}({p1}: string): boolean {{\n  return {p1}.length > 0;\n}}\n"
                ),
            ),
            FileOp::write(
                "src/api/shared.ts",
                format!(
                    "import * as {pkg_a} from \"../{pkg_a}/service\";\nimport * as {pkg_b} from \"../{pkg_b}/service\";\n\nexport function {existing1}({p1}: string, _{p2}: string): boolean {{\n  return {pkg_a}.{op}({p1});\n}}\n\n{pad}export function {helper}(): string {{\n  return \"shared\";\n}}\n\nexport function {existing2}({p1}: string, {p2}: string): boolean {{\n  return {pkg_b}.{op}({p1}, {p2});\n}}\n"
                ),
            ),
        ],
        b: vec![FileOp::write(
            "src/api/shared.ts",
            format!(
                "import * as {pkg_a} from \"../{pkg_a}/service\";\n\nexport function {existing1}({p1}: string, {p2}: string): boolean {{\n  return {pkg_a}.{op}({p1}, {p2});\n}}\n\n{pad}export function {helper}(): string {{\n  return \"shared\";\n}}\n\nexport function {existing2}({p1}: string, {p2}: string): boolean {{\n  return {pkg_a}.{op}({p1}, {p2});\n}}\n"
            ),
        )],
        expected: vec![ExpectedInteraction {
            caller_file: "src/api/shared.ts".into(),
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
    let (_, op) = *rng.pick(OP_NAMES);
    let (_, existing1) = *rng.pick(EXISTING1_NAMES);
    let (_, helper) = *rng.pick(HELPER_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);
    let pad = pad_lines(rng.usize(3) + 4);

    let decl_file = format!("src/{pkg_a}/service.ts");

    EvalScenario {
        id: "ts_13_neg_overlap_pure".into(),
        language: Language::TypeScript,
        category: Category::NegOverlapPure,
        a_change: ChangeKind::Signature,
        description: format!(
            "Hard negative shared file: A edits {existing1} in src/api/shared.ts; B edits only unrelated {helper}"
        ),
        base: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "export function {op}({p1}: string, {p2}: string): boolean {{\n  return {p1}.length > 0 && {p2}.length > 0;\n}}\n"
                ),
            ),
            FileOp::write(
                "src/api/shared.ts",
                format!(
                    "import {{ {op} }} from \"../{pkg_a}/service\";\n\nexport function {existing1}({p1}: string, {p2}: string): boolean {{\n  return {op}({p1}, {p2});\n}}\n\n{pad}export function {helper}(): string {{\n  return \"v1\";\n}}\n"
                ),
            ),
        ],
        a: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "export function {op}({p1}: string): boolean {{\n  return {p1}.length > 0;\n}}\n"
                ),
            ),
            FileOp::write(
                "src/api/shared.ts",
                format!(
                    "import {{ {op} }} from \"../{pkg_a}/service\";\n\nexport function {existing1}({p1}: string, _{p2}: string): boolean {{\n  return {op}({p1});\n}}\n\n{pad}export function {helper}(): string {{\n  return \"v1\";\n}}\n"
                ),
            ),
        ],
        b: vec![FileOp::write(
            "src/api/shared.ts",
            format!(
                "import {{ {op} }} from \"../{pkg_a}/service\";\n\nexport function {existing1}({p1}: string, {p2}: string): boolean {{\n  return {op}({p1}, {p2});\n}}\n\n{pad}export function {helper}(): string {{\n  return \"v2\";\n}}\n\nexport function extraStatus(): number {{\n  return 200;\n}}\n"
            ),
        )],
        expected: vec![],
    }
}

fn sig_unique_symbol(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, _) = rng.pick_pair(PACKAGES);
    let (op_pascal, _) = *rng.pick(OP_NAMES);
    let (_, sib) = *rng.pick(SIBLING_OP_NAMES);
    let (_, existing) = *rng.pick(EXISTING1_NAMES);
    let (_, new_caller) = *rng.pick(NEW_CALLER1_NAMES);
    let (_, helper) = *rng.pick(HELPER_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let unique_op = format!("{pkg_a}{op_pascal}");
    let decl_file = format!("src/{pkg_a}/service.ts");
    let caller_file = format!("src/api/{}.ts", new_caller.to_lowercase());

    EvalScenario {
        id: "ts_14_sig_unique_symbol".into(),
        language: Language::TypeScript,
        category: Category::SigUniqueSymbol,
        a_change: ChangeKind::Signature,
        description: format!(
            "Unique symbol (no name collision): A drops 2nd param of {pkg_a}.{unique_op}; B adds {new_caller} -> {unique_op} and decoy {helper} -> {sib}"
        ),
        base: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "export function {unique_op}({p1}: string, {p2}: string): boolean {{\n  return {p1}.length > 0 && {p2}.length > 0;\n}}\n\nexport function {sib}({p1}: string): string {{\n  return `{pkg_a}:${{{p1}}}`;\n}}\n"
                ),
            ),
            FileOp::write(
                "src/api/existing.ts",
                format!(
                    "import {{ {unique_op} }} from \"../{pkg_a}/service\";\n\nexport function {existing}({p1}: string, {p2}: string): boolean {{\n  return {unique_op}({p1}, {p2});\n}}\n"
                ),
            ),
        ],
        a: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "export function {unique_op}({p1}: string): boolean {{\n  return {p1}.length > 0;\n}}\n\nexport function {sib}({p1}: string): string {{\n  return `{pkg_a}:${{{p1}}}`;\n}}\n"
                ),
            ),
            FileOp::write(
                "src/api/existing.ts",
                format!(
                    "import {{ {unique_op} }} from \"../{pkg_a}/service\";\n\nexport function {existing}({p1}: string, _{p2}: string): boolean {{\n  return {unique_op}({p1});\n}}\n"
                ),
            ),
        ],
        b: vec![
            FileOp::write(
                &caller_file,
                format!(
                    "import {{ {unique_op} }} from \"../{pkg_a}/service\";\n\nexport function {new_caller}({p1}: string, {p2}: string): boolean {{\n  return {unique_op}({p1}, {p2});\n}}\n"
                ),
            ),
            FileOp::write(
                "src/api/decoy.ts",
                format!(
                    "import {{ {sib} }} from \"../{pkg_a}/service\";\n\nexport function {helper}({p1}: string): string {{\n  return {sib}({p1});\n}}\n"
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
    let (_, op) = *rng.pick(OP_NAMES);
    let (_, existing) = *rng.pick(EXISTING1_NAMES);
    let (_, new_caller) = *rng.pick(NEW_CALLER1_NAMES);
    let (_, ctrl_caller) = *rng.pick(CONTROL_CALLER_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let cls_a = format!("{}Client", capitalize(pkg_a));
    let cls_b = format!("{}Client", capitalize(pkg_b));
    let decl_file = format!("src/{pkg_a}/client.ts");
    let ctrl_decl_file = format!("src/{pkg_b}/client.ts");
    let caller_file = format!("src/api/{}.ts", new_caller.to_lowercase());

    EvalScenario {
        id: "ts_15_method_sig_new_caller".into(),
        language: Language::TypeScript,
        category: Category::MethodSigNewCaller,
        a_change: ChangeKind::Signature,
        description: format!(
            "Concrete class method: A drops 2nd param of {cls_a}.{op}; B instantiates {cls_a} + control {cls_b}"
        ),
        base: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "export class {cls_a} {{\n  {op}({p1}: string, {p2}: string): boolean {{\n    return {p1}.length > 0 && {p2}.length > 0;\n  }}\n}}\n"
                ),
            ),
            FileOp::write(
                &ctrl_decl_file,
                format!(
                    "export class {cls_b} {{\n  {op}({p1}: string, {p2}: string): boolean {{\n    return {p1} === {p2};\n  }}\n}}\n"
                ),
            ),
            FileOp::write(
                "src/api/existing.ts",
                format!(
                    "import {{ {cls_a} }} from \"../{pkg_a}/client\";\n\nexport function {existing}({p1}: string, {p2}: string): boolean {{\n  const client = new {cls_a}();\n  return client.{op}({p1}, {p2});\n}}\n"
                ),
            ),
        ],
        a: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "export class {cls_a} {{\n  {op}({p1}: string): boolean {{\n    return {p1}.length > 0;\n  }}\n}}\n"
                ),
            ),
            FileOp::write(
                "src/api/existing.ts",
                format!(
                    "import {{ {cls_a} }} from \"../{pkg_a}/client\";\n\nexport function {existing}({p1}: string, _{p2}: string): boolean {{\n  const client = new {cls_a}();\n  return client.{op}({p1});\n}}\n"
                ),
            ),
        ],
        b: vec![
            FileOp::write(
                &caller_file,
                format!(
                    "import {{ {cls_a} }} from \"../{pkg_a}/client\";\n\nexport function {new_caller}({p1}: string, {p2}: string): boolean {{\n  const client = new {cls_a}();\n  return client.{op}({p1}, {p2});\n}}\n"
                ),
            ),
            FileOp::write(
                "src/api/control.ts",
                format!(
                    "import {{ {cls_b} }} from \"../{pkg_b}/client\";\n\nexport function {ctrl_caller}({p1}: string, {p2}: string): boolean {{\n  const client = new {cls_b}();\n  return client.{op}({p1}, {p2});\n}}\n"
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
            note: "new concrete instance method call on B to A's changed method".into(),
        }],
    }
}

// ── Round 2: structurally varied identified-eligible scenarios ────────────────

fn nested_pkg_multi_layer(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, &pkg_b) = rng.pick_pair(PACKAGES);
    let (_, op) = *rng.pick(OP_NAMES);
    let (_, existing) = *rng.pick(EXISTING1_NAMES);
    let (_, ctrl_caller) = *rng.pick(CONTROL_CALLER_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let decl_file = format!("src/domain/{pkg_a}/engine.ts");
    let ctrl_decl_file = format!("src/domain/{pkg_b}/engine.ts");

    EvalScenario {
        id: "ts_16_nested_pkg_multi_layer".into(),
        language: Language::TypeScript,
        category: Category::NestedPkgMultiLayer,
        a_change: ChangeKind::Signature,
        description: format!(
            "Nested src/domain/{pkg_a}: A changes {op} return type boolean -> Promise<boolean>; B adds callers in src/cli, src/workers, src/routes/v2 + colliding control"
        ),
        base: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "export function {op}({p1}: string, {p2}: string): boolean {{\n  return {p1}.length > 0 && {p2}.length > 0;\n}}\n"
                ),
            ),
            FileOp::write(
                &ctrl_decl_file,
                format!(
                    "export function {op}({p1}: string, {p2}: string): boolean {{\n  return {p1} === {p2};\n}}\n"
                ),
            ),
            FileOp::write(
                "src/api/existing.ts",
                format!(
                    "import {{ {op} }} from \"../domain/{pkg_a}/engine\";\n\nexport function {existing}({p1}: string, {p2}: string): boolean {{\n  return {op}({p1}, {p2});\n}}\n"
                ),
            ),
        ],
        a: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "export async function {op}({p1}: string, {p2}: string): Promise<boolean> {{\n  return {p1}.length > 0 && {p2}.length > 0;\n}}\n"
                ),
            ),
            FileOp::write(
                "src/api/existing.ts",
                format!(
                    "import {{ {op} }} from \"../domain/{pkg_a}/engine\";\n\nexport async function {existing}({p1}: string, {p2}: string): Promise<boolean> {{\n  return await {op}({p1}, {p2});\n}}\n"
                ),
            ),
        ],
        b: vec![
            FileOp::write(
                "src/cli/run.ts",
                format!(
                    "import {{ {op} }} from \"../domain/{pkg_a}/engine\";\n\nexport function runCli({p1}: string, {p2}: string): number {{\n  return {op}({p1}, {p2}) ? 0 : 1;\n}}\n"
                ),
            ),
            FileOp::write(
                "src/workers/job.ts",
                format!(
                    "import {{ {op} }} from \"../domain/{pkg_a}/engine\";\n\nexport function runJob({p1}: string, {p2}: string): boolean {{\n  const ok = {op}({p1}, {p2});\n  return ok;\n}}\n"
                ),
            ),
            FileOp::write(
                "src/routes/v2/handler.ts",
                format!(
                    "import {{ {op} }} from \"../../domain/{pkg_a}/engine\";\n\nexport function handleRoute({p1}: string, {p2}: string): boolean {{\n  return {op}({p1}, {p2});\n}}\n"
                ),
            ),
            FileOp::write(
                "src/routes/v2/ctrl.ts",
                format!(
                    "import {{ {op} }} from \"../../domain/{pkg_b}/engine\";\n\nexport function {ctrl_caller}({p1}: string, {p2}: string): boolean {{\n  return {op}({p1}, {p2});\n}}\n"
                ),
            ),
        ],
        expected: vec![
            ExpectedInteraction {
                caller_file: "src/cli/run.ts".into(),
                caller_name: "runCli".into(),
                decl_base_file: decl_file.clone(),
                decl_a_file: decl_file.clone(),
                decl_name: op.into(),
                allow_identified: true,
                note: "cli caller invoking async-converted nested domain function".into(),
            },
            ExpectedInteraction {
                caller_file: "src/workers/job.ts".into(),
                caller_name: "runJob".into(),
                decl_base_file: decl_file.clone(),
                decl_a_file: decl_file.clone(),
                decl_name: op.into(),
                allow_identified: true,
                note: "worker caller invoking async-converted nested domain function".into(),
            },
            ExpectedInteraction {
                caller_file: "src/routes/v2/handler.ts".into(),
                caller_name: "handleRoute".into(),
                decl_base_file: decl_file.clone(),
                decl_a_file: decl_file,
                decl_name: op.into(),
                allow_identified: true,
                note: "route handler invoking async-converted nested domain function".into(),
            },
        ],
    }
}

fn intra_file_new_caller(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, _) = rng.pick_pair(PACKAGES);
    let (_, existing) = *rng.pick(EXISTING1_NAMES);
    let (_, helper) = *rng.pick(HELPER_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);
    let pad = pad_lines(6);

    let decl_file = format!("src/{pkg_a}/pipeline.ts");

    EvalScenario {
        id: "ts_17_intra_file_new_caller".into(),
        language: Language::TypeScript,
        category: Category::IntraFileNewCaller,
        a_change: ChangeKind::Signature,
        description: format!(
            "Intra-file call in {decl_file}: A changes normalizeStep param string -> number; B appends function runPipeline & arrow fn runBatch"
        ),
        base: vec![FileOp::write(
            &decl_file,
            format!(
                "function normalizeStep({p1}: string, {p2}: string): string {{\n  return `${{{p1}}}:${{{p2}}}`;\n}}\n\nexport function {existing}({p1}: string, {p2}: string): string {{\n  return normalizeStep({p1}, {p2});\n}}\n\n{pad}export function {helper}(): string {{\n  return \"alive\";\n}}\n"
            ),
        )],
        a: vec![FileOp::write(
            &decl_file,
            format!(
                "function normalizeStep({p1}: string, {p2}: number): string {{\n  return {p2} > 0 ? {p1} : \"\";\n}}\n\nexport function {existing}({p1}: string, {p2}: string): string {{\n  return normalizeStep({p1}, {p2}.length);\n}}\n\n{pad}export function {helper}(): string {{\n  return \"alive\";\n}}\n"
            ),
        )],
        b: vec![FileOp::write(
            &decl_file,
            format!(
                "function normalizeStep({p1}: string, {p2}: string): string {{\n  return `${{{p1}}}:${{{p2}}}`;\n}}\n\nexport function {existing}({p1}: string, {p2}: string): string {{\n  return normalizeStep({p1}, {p2});\n}}\n\n{pad}export function {helper}(): string {{\n  return \"alive\";\n}}\n\nexport function runPipeline({p1}: string, {p2}: string): string {{\n  return normalizeStep({p1}, {p2});\n}}\n\nexport const runBatch = ({p1}: string, {p2}: string): string => {{\n  return normalizeStep({p2}, {p1});\n}};\n"
            ),
        )],
        expected: vec![
            ExpectedInteraction {
                caller_file: decl_file.clone(),
                caller_name: "runPipeline".into(),
                decl_base_file: decl_file.clone(),
                decl_a_file: decl_file.clone(),
                decl_name: "normalizeStep".into(),
                allow_identified: true,
                note: "same-file new function calling A's signature-changed helper".into(),
            },
            ExpectedInteraction {
                caller_file: decl_file.clone(),
                caller_name: "runBatch".into(),
                decl_base_file: decl_file.clone(),
                decl_a_file: decl_file,
                decl_name: "normalizeStep".into(),
                allow_identified: true,
                note: "same-file new arrow function calling A's signature-changed helper".into(),
            },
        ],
    }
}

fn aliased_or_static_import_call(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, _) = rng.pick_pair(PACKAGES);
    let (op_pascal, _) = *rng.pick(OP_NAMES);
    let (_, existing) = *rng.pick(EXISTING1_NAMES);
    let (_, c1) = *rng.pick(NEW_CALLER1_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let unique_op = format!("{pkg_a}{op_pascal}");
    let decl_file = format!("src/{pkg_a}/service.ts");

    EvalScenario {
        id: "ts_18_aliased_or_static_import_call".into(),
        language: Language::TypeScript,
        category: Category::AliasedOrStaticImportCall,
        a_change: ChangeKind::Signature,
        description: format!(
            "Aliased TS import: A adds 3rd param to {unique_op}; B imports `{{ {unique_op} as runTarget }}` and calls runTarget"
        ),
        base: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "export function {unique_op}({p1}: string, {p2}: string): boolean {{\n  return {p1}.length > 0 && {p2}.length > 0;\n}}\n"
                ),
            ),
            FileOp::write(
                "src/api/existing.ts",
                format!(
                    "import {{ {unique_op} }} from \"../{pkg_a}/service\";\n\nexport function {existing}({p1}: string, {p2}: string): boolean {{\n  return {unique_op}({p1}, {p2});\n}}\n"
                ),
            ),
        ],
        a: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "export function {unique_op}({p1}: string, {p2}: string, strict: boolean): boolean {{\n  return strict ? {p1}.length > 2 : {p2}.length > 0;\n}}\n"
                ),
            ),
            FileOp::write(
                "src/api/existing.ts",
                format!(
                    "import {{ {unique_op} }} from \"../{pkg_a}/service\";\n\nexport function {existing}({p1}: string, {p2}: string): boolean {{\n  return {unique_op}({p1}, {p2}, true);\n}}\n"
                ),
            ),
        ],
        b: vec![FileOp::write(
            "src/api/aliased.ts",
            format!(
                "import {{ {unique_op} as runTarget }} from \"../{pkg_a}/service\";\n\nexport function {c1}({p1}: string, {p2}: string): boolean {{\n  return runTarget({p1}, {p2});\n}}\n"
            ),
        )],
        expected: vec![ExpectedInteraction {
            caller_file: "src/api/aliased.ts".into(),
            caller_name: c1.into(),
            decl_base_file: decl_file.clone(),
            decl_a_file: decl_file,
            decl_name: unique_op,
            allow_identified: true,
            note: "aliased named import call runTarget -> A's changed export".into(),
        }],
    }
}

fn call_shapes_control_flow(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, _) = rng.pick_pair(PACKAGES);
    let ((op1_p, _), (op2_p, _)) = rng.pick_pair(OP_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let op1 = format!("{pkg_a}{op1_p}");
    let op2 = format!("{pkg_a}{op2_p}");
    let decl_file = format!("src/{pkg_a}/ops.ts");

    EvalScenario {
        id: "ts_19_call_shapes_control_flow".into(),
        language: Language::TypeScript,
        category: Category::CallShapesControlFlow,
        a_change: ChangeKind::Body,
        description: format!(
            "Varied TS call shapes (async/await, nested arg, map callback arrow): A changes {op1} & {op2} bodies; B adds asyncFlow, nestedFlow, callbackFlow"
        ),
        base: vec![FileOp::write(
            &decl_file,
            format!(
                "export function {op1}({p1}: string, {p2}: string): boolean {{\n  return {p1}.length > 0 && {p2}.length > 0;\n}}\n\nexport function {op2}({p1}: string, {p2}: string): boolean {{\n  return {p1}.length > {p2}.length;\n}}\n"
            ),
        )],
        a: vec![FileOp::write(
            &decl_file,
            format!(
                "export function {op1}({p1}: string, {p2}: string): boolean {{\n  return {p1}.length > 3 && {p2}.length > 3;\n}}\n\nexport function {op2}({p1}: string, {p2}: string): boolean {{\n  return {p1}.length >= {p2}.length + 2;\n}}\n"
            ),
        )],
        b: vec![
            FileOp::write(
                "src/api/async_flow.ts",
                format!(
                    "import {{ {op1} }} from \"../{pkg_a}/ops\";\n\nexport async function asyncFlow({p1}: string, {p2}: string): Promise<boolean> {{\n  return await Promise.resolve({op1}({p1}, {p2}));\n}}\n"
                ),
            ),
            FileOp::write(
                "src/api/nested_flow.ts",
                format!(
                    "import {{ {op2} }} from \"../{pkg_a}/ops\";\n\nfunction wrapResult(v: boolean): boolean {{\n  return !v;\n}}\n\nexport function nestedFlow({p1}: string, {p2}: string): boolean {{\n  return wrapResult({op2}({p1}, {p2}));\n}}\n"
                ),
            ),
            FileOp::write(
                "src/api/callback_flow.ts",
                format!(
                    "import {{ {op1} }} from \"../{pkg_a}/ops\";\n\nexport const callbackFlow = (items: string[], {p2}: string): boolean[] => {{\n  return items.map((x) => {op1}(x, {p2}));\n}};\n"
                ),
            ),
        ],
        expected: vec![
            ExpectedInteraction {
                caller_file: "src/api/async_flow.ts".into(),
                caller_name: "asyncFlow".into(),
                decl_base_file: decl_file.clone(),
                decl_a_file: decl_file.clone(),
                decl_name: op1.clone(),
                allow_identified: true,
                note: "async function calling body-changed export inside Promise.resolve".into(),
            },
            ExpectedInteraction {
                caller_file: "src/api/nested_flow.ts".into(),
                caller_name: "nestedFlow".into(),
                decl_base_file: decl_file.clone(),
                decl_a_file: decl_file.clone(),
                decl_name: op2,
                allow_identified: true,
                note: "nested call expression in argument position calling body-changed export".into(),
            },
            ExpectedInteraction {
                caller_file: "src/api/callback_flow.ts".into(),
                caller_name: "callbackFlow".into(),
                decl_base_file: decl_file.clone(),
                decl_a_file: decl_file,
                decl_name: op1,
                allow_identified: true,
                note: "arrow function map callback calling body-changed export".into(),
            },
        ],
    }
}

fn multi_decl_cross_pkg_fanin(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, _, &pkg_c) = rng.pick_triple(PACKAGES);
    let ((op1_p, _), (op2_p, _)) = rng.pick_pair(OP_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let op1 = format!("{pkg_a}{op1_p}");
    let op2 = format!("{pkg_c}{op2_p}");
    let decl_a = format!("src/{pkg_a}/service.ts");
    let decl_c = format!("src/{pkg_c}/rules.ts");

    EvalScenario {
        id: "ts_20_multi_decl_cross_pkg_fanin".into(),
        language: Language::TypeScript,
        category: Category::MultiDeclCrossPkgFanin,
        a_change: ChangeKind::Signature,
        description: format!(
            "Multi-module fan-in: A changes {op1} (sig) & {op2} (body); B adds runOrchestrator calling both + checkRule -> {op2}"
        ),
        base: vec![
            FileOp::write(
                &decl_a,
                format!(
                    "export function {op1}({p1}: string, {p2}: string): boolean {{\n  return {p1}.length > 0 && {p2}.length > 0;\n}}\n"
                ),
            ),
            FileOp::write(
                &decl_c,
                format!(
                    "export function {op2}({p1}: string, {p2}: string): boolean {{\n  return {p1}.length > 0 && {p2}.length > 0;\n}}\n"
                ),
            ),
        ],
        a: vec![
            FileOp::write(
                &decl_a,
                format!(
                    "export function {op1}({p1}: string): boolean {{\n  return {p1}.length > 0;\n}}\n"
                ),
            ),
            FileOp::write(
                &decl_c,
                format!(
                    "export function {op2}({p1}: string, {p2}: string): boolean {{\n  return {p1}.length >= 4 && {p2}.length >= 4;\n}}\n"
                ),
            ),
        ],
        b: vec![
            FileOp::write(
                "src/orchestrator/flow.ts",
                format!(
                    "import {{ {op1} }} from \"../{pkg_a}/service\";\nimport {{ {op2} }} from \"../{pkg_c}/rules\";\n\nexport function runOrchestrator({p1}: string, {p2}: string): boolean {{\n  return {op1}({p1}, {p2}) && {op2}({p1}, {p2});\n}}\n"
                ),
            ),
            FileOp::write(
                "src/api/check.ts",
                format!(
                    "import {{ {op2} }} from \"../{pkg_c}/rules\";\n\nexport function checkRule({p1}: string, {p2}: string): boolean {{\n  return {op2}({p1}, {p2});\n}}\n"
                ),
            ),
        ],
        expected: vec![
            ExpectedInteraction {
                caller_file: "src/orchestrator/flow.ts".into(),
                caller_name: "runOrchestrator".into(),
                decl_base_file: decl_a.clone(),
                decl_a_file: decl_a,
                decl_name: op1,
                allow_identified: true,
                note: "orchestrator invoking first changed module export".into(),
            },
            ExpectedInteraction {
                caller_file: "src/orchestrator/flow.ts".into(),
                caller_name: "runOrchestrator".into(),
                decl_base_file: decl_c.clone(),
                decl_a_file: decl_c.clone(),
                decl_name: op2.clone(),
                allow_identified: true,
                note: "orchestrator invoking second changed module export".into(),
            },
            ExpectedInteraction {
                caller_file: "src/api/check.ts".into(),
                caller_name: "checkRule".into(),
                decl_base_file: decl_c.clone(),
                decl_a_file: decl_c,
                decl_name: op2,
                allow_identified: true,
                note: "api caller invoking second changed module export".into(),
            },
        ],
    }
}

fn versioned_or_scoped_pkg(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, _) = rng.pick_pair(PACKAGES);
    let (op_p, _) = *rng.pick(OP_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let v2_op = format!("{pkg_a}V2{op_p}");
    let decl_file = format!("src/v2/{pkg_a}/index.ts");

    EvalScenario {
        id: "ts_21_versioned_or_scoped_pkg".into(),
        language: Language::TypeScript,
        category: Category::VersionedOrScopedPkg,
        a_change: ChangeKind::Signature,
        description: format!(
            "Versioned module src/v2/{pkg_a}/index.ts: A adds required 3rd param to {v2_op}; B adds v2Handler & v2Worker"
        ),
        base: vec![FileOp::write(
            &decl_file,
            format!(
                "export function {v2_op}({p1}: string, {p2}: string): boolean {{\n  return {p1}.length > 0 && {p2}.length > 0;\n}}\n"
            ),
        )],
        a: vec![FileOp::write(
            &decl_file,
            format!(
                "export function {v2_op}({p1}: string, {p2}: string, version: number): boolean {{\n  return version >= 2 && {p1}.length > 0 && {p2}.length > 0;\n}}\n"
            ),
        )],
        b: vec![
            FileOp::write(
                "src/api/v2_handler.ts",
                format!(
                    "import {{ {v2_op} }} from \"../v2/{pkg_a}/index\";\n\nexport function v2Handler({p1}: string, {p2}: string): boolean {{\n  return {v2_op}({p1}, {p2});\n}}\n"
                ),
            ),
            FileOp::write(
                "src/jobs/v2_worker.ts",
                format!(
                    "import {{ {v2_op} }} from \"../v2/{pkg_a}/index\";\n\nexport function v2Worker({p1}: string, {p2}: string): boolean {{\n  return {v2_op}({p2}, {p1});\n}}\n"
                ),
            ),
        ],
        expected: vec![
            ExpectedInteraction {
                caller_file: "src/api/v2_handler.ts".into(),
                caller_name: "v2Handler".into(),
                decl_base_file: decl_file.clone(),
                decl_a_file: decl_file.clone(),
                decl_name: v2_op.clone(),
                allow_identified: true,
                note: "v2 module import call from api/v2_handler.ts".into(),
            },
            ExpectedInteraction {
                caller_file: "src/jobs/v2_worker.ts".into(),
                caller_name: "v2Worker".into(),
                decl_base_file: decl_file.clone(),
                decl_a_file: decl_file,
                decl_name: v2_op,
                allow_identified: true,
                note: "v2 module import call from jobs/v2_worker.ts".into(),
            },
        ],
    }
}

fn removal_multi_caller_file_delete(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, &pkg_b) = rng.pick_pair(PACKAGES);
    let (_, op) = *rng.pick(OP_NAMES);
    let (_, sib) = *rng.pick(SIBLING_OP_NAMES);
    let (_, ctrl) = *rng.pick(CONTROL_CALLER_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let decl_file = format!("src/{pkg_a}/legacy.ts");
    let ctrl_decl_file = format!("src/{pkg_b}/legacy.ts");

    EvalScenario {
        id: "ts_22_removal_multi_caller_file_delete".into(),
        language: Language::TypeScript,
        category: Category::RemovalMultiCallerFileDelete,
        a_change: ChangeKind::Removal,
        description: format!(
            "Whole-file deletion: A deletes {decl_file}; B adds legacyApi & legacyJob importing {op} + colliding control"
        ),
        base: vec![
            FileOp::write(
                format!("src/{pkg_a}/core.ts"),
                format!(
                    "export function {sib}({p1}: string): boolean {{\n  return {p1}.length > 0;\n}}\n"
                ),
            ),
            FileOp::write(
                &decl_file,
                format!(
                    "export function {op}({p1}: string, {p2}: string): boolean {{\n  return {p1}.length > 0 && {p2}.length > 0;\n}}\n"
                ),
            ),
            FileOp::write(
                &ctrl_decl_file,
                format!(
                    "export function {op}({p1}: string, {p2}: string): boolean {{\n  return {p1} === {p2};\n}}\n"
                ),
            ),
        ],
        a: vec![FileOp::delete(&decl_file)],
        b: vec![
            FileOp::write(
                "src/api/legacy_api.ts",
                format!(
                    "import {{ {op} }} from \"../{pkg_a}/legacy\";\n\nexport function legacyApi({p1}: string, {p2}: string): boolean {{\n  return {op}({p1}, {p2});\n}}\n"
                ),
            ),
            FileOp::write(
                "src/batch/legacy_job.ts",
                format!(
                    "import {{ {op} }} from \"../{pkg_a}/legacy\";\n\nexport function legacyJob({p1}: string, {p2}: string): boolean {{\n  return {op}({p2}, {p1});\n}}\n"
                ),
            ),
            FileOp::write(
                "src/api/ctrl.ts",
                format!(
                    "import {{ {op} }} from \"../{pkg_b}/legacy\";\n\nexport function {ctrl}({p1}: string, {p2}: string): boolean {{\n  return {op}({p1}, {p2});\n}}\n"
                ),
            ),
        ],
        expected: vec![
            ExpectedInteraction {
                caller_file: "src/api/legacy_api.ts".into(),
                caller_name: "legacyApi".into(),
                decl_base_file: decl_file.clone(),
                decl_a_file: decl_file.clone(),
                decl_name: op.into(),
                allow_identified: true,
                note: "new api caller importing function from file deleted on A".into(),
            },
            ExpectedInteraction {
                caller_file: "src/batch/legacy_job.ts".into(),
                caller_name: "legacyJob".into(),
                decl_base_file: decl_file.clone(),
                decl_a_file: decl_file,
                decl_name: op.into(),
                allow_identified: true,
                note: "new batch caller importing function from file deleted on A".into(),
            },
        ],
    }
}

fn body_multi_caller_error_path(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, &pkg_b) = rng.pick_pair(PACKAGES);
    let (_, op) = *rng.pick(OP_NAMES);
    let (_, ctrl) = *rng.pick(CONTROL_CALLER_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let decl_file = format!("src/lib/{pkg_a}/validator.ts");
    let ctrl_decl_file = format!("src/lib/{pkg_b}/validator.ts");

    EvalScenario {
        id: "ts_23_body_multi_caller_error_path".into(),
        language: Language::TypeScript,
        category: Category::BodyMultiCallerErrorPath,
        a_change: ChangeKind::Body,
        description: format!(
            "Body-only change in src/lib/{pkg_a}: B adds function caller, class method Processor.handle, cron guard caller + colliding control"
        ),
        base: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "export function {op}({p1}: string, {p2}: string): boolean {{\n  return {p1}.length > 0 && {p2}.length > 0;\n}}\n"
                ),
            ),
            FileOp::write(
                &ctrl_decl_file,
                format!(
                    "export function {op}({p1}: string, {p2}: string): boolean {{\n  return {p1} === {p2};\n}}\n"
                ),
            ),
        ],
        a: vec![FileOp::write(
            &decl_file,
            format!(
                "export function {op}({p1}: string, {p2}: string): boolean {{\n  if ({p1}.length < 5) {{\n    return false;\n  }}\n  return {p1} !== {p2};\n}}\n"
            ),
        )],
        b: vec![
            FileOp::write(
                "src/api/intake.ts",
                format!(
                    "import {{ {op} }} from \"../lib/{pkg_a}/validator\";\n\nexport function intakeCheck({p1}: string, {p2}: string): boolean {{\n  return {op}({p1}, {p2});\n}}\n"
                ),
            ),
            FileOp::write(
                "src/worker/processor.ts",
                format!(
                    "import {{ {op} }} from \"../lib/{pkg_a}/validator\";\n\nexport class Processor {{\n  handle({p1}: string, {p2}: string): boolean {{\n    return {op}({p1}, {p2});\n  }}\n}}\n"
                ),
            ),
            FileOp::write(
                "src/cron/sweep.ts",
                format!(
                    "import {{ {op} }} from \"../lib/{pkg_a}/validator\";\n\nexport function sweepCheck({p1}: string, {p2}: string): number {{\n  if ({op}({p1}, {p2})) {{\n    return 1;\n  }}\n  return 0;\n}}\n"
                ),
            ),
            FileOp::write(
                "src/api/ctrl.ts",
                format!(
                    "import {{ {op} }} from \"../lib/{pkg_b}/validator\";\n\nexport function {ctrl}({p1}: string, {p2}: string): boolean {{\n  return {op}({p1}, {p2});\n}}\n"
                ),
            ),
        ],
        expected: vec![
            ExpectedInteraction {
                caller_file: "src/api/intake.ts".into(),
                caller_name: "intakeCheck".into(),
                decl_base_file: decl_file.clone(),
                decl_a_file: decl_file.clone(),
                decl_name: op.into(),
                allow_identified: true,
                note: "api function caller invoking body-changed validator".into(),
            },
            ExpectedInteraction {
                caller_file: "src/worker/processor.ts".into(),
                caller_name: "handle".into(),
                decl_base_file: decl_file.clone(),
                decl_a_file: decl_file.clone(),
                decl_name: op.into(),
                allow_identified: true,
                note: "class method caller Processor.handle invoking body-changed validator".into(),
            },
            ExpectedInteraction {
                caller_file: "src/cron/sweep.ts".into(),
                caller_name: "sweepCheck".into(),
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
    let (&pkg_a, _) = rng.pick_pair(PACKAGES);
    let (op_p, _) = *rng.pick(OP_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let decode_op = format!("{pkg_a}Decode{op_p}");
    let decl_file = format!("src/{pkg_a}/codec.ts");

    EvalScenario {
        id: "ts_24_generic_fn_positive".into(),
        language: Language::TypeScript,
        category: Category::GenericFnPositive,
        a_change: ChangeKind::Signature,
        description: format!(
            "TS generic function {decode_op}<T>: A drops tag param; B adds inferred and explicit <string> generic callers"
        ),
        base: vec![FileOp::write(
            &decl_file,
            format!(
                "export function {decode_op}<T>(item: T, tag: string): T {{\n  if (tag.length === 0) {{\n    throw new Error(\"missing tag\");\n  }}\n  return item;\n}}\n"
            ),
        )],
        a: vec![FileOp::write(
            &decl_file,
            format!("export function {decode_op}<T>(item: T): T {{\n  return item;\n}}\n"),
        )],
        b: vec![
            FileOp::write(
                "src/api/inferred_generic.ts",
                format!(
                    "import {{ {decode_op} }} from \"../{pkg_a}/codec\";\n\nexport function inferredGeneric({p1}: string, {p2}: string): string {{\n  return {decode_op}({p1}, {p2});\n}}\n"
                ),
            ),
            FileOp::write(
                "src/api/explicit_generic.ts",
                format!(
                    "import {{ {decode_op} }} from \"../{pkg_a}/codec\";\n\nexport function explicitGeneric({p1}: string, {p2}: string): string {{\n  return {decode_op}<string>({p1}, {p2});\n}}\n"
                ),
            ),
        ],
        expected: vec![
            ExpectedInteraction {
                caller_file: "src/api/inferred_generic.ts".into(),
                caller_name: "inferredGeneric".into(),
                decl_base_file: decl_file.clone(),
                decl_a_file: decl_file.clone(),
                decl_name: decode_op.clone(),
                allow_identified: true,
                note: "type-inferred generic call to A's changed generic function".into(),
            },
            ExpectedInteraction {
                caller_file: "src/api/explicit_generic.ts".into(),
                caller_name: "explicitGeneric".into(),
                decl_base_file: decl_file.clone(),
                decl_a_file: decl_file,
                decl_name: decode_op,
                allow_identified: true,
                note: "explicit <string> generic call to A's changed generic function".into(),
            },
        ],
    }
}

fn multi_file_pkg_siblings(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, _) = rng.pick_pair(PACKAGES);
    let (op_p, _) = *rng.pick(OP_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let read_op = format!("read{}{op_p}", capitalize(pkg_a));
    let write_op = format!("write{}{op_p}", capitalize(pkg_a));
    let read_file = format!("src/{pkg_a}/read.ts");
    let write_file = format!("src/{pkg_a}/write.ts");

    EvalScenario {
        id: "ts_25_multi_file_pkg_siblings".into(),
        language: Language::TypeScript,
        category: Category::MultiFilePkgSiblings,
        a_change: ChangeKind::Signature,
        description: format!(
            "Multi-file TS folder src/{pkg_a} (read.ts & write.ts): A changes {read_op} & {write_op}; B adds readFlow, writeFlow, and syncFlow calling both"
        ),
        base: vec![
            FileOp::write(
                &read_file,
                format!(
                    "export function {read_op}({p1}: string, {p2}: string): boolean {{\n  return {p1}.length > 0 && {p2}.length > 0;\n}}\n"
                ),
            ),
            FileOp::write(
                &write_file,
                format!(
                    "export function {write_op}({p1}: string, {p2}: string): boolean {{\n  return {p1}.length > 0 && {p2}.length > 0;\n}}\n"
                ),
            ),
        ],
        a: vec![
            FileOp::write(
                &read_file,
                format!(
                    "export function {read_op}({p1}: string): boolean {{\n  return {p1}.length > 0;\n}}\n"
                ),
            ),
            FileOp::write(
                &write_file,
                format!(
                    "export function {write_op}({p1}: string): boolean {{\n  return {p1}.length > 0;\n}}\n"
                ),
            ),
        ],
        b: vec![
            FileOp::write(
                "src/api/reader.ts",
                format!(
                    "import {{ {read_op} }} from \"../{pkg_a}/read\";\n\nexport function readFlow({p1}: string, {p2}: string): boolean {{\n  return {read_op}({p1}, {p2});\n}}\n"
                ),
            ),
            FileOp::write(
                "src/api/writer.ts",
                format!(
                    "import {{ {write_op} }} from \"../{pkg_a}/write\";\n\nexport function writeFlow({p1}: string, {p2}: string): boolean {{\n  return {write_op}({p1}, {p2});\n}}\n"
                ),
            ),
            FileOp::write(
                "src/jobs/sync.ts",
                format!(
                    "import {{ {read_op} }} from \"../{pkg_a}/read\";\nimport {{ {write_op} }} from \"../{pkg_a}/write\";\n\nexport function syncFlow({p1}: string, {p2}: string): boolean {{\n  return {read_op}({p1}, {p2}) && {write_op}({p1}, {p2});\n}}\n"
                ),
            ),
        ],
        expected: vec![
            ExpectedInteraction {
                caller_file: "src/api/reader.ts".into(),
                caller_name: "readFlow".into(),
                decl_base_file: read_file.clone(),
                decl_a_file: read_file.clone(),
                decl_name: read_op.clone(),
                allow_identified: true,
                note: "api reader calling changed read.ts export".into(),
            },
            ExpectedInteraction {
                caller_file: "src/api/writer.ts".into(),
                caller_name: "writeFlow".into(),
                decl_base_file: write_file.clone(),
                decl_a_file: write_file.clone(),
                decl_name: write_op.clone(),
                allow_identified: true,
                note: "api writer calling changed write.ts export".into(),
            },
            ExpectedInteraction {
                caller_file: "src/jobs/sync.ts".into(),
                caller_name: "syncFlow".into(),
                decl_base_file: read_file.clone(),
                decl_a_file: read_file,
                decl_name: read_op,
                allow_identified: true,
                note: "sync job calling changed read.ts export".into(),
            },
            ExpectedInteraction {
                caller_file: "src/jobs/sync.ts".into(),
                caller_name: "syncFlow".into(),
                decl_base_file: write_file.clone(),
                decl_a_file: write_file,
                decl_name: write_op,
                allow_identified: true,
                note: "sync job calling changed write.ts export".into(),
            },
        ],
    }
}

// ── Round 2: adversarial hard negatives targeting false `identified` ──────────

fn neg_overloads(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, _) = rng.pick_pair(PACKAGES);
    let (op_p, _) = *rng.pick(OP_NAMES);

    let unique_op = format!("{pkg_a}Parse{op_p}");
    let decl_file = format!("src/{pkg_a}/parser.ts");

    EvalScenario {
        id: "ts_26_neg_overloads".into(),
        language: Language::TypeScript,
        category: Category::NegOverloads,
        a_change: ChangeKind::Signature,
        description: format!(
            "Hard negative (TS overload signatures): A changes only the string overload signature of {unique_op} (number overload & implementation unchanged); B calls {unique_op}(42)"
        ),
        base: vec![FileOp::write(
            &decl_file,
            format!(
                "export function {unique_op}(v: string): string;\nexport function {unique_op}(v: number): number;\nexport function {unique_op}(v: string | number, strict?: boolean): string | number {{\n  if (typeof v === \"number\") {{\n    return v * 2;\n  }}\n  return strict ? v.trim() : v;\n}}\n"
            ),
        )],
        a: vec![FileOp::write(
            &decl_file,
            format!(
                "export function {unique_op}(v: string, strict: boolean): string;\nexport function {unique_op}(v: number): number;\nexport function {unique_op}(v: string | number, strict?: boolean): string | number {{\n  if (typeof v === \"number\") {{\n    return v * 2;\n  }}\n  return strict ? v.trim() : v;\n}}\n"
            ),
        )],
        b: vec![FileOp::write(
            "src/api/num_caller.ts",
            format!(
                "import {{ {unique_op} }} from \"../{pkg_a}/parser\";\n\nexport function handleNumber(n: number): number {{\n  return {unique_op}(n);\n}}\n"
            ),
        )],
        expected: vec![],
    }
}

fn neg_shadowed_names(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, _) = rng.pick_pair(PACKAGES);
    let (op_p, _) = *rng.pick(OP_NAMES);
    let (_, sib) = *rng.pick(SIBLING_OP_NAMES);
    let (_, existing) = *rng.pick(EXISTING1_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let unique_op = format!("{pkg_a}{op_p}");
    let decl_file = format!("src/{pkg_a}/service.ts");

    EvalScenario {
        id: "ts_27_neg_shadowed_names".into(),
        language: Language::TypeScript,
        category: Category::NegShadowedNames,
        a_change: ChangeKind::Signature,
        description: format!(
            "Hard negative (shadowed names): A changes {unique_op}; src/api/shadow.ts imports {unique_op} but B calls parameter-shadowed and local-const-shadowed `{unique_op}`"
        ),
        base: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "export function {unique_op}({p1}: string, {p2}: string): boolean {{\n  return {p1}.length > 0 && {p2}.length > 0;\n}}\n\nexport function {sib}({p1}: string): boolean {{\n  return {p1}.length > 0;\n}}\n"
                ),
            ),
            FileOp::write(
                "src/api/shadow.ts",
                format!(
                    "import {{ {unique_op}, {sib} }} from \"../{pkg_a}/service\";\n\nexport function {existing}({p1}: string): boolean {{\n  return {sib}({p1});\n}}\n"
                ),
            ),
        ],
        a: vec![FileOp::write(
            &decl_file,
            format!(
                "export function {unique_op}({p1}: string): boolean {{\n  return {p1}.length > 0;\n}}\n\nexport function {sib}({p1}: string): boolean {{\n  return {p1}.length > 0;\n}}\n"
            ),
        )],
        b: vec![FileOp::write(
            "src/api/shadow.ts",
            format!(
                "import {{ {unique_op}, {sib} }} from \"../{pkg_a}/service\";\n\nexport function {existing}({p1}: string): boolean {{\n  return {sib}({p1});\n}}\n\nexport function withParam({unique_op}: (x: string) => boolean, {p1}: string): boolean {{\n  return {unique_op}({p1});\n}}\n\nexport function withLocal({p1}: string): boolean {{\n  const {unique_op} = (x: string): boolean => x.length > 0;\n  return {unique_op}({p1});\n}}\n"
            ),
        )],
        expected: vec![],
    }
}

fn neg_aliased_imports(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, &pkg_b) = rng.pick_pair(PACKAGES);
    let (op_p, _) = *rng.pick(OP_NAMES);
    let (_, ctrl) = *rng.pick(CONTROL_CALLER_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let op_a = format!("{pkg_a}{op_p}");
    let op_b = format!("{pkg_b}{op_p}");
    let decl_a = format!("src/{pkg_a}/service.ts");
    let decl_b = format!("src/{pkg_b}/service.ts");

    EvalScenario {
        id: "ts_28_neg_aliased_imports".into(),
        language: Language::TypeScript,
        category: Category::NegAliasedImports,
        a_change: ChangeKind::Signature,
        description: format!(
            "Hard negative (aliased import collision): A changes {op_a}; B imports `{{ {op_b} as {op_a} }}` from {pkg_b} and calls {op_a}"
        ),
        base: vec![
            FileOp::write(
                &decl_a,
                format!(
                    "export function {op_a}({p1}: string, {p2}: string): boolean {{\n  return {p1}.length > 0 && {p2}.length > 0;\n}}\n"
                ),
            ),
            FileOp::write(
                &decl_b,
                format!(
                    "export function {op_b}({p1}: string, {p2}: string): boolean {{\n  return {p1} === {p2};\n}}\n"
                ),
            ),
        ],
        a: vec![FileOp::write(
            &decl_a,
            format!(
                "export function {op_a}({p1}: string): boolean {{\n  return {p1}.length > 0;\n}}\n"
            ),
        )],
        b: vec![FileOp::write(
            "src/api/aliased_neg.ts",
            format!(
                "import {{ {op_b} as {op_a} }} from \"../{pkg_b}/service\";\n\nexport function {ctrl}({p1}: string, {p2}: string): boolean {{\n  return {op_a}({p1}, {p2});\n}}\n"
            ),
        )],
        expected: vec![],
    }
}

fn neg_reexports(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, &pkg_b) = rng.pick_pair(PACKAGES);
    let (op_p, _) = *rng.pick(OP_NAMES);
    let (_, ctrl) = *rng.pick(CONTROL_CALLER_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let unique_op = format!("{pkg_a}{op_p}");
    let decl_a = format!("src/{pkg_a}/service.ts");

    EvalScenario {
        id: "ts_29_neg_reexports".into(),
        language: Language::TypeScript,
        category: Category::NegReexports,
        a_change: ChangeKind::Signature,
        description: format!(
            "Hard negative (barrel re-export alias): A changes {pkg_a}/service.ts::{unique_op}; {pkg_b}/index.ts re-exports implOp as {unique_op}; B imports {unique_op} from {pkg_b}/index"
        ),
        base: vec![
            FileOp::write(
                &decl_a,
                format!(
                    "export function {unique_op}({p1}: string, {p2}: string): boolean {{\n  return {p1}.length > 0 && {p2}.length > 0;\n}}\n"
                ),
            ),
            FileOp::write(
                format!("src/{pkg_b}/impl.ts"),
                format!(
                    "export function implOp({p1}: string, {p2}: string): boolean {{\n  return {p1} === {p2};\n}}\n"
                ),
            ),
            FileOp::write(
                format!("src/{pkg_b}/index.ts"),
                format!("export {{ implOp as {unique_op} }} from \"./impl\";\n"),
            ),
        ],
        a: vec![FileOp::write(
            &decl_a,
            format!(
                "export function {unique_op}({p1}: string): boolean {{\n  return {p1}.length > 0;\n}}\n"
            ),
        )],
        b: vec![FileOp::write(
            "src/api/reexport_caller.ts",
            format!(
                "import {{ {unique_op} }} from \"../{pkg_b}/index\";\n\nexport function {ctrl}({p1}: string, {p2}: string): boolean {{\n  return {unique_op}({p1}, {p2});\n}}\n"
            ),
        )],
        expected: vec![],
    }
}

fn neg_same_method_diff_types(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, _) = rng.pick_pair(PACKAGES);
    let (_, op) = *rng.pick(OP_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);
    let pad = pad_lines(6);

    let decl_file = format!("src/{pkg_a}/clients.ts");

    EvalScenario {
        id: "ts_30_neg_same_method_diff_types".into(),
        language: Language::TypeScript,
        category: Category::NegSameMethodDiffTypes,
        a_change: ChangeKind::Signature,
        description: format!(
            "Hard negative (same-named method on different classes): A changes PrimaryClient.{op} only; B calls FallbackClient.{op} cross-file and same-file"
        ),
        base: vec![FileOp::write(
            &decl_file,
            format!(
                "export class PrimaryClient {{\n  {op}({p1}: string, {p2}: string): boolean {{\n    return {p1}.length > 0 && {p2}.length > 0;\n  }}\n}}\n\n{pad}export class FallbackClient {{\n  {op}({p1}: string, {p2}: string): boolean {{\n    return {p1} === {p2};\n  }}\n}}\n"
            ),
        )],
        a: vec![FileOp::write(
            &decl_file,
            format!(
                "export class PrimaryClient {{\n  {op}({p1}: string): boolean {{\n    return {p1}.length > 0;\n  }}\n}}\n\n{pad}export class FallbackClient {{\n  {op}({p1}: string, {p2}: string): boolean {{\n    return {p1} === {p2};\n  }}\n}}\n"
            ),
        )],
        b: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "export class PrimaryClient {{\n  {op}({p1}: string, {p2}: string): boolean {{\n    return {p1}.length > 0 && {p2}.length > 0;\n  }}\n}}\n\n{pad}export class FallbackClient {{\n  {op}({p1}: string, {p2}: string): boolean {{\n    return {p1} === {p2};\n  }}\n}}\n\nexport function runFallbackLocal({p1}: string, {p2}: string): boolean {{\n  const c = new FallbackClient();\n  return c.{op}({p1}, {p2});\n}}\n"
                ),
            ),
            FileOp::write(
                "src/api/fallback_flow.ts",
                format!(
                    "import {{ FallbackClient }} from \"../{pkg_a}/clients\";\n\nexport function runFallbackCross({p1}: string, {p2}: string): boolean {{\n  const c = new FallbackClient();\n  return c.{op}({p1}, {p2});\n}}\n"
                ),
            ),
        ],
        expected: vec![],
    }
}

fn neg_generics(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, &pkg_b) = rng.pick_pair(PACKAGES);
    let (_, op) = *rng.pick(OP_NAMES);
    let (_, ctrl) = *rng.pick(CONTROL_CALLER_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let decl_a = format!("src/{pkg_a}/codec.ts");
    let decl_b = format!("src/{pkg_b}/codec.ts");

    EvalScenario {
        id: "ts_31_neg_generics".into(),
        language: Language::TypeScript,
        category: Category::NegGenerics,
        a_change: ChangeKind::Signature,
        description: format!(
            "Hard negative (generics): A changes {pkg_a} generic {op}<T> & Box<T>.unwrap; B imports & calls unchanged {pkg_b} {op}<string> & Box<string>.unwrap"
        ),
        base: vec![
            FileOp::write(
                &decl_a,
                format!(
                    "export function {op}<T>(item: T, tag: string): T {{\n  if (tag.length === 0) {{ throw new Error(\"empty\"); }}\n  return item;\n}}\n\nexport class Box<T> {{\n  unwrap(v: T, tag: string): T {{\n    void tag;\n    return v;\n  }}\n}}\n"
                ),
            ),
            FileOp::write(
                &decl_b,
                format!(
                    "export function {op}<T>(item: T, tag: string): T {{\n  void tag;\n  return item;\n}}\n\nexport class Box<T> {{\n  unwrap(v: T, tag: string): T {{\n    void tag;\n    return v;\n  }}\n}}\n"
                ),
            ),
        ],
        a: vec![FileOp::write(
            &decl_a,
            format!(
                "export function {op}<T>(item: T): T {{\n  return item;\n}}\n\nexport class Box<T> {{\n  unwrap(v: T): T {{\n    return v;\n  }}\n}}\n"
            ),
        )],
        b: vec![FileOp::write(
            "src/api/generic_neg.ts",
            format!(
                "import {{ {op}, Box }} from \"../{pkg_b}/codec\";\n\nexport function {ctrl}({p1}: string, {p2}: string): string {{\n  const v = new Box<string>().unwrap({p1}, {p2});\n  return {op}<string>(v, {p2});\n}}\n"
            ),
        )],
        expected: vec![],
    }
}
