use std::collections::BTreeMap;

use anyhow::Result;
use kithara_devtools_ratchet::{
    parse::{
        AccessKind, AccessPath, PassthroughOpts, collect_scopes, collect_self_field_writes,
        ends_with_segment, extract_passthrough_with, is_strict_pub, pub_methods,
        returns_handle_type,
    },
    violation::Violation,
    walker::relative_to,
};

use super::{
    super::{Check, Context, declaration_index::DeclarationKey},
    consts,
};
use crate::config::AccessorSeverity;

pub(crate) struct RedundantAccessors;

struct MethodFacts<'a> {
    fn_item: &'a syn::ImplItemFn,
    passthrough: Option<AccessPath>,
    name: String,
}

struct ImplSite<'a> {
    impl_block: &'a syn::ItemImpl,
    file_rel: String,
    mod_prefix: String,
}

type PubFieldsByType = BTreeMap<DeclarationKey, Vec<String>>;

/// One method in a target type's slice, paired with the file and module
/// path it was found in. Detectors use the file/module fields only to
/// build human-readable violation keys.
type MethodEntry<'a> = (MethodFacts<'a>, &'a str, &'a str);

impl Check<crate::config::ArchConfig> for RedundantAccessors {
    fn id(&self) -> &'static str {
        consts::ID
    }

    fn run(&self, ctx: &Context<'_>) -> Result<Vec<Violation>> {
        let cfg = &ctx.config.thresholds.redundant_accessors;
        let opts = PassthroughOpts {
            wrapper_ctors: cfg.wrapper_ctors.clone(),
            expose_methods: cfg.expose_methods.clone(),
        };

        let mut parsed: Vec<(String, syn::File)> = Vec::new();
        for path in ctx.scan.rs_files(ctx.scope)?.iter() {
            let Some(file) = ctx.parsed_file(path) else {
                continue;
            };
            let rel = relative_to(ctx.workspace_root, path)
                .to_string_lossy()
                .replace('\\', "/");
            parsed.push((rel, file));
        }

        let declarations = ctx.declaration_index()?;
        let mut sites_by_type: BTreeMap<DeclarationKey, Vec<ImplSite<'_>>> = BTreeMap::new();
        let mut pub_fields_by_type: PubFieldsByType = BTreeMap::new();
        for (rel, file) in &parsed {
            for scope in collect_scopes(file) {
                let mod_prefix = if scope.path.is_empty() {
                    String::new()
                } else {
                    format!("{}::", scope.path.join("::"))
                };
                for s in &scope.structs {
                    let Some(identity) =
                        declarations.key_for_decl(rel, &scope.path, &s.ident.to_string())
                    else {
                        continue;
                    };
                    if let syn::Fields::Named(named) = &s.fields {
                        for f in &named.named {
                            if is_strict_pub(&f.vis)
                                && let Some(id) = &f.ident
                            {
                                pub_fields_by_type
                                    .entry(identity.clone())
                                    .or_default()
                                    .push(id.to_string());
                            }
                        }
                    }
                }
                for &im in &scope.impls {
                    if cfg.ignore_deref && is_deref_impl(im) {
                        continue;
                    }
                    let Some(identity) = declarations.resolve_impl(rel, &scope.path, im) else {
                        continue;
                    };
                    sites_by_type.entry(identity).or_default().push(ImplSite {
                        impl_block: im,
                        file_rel: rel.clone(),
                        mod_prefix: mod_prefix.clone(),
                    });
                }
            }
        }

        let mut violations = Vec::new();
        for (identity, sites) in &sites_by_type {
            let Some(target_type) = identity.1.last() else {
                continue;
            };
            let pub_fields = pub_fields_by_type
                .get(identity)
                .map_or(&[][..], Vec::as_slice);
            let target = Target {
                cfg,
                target_type,
                pub_fields,
                opts: &opts,
            };
            analyze_target_type(&target, sites, &mut violations);
        }

        violations.sort_by(|a, b| a.key.cmp(&b.key).then_with(|| a.message.cmp(&b.message)));
        violations.dedup_by(|a, b| a.key == b.key && a.message == b.message);
        Ok(violations)
    }
}

