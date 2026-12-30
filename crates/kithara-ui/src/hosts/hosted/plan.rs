use std::{
    cell::{Cell, Ref, RefCell},
    ops::Range,
    rc::Rc,
};

use num_traits::cast::AsPrimitive;

use super::interaction::{CurvePlan, PressArt};
use crate::{
    atoms::{
        bar::context::Context,
        table::{
            ColumnLayout, TableCell, TableMetrics, TableRowData, column_layouts, column_resizable,
            column_resize_track, empty_bounds, face::TableFace, table_body, table_content_height,
            table_overflows, table_visible_row_rect,
        },
        text_input::text_input_layout,
        tree::Tree,
        wave::zoom_math::{window_bounds, zoom_for_wheel},
    },
    draw::{Pt, Rect},
    engine::{Descriptor, KnobInput, Presses, ScrollConfig, Target},
    expand::{Binding, ControlSpec, drop_path},
    hosts::{hosted::SearchPlan, model::derived, picker::picker_selected_index},
    ids::InternId,
    interact::{CursorShape, Hit, Hover, PressPolicy, ScrollAxis, recognizers::WheelStep},
    module::{FaderStyle, TableColumn, WaveStyle},
    mount::{
        panel::{table::host::Table as TableControl, tree::host::Tree as TreeControl},
        scalar::knob::host::sample,
    },
    render::{ReadValue, Skin, TableRow, TreeRow, Zoom, document::Ctx},
    shaping::TextContext,
};

#[derive(Clone, Copy)]
pub(crate) struct Resolving<'a> {
    pub(crate) skin: &'a Skin,
    pub(crate) ctx: Ctx<'a, 'a>,
}

pub(crate) trait HostedState: Clone {
    type Search: Clone + Default;
    type Table: Clone + Default;
    type Tree: Clone + Default;

    fn bind_search(state: &Self::Search, read: Option<&Binding>, cx: Resolving<'_>);

    fn bind_table(
        state: &Self::Table,
        table: &TableControl<'_>,
        read: Option<&Binding>,
        cx: Resolving<'_>,
    );

    fn bind_tree(
        state: &Self::Tree,
        tree: &TreeControl<'_>,
        read: Option<&Binding>,
        cx: Resolving<'_>,
    );
}

#[derive(Clone)]
pub(crate) enum HostedControlPlan<S: HostedState> {
    Native {
        path: String,
    },
    Activation {
        path: String,
        art: Option<Box<PressArt>>,
        policy: Option<PressPolicy>,
        presses: Presses,
    },
    /// A box that reports the pointer crossing into and out of it.
    ///
    /// This is what a document's `drop:` amounts to: the module never takes the
    /// pointer, it only says when a hand carrying something is over it.
    Crossing {
        path: String,
    },
    Segmented {
        path: String,
        item_count: usize,
    },
    Picker {
        path: String,
        /// The words the menu offers, in the order it offers them. The count
        /// alone answers hit-testing; the words are what the open menu draws,
        /// and the host that raises it has no other source for them.
        items: Vec<String>,
        item_height: f32,
        selected: Option<usize>,
        /// Where the strip put its closed face, as an offset from the strip's
        /// own corner. Both hosts hit-test and anchor the menu against the box
        /// the painter drew, rather than measuring the same parts again.
        face: Rect,
    },
    Search(Box<SearchPlan<S>>),
    Tree(Box<TreePlan<S>>),
    Table(Box<TablePlan<S>>),
    Fader {
        path: String,
        style: FaderStyle,
        labelled: bool,
        drag_step: Option<f64>,
        wheel: Option<WheelStep>,
        curve: Option<Box<CurvePlan>>,
        metrics: crate::skin::FaderSkin,
    },
    Crossfader {
        path: String,
    },
    Knob(KnobPlan),
    StereoMeter {
        path: String,
    },
    VerticalVu {
        path: String,
    },
    Wave {
        path: String,
    },
    HeroWave {
        path: String,
        scope: String,
        zoom: Option<Binding>,
        window: Cell<HeroWindow>,
    },
}

/// A retained knob reads its current value and availability before input.
#[derive(Clone)]
pub(crate) struct KnobPlan {
    path: String,
    disabled: Option<Binding>,
    read: Option<Binding>,
    inert: Cell<bool>,
    input: Cell<KnobInput>,
}

impl KnobPlan {
    fn reread(&self, ctx: Ctx<'_, '_>) -> bool {
        let read = self.read.as_ref().and_then(|binding| ctx.read(binding));
        let current = sample(read.as_ref());
        if let Some(current) = current {
            self.input.set(KnobInput {
                current,
                ..self.input.get()
            });
        }
        let inert = current.is_none() || ctx.flag(self.disabled.as_ref());
        self.inert.replace(inert) != inert
    }
}

/// The stretch of a track a hero wave is showing, which is what a hand on it is
/// measured against.
///
/// It moves with the playhead and zoom, so it is live deck state rather than
/// document state. Rebuilding hosts get a fresh value each frame. Retained
/// hosts re-read this in place so gestures match the visible window.
#[derive(Clone, Copy, Default)]
pub(crate) struct HeroWindow {
    scale: Zoom,
    end: f32,
    progress: f32,
    start: f32,
    wheel_non_positive: f32,
    wheel_positive: f32,
}

impl HeroWindow {
    fn descriptor(self, path: String) -> Descriptor {
        Descriptor::hero_wave(
            path,
            self.scale.into(),
            self.progress,
            self.visible(),
            self.wheel_positive,
            self.wheel_non_positive,
        )
    }

