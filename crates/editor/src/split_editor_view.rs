use std::cmp;

use buffer_diff::DiffHunkStatusKind;
use collections::{HashMap, HashSet};
use gpui::{
    AbsoluteLength, AnyElement, App, AvailableSpace, Bounds, Context, DragMoveEvent, Element,
    Entity, GlobalElementId, Hsla, InspectorElementId, IntoElement, LayoutId, Length,
    ParentElement, PathBuilder, Pixels, StatefulInteractiveElement, Styled, TextStyleRefinement,
    Window, div, linear_color_stop, linear_gradient, point, px, size,
};
use multi_buffer::{Anchor, ExcerptBoundaryInfo, MultiBufferPoint, MultiBufferRow};
use smallvec::smallvec;
use text::{Bias, BufferId};
use theme::{ActiveTheme, Appearance};
use ui::{h_flex, prelude::*, v_flex};

use gpui::ContentMask;

use crate::{
    DisplayRow, Editor, EditorSnapshot, EditorStyle, FILE_HEADER_HEIGHT,
    MULTI_BUFFER_EXCERPT_HEADER_HEIGHT, RowExt, StickyHeaderExcerpt,
    display_map::{Block, DisplaySnapshot},
    element::{EditorElement, SplitSide, header_jump_data, render_buffer_header},
    scroll::ScrollOffset,
    split::SplittableEditor,
};

const DIFF_CONNECTOR_WIDTH: f32 = 32.0;

#[derive(Debug, Clone)]
struct DraggedSplitHandle;

pub struct SplitEditorState {
    left_ratio: f32,
    visible_left_ratio: f32,
    cached_width: Pixels,
}

impl SplitEditorState {
    pub fn new(_cx: &mut App) -> Self {
        Self {
            left_ratio: 0.5,
            visible_left_ratio: 0.5,
            cached_width: px(0.),
        }
    }

    #[allow(clippy::misnamed_getters)]
    pub fn left_ratio(&self) -> f32 {
        self.visible_left_ratio
    }

    pub fn right_ratio(&self) -> f32 {
        1.0 - self.visible_left_ratio
    }

    fn on_drag_move(
        &mut self,
        drag_event: &DragMoveEvent<DraggedSplitHandle>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        let drag_position = drag_event.event.position;
        let bounds = drag_event.bounds;
        let bounds_width = bounds.right() - bounds.left();

        if bounds_width > px(0.) {
            self.cached_width = bounds_width;
        }

        let min_ratio = 0.1;
        let max_ratio = 0.9;

        let new_ratio = (drag_position.x - bounds.left()) / bounds_width;
        self.visible_left_ratio = new_ratio.clamp(min_ratio, max_ratio);
    }

    fn commit_ratio(&mut self) {
        self.left_ratio = self.visible_left_ratio;
    }

    fn on_double_click(&mut self) {
        self.left_ratio = 0.5;
        self.visible_left_ratio = 0.5;
    }
}

#[derive(IntoElement)]
pub struct SplitEditorView {
    splittable_editor: Entity<SplittableEditor>,
    style: EditorStyle,
    split_state: Entity<SplitEditorState>,
}

impl SplitEditorView {
    pub fn new(
        splittable_editor: Entity<SplittableEditor>,
        style: EditorStyle,
        split_state: Entity<SplitEditorState>,
    ) -> Self {
        Self {
            splittable_editor,
            style,
            split_state,
        }
    }
}

fn render_connector_and_resize_handle(
    state: &Entity<SplitEditorState>,
    lhs_editor: Entity<Editor>,
    rhs_editor: Entity<Editor>,
    style: EditorStyle,
    separator_color: Hsla,
    gutter_bg: Hsla,
    _window: &mut Window,
    _cx: &mut App,
) -> AnyElement {
    let state_for_click = state.clone();

    div()
        .id("split-resize-container")
        .relative()
        .h_full()
        .flex_shrink_0()
        .w(px(DIFF_CONNECTOR_WIDTH))
        .bg(gutter_bg)
        .border_l_1()
        .border_r_1()
        .border_color(separator_color.opacity(0.65))
        .overflow_hidden()
        .child(SplitDiffConnectorsElement::new(lhs_editor, rhs_editor, style))
        .child(
            div()
                .id("split-resize-handle")
                .absolute()
                .inset_0()
                .cursor_col_resize()
                .block_mouse_except_scroll()
                .on_click(move |event, _, cx| {
                    if event.click_count() >= 2 {
                        state_for_click.update(cx, |state, _| {
                            state.on_double_click();
                        });
                    }
                    cx.stop_propagation();
                })
                .on_drag(DraggedSplitHandle, |_, _, _, cx| cx.new(|_| gpui::Empty)),
        )
        .into_any_element()
}

impl RenderOnce for SplitEditorView {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let splittable_editor = self.splittable_editor.read(cx);

        assert!(
            splittable_editor.lhs_editor().is_some(),
            "`SplitEditorView` requires `SplittableEditor` to be in split mode"
        );

        let lhs_editor = splittable_editor.lhs_editor().unwrap().clone();
        let rhs_editor = splittable_editor.rhs_editor().clone();

        let mut lhs = EditorElement::new(&lhs_editor, self.style.clone());
        let mut rhs = EditorElement::new(&rhs_editor, self.style.clone());

        lhs.set_split_side(SplitSide::Left);
        rhs.set_split_side(SplitSide::Right);

        let left_ratio = self.split_state.read(cx).left_ratio();
        let right_ratio = self.split_state.read(cx).right_ratio();

        let colors = cx.theme().colors();
        let separator_color = colors.border_variant;
        let gutter_bg = colors.editor_gutter_background;

        let resize_handle = render_connector_and_resize_handle(
            &self.split_state,
            lhs_editor.clone(),
            rhs_editor.clone(),
            self.style.clone(),
            separator_color,
            gutter_bg,
            window,
            cx,
        );

        let state_for_drag = self.split_state.downgrade();
        let state_for_drop = self.split_state.downgrade();

        let has_companion = rhs_editor
            .read(cx)
            .display_map
            .read(cx)
            .companion()
            .is_some();

