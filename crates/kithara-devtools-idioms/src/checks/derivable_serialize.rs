use std::collections::BTreeSet;

use kithara_devtools_ratchet::parse::self_ty_name;
use syn::{Expr, Fields, ImplItem, Item, ItemImpl, Lit, Stmt, visit, visit::Visit};

use super::runner::define_derivable_check;

pub(crate) struct DerivableSerialize;

define_derivable_check!(
    DerivableSerialize,
    derivable_serialize,
    check_source,
    |name| format!("unit-struct Serialize for {name}: use #[derive(Serialize)]")
);

fn check_source(file: &syn::File) -> Vec<(String, usize)> {
    let unit_structs = file
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Struct(item) if matches!(item.fields, Fields::Unit) => {
                Some(item.ident.to_string())
            }
            _ => None,
        })
        .collect();
    let mut visitor = SerializeVisitor {
        unit_structs,
        findings: Vec::new(),
    };
    visitor.visit_file(file);
    visitor.findings
}

struct SerializeVisitor {
    unit_structs: BTreeSet<String>,
    findings: Vec<(String, usize)>,
}

impl<'ast> Visit<'ast> for SerializeVisitor {
    fn visit_item_impl(&mut self, implementation: &'ast ItemImpl) {
        let is_serialize = implementation
            .trait_
            .as_ref()
            .and_then(|(path, _)| path.segments.last())
            .is_some_and(|segment| segment.ident == "Serialize");
        if let Some(name) = self_ty_name(&implementation.self_ty)
            && is_serialize
            && self.unit_structs.contains(&name)
            && implementation.items.len() == 1
            && implementation.items.iter().any(|item| {
                matches!(item, ImplItem::Fn(function) if function.sig.ident == "serialize" && unit_serialization(&function.block.stmts, &name))
            })
        {
            self.findings
                .push((name, implementation.impl_token.span.start().line));
        }
        visit::visit_item_impl(self, implementation);
    }
}

fn unit_serialization(statements: &[Stmt], type_name: &str) -> bool {
    let [Stmt::Expr(Expr::MethodCall(call), None)] = statements else {
        return false;
    };
    call.method == "serialize_unit_struct"
        && call.args.len() == 1
        && matches!(call.args.first(), Some(Expr::Lit(lit)) if matches!(&lit.lit, Lit::Str(name) if name.value() == type_name))
}

#[cfg(test)]
mod tests {
    fn check_source(source: &str) -> Vec<(String, usize)> {
        super::super::runner::parsed_findings(source, super::check_source)
    }

    #[test]
    fn reports_matching_unit_struct_wire() {
        let source = "struct Empty; impl Serialize for Empty { fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> { serializer.serialize_unit_struct(\"Empty\") } }";
        assert_eq!(check_source(source).len(), 1);
    }

    #[test]
    fn ignores_custom_wire_and_non_unit_structs() {
        let source = "struct Empty; impl Serialize for Empty { fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> { serializer.serialize_unit_struct(\"Alias\") } } struct Payload(u8); impl Serialize for Payload { fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> { serializer.serialize_u8(self.0) } }";
        assert!(check_source(source).is_empty());
    }
}