    fn read(scope: &str, zoom: Option<&Binding>, ctx: Ctx<'_, '_>) -> Self {
        let progress = match ctx.get(&derived("deck.playback.position_normalized", scope)) {
            Some(ReadValue::Scalar(value)) => value.as_(),
            _ => 0.0,
        };
        let scale = ctx.wave_zoom(zoom);
        let visible = window_bounds(progress, scale);
        Self {
            scale,
            progress,
            start: visible.start,
            end: visible.end,
            wheel_positive: zoom_for_wheel(scale, 1.0).into(),
            wheel_non_positive: zoom_for_wheel(scale, 0.0).into(),
        }
    }

    fn visible(self) -> Range<f32> {
        self.start..self.end
    }
}

#[derive(Clone)]
pub(crate) struct TreePlan<S: HostedState> {
    pub(crate) path: String,
    pub(crate) picture: Rc<RefCell<Tree>>,
    pub(crate) search_path: Option<String>,
    pub(crate) toggle_path: Option<String>,
    pub(crate) state: S::Tree,
}

#[derive(Clone)]
pub(crate) struct TablePlan<S: HostedState> {
    divider_paths: DividerPaths,
    action_paths: Vec<(String, String)>,
    pub(crate) horizontal_path: String,
    pub(crate) path: String,
    pub(crate) row_target: String,
    pub(crate) viewport_width: Rc<Cell<f32>>,
    pub(crate) picture: Rc<RefCell<TableFace>>,
    pub(crate) state: S::Table,
}

#[derive(Clone, Copy)]
pub(crate) struct TableFramePaths<'a> {
    pub(crate) horizontal: &'a str,
    pub(crate) path: &'a str,
    pub(crate) rows: &'a str,
}

#[derive(Clone, Copy)]
pub(crate) struct TableFrameView<'a> {
    pub(crate) bounds: Rect,
    pub(crate) columns: &'a [ColumnLayout],
    pub(crate) horizontal: f32,
    pub(crate) hovered: Option<usize>,
    pub(crate) metrics: TableMetrics<'a>,
    pub(crate) point: Option<Pt>,
    pub(crate) row_count: usize,
    pub(crate) vertical: f32,
}

pub(crate) fn append_table_frame_targets<'a>(
    paths: TableFramePaths<'a>,
    view: TableFrameView<'_>,
    targets: &mut Vec<Target<'a>>,
) {
    if table_overflows(view.columns, view.bounds.w, view.metrics) {
        targets.push(Target::new(
            paths.horizontal,
            Hit::new(view.point, view.bounds),
        ));
    }
    targets.push(Target::new(
        paths.path,
        Hit::new(view.point, table_body(view.bounds, view.metrics)),
    ));
    let row = view.hovered.and_then(|index| {
        table_visible_row_rect(
            view.bounds,
            view.columns,
            view.row_count,
            index,
            view.horizontal,
            view.vertical,
            view.metrics,
        )
    });
    match (view.hovered, row) {
        (Some(index), Some(row)) => {
            targets.push(Target::item(paths.rows, Hit::new(view.point, row), index));
        }
        _ => targets.push(Target::new(
            paths.rows,
            Hit::new(view.point, empty_bounds(view.bounds)),
        )),
    }
}