        let buffer_headers = has_companion.then(|| {
            SplitBufferHeadersElement::new(
                lhs_editor.clone(),
                rhs_editor.clone(),
                self.style.clone(),
            )
        });

        let lhs_editor_for_order = lhs_editor;
        let rhs_editor_for_order = rhs_editor;

        div()
            .id("split-editor-view-container")
            .size_full()
            .relative()
            .child(
                h_flex()
                    .with_dynamic_prepaint_order(move |_window, cx| {
                        let lhs_needs = lhs_editor_for_order.read(cx).has_autoscroll_request();
                        let rhs_needs = rhs_editor_for_order.read(cx).has_autoscroll_request();
                        // Always prepaint both editors before the center Bezier connector strip (index 1)
                        // so any autoscroll + dynamic sync scroll has settled before curves are computed.
                        match (lhs_needs, rhs_needs) {
                            (false, true) => smallvec![2, 0, 1],
                            _ => smallvec![0, 2, 1],
                        }
                    })
                    .id("split-editor-view")
                    .size_full()
                    .on_drag_move::<DraggedSplitHandle>(move |event, window, cx| {
                        state_for_drag
                            .update(cx, |state, cx| {
                                state.on_drag_move(event, window, cx);
                            })
                            .ok();
                    })
                    .on_drop::<DraggedSplitHandle>(move |_, _, cx| {
                        state_for_drop
                            .update(cx, |state, _| {
                                state.commit_ratio();
                            })
                            .ok();
                    })
                    .child(
                        div()
                            .id("split-editor-left")
                            .flex_shrink_1()
                            .min_w_0()
                            .h_full()
                            .flex_basis(DefiniteLength::Fraction(left_ratio))
                            .overflow_hidden()
                            .child(lhs),
                    )
                    .child(resize_handle)
                    .child(
                        div()
                            .id("split-editor-right")
                            .flex_shrink_1()
                            .min_w_0()
                            .h_full()
                            .flex_basis(DefiniteLength::Fraction(right_ratio))
                            .overflow_hidden()
                            .child(rhs),
                    ),
            )
            .children(buffer_headers)
    }
}

struct SplitBufferHeadersElement {
    lhs_editor: Entity<Editor>,
    rhs_editor: Entity<Editor>,
    style: EditorStyle,
}

impl SplitBufferHeadersElement {
    fn new(lhs_editor: Entity<Editor>, rhs_editor: Entity<Editor>, style: EditorStyle) -> Self {
        Self {
            lhs_editor,
            rhs_editor,
            style,
        }
    }
}

struct BufferHeaderLayout {
    element: AnyElement,
}

struct SplitBufferHeadersPrepaintState {
    content_bounds: Bounds<Pixels>,
    sticky_header: Option<AnyElement>,
    non_sticky_headers: Vec<BufferHeaderLayout>,
}

impl IntoElement for SplitBufferHeadersElement {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for SplitBufferHeadersElement {
    type RequestLayoutState = ();
    type PrepaintState = SplitBufferHeadersPrepaintState;

    fn id(&self) -> Option<gpui::ElementId> {
        Some("split-buffer-headers".into())
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        _cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = gpui::Style::default();
        style.position = gpui::Position::Absolute;
        style.inset.top = DefiniteLength::Fraction(0.0).into();
        style.inset.left = DefiniteLength::Fraction(0.0).into();
        style.size.width = Length::Definite(DefiniteLength::Fraction(1.0));
        style.size.height = Length::Definite(DefiniteLength::Fraction(1.0));
        let layout_id = window.request_layout(style, [], _cx);
        (layout_id, ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        if bounds.size.width <= px(0.) || bounds.size.height <= px(0.) {
            return SplitBufferHeadersPrepaintState {
                content_bounds: bounds,
                sticky_header: None,
                non_sticky_headers: Vec::new(),
            };
        }

        let rem_size = self.rem_size();
        let text_style = TextStyleRefinement {
            font_size: Some(self.style.text.font_size),
            line_height: Some(self.style.text.line_height),
            ..Default::default()
        };

        window.with_rem_size(rem_size, |window| {
            window.with_text_style(Some(text_style), |window| {
                Self::prepaint_inner(self, bounds, window, cx)
            })
        })
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let rem_size = self.rem_size();
        let text_style = TextStyleRefinement {
            font_size: Some(self.style.text.font_size),
            line_height: Some(self.style.text.line_height),
            ..Default::default()
        };

        window.with_rem_size(rem_size, |window| {
            window.with_text_style(Some(text_style), |window| {
                window.with_content_mask(
                    Some(ContentMask {
                        bounds: prepaint.content_bounds,
                    }),
                    |window| {
                        for header_layout in &mut prepaint.non_sticky_headers {
                            header_layout.element.paint(window, cx);
                        }

                        if let Some(mut sticky_header) = prepaint.sticky_header.take() {
                            sticky_header.paint(window, cx);
                        }
                    },
                );
            });
        });
    }
}

impl SplitBufferHeadersElement {
    fn rem_size(&self) -> Option<Pixels> {
        match self.style.text.font_size {
            AbsoluteLength::Pixels(pixels) => {
                let rem_size_scale = {
                    let default_font_size_scale = 14. / ui::BASE_REM_SIZE_IN_PX;
                    let default_font_size_delta = 1. - default_font_size_scale;
                    1. + default_font_size_delta
                };

                Some(pixels * rem_size_scale)
            }
            AbsoluteLength::Rems(rems) => Some(rems.to_pixels(ui::BASE_REM_SIZE_IN_PX.into())),
        }
    }

