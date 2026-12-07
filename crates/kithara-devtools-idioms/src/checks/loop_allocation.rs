use anyhow::Result;
use kithara_devtools_ratchet::{
    suppress::Suppressions,
    violation::Violation,
    walker::{compile_globs, matches_any, relative_to},
};
use syn::{
    Expr, ExprBreak, ExprCall, ExprForLoop, ExprLoop, ExprMacro, ExprMethodCall, ExprPath,
    ExprReturn, ExprWhile, Macro, Path,
    spanned::Spanned,
    visit::{self, Visit},
};

use super::{Check, Context};

pub(crate) mod consts {
    pub(crate) const ID: &str = "loop_allocation";

    pub(super) const EXPLANATION: &str = "\
Detected a heap-allocating expression inside a loop body that runs once \
per iteration.

Why it matters. `format!()`, `String::with_capacity()`, `Vec::with_capacity()`, `Box::new(...)`, \
`.to_string()`, `.to_owned()` — each one allocates from the global allocator. \
Inside a loop that runs N times, this is N allocations, N drops, N free-list \
churn rounds. For audio/render hot paths (process callback, decoder loop, \
HLS scheduler tick) even small per-iteration allocations destroy cache \
locality and add jitter to latency-critical code.

The fix is usually one of:
- Hoist the allocation out of the loop.
- Reuse structural storage (`Vec::clear()` + `extend(...)` or `write!(&mut buf, ...)`).
- For bytes or decoded samples, acquire once from the injected `PoolRegion<S>`
  with `get::<u8>()` or `get::<f32>()`, then use checked `ensure_len` or
  `try_extend_from_slice` outside the loop.
- Pre-size once with `Vec::with_capacity(N)` outside the loop so growth is amortised.

❌  for sample in chunk.frames() { let label = format!(\"frame-{}\", sample.id); log_debug(&label); }
✅  let mut label = String::new(); for sample in chunk.frames() { label.clear(); write!(&mut label, \"frame-{}\", sample.id).unwrap(); log_debug(&label); }

Suppress with `// xtask-lint-ignore: loop_allocation` when the allocation \
is unavoidable (each iteration produces a distinct owned output that \
escapes the loop) or when the loop is cold and the allocation isn't a \
performance concern (initialization, error formatting).";
}

pub(crate) struct LoopAllocation;

impl Check<crate::config::IdiomsConfig> for LoopAllocation {
    fn id(&self) -> &'static str {
        consts::ID
    }

    fn run(&self, ctx: &Context<'_>) -> Result<Vec<Violation>> {
        let cfg = &ctx.config.thresholds.loop_allocation;
        let exempt = compile_globs(&cfg.exempt_files);
        let mut violations = Vec::new();
        for path in ctx.scan.rs_files(ctx.scope)?.iter() {
            let rel_path = relative_to(ctx.workspace_root, path).to_path_buf();
            let rel = rel_path.to_string_lossy().replace('\\', "/");
            if matches_any(&exempt, std::path::Path::new(&rel)) {
                continue;
            }
            let Some(source) = ctx.scan.source(path) else {
                continue;
            };
            let Ok(file) = syn::parse_file(&source) else {
                continue;
            };
            let suppress = Suppressions::parse(&source);
            let mut v = LoopVisitor {
                rel: &rel,
                suppress: &suppress,
                inside_loop: 0,
                cold_depth: 0,
                out: &mut violations,
            };
            v.visit_file(&file);
        }
        violations.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(violations)
    }
}

struct LoopVisitor<'a> {
    suppress: &'a Suppressions,
    out: &'a mut Vec<Violation>,
    rel: &'a str,
    /// Depth of enclosing error / early-exit contexts: `return`/`break`
    /// values and `map_err` closures. Allocations there run at most once
    /// (or only on the error path), not per loop iteration — flag only
    /// when this is 0.
    cold_depth: usize,
    /// Depth of enclosing for/while/loop scopes. Allocation expressions
    /// only flag when this is > 0.
    inside_loop: usize,
}

impl LoopVisitor<'_> {
    fn report(&mut self, span_line: usize, span_col: usize, msg: &'static str) {
        if self.suppress.is_suppressed(span_line, consts::ID) {
            return;
        }
        let key = format!("{}:{}:{}", self.rel, span_line, span_col);
        self.out.push(
            Violation::warn(consts::ID, key, msg).with_explanation(consts::EXPLANATION.into()),
        );
    }
}

impl<'ast> Visit<'ast> for LoopVisitor<'_> {
    fn visit_expr_break(&mut self, e: &'ast ExprBreak) {
        self.cold_depth += 1;
        if let Some(inner) = &e.expr {
            self.visit_expr(inner);
        }
        self.cold_depth -= 1;
    }

