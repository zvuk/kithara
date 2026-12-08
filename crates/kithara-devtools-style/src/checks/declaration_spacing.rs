use std::collections::HashSet;

use anyhow::Result;
use kithara_devtools_ratchet::{fix::FixOutcome, violation::Violation, walker::relative_to};
use syn::{
    Block, File, ImplItem, Item, ItemImpl, ItemMod, ItemTrait, Stmt, TraitItem,
    spanned::Spanned,
    visit::{self, Visit},
};

use super::{Check, Context, Fixer};

pub(crate) mod consts {
    pub(crate) const ID: &str = "declaration_spacing";
}

/// Blank lines between neighbouring declarations in one item list or block.
///
/// One-line `const`, `static` or `type` declarations of one kind, set apart
/// by a blank line after every single one, are written solid: a blank line
/// between neighbours that are otherwise alike marks no group. Runs where some
/// neighbours already touch are grouped on purpose and stay as they are, as
/// does anything with a doc comment, an attribute or a comment of its own.
///
/// Two neighbouring items with no blank line between them get one when either
/// spans more than one line, attributes and doc comments included. Module
/// headers (`use`, `mod name;`, `extern crate`) stay grouped among themselves,
/// and so do `const`, `static` and `type` declarations.
pub(crate) struct DeclarationSpacing;

impl DeclarationSpacing {
    fn apply_fix(ctx: &Context<'_>, _apply: bool) -> Result<FixOutcome> {
        let mut outcome = FixOutcome::default();
        for path in ctx.scan.rs_files(ctx.scope)?.iter() {
            let (Some(src), Ok(file)) = (ctx.scan.source(path), ctx.scan.parse_file(path)) else {
                continue;
            };
            let spacing = Spacing::of(&src, &file);
            if spacing.is_empty() {
                continue;
            }
            ctx.scan.write(path, spacing.apply(&src))?;
            outcome.writes += 1;
        }
        Ok(outcome)
    }
}

impl Check<crate::config::StyleConfig> for DeclarationSpacing {
    fn caches_by_file(&self) -> bool {
        true
    }

    fn fixer(&self) -> Option<Fixer> {
        Some(Self::apply_fix)
    }

    fn id(&self) -> &'static str {
        consts::ID
    }

    fn run(&self, ctx: &Context<'_>) -> Result<Vec<Violation>> {
        let mut violations = Vec::new();
        for path in ctx.scan.rs_files(ctx.scope)?.iter() {
            let (Some(src), Ok(file)) = (ctx.scan.source(path), ctx.scan.parse_file(path)) else {
                continue;
            };
            let rel = relative_to(ctx.workspace_root, path)
                .to_string_lossy()
                .replace('\\', "/");
            let spacing = Spacing::of(&src, &file);
            for run in &spacing.runs {
                violations.push(Violation::deny(
                    consts::ID,
                    format!("{rel}:{}", run.first_line),
                    format!(
                        "{} one-line `{}` declarations each sit apart behind a blank line; \
                         write them solid",
                        run.len,
                        run.kind.keyword()
                    ),
                ));
            }
            for glue in &spacing.glued {
                violations.push(Violation::deny(
                    consts::ID,
                    format!("{rel}:{}", glue.line),
                    format!(
                        "item touches the item ending on line {} and one of them spans \
                         several lines; set them apart with a blank line",
                        glue.after
                    ),
                ));
            }
        }
        violations.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(violations)
    }

    /// Blank lines in a test read the same as anywhere else.
    fn policy(&self) -> kithara_devtools_ratchet::ScanPolicy {
        kithara_devtools_ratchet::ScanPolicy::Unfiltered
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Const,
    Static,
    Type,
}

impl Kind {
    const fn keyword(self) -> &'static str {
        match self {
            Self::Const => "const",
            Self::Static => "static",
            Self::Type => "type",
        }
    }
}

/// What a declaration is to the blank lines around it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shape {
    /// `use`, `mod name;` or `extern crate`, which stay grouped together.
    Header,
    /// Any other item, associated item or item inside a block.
    Item,
    /// A block statement that declares no item.
    Statement,
    /// A `const`, `static` or `type`, which stay grouped together.
    Value,
}

/// A declaration in an item list or block, with 1-based lines. `kind` is set
/// only for a one-line `const`, `static` or `type` that carries no attribute,
/// doc comments included.
#[derive(Clone, Copy)]
struct Entry {
    end: usize,
    kind: Option<Kind>,
    shape: Shape,
    start: usize,
}

