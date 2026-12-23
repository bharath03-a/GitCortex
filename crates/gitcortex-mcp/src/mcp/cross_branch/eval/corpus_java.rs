//! Deterministic Java two-agent scenarios (31 categories: 15 baseline + 10 structural positive + 6 adversarial hard negative).
use super::{
    capitalize, Category, ChangeKind, EvalScenario, ExpectedInteraction, FileOp, Language,
    SeededRng, CONTROL_CALLER_NAMES, EXISTING1_NAMES, EXISTING2_NAMES, FIELD_PAIRS, HELPER_NAMES,
    IFACE_SETS, NEW_CALLER1_NAMES, NEW_CALLER2_NAMES, OP_NAMES, PACKAGES, PARAM_PAIRS,
    SIBLING_OP_NAMES, STRUCT_NAMES,
};

fn pad_lines(n: usize) -> String {
    (0..n)
        .map(|i| format!("    // spacer line {}\n", i + 1))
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
    let (existing_cls, existing) = *rng.pick(EXISTING1_NAMES);
    let (new_cls, new_caller) = *rng.pick(NEW_CALLER1_NAMES);
    let (ctrl_cls, ctrl_caller) = *rng.pick(CONTROL_CALLER_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let decl_file = format!("src/main/java/com/acme/{pkg_a}/Service.java");
    let ctrl_decl_file = format!("src/main/java/com/acme/{pkg_b}/Service.java");
    let caller_file = format!("src/main/java/com/acme/api/{new_cls}.java");

    EvalScenario {
        id: "java_01_sig_new_caller".into(),
        language: Language::Java,
        category: Category::SigNewCaller,
        a_change: ChangeKind::Signature,
        description: format!(
            "A drops 2nd param of com.acme.{pkg_a}.Service.{op}; B adds {new_cls}.{new_caller} and control {ctrl_cls}.{ctrl_caller} -> com.acme.{pkg_b}.Service.{op}"
        ),
        base: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "package com.acme.{pkg_a};\n\npublic class Service {{\n    public static boolean {op}(String {p1}, String {p2}) {{\n        return !{p1}.isEmpty() && !{p2}.isEmpty();\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                &ctrl_decl_file,
                format!(
                    "package com.acme.{pkg_b};\n\npublic class Service {{\n    public static boolean {op}(String {p1}, String {p2}) {{\n        return {p1}.equals({p2});\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                format!("src/main/java/com/acme/api/{existing_cls}.java"),
                format!(
                    "package com.acme.api;\n\nimport com.acme.{pkg_a}.Service;\n\npublic class {existing_cls} {{\n    public static boolean {existing}(String {p1}, String {p2}) {{\n        return Service.{op}({p1}, {p2});\n    }}\n}}\n"
                ),
            ),
        ],
        a: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "package com.acme.{pkg_a};\n\npublic class Service {{\n    public static boolean {op}(String {p1}) {{\n        return !{p1}.isEmpty();\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                format!("src/main/java/com/acme/api/{existing_cls}.java"),
                format!(
                    "package com.acme.api;\n\nimport com.acme.{pkg_a}.Service;\n\npublic class {existing_cls} {{\n    public static boolean {existing}(String {p1}, String {p2}) {{\n        return Service.{op}({p1});\n    }}\n}}\n"
                ),
            ),
        ],
        b: vec![
            FileOp::write(
                &caller_file,
                format!(
                    "package com.acme.api;\n\nimport com.acme.{pkg_a}.Service;\n\npublic class {new_cls} {{\n    public static boolean {new_caller}(String {p1}, String {p2}) {{\n        return Service.{op}({p1}, {p2});\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                format!("src/main/java/com/acme/api/{ctrl_cls}.java"),
                format!(
                    "package com.acme.api;\n\nimport com.acme.{pkg_b}.Service;\n\npublic class {ctrl_cls} {{\n    public static boolean {ctrl_caller}(String {p1}, String {p2}) {{\n        return Service.{op}({p1}, {p2});\n    }}\n}}\n"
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
            note: "new call on B to A's signature-changed static method".into(),
        }],
    }
}