    fn visit_expr_call(&mut self, c: &'ast ExprCall) {
        if self.inside_loop > 0
            && self.cold_depth == 0
            && let Some(msg) = call_path_message(c)
        {
            let s = c.span().start();
            self.report(s.line, s.column, msg);
        }
        visit::visit_expr_call(self, c);
    }

    fn visit_expr_for_loop(&mut self, e: &'ast ExprForLoop) {
        self.visit_expr(&e.expr);
        self.inside_loop += 1;
        self.visit_block(&e.body);
        self.inside_loop -= 1;
    }

    fn visit_expr_loop(&mut self, e: &'ast ExprLoop) {
        self.inside_loop += 1;
        self.visit_block(&e.body);
        self.inside_loop -= 1;
    }

    fn visit_expr_macro(&mut self, m: &'ast ExprMacro) {
        if self.inside_loop > 0
            && self.cold_depth == 0
            && let Some(msg) = format_macro_message(&m.mac)
        {
            let s = m.span().start();
            self.report(s.line, s.column, msg);
        }
        visit::visit_expr_macro(self, m);
    }

    fn visit_expr_method_call(&mut self, mc: &'ast ExprMethodCall) {
        if self.inside_loop > 0
            && self.cold_depth == 0
            && let Some(msg) = method_message(mc)
        {
            let s = mc.span().start();
            self.report(s.line, s.column, msg);
        }
        self.visit_expr(&mc.receiver);
        let cold_args = mc.method == "map_err";
        if cold_args {
            self.cold_depth += 1;
        }
        for arg in &mc.args {
            self.visit_expr(arg);
        }
        if cold_args {
            self.cold_depth -= 1;
        }
    }

    fn visit_expr_return(&mut self, e: &'ast ExprReturn) {
        self.cold_depth += 1;
        if let Some(inner) = &e.expr {
            self.visit_expr(inner);
        }
        self.cold_depth -= 1;
    }

    fn visit_expr_while(&mut self, e: &'ast ExprWhile) {
        self.visit_expr(&e.cond);
        self.inside_loop += 1;
        self.visit_block(&e.body);
        self.inside_loop -= 1;
    }
}

fn format_macro_message(m: &Macro) -> Option<&'static str> {
    if path_ends_with(&m.path, "vec") {
        return Some("L7: `vec![...]` in loop - hoist or reuse a pooled buffer");
    }
    if path_ends_with(&m.path, "format") {
        return Some(
            "L1: `format!(...)` in loop — hoist the buffer or use `write!` into a reused `String`",
        );
    }
    None
}

fn call_path_message(c: &ExprCall) -> Option<&'static str> {
    let Expr::Path(ExprPath { path, .. }) = &*c.func else {
        return None;
    };
    let segs: Vec<&syn::Ident> = path.segments.iter().map(|s| &s.ident).collect();
    if segs.len() < 2 {
        return None;
    }
    let last = segs[segs.len() - 1];
    let parent = segs[segs.len() - 2];

    let constructors: &[(&str, &str, &str)] = &[
        (
            "Vec",
            "with_capacity",
            "L3: `Vec::with_capacity(...)` in loop - hoist the allocation",
        ),
        (
            "String",
            "with_capacity",
            "L3: `String::with_capacity(...)` in loop - hoist the allocation",
        ),
        (
            "String",
            "from",
            "L4: `String::from(...)` in loop — allocates per call",
        ),
        (
            "Vec",
            "from",
            "L4: `Vec::from(...)` in loop — allocates per call",
        ),
        (
            "HashMap",
            "with_capacity",
            "L3: `HashMap::with_capacity(...)` in loop — hoist",
        ),
        (
            "HashSet",
            "with_capacity",
            "L3: `HashSet::with_capacity(...)` in loop - hoist",
        ),
        (
            "Box",
            "new",
            "L5: `Box::new(...)` in loop — every call allocates a new heap slot",
        ),
    ];
    for (p, l, msg) in constructors {
        if parent == p && last == l {
            return Some(msg);
        }
    }
    None
}

fn method_message(mc: &ExprMethodCall) -> Option<&'static str> {
    let name = mc.method.to_string();
    match name.as_str() {
        "collect" => Some("L7: `.collect()` in loop - collect outside the loop or reuse storage"),
        "repeat" => Some("L7: `.repeat()` in loop - fill a reused buffer instead"),
        "to_string" => Some("L6: `.to_string()` in loop — allocates a `String` per iteration"),
        "to_owned" => Some("L6: `.to_owned()` in loop — allocates per iteration"),
        "to_vec" => Some("L6: `.to_vec()` in loop — allocates a `Vec` per iteration"),
        _ => None,
    }
}