#[cfg(feature = "iced")]
pub(crate) fn finite_scale(scale: f32) -> Option<f32> {
    (scale.is_finite() && scale > 0.0).then_some(scale)
}

#[derive(Clone)]
struct DividerPaths(Vec<(String, String)>);

impl DividerPaths {
    fn new(path: &str, columns: &[ColumnLayout]) -> Self {
        Self(
            columns
                .iter()
                .map(|column| {
                    (
                        column.column.id().to_owned(),
                        format!("{path}/width/{}", column.column.id()),
                    )
                })
                .collect(),
        )
    }

    fn get(&self, column: &TableColumn) -> &str {
        self.0
            .iter()
            .find(|(id, _)| id == column.id())
            .map(|(_, path)| path.as_str())
            .expect("BUG: every laid-out table column owns a divider path")
    }
}

impl<S: HostedState> HostedControlPlan<S> {
    pub(crate) fn append_descriptors(&self, descriptors: &mut Vec<Descriptor>) {
        match self {
            Self::Native { .. } => {}
            Self::Activation {
                path,
                presses,
                policy,
                art,
            } => {
                if art.as_ref().is_some_and(|a| a.inert.get()) {
                    return;
                }
                descriptors.push(Descriptor::Activation {
                    path: path.clone(),
                    press: crate::engine::model::Press::Activate(*presses),
                    policy: policy.clone(),
                });
            }
            Self::Crossing { path } => descriptors.push(Descriptor::crossing(path.clone())),
            Self::Segmented { path, item_count } => {
                descriptors.push(Descriptor::segmented(path.clone(), *item_count));
            }
            Self::Picker {
                path,
                items,
                selected,
                ..
            } => descriptors.push(Descriptor::picker(path.clone(), items.len(), *selected)),
            Self::Search(plan) => descriptors.push(plan.descriptor()),
            Self::Tree(plan) => plan.append_descriptors(descriptors),
            Self::Table(plan) => plan.append_descriptors(descriptors),
            Self::Fader {
                path,
                curve: Some(plan),
                ..
            } => {
                if let Some(current) = plan.current.get() {
                    descriptors.push(Descriptor::Fader {
                        path: path.clone(),
                        drag_step: None,
                        scalar: crate::interact::recognizers::Scalar::curved(
                            Hover::new(CursorShape::Grab),
                            plan.spec,
                            current,
                        ),
                    });
                }
            }
            Self::Fader {
                path,
                style,
                drag_step,
                wheel,
                ..
            } => descriptors.push(Descriptor::fader(
                path.clone(),
                Hover::new(match style {
                    FaderStyle::Default => CursorShape::Grab,
                    FaderStyle::Volume => CursorShape::ResizeH,
                }),
                *drag_step,
                *wheel,
            )),
            Self::Crossfader { path } => {
                descriptors.push(Descriptor::crossfader(path.clone()));
            }
            Self::Knob(plan) => descriptors.extend(
                (!plan.inert.get()).then(|| Descriptor::knob(plan.path.clone(), plan.input.get())),
            ),
            Self::StereoMeter { path } => {
                descriptors.push(Descriptor::stereo_meter(path.clone()));
            }
            Self::VerticalVu { path } => {
                descriptors.push(Descriptor::vertical_vu(path.clone()));
            }
            Self::Wave { path } => descriptors.push(Descriptor::wave(path.clone())),
            Self::HeroWave { path, window, .. } => {
                descriptors.push(window.get().descriptor(path.clone()));
            }
        }
    }

    /// What a module's `drop:` amounts to, wherever it is mounted.
    ///
    /// Both hosts ask here instead of each spelling out the path and the
    /// gesture again, so a document that takes drops means one thing.
    pub(crate) fn crossing(instance: &str) -> Self {
        Self::Crossing {
            path: drop_path(instance),
        }
    }

    pub(crate) fn native(path: &str) -> Self {
        Self::Native { path: path.into() }
    }

