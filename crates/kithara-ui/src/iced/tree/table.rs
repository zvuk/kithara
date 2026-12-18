use std::{cell::Cell, rc::Rc};

use iced::advanced::{layout::Layout, mouse};

use crate::{
    atoms::table::{
        ColumnLayout, TableMetrics, column_resizable, table_divider_hit, table_dividers,
        table_row_at,
    },
    draw::Rect,
    engine::{Engine, Target},
    hosts::hosted::{TableFrameView, TablePlan, append_table_frame_targets},
    interact::Hit,
    module::TableFrame,
    skin::TableSkin,
};

pub(super) struct TableHost {
    skin: TableSkin,
    frame: TableFrame,
    columns: Vec<ColumnLayout>,
    row_count: usize,
    viewport_width: Rc<Cell<f32>>,
}

impl TableHost {
    pub(super) fn new(
        columns: Vec<ColumnLayout>,
        row_count: usize,
        table: TableMetrics<'_>,
        viewport_width: Rc<Cell<f32>>,
    ) -> Self {
        Self {
            columns,
            row_count,
            skin: *table.skin,
            frame: table.frame,
            viewport_width,
        }
    }

    /// Appends the table's targets, with a target for each pressable cell of
    /// `plan` under the cursor.
    pub(super) fn append_targets<'a>(
        &self,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        engine: Option<&Engine>,
        plan: &'a TablePlan<()>,
        targets: &mut Vec<Target<'a>>,
    ) {
        let bounds: Rect = layout.bounds().into();
        self.viewport_width.set(bounds.w);
        let table = TableMetrics {
            skin: &self.skin,
            frame: self.frame,
        };
        let point = cursor.position().map(Into::into);
        let frame = plan.frame_paths();
        let horizontal = engine
            .and_then(|engine| engine.scroll_offset(frame.horizontal))
            .unwrap_or(0.0);
        let vertical = engine
            .and_then(|engine| engine.scroll_offset(frame.path))
            .unwrap_or(0.0);
        let hovered = table_row_at(
            point,
            bounds,
            &self.columns,
            self.row_count,
            horizontal,
            vertical,
            table,
        );
        append_table_frame_targets(
            frame,
            TableFrameView {
                bounds,
                columns: &self.columns,
                horizontal,
                hovered,
                metrics: table,
                point,
                row_count: self.row_count,
                vertical,
            },
            targets,
        );
        plan.append_action_targets(
            bounds,
            point,
            &self.columns,
            (horizontal, vertical),
            targets,
        );
        let dividers = table_dividers(bounds, &self.columns, horizontal, table);
        for (index, column) in self.columns.iter().enumerate() {
            if !column_resizable(&self.columns, index) {
                continue;
            }
            let path = plan.divider_path(&column.column);
            let hit = table_divider_hit(
                bounds,
                &dividers,
                column.column.id(),
                engine.is_some_and(|engine| engine.captures(path)),
            );
            if let Some(hit) = hit {
                targets.push(Target::new(path, Hit::new(point, hit)));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use iced::{
        Point, Size,
        advanced::layout::{Layout, Node},
        mouse::Cursor,
    };
    use kithara_platform::time::Instant;
    use kithara_test_utils::kithara;

    use super::*;
    use crate::{
        atoms::table::face::TableFace,
        builtin,
        draw::Pt,
        engine::Descriptor,
        interact::{Input, PointerPhase, mouse as mouse_input},
        module::{TableColumn, TableColumnStyle},
    };

    fn pointer_input(phase: PointerPhase, at: Option<Pt>) -> Input<'static> {
        Input::Pointer(mouse_input(phase, at))
    }

    /// The engine state the table publishes for its resizable dividers.
    fn divider_descriptors(columns: &[ColumnLayout]) -> Vec<Descriptor> {
        columns
            .iter()
            .enumerate()
            .filter(|(index, _)| column_resizable(columns, *index))
            .map(|(index, column)| {
                Descriptor::column_divider(
                    format!("library/tracks/width/{}", column.column.id()),
                    column.width,
                    crate::atoms::table::column_resize_track(
                        columns,
                        index,
                        0.0,
                        TableMetrics {
                            skin: &builtin::skin_doc().table,
                            frame: TableFrame::new(0.0, 0.0, true),
                        },
                    ),
                )
            })
            .collect()
    }

    fn divider_columns(index_width: f32) -> Vec<ColumnLayout> {
        vec![
            ColumnLayout {
                resizable: true,
                column: TableColumn::new("index", "#", TableColumnStyle::Index, 28.0, false),
                width: index_width,
            },
            ColumnLayout {
                resizable: true,
                column: TableColumn::new("name", "NAME", TableColumnStyle::Primary, 180.0, true),
                width: 180.0,
            },
            ColumnLayout {
                resizable: true,
                column: TableColumn::new(
                    "detail",
                    "DETAIL",
                    TableColumnStyle::Secondary,
                    200.0,
                    false,
                ),
                width: 200.0,
            },
            ColumnLayout {
                resizable: true,
                column: TableColumn::new(
                    "action",
                    "ACTION",
                    TableColumnStyle::Transition,
                    130.0,
                    false,
                ),
                width: 130.0,
            },
        ]
    }

    fn table_plan(columns: Vec<ColumnLayout>) -> TablePlan<()> {
        TablePlan::new(
            "library/tracks",
            TableFace::new(
                Vec::new(),
                columns,
                builtin::skin(),
                TableFrame::new(0.0, 0.0, true),
            ),
        )
    }

    #[kithara::test]
    fn hosted_dividers_clip_partial_hits_and_omit_offscreen_hits() {
        let columns = divider_columns(98.0);
        let plan = table_plan(columns.clone());
        let host = TableHost::new(
            columns,
            8,
            TableMetrics {
                skin: &builtin::skin_doc().table,
                frame: TableFrame::new(0.0, 0.0, true),
            },
            Rc::new(Cell::new(0.0)),
        );
        let node = Node::new(Size::new(100.0, 120.0));
        let mut targets = Vec::new();
        host.append_targets(
            Layout::new(&node),
            Cursor::Unavailable,
            None,
            &plan,
            &mut targets,
        );

        let divider = targets
            .iter()
            .find(|target| target.path == "library/tracks/width/index")
            .expect("the partially visible index divider must remain hittable");
        assert_eq!(divider.hit.area().x, 94.5);
        assert_eq!(divider.hit.area().w, 5.5);
        assert!(
            targets
                .iter()
                .all(|target| target.path != "library/tracks/width/artist")
        );
    }

    #[kithara::test]
    fn captured_divider_keeps_a_release_watcher_after_resize_moves_it_offscreen() {
        let path = "library/tracks/width/index";
        let node = Node::new(Size::new(100.0, 120.0));
        let columns = divider_columns(98.0);
        let plan = table_plan(columns.clone());
        let host = TableHost::new(
            columns,
            8,
            TableMetrics {
                skin: &builtin::skin_doc().table,
                frame: TableFrame::new(0.0, 0.0, true),
            },
            Rc::new(Cell::new(0.0)),
        );
        let mut engine = Engine::default();
        engine.reconcile(divider_descriptors(&divider_columns(98.0)));
        let mut targets = Vec::new();
        host.append_targets(
            Layout::new(&node),
            Cursor::Available(Point::new(96.0, 11.0)),
            Some(&engine),
            &plan,
            &mut targets,
        );
        let now = Instant::now();
        let _ = engine.handle(pointer_input(PointerPhase::Down, None), &targets, now);
        assert!(engine.captures(path));
        let moved = engine.handle(
            pointer_input(PointerPhase::Move, Some(Pt { x: 350.0, y: 11.0 })),
            &targets,
            now,
        );
        assert!(moved.is_some(), "the resize must publish its wider value");

        let resized_columns = divider_columns(300.0);
        let resized_plan = table_plan(resized_columns.clone());
        let resized = TableHost::new(
            resized_columns,
            8,
            TableMetrics {
                skin: &builtin::skin_doc().table,
                frame: TableFrame::new(0.0, 0.0, true),
            },
            Rc::new(Cell::new(0.0)),
        );
        engine.reconcile(divider_descriptors(&divider_columns(300.0)));
        let mut release_targets = Vec::new();
        resized.append_targets(
            Layout::new(&node),
            Cursor::Unavailable,
            Some(&engine),
            &resized_plan,
            &mut release_targets,
        );
        let watcher = release_targets
            .iter()
            .find(|target| target.path == path)
            .expect("an active offscreen divider must retain a release watcher");
        assert_eq!((watcher.hit.area().w, watcher.hit.area().h), (0.0, 0.0));

        let _ = engine.handle(pointer_input(PointerPhase::Up, None), &release_targets, now);
        assert!(!engine.captures_pointer());
    }
}