fn sig_multi_caller(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, &pkg_b) = rng.pick_pair(PACKAGES);
    let (_, op) = *rng.pick(OP_NAMES);
    let (_, sib) = *rng.pick(SIBLING_OP_NAMES);
    let (existing_cls, existing) = *rng.pick(EXISTING1_NAMES);
    let (c1_cls, caller1) = *rng.pick(NEW_CALLER1_NAMES);
    let (c2_cls, caller2) = *rng.pick(NEW_CALLER2_NAMES);
    let (helper_cls, helper) = *rng.pick(HELPER_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let decl_file = format!("src/main/java/com/acme/{pkg_a}/Service.java");
    let c1_file = format!("src/main/java/com/acme/api/{c1_cls}.java");
    let c2_file = format!("src/main/java/com/acme/api/{c2_cls}.java");

    EvalScenario {
        id: "java_02_sig_multi_caller".into(),
        language: Language::Java,
        category: Category::SigMultiCaller,
        a_change: ChangeKind::Signature,
        description: format!(
            "A adds 3rd param to {pkg_a}.Service.{op} (keeps {sib} unchanged); B adds 2 callers to {op} + decoy to {sib}"
        ),
        base: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "package com.acme.{pkg_a};\n\npublic class Service {{\n    public static boolean {op}(String {p1}, String {p2}) {{\n        return !{p1}.isEmpty() && !{p2}.isEmpty();\n    }}\n\n    public static String {sib}(String {p1}) {{\n        return \"{pkg_a}:\" + {p1};\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                format!("src/main/java/com/acme/{pkg_b}/Service.java"),
                format!(
                    "package com.acme.{pkg_b};\n\npublic class Service {{\n    public static boolean {op}(String {p1}, String {p2}) {{\n        return {p1}.equals({p2});\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                format!("src/main/java/com/acme/api/{existing_cls}.java"),
                format!(
                    "package com.acme.api;\n\nimport com.acme.{pkg_a}.Service;\n\npublic class {existing_cls} {{\n    public static boolean {existing}(String {p1}, String {p2}) {{\n        return Service.{op}({p1}, {p2});\n    }}\n}}\n"
                ),
            ),
        ],
        a: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "package com.acme.{pkg_a};\n\npublic class Service {{\n    public static boolean {op}(String {p1}, String {p2}, boolean strict) {{\n        if (strict) {{\n            return {p1}.length() > 2 && !{p2}.isEmpty();\n        }}\n        return !{p1}.isEmpty() && !{p2}.isEmpty();\n    }}\n\n    public static String {sib}(String {p1}) {{\n        return \"{pkg_a}:\" + {p1};\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                format!("src/main/java/com/acme/api/{existing_cls}.java"),
                format!(
                    "package com.acme.api;\n\nimport com.acme.{pkg_a}.Service;\n\npublic class {existing_cls} {{\n    public static boolean {existing}(String {p1}, String {p2}) {{\n        return Service.{op}({p1}, {p2}, true);\n    }}\n}}\n"
                ),
            ),
        ],
        b: vec![
            FileOp::write(
                &c1_file,
                format!(
                    "package com.acme.api;\n\nimport com.acme.{pkg_a}.Service;\n\npublic class {c1_cls} {{\n    public static boolean {caller1}(String {p1}, String {p2}) {{\n        return Service.{op}({p1}, {p2});\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                &c2_file,
                format!(
                    "package com.acme.api;\n\nimport com.acme.{pkg_a}.Service;\n\npublic class {c2_cls} {{\n    public static boolean {caller2}(String {p1}, String {p2}) {{\n        return Service.{op}({p2}, {p1});\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                format!("src/main/java/com/acme/api/{helper_cls}.java"),
                format!(
                    "package com.acme.api;\n\nimport com.acme.{pkg_a}.Service;\n\npublic class {helper_cls} {{\n    public static String {helper}(String {p1}) {{\n        return Service.{sib}({p1});\n    }}\n}}\n"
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
                note: "first new caller on B to signature-changed method".into(),
            },
            ExpectedInteraction {
                caller_file: c2_file,
                caller_name: caller2.into(),
                decl_base_file: decl_file.clone(),
                decl_a_file: decl_file,
                decl_name: op.into(),
                allow_identified: true,
                note: "second new caller on B to signature-changed method".into(),
            },
        ],
    }
}

fn body_new_caller(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, &pkg_b) = rng.pick_pair(PACKAGES);
    let (_, op) = *rng.pick(OP_NAMES);
    let (existing_cls, existing) = *rng.pick(EXISTING1_NAMES);
    let (new_cls, new_caller) = *rng.pick(NEW_CALLER1_NAMES);
    let (ctrl_cls, ctrl_caller) = *rng.pick(CONTROL_CALLER_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let decl_file = format!("src/main/java/com/acme/{pkg_a}/Service.java");
    let caller_file = format!("src/main/java/com/acme/api/{new_cls}.java");

    EvalScenario {
        id: "java_03_body_new_caller".into(),
        language: Language::Java,
        category: Category::BodyNewCaller,
        a_change: ChangeKind::Body,
        description: format!(
            "A changes body only of com.acme.{pkg_a}.Service.{op}; B adds {new_cls}.{new_caller} and control {ctrl_cls}.{ctrl_caller}"
        ),
        base: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "package com.acme.{pkg_a};\n\npublic class Service {{\n    public static boolean {op}(String {p1}, String {p2}) {{\n        return !{p1}.isEmpty() && !{p2}.isEmpty();\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                format!("src/main/java/com/acme/{pkg_b}/Service.java"),
                format!(
                    "package com.acme.{pkg_b};\n\npublic class Service {{\n    public static boolean {op}(String {p1}, String {p2}) {{\n        return {p1}.equals({p2});\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                format!("src/main/java/com/acme/api/{existing_cls}.java"),
                format!(
                    "package com.acme.api;\n\nimport com.acme.{pkg_a}.Service;\n\npublic class {existing_cls} {{\n    public static boolean {existing}(String {p1}, String {p2}) {{\n        return Service.{op}({p1}, {p2});\n    }}\n}}\n"
                ),
            ),
        ],
        a: vec![FileOp::write(
            &decl_file,
            format!(
                "package com.acme.{pkg_a};\n\npublic class Service {{\n    public static boolean {op}(String {p1}, String {p2}) {{\n        return {p1}.length() >= 4 && {p2}.length() >= 2 && !{p1}.equals({p2});\n    }}\n}}\n"
            ),
        )],
        b: vec![
            FileOp::write(
                &caller_file,
                format!(
                    "package com.acme.api;\n\nimport com.acme.{pkg_a}.Service;\n\npublic class {new_cls} {{\n    public static boolean {new_caller}(String {p1}, String {p2}) {{\n        return Service.{op}({p1}, {p2});\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                format!("src/main/java/com/acme/api/{ctrl_cls}.java"),
                format!(
                    "package com.acme.api;\n\nimport com.acme.{pkg_b}.Service;\n\npublic class {ctrl_cls} {{\n    public static boolean {ctrl_caller}(String {p1}, String {p2}) {{\n        return Service.{op}({p1}, {p2});\n    }}\n}}\n"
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
            note: "new call on B to A's body-changed method".into(),
        }],
    }
}

fn field_change(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, &pkg_b) = rng.pick_pair(PACKAGES);
    let class_name = *rng.pick(STRUCT_NAMES);
    let (_, _, old_field, new_field) = *rng.pick(FIELD_PAIRS);
    let (existing_cls, existing) = *rng.pick(EXISTING1_NAMES);
    let (new_cls, new_caller) = *rng.pick(NEW_CALLER1_NAMES);
    let (ctrl_cls, ctrl_caller) = *rng.pick(CONTROL_CALLER_NAMES);

    let decl_file = format!("src/main/java/com/acme/{pkg_a}/{class_name}.java");
    let caller_file = format!("src/main/java/com/acme/api/{new_cls}.java");

    EvalScenario {
        id: "java_04_field_change".into(),
        language: Language::Java,
        category: Category::FieldChange,
        a_change: ChangeKind::Field,
        description: format!(
            "A renames field com.acme.{pkg_a}.{class_name}.{old_field} -> {new_field}; B instantiates new {class_name}() and sets .{old_field}"
        ),
        base: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "package com.acme.{pkg_a};\n\npublic class {class_name} {{\n    public String label = \"default\";\n    public int {old_field} = 1;\n}}\n"
                ),
            ),
            FileOp::write(
                format!("src/main/java/com/acme/{pkg_b}/{class_name}.java"),
                format!(
                    "package com.acme.{pkg_b};\n\npublic class {class_name} {{\n    public String label = \"default\";\n    public int {old_field} = 1;\n}}\n"
                ),
            ),
            FileOp::write(
                format!("src/main/java/com/acme/api/{existing_cls}.java"),
                format!(
                    "package com.acme.api;\n\nimport com.acme.{pkg_a}.{class_name};\n\npublic class {existing_cls} {{\n    public static {class_name} {existing}(String label, int v) {{\n        {class_name} item = new {class_name}();\n        item.label = label;\n        item.{old_field} = v;\n        return item;\n    }}\n}}\n"
                ),
            ),
        ],
        a: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "package com.acme.{pkg_a};\n\npublic class {class_name} {{\n    public String label = \"default\";\n    public int {new_field} = 1;\n}}\n"
                ),
            ),
            FileOp::write(
                format!("src/main/java/com/acme/api/{existing_cls}.java"),
                format!(
                    "package com.acme.api;\n\nimport com.acme.{pkg_a}.{class_name};\n\npublic class {existing_cls} {{\n    public static {class_name} {existing}(String label, int v) {{\n        {class_name} item = new {class_name}();\n        item.label = label;\n        item.{new_field} = v;\n        return item;\n    }}\n}}\n"
                ),
            ),
        ],
        b: vec![
            FileOp::write(
                &caller_file,
                format!(
                    "package com.acme.api;\n\nimport com.acme.{pkg_a}.{class_name};\n\npublic class {new_cls} {{\n    public static {class_name} {new_caller}(String label, int v) {{\n        {class_name} item = new {class_name}();\n        item.label = label;\n        item.{old_field} = v;\n        return item;\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                format!("src/main/java/com/acme/api/{ctrl_cls}.java"),
                format!(
                    "package com.acme.api;\n\nimport com.acme.{pkg_b}.{class_name};\n\npublic class {ctrl_cls} {{\n    public static {class_name} {ctrl_caller}(String label, int v) {{\n        {class_name} item = new {class_name}();\n        item.label = label;\n        item.{old_field} = v;\n        return item;\n    }}\n}}\n"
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
    let (existing_cls, existing) = *rng.pick(EXISTING1_NAMES);
    let (new_cls, new_caller) = *rng.pick(NEW_CALLER1_NAMES);
    let (ctrl_cls, ctrl_caller) = *rng.pick(CONTROL_CALLER_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let decl_file = format!("src/main/java/com/acme/{pkg_a}/Service.java");
    let caller_file = format!("src/main/java/com/acme/api/{new_cls}.java");

    EvalScenario {
        id: "java_05_removal_new_caller".into(),
        language: Language::Java,
        category: Category::RemovalNewCaller,
        a_change: ChangeKind::Removal,
        description: format!(
            "A removes com.acme.{pkg_a}.Service.{op}; B adds {new_cls}.{new_caller} calling {op} and control {ctrl_cls}"
        ),
        base: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "package com.acme.{pkg_a};\n\npublic class Service {{\n    public static boolean {op}(String {p1}, String {p2}) {{\n        return !{p1}.isEmpty() && !{p2}.isEmpty();\n    }}\n\n    public static boolean {sib}(String {p1}) {{\n        return !{p1}.isEmpty();\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                format!("src/main/java/com/acme/{pkg_b}/Service.java"),
                format!(
                    "package com.acme.{pkg_b};\n\npublic class Service {{\n    public static boolean {op}(String {p1}, String {p2}) {{\n        return {p1}.equals({p2});\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                format!("src/main/java/com/acme/api/{existing_cls}.java"),
                format!(
                    "package com.acme.api;\n\nimport com.acme.{pkg_a}.Service;\n\npublic class {existing_cls} {{\n    public static boolean {existing}(String {p1}, String {p2}) {{\n        return Service.{op}({p1}, {p2});\n    }}\n}}\n"
                ),
            ),
        ],
        a: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "package com.acme.{pkg_a};\n\npublic class Service {{\n    public static boolean {sib}(String {p1}) {{\n        return !{p1}.isEmpty();\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                format!("src/main/java/com/acme/api/{existing_cls}.java"),
                format!(
                    "package com.acme.api;\n\nimport com.acme.{pkg_a}.Service;\n\npublic class {existing_cls} {{\n    public static boolean {existing}(String {p1}, String {p2}) {{\n        return Service.{sib}({p1});\n    }}\n}}\n"
                ),
            ),
        ],
        b: vec![
            FileOp::write(
                &caller_file,
                format!(
                    "package com.acme.api;\n\nimport com.acme.{pkg_a}.Service;\n\npublic class {new_cls} {{\n    public static boolean {new_caller}(String {p1}, String {p2}) {{\n        return Service.{op}({p1}, {p2});\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                format!("src/main/java/com/acme/api/{ctrl_cls}.java"),
                format!(
                    "package com.acme.api;\n\nimport com.acme.{pkg_b}.Service;\n\npublic class {ctrl_cls} {{\n    public static boolean {ctrl_caller}(String {p1}, String {p2}) {{\n        return Service.{op}({p1}, {p2});\n    }}\n}}\n"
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
            note: "new call on B to method A removed".into(),
        }],
    }
}

fn move_new_caller(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, &pkg_b) = rng.pick_pair(PACKAGES);
    let (_, op) = *rng.pick(OP_NAMES);
    let (existing_cls, existing) = *rng.pick(EXISTING1_NAMES);
    let (new_cls, new_caller) = *rng.pick(NEW_CALLER1_NAMES);
    let (ctrl_cls, ctrl_caller) = *rng.pick(CONTROL_CALLER_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let base_decl_file = format!("src/main/java/com/acme/{pkg_a}/Service.java");
    let moved_decl_file = "src/main/java/com/acme/security/Service.java".to_owned();
    let caller_file = format!("src/main/java/com/acme/api/{new_cls}.java");

    EvalScenario {
        id: "java_06_move_new_caller".into(),
        language: Language::Java,
        category: Category::MoveNewCaller,
        a_change: ChangeKind::Move,
        description: format!(
            "A moves Service.java from com.acme.{pkg_a} to com.acme.security; B adds {new_cls}.{new_caller} importing com.acme.{pkg_a}.Service"
        ),
        base: vec![
            FileOp::write(
                &base_decl_file,
                format!(
                    "package com.acme.{pkg_a};\n\npublic class Service {{\n    public static boolean {op}(String {p1}, String {p2}) {{\n        return !{p1}.isEmpty() && !{p2}.isEmpty();\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                format!("src/main/java/com/acme/{pkg_b}/Service.java"),
                format!(
                    "package com.acme.{pkg_b};\n\npublic class Service {{\n    public static boolean {op}(String {p1}, String {p2}) {{\n        return {p1}.equals({p2});\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                format!("src/main/java/com/acme/api/{existing_cls}.java"),
                format!(
                    "package com.acme.api;\n\nimport com.acme.{pkg_a}.Service;\n\npublic class {existing_cls} {{\n    public static boolean {existing}(String {p1}, String {p2}) {{\n        return Service.{op}({p1}, {p2});\n    }}\n}}\n"
                ),
            ),
        ],
        a: vec![
            FileOp::delete(&base_decl_file),
            FileOp::write(
                &moved_decl_file,
                format!(
                    "package com.acme.security;\n\npublic class Service {{\n    public static boolean {op}(String {p1}, String {p2}) {{\n        return !{p1}.isEmpty() && !{p2}.isEmpty();\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                format!("src/main/java/com/acme/api/{existing_cls}.java"),
                format!(
                    "package com.acme.api;\n\nimport com.acme.security.Service;\n\npublic class {existing_cls} {{\n    public static boolean {existing}(String {p1}, String {p2}) {{\n        return Service.{op}({p1}, {p2});\n    }}\n}}\n"
                ),
            ),
        ],
        b: vec![
            FileOp::write(
                &caller_file,
                format!(
                    "package com.acme.api;\n\nimport com.acme.{pkg_a}.Service;\n\npublic class {new_cls} {{\n    public static boolean {new_caller}(String {p1}, String {p2}) {{\n        return Service.{op}({p1}, {p2});\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                format!("src/main/java/com/acme/api/{ctrl_cls}.java"),
                format!(
                    "package com.acme.api;\n\nimport com.acme.{pkg_b}.Service;\n\npublic class {ctrl_cls} {{\n    public static boolean {ctrl_caller}(String {p1}, String {p2}) {{\n        return Service.{op}({p1}, {p2});\n    }}\n}}\n"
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
            note: "new call on B importing class/method A moved to another package".into(),
        }],
    }
}

fn existing_caller_edited(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, _) = rng.pick_pair(PACKAGES);
    let (_, op) = *rng.pick(OP_NAMES);
    let (e1_cls, existing1) = *rng.pick(EXISTING1_NAMES);
    let (e2_cls, existing2) = *rng.pick(EXISTING2_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let decl_file = format!("src/main/java/com/acme/{pkg_a}/Service.java");
    let e2_file = format!("src/main/java/com/acme/api/{e2_cls}.java");

    EvalScenario {
        id: "java_07_existing_caller_edited".into(),
        language: Language::Java,
        category: Category::ExistingCallerEdited,
        a_change: ChangeKind::Signature,
        description: format!(
            "A drops 2nd param of {pkg_a}.Service.{op}; B edits existing caller {e2_cls}.{existing2}, leaves {e1_cls}.{existing1} untouched"
        ),
        base: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "package com.acme.{pkg_a};\n\npublic class Service {{\n    public static boolean {op}(String {p1}, String {p2}) {{\n        return !{p1}.isEmpty() && !{p2}.isEmpty();\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                format!("src/main/java/com/acme/api/{e1_cls}.java"),
                format!(
                    "package com.acme.api;\n\nimport com.acme.{pkg_a}.Service;\n\npublic class {e1_cls} {{\n    public static boolean {existing1}(String {p1}, String {p2}) {{\n        return Service.{op}({p1}, {p2});\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                &e2_file,
                format!(
                    "package com.acme.api;\n\nimport com.acme.{pkg_a}.Service;\n\npublic class {e2_cls} {{\n    public static boolean {existing2}(String {p1}, String {p2}) {{\n        return Service.{op}({p1}, {p2});\n    }}\n}}\n"
                ),
            ),
        ],
        a: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "package com.acme.{pkg_a};\n\npublic class Service {{\n    public static boolean {op}(String {p1}) {{\n        return !{p1}.isEmpty();\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                format!("src/main/java/com/acme/api/{e1_cls}.java"),
                format!(
                    "package com.acme.api;\n\nimport com.acme.{pkg_a}.Service;\n\npublic class {e1_cls} {{\n    public static boolean {existing1}(String {p1}, String {p2}) {{\n        return Service.{op}({p1});\n    }}\n}}\n"
                ),
            ),
        ],
        b: vec![FileOp::write(
            &e2_file,
            format!(
                "package com.acme.api;\n\nimport com.acme.{pkg_a}.Service;\n\npublic class {e2_cls} {{\n    public static boolean {existing2}(String {p1}, String {p2}) {{\n        return Service.{op}({p1}, {p2}) && Service.{op}({p2}, {p1});\n    }}\n}}\n"
            ),
        )],
        expected: vec![ExpectedInteraction {
            caller_file: e2_file,
            caller_name: existing2.into(),
            decl_base_file: decl_file.clone(),
            decl_a_file: decl_file,
            decl_name: op.into(),
            allow_identified: true,
            note: "B edited an existing caller of A's changed method".into(),
        }],
    }
}

fn neg_same_name_only(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, &pkg_b) = rng.pick_pair(PACKAGES);
    let (_, op) = *rng.pick(OP_NAMES);
    let (existing_cls, existing) = *rng.pick(EXISTING1_NAMES);
    let (ctrl_cls, ctrl_caller) = *rng.pick(CONTROL_CALLER_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let decl_file = format!("src/main/java/com/acme/{pkg_a}/Service.java");

    EvalScenario {
        id: "java_08_neg_same_name_only".into(),
        language: Language::Java,
        category: Category::NegSameNameOnly,
        a_change: ChangeKind::Signature,
        description: format!(
            "Hard negative: A changes com.acme.{pkg_a}.Service.{op}; B calls only same-named com.acme.{pkg_b}.Service.{op}"
        ),
        base: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "package com.acme.{pkg_a};\n\npublic class Service {{\n    public static boolean {op}(String {p1}, String {p2}) {{\n        return !{p1}.isEmpty() && !{p2}.isEmpty();\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                format!("src/main/java/com/acme/{pkg_b}/Service.java"),
                format!(
                    "package com.acme.{pkg_b};\n\npublic class Service {{\n    public static boolean {op}(String {p1}, String {p2}) {{\n        return {p1}.equals({p2});\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                format!("src/main/java/com/acme/api/{existing_cls}.java"),
                format!(
                    "package com.acme.api;\n\nimport com.acme.{pkg_a}.Service;\n\npublic class {existing_cls} {{\n    public static boolean {existing}(String {p1}, String {p2}) {{\n        return Service.{op}({p1}, {p2});\n    }}\n}}\n"
                ),
            ),
        ],
        a: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "package com.acme.{pkg_a};\n\npublic class Service {{\n    public static boolean {op}(String {p1}) {{\n        return !{p1}.isEmpty();\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                format!("src/main/java/com/acme/api/{existing_cls}.java"),
                format!(
                    "package com.acme.api;\n\nimport com.acme.{pkg_a}.Service;\n\npublic class {existing_cls} {{\n    public static boolean {existing}(String {p1}, String {p2}) {{\n        return Service.{op}({p1});\n    }}\n}}\n"
                ),
            ),
        ],
        b: vec![FileOp::write(
            format!("src/main/java/com/acme/api/{ctrl_cls}.java"),
            format!(
                "package com.acme.api;\n\nimport com.acme.{pkg_b}.Service;\n\npublic class {ctrl_cls} {{\n    public static boolean {ctrl_caller}(String {p1}, String {p2}) {{\n        return Service.{op}({p1}, {p2});\n    }}\n}}\n"
            ),
        )],
        expected: vec![],
    }
}

fn neg_untouched_and_lineshift(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, _) = rng.pick_pair(PACKAGES);
    let (_, op) = *rng.pick(OP_NAMES);
    let (e1_cls, existing1) = *rng.pick(EXISTING1_NAMES);
    let (e2_cls, existing2) = *rng.pick(EXISTING2_NAMES);
    let (_, helper) = *rng.pick(HELPER_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);
    let pad = pad_lines(rng.usize(4) + 3);

    let decl_file = format!("src/main/java/com/acme/{pkg_a}/Service.java");
    let e2_file = format!("src/main/java/com/acme/api/{e2_cls}.java");

    EvalScenario {
        id: "java_09_neg_untouched_and_lineshift".into(),
        language: Language::Java,
        category: Category::NegUntouchedAndLineShift,
        a_change: ChangeKind::Signature,
        description: format!(
            "Hard negative: {e1_cls}.{existing1} untouched; {e2_cls}.{existing2} shifted down by unrelated {helper}"
        ),
        base: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "package com.acme.{pkg_a};\n\npublic class Service {{\n    public static boolean {op}(String {p1}, String {p2}) {{\n        return !{p1}.isEmpty() && !{p2}.isEmpty();\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                format!("src/main/java/com/acme/api/{e1_cls}.java"),
                format!(
                    "package com.acme.api;\n\nimport com.acme.{pkg_a}.Service;\n\npublic class {e1_cls} {{\n    public static boolean {existing1}(String {p1}, String {p2}) {{\n        return Service.{op}({p1}, {p2});\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                &e2_file,
                format!(
                    "package com.acme.api;\n\nimport com.acme.{pkg_a}.Service;\n\npublic class {e2_cls} {{\n    public static boolean {existing2}(String {p1}, String {p2}) {{\n        return Service.{op}({p1}, {p2});\n    }}\n}}\n"
                ),
            ),
        ],
        a: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "package com.acme.{pkg_a};\n\npublic class Service {{\n    public static boolean {op}(String {p1}) {{\n        return !{p1}.isEmpty();\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                format!("src/main/java/com/acme/api/{e1_cls}.java"),
                format!(
                    "package com.acme.api;\n\nimport com.acme.{pkg_a}.Service;\n\npublic class {e1_cls} {{\n    public static boolean {existing1}(String {p1}, String {p2}) {{\n        return Service.{op}({p1});\n    }}\n}}\n"
                ),
            ),
        ],
        b: vec![FileOp::write(
            &e2_file,
            format!(
                "package com.acme.api;\n\nimport com.acme.{pkg_a}.Service;\n\npublic class {e2_cls} {{\n{pad}    public static String {helper}() {{\n        return \"ok\";\n    }}\n\n    public static boolean {existing2}(String {p1}, String {p2}) {{\n        return Service.{op}({p1}, {p2});\n    }}\n}}\n"
            ),
        )],
        expected: vec![],
    }
}