    fn prepaint_inner(
        &mut self,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut App,
    ) -> SplitBufferHeadersPrepaintState {
        let line_height = window.line_height();

        let snapshot = self
            .rhs_editor
            .update(cx, |editor, cx| editor.snapshot(window, cx));
        let scroll_position = snapshot.scroll_position();

        // Compute right margin to avoid overlapping the scrollbar
        let content_bounds = self.content_bounds(bounds, cx);
        let available_width = (content_bounds.size.width
            - self.rhs_editor.read(cx).last_right_margin())
        .max(Pixels::ZERO);

        let visible_height_in_lines = content_bounds.size.height / line_height;
        let max_row = snapshot.max_point().row();
        let start_row = cmp::min(DisplayRow(scroll_position.y.floor() as u32), max_row);
        let end_row = cmp::min(
            (scroll_position.y + visible_height_in_lines as f64).ceil() as u32,
            max_row.next_row().0,
        );
        let end_row = DisplayRow(end_row);

        let (selected_buffer_ids, latest_selection_anchors) =
            self.compute_selection_info(&snapshot, cx);

        let sticky_header = if snapshot.buffer_snapshot().show_headers() {
            snapshot
                .sticky_header_excerpt(scroll_position.y)
                .map(|sticky_excerpt| {
                    self.build_sticky_header(
                        sticky_excerpt,
                        &snapshot,
                        scroll_position,
                        content_bounds,
                        available_width,
                        line_height,
                        &selected_buffer_ids,
                        &latest_selection_anchors,
                        start_row,
                        end_row,
                        window,
                        cx,
                    )
                })
        } else {
            None
        };

        let sticky_header_excerpt_id = snapshot
            .sticky_header_excerpt(scroll_position.y)
            .map(|e| e.excerpt);

        let non_sticky_headers = self.build_non_sticky_headers(
            &snapshot,
            scroll_position,
            content_bounds,
            available_width,
            line_height,
            start_row,
            end_row,
            &selected_buffer_ids,
            &latest_selection_anchors,
            sticky_header_excerpt_id,
            window,
            cx,
        );

        SplitBufferHeadersPrepaintState {
            content_bounds,
            sticky_header,
            non_sticky_headers,
        }
    }

    fn content_bounds(&self, bounds: Bounds<Pixels>, cx: &App) -> Bounds<Pixels> {
        // Left hand side and right hand side horizontal scrollbars are
        // independent, so we clip the bottom if either is visible.
        let horizontal_scrollbar_height =
            (self.lhs_editor.read(cx).last_horizontal_scrollbar_visible()
                || self.rhs_editor.read(cx).last_horizontal_scrollbar_visible())
            .then_some(self.style.scrollbar_width)
            .unwrap_or(Pixels::ZERO);

        Bounds::new(
            bounds.origin,
            size(
                bounds.size.width,
                (bounds.size.height - horizontal_scrollbar_height).max(Pixels::ZERO),
            ),
        )
    }

    fn compute_selection_info(
        &self,
        snapshot: &EditorSnapshot,
        cx: &App,
    ) -> (HashSet<BufferId>, HashMap<BufferId, Anchor>) {
        let editor = self.rhs_editor.read(cx);
        let all_selections = editor
            .selections
            .all::<crate::Point>(&snapshot.display_snapshot);
        let all_anchor_selections = editor.selections.all_anchors(&snapshot.display_snapshot);

        let mut selected_buffer_ids = HashSet::default();
        for selection in &all_selections {
            for buffer_id in snapshot
                .buffer_snapshot()
                .buffer_ids_for_range(selection.range())
            {
                selected_buffer_ids.insert(buffer_id);
            }
        }

        let mut anchors_by_buffer: HashMap<BufferId, (usize, Anchor)> = HashMap::default();
        for selection in all_anchor_selections.iter() {
            let head = selection.head();
            if let Some((text_anchor, _)) = snapshot.buffer_snapshot().anchor_to_buffer_anchor(head)
            {
                anchors_by_buffer
                    .entry(text_anchor.buffer_id)
                    .and_modify(|(latest_id, latest_anchor)| {
                        if selection.id > *latest_id {
                            *latest_id = selection.id;
                            *latest_anchor = head;
                        }
                    })
                    .or_insert((selection.id, head));
            }
        }
        let latest_selection_anchors = anchors_by_buffer
            .into_iter()
            .map(|(buffer_id, (_, anchor))| (buffer_id, anchor))
            .collect();

        (selected_buffer_ids, latest_selection_anchors)
    }

    fn build_sticky_header(
        &self,
        StickyHeaderExcerpt { excerpt }: StickyHeaderExcerpt<'_>,
        snapshot: &EditorSnapshot,
        scroll_position: gpui::Point<ScrollOffset>,
        bounds: Bounds<Pixels>,
        available_width: Pixels,
        line_height: Pixels,
        selected_buffer_ids: &HashSet<BufferId>,
        latest_selection_anchors: &HashMap<BufferId, Anchor>,
        start_row: DisplayRow,
        end_row: DisplayRow,
        window: &mut Window,
        cx: &mut App,
    ) -> AnyElement {
        let jump_data = header_jump_data(
            snapshot,
            DisplayRow(scroll_position.y as u32),
            FILE_HEADER_HEIGHT + MULTI_BUFFER_EXCERPT_HEADER_HEIGHT,
            excerpt,
            latest_selection_anchors,
        );

        let editor_bg_color = cx.theme().colors().editor_background;
        let selected = selected_buffer_ids.contains(&excerpt.buffer_id());

        let mut header = v_flex()
            .id("sticky-buffer-header")
            .w(available_width)
            .relative()
            .child(
                div()
                    .w(available_width)
                    .h(FILE_HEADER_HEIGHT as f32 * line_height)
                    .bg(linear_gradient(
                        0.,
                        linear_color_stop(editor_bg_color.opacity(0.), 0.),
                        linear_color_stop(editor_bg_color, 0.6),
                    ))
                    .absolute()
                    .top_0(),
            )
            .child(
                render_buffer_header(
                    &self.rhs_editor,
                    excerpt,
                    false,
                    selected,
                    true,
                    jump_data,
                    window,
                    cx,
                )
                .into_any_element(),
            )
            .into_any_element();

        let mut origin = bounds.origin;

        for (block_row, block) in snapshot.blocks_in_range(start_row..end_row) {
            if !block.is_buffer_header() {
                continue;
            }

            if block_row.0 <= scroll_position.y as u32 {
                continue;
            }

            let max_row = block_row.0.saturating_sub(FILE_HEADER_HEIGHT);
            let offset = scroll_position.y - max_row as f64;

            if offset > 0.0 {
                origin.y -= Pixels::from(offset * f64::from(line_height));
            }
            break;
        }

        let available_size = size(
            AvailableSpace::Definite(available_width),
            AvailableSpace::MinContent,
        );

        Self::prepaint_header(&mut header, origin, available_size, bounds, window, cx);

        header
    }

