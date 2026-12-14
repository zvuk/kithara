use cargo_metadata::MetadataCommand;
use kithara_devtools_context::common::scope::Scope;
use kithara_devtools_ratchet::{
    SharedIndexes, baseline::Baseline, scan::Scan, violation::Severity,
};

use super::*;
use crate::{checks::accumulator_loops::AccumulatorLoops, config::IdiomsConfig};

const FILLS: &str = "loop body only fills a collection; use `map`/`collect` or `extend`";
const FILTERS: &str = "loop body only filters into a collection; use `filter`/`map`/`collect`";

fn check(source: &str) -> Vec<Violation> {
    let file = syn::parse_file(source).expect("fixture parses");
    let suppress = Suppressions::parse(source);
    let mut out = Vec::new();
    CollectVisitor {
        rel: "fixture.rs",
        suppress: &suppress,
        out: &mut out,
    }
    .visit_file(&file);
    out
}

fn one_deny(source: &str, message: &str) -> Violation {
    let found = check(source);
    assert_eq!(found.len(), 1, "{source}\n{found:?}");
    let violation = found.into_iter().next().expect("one violation");
    assert_eq!(violation.severity, Severity::Deny);
    assert_eq!(violation.check, "pure_collect_loop");
    assert_eq!(violation.message, message);
    assert!(
        violation.key.starts_with("fixture.rs:") && violation.key.ends_with(":pure_collect"),
        "{}",
        violation.key
    );
    let explanation = violation.explanation.as_deref().expect("explanation");
    assert!(
        explanation.contains("::std::vec::Vec::push"),
        "{explanation}"
    );
    violation
}

fn assert_clean(label: &str, source: &str) {
    let found = check(source);
    assert!(found.is_empty(), "{label}: {found:?}");
}

fn push_loop(call: &str) -> String {
    format!(
        "\
fn f(xs: &[u8]) {{
    let mut out = Vec::new();
    for x in xs {{
        {call};
    }}
}}
"
    )
}

fn filter_loop(condition: &str, call: &str) -> String {
    format!(
        "\
fn f(xs: &[u8]) {{
    let mut out = Vec::new();
    for x in xs {{
        if {condition} {{
            {call};
        }}
    }}
}}
"
    )
}

fn string_loop(call: &str) -> String {
    format!(
        "\
fn f(parts: &[&str]) {{
    let mut out = String::new();
    for part in parts {{
        {call};
    }}
}}
"
    )
}

fn char_loop(call: &str) -> String {
    format!(
        "\
fn f(chars: &[char]) {{
    let mut out = String::new();
    for ch in chars {{
        {call};
    }}
}}
"
    )
}

fn assert_call_clean(call: &str) {
    assert_clean(call, &push_loop(call));
}

fn assert_filter_deny(condition: &str) {
    one_deny(
        &filter_loop(condition, "::std::vec::Vec::push(&mut out, *x)"),
        FILTERS,
    );
}

fn assert_filter_clean(condition: &str) {
    assert_clean(
        condition,
        &filter_loop(condition, "::std::vec::Vec::push(&mut out, *x)"),
    );
}

#[test]
fn an_absolute_vec_push_is_deny_and_fails_an_empty_baseline() {
    let source = "\
fn f(xs: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    for x in xs {
        ::std::vec::Vec::push(&mut out, *x);
    }
    out
}
";
    let violation = one_deny(source, FILLS);
    assert!(
        Baseline::default()
            .diff(std::slice::from_ref(&violation))
            .has_failures(),
        "a new deny fails an empty baseline"
    );
}

#[test]
fn absolute_std_and_alloc_collection_paths_are_deny() {
    for call in [
        "::std::vec::Vec::push(&mut out, *x)",
        "::alloc::vec::Vec::push(&mut out, *x)",
        "::std::vec::Vec::push(&mut out, x.clone())",
        "::std::vec::Vec::push(&mut (out), *x)",
        "::std::vec::Vec::push(&mut *out, *x)",
    ] {
        one_deny(&push_loop(call), FILLS);
    }
    one_deny(
        &string_loop("::std::string::String::push_str(&mut out, part)"),
        FILLS,
    );
    one_deny(
        &string_loop("::alloc::string::String::push_str(&mut out, part)"),
        FILLS,
    );
    one_deny(
        &char_loop("::std::string::String::push(&mut out, *ch)"),
        FILLS,
    );
    one_deny(
        &char_loop("::alloc::string::String::push(&mut out, *ch)"),
        FILLS,
    );
    one_deny(
        "\
struct Batch {
    inner: Vec<u8>,
}
fn f(xs: &[u8], batch: &mut Batch) {
    for x in xs {
        ::std::vec::Vec::push(&mut batch.inner, *x);
    }
}
",
        FILLS,
    );
    one_deny(
        "\
fn f(xs: &[u8]) {
    let mut out = Vec::new();
    for x in xs.iter() {
        ::std::vec::Vec::push(&mut out, *x);
    }
}
",
        FILLS,
    );
}

