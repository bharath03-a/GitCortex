//! GCX-154: a call through self is confirmed only where the source settles its
//! target; everything else stays a name-only match.

use std::collections::BTreeSet;

use super::method_identity_tests::{extracted_calls, index, lines};

/// Names of the confirmed callees of `caller` in a one-file Rust fixture.
fn rust(caller: &str, source: &str) -> Vec<String> {
    names(&extracted_calls(&index("lib.rs", source), caller))
}

fn names(calls: &BTreeSet<(String, u32, u32)>) -> Vec<String> {
    calls.iter().map(|(name, _, _)| name.clone()).collect()
}

const NOTHING: [&str; 0] = [];

#[test]
fn rust_self_calls_bind_to_the_own_inherent_method() {
    let source = lines(&[
        "pub struct A;",
        "pub struct B;",
        "impl A {",
        "    pub fn run<M: Copy>(&mut self, m: M) { if self.leaf(m) { self.step::<M>(); } }",
        "    pub fn closure(&self) { let f = || self.leaf(1); f(); }",
        "    pub fn by_value(self) { self.leaf(1); }",
        "}",
        "impl A {",
        "    fn leaf<M>(&self, _m: M) -> bool { true }",
        "    fn step<M>(&mut self) {}",
        "}",
        "impl B { fn leaf(&self) {} fn step(&mut self) {} }",
        "pub fn leaf() {}",
    ]);
    assert_eq!(
        rust("crate::A::run", &source),
        ["crate::A::leaf", "crate::A::step"]
    );
    assert_eq!(rust("crate::A::closure", &source), ["crate::A::leaf"]);
    assert_eq!(rust("crate::A::by_value", &source), ["crate::A::leaf"]);
}

#[test]
fn rust_same_named_types_in_nested_modules_stay_apart() {
    let source = lines(&[
        "pub struct T;",
        "impl T { fn m(&self) {} pub fn outer(&self) { self.m(); self.only_inner(); } }",
        "mod inner {",
        "    pub struct T;",
        "    impl T { fn m(&self) {} fn only_inner(&self) {} pub fn call(&self) { self.m(); } }",
        "    impl super::T { pub fn scoped(&self) { self.only_inner(); } }",
        "}",
    ]);
    assert_eq!(rust("crate::T::outer", &source), ["crate::T::m"]);
    assert_eq!(
        rust("crate::inner::T::call", &source),
        ["crate::inner::T::m"]
    );
    assert_eq!(rust("crate::inner::T::scoped", &source), NOTHING);
}

#[test]
fn rust_other_receivers_are_not_self_calls() {
    let source = lines(&[
        "pub struct A { b: B }",
        "pub struct B;",
        "impl B { fn m(&self) {} }",
        "impl A {",
        "    fn m(&self) {}",
        "    pub fn field(&self) { self.b.m(); }",
        "    pub fn param(&self, b: &B) { b.m(); }",
        "    pub fn smart(self: std::rc::Rc<Self>) { self.m(); }",
        "    pub fn nested(&self) {",
        "        struct C;",
        "        impl C { fn call(&self) { self.m(); } }",
        "    }",
        "}",
    ]);
    for caller in ["field", "param", "smart", "nested"] {
        let caller = format!("crate::A::{caller}");
        assert_eq!(rust(&caller, &source), NOTHING, "{caller}");
    }
}

#[test]
fn rust_trait_dispatch_stays_possible() {
    let source = lines(&[
        "pub trait Shape {",
        "    fn area(&self) -> u32;",
        "    fn name(&self) {}",
        "    fn describe(&self) { self.area(); self.name(); }",
        "}",
        "pub struct A;",
        "pub struct B;",
        "impl Shape for A { fn area(&self) -> u32 { self.name(); 1 } }",
        "impl Shape for B { fn area(&self) -> u32 { 2 } fn name(&self) {} }",
        "impl A { pub fn call(&self) { self.area(); } }",
        "impl<T: Copy> Shape for T { fn area(&self) -> u32 { self.name(); 3 } }",
    ]);
    for caller in ["crate::Shape::describe", "crate::A::area", "crate::A::call"] {
        assert_eq!(rust(caller, &source), NOTHING, "{caller}");
    }
}