fn neg_comments_only(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, _) = rng.pick_pair(PACKAGES);
    let (_, op) = *rng.pick(OP_NAMES);
    let (e1_cls, existing1) = *rng.pick(EXISTING1_NAMES);
    let (e2_cls, existing2) = *rng.pick(EXISTING2_NAMES);
    let (helper_cls, helper) = *rng.pick(HELPER_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let decl_file = format!("src/main/java/com/acme/{pkg_a}/Service.java");
    let e2_file = format!("src/main/java/com/acme/api/{e2_cls}.java");

    EvalScenario {
        id: "java_10_neg_comments_only".into(),
        language: Language::Java,
        category: Category::NegCommentsOnly,
        a_change: ChangeKind::Signature,
        description: format!(
            "Hard negative: B mentions Service.{op} only in comments and Javadoc, no call added or changed"
        ),
        base: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "package com.acme.{pkg_a};\n\npublic class Service {{\n    public static boolean {op}(String {p1}, String {p2}) {{\n        return !{p1}.isEmpty() && !{p2}.isEmpty();\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                format!("src/main/java/com/acme/api/{e1_cls}.java"),
                format!(
                    "package com.acme.api;\n\nimport com.acme.{pkg_a}.Service;\n\npublic class {e1_cls} {{\n    public static boolean {existing1}(String {p1}, String {p2}) {{\n        return Service.{op}({p1}, {p2});\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                &e2_file,
                format!(
                    "package com.acme.api;\n\nimport com.acme.{pkg_a}.Service;\n\npublic class {e2_cls} {{\n    public static boolean {existing2}(String {p1}, String {p2}) {{\n        return Service.{op}({p1}, {p2});\n    }}\n}}\n"
                ),
            ),
        ],
        a: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "package com.acme.{pkg_a};\n\npublic class Service {{\n    public static boolean {op}(String {p1}) {{\n        return !{p1}.isEmpty();\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                format!("src/main/java/com/acme/api/{e1_cls}.java"),
                format!(
                    "package com.acme.api;\n\nimport com.acme.{pkg_a}.Service;\n\npublic class {e1_cls} {{\n    public static boolean {existing1}(String {p1}, String {p2}) {{\n        return Service.{op}({p1});\n    }}\n}}\n"
                ),
            ),
        ],
        b: vec![
            FileOp::write(
                format!("src/main/java/com/acme/api/{helper_cls}.java"),
                format!(
                    "package com.acme.api;\n\npublic class {helper_cls} {{\n    // TODO: consider calling Service.{op}({p1}, {p2})\n    public static boolean {helper}(String {p1}, String {p2}) {{\n        // Service.{op}({p1}, {p2});\n        /* Service.{op}(\"a\", \"b\") */\n        return !{p1}.isEmpty() || !{p2}.isEmpty();\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                &e2_file,
                format!(
                    "package com.acme.api;\n\nimport com.acme.{pkg_a}.Service;\n\npublic class {e2_cls} {{\n    /** Delegates to Service.{op}. */\n    public static boolean {existing2}(String {p1}, String {p2}) {{\n        return Service.{op}({p1}, {p2});\n    }}\n}}\n"
                ),
            ),
        ],
        expected: vec![],
    }
}

fn neg_dynamic_dispatch(rng: &mut SeededRng) -> EvalScenario {
    let (iface, _, method, impl_a, impl_b) = *rng.pick(IFACE_SETS);
    let (caller_cls, caller) = *rng.pick(NEW_CALLER1_NAMES);

    let caller_file = format!("src/main/java/com/acme/api/{caller_cls}.java");
    let impl_a_file = format!("src/main/java/com/acme/alpha/{impl_a}.java");

    EvalScenario {
        id: "java_11_neg_dynamic_dispatch".into(),
        language: Language::Java,
        category: Category::NegDynamicDispatch,
        a_change: ChangeKind::Body,
        description: format!(
            "Dynamic dispatch: A changes {impl_a}.{method} body ({impl_b} unchanged); B calls target.{method}() via {iface}"
        ),
        base: vec![
            FileOp::write(
                format!("src/main/java/com/acme/dispatch/{iface}.java"),
                format!(
                    "package com.acme.dispatch;\n\npublic interface {iface} {{\n    String {method}(String input);\n}}\n"
                ),
            ),
            FileOp::write(
                &impl_a_file,
                format!(
                    "package com.acme.alpha;\n\nimport com.acme.dispatch.{iface};\n\npublic class {impl_a} implements {iface} {{\n    @Override\n    public String {method}(String input) {{\n        return \"alpha:\" + input;\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                format!("src/main/java/com/acme/beta/{impl_b}.java"),
                format!(
                    "package com.acme.beta;\n\nimport com.acme.dispatch.{iface};\n\npublic class {impl_b} implements {iface} {{\n    @Override\n    public String {method}(String input) {{\n        return \"beta:\" + input;\n    }}\n}}\n"
                ),
            ),
        ],
        a: vec![FileOp::write(
            &impl_a_file,
            format!(
                "package com.acme.alpha;\n\nimport com.acme.dispatch.{iface};\n\npublic class {impl_a} implements {iface} {{\n    @Override\n    public String {method}(String input) {{\n        return \"alpha-v2:\" + input;\n    }}\n}}\n"
            ),
        )],
        b: vec![FileOp::write(
            &caller_file,
            format!(
                "package com.acme.api;\n\nimport com.acme.dispatch.{iface};\n\npublic class {caller_cls} {{\n    public static String {caller}({iface} target, String input) {{\n        return target.{method}(input);\n    }}\n}}\n"
            ),
        )],
        expected: vec![ExpectedInteraction {
            caller_file,
            caller_name: caller.into(),
            decl_base_file: impl_a_file.clone(),
            decl_a_file: impl_a_file,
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

    let cls_a = format!("{}Service", capitalize(pkg_a));
    let cls_b = format!("{}Service", capitalize(pkg_b));
    let decl_file = format!("src/main/java/com/acme/{pkg_a}/{cls_a}.java");
    let shared_file = "src/main/java/com/acme/api/SharedApi.java".to_owned();

    EvalScenario {
        id: "java_12_overlap_shared_file".into(),
        language: Language::Java,
        category: Category::OverlapSharedFile,
        a_change: ChangeKind::Signature,
        description: format!(
            "Shared file SharedApi.java: A edits {existing1} for {cls_a}.{op}; B rebinds {existing2} from {cls_b}.{op} to {cls_a}.{op}"
        ),
        base: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "package com.acme.{pkg_a};\n\npublic class {cls_a} {{\n    public static boolean {op}(String {p1}, String {p2}) {{\n        return !{p1}.isEmpty() && !{p2}.isEmpty();\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                format!("src/main/java/com/acme/{pkg_b}/{cls_b}.java"),
                format!(
                    "package com.acme.{pkg_b};\n\npublic class {cls_b} {{\n    public static boolean {op}(String {p1}, String {p2}) {{\n        return {p1}.equals({p2});\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                &shared_file,
                format!(
                    "package com.acme.api;\n\nimport com.acme.{pkg_a}.{cls_a};\nimport com.acme.{pkg_b}.{cls_b};\n\npublic class SharedApi {{\n    public static boolean {existing1}(String {p1}, String {p2}) {{\n        return {cls_a}.{op}({p1}, {p2});\n    }}\n\n{pad}    public static String {helper}() {{\n        return \"shared\";\n    }}\n\n    public static boolean {existing2}(String {p1}, String {p2}) {{\n        return {cls_b}.{op}({p1}, {p2});\n    }}\n}}\n"
                ),
            ),
        ],
        a: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "package com.acme.{pkg_a};\n\npublic class {cls_a} {{\n    public static boolean {op}(String {p1}) {{\n        return !{p1}.isEmpty();\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                &shared_file,
                format!(
                    "package com.acme.api;\n\nimport com.acme.{pkg_a}.{cls_a};\nimport com.acme.{pkg_b}.{cls_b};\n\npublic class SharedApi {{\n    public static boolean {existing1}(String {p1}, String {p2}) {{\n        return {cls_a}.{op}({p1});\n    }}\n\n{pad}    public static String {helper}() {{\n        return \"shared\";\n    }}\n\n    public static boolean {existing2}(String {p1}, String {p2}) {{\n        return {cls_b}.{op}({p1}, {p2});\n    }}\n}}\n"
                ),
            ),
        ],
        b: vec![FileOp::write(
            &shared_file,
            format!(
                "package com.acme.api;\n\nimport com.acme.{pkg_a}.{cls_a};\n\npublic class SharedApi {{\n    public static boolean {existing1}(String {p1}, String {p2}) {{\n        return {cls_a}.{op}({p1}, {p2});\n    }}\n\n{pad}    public static String {helper}() {{\n        return \"shared\";\n    }}\n\n    public static boolean {existing2}(String {p1}, String {p2}) {{\n        return {cls_a}.{op}({p1}, {p2});\n    }}\n}}\n"
            ),
        )],
        expected: vec![ExpectedInteraction {
            caller_file: shared_file,
            caller_name: existing2.into(),
            decl_base_file: decl_file.clone(),
            decl_a_file: decl_file,
            decl_name: op.into(),
            allow_identified: true,
            note: "B rebound existing2 to A's changed method in a shared file".into(),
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

    let decl_file = format!("src/main/java/com/acme/{pkg_a}/Service.java");
    let shared_file = "src/main/java/com/acme/api/SharedApi.java".to_owned();

    EvalScenario {
        id: "java_13_neg_overlap_pure".into(),
        language: Language::Java,
        category: Category::NegOverlapPure,
        a_change: ChangeKind::Signature,
        description: format!(
            "Hard negative shared file: A edits {existing1} in SharedApi.java; B edits only unrelated {helper}"
        ),
        base: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "package com.acme.{pkg_a};\n\npublic class Service {{\n    public static boolean {op}(String {p1}, String {p2}) {{\n        return !{p1}.isEmpty() && !{p2}.isEmpty();\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                &shared_file,
                format!(
                    "package com.acme.api;\n\nimport com.acme.{pkg_a}.Service;\n\npublic class SharedApi {{\n    public static boolean {existing1}(String {p1}, String {p2}) {{\n        return Service.{op}({p1}, {p2});\n    }}\n\n{pad}    public static String {helper}() {{\n        return \"v1\";\n    }}\n}}\n"
                ),
            ),
        ],
        a: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "package com.acme.{pkg_a};\n\npublic class Service {{\n    public static boolean {op}(String {p1}) {{\n        return !{p1}.isEmpty();\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                &shared_file,
                format!(
                    "package com.acme.api;\n\nimport com.acme.{pkg_a}.Service;\n\npublic class SharedApi {{\n    public static boolean {existing1}(String {p1}, String {p2}) {{\n        return Service.{op}({p1});\n    }}\n\n{pad}    public static String {helper}() {{\n        return \"v1\";\n    }}\n}}\n"
                ),
            ),
        ],
        b: vec![FileOp::write(
            &shared_file,
            format!(
                "package com.acme.api;\n\nimport com.acme.{pkg_a}.Service;\n\npublic class SharedApi {{\n    public static boolean {existing1}(String {p1}, String {p2}) {{\n        return Service.{op}({p1}, {p2});\n    }}\n\n{pad}    public static String {helper}() {{\n        return \"v2\";\n    }}\n\n    public static int extraStatus() {{\n        return 200;\n    }}\n}}\n"
            ),
        )],
        expected: vec![],
    }
}