    fn build_non_sticky_headers(
        &self,
        snapshot: &EditorSnapshot,
        scroll_position: gpui::Point<ScrollOffset>,
        bounds: Bounds<Pixels>,
        available_width: Pixels,
        line_height: Pixels,
        start_row: DisplayRow,
        end_row: DisplayRow,
        selected_buffer_ids: &HashSet<BufferId>,
        latest_selection_anchors: &HashMap<BufferId, Anchor>,
        sticky_header: Option<&ExcerptBoundaryInfo>,
        window: &mut Window,
        cx: &mut App,
    ) -> Vec<BufferHeaderLayout> {
        let mut headers = Vec::new();

        for (block_row, block) in snapshot.blocks_in_range(start_row..end_row) {
            let (excerpt, is_folded) = match block {
                Block::BufferHeader { excerpt, .. } => {
                    if sticky_header == Some(excerpt) {
                        continue;
                    }
                    (excerpt, false)
                }
                Block::FoldedBuffer { first_excerpt, .. } => (first_excerpt, true),
                // ExcerptBoundary is just a separator line, not a buffer header
                Block::ExcerptBoundary { .. } | Block::Custom(_) | Block::Spacer { .. } => continue,
            };

            let selected = selected_buffer_ids.contains(&excerpt.buffer_id());
            let jump_data = header_jump_data(
                snapshot,
                block_row,
                block.height(),
                excerpt,
                latest_selection_anchors,
            );

            let mut header = render_buffer_header(
                &self.rhs_editor,
                excerpt,
                is_folded,
                selected,
                false,
                jump_data,
                window,
                cx,
            )
            .into_any_element();

            let y_offset = (block_row.0 as f64 - scroll_position.y) * f64::from(line_height);
            let origin = point(bounds.origin.x, bounds.origin.y + Pixels::from(y_offset));

            let available_size = size(
                AvailableSpace::Definite(available_width),
                AvailableSpace::MinContent,
            );

            Self::prepaint_header(&mut header, origin, available_size, bounds, window, cx);

            headers.push(BufferHeaderLayout { element: header });
        }

        headers
    }

    fn prepaint_header(
        header: &mut AnyElement,
        origin: gpui::Point<Pixels>,
        available_size: gpui::Size<AvailableSpace>,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut App,
    ) {
        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            header.prepaint_as_root(origin, available_size, window, cx);
        });
    }
}

/// Piecewise-linear correspondence between LHS and RHS display rows in a spacer-free
/// PhpStorm / IntelliJ / OpenIDEA split diff view.
///
/// As either pane scrolls, the viewport anchor line (smoothly blending from top at y=0,
/// to viewport center in the document body, to bottom at the end of the file) is mapped
/// through this table so LHS and RHS glide past insertions/deletions at matching rates
/// while Bezier connector ribbons dynamically bend and morph in real time.
#[derive(Clone, Debug)]
pub(crate) struct SplitSyncScrollMap {
    anchors: Vec<(f64, f64)>,
    lhs_max_row: f64,
    rhs_max_row: f64,
}

impl SplitSyncScrollMap {
    pub(crate) fn from_hunk_spans(
        spans: impl IntoIterator<Item = ((f64, f64), (f64, f64))>,
        lhs_max_row: f64,
        rhs_max_row: f64,
    ) -> Self {
        let mut anchors = vec![(0.0_f64, 0.0_f64)];
        let push_anchor = |anchors: &mut Vec<(f64, f64)>, l: f64, r: f64| {
            let (prev_l, prev_r) = *anchors.last().unwrap_or(&(0.0, 0.0));
            let l = l.max(prev_l);
            let r = r.max(prev_r);
            if (l - prev_l).abs() > 1e-6 || (r - prev_r).abs() > 1e-6 {
                anchors.push((l, r));
            }
        };

        for ((l0, l1), (r0, r1)) in spans {
            push_anchor(&mut anchors, l0, r0);
            push_anchor(&mut anchors, l1.max(l0), r1.max(r0));
        }

        let (last_l, last_r) = *anchors.last().unwrap_or(&(0.0, 0.0));
        let lhs_max_row = lhs_max_row.max(last_l);
        let rhs_max_row = rhs_max_row.max(last_r);
        push_anchor(&mut anchors, lhs_max_row, rhs_max_row);

        Self {
            anchors,
            lhs_max_row,
            rhs_max_row,
        }
    }

    pub(crate) fn from_display_snapshots(lhs: &DisplaySnapshot, rhs: &DisplaySnapshot) -> Self {
        let lhs_max_row = (lhs.max_point().row().0 + 1) as f64;
        let rhs_max_row = (rhs.max_point().row().0 + 1) as f64;
        let lhs_buf = lhs.buffer_snapshot();
        let rhs_buf = rhs.buffer_snapshot();

        let spans = lhs_buf
            .diff_hunks()
            .zip(rhs_buf.diff_hunks())
            .filter_map(|(lhs_hunk, rhs_hunk)| {
                if lhs_hunk.row_range.is_empty() && rhs_hunk.row_range.is_empty() {
                    return None;
                }
                let lhs_span = hunk_display_row_span(lhs, &lhs_hunk.row_range);
                let rhs_span = hunk_display_row_span(rhs, &rhs_hunk.row_range);
                Some((lhs_span, rhs_span))
            });

        Self::from_hunk_spans(spans, lhs_max_row, rhs_max_row)
    }

