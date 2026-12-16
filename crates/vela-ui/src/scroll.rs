//! Native overflow:auto geometry. Vela reserves its eight-point gutter only
//! while the content overflows the scrolling axis, and decides that from the
//! scroll maximum alone: the space the gutter itself reserves must never feed
//! back into the decision. Callers that already know the content height can
//! declare it up front with [`AutoScroll::with_gutter`], so the frame that
//! mounts the content already paints its final layout.
use gpui::{prelude::*, *};
use std::{cell::RefCell, rc::Rc, time::Instant};

fn list_scroll_maximum(list: &ListState, padding: Pixels) -> Pixels {
    // GPUI's scrollbar maximum omits padding. Its wheel and scrollbar input
    // both accept offsets through the padded extent.
    let height = list.viewport_bounds().size.height;
    if height <= px(0.) {
        return px(0.);
    }
    (list.offset_for_item(list.item_count()) + padding - height).max(px(0.))
}

pub(crate) fn list_distance_from_bottom(list: &ListState, padding: Pixels) -> Pixels {
    (list_scroll_maximum(list, padding) + list.scroll_px_offset_for_scrollbar().y).max(px(0.))
}

/// Read only after a native user-scroll callback has released the list borrow.
/// A content/height update alone must never use this to resume following.
pub(crate) fn list_at_live_edge(list: &ListState, padding: Pixels) -> bool {
    list_distance_from_bottom(list, padding) == px(0.)
}

pub(crate) fn observe_list_scroll(
    event: &ListScrollEvent,
    cx: &mut App,
    callback: impl FnOnce(bool, &mut App) + 'static,
) {
    // GPUI invokes this only for user wheel input, while its ListState RefCell
    // is borrowed. `is_scrolled` describes an explicit logical offset, not
    // whether input occurred: bottom-aligned lists clear it at the live edge.
    // Deliver that final event too, so a reader can resume by scrolling down.
    let following = event.is_following_tail;
    cx.defer(move |cx| callback(following, cx));
}

/// Compatibility wrapper for transcript hosts that used to replace discrete
/// wheel ticks. Scrolling is applied by the native list during event dispatch,
/// so the wrapper is now a pass-through; it remains until the last host moves
/// to the native list's own wheel handling.
#[derive(Clone, Default)]
pub(crate) struct TranscriptWheelInput;

impl TranscriptWheelInput {
    pub(crate) fn wrap(&self, _list: ListState, child: AnyElement) -> AnyElement {
        child
    }
}

/// Velocity decay constant for the editor's wheel glide. A notch's injected
/// speed decays by 1/e over this interval, and consecutive notches add speed
/// rather than restarting the motion.
const WHEEL_TIME_CONSTANT: f32 = 0.1;
/// A notch injects enough speed to cross its own distance in roughly
/// two-thirds of the decay constant, so one detent lands in ~110ms instead of
/// creeping asymptotically toward its target.
const WHEEL_IMPULSE: f32 = 1.5;
/// Bound the integrated interval after a missed frame. The exponential is
/// otherwise exact, but a long window stall would otherwise land as a jump.
const WHEEL_MAX_FRAME: f32 = 0.032;
/// Hard ceiling on one frame's movement, independent of how much distance was
/// queued while the window was unavailable.
const WHEEL_MAX_STEP: Pixels = px(48.);
/// Sub-pixel remainder applied as the final step, so an animation cannot keep
/// scheduling frames forever for a fraction of a point.
const WHEEL_SETTLE: f32 = 0.01;

/// Velocity-based wheel glide used by the native editor. Wheel distance is
/// integrated against a decaying velocity instead of being eased as a
/// remaining-distance fraction, so a burst adds momentum and consecutive
/// notches merge into one continuous motion. The curve is an exponentially
/// decaying velocity (the critically damped limit): it never reverses, never
/// overshoots, and its per-frame steps shrink monotonically until the target is
/// reached.
#[derive(Default)]
pub(crate) struct WheelMotion {
    /// Signed distance still owed to the accumulated target.
    remaining: Pixels,
    /// Current signed speed in pixels per second.
    velocity: f32,
    animation: Option<(Rc<()>, Instant)>,
}

impl WheelMotion {
    pub(crate) fn is_running(&self) -> bool {
        self.animation.is_some()
    }

    pub(crate) fn cancel(&mut self) {
        self.remaining = px(0.);
        self.velocity = 0.;
        self.animation = None;
    }

    pub(crate) fn queue(&mut self, distance: Pixels, now: Instant) -> Option<Rc<()>> {
        if distance == px(0.) {
            return None;
        }
        // A tick against the pending direction starts a new glide from the
        // current offset; it must not first finish the abandoned movement.
        let reversing = (self.remaining != px(0.)
            && (self.remaining > px(0.)) != (distance > px(0.)))
            || (self.velocity != 0. && (self.velocity > 0.) != (distance > px(0.)));
        if reversing {
            self.remaining = px(0.);
            self.velocity = 0.;
        }
        self.remaining += distance;
        self.velocity += f32::from(distance) * WHEEL_IMPULSE / WHEEL_TIME_CONSTANT;
        if self.is_running() {
            return None;
        }
        let token = Rc::new(());
        self.animation = Some((token.clone(), now));
        Some(token)
    }