#[test]
fn each_absolute_loop_is_its_own_deny_including_one_nested_under_a_non_collect() {
    one_deny(
        "\
fn f(groups: &[Vec<u8>]) {
    let mut out = Vec::new();
    for group in groups {
        for x in group {
            ::std::vec::Vec::push(&mut out, *x);
        }
    }
}
",
        FILLS,
    );

    let source = "\
fn f(xs: &[u8], ys: &[u8]) {
    let mut out = Vec::new();
    let mut extra = Vec::new();
    for x in xs {
        ::std::vec::Vec::push(&mut out, *x);
    }
    for y in ys {
        ::std::vec::Vec::push(&mut extra, *y);
    }
}
";
    let found = check(source);
    assert_eq!(found.len(), 2, "{found:?}");
    assert!(found.iter().all(|violation| {
        violation.severity == Severity::Deny
            && violation.check == "pure_collect_loop"
            && violation.message == FILLS
    }));
    assert_ne!(found[0].key, found[1].key);
}

#[test]
fn a_pure_filter_around_an_absolute_push_is_deny() {
    for condition in [
        "*x > 0",
        "*x > 0 && *x < 9",
        "*x > 0 || *x == 1",
        "*x > 0 && ready",
        "x.is_empty()",
        "x.is_some()",
        "x.is_none()",
        "x.is_ok()",
        "x.is_err()",
        "x.contains(1)",
        "x.starts_with(1)",
        "x.ends_with(1)",
    ] {
        assert_filter_deny(condition);
    }
    one_deny(
        &filter_loop("*x > 0", "::alloc::vec::Vec::push(&mut out, *x)"),
        FILTERS,
    );
    one_deny(
        r#"
fn f(parts: &[&str]) {
    let mut out = String::new();
    for part in parts {
        if part.starts_with("a") {
            ::std::string::String::push_str(&mut out, part);
        }
    }
}
"#,
        FILTERS,
    );
    one_deny(
        "\
fn f(rows: &[(String, u8)]) {
    let mut out = Vec::new();
    for (name, value) in rows {
        if name.is_empty() {
            ::std::vec::Vec::push(&mut out, *value);
        }
    }
}
",
        FILTERS,
    );
}

#[test]
fn method_calls_short_paths_and_other_spellings_are_not_deny() {
    for call in [
        "out.push(*x)",
        "out.extend(x.clone())",
        "out.push_str(x)",
        "Vec::push(&mut out, *x)",
        "std::vec::Vec::push(&mut out, *x)",
        "String::push_str(&mut out, x)",
        "::std::vec::Vec::extend(&mut out, x.clone())",
        "::alloc::vec::Vec::extend(&mut out, x.clone())",
        "::std::vec::Vec::<u8>::push(&mut out, *x)",
        "::std::vec::Vec::push::<u8>(&mut out, *x)",
        "(::std::vec::Vec::push)(&mut out, *x)",
        "::std::vec::Vec::push(&out, *x)",
        "::std::vec::Vec::push(out, *x)",
        "::std::vec::Vec::push(&mut out)",
        "::std::vec::Vec::push(&mut out, *x, 1)",
        "::app::vec::Vec::push(&mut out, *x)",
        "::std::vec::Batch::push(&mut out, *x)",
        "::std::string::Vec::push(&mut out, *x)",
        "::std::collections::VecDeque::push_back(&mut out, *x)",
        "Batch::push(out, *x)",
        "<Batch as Delivery>::push(out, *x)",
        "<::std::vec::Vec<u8> as std::iter::Extend<u8>>::extend(&mut out, std::iter::once(*x))",
    ] {
        assert_call_clean(call);
    }
    assert_clean(
        "imported short path",
        "\
use std::vec::Vec;
fn f(xs: &[u8]) {
    let mut out = Vec::new();
    for x in xs {
        Vec::push(&mut out, *x);
    }
}
",
    );
    assert_clean(
        "renamed import",
        "\
use std::vec::Vec as List;
fn f(xs: &[u8]) {
    let mut out = List::new();
    for x in xs {
        List::push(&mut out, *x);
    }
}
",
    );
    assert_clean(
        "typed method call",
        "\
fn f(xs: &[u8]) {
    let mut out: Vec<u8> = Vec::new();
    for x in xs {
        out.push(*x);
    }
}
",
    );
    assert_clean(
        "unknown method call",
        "\
fn f(xs: &[u8], out: &mut Mystery) {
    for x in xs {
        out.push(*x);
    }
}
",
    );
    assert_clean(
        "custom storing push",
        "\
struct Wrap(Vec<u8>);
impl Wrap {
    fn push(&mut self, value: u8) {
        self.0.push(value);
    }
}
fn f(xs: &[u8], out: &mut Wrap) {
    for x in xs {
        out.push(*x);
    }
}
",
    );
    assert_clean(
        "entry chain",
        "\
fn f(map: &mut std::collections::BTreeMap<String, Vec<u8>>, items: Vec<(String, u8)>) {
    for (key, value) in items {
        map.entry(key).or_default().push(value);
    }
}
",
    );
}