    pub(crate) fn path(&self) -> &str {
        match self {
            Self::Native { path }
            | Self::Activation { path, .. }
            | Self::Crossing { path }
            | Self::Segmented { path, .. }
            | Self::Picker { path, .. }
            | Self::Fader { path, .. }
            | Self::Crossfader { path }
            | Self::StereoMeter { path }
            | Self::VerticalVu { path }
            | Self::Wave { path }
            | Self::HeroWave { path, .. } => path,
            Self::Knob(plan) => &plan.path,
            Self::Search(plan) => &plan.path,
            Self::Tree(plan) => &plan.path,
            Self::Table(plan) => &plan.path,
        }
    }

    /// Refresh the gesture inputs and report eligibility changes.
    pub(crate) fn reread(&self, ctx: Ctx<'_, '_>) -> bool {
        match self {
            Self::HeroWave {
                scope,
                zoom,
                window,
                ..
            } => {
                window.set(HeroWindow::read(scope, zoom.as_ref(), ctx));
                false
            }
            Self::Activation { art: Some(art), .. } => {
                let disabled = ctx.flag(art.disabled.as_ref());
                if disabled {
                    art.pressed.set(false);
                }
                art.inert.replace(disabled) != disabled
            }
            Self::Fader {
                curve: Some(plan), ..
            } => {
                let value =
                    CurvePlan::sample(plan.read.as_ref().and_then(|binding| ctx.read(binding)));
                plan.current.replace(value) != value
            }
            Self::Knob(plan) => plan.reread(ctx),
            _ => false,
        }
    }

    pub(crate) fn resolved(
        path: &str,
        spec: &ControlSpec,
        value: Option<ReadValue<'_>>,
        read: Option<&Binding>,
        scope: &str,
        cx: Resolving<'_>,
    ) -> Option<Self> {
        let Resolving { ctx, skin } = cx;
        let skin = skin.at(path);
        match (spec, value) {
            (ControlSpec::Search, value) => {
                let query = match value {
                    Some(ReadValue::Text(query)) => query,
                    _ => "",
                };
                let plan = SearchPlan::new(path, query, read, Resolving { skin, ctx });
                Some(Self::Search(Box::new(plan)))
            }
            (ControlSpec::Button { .. } | ControlSpec::SettingsButton, _)
            | (ControlSpec::Chip { .. }, _)
            | (
                ControlSpec::Checkbox
                | ControlSpec::NavItem { .. }
                | ControlSpec::TabLarge { .. }
                | ControlSpec::Toggle,
                Some(ReadValue::Bool(_)),
            ) => Some(Self::Activation {
                path: path.to_owned(),
                art: None,
                policy: None,
                presses: Presses {
                    keys: spec.takes_focus(),
                    ..Presses::default()
                },
            }),
            (ControlSpec::Segmented { items }, Some(ReadValue::Scalar(_))) if !items.is_empty() => {
                Some(Self::Segmented {
                    path: path.to_owned(),
                    item_count: items.len(),
                })
            }
            (ControlSpec::ContextBar { scope_items, scope }, Some(ReadValue::Text(_)))
                if !scope_items.is_empty() =>
            {
                Some(context_bar_plan(
                    path,
                    scope_items,
                    scope.as_ref(),
                    ctx,
                    skin,
                ))
            }
            (
                ControlSpec::Tree {
                    query,
                    search,
                    toggle,
                },
                value,
            ) => {
                let rows = match value {
                    Some(ReadValue::Tree(rows)) => rows,
                    _ => &[],
                };
                let tree = TreeControl {
                    query: query.as_ref(),
                    search: *search,
                    toggle: *toggle,
                };
                Some(Self::Tree(Box::new(tree_plan(path, &tree, read, rows, cx))))
            }
            (
                ControlSpec::Table {
                    columns,
                    columns_state,
                    status,
                    frame,
                    width,
                },
                value,
            ) => {
                let table = TableControl {
                    columns,
                    columns_state: columns_state.as_ref(),
                    status: status.as_ref(),
                    frame: *frame,
                    width: width.as_ref(),
                };
                let rows = match value {
                    Some(ReadValue::Table(rows)) => rows,
                    _ => &[],
                };
                Some(Self::Table(Box::new(TablePlan::resolved(
                    path, &table, read, rows, cx,
                ))))
            }
            (ControlSpec::Fader { style, label }, Some(ReadValue::Scalar(value))) => {
                Some(Self::fader(
                    path,
                    *style,
                    label.is_some(),
                    value,
                    read,
                    Resolving { skin, ctx },
                ))
            }
            (ControlSpec::Crossfader { .. }, Some(ReadValue::Scalar(_))) => {
                Some(Self::Crossfader {
                    path: path.to_owned(),
                })
            }
            (
                ControlSpec::Knob {
                    disabled, resets, ..
                },
                value,
            ) => {
                let current = sample(value.as_ref());
                Some(Self::Knob(KnobPlan {
                    path: path.to_owned(),
                    disabled: disabled.clone(),
                    read: read.cloned(),
                    inert: Cell::new(current.is_none() || ctx.flag(disabled.as_ref())),
                    input: Cell::new(KnobInput {
                        current: current.unwrap_or_default(),
                        drag_range: skin.knob.drag_range,
                        fine_drag: skin.knob.fine_drag,
                        step: skin.knob.wheel_step,
                        owner_resets: *resets,
                    }),
                }))
            }
            (ControlSpec::VuStereo { .. }, Some(ReadValue::Stereo(_))) => Some(Self::StereoMeter {
                path: path.to_owned(),
            }),
            (ControlSpec::VuVertical { .. }, Some(ReadValue::Stereo(_))) => {
                Some(Self::VerticalVu {
                    path: path.to_owned(),
                })
            }
            (ControlSpec::Wave { style, zoom, .. }, _) => {
                Some(wave_plan(path, *style, zoom.as_ref(), scope, ctx))
            }
            (ControlSpec::Spacer, _) => None,
            _ => Some(Self::native(path)),
        }
    }