    pub(crate) fn advance(&mut self, token: &Rc<()>, now: Instant) -> Option<Pixels> {
        let (running, last_frame) = self.animation.as_mut()?;
        if !Rc::ptr_eq(running, token) {
            return None;
        }
        let elapsed = now.saturating_duration_since(*last_frame).as_secs_f32();
        *last_frame = now;
        if elapsed <= 0. {
            return Some(px(0.));
        }
        let elapsed = elapsed.min(WHEEL_MAX_FRAME);
        let decay = (-elapsed / WHEEL_TIME_CONSTANT).exp();
        // Exact integral of `velocity * e^(-t / time_constant)` over the
        // frame, so the glide is frame-rate independent.
        let travel = self.velocity * WHEEL_TIME_CONSTANT * (1. - decay);
        let travel = travel.clamp(-f32::from(WHEEL_MAX_STEP), f32::from(WHEEL_MAX_STEP));
        self.velocity *= decay;
        let remaining = f32::from(self.remaining);
        let after = remaining - travel;
        let finished = after.abs() <= WHEEL_SETTLE
            || (remaining > 0. && after <= 0.)
            || (remaining < 0. && after >= 0.);
        if finished {
            let step = self.remaining;
            self.cancel();
            Some(step)
        } else {
            self.remaining = px(after);
            Some(px(travel))
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct AutoScrollHandle(Rc<RefCell<ScrollState>>);
#[derive(Default)]
struct ScrollState {
    scroll: ScrollHandle,
    gutter: bool,
    dragging: Option<Pixels>,
    hovered: bool,
}
impl ScrollState {
    /// A gutter is needed exactly when the content overflows the scrolling
    /// axis. Decide from the scroll maximum alone: the previous comparison
    /// included the whole viewport size, so the cross-axis space the gutter
    /// itself reserves read as a content change. That removed the gutter to
    /// re-probe, the next frame re-added it, and every row re-truncated on the
    /// way; with a parent probe (or a clamped section) the two states could
    /// alternate for as long as frames were drawn.
    fn observe_overflow(&mut self, maximum: Pixels) -> bool {
        let needed = maximum > px(0.);
        if self.gutter == needed {
            return false;
        }
        self.gutter = needed;
        true
    }
}
impl AutoScrollHandle {
    /// Share the native offset with virtual rows and keyboard navigation.
    pub(crate) fn native_handle(&self) -> ScrollHandle {
        self.0.borrow().scroll.clone()
    }
    /// Reveal a focused control that is not already fully visible.
    /// Returns whether the offset moved so callers only schedule the follow-up
    /// frame for a real scroll: a still-visible row must never nudge the list
    /// on a plain re-render.
    pub fn reveal(&self, bounds: Bounds<Pixels>) -> bool {
        let state = self.0.borrow();
        let viewport = state.scroll.bounds();
        if bounds.top() >= viewport.top() && bounds.bottom() <= viewport.bottom() {
            return false;
        }
        // The reference exposes partially visible controls at the nearest edge,
        // and centers wholly hidden controls, clamped to the scroll range.
        let delta = if bounds.bottom() <= viewport.top() || bounds.top() >= viewport.bottom() {
            bounds.center().y - viewport.center().y
        } else if bounds.top() < viewport.top() {
            bounds.top() - viewport.top()
        } else {
            bounds.bottom() - viewport.bottom()
        };
        let max = state.scroll.max_offset().y;
        let offset = state.scroll.offset().y;
        let next = (offset - delta).clamp(-max, px(0.));
        if next == offset {
            return false;
        }
        state.scroll.set_offset(point(px(0.), next));
        true
    }
}

type FocusBuild = Box<dyn FnOnce(&FocusHandle) -> AnyElement>;
pub(crate) struct FocusState {
    focus: FocusHandle,
    was_focused: bool,
}
/// Keep focus ownership stable across renders and reveal only when focus enters.
/// Wheel scrolling must remain possible while a control retains keyboard focus.
pub(crate) struct FocusReveal {
    id: ElementId,
    scroll: AutoScrollHandle,
    focus: Option<FocusHandle>,
    enabled: bool,
    build: Option<FocusBuild>,
}
impl FocusReveal {
    pub fn input(
        id: impl Into<ElementId>,
        scroll: AutoScrollHandle,
        focus: FocusHandle,
        input: impl IntoElement + 'static,
    ) -> Self {
        Self::element(id, scroll, focus, input)
    }

    pub fn element(
        id: impl Into<ElementId>,
        scroll: AutoScrollHandle,
        focus: FocusHandle,
        element: impl IntoElement + 'static,
    ) -> Self {
        Self {
            id: id.into(),
            scroll,
            focus: Some(focus),
            enabled: true,
            build: Some(Box::new(move |_| element.into_any_element())),
        }
    }
}
pub(crate) fn focus_control<E>(
    id: impl Into<ElementId>,
    scroll: AutoScrollHandle,
    enabled: bool,
    control: E,
) -> FocusReveal
where
    E: StatefulInteractiveElement + IntoElement + 'static,
{
    control_reveal(id, scroll, None, enabled, control)
}
pub(crate) fn focused_control<E>(
    id: impl Into<ElementId>,
    scroll: AutoScrollHandle,
    focus: FocusHandle,
    control: E,
) -> FocusReveal
where
    E: StatefulInteractiveElement + IntoElement + 'static,
{
    control_reveal(id, scroll, Some(focus), true, control)
}
fn control_reveal<E>(
    id: impl Into<ElementId>,
    scroll: AutoScrollHandle,
    focus: Option<FocusHandle>,
    enabled: bool,
    control: E,
) -> FocusReveal
where
    E: StatefulInteractiveElement + IntoElement + 'static,
{
    FocusReveal {
        id: id.into(),
        scroll,
        focus,
        enabled,
        build: Some(Box::new(move |focus| {
            let theme = crate::theme::Theme::default();
            control
                .track_focus(focus)
                .focus_visible(move |style| {
                    style.shadow(vec![
                        BoxShadow::new(px(0.), px(0.), theme.accent.into()).spread_radius(px(2.)),
                        BoxShadow::new(px(0.), px(0.), theme.panel.into()).spread_radius(px(1.)),
                    ])
                })
                .into_any_element()
        })),
    }
}
impl IntoElement for FocusReveal {
    type Element = Self;
    fn into_element(self) -> Self {
        self
    }
}
impl Element for FocusReveal {
    type RequestLayoutState = (AnyElement, Rc<RefCell<FocusState>>);
    type PrepaintState = ();
    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
    }
    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }
    fn request_layout(
        &mut self,
        id: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let state =
            window.with_element_state(id.expect("focus reveal has a stable id"), |state, _| {
                let state: Rc<RefCell<FocusState>> = state.unwrap_or_else(|| {
                    Rc::new(RefCell::new(FocusState {
                        focus: self
                            .focus
                            .clone()
                            .unwrap_or_else(|| cx.focus_handle().tab_stop(self.enabled)),
                        was_focused: false,
                    }))
                });
                (state.clone(), state)
            });
        if self.focus.is_none() {
            let mut state = state.borrow_mut();
            state.focus = state.focus.clone().tab_stop(self.enabled);
        }
        let mut child =
            self.build.take().expect("focus control is laid out once")(&state.borrow().focus);
        (child.request_layout(window, cx), (child, state))
    }
    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        state: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let _ = state.0.prepaint(window, cx);
        let mut focus = state.1.borrow_mut();
        let focused = focus.focus.is_focused(window);
        // Reveal only when focus enters, never on a re-render that merely
        // recreates the row. A no-op reveal must not schedule another frame.
        if focused && !focus.was_focused && self.scroll.reveal(bounds) {
            window.on_next_frame(|window, _| window.refresh());
        }
        focus.was_focused = focused;
    }
    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        state: &mut Self::RequestLayoutState,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        state.0.paint(window, cx);
    }
}
/// A fixed gutter and an overflow-only draggable thumb for virtualized lists.
/// Metrics are sampled after child prepaint, outside ListState's borrow.
const LIST_SCROLLBAR_WIDTH: Pixels = px(8.);

#[derive(Clone, Default)]
pub(crate) struct ListViewportHandle(Rc<RefCell<ListViewportState>>);
impl ListViewportHandle {
    pub(crate) fn height(&self) -> Pixels {
        self.0.borrow().viewport_height.max(px(1.))
    }
}
#[derive(Default)]
struct ListViewportState {
    viewport_height: Pixels,
    dragging: Option<ListDrag>,
    hovered: bool,
}
#[derive(Clone, Copy)]
struct ListDrag {
    grab: Pixels,
    maximum: Pixels,
}