#[test]
fn trait_and_alias_dispatch_is_not_an_absolute_vec_push() {
    one_deny(
        "\
type Batch = Vec<u8>;
trait Delivery {
    fn push(&mut self, value: u8);
}
impl Delivery for Batch {
    fn push(&mut self, value: u8) {
        emit(value);
    }
}
fn emit(_: u8) {}
fn method_call(out: &mut Batch, xs: &[u8]) {
    for x in xs {
        out.push(*x);
    }
}
fn trait_path(out: &mut Batch, xs: &[u8]) {
    for x in xs {
        Delivery::push(out, *x);
    }
}
fn qualified(out: &mut Batch, xs: &[u8]) {
    for x in xs {
        <Batch as Delivery>::push(out, *x);
    }
}
fn spelled(xs: &[u8], out: &mut Batch) {
    for x in xs {
        ::std::vec::Vec::push(&mut out, *x);
    }
}
",
        FILLS,
    );
}

#[test]
fn generic_dispatch_and_autoderef_method_calls_are_not_deny() {
    assert_clean(
        "generic method",
        "\
fn collect<T>(out: &mut T, xs: &[u8]) {
    for x in xs {
        out.push(*x);
    }
}
",
    );
    assert_clean(
        "generic extend path",
        "\
fn collect<T>(out: &mut T, xs: &[u8]) {
    for x in xs {
        Extend::extend(out, std::iter::once(*x));
    }
}
fn qualified<T>(out: &mut T, xs: &[u8]) {
    for x in xs {
        <T as Extend<u8>>::extend(out, std::iter::once(*x));
    }
}
",
    );
    assert_clean(
        "autoderef",
        "\
use std::ops::{Deref, DerefMut};
struct Batch<T>(Vec<T>);
impl Batch<u8> {
    fn push(&mut self, value: u8) {
        emit(value);
    }
}
fn emit(_: u8) {}
impl<T> Deref for Batch<T> {
    type Target = Vec<T>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
impl<T> DerefMut for Batch<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}
fn collect(out: &mut Batch<u16>, xs: &[u16]) {
    for x in xs {
        out.push(*x);
    }
}
",
    );
}

#[test]
fn the_repository_cancelled_batch_push_stays_outside_deny() {
    const BATCH: &str = include_str!("../../../../kithara-download/src/batch.rs");
    const SLOTS: &str = include_str!("../../../../kithara-download/src/registry/slots.rs");
    assert!(
        BATCH.contains("self.0.push(entry);"),
        "CancelledBatch::push still has its store branch"
    );
    assert!(
        BATCH.contains("deliver_cancelled_with_event(entry.cmd, &entry.peer_cancel);"),
        "CancelledBatch::push still delivers instead of only storing"
    );
    assert!(
        SLOTS.contains(
            "for entry in slot.drain(..) {\n                cancelled.push(entry.entry);"
        ),
        "cancel_all's inner loop is still one CancelledBatch method call"
    );
    syn::parse_file(BATCH).expect("batch.rs parses");
    syn::parse_file(SLOTS).expect("slots.rs parses");
    assert_clean("batch.rs", BATCH);
    assert_clean("slots.rs", SLOTS);
}