#[test]
fn rust_inherent_method_wins_over_a_trait_method_of_the_same_self_mode() {
    let source = lines(&[
        "pub trait Tr { fn m(&self); fn k(&mut self); }",
        "pub struct A;",
        "impl A { fn m(&self) {} fn k(&self) {} }",
        "impl Tr for A {",
        "    fn m(&self) { self.m(); }",
        // `Tr::k` takes `&mut self`, so it is probed before the inherent `k`.
        "    fn k(&mut self) { self.k(); }",
        "}",
    ]);
    let diff = index("lib.rs", &source);
    let forwarded: Vec<_> = diff
        .added_edges
        .iter()
        .filter(|edge| edge.kind == gitcortex_core::schema::EdgeKind::Calls)
        .map(|edge| {
            let line = |id| {
                let node = diff.added_nodes.iter().find(|node| &node.id == id);
                node.map(|node| node.span.start_line)
            };
            (line(&edge.src), line(&edge.dst))
        })
        .collect();
    assert_eq!(forwarded, [(Some(5), Some(3))]);
}

#[test]
fn rust_std_trait_names_need_the_same_self_mode() {
    let source = lines(&[
        "pub struct A;",
        "impl A {",
        "    fn count(&self) -> usize { 1 }",
        "    fn borrow(&self) {}",
        "    fn owned(self) {}",
        "    pub fn same(&self) { self.count(); self.owned(); }",
        "    pub fn other(&mut self) { self.count(); self.borrow(); }",
        "    fn local(&self) {}",
        "    pub fn body_trait(&mut self) {",
        "        trait L { fn local(&mut self); }",
        "        impl L for A { fn local(&mut self) {} }",
        "        self.local();",
        "    }",
        "}",
    ]);
    assert_eq!(rust("crate::A::body_trait", &source), NOTHING);
    assert_eq!(rust("crate::A::same", &source), ["crate::A::count"]);
    assert_eq!(rust("crate::A::other", &source), NOTHING);
}

#[test]
fn rust_conditional_impls_confirm_only_where_they_apply() {
    let source = lines(&[
        "pub struct F<T>(T);",
        "impl<T: Copy> F<T> { fn copy(&self) {} pub fn inside(&self) { self.copy(); self.any(); } }",
        "impl<T: Copy> F<T> { pub fn same_header(&self) { self.copy(); } }",
        "impl<T> F<T> { fn any(&self) {} pub fn outside(&self) { self.copy(); } }",
        "impl F<u8> { fn byte(&self) {} pub fn bytes(&self) { self.byte(); self.any(); } }",
        "impl F<u16> { pub fn words(&self) { self.byte(); } }",
        "impl<T: ?Sized> F<T> { pub fn relaxed(&self) { self.any(); } }",
        "pub struct D<K, S = u8>(K, S);",
        "impl<K> D<K> { fn default_only(&self) {} }",
        "impl<K, S> D<K, S> { pub fn all(&self) { self.default_only(); } }",
        "impl F<str> { pub fn text(&self) { self.any(); } }",
        "impl F<[u8]> { pub fn slice(&self) { self.any(); } }",
        "impl F<dyn Send> { pub fn object(&self) { self.any(); } }",
        "impl F<[u8; 2]> { pub fn array(&self) { self.any(); } }",
    ]);
    assert_eq!(rust("crate::D::all", &source), NOTHING);
    let any = "crate::F::any";
    assert_eq!(rust("crate::F::array", &source), [any]);
    assert_eq!(rust("crate::F::inside", &source), [any, "crate::F::copy"]);
    assert_eq!(rust("crate::F::same_header", &source), ["crate::F::copy"]);
    assert_eq!(rust("crate::F::bytes", &source), [any, "crate::F::byte"]);
    for caller in ["outside", "words", "relaxed", "text", "slice", "object"] {
        let caller = format!("crate::F::{caller}");
        assert_eq!(rust(&caller, &source), NOTHING, "{caller}");
    }
}

#[test]
fn rust_cfg_variants_stay_possible() {
    let source = lines(&[
        "pub struct A;",
        "impl A {",
        "    #[cfg(unix)]",
        "    fn one(&self) {}",
        "    /// Documented.",
        "    #[inline]",
        "    fn plain(&self) {}",
        "    pub fn call(&self) { self.one(); self.two(); self.plain(); }",
        "}",
        "#[cfg(unix)]",
        "impl A { fn two(&self) {} pub fn unix(&self) { self.two(); } }",
    ]);
    assert_eq!(rust("crate::A::call", &source), ["crate::A::plain"]);
    assert_eq!(rust("crate::A::unix", &source), ["crate::A::two"]);
}