    pub(crate) fn target(&self, hit: Hit) -> Target<'_> {
        match self {
            Self::Activation { art: Some(art), .. } => {
                let area = hit.area();
                let point = hit
                    .at()
                    .and_then(|p| {
                        art.transform.unapply(Pt {
                            x: p.x - area.x,
                            y: p.y - area.y,
                        })
                    })
                    .map(|p| Pt {
                        x: p.x + area.x,
                        y: p.y + area.y,
                    });
                Target::new(
                    self.path(),
                    if art.inert.get() {
                        hit.exclude()
                    } else {
                        Hit::new(point, area)
                    },
                )
            }
            Self::Fader {
                curve: Some(plan), ..
            } => Target::new(
                self.path(),
                if plan.current.get().is_some() {
                    plan.mask.admit(hit)
                } else {
                    hit.exclude()
                },
            ),
            Self::Native { .. } => Target::native(self.path(), hit),
            Self::Knob(knob) if knob.inert.get() => Target::native(self.path(), hit),
            _ => Target::new(self.path(), hit),
        }
    }
}

fn tree_plan<S: HostedState>(
    path: &str,
    tree: &TreeControl<'_>,
    read: Option<&Binding>,
    rows: &[TreeRow<'_>],
    cx: Resolving<'_>,
) -> TreePlan<S> {
    let Resolving { ctx, skin } = cx;
    let query_text = tree.search.then(|| {
        tree.query
            .and_then(|binding| ctx.read(binding))
            .and_then(|value| match value {
                ReadValue::Text(query) => Some(query),
                _ => None,
            })
            .unwrap_or_default()
    });
    let plan = TreePlan {
        path: path.to_owned(),
        picture: Rc::new(RefCell::new(Tree::new(rows, query_text, skin))),
        search_path: tree.search.then(|| format!("{path}/search")),
        toggle_path: tree.toggle.then(|| format!("{path}/toggle")),
        state: S::Tree::default(),
    };
    S::bind_tree(&plan.state, tree, read, cx);
    plan
}

fn context_bar_plan<S: HostedState>(
    path: &str,
    scope_items: &[InternId],
    scope: Option<&Binding>,
    ctx: Ctx<'_, '_>,
    skin: &Skin,
) -> HostedControlPlan<S> {
    let scope_value = scope.and_then(|binding| ctx.read(binding));
    let selected = picker_selected_index(scope_value.as_ref(), scope_items.len());
    let mut text = TextContext::from(skin.text_resources.as_ref());
    let items: Vec<String> = scope_items
        .iter()
        .map(|item| ctx.ui.resolve(*item).to_owned())
        .collect();
    let face = Context::new(skin).face_of(&mut text, items.iter().map(String::as_str));
    HostedControlPlan::Picker {
        items,
        selected,
        face,
        path: path.to_owned(),
        item_height: skin.tree.scope_item_height,
    }
}

fn wave_plan<S: HostedState>(
    path: &str,
    style: WaveStyle,
    zoom: Option<&Binding>,
    scope: &str,
    ctx: Ctx<'_, '_>,
) -> HostedControlPlan<S> {
    if style != WaveStyle::Hero {
        return HostedControlPlan::Wave {
            path: path.to_owned(),
        };
    }
    let plan = HostedControlPlan::HeroWave {
        path: path.to_owned(),
        scope: scope.to_owned(),
        zoom: zoom.cloned(),
        window: Cell::default(),
    };
    plan.reread(ctx);
    plan
}

impl<S: HostedState> TreePlan<S> {
    fn append_descriptors(&self, descriptors: &mut Vec<Descriptor>) {
        let picture = self.picture.borrow();
        if let (Some(path), Some(query)) = (&self.search_path, picture.query()) {
            descriptors.push(Descriptor::text_input(
                path.clone(),
                query.to_owned(),
                text_input_layout(query, picture.skin()),
            ));
        }
        let row_count = picture.row_count();
        if let Some(path) = &self.toggle_path {
            descriptors.push(Descriptor::item(path.clone(), path.clone(), row_count));
        }
        descriptors.push(Descriptor::scroll(
            self.path.clone(),
            ScrollConfig::items(
                ScrollAxis::Vertical,
                AsPrimitive::<f32>::as_(row_count) * picture.skin().tree.row_height,
                row_count,
                picture.skin().tree.row_height,
                picture.skin().tree.row_height,
                picture.skin().tree.scrollbar_margin + picture.skin().tree.scrollbar_width,
            ),
        ));
    }

    pub(crate) fn append_toggle_targets<'a>(
        &'a self,
        rows: Rect,
        point: Option<Pt>,
        offset: f32,
        targets: &mut Vec<Target<'a>>,
    ) {
        let Some(path) = &self.toggle_path else {
            return;
        };
        let under = self
            .picture
            .borrow()
            .toggle_regions(rows, offset)
            .into_iter()
            .find(|(_, chevron)| Hit::new(point, *chevron).over());
        targets.push(match under {
            Some((index, chevron)) => Target::item(path, Hit::new(point, chevron), index),
            None => Target::new(path, Hit::new(point, empty_bounds(rows))),
        });
    }

    pub(crate) fn picture(&self) -> Ref<'_, Tree> {
        self.picture.borrow()
    }
}

