use syn::{
    Expr, ExprCall, ExprField, GenericArgument, GenericParam, ImplItem, ItemImpl, Member,
    PathArguments, Stmt, Type,
};

use super::{derivable_support::check_impls, runner::define_derivable_check};

pub(crate) struct DerivableClone;

define_derivable_check!(
    DerivableClone,
    derivable_clone,
    check_source,
    |name| format!("structural Clone for {name}: use #[derive(Clone)] or derive_where instead")
);

fn check_source(file: &syn::File) -> Vec<(String, usize)> {
    check_impls(file, "Clone", |implementation| {
        unspecialized(implementation)
            && implementation.items.len() == 1
            && implementation.items.iter().any(|item| {
                matches!(item, ImplItem::Fn(function) if function.sig.ident == "clone" && structural(&function.block.stmts))
            })
    })
}

fn unspecialized(implementation: &ItemImpl) -> bool {
    let Type::Path(self_ty) = &*implementation.self_ty else {
        return false;
    };
    let generics = implementation
        .generics
        .params
        .iter()
        .filter_map(|parameter| match parameter {
            GenericParam::Type(ty) => Some(&ty.ident),
            _ => None,
        })
        .collect::<Vec<_>>();
    let Some(segment) = self_ty.path.segments.last() else {
        return false;
    };
    let PathArguments::AngleBracketed(arguments) = &segment.arguments else {
        return true;
    };
    arguments.args.iter().all(|argument| {
        let GenericArgument::Type(Type::Path(ty)) = argument else {
            return true;
        };
        ty.path
            .get_ident()
            .is_none_or(|ident| generics.contains(&ident))
    })
}

fn structural(statements: &[Stmt]) -> bool {
    let [Stmt::Expr(expression, None)] = statements else {
        return false;
    };
    match expression {
        Expr::Struct(value) => value.fields.iter().all(|field| cloned_field(&field.expr)),
        Expr::Call(call) => self_constructor(call) && call.args.iter().all(cloned_field),
        _ => false,
    }
}

fn self_constructor(call: &ExprCall) -> bool {
    matches!(&*call.func, Expr::Path(path) if path.path.is_ident("Self"))
}

fn cloned_field(expression: &Expr) -> bool {
    self_field(expression)
        || matches!(expression, Expr::MethodCall(call) if call.method == "clone" && call.args.is_empty() && self_field(&call.receiver))
        || matches!(expression, Expr::Call(call) if call.args.len() == 1 && call.args.first().is_some_and(self_field))
}

fn self_field(expression: &Expr) -> bool {
    let Expr::Field(ExprField { base, member, .. }) = expression else {
        return false;
    };
    matches!(member, Member::Named(_) | Member::Unnamed(_))
        && matches!(&**base, Expr::Path(path) if path.path.is_ident("self"))
}

#[cfg(test)]
mod tests {
    fn check_source(source: &str) -> Vec<(String, usize)> {
        super::super::runner::parsed_findings(source, super::check_source)
    }

    #[test]
    fn reports_fieldwise_clone() {
        let findings = check_source(
            "impl<T> Clone for Handle<T> { fn clone(&self) -> Self { Self { inner: self.inner.clone(), count: self.count } } }",
        );
        assert_eq!(findings.len(), 1);
    }

    #[test]
    fn ignores_clone_with_state_change() {
        let findings = check_source(
            "impl Clone for Sender { fn clone(&self) -> Self { self.clones.fetch_add(1, Ordering::Relaxed); Self { inner: self.inner.clone() } } }",
        );
        assert!(findings.is_empty());
    }

    #[test]
    fn ignores_clone_for_one_typestate() {
        let findings = check_source(
            "impl<D> Clone for Resource<Reader, D> { fn clone(&self) -> Self { Self { data: self.data.clone() } } }",
        );
        assert!(findings.is_empty());
    }
}