#[test]
fn go_shadowed_receiver_stays_possible() {
    let diff = index(
        "a.go",
        &lines(&[
            "package p",
            "type A struct{ kids []B }",
            "type B struct{}",
            "func (a *A) Save() {}",
            "func (a *A) Run() { a.Save() }",
            "func (a *A) Loop() { for _, a := range a.kids { a.Save() } }",
            "func (a *A) Lit() { f := func(a B) { a.Save() }; f(B{}) }",
            "func (a *A) Both() {",
            "    f := func(a B) { a.Save() }",
            "    a.Save()",
            "    g := func() { a.Save() }",
            "    f(B{}); g()",
            "}",
            "func (a *A) Same() { f := func(a *A) { a.Save() }; f(&A{}) }",
            "func (a *A) Local() { type A struct{ B }; f := func(a *A) { a.Save() }; f(&A{}) }",
        ]),
    );
    assert_eq!(names(&extracted_calls(&diff, "A.Run")), ["A.Save"]);
    assert_eq!(names(&extracted_calls(&diff, "A.Loop")), NOTHING);
    assert_eq!(names(&extracted_calls(&diff, "A.Lit")), NOTHING);
    let lines: Vec<_> = extracted_calls(&diff, "A.Both")
        .into_iter()
        .map(|(_, _, line)| line)
        .collect();
    assert_eq!(lines, [10, 11]);
    assert_eq!(names(&extracted_calls(&diff, "A.Same")), ["A.Save"]);
    assert_eq!(names(&extracted_calls(&diff, "A.Local")), NOTHING);
}

#[test]
fn java_overriding_and_inherited_overloads() {
    let diff = index(
        "Base.java",
        &lines(&[
            "class Base {",
            "    void run() { this.step(); }",
            "    void step() {}",
            "    void put(int a, int b) {}",
            "    void add(int a, int b) {}",
            "    void all(int... all) {}",
            "    void sum() { all(1, 2); }",
            "    String toString(int indent) { return toString(); }",
            "    boolean equals(Object... all) { return this.equals(all[0]); }",
            "}",
            "class Sub extends Base {",
            "    void step() {}",
            "    void put(int a) {}",
            "    void add(int... all) {}",
            "    void call() { this.step(); put(1, 2); add(1, 2); run(); }",
            "}",
        ]),
    );
    assert_eq!(names(&extracted_calls(&diff, "Base.run")), ["Base.step"]);
    assert_eq!(names(&extracted_calls(&diff, "Base.sum")), ["Base.all"]);
    // `Object` has the overloads that fit.
    assert_eq!(names(&extracted_calls(&diff, "Base.toString")), NOTHING);
    assert_eq!(names(&extracted_calls(&diff, "Base.equals")), NOTHING);
    assert_eq!(names(&extracted_calls(&diff, "Sub.call")), ["Sub.step"]);
}

#[test]
fn python_self_must_be_the_untouched_first_parameter() {
    let diff = index(
        "a.py",
        &lines(&[
            "class A:",
            "    def m(self): pass",
            "    def ok(  # noqa",
            "        self,",
            "    ):",
            "        self.m()",
            "    @classmethod",
            "    def cls_ok(cls):",
            "        cls.m()",
            "    def rebound(self, other):",
            "        self = other",
            "        self.m()",
            "    def looped(self, others):",
            "        for self in others:",
            "            self.m()",
            "    @staticmethod",
            "    def static(self):",
            "        self.m()",
            "    def local(self, kind):",
            "        cls = kind",
            "        cls.m()",
            "    def added(self, other):",
            "        self += other",
            "        self.m()",
            "    def caught(self):",
            "        try: pass",
            "        except E as self: self.m()",
            "    def splat(*self):",
            "        self.m()",
            "    def lam(self):",
            "        return lambda self: self.m()",
            "class Sub(A):",
            "    def m(self): pass",
            "    def run(self):",
            "        self.m()",
            "        self.ok()",
        ]),
    );
    assert_eq!(names(&extracted_calls(&diff, "A.ok")), ["A.m"]);
    assert_eq!(names(&extracted_calls(&diff, "A.cls_ok")), ["A.m"]);
    assert_eq!(names(&extracted_calls(&diff, "Sub.run")), ["Sub.m"]);
    for caller in [
        "rebound", "looped", "static", "local", "added", "caught", "splat", "lam",
    ] {
        let caller = format!("A.{caller}");
        assert_eq!(names(&extracted_calls(&diff, &caller)), NOTHING, "{caller}");
    }
}

#[test]
fn typescript_static_and_instance_methods_are_separate() {
    let diff = index(
        "a.ts",
        &lines(&[
            "class A extends Base {",
            "  create() {}",
            "  static build() {}",
            "  static make() { this.create(); this.build(); }",
            "  run() { this.create(); this.build(); }",
            "}",
        ]),
    );
    assert_eq!(names(&extracted_calls(&diff, "A.make")), ["A.build"]);
    assert_eq!(names(&extracted_calls(&diff, "A.run")), ["A.create"]);
}