impl<S: HostedState> TablePlan<S> {
    pub(crate) fn new(path: &str, picture: TableFace) -> Self {
        Self {
            action_paths: picture
                .columns()
                .iter()
                .filter(|column| column.column.write().is_some())
                .map(|column| {
                    (
                        column.column.id().to_owned(),
                        format!("{path}/{}", column.column.action_slot()),
                    )
                })
                .collect(),
            divider_paths: DividerPaths::new(path, picture.columns()),
            horizontal_path: format!("{path}/scroll-x"),
            path: path.to_owned(),
            row_target: format!("{path}/rows"),
            viewport_width: Rc::new(Cell::new(0.0)),
            picture: Rc::new(RefCell::new(picture)),
            state: S::Table::default(),
        }
    }

    pub(crate) fn append_action_targets<'a>(
        &'a self,
        bounds: Rect,
        point: Option<Pt>,
        columns: &[ColumnLayout],
        offsets: (f32, f32),
        targets: &mut Vec<Target<'a>>,
    ) {
        let picture = self.picture.borrow();
        for (index, column, cell, _) in picture.actions_under(point, bounds, offsets, columns) {
            let id = columns[column].column.id();
            if let Some((_, path)) = self.action_paths.iter().find(|(action, _)| action == id) {
                targets.push(Target::item(path, Hit::new(point, cell), index));
            }
        }
    }

    fn append_descriptors(&self, descriptors: &mut Vec<Descriptor>) {
        let picture = self.picture.borrow();
        let columns = picture.columns();
        let row_count = picture.rows().len();
        let lane = picture.skin().table.scrollbar_margin + picture.skin().table.scrollbar_width;
        descriptors.push(Descriptor::scroll(
            self.horizontal_path.clone(),
            ScrollConfig::plain(ScrollAxis::Horizontal, picture.metrics().width(columns))
                .with_lane(lane),
        ));
        descriptors.push(Descriptor::scroll(
            self.path.clone(),
            ScrollConfig::plain(
                ScrollAxis::Vertical,
                table_content_height(row_count, &picture.skin().table),
            )
            .with_lane(lane),
        ));
        descriptors.push(Descriptor::item(
            self.row_target.clone(),
            self.path.clone(),
            row_count,
        ));
        for (id, path) in &self.action_paths {
            if let Some(column) = columns.iter().position(|column| column.column.id() == id) {
                let texts = picture
                    .rows()
                    .iter()
                    .map(|row| {
                        row.cell(column)
                            .and_then(TableCell::action)
                            .map(ToOwned::to_owned)
                    })
                    .collect();
                descriptors.push(Descriptor::text_actions(path.clone(), texts));
            }
        }
        let resizable = columns
            .iter()
            .enumerate()
            .filter(|(index, _)| column_resizable(columns, *index));
        for (index, column) in resizable {
            let divider_path = self.divider_path(&column.column);
            descriptors.push(Descriptor::column_divider(
                divider_path.to_owned(),
                column.width,
                column_resize_track(columns, index, self.viewport_width.get(), picture.metrics()),
            ));
        }
    }

    pub(crate) fn divider_path(&self, column: &TableColumn) -> &str {
        self.divider_paths.get(column)
    }

    pub(crate) fn frame_paths(&self) -> TableFramePaths<'_> {
        TableFramePaths {
            horizontal: &self.horizontal_path,
            path: &self.path,
            rows: &self.row_target,
        }
    }

    fn resolved(
        path: &str,
        table: &TableControl<'_>,
        read: Option<&Binding>,
        rows: &[TableRow<'_>],
        cx: Resolving<'_>,
    ) -> Self {
        let Resolving { ctx, skin } = cx;
        let state = table
            .columns_state
            .map(|binding| (ctx.ui.resolve(binding.id), ctx.scope(Some(binding))));
        let columns = column_layouts(
            (table.columns, ctx.endpoint(table.width)),
            &ctx,
            state,
            &skin.table,
        );
        let rows = rows.iter().map(TableRowData::from).collect();
        let picture = TableFace::new(rows, columns, skin, table.frame)
            .with_status(table.status.and_then(|binding| ctx.read(binding)));
        let plan = Self::new(path, picture);
        S::bind_table(&plan.state, table, read, cx);

        plan
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;
    use crate::{
        atoms::table::ColumnLayout,
        builtin,
        module::{TableColumn, TableColumnStyle, TableFrame},
    };

    #[kithara::test(cfg(feature = "iced"))]
    fn finite_scale_rejects_non_positive_and_non_finite_values() {
        assert_eq!(finite_scale(2.0), Some(2.0));
        assert_eq!(finite_scale(0.0), None);
        assert_eq!(finite_scale(-1.0), None);
        assert_eq!(finite_scale(f32::NAN), None);
        assert_eq!(finite_scale(f32::INFINITY), None);
    }

    #[kithara::test]
    fn table_frame_targets_keep_scroll_body_and_rows_distinct() {
        let skin = builtin::skin();
        let columns = [ColumnLayout {
            column: TableColumn::new("name", "NAME", TableColumnStyle::Primary, 180.0, true),
            resizable: true,
            width: 180.0,
        }];
        let metrics = TableMetrics {
            skin: &skin.table,
            frame: TableFrame::new(0.0, 0.0, true),
        };
        let bounds = Rect {
            h: 120.0,
            w: 100.0,
            x: 0.0,
            y: 0.0,
        };
        let point = Some(Pt {
            x: 20.0,
            y: table_body(bounds, metrics).y + skin.table.row_height / 2.0,
        });
        let mut targets = Vec::new();
        append_table_frame_targets(
            TableFramePaths {
                horizontal: "tracks/scroll-x",
                path: "tracks",
                rows: "tracks/rows",
            },
            TableFrameView {
                bounds,
                columns: &columns,
                horizontal: 0.0,
                hovered: Some(0),
                metrics,
                point,
                row_count: 4,
                vertical: 0.0,
            },
            &mut targets,
        );

        assert_eq!(targets[0].path, "tracks/scroll-x");
        assert_eq!(targets[1].path, "tracks");
        assert_eq!(targets[1].hit.area(), table_body(bounds, metrics));
        assert_eq!(targets[2].path, "tracks/rows");
        assert_eq!(targets[2].index, Some(0));
    }
}