fn path_ends_with(path: &Path, name: &str) -> bool {
    path.segments
        .last()
        .is_some_and(|seg| seg.ident == name && seg.arguments.is_none())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn count_in(src: &str) -> usize {
        let file: syn::File = syn::parse_str(src).expect("valid Rust source");
        let suppress = Suppressions::parse(src);
        let mut out = Vec::new();
        let mut v = LoopVisitor {
            rel: "fixture.rs",
            suppress: &suppress,
            inside_loop: 0,
            cold_depth: 0,
            out: &mut out,
        };
        v.visit_file(&file);
        out.len()
    }

    #[test]
    fn format_in_for_loop_flagged() {
        let n = count_in(r#"fn f() { for i in 0..10 { let s = format!("x-{}", i); drop(s); } }"#);
        assert_eq!(n, 1);
    }

    #[test]
    fn format_outside_loop_not_flagged() {
        let n = count_in(r#"fn f() { let s = format!("x"); drop(s); }"#);
        assert_eq!(n, 0);
    }

    #[test]
    fn format_args_in_loop_is_not_an_allocation() {
        let n = count_in(r#"fn f() { for i in 0..10 { let args = format_args!("x-{i}"); } }"#);
        assert_eq!(n, 0);
    }

    #[test]
    fn vec_new_in_loop_is_not_an_allocation() {
        let n = count_in("fn f() { for _ in 0..10 { let v: Vec<u8> = Vec::new(); drop(v); } }");
        assert_eq!(n, 0);
    }

    #[test]
    fn vec_with_capacity_literal_flagged() {
        let n = count_in(
            "fn f() { for _ in 0..10 { let v: Vec<u8> = Vec::with_capacity(64); drop(v); } }",
        );
        assert_eq!(n, 1);
    }

    #[test]
    fn vec_with_capacity_runtime_flagged() {
        let n = count_in(
            "fn f(n: usize) { for _ in 0..10 { let v: Vec<u8> = Vec::with_capacity(n); drop(v); } }",
        );
        assert_eq!(n, 1);
    }

    #[test]
    fn box_new_in_while_flagged() {
        let n = count_in("fn f() { let mut i = 0; while i < 10 { let _ = Box::new(i); i += 1; } }");
        assert_eq!(n, 1);
    }

    #[test]
    fn to_string_in_loop_flagged() {
        let n = count_in(
            r#"fn f(x: &str) { for _ in 0..10 { let s: String = x.to_string(); drop(s); } }"#,
        );
        assert_eq!(n, 1);
    }

    #[test]
    fn collect_in_loop_flagged() {
        let n =
            count_in("fn f() { for _ in 0..10 { let v: Vec<u8> = bytes().collect(); drop(v); } }");
        assert_eq!(n, 1);
    }

    #[test]
    fn repeat_in_loop_flagged() {
        let n =
            count_in("fn f(n: usize) { for _ in 0..10 { let v = [0_u8].repeat(n); drop(v); } }");
        assert_eq!(n, 1);
    }

    #[test]
    fn vec_macro_in_loop_flagged() {
        let n = count_in("fn f(n: usize) { for _ in 0..10 { let v = vec![0_u8; n]; drop(v); } }");
        assert_eq!(n, 1);
    }

    #[test]
    fn iterator_closure_not_flagged_yet() {
        let n = count_in(
            r#"fn f() { let _: Vec<String> = (0..10).map(|i| format!("x-{}", i)).collect(); }"#,
        );
        assert_eq!(n, 0);
    }

    #[test]
    fn suppression_works() {
        let src = r#"fn f() {
    for i in 0..10 {
        // xtask-lint-ignore: loop_allocation
        let s = format!("x-{}", i);
        drop(s);
    }
}"#;
        let n = count_in(src);
        assert_eq!(n, 0);
    }

    #[test]
    fn nested_loops_count_once() {
        let n = count_in(
            r#"fn f() { for _ in 0..10 { for _ in 0..10 { let s = format!("x"); drop(s); } } }"#,
        );
        assert_eq!(n, 1);
    }

    #[test]
    fn format_in_map_err_closure_not_flagged() {
        let n = count_in(
            r#"fn f() -> Result<(), String> { for i in 0..10 { step(i).map_err(|e| format!("step {i}: {e}"))?; } Ok(()) }"#,
        );
        assert_eq!(n, 0);
    }

    #[test]
    fn to_string_in_map_err_closure_not_flagged() {
        let n = count_in(
            r#"fn f() -> Result<(), String> { for i in 0..10 { step(i).map_err(|e| e.to_string())?; } Ok(()) }"#,
        );
        assert_eq!(n, 0);
    }

    #[test]
    fn format_in_return_err_not_flagged() {
        let n = count_in(
            r#"fn f() -> Result<(), String> { for i in 0..10 { if bad(i) { return Err(format!("bad {i}")); } } Ok(()) }"#,
        );
        assert_eq!(n, 0);
    }

    #[test]
    fn format_in_break_value_not_flagged() {
        let n = count_in(r#"fn f() -> String { loop { if done() { break format!("done"); } } }"#);
        assert_eq!(n, 0);
    }

    #[test]
    fn hot_path_format_still_flagged_alongside_cold_map_err() {
        let n = count_in(
            r#"fn f() -> Result<(), String> { for i in 0..10 { let hot = format!("frame {i}"); log(&hot); step(i).map_err(|e| format!("cold {e}"))?; } Ok(()) }"#,
        );
        assert_eq!(n, 1);
    }

    #[test]
    fn disk_suppression_after_capture_does_not_suppress_captured_syntax() {
        use cargo_metadata::MetadataCommand;
        use kithara_devtools_context::common::scope::Scope;
        use kithara_devtools_ratchet::scan::Scan;

        use crate::config::IdiomsConfig;

        let dir = tempfile::tempdir().expect("tempdir");
        let src_dir = dir.path().join("crates/demo/src");
        std::fs::create_dir_all(&src_dir).expect("mkdir");
        let path = src_dir.join("lib.rs");
        let captured = "\
fn f() {
    for i in 0..10 {
        // placeholder comment
        let s = format!(\"x-{i}\");
        drop(s);
    }
}
";
        let disk_suppressed = "\
fn f() {
    for i in 0..10 {
        // xtask-lint-ignore: loop_allocation
        let s = format!(\"x-{i}\");
        drop(s);
    }
}
";
        std::fs::write(&path, captured).expect("write initial");

        let scan = Scan::new(dir.path());
        assert_eq!(scan.source(&path).expect("capture").as_str(), captured);
        std::fs::write(&path, disk_suppressed).expect("overwrite disk");

        let metadata = MetadataCommand::new()
            .no_deps()
            .exec()
            .expect("workspace metadata");
        let config = IdiomsConfig::default();
        let scope = Scope::default();
        let ctx = Context {
            indexes: &kithara_devtools_ratchet::SharedIndexes::default(),
            config: &config,
            metadata: &metadata,
            workspace_root: dir.path(),
            scan: &scan,
            scope: &scope,
            redundant_accessors: Some(|_, _, _| Ok(std::collections::BTreeSet::new())),
        };

        let violations = LoopAllocation.run(&ctx).expect("run check");
        assert_eq!(
            violations.len(),
            1,
            "later on-disk suppression must not hide captured syntax violation"
        );
        assert_eq!(violations[0].key, "crates/demo/src/lib.rs:4:16");
    }

    #[test]
    fn run_preserves_exemption_ordering_and_malformed_source_policy() {
        use cargo_metadata::MetadataCommand;
        use kithara_devtools_context::common::scope::Scope;
        use kithara_devtools_ratchet::scan::Scan;

        use crate::config::IdiomsConfig;

        let dir = tempfile::tempdir().expect("tempdir");
        let src_dir = dir.path().join("crates/demo/src");
        std::fs::create_dir_all(&src_dir).expect("mkdir");
        let bad = src_dir.join("a_malformed.rs");
        let exempt = src_dir.join("b_exempt.rs");
        let second = src_dir.join("z_second.rs");
        let first = src_dir.join("c_first.rs");
        std::fs::write(&bad, "fn broken( {").expect("write malformed");
        std::fs::write(
            &exempt,
            "fn f() { for _ in 0..1 { let _ = format!(\"a\"); } }",
        )
        .expect("write exempt");
        std::fs::write(
            &second,
            "fn f() { for _ in 0..1 { let _ = format!(\"z\"); } }",
        )
        .expect("write second");
        std::fs::write(
            &first,
            "fn f() { for _ in 0..1 { let _ = format!(\"c\"); } }",
        )
        .expect("write first");

        let scan = Scan::new(dir.path());
        let metadata = MetadataCommand::new()
            .no_deps()
            .exec()
            .expect("workspace metadata");
        let mut config = IdiomsConfig::default();
        config
            .thresholds
            .loop_allocation
            .exempt_files
            .push("**/b_exempt.rs".into());
        let scope = Scope::default();
        let ctx = Context {
            indexes: &kithara_devtools_ratchet::SharedIndexes::default(),
            config: &config,
            metadata: &metadata,
            workspace_root: dir.path(),
            scan: &scan,
            scope: &scope,
            redundant_accessors: Some(|_, _, _| Ok(std::collections::BTreeSet::new())),
        };

        let violations = LoopAllocation.run(&ctx).expect("run check");
        let keys: Vec<&str> = violations.iter().map(|v| v.key.as_str()).collect();
        assert_eq!(
            keys,
            vec![
                "crates/demo/src/c_first.rs:1:33",
                "crates/demo/src/z_second.rs:1:33",
            ]
        );
    }
}