type ListBuild = Box<dyn FnOnce(Pixels) -> AnyElement>;
type ListObserver = Rc<dyn Fn(&ListState, &mut Window, &mut App)>;
pub(crate) struct ListViewport {
    handle: ListViewportHandle,
    list: ListState,
    padding: Pixels,
    build: Option<ListBuild>,
    on_scroll: Option<ListObserver>,
}
impl ListViewport {
    pub fn new(
        handle: ListViewportHandle,
        list: ListState,
        build: impl FnOnce(Pixels) -> AnyElement + 'static,
    ) -> Self {
        Self {
            handle,
            list,
            padding: px(0.),
            build: Some(Box::new(build)),
            on_scroll: None,
        }
    }
    pub fn with_padding(mut self, padding: Pixels) -> Self {
        self.padding = padding;
        self
    }

    pub fn on_scroll(
        mut self,
        callback: impl Fn(&ListState, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_scroll = Some(Rc::new(callback));
        self
    }
}
impl IntoElement for ListViewport {
    type Element = Self;
    fn into_element(self) -> Self {
        self
    }
}
impl Element for ListViewport {
    type RequestLayoutState = AnyElement;
    type PrepaintState = Pixels;
    fn id(&self) -> Option<ElementId> {
        None
    }
    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }
    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, AnyElement) {
        let mut child = self.build.take().expect("list viewport is laid out once")(LIST_SCROLLBAR_WIDTH);
        (child.request_layout(window, cx), child)
    }
    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        child: &mut AnyElement,
        window: &mut Window,
        cx: &mut App,
    ) -> Pixels {
        let _ = child.prepaint(window, cx);
        let mut state = self.handle.0.borrow_mut();
        let maximum = state.dragging.map_or_else(
            || list_scroll_maximum(&self.list, self.padding),
            |drag| drag.maximum,
        );
        state.viewport_height = bounds.size.height;
        if maximum > px(0.) {
            let _ = window.insert_hitbox(
                Bounds::new(
                    point(bounds.right() - LIST_SCROLLBAR_WIDTH, bounds.top()),
                    size(LIST_SCROLLBAR_WIDTH, bounds.size.height),
                ),
                HitboxBehavior::Normal,
            );
        } else {
            state.hovered = false;
            if state.dragging.take().is_some() {
                self.list.scrollbar_drag_ended();
            }
        }
        maximum
    }
    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        child: &mut AnyElement,
        maximum: &mut Pixels,
        window: &mut Window,
        cx: &mut App,
    ) {
        child.paint(window, cx);
        let state = self.handle.0.borrow();
        let maximum = *maximum;
        if maximum <= px(0.) {
            return;
        }
        let track = Bounds::new(
            point(bounds.right() - LIST_SCROLLBAR_WIDTH, bounds.top()),
            size(LIST_SCROLLBAR_WIDTH, bounds.size.height),
        );
        let height = (bounds.size.height * (bounds.size.height / (bounds.size.height + maximum)))
            .max(px(18.))
            .min(bounds.size.height);
        let top = (-self.list.scroll_px_offset_for_scrollbar().y / maximum).clamp(0., 1.)
            * (track.size.height - height);
        let thumb = Bounds::new(
            point(track.left(), track.top() + top),
            size(track.size.width, height),
        );
        let hovered = state.hovered;
        drop(state);
        window.paint_quad(quad(
            thumb.inset(px(2.)),
            (thumb.size.width.min(thumb.size.height) - px(4.)).max(px(0.)) / 2.,
            rgba(if hovered { 0xffffff3d } else { 0xffffff24 }),
            Edges::all(px(0.)),
            transparent_black(),
            BorderStyle::Solid,
        ));
        let view = window.current_view();
        let handle = self.handle.clone();
        let list = self.list.clone();
        let observer = self.on_scroll.clone();
        window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
            if !phase.bubble()
                || event.button != MouseButton::Left
                || !track.contains(&event.position)
            {
                return;
            }
            if thumb.contains(&event.position) {
                handle.0.borrow_mut().dragging = Some(ListDrag {
                    grab: event.position.y - thumb.top(),
                    maximum,
                });
                list.scrollbar_drag_started();
            } else {
                let step = track.size.height
                    * 0.875
                    * if event.position.y < thumb.top() {
                        -1.
                    } else {
                        1.
                    };
                let offset =
                    (-list.scroll_px_offset_for_scrollbar().y + step).clamp(px(0.), maximum);
                list.set_offset_from_scrollbar(point(px(0.), -offset));
            }
            if let Some(observer) = &observer {
                observer(&list, window, cx);
            }
            cx.notify(view);
            cx.stop_propagation();
        });
        let handle = self.handle.clone();
        let list = self.list.clone();
        let observer = self.on_scroll.clone();
        window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
            if !phase.bubble() {
                return;
            }
            let mut state = handle.0.borrow_mut();
            let hovered = track.contains(&event.position);
            if state.hovered != hovered {
                state.hovered = hovered;
                cx.notify(view);
            }
            if let Some(drag) = state.dragging {
                let travel = track.size.height - thumb.size.height;
                if travel > px(0.) {
                    let fraction = ((event.position.y - track.top() - drag.grab) / travel).clamp(0., 1.);
                    list.set_offset_from_scrollbar(point(px(0.), -maximum * fraction));
                    if let Some(observer) = &observer {
                        observer(&list, window, cx);
                    }
                    cx.notify(view);
                    cx.stop_propagation();
                }
            }
        });
        let handle = self.handle.clone();
        let list = self.list.clone();
        window.on_mouse_event(move |event: &MouseUpEvent, phase, _, cx| {
            if phase.bubble()
                && event.button == MouseButton::Left
                && handle.0.borrow_mut().dragging.take().is_some()
            {
                list.scrollbar_drag_ended();
                cx.notify(view);
                cx.stop_propagation();
            }
        });
    }
}