struct Target<'a> {
    cfg: &'a crate::config::RedundantAccessorsThreshold,
    target_type: &'a str,
    pub_fields: &'a [String],
    opts: &'a PassthroughOpts,
}

fn analyze_target_type(target: &Target<'_>, sites: &[ImplSite<'_>], out: &mut Vec<Violation>) {
    let cfg = target.cfg;
    let mut methods: Vec<MethodEntry<'_>> = Vec::new();
    let mut delegate_sites: Vec<(String, &str)> = Vec::new();
    for site in sites {
        for facts in collect_method_facts(site.impl_block, cfg.public_only, target.opts) {
            methods.push((facts, site.file_rel.as_str(), site.mod_prefix.as_str()));
        }
        for field in collect_delegate_targets(site.impl_block) {
            delegate_sites.push((field, site.file_rel.as_str()));
        }
    }

    for method in &methods {
        let Some(path) = &method.0.passthrough else {
            continue;
        };
        let mut report = |severity, message| {
            out.push(emit(
                severity,
                method_key(target.target_type, method),
                message,
            ));
        };
        if let [field] = path.fields.as_slice() {
            if cfg.detect_field_passthrough {
                for fname in target.pub_fields.iter().filter(|name| *name == field) {
                    report(cfg.p1_severity, field_message(method, path, fname));
                }
            }
            if !matches!(
                path.kind,
                AccessKind::Ref | AccessKind::Clone | AccessKind::Move
            ) {
                continue;
            }
            if cfg.detect_mutation_handle
                && returns_handle_type(&method.0.fn_item.sig, &cfg.mutable_handle_types)
                && let Some(writer) = methods.iter().find(|other| {
                    other.0.name != method.0.name
                        && collect_self_field_writes(other.0.fn_item, &cfg.writer_methods)
                            .iter()
                            .any(|written| written == field)
                })
            {
                report(cfg.p3_severity, mutation_message(method, writer, field));
            }
            if cfg.detect_delegate_passthrough {
                for (name, file) in &delegate_sites {
                    if name == field {
                        report(cfg.p4_severity, delegate_message(method, field, file));
                    }
                }
            }
        } else if cfg.detect_nested_shorthand && path.fields.len() >= 2 {
            for other in &methods {
                if let Some(container) = &other.0.passthrough
                    && other.0.name != method.0.name
                    && container.fields.len() < path.fields.len()
                    && path.fields.starts_with(&container.fields)
                {
                    report(
                        cfg.p2_severity,
                        nested_message(method, path, other, container),
                    );
                }
            }
        }
    }
}

/// Scan an `impl` block for `delegate! { to self.<field> { … } }` macro
/// invocations, returning the field names found at the top level. Recursion
/// into the brace-delimited body group is unnecessary — the `delegate` crate
/// places `to self.<field>` directly at the top of its macro body.
fn collect_delegate_targets(im: &syn::ItemImpl) -> Vec<String> {
    let mut out = Vec::new();
    for item in &im.items {
        let syn::ImplItem::Macro(macro_item) = item else {
            continue;
        };
        if !ends_with_segment(&macro_item.mac.path, "delegate") {
            continue;
        }
        scan_to_self_field(macro_item.mac.tokens.clone(), &mut out);
    }
    out
}

fn scan_to_self_field(tokens: proc_macro2::TokenStream, out: &mut Vec<String>) {
    use proc_macro2::TokenTree;

    let toks: Vec<TokenTree> = tokens.into_iter().collect();
    for (i, window) in toks.windows(4).enumerate() {
        let TokenTree::Ident(to_kw) = &window[0] else {
            continue;
        };
        if to_kw != "to" {
            continue;
        }
        let TokenTree::Ident(self_kw) = &window[1] else {
            continue;
        };
        if self_kw != "self" {
            continue;
        }
        let TokenTree::Punct(dot) = &window[2] else {
            continue;
        };
        if dot.as_char() != '.' {
            continue;
        }
        let TokenTree::Ident(field) = &window[3] else {
            continue;
        };
        if let Some(TokenTree::Punct(next)) = toks.get(i + 4)
            && next.as_char() == '.'
        {
            continue;
        }
        out.push(field.to_string());
    }
}

