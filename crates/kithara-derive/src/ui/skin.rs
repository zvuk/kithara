use proc_macro2::TokenStream as TokenStream2;
use quote::quote;
use syn::{DeriveInput, Error, Field, Ident};

crate::support::expand_derive!(derive);

fn derive(input: &DeriveInput) -> syn::Result<proc_macro2::TokenStream> {
    let fields = crate::support::named_struct_fields(
        input,
        Error::new_spanned(
            &input.ident,
            "SkinWalk can only be derived for structs with named fields",
        ),
        Error::new_spanned(&input.ident, "SkinWalk requires named fields"),
    )?;

    let patch = patch_name(input)?;
    let mut patch_fields: Vec<(&Ident, &Field)> = Vec::new();
    let mut frame_walks = TokenStream2::new();
    let mut role_walks = TokenStream2::new();
    for field in fields {
        let ident = field
            .ident
            .as_ref()
            .ok_or_else(|| Error::new_spanned(field, "SkinWalk requires named fields"))?;
        if patch.is_some() {
            patch_fields.push((ident, field));
        }
        let mut skip_frames = false;
        let mut skip_roles = false;
        for attribute in field
            .attrs
            .iter()
            .filter(|attr| attr.path().is_ident("skin"))
        {
            attribute.parse_nested_meta(|meta| {
                if meta.path.is_ident("skip_frames") {
                    skip_frames = true;
                    Ok(())
                } else if meta.path.is_ident("skip_roles") {
                    skip_roles = true;
                    Ok(())
                } else {
                    Err(meta.error("expected `skip_frames` or `skip_roles`"))
                }
            })?;
        }
        if !skip_frames {
            frame_walks.extend(quote! {
                crate::doc::skin::blanket::Frames::each_frame(&mut self.#ident, visit);
            });
        }
        if !skip_roles {
            role_walks.extend(quote! {
                crate::doc::skin::blanket::Roles::each_role(&mut self.#ident, visit);
            });
        }
    }

    let name = &input.ident;
    let (impl_generics, ty_generics, where_clause) = input.generics.split_for_impl();
    let patch = patch.map(|ident| expand_patch(input, &ident, patch_fields));
    Ok(quote! {
        impl #impl_generics crate::doc::skin::blanket::Frames for #name #ty_generics #where_clause {
            fn each_frame(
                &mut self,
                visit: &mut dyn FnMut(&mut crate::doc::skin::primitives::FrameSkin),
            ) {
                #frame_walks
            }
        }

        impl #impl_generics crate::doc::skin::blanket::Roles for #name #ty_generics #where_clause {
            fn each_role(
                &mut self,
                visit: &mut dyn FnMut(&mut crate::doc::skin::primitives::TextRoleSkin),
            ) {
                #role_walks
            }
        }

        #patch
    })
}

fn patch_name(input: &DeriveInput) -> syn::Result<Option<Ident>> {
    let mut patch = None;
    for attr in input
        .attrs
        .iter()
        .filter(|attr| attr.path().is_ident("skin"))
    {
        attr.parse_nested_meta(|meta| {
            if !meta.path.is_ident("patch") {
                return Err(meta.error("expected `patch = Name`"));
            }
            if patch.is_some() {
                return Err(meta.error("duplicate skin patch name"));
            }
            patch = Some(meta.value()?.parse()?);
            Ok(())
        })?;
    }
    Ok(patch)
}

