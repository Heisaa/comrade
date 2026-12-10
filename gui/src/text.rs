//! A paragraph of a message: text in styled runs that takes part in the
//! window's text selection, so it can be selected with the mouse (a drag, a
//! double click for a word, a triple click for the paragraph, across
//! messages) and copied with Ctrl+C, and whose links open on a click.
//!
//! gpui-base's `SelectableText` selects but has one font, and GPUI's
//! `InteractiveText` opens links but doesn't select; this does both, for
//! runs. gpui-component's `Root` draws the window's selection layer and
//! does the copying.

use std::cell::Cell;
use std::ops::Range;
use std::rc::Rc;

use gpui::{
    App, BorderStyle, Bounds, Corners, CursorStyle, Edges, Element, ElementId, GlobalElementId,
    Hitbox, HitboxBehavior, Hsla, InspectorElementId, LayoutId, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, PaintQuad, Pixels, Point, SharedString, StyledText, Subscription,
    TextLayout, TextRun, Window, transparent_black,
};
use gpui_base::{TextSelection, TextSelectionHandle, TextSelectionRegistration, TextSelectionRun};

/// Called with the index of the link clicked.
type LinkHandler = Rc<dyn Fn(usize, &mut Window, &mut App)>;

pub struct MessageText {
    id: ElementId,
    text: SharedString,
    styled: StyledText,
    /// Where it comes in the chat, so a selection copies in reading order.
    order: u64,
    selection: Hsla,
    /// Byte ranges of the text.
    links: Rc<[Range<usize>]>,
    on_link: Option<LinkHandler>,
}

impl MessageText {
    /// `id` must stay with this paragraph while it's on screen, as its part
    /// of the selection is kept under it. `selection` is the colour selected
    /// text is drawn on.
    pub fn new(
        id: impl Into<ElementId>,
        text: impl Into<SharedString>,
        runs: Vec<TextRun>,
        selection: Hsla,
    ) -> Self {
        let text = text.into();
        Self {
            id: id.into(),
            styled: StyledText::new(text.clone()).with_runs(runs),
            text,
            order: 0,
            selection,
            links: Rc::from([]),
            on_link: None,
        }
    }

    /// Its place among the paragraphs of the chat.
    pub fn order(mut self, order: u64) -> Self {
        self.order = order;
        self
    }

    /// `links` are byte ranges of the text; a click on one, not a drag,
    /// calls `on_link` with its index.
    pub fn links(
        mut self,
        links: Vec<Range<usize>>,
        on_link: impl Fn(usize, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.links = links.into();
        self.on_link = Some(Rc::new(on_link));
        self
    }

    /// The cursor, and opening links: an I-beam over the text, a hand over a
    /// link, and a click on one opens it.
    fn interact(&self, layout: &TextLayout, hitbox: &Hitbox, state: &State, window: &mut Window) {
        let Some(on_link) = self.on_link.clone() else {
            window.set_cursor_style(CursorStyle::IBeam, hitbox);
            return;
        };
        let link_at = {
            let (links, layout) = (self.links.clone(), layout.clone());
            Rc::new(move |position: Point<Pixels>| {
                let ix = layout.index_for_position(position).ok()?;
                links.iter().position(|link| link.contains(&ix))
            })
        };
        let on_a_link = hitbox.is_hovered(window) && link_at(window.mouse_position()).is_some();
        window.set_cursor_style(
            if on_a_link {
                CursorStyle::PointingHand
            } else {
                CursorStyle::IBeam
            },
            hitbox,
        );
        // Draw again when the pointer goes onto a link or off it, for the
        // cursor.
        window.on_mouse_event({
            let (hitbox, hovered, link_at) =
                (hitbox.clone(), state.hovered.clone(), link_at.clone());
            move |event: &MouseMoveEvent, phase, window, _| {
                if !phase.bubble() {
                    return;
                }
                let now = hitbox
                    .is_hovered(window)
                    .then(|| link_at(event.position))
                    .flatten();
                if hovered.replace(now) != now {
                    window.refresh();
                }
            }
        });
        window.on_mouse_event({
            let (hitbox, pressed, link_at) =
                (hitbox.clone(), state.pressed.clone(), link_at.clone());
            move |event: &MouseDownEvent, phase, window, _| {
                if phase.bubble() && event.button == MouseButton::Left && hitbox.is_hovered(window)
                {
                    // A double click selects a word, even on a link.
                    pressed.set(
                        (event.click_count == 1)
                            .then(|| link_at(event.position))
                            .flatten(),
                    );
                }
            }
        });
        window.on_mouse_event({
            let (hitbox, pressed) = (hitbox.clone(), state.pressed.clone());
            move |event: &MouseUpEvent, phase, window, cx| {
                if !phase.bubble() || event.button != MouseButton::Left {
                    return;
                }
                let Some(link) = pressed.take() else { return };
                // Pressed and let go on the same link, and not dragged to
                // select.
                if hitbox.is_hovered(window)
                    && link_at(event.position) == Some(link)
                    && !TextSelection::has_selection(window, cx)
                {
                    on_link(link, window, cx);
                }
            }
        });
    }
}

/// What a paragraph keeps from frame to frame, under its ID. The selection
/// layer drops a selection once a paragraph at either end of it is no
/// longer drawn, so the handle need live no longer than that.
struct Retained {
    state: State,
    /// The text the handle copies when the paragraph is selected but not
    /// drawn.
    text: SharedString,
    // A drag changes the selection without a frame of its own.
    _refresh: Subscription,
}

#[derive(Clone)]
pub struct State {
    handle: TextSelectionHandle,
    /// The link pressed, until the button comes up.
    pressed: Rc<Cell<Option<usize>>>,
    /// The link under the pointer.
    hovered: Rc<Cell<Option<usize>>>,
}

impl Element for MessageText {
    type RequestLayoutState = State;
    type PrepaintState = Hitbox;

    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        global_id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, State) {
        let state = window.with_element_state(
            global_id.expect("MessageText has an ID"),
            |retained: Option<Retained>, window| {
                let mut retained = retained.unwrap_or_else(|| {
                    let handle = TextSelectionHandle::new(self.text.to_string(), cx);
                    let refresh = handle.refresh_window_on_change(window, cx);
                    Retained {
                        state: State {
                            handle,
                            pressed: Rc::default(),
                            hovered: Rc::default(),
                        },
                        text: self.text.clone(),
                        _refresh: refresh,
                    }
                });
                // Edited since.
                if retained.text != self.text {
                    retained
                        .state
                        .handle
                        .set_fallback_copy_text(self.text.to_string(), cx);
                    retained.text = self.text.clone();
                }
                (retained.state.clone(), retained)
            },
        );
        let (layout_id, ()) = self
            .styled
            .request_layout(global_id, inspector_id, window, cx);
        (layout_id, state)
    }