fn collect_method_facts<'a>(
    impl_block: &'a syn::ItemImpl,
    public_only: bool,
    opts: &PassthroughOpts,
) -> Vec<MethodFacts<'a>> {
    pub_methods(impl_block)
        .filter(|f| !public_only || is_strict_pub(&f.vis))
        .map(|f| MethodFacts {
            name: f.sig.ident.to_string(),
            fn_item: f,
            passthrough: extract_passthrough_with(f, opts),
        })
        .collect()
}

fn method_key(target_type: &str, m: &MethodEntry<'_>) -> String {
    let (facts, file_rel, mod_prefix) = m;
    format!("{file_rel}::{mod_prefix}{target_type}::{}", facts.name)
}

fn field_message(m: &MethodEntry<'_>, p: &AccessPath, fname: &str) -> String {
    format!(
        "P1: pub field `{fname}` is also exposed via `pub fn {}(&self)` ({:?}); \
         pick one path",
        m.0.name, p.kind
    )
}

fn nested_message(
    short_m: &MethodEntry<'_>,
    short_path: &AccessPath,
    container_m: &MethodEntry<'_>,
    container_path: &AccessPath,
) -> String {
    let chain = short_path.fields.join(".");
    let inner = container_path.fields.join(".");
    let tail = short_path.fields[container_path.fields.len()..].join(".");
    format!(
        "P2: `{}` is a shorthand for `{}().{tail}` \
         (data path `self.{chain}` extends `self.{inner}`); pick one path",
        short_m.0.name, container_m.0.name,
    )
}

fn mutation_message(m: &MethodEntry<'_>, other: &MethodEntry<'_>, exposed_field: &str) -> String {
    format!(
        "P3: `{}` returns a handle to `self.{exposed_field}` (interior mutability) \
         while `{}` already mutates the same field; external mutation through \
         the handle bypasses the setter. \
         Fix the *count* of write-paths, not their visibility: \
         (a) delete this accessor and replace pull with a push event from the \
         legitimate setter, or (b) move ownership of `{exposed_field}` to the \
         consumer so the setter becomes a command. \
         A read-only newtype wrapper around the same `Arc` does NOT fix this \u{2014} \
         it hides the second write-path behind a thin facade while the underlying \
         `Arc<Atomic*/Mutex<...>>` is still cloneable and writable.",
        m.0.name, other.0.name
    )
}

fn delegate_message(m: &MethodEntry<'_>, field: &str, delegate_file: &str) -> String {
    let cross_file_note = if m.1 == delegate_file {
        String::new()
    } else {
        format!(" (delegate lives in `{delegate_file}`)")
    };
    format!(
        "P4: `{field}` is exposed both via `pub fn {}(&self)` and via \
         `delegate! {{ to self.{field} {{ \u{2026} }} }}`{cross_file_note}; pick one path \
         (drop the accessor and keep `delegate!`, or drop the macro \
         and route external callers through the accessor)",
        m.0.name
    )
}

fn emit(sev: AccessorSeverity, key: String, message: String) -> Violation {
    match sev {
        AccessorSeverity::Deny => Violation::deny(consts::ID, key, message),
        AccessorSeverity::Warn => Violation::warn(consts::ID, key, message),
        AccessorSeverity::Off => unreachable!("off severity should be filtered earlier"),
    }
}

fn is_deref_impl(im: &syn::ItemImpl) -> bool {
    let Some((path, _)) = &im.trait_ else {
        return false;
    };
    let Some(last) = path.segments.last() else {
        return false;
    };
    matches!(last.ident.to_string().as_str(), "Deref" | "DerefMut")
}
