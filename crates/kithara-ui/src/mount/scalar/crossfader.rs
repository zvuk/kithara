/// A horizontal fader centred on its midpoint.
#[derive(kithara_derive::Control)]
#[control(size = skin.crossfader.size)]
pub(crate) struct Crossfader;

#[cfg(any(feature = "iced", feature = "masonry"))]
pub(crate) mod host {
    use bon::Builder;
    use num_traits::cast::AsPrimitive;

    use crate::{
        atoms::{
            deck_tag::DeckTagData,
            design::crossfader::{Crossfader as Face, Drawn},
        },
        expand::Binding,
        hosts::controls::{Drag, Draws, Grip, Reading},
        interact::{CursorShape, recognizers::Track},
        module::Deck,
        render::{ReadValue, Skin},
    };

    #[derive(Builder)]
    pub(crate) struct Crossfader<'a> {
        pub(crate) ticks: bool,
        pub(crate) left: Option<Side<'a>>,
        pub(crate) right: Option<Side<'a>>,
    }

    /// One side as a host mounts it.
    pub(crate) struct Side<'a> {
        pub(crate) deck: Deck,
        pub(crate) master: Option<&'a Binding>,
        pub(crate) active: Option<&'a Binding>,
    }

    impl Side<'_> {
        pub(crate) fn data(&self, read: &Reading<'_>) -> DeckTagData {
            DeckTagData {
                master: read.ctx.flag(self.master),
                active: self
                    .active
                    .is_none_or(|binding| read.ctx.flag(Some(binding))),
            }
        }
    }

    impl Draws for Crossfader<'_> {
        type Painter = Face;

        /// A crossfader is the fraction it sits at, so one whose endpoint has
        /// not reported a fraction draws nothing rather than a rail centred on
        /// a guess.
        fn data(&self, read: Reading<'_>) -> Option<Drawn> {
            let Some(ReadValue::Scalar(value)) = read.value else {
                return None;
            };
            Some(Drawn {
                value: value.clamp(0.0, 1.0).as_(),
                left: self.left.as_ref().map(|side| side.data(&read)),
                right: self.right.as_ref().map(|side| side.data(&read)),
            })
        }

        /// The hand points at a position on the rail rather than walking the
        /// value, so the press seeks straight there.
        fn grip(&self, _skin: &Skin, _data: &Drawn) -> Grip {
            Grip::Drag(
                Drag::builder()
                    .cursor(CursorShape::ResizeH)
                    .track(Track::AbsoluteHorizontal)
                    .build(),
            )
        }

        fn painter(&self, skin: &Skin) -> Face {
            Face::new(
                self.ticks,
                self.left.as_ref().map(|side| side.deck),
                self.right.as_ref().map(|side| side.deck),
                skin,
            )
        }
    }

    #[cfg(test)]
    mod tests {
        use kithara_test_utils::kithara;

        use super::{Crossfader, Side};
        use crate::{
            atoms::deck_tag::DeckTagData,
            builtin,
            compile::{CompiledNode, compile},
            expand::{ControlSpec, ExpandedNode},
            hosts::controls::{Draws, Reading},
            module::Deck,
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

        fn compile_module(body: &str, endpoints: &[&str]) -> crate::compile::CompiledUi {
            let mut resolver = MemResolver::default();
            resolver.insert(
                "flags.klayout.ron",
                r#"(schema: "kithara.layout", version: 1, id: "flags",
                    root: Module(instance: "flags", source: "flags.kmodule.ron"))"#,
            );
            resolver.insert(
                "flags.kmodule.ron",
                &format!(r#"(schema: "kithara.module", version: 1, id: "flags", root: {body})"#),
            );
            let mut registry = MapEndpoints::default();
            for id in endpoints {
                registry.insert(
                    EndpointCategory::Telemetry,
                    id,
                    EndpointDesc::new(ValueKind::Bool),
                );
            }
            compile(
                "flags.klayout.ron",
                &resolver,
                &registry,
                builtin::skin_doc(),
                builtin::text_doc(),
                &UiConfig::default(),
                &view::EMPTY,
            )
            .unwrap_or_else(|error| panic!("the flags module must compile: {error}"))
        }

        #[kithara::test]
        fn the_sides_read_their_flags_independently() {
            let ui = compile_module(
                r#"Crossfader(
                    id: "xfade",
                    left: Some((
                        deck: a,
                        master: Telemetry(id: "left.master"),
                        active: Telemetry(id: "left.active"),
                    )),
                    right: Some((
                        deck: b,
                        master: Telemetry(id: "right.master"),
                        active: Telemetry(id: "right.active"),
                    )),
                )"#,
                &["left.master", "left.active", "right.master", "right.active"],
            );
            let CompiledNode::Module { root, .. } = &ui.root else {
                panic!("the layout root is a module");
            };
            let ExpandedNode::Control {
                spec: ControlSpec::Crossfader { left, right, .. },
                ..
            } = root.as_ref()
            else {
                panic!("the module root is a crossfader");
            };
            let Some(left) = left else {
                panic!("the left side is declared");
            };
            let Some(right) = right else {
                panic!("the right side is declared");
            };
            let fader = Crossfader::builder()
                .ticks(false)
                .left(Side {
                    deck: left.deck,
                    master: left.master.as_ref(),
                    active: left.active.as_ref(),
                })
                .right(Side {
                    deck: right.deck,
                    master: right.master.as_ref(),
                    active: right.active.as_ref(),
                })
                .build();
            let reads = Flags(&[
                ("left.master", false),
                ("left.active", true),
                ("right.master", true),
                ("right.active", false),
            ]);
            let skin = builtin::skin();
            let ctx = Ctx::new(
                &ui,
                &reads,
                &view::EMPTY,
                builtin::skin_doc(),
                Clock::default(),
            );
            let value = ReadValue::Scalar(0.4);
            let Some(data) = fader.data(Reading {
                ctx,
                scope: "",
                skin,
                value: Some(&value),
            }) else {
                panic!("a scalar reading draws the crossfader");
            };
            let bare = Side {
                deck: Deck::A,
                master: None,
                active: None,
            };

            assert_eq!(
                data.left,
                Some(DeckTagData {
                    master: false,
                    active: true,
                })
            );
            assert_eq!(
                data.right,
                Some(DeckTagData {
                    master: true,
                    active: false,
                })
            );
            assert_eq!(
                bare.data(&Reading {
                    ctx,
                    scope: "",
                    skin,
                    value: Some(&value),
                }),
                DeckTagData {
                    master: false,
                    active: true,
                }
            );
        }
    }
}