#[test]
fn a_payload_must_read_the_loop_value() {
    assert_clean(
        "underscore range",
        "\
fn f(encoded: &mut String, n: usize) {
    for _ in 0..n {
        ::std::string::String::push_str(&mut encoded, \"~2e\");
    }
}
",
    );
    assert_clean(
        "unused binding",
        "\
fn f(encoded: &mut String, n: usize) {
    for step in 0..n {
        ::std::string::String::push_str(&mut encoded, \"~2e\");
    }
}
",
    );
    one_deny(
        "\
fn f(encoded: &mut String, n: usize) {
    for step in 0..n {
        ::std::string::String::push_str(&mut encoded, label(step));
    }
}
",
        FILLS,
    );
}

#[test]
fn loop_bound_receivers_and_destination_reads_stay_clean() {
    assert_clean(
        "loop-bound receiver",
        "\
fn f(pairs: Vec<(Vec<u8>, u8)>) {
    for (out, x) in pairs {
        ::std::vec::Vec::push(&mut out, x);
    }
}
",
    );
    assert_clean(
        "loop-bound field receiver",
        "\
struct Batch {
    inner: Vec<u8>,
}
fn f(pairs: Vec<(Batch, u8)>) {
    for (batch, x) in pairs {
        ::std::vec::Vec::push(&mut batch.inner, x);
    }
}
",
    );
    assert_call_clean("::std::vec::Vec::push(&mut out, out.len() + *x)");
    assert_clean(
        "field destination read",
        "\
struct Wrapper {
    inner: Vec<u8>,
}
fn f(xs: &[u8], out: &mut Wrapper) {
    for x in xs {
        ::std::vec::Vec::push(&mut out.inner, out.inner.len() + usize::from(*x));
    }
}
",
    );
    assert_filter_clean("!out.iter().any(|named| named == x)");
    assert_filter_clean("*x > 0 && out.is_empty()");
}

#[test]
fn impure_filters_stay_clean() {
    for condition in [
        "accept(x)",
        "*x > 0 && ready()",
        "x.len() == 0",
        "x.find(1).is_some()",
        "x.shown() && x.latch()",
        "known.insert(x)",
        "let Some(item) = x",
        "ready",
    ] {
        assert_filter_clean(condition);
    }
    assert_clean(
        "else branch",
        "\
fn f(xs: &[u8]) {
    let mut out = Vec::new();
    for x in xs {
        if *x > 0 {
            ::std::vec::Vec::push(&mut out, *x);
        } else {
            ::std::vec::Vec::push(&mut out, 0);
        }
    }
}
",
    );
    assert_clean(
        "extra statement in the filter",
        "\
fn f(xs: &[u8]) {
    let mut out = Vec::new();
    for x in xs {
        if *x > 0 {
            log(*x);
            ::std::vec::Vec::push(&mut out, *x);
        }
    }
}
",
    );
    assert_clean(
        "if let remove",
        "\
fn f(keys: &[u8], map: &mut std::collections::HashMap<u8, u8>) {
    let mut woken = Vec::new();
    for key in keys {
        if let Some(entry) = map.remove(key) {
            ::std::vec::Vec::push(&mut woken, entry);
        }
    }
}
",
    );
}

#[test]
fn original_shape_and_effect_guards_stay_clean() {
    assert_clean(
        "extra statement",
        "\
fn f(xs: &[u8]) {
    let mut out = Vec::new();
    for x in xs {
        ::std::vec::Vec::push(&mut out, *x);
        log(*x);
    }
}
",
    );
    assert_clean(
        "extra braces",
        "\
fn f(xs: &[u8]) {
    let mut out = Vec::new();
    for x in xs {
        {
            ::std::vec::Vec::push(&mut out, *x);
        }
    }
}
",
    );
    assert_clean(
        "in-place scale",
        "\
fn f(samples: &mut [f32], gain: f32) {
    for sample in samples.iter_mut() {
        *sample *= gain;
    }
}
",
    );
    assert_clean(
        "arithmetic add assign",
        "\
fn f(xs: &[u32]) -> u32 {
    let mut sum = 0;
    for x in xs {
        sum += *x;
    }
    sum
}
",
    );
    assert_clean(
        "flag write",
        "\
fn f(xs: &[u8]) -> bool {
    let mut found = false;
    for x in xs {
        if *x == 0 {
            found = true;
        }
    }
    found
}
",
    );
    assert_clean(
        "awaiting iterator",
        "\
async fn f(xs: &[u8]) {
    let mut out = Vec::new();
    for x in load(xs).await {
        ::std::vec::Vec::push(&mut out, *x);
    }
}
",
    );
    assert_clean(
        "macro iterator",
        "\
fn f() {
    let mut out = Vec::new();
    for x in items!() {
        ::std::vec::Vec::push(&mut out, x);
    }
}
",
    );
    for call in [
        "::std::vec::Vec::push(&mut out, load(*x).await)",
        "::std::vec::Vec::push(&mut out, parse(*x)?)",
        "::std::vec::Vec::push(&mut out, id!(*x))",
    ] {
        assert_call_clean(call);
    }
    assert_clean(
        "assignment in the payload",
        "\
fn f(xs: &[u8]) {
    let mut out = Vec::new();
    let mut flag = false;
    for x in xs {
        ::std::vec::Vec::push(&mut out, { flag = true; *x });
    }
}
",
    );
}