    /// Maps a display row on the source side to the corresponding display row on the target side.
    /// Zero-width seams (e.g., scrolling the shorter side across a pure insertion on the other side)
    /// use a narrow continuous transition cushion so the opposite pane glides smoothly without snapping.
    pub(crate) fn map_row(&self, src_row: f64, lhs_to_rhs: bool) -> f64 {
        let pair = |ix: usize| -> (f64, f64) {
            let (l, r) = self.anchors[ix];
            if lhs_to_rhs { (l, r) } else { (r, l) }
        };
        let n = self.anchors.len();
        if n == 0 {
            return src_row.max(0.0);
        }
        let (first_a, first_b) = pair(0);
        if src_row <= first_a {
            return first_b;
        }
        let (last_a, last_b) = pair(n - 1);
        if src_row >= last_a {
            return last_b + (src_row - last_a);
        }

        // Scan segments in order (diff hunk counts are small; typically < 500 anchors).
        let mut i = 0;
        while i + 1 < n {
            let (a0, b0) = pair(i);
            let (a1, b1) = pair(i + 1);

            // Detect a vertical step (zero-width seam on source side: a0 == a1, b1 > b0)
            // and blend across a narrow ±0.5-line cushion on the surrounding segments.
            if (a1 - a0).abs() <= 1e-6 && b1 > b0 {
                let mut j = i + 1;
                while j + 1 < n && (pair(j + 1).0 - a0).abs() <= 1e-6 {
                    j += 1;
                }
                let (_, b_hi) = pair(j);
                let prev_gap = if i > 0 { (a0 - pair(i - 1).0).max(0.0) } else { 0.0 };
                let next_gap = if j + 1 < n {
                    (pair(j + 1).0 - a0).max(0.0)
                } else {
                    0.0
                };
                let eps = 0.5_f64.min(prev_gap * 0.45).min(next_gap * 0.45);
                if eps > 1e-4 && src_row >= a0 - eps && src_row <= a0 + eps {
                    let b_start = if i > 0 {
                        let (pa, pb) = pair(i - 1);
                        let t = ((a0 - eps) - pa) / (a0 - pa).max(1e-6);
                        pb + t * (b0 - pb)
                    } else {
                        b0
                    };
                    let b_end = if j + 1 < n {
                        let (na, nb) = pair(j + 1);
                        let t = ((a0 + eps) - a0) / (na - a0).max(1e-6);
                        b_hi + t * (nb - b_hi)
                    } else {
                        b_hi
                    };
                    let t = (src_row - (a0 - eps)) / (2.0 * eps);
                    return b_start + t * (b_end - b_start);
                }
                if (src_row - a0).abs() <= 1e-6 {
                    return 0.5 * (b0 + b_hi);
                }
                i = j;
                continue;
            }

            if src_row >= a0 && src_row <= a1 {
                // Check if src_row falls inside the cushion of a vertical step right at a1.
                if i + 2 < n && (pair(i + 2).0 - a1).abs() <= 1e-6 && pair(i + 2).1 > b1 {
                    let mut j = i + 2;
                    while j + 1 < n && (pair(j + 1).0 - a1).abs() <= 1e-6 {
                        j += 1;
                    }
                    let prev_gap = (a1 - a0).max(0.0);
                    let next_gap = if j + 1 < n {
                        (pair(j + 1).0 - a1).max(0.0)
                    } else {
                        0.0
                    };
                    let eps = 0.5_f64.min(prev_gap * 0.45).min(next_gap * 0.45);
                    if eps > 1e-4 && src_row >= a1 - eps {
                        let (_, b_hi) = pair(j);
                        let b_start = b0 + ((a1 - eps - a0) / (a1 - a0).max(1e-6)) * (b1 - b0);
                        let b_end = if j + 1 < n {
                            let (na, nb) = pair(j + 1);
                            b_hi + (eps / (na - a1).max(1e-6)) * (nb - b_hi)
                        } else {
                            b_hi
                        };
                        let t = (src_row - (a1 - eps)) / (2.0 * eps);
                        return b_start + t * (b_end - b_start);
                    }
                }
                // Check if src_row falls inside the cushion of a vertical step right at a0.
                if i > 0 && (a0 - pair(i - 1).0).abs() <= 1e-6 && b0 > pair(i - 1).1 {
                    let mut k = i - 1;
                    while k > 0 && (a0 - pair(k - 1).0).abs() <= 1e-6 {
                        k -= 1;
                    }
                    let prev_gap = if k > 0 {
                        (a0 - pair(k - 1).0).max(0.0)
                    } else {
                        0.0
                    };
                    let next_gap = (a1 - a0).max(0.0);
                    let eps = 0.5_f64.min(prev_gap * 0.45).min(next_gap * 0.45);
                    if eps > 1e-4 && src_row <= a0 + eps {
                        let (_, b_lo) = pair(k);
                        let b_start = if k > 0 {
                            let (pa, pb) = pair(k - 1);
                            pb + ((a0 - eps - pa) / (a0 - pa).max(1e-6)) * (b_lo - pb)
                        } else {
                            b_lo
                        };
                        let b_end = b0 + (eps / (a1 - a0).max(1e-6)) * (b1 - b0);
                        let t = (src_row - (a0 - eps)) / (2.0 * eps);
                        return b_start + t * (b_end - b_start);
                    }
                }

                let t = (src_row - a0) / (a1 - a0).max(1e-6);
                return b0 + t * (b1 - b0);
            }

            i += 1;
        }

        last_b
    }