fn sig_unique_symbol(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, _) = rng.pick_pair(PACKAGES);
    let (op_pascal, _) = *rng.pick(OP_NAMES);
    let (_, sib) = *rng.pick(SIBLING_OP_NAMES);
    let (existing_cls, existing) = *rng.pick(EXISTING1_NAMES);
    let (new_cls, new_caller) = *rng.pick(NEW_CALLER1_NAMES);
    let (helper_cls, helper) = *rng.pick(HELPER_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let unique_op = format!("{pkg_a}{op_pascal}");
    let cls_a = format!("{}Service", capitalize(pkg_a));
    let decl_file = format!("src/main/java/com/acme/{pkg_a}/{cls_a}.java");
    let caller_file = format!("src/main/java/com/acme/api/{new_cls}.java");

    EvalScenario {
        id: "java_14_sig_unique_symbol".into(),
        language: Language::Java,
        category: Category::SigUniqueSymbol,
        a_change: ChangeKind::Signature,
        description: format!(
            "Unique symbol (no name collision): A drops 2nd param of {cls_a}.{unique_op}; B adds {new_cls}.{new_caller} and decoy {helper_cls}.{helper} -> {sib}"
        ),
        base: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "package com.acme.{pkg_a};\n\npublic class {cls_a} {{\n    public static boolean {unique_op}(String {p1}, String {p2}) {{\n        return !{p1}.isEmpty() && !{p2}.isEmpty();\n    }}\n\n    public static String {sib}(String {p1}) {{\n        return \"{pkg_a}:\" + {p1};\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                format!("src/main/java/com/acme/api/{existing_cls}.java"),
                format!(
                    "package com.acme.api;\n\nimport com.acme.{pkg_a}.{cls_a};\n\npublic class {existing_cls} {{\n    public static boolean {existing}(String {p1}, String {p2}) {{\n        return {cls_a}.{unique_op}({p1}, {p2});\n    }}\n}}\n"
                ),
            ),
        ],
        a: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "package com.acme.{pkg_a};\n\npublic class {cls_a} {{\n    public static boolean {unique_op}(String {p1}) {{\n        return !{p1}.isEmpty();\n    }}\n\n    public static String {sib}(String {p1}) {{\n        return \"{pkg_a}:\" + {p1};\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                format!("src/main/java/com/acme/api/{existing_cls}.java"),
                format!(
                    "package com.acme.api;\n\nimport com.acme.{pkg_a}.{cls_a};\n\npublic class {existing_cls} {{\n    public static boolean {existing}(String {p1}, String {p2}) {{\n        return {cls_a}.{unique_op}({p1});\n    }}\n}}\n"
                ),
            ),
        ],
        b: vec![
            FileOp::write(
                &caller_file,
                format!(
                    "package com.acme.api;\n\nimport com.acme.{pkg_a}.{cls_a};\n\npublic class {new_cls} {{\n    public static boolean {new_caller}(String {p1}, String {p2}) {{\n        return {cls_a}.{unique_op}({p1}, {p2});\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                format!("src/main/java/com/acme/api/{helper_cls}.java"),
                format!(
                    "package com.acme.api;\n\nimport com.acme.{pkg_a}.{cls_a};\n\npublic class {helper_cls} {{\n    public static String {helper}(String {p1}) {{\n        return {cls_a}.{sib}({p1});\n    }}\n}}\n"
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
            note: "new call on B to uniquely named changed static method".into(),
        }],
    }
}

