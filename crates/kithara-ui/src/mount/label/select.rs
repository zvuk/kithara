/// A labelled picker the document opens.
#[derive(kithara_derive::Control)]
#[control(size = skin.select.size)]
pub(crate) struct Select;

#[cfg(any(feature = "iced", feature = "masonry"))]
pub(crate) mod host {
    use bon::Builder;

    use crate::{
        atoms::design::select::{Select as Face, SelectData},
        hosts::controls::{Draws, Reading},
        ids::InternId,
        render::{ReadValue, Skin},
    };

    #[derive(Builder)]
    pub(crate) struct Select<'options> {
        pub(crate) options: &'options [InternId],
        pub(crate) label: InternId,
    }

    impl Select<'_> {
        pub(crate) fn default_label<'ui>(&self, ui: &'ui crate::compile::CompiledUi) -> &'ui str {
            let declared = ui.resolve(self.label);
            if declared.is_empty() {
                self.options.first().map_or("", |item| ui.resolve(*item))
            } else {
                declared
            }
        }
    }

    impl Draws for Select<'_> {
        type Painter = Face;

        /// A select shows the bound word, or the declared label, or the first
        /// option when that label is empty. The option list rides along so the
        /// box holds every option and the declared fallback label.
        fn data(&self, read: Reading<'_>) -> Option<SelectData> {
            let declared = read.ctx.ui.resolve(self.label);
            let label = match read.value {
                Some(ReadValue::Text(value)) => (*value).to_owned(),
                _ => self.default_label(read.ctx.ui).to_owned(),
            };
            let options = self
                .options
                .iter()
                .map(|item| read.ctx.ui.resolve(*item).to_owned())
                .chain(
                    (!self.options.is_empty() && !declared.is_empty()).then(|| declared.to_owned()),
                )
                .collect();
            Some(SelectData { label, options })
        }

        fn painter(&self, skin: &Skin) -> Face {
            Face::new(skin)
        }
    }

    #[cfg(test)]
    mod tests {
        use kithara_test_utils::kithara;

        use super::Select;
        use crate::{
            atoms::painter::ControlPainter,
            builtin,
            compile::{CompiledNode, compile},
            expand::{ControlSpec, ExpandedNode},
            hosts::controls::{Draws, Reading},
            registry::MapEndpoints,
            render::{Clock, Ctx, ReadValue, Reads},
            shaping::TextContext,
            source::{MemResolver, UiConfig},
            view,
        };

        struct Silent;

        impl Reads for Silent {
            fn get(&self, _: &str) -> Option<ReadValue<'_>> {
                None
            }
        }

        #[kithara::test]
        fn declared_fallback_sets_a_stable_minimum_width_with_options() {
            let mut resolver = MemResolver::default();
            resolver.insert(
                "select.klayout.ron",
                r#"(schema: "kithara.layout", version: 1, id: "select",
                    root: Module(instance: "row", source: "select.kmodule.ron"))"#,
            );
            resolver.insert(
                "select.kmodule.ron",
                r#"(schema: "kithara.module", version: 1, id: "select",
                    root: Select(id: "picker", label: "Choose an audio output device",
                        options: ["A", "USB"]))"#,
            );
            let skin = builtin::skin();
            let ui = compile(
                "select.klayout.ron",
                &resolver,
                &MapEndpoints::default(),
                builtin::skin_doc(),
                builtin::text_doc(),
                &UiConfig::default(),
                &view::EMPTY,
            )
            .unwrap_or_else(|error| panic!("the select must compile: {error}"));
            let CompiledNode::Module { root, .. } = &ui.root else {
                panic!("the layout root must be a module");
            };
            let ExpandedNode::Control {
                spec: ControlSpec::Select { label, options },
                ..
            } = root.as_ref()
            else {
                panic!("the module root must be a select");
            };
            let select = Select::builder().label(*label).options(options).build();
            let painter = select.painter(skin);
            let mut text = TextContext::from(skin.text_resources.as_ref());
            let fallback = ui.resolve(*label);
            let width = painter.width(&mut text, [fallback]);
            assert!(width > painter.width(&mut text, ["A", "USB"]));

            for value in [
                None,
                Some(ReadValue::Text("A")),
                Some(ReadValue::Text("USB")),
            ] {
                let Some(data) = select.data(Reading {
                    skin,
                    scope: "",
                    ctx: Ctx::new(
                        &ui,
                        &Silent,
                        &view::EMPTY,
                        skin.document(),
                        Clock::default(),
                    ),
                    value: value.as_ref(),
                }) else {
                    panic!("a select must have data");
                };
                let shown = match value {
                    Some(ReadValue::Text(value)) => value,
                    _ => fallback,
                };
                assert_eq!(data.label, shown);
                assert_eq!(painter.measure(&mut text, &data).width, width);
            }
        }
    }
}