fn expand_patch(
    input: &DeriveInput,
    patch: &Ident,
    mut fields: Vec<(&Ident, &Field)>,
) -> TokenStream2 {
    let name = &input.ident;
    let vis = &input.vis;
    let generics = &input.generics;
    let (impl_generics, ty_generics, where_clause) = generics.split_for_impl();
    let non_exhaustive = input
        .attrs
        .iter()
        .filter(|attr| attr.path().is_ident("non_exhaustive"));
    let doc = format!("What a skin may restate of [`{name}`].");

    let names = fields.iter().map(|(ident, _)| ident);
    let apply = quote! {
        #(crate::doc::skin::patch::patch_field(&mut self.#names, patch.#names);)*
    };
    fields.sort_by_cached_key(|(ident, _)| ident.to_string());
    let declarations = fields.into_iter().map(|(ident, field)| {
        let vis = &field.vis;
        let ty = &field.ty;
        quote! { #vis #ident: ::core::option::Option<#ty>, }
    });
    quote! {
        #[doc = #doc]
        #[derive(Clone, Copy, Debug, Default, ::serde::Deserialize, PartialEq, ::serde::Serialize)]
        #[serde(default, deny_unknown_fields)]
        #(#non_exhaustive)*
        #vis struct #patch #generics #where_clause {
            #(#declarations)*
        }

        impl #impl_generics #name #ty_generics #where_clause {
            /// Takes every field the patch restates, keeping the rest.
            pub(crate) fn patch(&mut self, patch: #patch #ty_generics) {
                #apply
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;
    use quote::quote;
    use syn::{DeriveInput, parse_quote};

    use super::derive;

    #[kithara::test(native)]
    fn walks_fields_in_declaration_order_and_skips_each_domain_explicitly() -> syn::Result<()> {
        let input: DeriveInput = parse_quote! {
            struct Section {
                frame: FrameSkin,
                #[skin(skip_roles)]
                frame_only: FrameSkin,
                #[skin(skip_frames)]
                role_only: TextRoleSkin,
            }
        };

        let output = derive(&input)?.to_string();
        let frame = quote!(self.frame).to_string();
        let frame_only = quote!(self.frame_only).to_string();
        let role_only = quote!(self.role_only).to_string();
        assert!(
            output
                .find(&frame)
                .is_some_and(|first| output[first..].contains(&frame_only))
        );
        assert_eq!(output.matches(&frame_only).count(), 1);
        assert_eq!(output.matches(&role_only).count(), 1);
        assert!(!output.contains("fn patch"));
        Ok(())
    }

    #[kithara::test(native)]
    fn sorts_only_patch_fields_and_keeps_skips_local_to_each_walk() -> syn::Result<()> {
        let input: DeriveInput = parse_quote! {
            #[skin(patch = Edits)]
            #[non_exhaustive]
            pub(crate) struct Section<T = u8> where T: Copy {
                pub z: T,
                #[skin(skip_frames)]
                pub(super) role: T,
                #[skin(skip_roles)]
                frame: T,
                pub a: T,
            }
        };
        let output = derive(&input)?;
        syn::parse2::<syn::File>(output.clone())?;
        let output = output.to_string();
        let frames = quote! {
            crate::doc::skin::blanket::Frames::each_frame(&mut self.z, visit);
            crate::doc::skin::blanket::Frames::each_frame(&mut self.frame, visit);
            crate::doc::skin::blanket::Frames::each_frame(&mut self.a, visit);
        };
        let roles = quote! {
            crate::doc::skin::blanket::Roles::each_role(&mut self.z, visit);
            crate::doc::skin::blanket::Roles::each_role(&mut self.role, visit);
            crate::doc::skin::blanket::Roles::each_role(&mut self.a, visit);
        };
        let fields = quote! {
            #[serde(default, deny_unknown_fields)]
            #[non_exhaustive]
            pub(crate) struct Edits<T = u8> where T: Copy {
                pub a: ::core::option::Option<T>,
                frame: ::core::option::Option<T>,
                pub(super) role: ::core::option::Option<T>,
                pub z: ::core::option::Option<T>,
            }
        };
        let implementation = quote!(impl<T> Section<T> where T: Copy);
        let method = quote! {
            pub(crate) fn patch(&mut self, patch: Edits<T>) {
                crate::doc::skin::patch::patch_field(&mut self.z, patch.z);
                crate::doc::skin::patch::patch_field(&mut self.role, patch.role);
                crate::doc::skin::patch::patch_field(&mut self.frame, patch.frame);
                crate::doc::skin::patch::patch_field(&mut self.a, patch.a);
            }
        };
        for expected in [frames, roles, fields, implementation, method] {
            assert!(output.contains(&expected.to_string()), "missing {expected}");
        }
        Ok(())
    }

    #[kithara::test(native)]
    fn refuses_ambiguous_patch_names_and_misplaced_options() {
        for input in [
            parse_quote! { #[skin(patch = A, patch = B)] struct Section { x: u8 } },
            parse_quote! { #[skin(skip_roles)] struct Section { x: u8 } },
            parse_quote! { struct Section { #[skin(patch = A)] x: u8 } },
        ] {
            assert!(derive(&input).is_err());
        }
    }

    #[kithara::test(native)]
    fn refuses_non_structs() {
        let input: DeriveInput = parse_quote! { enum Section { A } };
        assert!(derive(&input).is_err());
    }
}