fn method_sig_new_caller(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, &pkg_b) = rng.pick_pair(PACKAGES);
    let (_, op) = *rng.pick(OP_NAMES);
    let (existing_cls, existing) = *rng.pick(EXISTING1_NAMES);
    let (new_cls, new_caller) = *rng.pick(NEW_CALLER1_NAMES);
    let (ctrl_cls, ctrl_caller) = *rng.pick(CONTROL_CALLER_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let cls_a = format!("{}Client", capitalize(pkg_a));
    let cls_b = format!("{}Client", capitalize(pkg_b));
    let decl_file = format!("src/main/java/com/acme/{pkg_a}/{cls_a}.java");
    let ctrl_decl_file = format!("src/main/java/com/acme/{pkg_b}/{cls_b}.java");
    let caller_file = format!("src/main/java/com/acme/api/{new_cls}.java");

    EvalScenario {
        id: "java_15_method_sig_new_caller".into(),
        language: Language::Java,
        category: Category::MethodSigNewCaller,
        a_change: ChangeKind::Signature,
        description: format!(
            "Concrete instance method: A drops 2nd param of {cls_a}.{op}; B instantiates {cls_a} + control {cls_b}"
        ),
        base: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "package com.acme.{pkg_a};\n\npublic class {cls_a} {{\n    public boolean {op}(String {p1}, String {p2}) {{\n        return !{p1}.isEmpty() && !{p2}.isEmpty();\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                &ctrl_decl_file,
                format!(
                    "package com.acme.{pkg_b};\n\npublic class {cls_b} {{\n    public boolean {op}(String {p1}, String {p2}) {{\n        return {p1}.equals({p2});\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                format!("src/main/java/com/acme/api/{existing_cls}.java"),
                format!(
                    "package com.acme.api;\n\nimport com.acme.{pkg_a}.{cls_a};\n\npublic class {existing_cls} {{\n    public static boolean {existing}(String {p1}, String {p2}) {{\n        {cls_a} client = new {cls_a}();\n        return client.{op}({p1}, {p2});\n    }}\n}}\n"
                ),
            ),
        ],
        a: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "package com.acme.{pkg_a};\n\npublic class {cls_a} {{\n    public boolean {op}(String {p1}) {{\n        return !{p1}.isEmpty();\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                format!("src/main/java/com/acme/api/{existing_cls}.java"),
                format!(
                    "package com.acme.api;\n\nimport com.acme.{pkg_a}.{cls_a};\n\npublic class {existing_cls} {{\n    public static boolean {existing}(String {p1}, String {p2}) {{\n        {cls_a} client = new {cls_a}();\n        return client.{op}({p1});\n    }}\n}}\n"
                ),
            ),
        ],
        b: vec![
            FileOp::write(
                &caller_file,
                format!(
                    "package com.acme.api;\n\nimport com.acme.{pkg_a}.{cls_a};\n\npublic class {new_cls} {{\n    public static boolean {new_caller}(String {p1}, String {p2}) {{\n        {cls_a} client = new {cls_a}();\n        return client.{op}({p1}, {p2});\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                format!("src/main/java/com/acme/api/{ctrl_cls}.java"),
                format!(
                    "package com.acme.api;\n\nimport com.acme.{pkg_b}.{cls_b};\n\npublic class {ctrl_cls} {{\n    public static boolean {ctrl_caller}(String {p1}, String {p2}) {{\n        {cls_b} client = new {cls_b}();\n        return client.{op}({p1}, {p2});\n    }}\n}}\n"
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
    let (existing_cls, existing) = *rng.pick(EXISTING1_NAMES);
    let (ctrl_cls, ctrl_caller) = *rng.pick(CONTROL_CALLER_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let decl_file = format!("src/main/java/com/acme/domain/{pkg_a}/Engine.java");
    let ctrl_decl_file = format!("src/main/java/com/acme/domain/{pkg_b}/Engine.java");

    EvalScenario {
        id: "java_16_nested_pkg_multi_layer".into(),
        language: Language::Java,
        category: Category::NestedPkgMultiLayer,
        a_change: ChangeKind::Signature,
        description: format!(
            "Nested com.acme.domain.{pkg_a}.Engine: A changes {op} return type boolean -> int; B adds callers in cli, worker, web + control"
        ),
        base: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "package com.acme.domain.{pkg_a};\n\npublic class Engine {{\n    public static boolean {op}(String {p1}, String {p2}) {{\n        return !{p1}.isEmpty() && !{p2}.isEmpty();\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                &ctrl_decl_file,
                format!(
                    "package com.acme.domain.{pkg_b};\n\npublic class Engine {{\n    public static boolean {op}(String {p1}, String {p2}) {{\n        return {p1}.equals({p2});\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                format!("src/main/java/com/acme/api/{existing_cls}.java"),
                format!(
                    "package com.acme.api;\n\nimport com.acme.domain.{pkg_a}.Engine;\n\npublic class {existing_cls} {{\n    public static boolean {existing}(String {p1}, String {p2}) {{\n        return Engine.{op}({p1}, {p2});\n    }}\n}}\n"
                ),
            ),
        ],
        a: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "package com.acme.domain.{pkg_a};\n\npublic class Engine {{\n    public static int {op}(String {p1}, String {p2}) {{\n        return (!{p1}.isEmpty() && !{p2}.isEmpty()) ? 1 : 0;\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                format!("src/main/java/com/acme/api/{existing_cls}.java"),
                format!(
                    "package com.acme.api;\n\nimport com.acme.domain.{pkg_a}.Engine;\n\npublic class {existing_cls} {{\n    public static boolean {existing}(String {p1}, String {p2}) {{\n        return Engine.{op}({p1}, {p2}) > 0;\n    }}\n}}\n"
                ),
            ),
        ],
        b: vec![
            FileOp::write(
                "src/main/java/com/acme/cli/RunCli.java",
                format!(
                    "package com.acme.cli;\n\nimport com.acme.domain.{pkg_a}.Engine;\n\npublic class RunCli {{\n    public static int runCli(String {p1}, String {p2}) {{\n        return Engine.{op}({p1}, {p2}) ? 0 : 1;\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                "src/main/java/com/acme/worker/RunJob.java",
                format!(
                    "package com.acme.worker;\n\nimport com.acme.domain.{pkg_a}.Engine;\n\npublic class RunJob {{\n    public static boolean runJob(String {p1}, String {p2}) {{\n        boolean ok = Engine.{op}({p1}, {p2});\n        return ok;\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                "src/main/java/com/acme/web/HandleRoute.java",
                format!(
                    "package com.acme.web;\n\nimport com.acme.domain.{pkg_a}.Engine;\n\npublic class HandleRoute {{\n    public static boolean handleRoute(String {p1}, String {p2}) {{\n        return Engine.{op}({p1}, {p2});\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                format!("src/main/java/com/acme/web/{ctrl_cls}.java"),
                format!(
                    "package com.acme.web;\n\nimport com.acme.domain.{pkg_b}.Engine;\n\npublic class {ctrl_cls} {{\n    public static boolean {ctrl_caller}(String {p1}, String {p2}) {{\n        return Engine.{op}({p1}, {p2});\n    }}\n}}\n"
                ),
            ),
        ],
        expected: vec![
            ExpectedInteraction {
                caller_file: "src/main/java/com/acme/cli/RunCli.java".into(),
                caller_name: "runCli".into(),
                decl_base_file: decl_file.clone(),
                decl_a_file: decl_file.clone(),
                decl_name: op.into(),
                allow_identified: true,
                note: "cli caller invoking return-type-changed nested package method".into(),
            },
            ExpectedInteraction {
                caller_file: "src/main/java/com/acme/worker/RunJob.java".into(),
                caller_name: "runJob".into(),
                decl_base_file: decl_file.clone(),
                decl_a_file: decl_file.clone(),
                decl_name: op.into(),
                allow_identified: true,
                note: "worker caller invoking return-type-changed nested package method".into(),
            },
            ExpectedInteraction {
                caller_file: "src/main/java/com/acme/web/HandleRoute.java".into(),
                caller_name: "handleRoute".into(),
                decl_base_file: decl_file.clone(),
                decl_a_file: decl_file,
                decl_name: op.into(),
                allow_identified: true,
                note: "web caller invoking return-type-changed nested package method".into(),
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

    let decl_file = format!("src/main/java/com/acme/{pkg_a}/Pipeline.java");

    EvalScenario {
        id: "java_17_intra_file_new_caller".into(),
        language: Language::Java,
        category: Category::IntraFileNewCaller,
        a_change: ChangeKind::Signature,
        description: format!(
            "Intra-class call in {decl_file}: A changes normalizeStep param String -> int; B appends runPipeline & runBatch"
        ),
        base: vec![FileOp::write(
            &decl_file,
            format!(
                "package com.acme.{pkg_a};\n\npublic class Pipeline {{\n    private static String normalizeStep(String {p1}, String {p2}) {{\n        return {p1} + \":\" + {p2};\n    }}\n\n    public static String {existing}(String {p1}, String {p2}) {{\n        return normalizeStep({p1}, {p2});\n    }}\n\n{pad}    public static String {helper}() {{\n        return \"alive\";\n    }}\n}}\n"
            ),
        )],
        a: vec![FileOp::write(
            &decl_file,
            format!(
                "package com.acme.{pkg_a};\n\npublic class Pipeline {{\n    private static String normalizeStep(String {p1}, int {p2}) {{\n        return {p2} > 0 ? {p1} : \"\";\n    }}\n\n    public static String {existing}(String {p1}, String {p2}) {{\n        return normalizeStep({p1}, {p2}.length());\n    }}\n\n{pad}    public static String {helper}() {{\n        return \"alive\";\n    }}\n}}\n"
            ),
        )],
        b: vec![FileOp::write(
            &decl_file,
            format!(
                "package com.acme.{pkg_a};\n\npublic class Pipeline {{\n    private static String normalizeStep(String {p1}, String {p2}) {{\n        return {p1} + \":\" + {p2};\n    }}\n\n    public static String {existing}(String {p1}, String {p2}) {{\n        return normalizeStep({p1}, {p2});\n    }}\n\n{pad}    public static String {helper}() {{\n        return \"alive\";\n    }}\n\n    public static String runPipeline(String {p1}, String {p2}) {{\n        return normalizeStep({p1}, {p2});\n    }}\n\n    public static String runBatch(String {p1}, String {p2}) {{\n        return normalizeStep({p2}, {p1});\n    }}\n}}\n"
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
                note: "same-class new method runPipeline calling A's signature-changed helper".into(),
            },
            ExpectedInteraction {
                caller_file: decl_file.clone(),
                caller_name: "runBatch".into(),
                decl_base_file: decl_file.clone(),
                decl_a_file: decl_file,
                decl_name: "normalizeStep".into(),
                allow_identified: true,
                note: "same-class new method runBatch calling A's signature-changed helper".into(),
            },
        ],
    }
}

fn aliased_or_static_import_call(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, _) = rng.pick_pair(PACKAGES);
    let (op_p, _) = *rng.pick(OP_NAMES);
    let (existing_cls, existing) = *rng.pick(EXISTING1_NAMES);
    let (c1_cls, c1) = *rng.pick(NEW_CALLER1_NAMES);
    let (c2_cls, c2) = *rng.pick(NEW_CALLER2_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let cls = format!("{}Policy", capitalize(pkg_a));
    let unique_op = format!("{pkg_a}{op_p}");
    let decl_file = format!("src/main/java/com/acme/{pkg_a}/{cls}.java");
    let c1_file = format!("src/main/java/com/acme/api/{c1_cls}.java");
    let c2_file = format!("src/main/java/com/acme/worker/{c2_cls}.java");

    EvalScenario {
        id: "java_18_aliased_or_static_import_call".into(),
        language: Language::Java,
        category: Category::AliasedOrStaticImportCall,
        a_change: ChangeKind::Signature,
        description: format!(
            "Java static imports: A adds 3rd param to {cls}.{unique_op}; B adds StaticApi & StaticWorker using `import static`"
        ),
        base: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "package com.acme.{pkg_a};\n\npublic class {cls} {{\n    public static boolean {unique_op}(String {p1}, String {p2}) {{\n        return !{p1}.isEmpty() && !{p2}.isEmpty();\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                format!("src/main/java/com/acme/api/{existing_cls}.java"),
                format!(
                    "package com.acme.api;\n\nimport static com.acme.{pkg_a}.{cls}.{unique_op};\n\npublic class {existing_cls} {{\n    public static boolean {existing}(String {p1}, String {p2}) {{\n        return {unique_op}({p1}, {p2});\n    }}\n}}\n"
                ),
            ),
        ],
        a: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "package com.acme.{pkg_a};\n\npublic class {cls} {{\n    public static boolean {unique_op}(String {p1}, String {p2}, boolean strict) {{\n        return strict ? {p1}.length() > 2 : !{p2}.isEmpty();\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                format!("src/main/java/com/acme/api/{existing_cls}.java"),
                format!(
                    "package com.acme.api;\n\nimport static com.acme.{pkg_a}.{cls}.{unique_op};\n\npublic class {existing_cls} {{\n    public static boolean {existing}(String {p1}, String {p2}) {{\n        return {unique_op}({p1}, {p2}, true);\n    }}\n}}\n"
                ),
            ),
        ],
        b: vec![
            FileOp::write(
                &c1_file,
                format!(
                    "package com.acme.api;\n\nimport static com.acme.{pkg_a}.{cls}.{unique_op};\n\npublic class {c1_cls} {{\n    public static boolean {c1}(String {p1}, String {p2}) {{\n        return {unique_op}({p1}, {p2});\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                &c2_file,
                format!(
                    "package com.acme.worker;\n\nimport static com.acme.{pkg_a}.{cls}.{unique_op};\n\npublic class {c2_cls} {{\n    public static boolean {c2}(String {p1}, String {p2}) {{\n        return {unique_op}({p2}, {p1});\n    }}\n}}\n"
                ),
            ),
        ],
        expected: vec![
            ExpectedInteraction {
                caller_file: c1_file,
                caller_name: c1.into(),
                decl_base_file: decl_file.clone(),
                decl_a_file: decl_file.clone(),
                decl_name: unique_op.clone(),
                allow_identified: true,
                note: "static-import call from com.acme.api to A's changed method".into(),
            },
            ExpectedInteraction {
                caller_file: c2_file,
                caller_name: c2.into(),
                decl_base_file: decl_file.clone(),
                decl_a_file: decl_file,
                decl_name: unique_op,
                allow_identified: true,
                note: "static-import call from com.acme.worker to A's changed method".into(),
            },
        ],
    }
}

fn call_shapes_control_flow(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, &pkg_b) = rng.pick_pair(PACKAGES);
    let (&(_, op1), &(_, op2)) = rng.pick_pair(OP_NAMES);
    let (ctrl_cls, ctrl) = *rng.pick(CONTROL_CALLER_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let decl_file = format!("src/main/java/com/acme/{pkg_a}/Ops.java");
    let ctrl_decl_file = format!("src/main/java/com/acme/{pkg_b}/Ops.java");

    EvalScenario {
        id: "java_19_call_shapes_control_flow".into(),
        language: Language::Java,
        category: Category::CallShapesControlFlow,
        a_change: ChangeKind::Body,
        description: format!(
            "Varied Java call shapes (try/finally, nested arg, lambda): A changes Ops.{op1} & {op2} bodies; B adds TryFlow, NestedFlow, LambdaFlow"
        ),
        base: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "package com.acme.{pkg_a};\n\npublic class Ops {{\n    public static boolean {op1}(String {p1}, String {p2}) {{\n        return !{p1}.isEmpty() && !{p2}.isEmpty();\n    }}\n\n    public static boolean {op2}(String {p1}, String {p2}) {{\n        return {p1}.length() > {p2}.length();\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                &ctrl_decl_file,
                format!(
                    "package com.acme.{pkg_b};\n\npublic class Ops {{\n    public static boolean {op1}(String {p1}, String {p2}) {{\n        return {p1}.equals({p2});\n    }}\n\n    public static boolean {op2}(String {p1}, String {p2}) {{\n        return !{p1}.equals({p2});\n    }}\n}}\n"
                ),
            ),
        ],
        a: vec![FileOp::write(
            &decl_file,
            format!(
                "package com.acme.{pkg_a};\n\npublic class Ops {{\n    public static boolean {op1}(String {p1}, String {p2}) {{\n        return {p1}.length() > 3 && {p2}.length() > 3;\n    }}\n\n    public static boolean {op2}(String {p1}, String {p2}) {{\n        return {p1}.length() >= {p2}.length() + 2;\n    }}\n}}\n"
            ),
        )],
        b: vec![
            FileOp::write(
                "src/main/java/com/acme/api/TryFlow.java",
                format!(
                    "package com.acme.api;\n\nimport com.acme.{pkg_a}.Ops;\n\npublic class TryFlow {{\n    public static boolean tryFlow(String {p1}, String {p2}) {{\n        try {{\n            return Ops.{op1}({p1}, {p2});\n        }} finally {{\n            {p1}.length();\n        }}\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                "src/main/java/com/acme/api/NestedFlow.java",
                format!(
                    "package com.acme.api;\n\nimport com.acme.{pkg_a}.Ops;\n\npublic class NestedFlow {{\n    private static boolean wrapResult(boolean v) {{\n        return !v;\n    }}\n\n    public static boolean nestedFlow(String {p1}, String {p2}) {{\n        return wrapResult(Ops.{op2}({p1}, {p2}));\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                "src/main/java/com/acme/api/LambdaFlow.java",
                format!(
                    "package com.acme.api;\n\nimport com.acme.{pkg_a}.Ops;\nimport java.util.function.Supplier;\n\npublic class LambdaFlow {{\n    public static boolean lambdaFlow(String {p1}, String {p2}) {{\n        Supplier<Boolean> s = () -> Ops.{op1}({p1}, {p2});\n        return s.get();\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                format!("src/main/java/com/acme/api/{ctrl_cls}.java"),
                format!(
                    "package com.acme.api;\n\nimport com.acme.{pkg_b}.Ops;\n\npublic class {ctrl_cls} {{\n    public static boolean {ctrl}(String {p1}, String {p2}) {{\n        return Ops.{op1}({p1}, {p2});\n    }}\n}}\n"
                ),
            ),
        ],
        expected: vec![
            ExpectedInteraction {
                caller_file: "src/main/java/com/acme/api/TryFlow.java".into(),
                caller_name: "tryFlow".into(),
                decl_base_file: decl_file.clone(),
                decl_a_file: decl_file.clone(),
                decl_name: op1.into(),
                allow_identified: true,
                note: "try-finally block calling body-changed method".into(),
            },
            ExpectedInteraction {
                caller_file: "src/main/java/com/acme/api/NestedFlow.java".into(),
                caller_name: "nestedFlow".into(),
                decl_base_file: decl_file.clone(),
                decl_a_file: decl_file.clone(),
                decl_name: op2.into(),
                allow_identified: true,
                note: "nested call expression in argument position calling body-changed method".into(),
            },
            ExpectedInteraction {
                caller_file: "src/main/java/com/acme/api/LambdaFlow.java".into(),
                caller_name: "lambdaFlow".into(),
                decl_base_file: decl_file.clone(),
                decl_a_file: decl_file,
                decl_name: op1.into(),
                allow_identified: true,
                note: "lambda supplier body calling body-changed method".into(),
            },
        ],
    }
}

fn multi_decl_cross_pkg_fanin(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, &pkg_b, &pkg_c) = rng.pick_triple(PACKAGES);
    let (&(_, op1), &(_, op2)) = rng.pick_pair(OP_NAMES);
    let (ctrl_cls, ctrl) = *rng.pick(CONTROL_CALLER_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let decl_a = format!("src/main/java/com/acme/{pkg_a}/Service.java");
    let decl_c = format!("src/main/java/com/acme/{pkg_c}/Rules.java");
    let ctrl_b = format!("src/main/java/com/acme/{pkg_b}/Service.java");

    EvalScenario {
        id: "java_20_multi_decl_cross_pkg_fanin".into(),
        language: Language::Java,
        category: Category::MultiDeclCrossPkgFanin,
        a_change: ChangeKind::Signature,
        description: format!(
            "Multi-package fan-in: A changes {pkg_a}.Service.{op1} (sig) & {pkg_c}.Rules.{op2} (body); B adds Flow.runOrchestrator calling both + Check.checkRule"
        ),
        base: vec![
            FileOp::write(
                &decl_a,
                format!(
                    "package com.acme.{pkg_a};\n\npublic class Service {{\n    public static boolean {op1}(String {p1}, String {p2}) {{\n        return !{p1}.isEmpty() && !{p2}.isEmpty();\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                &decl_c,
                format!(
                    "package com.acme.{pkg_c};\n\npublic class Rules {{\n    public static boolean {op2}(String {p1}, String {p2}) {{\n        return !{p1}.isEmpty() && !{p2}.isEmpty();\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                &ctrl_b,
                format!(
                    "package com.acme.{pkg_b};\n\npublic class Service {{\n    public static boolean {op1}(String {p1}, String {p2}) {{\n        return {p1}.equals({p2});\n    }}\n\n    public static boolean {op2}(String {p1}, String {p2}) {{\n        return !{p1}.equals({p2});\n    }}\n}}\n"
                ),
            ),
        ],
        a: vec![
            FileOp::write(
                &decl_a,
                format!(
                    "package com.acme.{pkg_a};\n\npublic class Service {{\n    public static boolean {op1}(String {p1}) {{\n        return !{p1}.isEmpty();\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                &decl_c,
                format!(
                    "package com.acme.{pkg_c};\n\npublic class Rules {{\n    public static boolean {op2}(String {p1}, String {p2}) {{\n        return {p1}.length() >= 4 && {p2}.length() >= 4;\n    }}\n}}\n"
                ),
            ),
        ],
        b: vec![
            FileOp::write(
                "src/main/java/com/acme/orchestrator/Flow.java",
                format!(
                    "package com.acme.orchestrator;\n\nimport com.acme.{pkg_a}.Service;\nimport com.acme.{pkg_c}.Rules;\n\npublic class Flow {{\n    public static boolean runOrchestrator(String {p1}, String {p2}) {{\n        return Service.{op1}({p1}, {p2}) && Rules.{op2}({p1}, {p2});\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                "src/main/java/com/acme/api/Check.java",
                format!(
                    "package com.acme.api;\n\nimport com.acme.{pkg_c}.Rules;\n\npublic class Check {{\n    public static boolean checkRule(String {p1}, String {p2}) {{\n        return Rules.{op2}({p1}, {p2});\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                format!("src/main/java/com/acme/api/{ctrl_cls}.java"),
                format!(
                    "package com.acme.api;\n\nimport com.acme.{pkg_b}.Service;\n\npublic class {ctrl_cls} {{\n    public static boolean {ctrl}(String {p1}, String {p2}) {{\n        return Service.{op1}({p1}, {p2}) && Service.{op2}({p1}, {p2});\n    }}\n}}\n"
                ),
            ),
        ],
        expected: vec![
            ExpectedInteraction {
                caller_file: "src/main/java/com/acme/orchestrator/Flow.java".into(),
                caller_name: "runOrchestrator".into(),
                decl_base_file: decl_a.clone(),
                decl_a_file: decl_a,
                decl_name: op1.into(),
                allow_identified: true,
                note: "orchestrator invoking first changed package method".into(),
            },
            ExpectedInteraction {
                caller_file: "src/main/java/com/acme/orchestrator/Flow.java".into(),
                caller_name: "runOrchestrator".into(),
                decl_base_file: decl_c.clone(),
                decl_a_file: decl_c.clone(),
                decl_name: op2.into(),
                allow_identified: true,
                note: "orchestrator invoking second changed package method".into(),
            },
            ExpectedInteraction {
                caller_file: "src/main/java/com/acme/api/Check.java".into(),
                caller_name: "checkRule".into(),
                decl_base_file: decl_c.clone(),
                decl_a_file: decl_c,
                decl_name: op2.into(),
                allow_identified: true,
                note: "api caller invoking second changed package method".into(),
            },
        ],
    }
}

fn versioned_or_scoped_pkg(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, &pkg_b) = rng.pick_pair(PACKAGES);
    let (_, op) = *rng.pick(OP_NAMES);
    let (ctrl_cls, ctrl) = *rng.pick(CONTROL_CALLER_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let decl_file = format!("src/main/java/com/acme/v2/{pkg_a}/V2Service.java");
    let ctrl_decl_file = format!("src/main/java/com/acme/v2/{pkg_b}/V2Service.java");

    EvalScenario {
        id: "java_21_versioned_or_scoped_pkg".into(),
        language: Language::Java,
        category: Category::VersionedOrScopedPkg,
        a_change: ChangeKind::Signature,
        description: format!(
            "Versioned Java package com.acme.v2.{pkg_a}: A drops 2nd param of V2Service.{op}; B adds V2Handler & V2Worker"
        ),
        base: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "package com.acme.v2.{pkg_a};\n\npublic class V2Service {{\n    public static boolean {op}(String {p1}, String {p2}) {{\n        return !{p1}.isEmpty() && !{p2}.isEmpty();\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                &ctrl_decl_file,
                format!(
                    "package com.acme.v2.{pkg_b};\n\npublic class V2Service {{\n    public static boolean {op}(String {p1}, String {p2}) {{\n        return {p1}.equals({p2});\n    }}\n}}\n"
                ),
            ),
        ],
        a: vec![FileOp::write(
            &decl_file,
            format!(
                "package com.acme.v2.{pkg_a};\n\npublic class V2Service {{\n    public static boolean {op}(String {p1}) {{\n        return !{p1}.isEmpty();\n    }}\n}}\n"
            ),
        )],
        b: vec![
            FileOp::write(
                "src/main/java/com/acme/api/V2Handler.java",
                format!(
                    "package com.acme.api;\n\nimport com.acme.v2.{pkg_a}.V2Service;\n\npublic class V2Handler {{\n    public static boolean v2Handler(String {p1}, String {p2}) {{\n        return V2Service.{op}({p1}, {p2});\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                "src/main/java/com/acme/jobs/V2Worker.java",
                format!(
                    "package com.acme.jobs;\n\nimport com.acme.v2.{pkg_a}.V2Service;\n\npublic class V2Worker {{\n    public static boolean v2Worker(String {p1}, String {p2}) {{\n        return V2Service.{op}({p2}, {p1});\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                format!("src/main/java/com/acme/api/{ctrl_cls}.java"),
                format!(
                    "package com.acme.api;\n\nimport com.acme.v2.{pkg_b}.V2Service;\n\npublic class {ctrl_cls} {{\n    public static boolean {ctrl}(String {p1}, String {p2}) {{\n        return V2Service.{op}({p1}, {p2});\n    }}\n}}\n"
                ),
            ),
        ],
        expected: vec![
            ExpectedInteraction {
                caller_file: "src/main/java/com/acme/api/V2Handler.java".into(),
                caller_name: "v2Handler".into(),
                decl_base_file: decl_file.clone(),
                decl_a_file: decl_file.clone(),
                decl_name: op.into(),
                allow_identified: true,
                note: "v2 package caller V2Handler".into(),
            },
            ExpectedInteraction {
                caller_file: "src/main/java/com/acme/jobs/V2Worker.java".into(),
                caller_name: "v2Worker".into(),
                decl_base_file: decl_file.clone(),
                decl_a_file: decl_file,
                decl_name: op.into(),
                allow_identified: true,
                note: "v2 package caller V2Worker".into(),
            },
        ],
    }
}

fn removal_multi_caller_file_delete(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, &pkg_b) = rng.pick_pair(PACKAGES);
    let (_, op) = *rng.pick(OP_NAMES);
    let (_, sib) = *rng.pick(SIBLING_OP_NAMES);
    let (ctrl_cls, ctrl) = *rng.pick(CONTROL_CALLER_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let decl_file = format!("src/main/java/com/acme/{pkg_a}/LegacyOps.java");
    let ctrl_decl_file = format!("src/main/java/com/acme/{pkg_b}/LegacyOps.java");

    EvalScenario {
        id: "java_22_removal_multi_caller_file_delete".into(),
        language: Language::Java,
        category: Category::RemovalMultiCallerFileDelete,
        a_change: ChangeKind::Removal,
        description: format!(
            "Whole-file deletion: A deletes {decl_file}; B adds LegacyApi & LegacyJob calling LegacyOps.{op} + control"
        ),
        base: vec![
            FileOp::write(
                format!("src/main/java/com/acme/{pkg_a}/CoreOps.java"),
                format!(
                    "package com.acme.{pkg_a};\n\npublic class CoreOps {{\n    public static boolean {sib}(String {p1}) {{\n        return !{p1}.isEmpty();\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                &decl_file,
                format!(
                    "package com.acme.{pkg_a};\n\npublic class LegacyOps {{\n    public static boolean {op}(String {p1}, String {p2}) {{\n        return !{p1}.isEmpty() && !{p2}.isEmpty();\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                &ctrl_decl_file,
                format!(
                    "package com.acme.{pkg_b};\n\npublic class LegacyOps {{\n    public static boolean {op}(String {p1}, String {p2}) {{\n        return {p1}.equals({p2});\n    }}\n}}\n"
                ),
            ),
        ],
        a: vec![FileOp::delete(&decl_file)],
        b: vec![
            FileOp::write(
                "src/main/java/com/acme/api/LegacyApi.java",
                format!(
                    "package com.acme.api;\n\nimport com.acme.{pkg_a}.LegacyOps;\n\npublic class LegacyApi {{\n    public static boolean legacyApi(String {p1}, String {p2}) {{\n        return LegacyOps.{op}({p1}, {p2});\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                "src/main/java/com/acme/batch/LegacyJob.java",
                format!(
                    "package com.acme.batch;\n\nimport com.acme.{pkg_a}.LegacyOps;\n\npublic class LegacyJob {{\n    public static boolean legacyJob(String {p1}, String {p2}) {{\n        return LegacyOps.{op}({p2}, {p1});\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                format!("src/main/java/com/acme/api/{ctrl_cls}.java"),
                format!(
                    "package com.acme.api;\n\nimport com.acme.{pkg_b}.LegacyOps;\n\npublic class {ctrl_cls} {{\n    public static boolean {ctrl}(String {p1}, String {p2}) {{\n        return LegacyOps.{op}({p1}, {p2});\n    }}\n}}\n"
                ),
            ),
        ],
        expected: vec![
            ExpectedInteraction {
                caller_file: "src/main/java/com/acme/api/LegacyApi.java".into(),
                caller_name: "legacyApi".into(),
                decl_base_file: decl_file.clone(),
                decl_a_file: decl_file.clone(),
                decl_name: op.into(),
                allow_identified: true,
                note: "new api caller invoking method in file deleted on A".into(),
            },
            ExpectedInteraction {
                caller_file: "src/main/java/com/acme/batch/LegacyJob.java".into(),
                caller_name: "legacyJob".into(),
                decl_base_file: decl_file.clone(),
                decl_a_file: decl_file,
                decl_name: op.into(),
                allow_identified: true,
                note: "new batch caller invoking method in file deleted on A".into(),
            },
        ],
    }
}

fn body_multi_caller_error_path(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, &pkg_b) = rng.pick_pair(PACKAGES);
    let (_, op) = *rng.pick(OP_NAMES);
    let (ctrl_cls, ctrl) = *rng.pick(CONTROL_CALLER_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let decl_file = format!("src/main/java/com/acme/lib/{pkg_a}/Validator.java");
    let ctrl_decl_file = format!("src/main/java/com/acme/lib/{pkg_b}/Validator.java");

    EvalScenario {
        id: "java_23_body_multi_caller_error_path".into(),
        language: Language::Java,
        category: Category::BodyMultiCallerErrorPath,
        a_change: ChangeKind::Body,
        description: format!(
            "Body-only change in com.acme.lib.{pkg_a}.Validator: B adds static caller, instance method Processor.handle, cron caller + control"
        ),
        base: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "package com.acme.lib.{pkg_a};\n\npublic class Validator {{\n    public static boolean {op}(String {p1}, String {p2}) {{\n        return !{p1}.isEmpty() && !{p2}.isEmpty();\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                &ctrl_decl_file,
                format!(
                    "package com.acme.lib.{pkg_b};\n\npublic class Validator {{\n    public static boolean {op}(String {p1}, String {p2}) {{\n        return {p1}.equals({p2});\n    }}\n}}\n"
                ),
            ),
        ],
        a: vec![FileOp::write(
            &decl_file,
            format!(
                "package com.acme.lib.{pkg_a};\n\npublic class Validator {{\n    public static boolean {op}(String {p1}, String {p2}) {{\n        if ({p1}.length() < 5) {{\n            return false;\n        }}\n        return !{p1}.equals({p2});\n    }}\n}}\n"
            ),
        )],
        b: vec![
            FileOp::write(
                "src/main/java/com/acme/api/Intake.java",
                format!(
                    "package com.acme.api;\n\nimport com.acme.lib.{pkg_a}.Validator;\n\npublic class Intake {{\n    public static boolean intakeCheck(String {p1}, String {p2}) {{\n        return Validator.{op}({p1}, {p2});\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                "src/main/java/com/acme/worker/Processor.java",
                format!(
                    "package com.acme.worker;\n\nimport com.acme.lib.{pkg_a}.Validator;\n\npublic class Processor {{\n    public boolean handle(String {p1}, String {p2}) {{\n        return Validator.{op}({p1}, {p2});\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                "src/main/java/com/acme/cron/Sweep.java",
                format!(
                    "package com.acme.cron;\n\nimport com.acme.lib.{pkg_a}.Validator;\n\npublic class Sweep {{\n    public static int sweepCheck(String {p1}, String {p2}) {{\n        return Validator.{op}({p1}, {p2}) ? 1 : 0;\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                format!("src/main/java/com/acme/api/{ctrl_cls}.java"),
                format!(
                    "package com.acme.api;\n\nimport com.acme.lib.{pkg_b}.Validator;\n\npublic class {ctrl_cls} {{\n    public static boolean {ctrl}(String {p1}, String {p2}) {{\n        return Validator.{op}({p1}, {p2});\n    }}\n}}\n"
                ),
            ),
        ],
        expected: vec![
            ExpectedInteraction {
                caller_file: "src/main/java/com/acme/api/Intake.java".into(),
                caller_name: "intakeCheck".into(),
                decl_base_file: decl_file.clone(),
                decl_a_file: decl_file.clone(),
                decl_name: op.into(),
                allow_identified: true,
                note: "api static caller invoking body-changed validator".into(),
            },
            ExpectedInteraction {
                caller_file: "src/main/java/com/acme/worker/Processor.java".into(),
                caller_name: "handle".into(),
                decl_base_file: decl_file.clone(),
                decl_a_file: decl_file.clone(),
                decl_name: op.into(),
                allow_identified: true,
                note: "instance method caller Processor.handle invoking body-changed validator".into(),
            },
            ExpectedInteraction {
                caller_file: "src/main/java/com/acme/cron/Sweep.java".into(),
                caller_name: "sweepCheck".into(),
                decl_base_file: decl_file.clone(),
                decl_a_file: decl_file,
                decl_name: op.into(),
                allow_identified: true,
                note: "cron caller invoking body-changed validator".into(),
            },
        ],
    }
}

fn generic_fn_positive(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, &pkg_b) = rng.pick_pair(PACKAGES);
    let (_, op) = *rng.pick(OP_NAMES);
    let (ctrl_cls, ctrl) = *rng.pick(CONTROL_CALLER_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let decl_file = format!("src/main/java/com/acme/{pkg_a}/Codec.java");
    let ctrl_decl_file = format!("src/main/java/com/acme/{pkg_b}/Codec.java");

    EvalScenario {
        id: "java_24_generic_fn_positive".into(),
        language: Language::Java,
        category: Category::GenericFnPositive,
        a_change: ChangeKind::Signature,
        description: format!(
            "Java generic method Codec.{op}<T>: A drops tag param; B adds inferred and explicit <String> generic callers + control"
        ),
        base: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "package com.acme.{pkg_a};\n\npublic class Codec {{\n    public static <T> T {op}(T item, String tag) {{\n        if (tag.isEmpty()) {{ throw new IllegalArgumentException(); }}\n        return item;\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                &ctrl_decl_file,
                format!(
                    "package com.acme.{pkg_b};\n\npublic class Codec {{\n    public static <T> T {op}(T item, String tag) {{\n        return item;\n    }}\n}}\n"
                ),
            ),
        ],
        a: vec![FileOp::write(
            &decl_file,
            format!(
                "package com.acme.{pkg_a};\n\npublic class Codec {{\n    public static <T> T {op}(T item) {{\n        return item;\n    }}\n}}\n"
            ),
        )],
        b: vec![
            FileOp::write(
                "src/main/java/com/acme/api/InferredGeneric.java",
                format!(
                    "package com.acme.api;\n\nimport com.acme.{pkg_a}.Codec;\n\npublic class InferredGeneric {{\n    public static String inferredGeneric(String {p1}, String {p2}) {{\n        return Codec.{op}({p1}, {p2});\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                "src/main/java/com/acme/api/ExplicitGeneric.java",
                format!(
                    "package com.acme.api;\n\nimport com.acme.{pkg_a}.Codec;\n\npublic class ExplicitGeneric {{\n    public static String explicitGeneric(String {p1}, String {p2}) {{\n        return Codec.<String>{op}({p1}, {p2});\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                format!("src/main/java/com/acme/api/{ctrl_cls}.java"),
                format!(
                    "package com.acme.api;\n\nimport com.acme.{pkg_b}.Codec;\n\npublic class {ctrl_cls} {{\n    public static String {ctrl}(String {p1}, String {p2}) {{\n        return Codec.{op}({p1}, {p2});\n    }}\n}}\n"
                ),
            ),
        ],
        expected: vec![
            ExpectedInteraction {
                caller_file: "src/main/java/com/acme/api/InferredGeneric.java".into(),
                caller_name: "inferredGeneric".into(),
                decl_base_file: decl_file.clone(),
                decl_a_file: decl_file.clone(),
                decl_name: op.into(),
                allow_identified: true,
                note: "type-inferred generic call to A's changed generic method".into(),
            },
            ExpectedInteraction {
                caller_file: "src/main/java/com/acme/api/ExplicitGeneric.java".into(),
                caller_name: "explicitGeneric".into(),
                decl_base_file: decl_file.clone(),
                decl_a_file: decl_file,
                decl_name: op.into(),
                allow_identified: true,
                note: "explicit <String> type-witness call to A's changed generic method".into(),
            },
        ],
    }
}

fn multi_file_pkg_siblings(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, &pkg_b) = rng.pick_pair(PACKAGES);
    let (op_p, _) = *rng.pick(OP_NAMES);
    let (ctrl_cls, ctrl) = *rng.pick(CONTROL_CALLER_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let read_op = format!("read{op_p}");
    let write_op = format!("write{op_p}");
    let read_file = format!("src/main/java/com/acme/{pkg_a}/Reader.java");
    let write_file = format!("src/main/java/com/acme/{pkg_a}/Writer.java");

    EvalScenario {
        id: "java_25_multi_file_pkg_siblings".into(),
        language: Language::Java,
        category: Category::MultiFilePkgSiblings,
        a_change: ChangeKind::Signature,
        description: format!(
            "Multi-class Java package com.acme.{pkg_a} (Reader & Writer): A changes {read_op} & {write_op}; B adds ApiReader, ApiWriter, and SyncJob"
        ),
        base: vec![
            FileOp::write(
                &read_file,
                format!(
                    "package com.acme.{pkg_a};\n\npublic class Reader {{\n    public static boolean {read_op}(String {p1}, String {p2}) {{\n        return !{p1}.isEmpty() && !{p2}.isEmpty();\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                &write_file,
                format!(
                    "package com.acme.{pkg_a};\n\npublic class Writer {{\n    public static boolean {write_op}(String {p1}, String {p2}) {{\n        return !{p1}.isEmpty() && !{p2}.isEmpty();\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                format!("src/main/java/com/acme/{pkg_b}/Reader.java"),
                format!(
                    "package com.acme.{pkg_b};\n\npublic class Reader {{\n    public static boolean {read_op}(String {p1}, String {p2}) {{\n        return {p1}.equals({p2});\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                format!("src/main/java/com/acme/{pkg_b}/Writer.java"),
                format!(
                    "package com.acme.{pkg_b};\n\npublic class Writer {{\n    public static boolean {write_op}(String {p1}, String {p2}) {{\n        return !{p1}.equals({p2});\n    }}\n}}\n"
                ),
            ),
        ],
        a: vec![
            FileOp::write(
                &read_file,
                format!(
                    "package com.acme.{pkg_a};\n\npublic class Reader {{\n    public static boolean {read_op}(String {p1}) {{\n        return !{p1}.isEmpty();\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                &write_file,
                format!(
                    "package com.acme.{pkg_a};\n\npublic class Writer {{\n    public static boolean {write_op}(String {p1}) {{\n        return !{p1}.isEmpty();\n    }}\n}}\n"
                ),
            ),
        ],
        b: vec![
            FileOp::write(
                "src/main/java/com/acme/api/ApiReader.java",
                format!(
                    "package com.acme.api;\n\nimport com.acme.{pkg_a}.Reader;\n\npublic class ApiReader {{\n    public static boolean readFlow(String {p1}, String {p2}) {{\n        return Reader.{read_op}({p1}, {p2});\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                "src/main/java/com/acme/api/ApiWriter.java",
                format!(
                    "package com.acme.api;\n\nimport com.acme.{pkg_a}.Writer;\n\npublic class ApiWriter {{\n    public static boolean writeFlow(String {p1}, String {p2}) {{\n        return Writer.{write_op}({p1}, {p2});\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                "src/main/java/com/acme/jobs/SyncJob.java",
                format!(
                    "package com.acme.jobs;\n\nimport com.acme.{pkg_a}.Reader;\nimport com.acme.{pkg_a}.Writer;\n\npublic class SyncJob {{\n    public static boolean syncFlow(String {p1}, String {p2}) {{\n        return Reader.{read_op}({p1}, {p2}) && Writer.{write_op}({p1}, {p2});\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                format!("src/main/java/com/acme/api/{ctrl_cls}.java"),
                format!(
                    "package com.acme.api;\n\nimport com.acme.{pkg_b}.Reader;\nimport com.acme.{pkg_b}.Writer;\n\npublic class {ctrl_cls} {{\n    public static boolean {ctrl}(String {p1}, String {p2}) {{\n        return Reader.{read_op}({p1}, {p2}) && Writer.{write_op}({p1}, {p2});\n    }}\n}}\n"
                ),
            ),
        ],
        expected: vec![
            ExpectedInteraction {
                caller_file: "src/main/java/com/acme/api/ApiReader.java".into(),
                caller_name: "readFlow".into(),
                decl_base_file: read_file.clone(),
                decl_a_file: read_file.clone(),
                decl_name: read_op.clone(),
                allow_identified: true,
                note: "api reader calling changed Reader method".into(),
            },
            ExpectedInteraction {
                caller_file: "src/main/java/com/acme/api/ApiWriter.java".into(),
                caller_name: "writeFlow".into(),
                decl_base_file: write_file.clone(),
                decl_a_file: write_file.clone(),
                decl_name: write_op.clone(),
                allow_identified: true,
                note: "api writer calling changed Writer method".into(),
            },
            ExpectedInteraction {
                caller_file: "src/main/java/com/acme/jobs/SyncJob.java".into(),
                caller_name: "syncFlow".into(),
                decl_base_file: read_file.clone(),
                decl_a_file: read_file,
                decl_name: read_op,
                allow_identified: true,
                note: "sync job calling changed Reader method".into(),
            },
            ExpectedInteraction {
                caller_file: "src/main/java/com/acme/jobs/SyncJob.java".into(),
                caller_name: "syncFlow".into(),
                decl_base_file: write_file.clone(),
                decl_a_file: write_file,
                decl_name: write_op,
                allow_identified: true,
                note: "sync job calling changed Writer method".into(),
            },
        ],
    }
}

// ── Round 2: adversarial hard negatives targeting false `identified` ──────────

fn neg_overloads(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, _) = rng.pick_pair(PACKAGES);
    let (_, op) = *rng.pick(OP_NAMES);
    let pad = pad_lines(6);

    let decl_file = format!("src/main/java/com/acme/{pkg_a}/Formatter.java");

    EvalScenario {
        id: "java_26_neg_overloads".into(),
        language: Language::Java,
        category: Category::NegOverloads,
        a_change: ChangeKind::Signature,
        description: format!(
            "Hard negative (Java method overloads): A changes Formatter.{op}(String, int) -> {op}(String) only; B calls unchanged {op}(int) same-class and via import static"
        ),
        base: vec![FileOp::write(
            &decl_file,
            format!(
                "package com.acme.{pkg_a};\n\npublic class Formatter {{\n    public static String {op}(String input, int width) {{\n        return input.length() > width ? input.substring(0, width) : input;\n    }}\n\n{pad}    public static String {op}(int count) {{\n        return \"count=\" + count;\n    }}\n}}\n"
            ),
        )],
        a: vec![FileOp::write(
            &decl_file,
            format!(
                "package com.acme.{pkg_a};\n\npublic class Formatter {{\n    public static String {op}(String input) {{\n        return input.trim();\n    }}\n\n{pad}    public static String {op}(int count) {{\n        return \"count=\" + count;\n    }}\n}}\n"
            ),
        )],
        b: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "package com.acme.{pkg_a};\n\npublic class Formatter {{\n    public static String {op}(String input, int width) {{\n        return input.length() > width ? input.substring(0, width) : input;\n    }}\n\n{pad}    public static String {op}(int count) {{\n        return \"count=\" + count;\n    }}\n\n    public static String formatCountLocal(int n) {{\n        return {op}(n);\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                "src/main/java/com/acme/api/ApiFormat.java",
                format!(
                    "package com.acme.api;\n\nimport static com.acme.{pkg_a}.Formatter.{op};\n\npublic class ApiFormat {{\n    public static String formatCountStatic(int n) {{\n        return {op}(n);\n    }}\n}}\n"
                ),
            ),
        ],
        expected: vec![],
    }
}

fn neg_shadowed_names(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, _) = rng.pick_pair(PACKAGES);
    let (op_p, _) = *rng.pick(OP_NAMES);
    let (_, existing) = *rng.pick(EXISTING1_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);
    let pad = pad_lines(6);

    let unique_op = format!("{pkg_a}{op_p}");
    let decl_file = format!("src/main/java/com/acme/{pkg_a}/Validator.java");
    let shadow_file = "src/main/java/com/acme/api/ShadowCaller.java".to_owned();

    EvalScenario {
        id: "java_27_neg_shadowed_names".into(),
        language: Language::Java,
        category: Category::NegShadowedNames,
        a_change: ChangeKind::Signature,
        description: format!(
            "Hard negative (shadowed static import): A changes Validator.{unique_op}; ShadowCaller imports it statically, but B's nested LocalRule defines & calls its own `{unique_op}`"
        ),
        base: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "package com.acme.{pkg_a};\n\npublic class Validator {{\n    public static boolean {unique_op}(String {p1}, String {p2}) {{\n        return !{p1}.isEmpty() && !{p2}.isEmpty();\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                &shadow_file,
                format!(
                    "package com.acme.api;\n\nimport static com.acme.{pkg_a}.Validator.{unique_op};\n\npublic class ShadowCaller {{\n    public static boolean {existing}(String {p1}, String {p2}) {{\n        return {unique_op}({p1}, {p2});\n    }}\n\n{pad}    public static class LocalRule {{\n        private static boolean {unique_op}(String {p1}, String {p2}) {{\n            return {p1}.equals({p2});\n        }}\n    }}\n}}\n"
                ),
            ),
        ],
        a: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "package com.acme.{pkg_a};\n\npublic class Validator {{\n    public static boolean {unique_op}(String {p1}) {{\n        return !{p1}.isEmpty();\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                &shadow_file,
                format!(
                    "package com.acme.api;\n\nimport static com.acme.{pkg_a}.Validator.{unique_op};\n\npublic class ShadowCaller {{\n    public static boolean {existing}(String {p1}, String {p2}) {{\n        return {unique_op}({p1});\n    }}\n\n{pad}    public static class LocalRule {{\n        private static boolean {unique_op}(String {p1}, String {p2}) {{\n            return {p1}.equals({p2});\n        }}\n    }}\n}}\n"
                ),
            ),
        ],
        b: vec![FileOp::write(
            &shadow_file,
            format!(
                "package com.acme.api;\n\nimport static com.acme.{pkg_a}.Validator.{unique_op};\n\npublic class ShadowCaller {{\n    public static boolean {existing}(String {p1}, String {p2}) {{\n        return {unique_op}({p1}, {p2});\n    }}\n\n{pad}    public static class LocalRule {{\n        private static boolean {unique_op}(String {p1}, String {p2}) {{\n            return {p1}.equals({p2});\n        }}\n\n        public static boolean checkLocal(String {p1}, String {p2}) {{\n            return {unique_op}({p1}, {p2});\n        }}\n    }}\n}}\n"
            ),
        )],
        expected: vec![],
    }
}

fn neg_aliased_imports(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, &pkg_b) = rng.pick_pair(PACKAGES);
    let (op_p, _) = *rng.pick(OP_NAMES);
    let (_, sib) = *rng.pick(SIBLING_OP_NAMES);
    let (_, existing) = *rng.pick(EXISTING1_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let unique_op = format!("check{op_p}");
    let decl_a = format!("src/main/java/com/acme/{pkg_a}/Service.java");
    let decl_b = format!("src/main/java/com/acme/{pkg_b}/Service.java");

    EvalScenario {
        id: "java_28_neg_aliased_imports".into(),
        language: Language::Java,
        category: Category::NegAliasedImports,
        a_change: ChangeKind::Signature,
        description: format!(
            "Hard negative (qualified/static import disambiguation): A changes com.acme.{pkg_a}.Service.{unique_op}; B calls FQN com.acme.{pkg_b}.Service.{unique_op} and static-imports {pkg_b}.Service.{unique_op}"
        ),
        base: vec![
            FileOp::write(
                &decl_a,
                format!(
                    "package com.acme.{pkg_a};\n\npublic class Service {{\n    public static boolean {unique_op}(String {p1}, String {p2}) {{\n        return !{p1}.isEmpty() && !{p2}.isEmpty();\n    }}\n\n    public static boolean {sib}(String {p1}) {{\n        return !{p1}.isEmpty();\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                &decl_b,
                format!(
                    "package com.acme.{pkg_b};\n\npublic class Service {{\n    public static boolean {unique_op}(String {p1}, String {p2}) {{\n        return {p1}.equals({p2});\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                "src/main/java/com/acme/api/QualifiedCaller.java",
                format!(
                    "package com.acme.api;\n\nimport com.acme.{pkg_a}.Service;\n\npublic class QualifiedCaller {{\n    public static boolean {existing}(String {p1}) {{\n        return Service.{sib}({p1});\n    }}\n}}\n"
                ),
            ),
        ],
        a: vec![FileOp::write(
            &decl_a,
            format!(
                "package com.acme.{pkg_a};\n\npublic class Service {{\n    public static boolean {unique_op}(String {p1}) {{\n        return !{p1}.isEmpty();\n    }}\n\n    public static boolean {sib}(String {p1}) {{\n        return !{p1}.isEmpty();\n    }}\n}}\n"
            ),
        )],
        b: vec![
            FileOp::write(
                "src/main/java/com/acme/api/QualifiedCaller.java",
                format!(
                    "package com.acme.api;\n\nimport com.acme.{pkg_a}.Service;\n\npublic class QualifiedCaller {{\n    public static boolean {existing}(String {p1}) {{\n        return Service.{sib}({p1});\n    }}\n\n    public static boolean callOtherFqn(String {p1}, String {p2}) {{\n        return com.acme.{pkg_b}.Service.{unique_op}({p1}, {p2});\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                "src/main/java/com/acme/api/StaticImportOther.java",
                format!(
                    "package com.acme.api;\n\nimport static com.acme.{pkg_b}.Service.{unique_op};\n\npublic class StaticImportOther {{\n    public static boolean callOtherStatic(String {p1}, String {p2}) {{\n        return {unique_op}({p1}, {p2});\n    }}\n}}\n"
                ),
            ),
        ],
        expected: vec![],
    }
}

fn neg_reexports(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, &pkg_b) = rng.pick_pair(PACKAGES);
    let (op_p, _) = *rng.pick(OP_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let unique_op = format!("{pkg_a}{op_p}");
    let decl_a = format!("src/main/java/com/acme/{pkg_a}/AuthPolicy.java");

    EvalScenario {
        id: "java_29_neg_reexports".into(),
        language: Language::Java,
        category: Category::NegReexports,
        a_change: ChangeKind::Signature,
        description: format!(
            "Hard negative (inherited static re-export): A changes AuthPolicy.{unique_op}; BillingFacade extends BasePolicy (unchanged); B static-imports BillingFacade.{unique_op}"
        ),
        base: vec![
            FileOp::write(
                &decl_a,
                format!(
                    "package com.acme.{pkg_a};\n\npublic class AuthPolicy {{\n    public static boolean {unique_op}(String {p1}, String {p2}) {{\n        return !{p1}.isEmpty() && !{p2}.isEmpty();\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                format!("src/main/java/com/acme/{pkg_b}/BasePolicy.java"),
                format!(
                    "package com.acme.{pkg_b};\n\npublic class BasePolicy {{\n    public static boolean {unique_op}(String {p1}, String {p2}) {{\n        return {p1}.equals({p2});\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                "src/main/java/com/acme/facade/BillingFacade.java",
                format!(
                    "package com.acme.facade;\n\nimport com.acme.{pkg_b}.BasePolicy;\n\npublic class BillingFacade extends BasePolicy {{}}\n"
                ),
            ),
        ],
        a: vec![FileOp::write(
            &decl_a,
            format!(
                "package com.acme.{pkg_a};\n\npublic class AuthPolicy {{\n    public static boolean {unique_op}(String {p1}) {{\n        return !{p1}.isEmpty();\n    }}\n}}\n"
            ),
        )],
        b: vec![FileOp::write(
            "src/main/java/com/acme/api/FacadeCaller.java",
            format!(
                "package com.acme.api;\n\nimport static com.acme.facade.BillingFacade.{unique_op};\n\npublic class FacadeCaller {{\n    public static boolean runFacade(String {p1}, String {p2}) {{\n        return {unique_op}({p1}, {p2});\n    }}\n}}\n"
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

    let decl_file = format!("src/main/java/com/acme/{pkg_a}/Clients.java");

    EvalScenario {
        id: "java_30_neg_same_method_diff_types".into(),
        language: Language::Java,
        category: Category::NegSameMethodDiffTypes,
        a_change: ChangeKind::Signature,
        description: format!(
            "Hard negative (same-named method on different classes): A changes PrimaryClient.{op} only; B calls FallbackClient.{op} same-file and cross-file"
        ),
        base: vec![FileOp::write(
            &decl_file,
            format!(
                "package com.acme.{pkg_a};\n\npublic class Clients {{\n    public static class PrimaryClient {{\n        public boolean {op}(String {p1}, String {p2}) {{\n            return !{p1}.isEmpty() && !{p2}.isEmpty();\n        }}\n    }}\n\n{pad}    public static class FallbackClient {{\n        public boolean {op}(String {p1}, String {p2}) {{\n            return {p1}.equals({p2});\n        }}\n    }}\n}}\n"
            ),
        )],
        a: vec![FileOp::write(
            &decl_file,
            format!(
                "package com.acme.{pkg_a};\n\npublic class Clients {{\n    public static class PrimaryClient {{\n        public boolean {op}(String {p1}) {{\n            return !{p1}.isEmpty();\n        }}\n    }}\n\n{pad}    public static class FallbackClient {{\n        public boolean {op}(String {p1}, String {p2}) {{\n            return {p1}.equals({p2});\n        }}\n    }}\n}}\n"
            ),
        )],
        b: vec![
            FileOp::write(
                &decl_file,
                format!(
                    "package com.acme.{pkg_a};\n\npublic class Clients {{\n    public static class PrimaryClient {{\n        public boolean {op}(String {p1}, String {p2}) {{\n            return !{p1}.isEmpty() && !{p2}.isEmpty();\n        }}\n    }}\n\n{pad}    public static class FallbackClient {{\n        public boolean {op}(String {p1}, String {p2}) {{\n            return {p1}.equals({p2});\n        }}\n    }}\n\n    public static boolean runFallbackLocal(String {p1}, String {p2}) {{\n        return new FallbackClient().{op}({p1}, {p2});\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                "src/main/java/com/acme/api/ApiFallback.java",
                format!(
                    "package com.acme.api;\n\nimport com.acme.{pkg_a}.Clients;\n\npublic class ApiFallback {{\n    public static boolean runFallbackCross(String {p1}, String {p2}) {{\n        return new Clients.FallbackClient().{op}({p1}, {p2});\n    }}\n}}\n"
                ),
            ),
        ],
        expected: vec![],
    }
}

fn neg_generics(rng: &mut SeededRng) -> EvalScenario {
    let (&pkg_a, &pkg_b) = rng.pick_pair(PACKAGES);
    let (_, op) = *rng.pick(OP_NAMES);
    let (ctrl_cls, ctrl) = *rng.pick(CONTROL_CALLER_NAMES);
    let (p1, p2) = *rng.pick(PARAM_PAIRS);

    let decl_a = format!("src/main/java/com/acme/{pkg_a}/Codec.java");
    let box_a = format!("src/main/java/com/acme/{pkg_a}/Box.java");
    let decl_b = format!("src/main/java/com/acme/{pkg_b}/Codec.java");
    let box_b = format!("src/main/java/com/acme/{pkg_b}/Box.java");

    EvalScenario {
        id: "java_31_neg_generics".into(),
        language: Language::Java,
        category: Category::NegGenerics,
        a_change: ChangeKind::Signature,
        description: format!(
            "Hard negative (generics): A changes {pkg_a}.Codec.{op}<T> & Box<T>.unwrap; B calls unchanged {pkg_b}.Codec.<String>{op} & {pkg_b}.Box<String>.unwrap"
        ),
        base: vec![
            FileOp::write(
                &decl_a,
                format!(
                    "package com.acme.{pkg_a};\n\npublic class Codec {{\n    public static <T> T {op}(T item, String tag) {{\n        if (tag.isEmpty()) {{ throw new IllegalArgumentException(); }}\n        return item;\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                &box_a,
                format!(
                    "package com.acme.{pkg_a};\n\npublic class Box<T> {{\n    public T unwrap(T v, String tag) {{\n        return v;\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                &decl_b,
                format!(
                    "package com.acme.{pkg_b};\n\npublic class Codec {{\n    public static <T> T {op}(T item, String tag) {{\n        return item;\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                &box_b,
                format!(
                    "package com.acme.{pkg_b};\n\npublic class Box<T> {{\n    public T unwrap(T v, String tag) {{\n        return v;\n    }}\n}}\n"
                ),
            ),
        ],
        a: vec![
            FileOp::write(
                &decl_a,
                format!(
                    "package com.acme.{pkg_a};\n\npublic class Codec {{\n    public static <T> T {op}(T item) {{\n        return item;\n    }}\n}}\n"
                ),
            ),
            FileOp::write(
                &box_a,
                format!(
                    "package com.acme.{pkg_a};\n\npublic class Box<T> {{\n    public T unwrap(T v) {{\n        return v;\n    }}\n}}\n"
                ),
            ),
        ],
        b: vec![FileOp::write(
            format!("src/main/java/com/acme/api/{ctrl_cls}.java"),
            format!(
                "package com.acme.api;\n\nimport com.acme.{pkg_b}.Box;\nimport com.acme.{pkg_b}.Codec;\n\npublic class {ctrl_cls} {{\n    public static String {ctrl}(String {p1}, String {p2}) {{\n        String v = new Box<String>().unwrap({p1}, {p2});\n        return Codec.<String>{op}(v, {p2});\n    }}\n}}\n"
            ),
        )],
        expected: vec![],
    }
}