    fn prepaint(
        &mut self,
        global_id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        state: &mut State,
        window: &mut Window,
        cx: &mut App,
    ) -> Hitbox {
        self.styled
            .prepaint(global_id, inspector_id, bounds, &mut (), window, cx);
        let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
        let registration = TextSelectionRegistration::new(hitbox.clone(), bounds)
            .with_document_order(self.order)
            .with_text_bounds(vec![bounds])
            .with_rendered_element(&state.handle, window, cx);
        state.handle.register(registration, window, cx);
        hitbox
    }

    fn paint(
        &mut self,
        global_id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        state: &mut State,
        hitbox: &mut Hitbox,
        window: &mut Window,
        cx: &mut App,
    ) {
        let layout = self.styled.layout().clone();
        let projection = state.handle.update_runs(
            &[
                TextSelectionRun::new(self.text.clone(), layout.clone(), bounds)
                    .with_document_order(self.order),
            ],
            cx,
        );
        for range in projection.ranges().iter().flatten() {
            paint_selection(&layout, range.clone(), self.selection, window);
        }
        self.styled.paint(
            global_id,
            inspector_id,
            bounds,
            &mut (),
            &mut (),
            window,
            cx,
        );
        self.interact(&layout, hitbox, state, window);
    }
}

/// The background of `range`: from its start to the end of its first line,
/// the lines between in full, and its last line up to its end.
fn paint_selection(layout: &TextLayout, range: Range<usize>, color: Hsla, window: &mut Window) {
    let (Some(start), Some(end)) = (
        layout.position_for_index(range.start),
        layout.position_for_index(range.end),
    ) else {
        return;
    };
    let line = layout.line_height();
    let bounds = layout.bounds();
    let mut quads = Vec::with_capacity(3);
    if start.y == end.y {
        quads.push(Bounds::from_corners(start, Point::new(end.x, end.y + line)));
    } else {
        quads.push(Bounds::from_corners(
            start,
            Point::new(bounds.right(), start.y + line),
        ));
        if end.y > start.y + line {
            quads.push(Bounds::from_corners(
                Point::new(bounds.left(), start.y + line),
                Point::new(bounds.right(), end.y),
            ));
        }
        quads.push(Bounds::from_corners(
            Point::new(bounds.left(), end.y),
            Point::new(end.x, end.y + line),
        ));
    }
    for bounds in quads {
        window.paint_quad(PaintQuad {
            bounds,
            background: color.into(),
            corner_radii: Corners::default(),
            border_widths: Edges::default(),
            border_color: transparent_black(),
            border_style: BorderStyle::default(),
        });
    }
}