    /// Computes the synchronized target scroll top (`dst_scroll_y`) given the source pane's
    /// scroll top (`src_scroll_y`) and viewport height in display lines (`viewport_rows`).
    pub(crate) fn target_scroll_y(
        &self,
        src_scroll_y: f64,
        viewport_rows: f64,
        lhs_to_rhs: bool,
    ) -> f64 {
        let src_scroll_y = src_scroll_y.max(0.0);
        let viewport_rows = viewport_rows.max(1.0);
        let (src_max, dst_max) = if lhs_to_rhs {
            (self.lhs_max_row, self.rhs_max_row)
        } else {
            (self.rhs_max_row, self.lhs_max_row)
        };

        let max_src_scroll = (src_max - viewport_rows).max(0.0);
        if max_src_scroll <= 1e-3 {
            // Source fits entirely inside viewport: align top or scroll 1:1 past end.
            let extra = src_scroll_y;
            let mapped = self.map_row(extra, lhs_to_rhs);
            return mapped.max(0.0);
        }

        if src_scroll_y > max_src_scroll {
            // Past natural bottom (scroll_beyond_last_line): glide 1:1 past bottom alignment.
            let extra = src_scroll_y - max_src_scroll;
            let base_dst = (dst_max - viewport_rows).max(0.0);
            return (base_dst + extra).max(0.0);
        }

        // Smoothly transition the sync anchor from top (0) at start of file,
        // to viewport center (H/2) in the body, to bottom (H) at the end of file.
        let half_h = viewport_rows * 0.5;
        let anchor_offset = if src_scroll_y < half_h {
            src_scroll_y
        } else if src_scroll_y > max_src_scroll - half_h {
            (viewport_rows - (max_src_scroll - src_scroll_y)).clamp(0.0, viewport_rows)
        } else {
            half_h
        };

        let src_anchor_row = src_scroll_y + anchor_offset;
        let dst_anchor_row = self.map_row(src_anchor_row, lhs_to_rhs);
        (dst_anchor_row - anchor_offset).max(0.0)
    }
}

fn hunk_display_row_span(
    snapshot: &DisplaySnapshot,
    row_range: &std::ops::Range<MultiBufferRow>,
) -> (f64, f64) {
    let buf = snapshot.buffer_snapshot();
    if !row_range.is_empty() {
        let top_row = snapshot
            .point_to_display_point(MultiBufferPoint::new(row_range.start.0, 0), Bias::Left)
            .row()
            .0 as f64;
        let last_buf_row = row_range.end.0.saturating_sub(1);
        let last_len = buf.line_len(MultiBufferRow(last_buf_row));
        let bot_row = (snapshot
            .point_to_display_point(
                MultiBufferPoint::new(last_buf_row, last_len),
                Bias::Right,
            )
            .row()
            .0
            + 1) as f64;
        (top_row, bot_row.max(top_row))
    } else {
        let seam_row = if row_range.start.0 > 0 {
            let prev_row = row_range.start.0 - 1;
            let prev_len = buf.line_len(MultiBufferRow(prev_row));
            (snapshot
                .point_to_display_point(MultiBufferPoint::new(prev_row, prev_len), Bias::Right)
                .row()
                .0
                + 1) as f64
        } else {
            snapshot
                .point_to_display_point(MultiBufferPoint::new(0, 0), Bias::Left)
                .row()
                .0 as f64
        };
        (seam_row, seam_row)
    }
}

/// One smooth cubic Bezier ribbon connecting a diff hunk between the Left and Right
/// panes of [`SplitEditorView`] (JetBrains / PhpStorm / OpenIDEA Islands style).
#[derive(Clone, Copy, Debug)]
struct DiffConnectorRibbon {
    lhs_y0: Pixels,
    lhs_y1: Pixels,
    rhs_y0: Pixels,
    rhs_y1: Pixels,
    fill: Hsla,
    stroke: Hsla,
}

fn diff_connector_colors(kind: DiffHunkStatusKind, appearance: Appearance) -> (Hsla, Hsla) {
    match (appearance, kind) {
        // OpenIDEA / JetBrains Islands Dark tokens (--diff-modified / --diff-inserted / --diff-deleted)
        (Appearance::Dark, DiffHunkStatusKind::Modified) => (
            gpui::rgb(0x385570).opacity(0.62).into(),
            gpui::rgb(0x43698d).opacity(0.95).into(),
        ),
        (Appearance::Dark, DiffHunkStatusKind::Added) => (
            gpui::rgb(0x294436).opacity(0.72).into(),
            gpui::rgb(0x447152).opacity(0.95).into(),
        ),
        (Appearance::Dark, DiffHunkStatusKind::Deleted) => (
            gpui::rgb(0x484a4a).opacity(0.72).into(),
            gpui::rgb(0x656e76).opacity(0.95).into(),
        ),
        // OpenIDEA / JetBrains Islands Light tokens
        (Appearance::Light, DiffHunkStatusKind::Modified) => (
            gpui::rgb(0xc2d8f2).opacity(0.78).into(),
            gpui::rgb(0x88adf7).opacity(0.95).into(),
        ),
        (Appearance::Light, DiffHunkStatusKind::Added) => (
            gpui::rgb(0xbee6be).opacity(0.78).into(),
            gpui::rgb(0x7fc784).opacity(0.95).into(),
        ),
        (Appearance::Light, DiffHunkStatusKind::Deleted) => (
            gpui::rgb(0xd6d6d6).opacity(0.78).into(),
            gpui::rgb(0x9fa2a8).opacity(0.95).into(),
        ),
    }
}

fn paint_bezier_diff_ribbon(
    bounds: Bounds<Pixels>,
    ribbon: DiffConnectorRibbon,
    window: &mut Window,
) {
    let x0 = bounds.origin.x;
    let x1 = bounds.origin.x + bounds.size.width;
    let w = bounds.size.width;
    if w <= px(0.) {
        return;
    }

    // Symmetric midpoint horizontal tangent control points match JetBrains DiffDrawUtil S-curves.
    let cx_a = x0 + w * 0.5;
    let cx_b = x0 + w * 0.5;

    let mut fill = PathBuilder::fill();
    fill.move_to(point(x0, ribbon.lhs_y0));
    fill.cubic_bezier_to(
        point(x1, ribbon.rhs_y0),
        point(cx_a, ribbon.lhs_y0),
        point(cx_b, ribbon.rhs_y0),
    );
    fill.line_to(point(x1, ribbon.rhs_y1));
    fill.cubic_bezier_to(
        point(x0, ribbon.lhs_y1),
        point(cx_b, ribbon.rhs_y1),
        point(cx_a, ribbon.lhs_y1),
    );
    fill.close();
    if let Ok(path) = fill.build() {
        window.paint_path(path, ribbon.fill);
    }

    // Crisp 1px top & bottom curve edge strokes for clean anti-aliased separation.
    let mut top_stroke = PathBuilder::stroke(px(1.));
    top_stroke.move_to(point(x0, ribbon.lhs_y0));
    top_stroke.cubic_bezier_to(
        point(x1, ribbon.rhs_y0),
        point(cx_a, ribbon.lhs_y0),
        point(cx_b, ribbon.rhs_y0),
    );
    if let Ok(path) = top_stroke.build() {
        window.paint_path(path, ribbon.stroke);
    }

    let mut bot_stroke = PathBuilder::stroke(px(1.));
    bot_stroke.move_to(point(x0, ribbon.lhs_y1));
    bot_stroke.cubic_bezier_to(
        point(x1, ribbon.rhs_y1),
        point(cx_a, ribbon.lhs_y1),
        point(cx_b, ribbon.rhs_y1),
    );
    if let Ok(path) = bot_stroke.build() {
        window.paint_path(path, ribbon.stroke);
    }
}

