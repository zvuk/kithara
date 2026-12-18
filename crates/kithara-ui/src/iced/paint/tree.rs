use crate::{
    atoms::{scroll_thumb::ThumbUse, tree::Tree},
    draw::{DrawList, DrawListBuilder, Rect},
    shaping::TextContext,
};

impl Tree {
    pub(crate) fn row_commands(
        &self,
        text: &mut TextContext,
        viewport: Rect,
        offset: f32,
        hovered: Option<usize>,
        thumb: ThumbUse,
    ) -> DrawList {
        let mut list = DrawListBuilder::default();
        self.paint_rows(&mut list, text, viewport, offset, hovered, thumb);
        list.finish()
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;
    use crate::{
        builtin,
        draw::{DrawCmd, Geom},
        module::IconName,
        render::TreeRow,
    };

    fn rows() -> [TreeRow<'static>; 3] {
        [
            TreeRow {
                depth: 0,
                label: "First",
                icon: IconName::Folder,
                count: None,
                expanded: Some(true),
                page: false,
                selected: false,
                muted: false,
            },
            TreeRow {
                depth: 1,
                label: "Second",
                icon: IconName::Playlist,
                count: Some(2),
                expanded: None,
                page: false,
                selected: true,
                muted: false,
            },
            TreeRow {
                depth: 1,
                label: "Third",
                icon: IconName::Zvuk,
                count: None,
                expanded: None,
                page: false,
                selected: false,
                muted: true,
            },
        ]
    }

    fn commands(offset: f32, viewport: Rect) -> DrawList {
        let skin = builtin::skin();
        let picture = Tree::new(&rows(), None, skin);
        let mut text = TextContext::from(skin.text_resources.as_ref());
        picture.row_commands(&mut text, viewport, offset, None, ThumbUse::default())
    }

    fn shapes(list: &DrawList, into: &mut Vec<Geom>) {
        for command in list.commands() {
            match command {
                DrawCmd::Clip { list, .. } => shapes(list, into),
                DrawCmd::Fill { geom, .. } | DrawCmd::Stroke { geom, .. } => {
                    into.push(geom.clone());
                }
                _ => {}
            }
        }
    }

    #[kithara::test]
    fn the_zvuk_row_draws_the_zvuk_mark() {
        let viewport = Rect {
            h: 96.0,
            w: 180.0,
            x: 0.0,
            y: 0.0,
        };
        let mut drawn = Vec::new();
        shapes(&commands(0.0, viewport), &mut drawn);

        let outlines = drawn.iter().filter(|geom| geom.is_outline()).count();
        let arcs = drawn
            .iter()
            .filter(|geom| matches!(geom, Geom::Arc { .. }))
            .count();
        assert_eq!((outlines, arcs), (1, 0));
    }

    #[kithara::test]
    fn scrolled_rows_are_nested_under_the_viewport_clip() {
        let skin = builtin::skin();
        let viewport = Rect {
            h: 48.0,
            w: 180.0,
            x: 0.0,
            y: 0.0,
        };
        let list = commands(skin.tree.row_height / 2.0, viewport);
        let Some(DrawCmd::Clip { region, list }) = list.commands().first() else {
            panic!("the retained tree must start with its scoped viewport clip");
        };

        assert_eq!(*region, viewport);
        assert!(list.commands().iter().any(|command| {
            matches!(
                command,
                DrawCmd::Fill {
                    geom: Geom::Rect(Rect { y, .. }),
                    ..
                } if *y < viewport.y
            )
        }));
    }

    #[kithara::test]
    fn offset_changes_the_retained_row_positions() {
        let viewport = Rect {
            h: 48.0,
            w: 180.0,
            x: 0.0,
            y: 0.0,
        };

        assert_ne!(
            commands(0.0, viewport),
            commands(builtin::skin().tree.row_height, viewport)
        );
    }

    #[kithara::test]
    fn rows_fully_outside_the_viewport_are_not_retained() {
        let viewport = Rect {
            h: builtin::skin().tree.row_height,
            w: 180.0,
            x: 0.0,
            y: 0.0,
        };
        let list = commands(0.0, viewport);
        let Some(DrawCmd::Clip { list, .. }) = list.commands().first() else {
            panic!("the tree painter must retain a clip");
        };

        assert!(list.commands().iter().all(|command| {
            !matches!(
                command,
                DrawCmd::Text { content, .. } if content == "Second" || content == "Third"
            )
        }));
    }

    #[kithara::test]
    fn content_past_the_bottom_is_scoped_by_the_viewport_clip() {
        let skin = builtin::skin();
        let viewport = Rect {
            h: skin.tree.row_height * 1.5,
            w: 180.0,
            x: 0.0,
            y: 0.0,
        };
        let list = commands(0.0, viewport);
        let Some(DrawCmd::Clip { region, list }) = list.commands().first() else {
            panic!("overflowing Tree rows must remain inside a viewport clip");
        };

        assert_eq!(*region, viewport);
        assert!(list.commands().iter().any(|command| {
            matches!(command, DrawCmd::Text { content, .. } if content == "Second")
        }));
    }

    fn thumb_commands(viewport: Rect, thumb: ThumbUse) -> DrawList {
        let skin = builtin::skin();
        let picture = Tree::new(&rows(), None, skin);
        let mut text = TextContext::from(skin.text_resources.as_ref());
        picture.row_commands(&mut text, viewport, 0.0, None, thumb)
    }

    fn overflowing() -> Rect {
        Rect {
            h: builtin::skin().tree.row_height * 1.5,
            w: 180.0,
            x: 0.0,
            y: 0.0,
        }
    }

    fn thumbs(list: &DrawList) -> usize {
        list.commands()
            .iter()
            .filter(|command| matches!(command, DrawCmd::Fill { .. }))
            .count()
    }

    #[kithara::test]
    fn scroll_thumb_follows_the_pointer_and_leaves_rows_where_they_were() {
        let away = thumb_commands(overflowing(), ThumbUse::default());
        let over = thumb_commands(
            overflowing(),
            ThumbUse {
                over: true,
                ..ThumbUse::default()
            },
        );

        assert_eq!(thumbs(&away), 0);
        assert_eq!(thumbs(&over), 1);
        assert_eq!(away.commands().first(), over.commands().first());
    }

    #[kithara::test]
    fn scroll_thumb_is_absent_when_the_rows_fit() {
        let viewport = Rect {
            h: 400.0,
            ..overflowing()
        };
        let over = thumb_commands(
            viewport,
            ThumbUse {
                over: true,
                ..ThumbUse::default()
            },
        );

        assert_eq!(thumbs(&over), 0);
    }
}