impl Entry {
    const fn one_line(&self) -> bool {
        self.start == self.end
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Run {
    /// Lines between the declarations, every one of them blank.
    blank_lines: Vec<usize>,
    first_line: usize,
    kind: Kind,
    len: usize,
}

/// Two neighbouring items with nothing but comments between them.
#[derive(Debug, PartialEq, Eq)]
struct Glue {
    /// Last line of the first item; the blank line goes after it.
    after: usize,
    /// First line of the second item.
    line: usize,
}

/// Every blank line a file has too many or too few between declarations.
struct Spacing {
    glued: Vec<Glue>,
    runs: Vec<Run>,
}

impl Spacing {
    fn of(src: &str, file: &File) -> Self {
        let lines: Vec<&str> = src.lines().collect();
        let mut sequences = Sequences::default();
        sequences.visit_file(file);
        let mut glued: Vec<Glue> = sequences
            .lists
            .iter()
            .flat_map(|entries| glued_in(&lines, entries))
            .collect();
        glued.sort_by_key(|glue| glue.line);
        Self {
            glued,
            runs: sequences
                .lists
                .iter()
                .flat_map(|entries| runs_in(&lines, entries))
                .collect(),
        }
    }

    fn apply(&self, src: &str) -> String {
        let dropped: HashSet<usize> = self
            .runs
            .iter()
            .flat_map(|run| run.blank_lines.iter().copied())
            .collect();
        let opened: HashSet<usize> = self.glued.iter().map(|glue| glue.after).collect();
        let mut out = String::with_capacity(src.len() + opened.len());
        for (number, line) in (1..).zip(src.split_inclusive('\n')) {
            if dropped.contains(&number) {
                continue;
            }
            out.push_str(line);
            if opened.contains(&number) {
                out.push('\n');
            }
        }
        out
    }

    fn is_empty(&self) -> bool {
        self.glued.is_empty() && self.runs.is_empty()
    }
}

fn glued_in(lines: &[&str], entries: &[Entry]) -> Vec<Glue> {
    entries
        .windows(2)
        .filter(|pair| {
            let (before, after) = (&pair[0], &pair[1]);
            let items = before.shape != Shape::Statement && after.shape != Shape::Statement;
            let grouped = before.shape == after.shape && before.shape != Shape::Item;
            items
                && !grouped
                && !(before.one_line() && after.one_line())
                && before.end < after.start
                && gap(lines, before, after).all(|line| !line.trim().is_empty())
        })
        .map(|pair| Glue {
            after: pair[0].end,
            line: pair[1].start,
        })
        .collect()
}

fn runs_in(lines: &[&str], entries: &[Entry]) -> Vec<Run> {
    let mut runs = Vec::new();
    let mut chain: Vec<Entry> = Vec::new();
    for entry in entries {
        let joins = chain.last().is_some_and(|last| {
            entry.kind.is_some()
                && last.kind == entry.kind
                && gap(lines, last, entry).all(|line| line.trim().is_empty())
        });
        if !joins {
            runs.extend(spaced(&chain));
            chain.clear();
        }
        if entry.kind.is_some() {
            chain.push(*entry);
        }
    }
    runs.extend(spaced(&chain));
    runs
}

/// The run a chain forms when a blank line parts every pair in it.
fn spaced(chain: &[Entry]) -> Option<Run> {
    let (first, kind) = (chain.first()?, chain.first()?.kind?);
    let every_pair_parted =
        chain.len() >= 2 && chain.windows(2).all(|pair| pair[0].end + 1 < pair[1].start);
    every_pair_parted.then(|| Run {
        blank_lines: chain
            .windows(2)
            .flat_map(|pair| pair[0].end + 1..pair[1].start)
            .collect(),
        first_line: first.start,
        kind,
        len: chain.len(),
    })
}

/// Source lines strictly between two entries.
fn gap<'a>(lines: &'a [&'a str], before: &Entry, after: &Entry) -> impl Iterator<Item = &'a str> {
    lines
        .get(before.end..after.start.saturating_sub(1))
        .unwrap_or_default()
        .iter()
        .copied()
}

/// Every item list and block in a file, as the declarations it holds.
#[derive(Default)]
struct Sequences {
    lists: Vec<Vec<Entry>>,
}

impl<'ast> Visit<'ast> for Sequences {
    fn visit_block(&mut self, block: &'ast Block) {
        self.lists.push(
            block
                .stmts
                .iter()
                .map(|stmt| match stmt {
                    Stmt::Item(item) => item_entry(item),
                    other => entry(other, None, false, Shape::Statement),
                })
                .collect(),
        );
        visit::visit_block(self, block);
    }

    fn visit_file(&mut self, file: &'ast File) {
        self.lists.push(file.items.iter().map(item_entry).collect());
        visit::visit_file(self, file);
    }

    fn visit_item_impl(&mut self, block: &'ast ItemImpl) {
        self.lists.push(
            block
                .items
                .iter()
                .map(|item| match item {
                    ImplItem::Const(c) => {
                        entry(item, Some(Kind::Const), c.attrs.is_empty(), Shape::Value)
                    }
                    ImplItem::Type(t) => {
                        entry(item, Some(Kind::Type), t.attrs.is_empty(), Shape::Value)
                    }
                    other => entry(other, None, false, Shape::Item),
                })
                .collect(),
        );
        visit::visit_item_impl(self, block);
    }

    fn visit_item_mod(&mut self, module: &'ast ItemMod) {
        if let Some((_, items)) = &module.content {
            self.lists.push(items.iter().map(item_entry).collect());
        }
        visit::visit_item_mod(self, module);
    }

    fn visit_item_trait(&mut self, block: &'ast ItemTrait) {
        self.lists.push(
            block
                .items
                .iter()
                .map(|item| match item {
                    TraitItem::Const(c) => {
                        entry(item, Some(Kind::Const), c.attrs.is_empty(), Shape::Value)
                    }
                    TraitItem::Type(t) => {
                        entry(item, Some(Kind::Type), t.attrs.is_empty(), Shape::Value)
                    }
                    other => entry(other, None, false, Shape::Item),
                })
                .collect(),
        );
        visit::visit_item_trait(self, block);
    }
}

fn item_entry(item: &Item) -> Entry {
    match item {
        Item::Const(c) => entry(item, Some(Kind::Const), c.attrs.is_empty(), Shape::Value),
        Item::Static(s) => entry(item, Some(Kind::Static), s.attrs.is_empty(), Shape::Value),
        Item::Type(t) => entry(item, Some(Kind::Type), t.attrs.is_empty(), Shape::Value),
        Item::Use(_) | Item::ExternCrate(_) => entry(item, None, false, Shape::Header),
        Item::Mod(m) if m.content.is_none() => entry(item, None, false, Shape::Header),
        other => entry(other, None, false, Shape::Item),
    }
}

fn entry(node: &impl Spanned, kind: Option<Kind>, bare: bool, shape: Shape) -> Entry {
    let span = node.span();
    let (start, end) = (span.start().line, span.end().line);
    Entry {
        end,
        kind: kind.filter(|_| bare && start == end),
        shape,
        start,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spacing(src: &str) -> Spacing {
        Spacing::of(src, &syn::parse_file(src).expect("fixture parses"))
    }

    fn runs(src: &str) -> Vec<Run> {
        spacing(src).runs
    }

    fn glued(src: &str) -> Vec<Glue> {
        spacing(src).glued
    }

    fn fixed(src: &str) -> String {
        spacing(src).apply(src)
    }

    #[test]
    fn a_run_spaced_after_every_declaration_is_written_solid() {
        let src = "fn f() {\n    const A: u8 = 1;\n\n    const B: u8 = 2;\n\n\n    const C: u8 = 3;\n\n    let _ = A;\n}\n";

        assert_eq!(
            fixed(src),
            "fn f() {\n    const A: u8 = 1;\n    const B: u8 = 2;\n    const C: u8 = 3;\n\n    let _ = A;\n}\n"
        );
        assert_eq!(runs(src)[0].first_line, 2);
        assert_eq!(runs(src)[0].len, 3);
    }

    #[test]
    fn type_aliases_statics_and_associated_items_close_up_too() {
        let src = "pub type A = u8;\n\npub type B = u16;\n\nstatic S: u8 = 0;\n\nstatic T: u8 = 0;\n\nimpl X {\n    const P: u8 = 0;\n\n    const Q: u8 = 0;\n}\n";

        assert_eq!(
            fixed(src),
            "pub type A = u8;\npub type B = u16;\n\nstatic S: u8 = 0;\nstatic T: u8 = 0;\n\nimpl X {\n    const P: u8 = 0;\n    const Q: u8 = 0;\n}\n"
        );
    }

    #[test]
    fn groups_that_already_touch_keep_the_blank_line_between_them() {
        let src = "const A1: u8 = 0;\nconst A2: u8 = 0;\n\nconst B1: u8 = 0;\nconst B2: u8 = 0;\n";

        assert!(runs(src).is_empty());
    }

    #[test]
    fn a_documented_attributed_or_commented_declaration_breaks_the_run() {
        for src in [
            "const A: u8 = 0;\n\n/// Why B.\nconst B: u8 = 0;\n",
            "const A: u8 = 0;\n\n#[cfg(test)]\nconst B: u8 = 0;\n",
            "const A: u8 = 0;\n\n// why B\nconst B: u8 = 0;\n",
            "const A: u8 = 0;\n\n// floating\n\nconst B: u8 = 0;\n",
        ] {
            assert!(runs(src).is_empty(), "{src}");
        }
    }

    #[test]
    fn different_kinds_and_multi_line_declarations_are_left_alone() {
        for src in [
            "const A: u8 = 0;\n\nstatic B: u8 = 0;\n",
            "const A: [u8; 2] = [\n    0, 1,\n];\n\nconst B: u8 = 0;\n",
            "const A: u8 = 0;\n\nfn f() {}\n\nconst B: u8 = 0;\n",
        ] {
            assert!(runs(src).is_empty(), "{src}");
        }
    }

    #[test]
    fn touching_multi_line_items_get_a_blank_line_between_them() {
        let src = "impl S {\n    fn a(&self) -> u8 {\n        0\n    }\n    fn b(&self) {}\n}\nfn c() {\n}\n#[cfg(test)]\nmod tests {}\n";

        assert_eq!(
            glued(src),
            [
                Glue { after: 4, line: 5 },
                Glue { after: 6, line: 7 },
                Glue { after: 8, line: 9 },
            ]
        );
        let once = fixed(src);
        assert_eq!(
            once,
            "impl S {\n    fn a(&self) -> u8 {\n        0\n    }\n\n    fn b(&self) {}\n}\n\nfn c() {\n}\n\n#[cfg(test)]\nmod tests {}\n"
        );
        assert!(spacing(&once).is_empty(), "{once}");
    }

    #[test]
    fn a_removal_that_left_a_header_touching_an_item_is_respaced() {
        let src = "use a::B;\nfn area() -> usize {\n    const W: usize = 4;\n\n    W\n}\n";

        assert_eq!(glued(src), [Glue { after: 1, line: 2 }]);
        assert_eq!(
            fixed(src),
            "use a::B;\n\nfn area() -> usize {\n    const W: usize = 4;\n\n    W\n}\n"
        );
    }

    #[test]
    fn the_blank_line_goes_above_comments_attached_to_the_next_item() {
        let src = "fn a() {\n}\n// why b\nfn b() {}\n";

        assert_eq!(fixed(src), "fn a() {\n}\n\n// why b\nfn b() {}\n");
    }

    #[test]
    fn items_inside_a_block_are_spaced_but_statements_are_not() {
        let src = "fn t() {\n    struct S;\n    impl S {\n        fn f() {}\n    }\n    let _ = S;\n    let _ = 1;\n}\n";

        assert_eq!(glued(src), [Glue { after: 2, line: 3 }]);
        assert_eq!(
            fixed(src),
            "fn t() {\n    struct S;\n\n    impl S {\n        fn f() {}\n    }\n    let _ = S;\n    let _ = 1;\n}\n"
        );
    }

    #[test]
    fn one_liners_module_headers_and_value_declarations_stay_grouped() {
        for src in [
            "trait T {\n    fn a(&self);\n    fn b(&self);\n    const C: u8;\n}\n",
            "use a::{\n    b,\n    c,\n};\nuse d;\nmod e;\n#[cfg(test)]\nmod tests;\nextern crate f;\n",
            "struct A;\nstruct B(u8);\nfn f() {}\n",
            "fn a() {\n}\n\nfn b() {\n}\n",
            "fn a() {\n}\n\n// floating\nfn b() {\n}\n",
            "const A: u8 = 0;\n/// Why B.\nconst B: [u8; 2] =\n    [0, 1];\n#[cfg(test)]\nstatic C: u8 = 0;\ntype D = u8;\n",
        ] {
            assert!(glued(src).is_empty(), "{src}");
        }
    }

    #[test]
    fn spacing_runs_and_glued_items_are_fixed_together_to_a_fixpoint() {
        let src = "const A: u8 = 0;\n\nconst B: u8 = 0;\nfn f() {\n}\nfn g() {\n}\n";

        let once = fixed(src);
        assert_eq!(
            once,
            "const A: u8 = 0;\nconst B: u8 = 0;\n\nfn f() {\n}\n\nfn g() {\n}\n"
        );
        assert!(spacing(&once).is_empty(), "{once}");
        assert_eq!(fixed(&once), once);
    }
}