struct SplitDiffConnectorsElement {
    lhs_editor: Entity<Editor>,
    rhs_editor: Entity<Editor>,
    style: EditorStyle,
}

impl SplitDiffConnectorsElement {
    fn new(lhs_editor: Entity<Editor>, rhs_editor: Entity<Editor>, style: EditorStyle) -> Self {
        Self {
            lhs_editor,
            rhs_editor,
            style,
        }
    }

    fn rem_size(&self) -> Option<Pixels> {
        match self.style.text.font_size {
            AbsoluteLength::Pixels(pixels) => {
                let default_font_size_scale = 14. / ui::BASE_REM_SIZE_IN_PX;
                let default_font_size_delta = 1. - default_font_size_scale;
                Some(pixels * (1. + default_font_size_delta))
            }
            AbsoluteLength::Rems(rems) => Some(rems.to_pixels(ui::BASE_REM_SIZE_IN_PX.into())),
        }
    }

    fn hunk_display_y_bounds(
        snapshot: &EditorSnapshot,
        row_range: &std::ops::Range<MultiBufferRow>,
        origin_y: Pixels,
        scroll_y: f64,
        line_height: Pixels,
    ) -> Option<(Pixels, Pixels)> {
        let buf = snapshot.buffer_snapshot();
        let line_h = f64::from(line_height);
        if !row_range.is_empty() {
            let top_row = snapshot
                .point_to_display_point(MultiBufferPoint::new(row_range.start.0, 0), Bias::Left)
                .row()
                .0 as f64;
            let last_buf_row = row_range.end.0.saturating_sub(1);
            let last_len = buf.line_len(MultiBufferRow(last_buf_row));
            let bot_row = (snapshot
                .point_to_display_point(
                    MultiBufferPoint::new(last_buf_row, last_len),
                    Bias::Right,
                )
                .row()
                .0
                + 1) as f64;
            let y0 = origin_y + Pixels::from((top_row - scroll_y) * line_h);
            let y1 = origin_y + Pixels::from((bot_row - scroll_y) * line_h);
            Some((y0, y1))
        } else {
            // Empty range (pure insertion on LHS or pure deletion on RHS): anchor at the exact
            // seam directly underneath the preceding line so the ribbon fans smoothly from a point.
            let seam_row = if row_range.start.0 > 0 {
                let prev_row = row_range.start.0 - 1;
                let prev_len = buf.line_len(MultiBufferRow(prev_row));
                (snapshot
                    .point_to_display_point(
                        MultiBufferPoint::new(prev_row, prev_len),
                        Bias::Right,
                    )
                    .row()
                    .0
                    + 1) as f64
            } else {
                snapshot
                    .point_to_display_point(MultiBufferPoint::new(0, 0), Bias::Left)
                    .row()
                    .0 as f64
            };
            let y = origin_y + Pixels::from((seam_row - scroll_y) * line_h);
            Some((y - px(0.5), y + px(0.5)))
        }
    }
}

struct SplitDiffConnectorsPrepaintState {
    clip_bounds: Bounds<Pixels>,
    ribbons: Vec<DiffConnectorRibbon>,
}

impl IntoElement for SplitDiffConnectorsElement {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for SplitDiffConnectorsElement {
    type RequestLayoutState = ();
    type PrepaintState = SplitDiffConnectorsPrepaintState;

