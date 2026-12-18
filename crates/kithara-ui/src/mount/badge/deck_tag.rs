/// The square in a deck's hue and the deck's letter.
#[derive(kithara_derive::Control)]
#[control(size = skin.deck_tag.size)]
pub(crate) struct DeckTag;

#[cfg(any(feature = "iced", feature = "masonry"))]
pub(crate) mod host {
    use bon::Builder;

    use crate::{
        atoms::deck_tag::{DeckTag as Face, DeckTagData},
        expand::Binding,
        hosts::controls::{Draws, Reading},
        module::Deck,
        render::Skin,
    };

    #[derive(Builder)]
    pub(crate) struct DeckTag<'a> {
        pub(crate) deck: Deck,
        pub(crate) master: Option<&'a Binding>,
        pub(crate) active: Option<&'a Binding>,
    }

    impl Draws for DeckTag<'_> {
        type Painter = Face;

        fn data(&self, read: Reading<'_>) -> Option<DeckTagData> {
            Some(DeckTagData {
                master: read.ctx.flag(self.master),
                active: self
                    .active
                    .is_none_or(|binding| read.ctx.flag(Some(binding))),
            })
        }

        fn painter(&self, skin: &Skin) -> Face {
            Face::new(self.deck, skin)
        }
    }

    #[cfg(test)]
    mod tests {
        use kithara_test_utils::kithara;

        use super::DeckTag;
        use crate::{
            atoms::deck_tag::DeckTagData,
            builtin,
            compile::{CompiledNode, compile},
            expand::{ControlSpec, ExpandedNode},
            hosts::controls::{Draws, Reading},
            registry::{EndpointCategory, EndpointDesc, MapEndpoints, ValueKind},
            render::{Clock, Ctx, ReadValue, Reads},
            source::{MemResolver, UiConfig},
            view,
        };

        struct Flags<'a>(&'a [(&'a str, bool)]);

        impl Reads for Flags<'_> {
            fn get(&self, endpoint: &str) -> Option<ReadValue<'_>> {
                self.0
                    .iter()
                    .find(|(name, _)| *name == endpoint)
                    .map(|(_, on)| ReadValue::Bool(*on))
            }
        }

        #[kithara::test]
        fn master_and_active_are_read_from_different_endpoints() {
            let mut resolver = MemResolver::default();
            resolver.insert(
                "flags.klayout.ron",
                r#"(schema: "kithara.layout", version: 1, id: "flags",
                    root: Module(instance: "flags", source: "flags.kmodule.ron"))"#,
            );
            resolver.insert(
                "flags.kmodule.ron",
                r#"(schema: "kithara.module", version: 1, id: "flags",
                    root: DeckTag(
                        id: "tag",
                        deck: a,
                        master: Telemetry(id: "tag.master"),
                        active: Telemetry(id: "tag.active"),
                    ))"#,
            );
            let mut registry = MapEndpoints::default();
            for id in ["tag.master", "tag.active"] {
                registry.insert(
                    EndpointCategory::Telemetry,
                    id,
                    EndpointDesc::new(ValueKind::Bool),
                );
            }
            let ui = compile(
                "flags.klayout.ron",
                &resolver,
                &registry,
                builtin::skin_doc(),
                builtin::text_doc(),
                &UiConfig::default(),
                &view::EMPTY,
            )
            .unwrap_or_else(|error| panic!("the tag must compile: {error}"));
            let CompiledNode::Module { root, .. } = &ui.root else {
                panic!("the layout root is a module");
            };
            let ExpandedNode::Control {
                spec:
                    ControlSpec::DeckTag {
                        deck,
                        master,
                        active,
                    },
                ..
            } = root.as_ref()
            else {
                panic!("the module root is a deck tag");
            };
            let tag = DeckTag::builder()
                .deck(*deck)
                .maybe_master(master.as_ref())
                .maybe_active(active.as_ref())
                .build();
            let reads = Flags(&[("tag.master", true), ("tag.active", false)]);
            let ctx = Ctx::new(
                &ui,
                &reads,
                &view::EMPTY,
                builtin::skin_doc(),
                Clock::default(),
            );
            let Some(data) = tag.data(Reading {
                ctx,
                scope: "",
                skin: builtin::skin(),
                value: None,
            }) else {
                panic!("a deck tag always has data");
            };

            assert_eq!(
                data,
                DeckTagData {
                    master: true,
                    active: false,
                }
            );
        }
    }
}