#[test]
fn a_suppression_hides_only_the_marked_loop() {
    assert_clean(
        "marked loop",
        "\
fn f(xs: &[u8]) {
    let mut out = Vec::new();
    // xtask-lint-ignore: pure_collect_loop
    for x in xs {
        ::std::vec::Vec::push(&mut out, *x);
    }
}
",
    );
    one_deny(
        "\
fn f(xs: &[u8]) {
    let mut out = Vec::new();
    // xtask-lint-ignore: accumulator_loops
    for x in xs {
        ::std::vec::Vec::push(&mut out, *x);
    }
}
",
        FILLS,
    );
    let found = check(
        "\
fn f(xs: &[u8], ys: &[u8]) {
    let mut out = Vec::new();
    // xtask-lint-ignore: pure_collect_loop
    for x in xs {
        ::std::vec::Vec::push(&mut out, *x);
    }
    for y in ys {
        ::std::vec::Vec::push(&mut out, *y);
    }
}
",
    );
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].severity, Severity::Deny);
    assert_eq!(found[0].message, FILLS);
}

#[test]
fn unknown_method_calls_stay_accumulator_warnings() {
    let metadata = MetadataCommand::new().exec().expect("workspace metadata");
    let method_push = "\
fn f(xs: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    for x in xs {
        out.push(*x);
    }
    out
}
";
    let method_extend = "\
fn f(xs: &[Vec<u8>], mut out: Vec<u8>) {
    for x in xs {
        out.extend(x.clone());
    }
}
";
    for (label, source, needle) in [
        ("push", method_push, "push"),
        ("extend", method_extend, "extend"),
    ] {
        let denied = run_fixture(&metadata, &PureCollectLoop, source);
        assert!(denied.is_empty(), "{label} deny: {denied:?}");
        let warned = run_fixture(&metadata, &AccumulatorLoops, source);
        assert_eq!(warned.len(), 1, "{label}: {warned:?}");
        assert_eq!(warned[0].severity, Severity::Warn);
        assert_eq!(warned[0].check, "accumulator_loops");
        assert!(
            warned[0].message.contains(needle),
            "{label}: {}",
            warned[0].message
        );
    }

    let absolute = push_loop("::std::vec::Vec::push(&mut out, *x)");
    let denied = run_fixture(&metadata, &PureCollectLoop, &absolute);
    assert_eq!(denied.len(), 1, "{denied:?}");
    assert_eq!(denied[0].severity, Severity::Deny);
    assert_eq!(denied[0].check, "pure_collect_loop");
    assert_eq!(denied[0].message, FILLS);
    let warned = run_fixture(&metadata, &AccumulatorLoops, &absolute);
    assert!(
        warned.is_empty(),
        "absolute UFCS is not an accumulator method warning: {warned:?}"
    );
}

fn run_fixture(
    metadata: &cargo_metadata::Metadata,
    check: &impl Check<IdiomsConfig>,
    source: &str,
) -> Vec<Violation> {
    let dir = tempfile::tempdir().expect("fixture directory");
    let path = dir.path().join("fixture.rs");
    std::fs::write(&path, source).expect("write fixture");
    let config = IdiomsConfig::default();
    let scan = Scan::new(metadata.workspace_root.as_std_path());
    let view = scan.for_file(&path);
    let scope = Scope::new(Vec::new(), vec![path]);
    let indexes = SharedIndexes::default();
    let workspace_root = metadata.workspace_root.as_std_path();
    let ctx = Context {
        config: &config,
        metadata,
        workspace_root,
        scope: &scope,
        scan: &view,
        indexes: &indexes,
        redundant_accessors: None,
    };
    check.run(&ctx).expect("check runs")
}