    fn id(&self) -> Option<gpui::ElementId> {
        Some("split-diff-connectors".into())
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = gpui::Style::default();
        style.position = gpui::Position::Absolute;
        style.inset.top = DefiniteLength::Fraction(0.0).into();
        style.inset.left = DefiniteLength::Fraction(0.0).into();
        style.size.width = Length::Definite(DefiniteLength::Fraction(1.0));
        style.size.height = Length::Definite(DefiniteLength::Fraction(1.0));
        let layout_id = window.request_layout(style, [], cx);
        (layout_id, ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        if bounds.size.width <= px(0.) || bounds.size.height <= px(0.) {
            return SplitDiffConnectorsPrepaintState {
                clip_bounds: bounds,
                ribbons: Vec::new(),
            };
        }

        let horizontal_scrollbar_height =
            (self.lhs_editor.read(cx).last_horizontal_scrollbar_visible()
                || self.rhs_editor.read(cx).last_horizontal_scrollbar_visible())
            .then_some(self.style.scrollbar_width)
            .unwrap_or(Pixels::ZERO);

        let clip_bounds = Bounds::new(
            bounds.origin,
            size(
                bounds.size.width,
                (bounds.size.height - horizontal_scrollbar_height).max(Pixels::ZERO),
            ),
        );

        let rem_size = self.rem_size();
        let text_style = TextStyleRefinement {
            font_size: Some(self.style.text.font_size),
            line_height: Some(self.style.text.line_height),
            ..Default::default()
        };

        let line_height = window.with_rem_size(rem_size, |window| {
            window.with_text_style(Some(text_style), |window| window.line_height())
        });
        if line_height <= px(0.) {
            return SplitDiffConnectorsPrepaintState {
                clip_bounds,
                ribbons: Vec::new(),
            };
        }

        let lhs_snapshot = self
            .lhs_editor
            .update(cx, |editor, cx| editor.snapshot(window, cx));
        let rhs_snapshot = self
            .rhs_editor
            .update(cx, |editor, cx| editor.snapshot(window, cx));

        let lhs_scroll_y = lhs_snapshot.scroll_position().y;
        let rhs_scroll_y = rhs_snapshot.scroll_position().y;
        let appearance = cx.theme().appearance();
        let top_clip = clip_bounds.origin.y - px(4.);
        let bot_clip = clip_bounds.origin.y + clip_bounds.size.height + px(4.);

        let mut ribbons = Vec::new();
        let lhs_buf = lhs_snapshot.buffer_snapshot();
        let rhs_buf = rhs_snapshot.buffer_snapshot();

        for (lhs_hunk, rhs_hunk) in lhs_buf.diff_hunks().zip(rhs_buf.diff_hunks()) {
            let lhs_empty = lhs_hunk.row_range.is_empty();
            let rhs_empty = rhs_hunk.row_range.is_empty();
            if lhs_empty && rhs_empty {
                continue;
            }

            let Some((lhs_y0, lhs_y1)) = Self::hunk_display_y_bounds(
                &lhs_snapshot,
                &lhs_hunk.row_range,
                clip_bounds.origin.y,
                lhs_scroll_y,
                line_height,
            ) else {
                continue;
            };
            let Some((rhs_y0, rhs_y1)) = Self::hunk_display_y_bounds(
                &rhs_snapshot,
                &rhs_hunk.row_range,
                clip_bounds.origin.y,
                rhs_scroll_y,
                line_height,
            ) else {
                continue;
            };

            let min_y = lhs_y0.min(rhs_y0);
            let max_y = lhs_y1.max(rhs_y1);
            if max_y < top_clip || min_y > bot_clip {
                continue;
            }

            let kind = match (lhs_empty, rhs_empty) {
                (true, false) => DiffHunkStatusKind::Added,
                (false, true) => DiffHunkStatusKind::Deleted,
                _ => DiffHunkStatusKind::Modified,
            };
            let (fill, stroke) = diff_connector_colors(kind, appearance);
            ribbons.push(DiffConnectorRibbon {
                lhs_y0,
                lhs_y1,
                rhs_y0,
                rhs_y1,
                fill,
                stroke,
            });
        }

        SplitDiffConnectorsPrepaintState {
            clip_bounds,
            ribbons,
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        _cx: &mut App,
    ) {
        if prepaint.ribbons.is_empty() {
            return;
        }
        let clip_bounds = prepaint.clip_bounds;
        window.with_content_mask(
            Some(ContentMask {
                bounds: clip_bounds,
            }),
            |window| {
                for ribbon in &prepaint.ribbons {
                    paint_bezier_diff_ribbon(clip_bounds, *ribbon, window);
                }
            },
        );
    }
}

#[cfg(test)]
mod split_connector_tests {
    use super::*;

    #[test]
    fn test_diff_connector_colors_differ_by_kind_and_appearance() {
        let (mod_dark, _) = diff_connector_colors(DiffHunkStatusKind::Modified, Appearance::Dark);
        let (add_dark, _) = diff_connector_colors(DiffHunkStatusKind::Added, Appearance::Dark);
        let (del_dark, _) = diff_connector_colors(DiffHunkStatusKind::Deleted, Appearance::Dark);
        assert_ne!(mod_dark, add_dark);
        assert_ne!(add_dark, del_dark);

        let (mod_light, _) = diff_connector_colors(DiffHunkStatusKind::Modified, Appearance::Light);
        assert_ne!(mod_dark, mod_light);
    }

    #[test]
    fn test_sync_scroll_map_morphs_ribbons_across_insertion_and_aligns_ends() {
        // LHS has 100 lines; RHS has 120 lines due to a 20-line pure insertion at LHS row 50
        // (RHS rows 50..70).
        let map = SplitSyncScrollMap::from_hunk_spans([((50.0, 50.0), (50.0, 70.0))], 100.0, 120.0);
        let viewport = 20.0;

        // Top aligns 0 -> 0
        assert!((map.target_scroll_y(0.0, viewport, false) - 0.0).abs() < 1e-6);

        // Before the insertion enters viewport center (RHS scroll=20, center=30): 1:1
        assert!((map.target_scroll_y(20.0, viewport, false) - 20.0).abs() < 1e-6);

        // While scrolling RHS through the 20-line insertion (RHS scroll=45 -> center=55,
        // RHS scroll=55 -> center=65), LHS anchor stays pinned at row 50 so LHS scroll stays 40
        // while RHS advances by 10 lines -> ribbon dynamically tilts & morphs!
        let lhs_at_rhs_45 = map.target_scroll_y(45.0, viewport, false);
        let lhs_at_rhs_55 = map.target_scroll_y(55.0, viewport, false);
        assert!((lhs_at_rhs_45 - 40.0).abs() < 1e-6);
        assert!((lhs_at_rhs_55 - 40.0).abs() < 1e-6);

        // After the insertion passes above viewport center (RHS scroll=75 -> center=85),
        // LHS resumes 1:1 shifted by 20 lines (LHS center=65 -> LHS scroll=55).
        assert!((map.target_scroll_y(75.0, viewport, false) - 55.0).abs() < 1e-6);

        // Bottom aligns exactly: RHS scroll=100 (120-20) -> LHS scroll=80 (100-20).
        assert!((map.target_scroll_y(100.0, viewport, false) - 80.0).abs() < 1e-6);

        // Reverse direction (scrolling LHS smoothly across seam 50) is monotonic with no jump.
        let mut prev = -1.0;
        for step in 0..=80 {
            let rhs_y = map.target_scroll_y(step as f64, viewport, true);
            assert!(
                rhs_y + 1e-6 >= prev,
                "reverse sync scroll must be monotonic: step={step} rhs_y={rhs_y} prev={prev}"
            );
            prev = rhs_y;
        }
        assert!((prev - 100.0).abs() < 1e-6);
    }
}