type Build = Box<dyn FnOnce(ScrollHandle, Pixels) -> AnyElement>;
#[derive(Clone, Copy)]
enum Axis {
    Vertical,
    Horizontal,
}
impl Axis {
    fn extent(self, size: Size<Pixels>) -> Pixels {
        match self {
            Self::Vertical => size.height,
            Self::Horizontal => size.width,
        }
    }
    fn coordinate(self, point: Point<Pixels>) -> Pixels {
        match self {
            Self::Vertical => point.y,
            Self::Horizontal => point.x,
        }
    }
    fn offset(self, value: Pixels) -> Point<Pixels> {
        match self {
            Self::Vertical => point(px(0.), value),
            Self::Horizontal => point(value, px(0.)),
        }
    }
    fn track(self, bounds: Bounds<Pixels>) -> Bounds<Pixels> {
        match self {
            Self::Vertical => Bounds::new(
                point(bounds.right() - px(8.), bounds.top()),
                size(px(8.), bounds.size.height),
            ),
            Self::Horizontal => Bounds::new(
                point(bounds.left(), bounds.bottom() - px(8.)),
                size(bounds.size.width, px(8.)),
            ),
        }
    }
    fn thumb(self, track: Bounds<Pixels>, offset: Pixels, length: Pixels) -> Bounds<Pixels> {
        match self {
            Self::Vertical => Bounds::new(
                track.origin + point(px(0.), offset),
                size(track.size.width, length),
            ),
            Self::Horizontal => Bounds::new(
                track.origin + point(offset, px(0.)),
                size(length, track.size.height),
            ),
        }
    }
}
type GutterChanged = Rc<dyn Fn(&mut App)>;
pub(crate) struct AutoScroll {
    state: AutoScrollHandle,
    build: Option<Build>,
    axis: Axis,
    gutter_changed: Option<GutterChanged>,
}
impl AutoScroll {
    pub fn new(
        state: AutoScrollHandle,
        build: impl FnOnce(ScrollHandle, Pixels) -> AnyElement + 'static,
    ) -> Self {
        Self {
            state,
            build: Some(Box::new(build)),
            axis: Axis::Vertical,
            gutter_changed: None,
        }
    }
    /// Declare this frame's gutter from content the caller already measures.
    /// A custom element can only observe overflow after its layout, so a
    /// section whose content changes on the same frame would otherwise paint
    /// one frame without a scrollbar and re-truncate everything on the next.
    /// The geometry check still corrects a wrong declaration one frame later,
    /// but a decision derived from height alone cannot disagree with itself.
    pub fn with_gutter(self, gutter: bool) -> Self {
        self.state.0.borrow_mut().gutter = gutter;
        self
    }
    pub fn horizontal(
        state: AutoScrollHandle,
        build: impl FnOnce(ScrollHandle, Pixels) -> AnyElement + 'static,
    ) -> Self {
        Self {
            axis: Axis::Horizontal,
            ..Self::new(state, build)
        }
    }
    pub fn on_gutter_change(mut self, changed: impl Fn(&mut App) + 'static) -> Self {
        self.gutter_changed = Some(Rc::new(changed));
        self
    }
}
impl IntoElement for AutoScroll {
    type Element = Self;
    fn into_element(self) -> Self {
        self
    }
}
impl Element for AutoScroll {
    type RequestLayoutState = AnyElement;
    type PrepaintState = ();
    fn id(&self) -> Option<ElementId> {
        None
    }
    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }
    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, AnyElement) {
        let state = self.state.0.borrow();
        let mut child = self.build.take().expect("scroll content is laid out once")(
            state.scroll.clone(),
            px(if state.gutter { 8. } else { 0. }),
        );
        drop(state);
        (child.request_layout(window, cx), child)
    }
    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        child: &mut AnyElement,
        window: &mut Window,
        cx: &mut App,
    ) {
        let _ = child.prepaint(window, cx);
        let mut state = self.state.0.borrow_mut();
        let max = self.axis.coordinate(state.scroll.max_offset());
        if matches!(self.axis, Axis::Horizontal) {
            tracing::trace!(?bounds, ?max, gutter = state.gutter, "horizontal scroll geometry");
        }
        let old_gutter = state.gutter;
        if state.observe_overflow(max) {
            window.on_next_frame(|window, _| window.refresh());
        }
        if old_gutter != state.gutter
            && let Some(changed) = self.gutter_changed.clone()
        {
            cx.defer(move |cx| changed(cx));
        }
        if !state.gutter || max <= px(0.) {
            state.dragging = None;
            state.hovered = false;
        }
        if state.gutter && max > px(0.) {
            let track = self.axis.track(bounds);
            let _ = window.insert_hitbox(track, HitboxBehavior::Normal);
        }
    }
    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        child: &mut AnyElement,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        child.paint(window, cx);
        let state = self.state.0.borrow();
        let axis = self.axis;
        let maximum = axis.coordinate(state.scroll.max_offset());
        if !state.gutter || maximum <= px(0.) {
            return;
        }
        let track = axis.track(bounds);
        let viewport = axis.extent(bounds.size);
        let height = (viewport * (viewport / (viewport + maximum)))
            .max(px(18.))
            .min(viewport);
        let top =
            -axis.coordinate(state.scroll.offset()) / maximum * (axis.extent(track.size) - height);
        let thumb = axis.thumb(track, top, height);
        let hovered = state.hovered;
        drop(state);
        window.paint_quad(quad(
            thumb.inset(px(2.)),
            (thumb.size.width.min(thumb.size.height) - px(4.)).max(px(0.)) / 2.,
            rgba(if hovered { 0xffffff3d } else { 0xffffff24 }),
            Edges::all(px(0.)),
            transparent_black(),
            BorderStyle::Solid,
        ));

        let down = self.state.clone();
        window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
            if !phase.bubble()
                || event.button != MouseButton::Left
                || !track.contains(&event.position)
            {
                return;
            }
            let mut state = down.0.borrow_mut();
            if thumb.contains(&event.position) {
                state.dragging =
                    Some(axis.coordinate(event.position) - axis.coordinate(thumb.origin));
            } else {
                let step = axis.extent(track.size)
                    * 0.875
                    * if axis.coordinate(event.position) < axis.coordinate(thumb.origin) {
                        -1.
                    } else {
                        1.
                    };
                let top = (-axis.coordinate(state.scroll.offset()) + step).clamp(px(0.), maximum);
                state.scroll.set_offset(axis.offset(-top));
            }
            window.refresh();
            cx.stop_propagation();
        });
        let moved = self.state.clone();
        window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
            if !phase.bubble() {
                return;
            }
            let mut state = moved.0.borrow_mut();
            let hovered = track.contains(&event.position);
            if state.hovered != hovered {
                state.hovered = hovered;
                window.refresh();
            }
            if let Some(grab) = state.dragging {
                let travel = axis.extent(track.size) - axis.extent(thumb.size);
                if travel > px(0.) {
                    let fraction =
                        ((axis.coordinate(event.position) - axis.coordinate(track.origin) - grab)
                            / travel)
                            .clamp(0., 1.);
                    state.scroll.set_offset(axis.offset(-maximum * fraction));
                    window.refresh();
                    cx.stop_propagation();
                }
            }
        });
        let up = self.state.clone();
        window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
            if phase.bubble()
                && event.button == MouseButton::Left
                && up.0.borrow_mut().dragging.take().is_some()
            {
                window.refresh();
                cx.stop_propagation();
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::{AutoScroll, AutoScrollHandle, focus_control};
    use gpui::{
        Bounds, Context, IntoElement, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
        Pixels, Render, TestAppContext, Window, canvas, div, point, prelude::*, px, size,
    };
    use std::{cell::RefCell, rc::Rc};
    struct ListFixture(gpui::ListState);
    struct ViewportFixture {
        list: gpui::ListState,
        handle: super::ListViewportHandle,
        padding: Pixels,
    }
    impl Render for ViewportFixture {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let list = self.list.clone();
            let padding = self.padding;
            div().size_full().child(super::ListViewport::new(
                self.handle.clone(),
                list.clone(),
                move |gutter| {
                    div()
                        .size_full()
                        .pr(gutter)
                        .child(
                            gpui::list(list, |index, _, _| {
                                div()
                                    .h(px(20.))
                                    .child(format!("row {index}"))
                                    .into_any_element()
                            })
                            .size_full()
                            .pb(padding),
                        )
                        .into_any_element()
                },
            ).with_padding(padding))
        }
    }
    #[gpui::test]
    fn virtual_transcript_width_is_stable_as_overflow_appears_and_disappears(cx: &mut TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| ViewportFixture {
            list: gpui::ListState::new(2, gpui::ListAlignment::Top, px(100.))
                .with_uniform_item_height(px(20.)),
            handle: super::ListViewportHandle::default(),
            padding: px(0.),
        });
        let draw = |cx: &mut gpui::VisualTestContext, height| {
            cx.simulate_resize(size(px(300.), height));
            for _ in 0..6 {
                cx.draw(point(px(0.), px(0.)), size(px(300.), height), |_, _| {
                    view.clone().into_any_element()
                });
            }
        };
        draw(cx, px(200.));
        let initial = view.read_with(cx, |view, _| {
            assert_eq!(view.list.max_offset_for_scrollbar().y, px(0.));
            view.list.viewport_bounds()
        });
        for (rows, overflowing) in [(50, true), (2, false), (53, true), (2, false)] {
            view.update(cx, |view, cx| {
                view.list.reset_with_uniform_height(rows, px(20.));
                cx.notify();
            });
            cx.draw(point(px(0.), px(0.)), size(px(300.), px(200.)), |_, _| {
                view.clone().into_any_element()
            });
            view.read_with(cx, |view, _| {
                assert_eq!(view.list.max_offset_for_scrollbar().y > px(0.), overflowing);
                assert_eq!(view.list.viewport_bounds(), initial);
            });
        }
        view.update(cx, |view, cx| {
            view.list.reset_with_uniform_height(50, px(20.));
            cx.notify();
        });
        draw(cx, px(200.));
        view.read_with(cx, |view, _| {
            assert!(view.list.max_offset_for_scrollbar().y > px(0.));
            assert_eq!(view.list.viewport_bounds(), initial);
        });
        draw(cx, px(1600.));
        view.read_with(cx, |view, _| {
            assert_eq!(view.list.max_offset_for_scrollbar().y, px(0.));
            assert_eq!(view.list.viewport_bounds().size.width, initial.size.width);
        });
    }
    #[gpui::test]
    fn virtual_transcript_thumb_can_drag_through_padded_overflow(cx: &mut TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| ViewportFixture {
            list: gpui::ListState::new(10, gpui::ListAlignment::Top, px(100.)).measure_all(),
            handle: super::ListViewportHandle::default(),
            padding: px(48.),
        });
        cx.simulate_resize(size(px(300.), px(200.)));
        cx.draw(point(px(0.), px(0.)), size(px(300.), px(200.)), |_, _| {
            view.clone().into_any_element()
        });
        view.read_with(cx, |view, _| {
            assert_eq!(view.list.max_offset_for_scrollbar().y, px(0.));
            assert_eq!(super::list_distance_from_bottom(&view.list, view.padding), px(48.));
        });
        cx.simulate_event(MouseDownEvent {
            position: point(px(296.), px(40.)),
            button: MouseButton::Left,
            ..Default::default()
        });
        cx.simulate_event(MouseMoveEvent {
            position: point(px(296.), px(195.)),
            pressed_button: Some(MouseButton::Left),
            ..Default::default()
        });
        cx.simulate_event(MouseUpEvent {
            position: point(px(296.), px(195.)),
            button: MouseButton::Left,
            ..Default::default()
        });
        view.read_with(cx, |view, _| {
            assert!(super::list_at_live_edge(&view.list, view.padding));
            assert!(!view.list.is_scrollbar_dragging());
        });
    }

    impl Render for ListFixture {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size_full().child(
                gpui::list(self.0.clone(), |index, _, _| {
                    div()
                        .h(px(40.))
                        .child(format!("row {index}"))
                        .into_any_element()
                })
                .size_full(),
            )
        }
    }
    #[gpui::test]
    fn transcript_wheel_observer_reads_tail_after_list_releases_its_mutable_borrow(
        cx: &mut TestAppContext,
    ) {
        let observed = Rc::new(RefCell::new(Vec::new()));
        let values = observed.clone();
        let scroll_state = Rc::new(RefCell::new(None::<gpui::ListState>));
        let test_state = scroll_state.clone();
        let (view, cx) = cx.add_window_view(move |_, _| {
            let state = gpui::ListState::new(50, gpui::ListAlignment::Top, px(100.)).measure_all();
            state.set_follow_mode(gpui::FollowMode::Tail);
            let weak_test_state = Rc::downgrade(&test_state);
            state.set_scroll_handler(move |event, _, cx| {
                let values = values.clone();
                let test_state = weak_test_state.upgrade();
                super::observe_list_scroll(event, cx, move |_, _| {
                    if let Some(state) = test_state.as_ref().and_then(|state| state.borrow().clone()) {
                        let following = super::list_at_live_edge(&state, px(0.));
                        values.borrow_mut().push(following);
                        state.set_follow_mode(if following { gpui::FollowMode::Tail } else { gpui::FollowMode::Normal });
                    }
                });
            });
            *test_state.borrow_mut() = Some(state.clone());
            ListFixture(state)
        });
        cx.simulate_resize(size(px(300.), px(200.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(300.), px(200.)), |_, _| {
                view.clone().into_any_element()
            })
        };
        draw(cx);
        cx.simulate_event(gpui::ScrollWheelEvent {
            position: point(px(150.), px(100.)),
            delta: gpui::ScrollDelta::Pixels(point(px(0.), px(200.))),
            ..Default::default()
        });
        draw(cx);
        assert_eq!(observed.borrow().last(), Some(&false));
        assert!(!scroll_state.borrow().as_ref().unwrap().is_following_tail());
        cx.simulate_event(gpui::ScrollWheelEvent {
            position: point(px(150.), px(100.)),
            delta: gpui::ScrollDelta::Pixels(point(px(0.), px(-10000.))),
            ..Default::default()
        });
        draw(cx);
        assert_eq!(observed.borrow().last(), Some(&true));
        assert!(scroll_state.borrow().as_ref().unwrap().is_following_tail());
        cx.simulate_event(gpui::ScrollWheelEvent {
            position: point(px(150.), px(100.)),
            delta: gpui::ScrollDelta::Pixels(point(px(0.), px(10000.))),
            ..Default::default()
        });
        draw(cx);
        assert_eq!(observed.borrow().last(), Some(&false));
    }

    struct WheelFixture {
        list: gpui::ListState,
    }

    impl WheelFixture {
        fn new(rows: usize) -> Self {
            Self {
                list: gpui::ListState::new(rows, gpui::ListAlignment::Top, px(100.))
                    .measure_all(),
            }
        }

        fn offset(&self) -> Pixels {
            let top = self.list.logical_scroll_top();
            self.list.offset_for_item(top.item_ix) + top.offset_in_item
        }
    }

    impl Render for WheelFixture {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let list = self.list.clone();
            div().size_full().child(
                gpui::list(list, |index, _, _| {
                    div()
                        .h(px(40.))
                        .child(format!("row {index}"))
                        .into_any_element()
                })
                .size_full(),
            )
        }
    }

    fn wheel_fixture(
        cx: &mut TestAppContext,
    ) -> (gpui::Entity<WheelFixture>, &mut gpui::VisualTestContext) {
        let (view, cx) = cx.add_window_view(|_, _| WheelFixture::new(200));
        cx.simulate_resize(size(px(300.), px(200.)));
        draw_wheel(&view, cx);
        (view, cx)
    }

    fn wheel_tick(cx: &mut gpui::VisualTestContext, lines: f32) {
        cx.simulate_event(gpui::ScrollWheelEvent {
            position: point(px(150.), px(100.)),
            delta: gpui::ScrollDelta::Lines(point(0., lines)),
            ..Default::default()
        });
    }

    fn draw_wheel(view: &gpui::Entity<WheelFixture>, cx: &mut gpui::VisualTestContext) {
        for _ in 0..2 {
            cx.draw(point(px(0.), px(0.)), size(px(300.), px(200.)), |_, _| {
                view.clone().into_any_element()
            });
        }
    }

    #[gpui::test]
    fn wheel_event_moves_the_list_during_dispatch(cx: &mut TestAppContext) {
        let (view, cx) = wheel_fixture(cx);
        let before = view.read_with(cx, |view, _| view.offset());
        wheel_tick(cx, -1.);
        // The native list's wheel handler runs synchronously during event
        // dispatch. No frame callback, no deferred catch-up: the offset has
        // already moved by the time the input returns.
        assert_eq!(
            view.read_with(cx, |view, _| view.offset()) - before,
            px(20.),
            "one wheel line must move 20 points before any frame is drawn"
        );
        wheel_tick(cx, -3.);
        assert_eq!(
            view.read_with(cx, |view, _| view.offset()) - before,
            px(80.),
            "consecutive ticks add their exact distance during dispatch"
        );
        // Idle frames must not continue the gesture.
        for _ in 0..10 {
            draw_wheel(&view, cx);
        }
        assert_eq!(
            view.read_with(cx, |view, _| view.offset()),
            before + px(80.),
            "a stopped gesture leaves no remaining distance"
        );
    }

    #[gpui::test]
    fn precise_and_reduced_motion_wheel_input_applies_natively(cx: &mut TestAppContext) {
        let (view, cx) = wheel_fixture(cx);
        let before = view.read_with(cx, |view, _| view.offset());
        cx.simulate_event(gpui::ScrollWheelEvent {
            position: point(px(150.), px(100.)),
            delta: gpui::ScrollDelta::Pixels(point(px(0.), px(-120.))),
            ..Default::default()
        });
        assert_eq!(
            view.read_with(cx, |view, _| view.offset()) - before,
            px(120.),
            "trackpad pixels apply their exact distance during dispatch"
        );
        cx.update(|_, cx| cx.set_reduce_motion(true));
        wheel_tick(cx, -3.);
        assert_eq!(
            view.read_with(cx, |view, _| view.offset()) - before,
            px(180.),
            "reduced motion keeps per-event native scrolling"
        );
        for _ in 0..10 {
            draw_wheel(&view, cx);
        }
        assert_eq!(
            view.read_with(cx, |view, _| view.offset()),
            before + px(180.),
            "reduced motion never queues a follow-up animation"
        );
    }

    #[gpui::test]
    fn wheel_ticks_clamp_at_the_edges_without_bouncing(cx: &mut TestAppContext) {
        let (view, cx) = wheel_fixture(cx);
        // At the top, an upward tick is consumed but cannot move.
        wheel_tick(cx, 3.);
        assert_eq!(view.read_with(cx, |view, _| view.offset()), px(0.));
        for _ in 0..4 {
            draw_wheel(&view, cx);
        }
        assert_eq!(view.read_with(cx, |view, _| view.offset()), px(0.));

        let maximum = view.read_with(cx, |view, _| view.list.max_offset_for_scrollbar().y);
        view.update(cx, |view, cx| {
            view.list
                .set_offset_from_scrollbar(point(px(0.), -maximum));
            cx.notify();
        });
        draw_wheel(&view, cx);
        let bottom = view.read_with(cx, |view, _| view.offset());
        wheel_tick(cx, -3.);
        assert_eq!(
            view.read_with(cx, |view, _| view.offset()),
            bottom,
            "the bottom edge clamps in the event frame"
        );
        for _ in 0..4 {
            draw_wheel(&view, cx);
        }
        assert_eq!(
            view.read_with(cx, |view, _| view.offset()),
            bottom,
            "a clamped tick leaves no distance to catch up"
        );
    }

    #[gpui::test]
    fn wheel_burst_lands_on_its_sum_in_the_dispatch_frame(cx: &mut TestAppContext) {
        let (view, cx) = wheel_fixture(cx);
        let before = view.read_with(cx, |view, _| view.offset());
        for _ in 0..3 {
            wheel_tick(cx, -3.);
        }
        assert_eq!(
            view.read_with(cx, |view, _| view.offset()) - before,
            px(180.),
            "three ticks apply their 180-point sum synchronously"
        );
        for _ in 0..10 {
            draw_wheel(&view, cx);
        }
        assert_eq!(
            view.read_with(cx, |view, _| view.offset()),
            before + px(180.),
            "the burst does not overshoot after the last event"
        );
    }

    struct LongScrollFixture {
        list: gpui::ListState,
        renders: Rc<std::cell::Cell<usize>>,
    }

    impl Render for LongScrollFixture {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let renders = self.renders.clone();
            let list = self.list.clone();
            div().size_full().child(
                gpui::list(list, move |index, _, _| {
                    renders.set(renders.get() + 1);
                    div()
                        .h(px(40.))
                        .child(format!("long row {index}"))
                        .into_any_element()
                })
                .size_full(),
            )
        }
    }

    #[gpui::test]
    fn long_transcript_scroll_keeps_per_frame_row_work_bounded(cx: &mut TestAppContext) {
        let renders = Rc::new(std::cell::Cell::new(0));
        let counted = renders.clone();
        let (view, cx) = cx.add_window_view(move |_, _| LongScrollFixture {
            list: gpui::ListState::new(1_000, gpui::ListAlignment::Top, px(100.))
                .measure_all(),
            renders: counted,
        });
        cx.simulate_resize(size(px(300.), px(200.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(300.), px(200.)), |_, _| {
                view.clone().into_any_element()
            });
        };
        let tick = |cx: &mut gpui::VisualTestContext| {
            cx.simulate_event(gpui::ScrollWheelEvent {
                position: point(px(150.), px(100.)),
                delta: gpui::ScrollDelta::Lines(point(0., -1.)),
                ..Default::default()
            });
        };
        draw(cx);
        for _ in 0..4 {
            tick(cx);
            draws_counted(&view, cx, &renders);
        }
        let mut counts = Vec::new();
        for _ in 0..40 {
            tick(cx);
            counts.push(draws_counted(&view, cx, &renders));
        }
        assert!(counts.iter().all(|count| *count > 0), "each scroll frame realized rows");
        let maximum = *counts.iter().max().unwrap();
        let minimum = *counts.iter().min().unwrap();
        assert!(
            maximum <= 20,
            "a 1,000-row scroll must only realize the viewport, got {maximum} rows in one frame"
        );
        assert!(
            maximum - minimum <= 2,
            "per-frame row work must stay constant: {minimum}..{maximum} across {counts:?}"
        );
        view.read_with(cx, |view, _| {
            assert!(view.list.max_offset_for_scrollbar().y > px(30_000.));
        });
    }

    fn draws_counted(
        view: &gpui::Entity<LongScrollFixture>,
        cx: &mut gpui::VisualTestContext,
        renders: &Rc<std::cell::Cell<usize>>,
    ) -> usize {
        renders.set(0);
        cx.draw(point(px(0.), px(0.)), size(px(300.), px(200.)), |_, _| {
            view.clone().into_any_element()
        });
        renders.get()
    }

    struct FocusFixture {
        scroll: AutoScrollHandle,
        first: gpui::FocusHandle,
        last_enabled: bool,
        observed: Rc<RefCell<Option<Bounds<Pixels>>>>,
    }
    impl Render for FocusFixture {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let first = self.first.clone();
            let scroll = self.scroll.clone();
            let observed = self.observed.clone();
            let enabled = self.last_enabled;
            div()
                .size_full()
                .flex()
                .flex_col()
                .on_key_down(crate::input::navigate_focus)
                .child(AutoScroll::new(
                    self.scroll.clone(),
                    move |handle, gutter| {
                        div()
                            .id("focus-scroll")
                            .size_full()
                            .overflow_y_scroll()
                            .track_scroll(&handle)
                            .scrollbar_width(gutter)
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .id("first")
                                    .track_focus(&first)
                                    .h(px(30.))
                                    .flex_shrink_0()
                                    .child("First"),
                            )
                            .child(div().h(px(1000.)).flex_shrink_0())
                            .child(focus_control(
                                "reveal-last",
                                scroll,
                                enabled,
                                div()
                                    .id("last")
                                    .h(px(30.))
                                    .flex_shrink_0()
                                    .relative()
                                    .child("Last")
                                    .child(
                                        canvas(
                                            move |bounds, _, _| {
                                                *observed.borrow_mut() = Some(bounds)
                                            },
                                            |_, _, _, _| {},
                                        )
                                        .absolute()
                                        .size_full(),
                                    ),
                            ))
                            .child(div().h(px(80.)).flex_shrink_0())
                            .into_any_element()
                    },
                ))
        }
    }
    #[gpui::test]
    fn keyboard_focus_reveals_offscreen_controls_without_trapping_manual_scroll(
        cx: &mut TestAppContext,
    ) {
        let observed = Rc::new(RefCell::new(None));
        let measured = observed.clone();
        let (view, cx) = cx.add_window_view(|window, cx| {
            let first = cx.focus_handle().tab_stop(true);
            window.focus(&first, cx);
            FocusFixture {
                scroll: AutoScrollHandle::default(),
                first,
                last_enabled: true,
                observed: measured,
            }
        });
        cx.simulate_resize(size(px(300.), px(200.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            for _ in 0..4 {
                cx.draw(point(px(0.), px(0.)), size(px(300.), px(200.)), |_, _| {
                    view.clone().into_any_element()
                });
            }
        };
        draw(cx);
        assert!(observed.borrow().unwrap().top() > px(200.));
        cx.simulate_keystrokes("tab");
        draw(cx);
        let bounds = observed.borrow().unwrap();
        assert!(
            bounds.top() >= px(0.) && bounds.bottom() <= px(200.),
            "focused control must be visible: {bounds:?}"
        );
        // A user can scroll away without the retained focus snapping it back.
        view.update(cx, |view, _| {
            view.scroll
                .0
                .borrow()
                .scroll
                .set_offset(point(px(0.), px(0.)))
        });
        draw(cx);
        assert!(observed.borrow().unwrap().top() > px(200.));
        cx.simulate_keystrokes("shift-tab");
        draw(cx);
        cx.update(|window, cx| {
            assert!(
                view.read(cx).first.is_focused(window),
                "return to first before partial reveal"
            )
        });
        let hidden_top = observed.borrow().unwrap().top();
        view.update(cx, |view, _| {
            view.scroll
                .0
                .borrow()
                .scroll
                .set_offset(point(px(0.), px(185.) - hidden_top));
        });
        draw(cx);
        assert_eq!(observed.borrow().unwrap().top(), px(185.));
        let partially_visible = observed.borrow().unwrap();
        view.read_with(cx, |view, _| view.scroll.reveal(partially_visible));
        draw(cx);
        let partial = observed.borrow().unwrap();
        assert_eq!(
            partial.top(),
            px(170.),
            "partially visible focus reveals the nearest edge rather than centering"
        );
        assert_eq!(partial.bottom(), px(200.));
        // Disabled controls leave the traversal order even when their stable
        // focus handle was first created in the enabled state.
        view.update(cx, |view, cx| {
            view.last_enabled = false;
            cx.notify();
        });
        draw(cx);
        cx.simulate_keystrokes("tab");
        draw(cx);
        cx.update(|window, cx| assert!(view.read(cx).first.is_focused(window)));
        view.update(cx, |view, cx| {
            view.last_enabled = true;
            cx.notify();
        });
        draw(cx);
        cx.simulate_keystrokes("tab");
        draw(cx);
        assert!(observed.borrow().unwrap().bottom() <= px(200.));
    }
    struct Fixture {
        scroll: AutoScrollHandle,
        tall: bool,
        observed: Rc<RefCell<Option<Bounds<Pixels>>>>,
        requested: Option<Rc<std::cell::Cell<usize>>>,
    }
    struct HorizontalFixture {
        width: f32,
        scroll: AutoScrollHandle,
        changes: Rc<std::cell::Cell<usize>>,
    }
    impl Render for HorizontalFixture {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let changes = self.changes.clone();
            div().w(px(self.width)).child(
                AutoScroll::horizontal(self.scroll.clone(), move |handle, gutter| {
                    div()
                        .id("horizontal-fixture")
                        .w_full()
                        .min_w_0()
                        .overflow_x_scroll()
                        .track_scroll(&handle)
                        .p(px(12.))
                        .pb(px(12.) + gutter)
                        .child(div().w(px(1400.)).h(px(40.)).flex_shrink_0())
                        .into_any_element()
                })
                .on_gutter_change(move |_| changes.set(changes.get() + 1)),
            )
        }
    }
    #[test]
    fn recorded_parent_gutter_probes_do_not_clear_positive_horizontal_overflow() {
        let handle = AutoScrollHandle::default();
        let mut state = handle.0.borrow_mut();
        // Consecutive live QA maxima from the nested transcript/code loop. The
        // parent gutter probes the viewport's cross axis, but the decision only
        // reads the scroll maximum, so a still-overflowing axis keeps its
        // eight-point gutter through every probe.
        assert!(state.observe_overflow(px(1604.)));
        for _ in 0..3 {
            for maximum in [1604., 1596., 1604.] {
                assert!(
                    !state.observe_overflow(px(maximum)),
                    "a positive extent must not churn the gutter at {maximum}"
                );
                assert!(state.gutter, "a positive extent must retain its gutter");
            }
        }
        assert!(state.observe_overflow(px(0.)));
        assert!(!state.gutter, "a content that fits releases its gutter");
    }
    #[gpui::test]
    fn horizontal_gutter_stays_present_during_parent_width_probes(cx: &mut TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| HorizontalFixture {
            width: 200.,
            scroll: AutoScrollHandle::default(),
            changes: Rc::new(std::cell::Cell::new(0)),
        });
        let draw = |cx: &mut gpui::VisualTestContext, width| {
            view.update(cx, |view, cx| {
                view.width = width;
                cx.notify();
            });
            cx.simulate_resize(size(px(width), px(200.)));
            cx.draw(point(px(0.), px(0.)), size(px(width), px(200.)), |_, _| {
                view.clone().into_any_element()
            });
        };
        for _ in 0..4 {
            draw(cx, 200.);
        }
        let changes_before = view.read_with(cx, |view, _| view.changes.get());
        for width in [208., 200., 208., 200.] {
            draw(cx, width);
            view.read_with(cx,|view,_| {
                let state=view.scroll.0.borrow();
                assert!(state.scroll.max_offset().x>px(1000.));
                assert_eq!(state.scroll.bounds().size.width,px(width));
                assert!(state.gutter,"positive horizontal overflow must survive the outer vertical gutter's width probes");
                assert_eq!(state.scroll.bounds().size.height,px(72.));
                assert_eq!(view.changes.get(),changes_before,"width probing must not remove and reinsert a still-needed horizontal gutter");
            });
        }
    }
    #[gpui::test]
    fn horizontal_overflow_reserves_height_drags_and_releases_gutter_after_resize(
        cx: &mut TestAppContext,
    ) {
        let changes = Rc::new(std::cell::Cell::new(0));
        let recorded = changes.clone();
        let (view, cx) = cx.add_window_view(|_, _| HorizontalFixture {
            width: 200.,
            scroll: AutoScrollHandle::default(),
            changes: recorded,
        });
        let draw = |cx: &mut gpui::VisualTestContext, width| {
            view.update(cx, |view, cx| {
                view.width = width;
                cx.notify();
            });
            cx.simulate_resize(size(px(width), px(200.)));
            for _ in 0..4 {
                cx.draw(point(px(0.), px(0.)), size(px(width), px(200.)), |_, _| {
                    view.clone().into_any_element()
                });
            }
        };
        draw(cx, 200.);
        view.read_with(cx, |view, _| {
            let state = view.scroll.0.borrow();
            assert!(state.gutter);
            assert_eq!(state.scroll.bounds().size.height, px(72.));
            assert!(state.scroll.max_offset().x > px(1000.));
        });
        cx.simulate_event(MouseDownEvent {
            position: point(px(10.), px(68.)),
            button: MouseButton::Left,
            ..Default::default()
        });
        cx.simulate_event(MouseMoveEvent {
            position: point(px(180.), px(68.)),
            pressed_button: Some(MouseButton::Left),
            ..Default::default()
        });
        cx.simulate_event(MouseUpEvent {
            position: point(px(180.), px(68.)),
            button: MouseButton::Left,
            ..Default::default()
        });
        draw(cx, 200.);
        view.read_with(cx, |view, _| {
            let state = view.scroll.0.borrow();
            assert!(state.scroll.offset().x < -state.scroll.max_offset().x * 0.9);
            assert_eq!(state.scroll.offset().y, px(0.));
            assert!(state.dragging.is_none());
        });
        cx.simulate_event(MouseDownEvent {
            position: point(px(180.), px(68.)),
            button: MouseButton::Left,
            ..Default::default()
        });
        assert!(view.read_with(cx, |view, _| view.scroll.0.borrow().dragging.is_some()));
        draw(cx, 2000.);
        view.read_with(cx, |view, _| {
            let state = view.scroll.0.borrow();
            assert!(!state.gutter);
            assert_eq!(state.scroll.bounds().size.height, px(64.));
            assert_eq!(state.scroll.offset().x, px(0.));
            assert!(
                state.dragging.is_none(),
                "removing overflow during a drag must release its owner"
            );
        });
        assert!(
            changes.get() >= 2,
            "virtual row owner must hear gutter insertion and removal"
        );
    }
    impl Render for Fixture {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let tall = self.tall;
            let observed = self.observed.clone();
            let requested_before = self.requested.clone();
            let requested_after = self.requested.clone();
            div().size_full().flex().flex_col().child(AutoScroll::new(
                self.scroll.clone(),
                move |handle, gutter| {
                    div()
                        .id("fixture-scroll")
                        .w_full()
                        .flex_1()
                        .min_h_0()
                        .min_w_0()
                        .overflow_y_scroll()
                        .track_scroll(&handle)
                        .scrollbar_width(gutter)
                        .p(px(20.))
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .relative()
                                .w_full()
                                .flex_shrink_0()
                                .h(px(if tall { 1000. } else { 100. }))
                                .child(
                                    canvas(
                                        move |bounds, window, cx| {
                                            *observed.borrow_mut() = Some(bounds);
                                            if requested_before.is_some() {
                                                window.simulate_next_frame(cx);
                                            }
                                        },
                                        move |_, _, window, cx| {
                                            if let Some(requested) = &requested_after {
                                                let count = window.simulate_next_frame(cx);
                                                requested.set(requested.get().max(count));
                                            }
                                        },
                                    )
                                    .absolute()
                                    .size_full(),
                                ),
                        )
                        .into_any_element()
                },
            ))
        }
    }
    #[gpui::test]
    fn gutter_follows_overflow_after_content_removal_and_viewport_resize(cx: &mut TestAppContext) {
        let observed = Rc::new(RefCell::new(None));
        let measured = observed.clone();
        let (view, cx) = cx.add_window_view(|_, _| Fixture {
            scroll: AutoScrollHandle::default(),
            tall: true,
            observed: measured,
            requested: None,
        });
        for (tall, width, height, expected_width) in [
            (true, 200., 200., 152.),
            (false, 200., 200., 160.),
            (true, 500., 200., 452.),
            (true, 500., 1200., 460.),
        ] {
            view.update(cx, |view, cx| {
                view.tall = tall;
                cx.notify();
            });
            cx.simulate_resize(size(px(width), px(height)));
            for _ in 0..4 {
                cx.draw(
                    point(px(0.), px(0.)),
                    size(px(width), px(height)),
                    |_, _| view.clone().into_any_element(),
                );
            }
            let bounds = observed.borrow().expect("content must be measured");
            assert!(
                (f32::from(bounds.size.width) - expected_width).abs() < 0.1,
                "only overflowing content reserves the eight-point gutter: tall={tall}, viewport={width}x{height}, bounds={bounds:?}"
            );
        }
    }
    #[gpui::test]
    fn overflow_probe_requests_a_followup_frame_without_another_input(cx: &mut TestAppContext) {
        let requested = Rc::new(std::cell::Cell::new(0));
        let captured = requested.clone();
        let (view, cx) = cx.add_window_view(|_, _| Fixture {
            scroll: AutoScrollHandle::default(),
            tall: true,
            observed: Rc::default(),
            requested: Some(captured),
        });
        cx.simulate_resize(size(px(200.), px(200.)));
        cx.draw(point(px(0.), px(0.)), size(px(200.), px(200.)), |_, _| {
            view.clone().into_any_element()
        });
        // Check inside the draw, before the test harness adds its own refresh.
        // Window::refresh is ignored during drawing; a next-frame callback
        // must settle the gutter probe without an unrelated input event.
        assert!(
            requested.get() > 0,
            "an overflow probe must schedule its followup independently of user input"
        );
    }
}
