use proc_macro2::TokenStream;
use quote::quote;
use syn::{Data, DeriveInput, Error, Fields, Result, ext::IdentExt};

pub(crate) fn derive(input: &DeriveInput) -> Result<TokenStream> {
    if !input.generics.params.is_empty() {
        return Err(Error::new_spanned(
            &input.generics,
            "`Event` needs a concrete type",
        ));
    }

    let ident = &input.ident;
    let name = ident.unraw().to_string();
    let topic = name
        .strip_suffix("Event")
        .filter(|stem| !stem.is_empty())
        .unwrap_or(&name)
        .to_lowercase();
    let kind = match &input.data {
        Data::Struct(_) => quote!(#name),
        Data::Enum(data) => {
            let arms = data.variants.iter().map(|variant| {
                let id = &variant.ident;
                let kind = id.unraw().to_string();
                let fields = match variant.fields {
                    Fields::Unit => quote!(),
                    Fields::Unnamed(_) => quote!((..)),
                    Fields::Named(_) => quote!({ .. }),
                };
                quote!(Self::#id #fields => #kind)
            });
            quote!(match *self { #(#arms,)* })
        }
        Data::Union(_) => {
            return Err(Error::new_spanned(input, "`Event` needs a struct or enum"));
        }
    };

    Ok(quote! {
        impl ::kithara_events::Event for #ident {
            const TOPIC: &'static str = #topic;

            fn kind(&self) -> &'static str {
                #kind
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;
    use syn::{DeriveInput, parse_quote};

    use super::derive;

    fn expansion(input: &DeriveInput) -> String {
        derive(input).expect("the derive expands").to_string()
    }

    #[kithara::test(native)]
    fn a_struct_uses_its_name_as_kind() {
        let input: DeriveInput = parse_quote! {
            struct FileEvent {
                bytes: u64,
            }
        };

        let expanded = expansion(&input);
        assert!(expanded.contains("impl :: kithara_events :: Event for FileEvent"));
        assert!(expanded.contains("= \"file\""));
        assert!(expanded.contains("{ \"FileEvent\" }"));
    }

    #[kithara::test(native)]
    fn an_enum_names_each_variant_without_its_fields() {
        let input: DeriveInput = parse_quote! {
            enum PlayerEvent {
                Started,
                Loaded(u64),
                Seek { frame: u64 },
            }
        };

        let expanded = expansion(&input);
        assert!(expanded.contains("= \"player\""));
        for variant in ["Started", "Loaded", "Seek"] {
            assert!(expanded.contains(&format!("=> \"{variant}\"")));
        }
    }

    #[kithara::test(native)]
    fn a_generic_type_is_refused() {
        let input: DeriveInput = parse_quote! {
            struct Wrapper<T> {
                inner: T,
            }
        };

        let error = derive(&input).expect_err("the derive refuses a type parameter");

        assert!(error.to_string().contains("needs a concrete type"));
    }

    #[kithara::test(native)]
    fn a_lifetime_parameter_is_refused() {
        let input: DeriveInput = parse_quote! {
            struct Borrowed<'a> {
                inner: &'a str,
            }
        };

        let error = derive(&input).expect_err("the derive refuses a lifetime");

        assert!(error.to_string().contains("needs a concrete type"));
    }

    #[kithara::test(native)]
    fn a_const_parameter_is_refused() {
        let input: DeriveInput = parse_quote! {
            struct Fixed<const N: usize> {
                inner: [u8; N],
            }
        };

        let error = derive(&input).expect_err("the derive refuses a const parameter");

        assert!(error.to_string().contains("needs a concrete type"));
    }

    #[kithara::test(native)]
    fn a_union_is_refused() {
        let input: DeriveInput = parse_quote! {
            union Raw {
                bits: u64,
            }
        };

        let error = derive(&input).expect_err("the derive refuses a union");

        assert!(error.to_string().contains("needs a struct or enum"));
    }
}
