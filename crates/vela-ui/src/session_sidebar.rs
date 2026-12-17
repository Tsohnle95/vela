//! Session sidebar filtering and pinning share one retained, virtualized row renderer.
use super::*;
use std::collections::HashSet;
use gpui::{
    Element, ElementId, GlobalElementId, InspectorElementId, LayoutId, ShapedLine, Style, relative,
};

const TITLE_FADE_WIDTH: f32 = 28.0;

/// Alpha multiplier for a glyph at `x` within an available `width`.
fn title_fade_opacity(x: f32, width: f32, line_width: f32) -> f32 {
    if width <= 0. || line_width <= width {
        return 1.;
    }
    let fade_start = (width - TITLE_FADE_WIDTH).max(0.);
    ((width - x) / (width - fade_start)).clamp(0., 1.)
}

/// A single-line session title that clips at the row edge with a soft alpha
/// fade instead of appending an ellipsis.
struct FadingTitle {
    text: SharedString,
}

impl FadingTitle {
    fn new(text: impl Into<SharedString>) -> Self {
        Self { text: text.into() }
    }
}

impl IntoElement for FadingTitle {
    type Element = Self;

    fn into_element(self) -> Self {
        self
    }
}

impl Element for FadingTitle {
    type RequestLayoutState = ();
    type PrepaintState = Option<(std::rc::Rc<ShapedLine>, gpui::Hsla)>;

    fn id(&self) -> Option<ElementId> {
        Some("session-fading-title".into())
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
    ) -> (LayoutId, Self::RequestLayoutState) {
        let style = window.text_style();
        let font_size = style.font_size.to_pixels(window.rem_size());
        let height = style.line_height_in_pixels(window.rem_size());
        let run = style.to_run(self.text.len());
        let line = window
            .text_system()
            .shape_line(self.text.clone(), font_size, &[run], None);
        let layout = window.request_layout(
            Style {
                size: size(line.width().ceil().into(), height.into()),
                max_size: size(relative(1.).into(), height.into()),
                ..Default::default()
            },
            [],
            cx,
        );
        (layout, ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        window: &mut Window,
        _: &mut App,
    ) -> Self::PrepaintState {
        if bounds.intersect(&window.content_mask().bounds).is_empty() {
            return None;
        }
        let style = window.text_style();
        let font_size = style.font_size.to_pixels(window.rem_size());
        let run = style.to_run(self.text.len());
        let line = window
            .text_system()
            .shape_line(self.text.clone(), font_size, std::slice::from_ref(&run), None);
        Some((std::rc::Rc::new(line), run.color))
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        state: &mut Self::PrepaintState,
        window: &mut Window,
        _: &mut App,
    ) {
        let Some((line, ink)) = state else {
            return;
        };
        let available = f32::from(bounds.size.width);
        let line_width = f32::from(line.width());
        let baseline = bounds.origin
            + point(
                px(0.),
                (bounds.size.height - line.ascent - line.descent) / 2. + line.ascent,
            );
        window.paint_layer(bounds, |window| {
            for run in &line.runs {
                for glyph in &run.glyphs {
                    let x = f32::from(glyph.position.x);
                    if x >= available {
                        continue;
                    }
                    let mut color = *ink;
                    color.a *= title_fade_opacity(x, available, line_width);
                    let origin = baseline + glyph.position;
                    if glyph.is_emoji {
                        let _ = window.paint_emoji(origin, run.font_id, glyph.id, line.font_size);
                    } else {
                        let _ = window.paint_glyph(
                            origin,
                            run.font_id,
                            glyph.id,
                            line.font_size,
                            color,
                        );
                    }
                }
            }
        });
    }
}

fn push_arc(
    path: &mut gpui::PathBuilder,
    center: gpui::Point<Pixels>,
    radius: f32,
    start: f32,
    sweep: f32,
) {
    let steps = ((sweep.abs() / std::f32::consts::FRAC_PI_2).ceil() as usize).max(1);
    let step = sweep / steps as f32;
    let control = 4. / 3. * (step / 4.).tan();
    let at = |angle: f32| {
        point(
            px(f32::from(center.x) + radius * angle.cos()),
            px(f32::from(center.y) + radius * angle.sin()),
        )
    };
    for index in 0..steps {
        let a0 = start + step * index as f32;
        let a1 = a0 + step;
        let p0 = at(a0);
        let p1 = at(a1);
        let c1 = point(
            px(f32::from(p0.x) - control * radius * a0.sin()),
            px(f32::from(p0.y) + control * radius * a0.cos()),
        );
        let c2 = point(
            px(f32::from(p1.x) + control * radius * a1.sin()),
            px(f32::from(p1.y) - control * radius * a1.cos()),
        );
        if index == 0 {
            path.move_to(p0);
        }
        path.cubic_bezier_to(p1, c1, c2);
    }
}

fn paint_ring_spinner(
    window: &mut Window,
    bounds: Bounds<Pixels>,
    progress: f32,
    color: gpui::Rgba,
) {
    let center = bounds.center();
    let stroke = 1.5;
    let radius = (f32::from(bounds.size.width).min(f32::from(bounds.size.height)) - stroke) / 2.;
    if radius <= 0. {
        return;
    }
    // Continuous cubic arcs keep the ring crisp at any scale. A faint full
    // track plus a longer rotating highlight reads as one smooth progress ring
    // without overlapping strokes or rasterised SVG edges.
    let mut track = gpui::PathBuilder::stroke(px(stroke));
    push_arc(
        &mut track,
        center,
        radius,
        0.,
        std::f32::consts::TAU,
    );
    if let Ok(track) = track.build() {
        window.paint_path(track, color.opacity(0.24));
    }
    let sweep = std::f32::consts::TAU * 0.72;
    let head = progress.rem_euclid(1.0) * std::f32::consts::TAU;
    let start = head - sweep;
    let mut highlight = gpui::PathBuilder::stroke(px(stroke));
    push_arc(&mut highlight, center, radius, start, sweep);
    if let Ok(highlight) = highlight.build() {
        window.paint_path(highlight, color.opacity(0.92));
    }
    // Round caps soften the highlight ends into the faint track.
    for angle in [start, head] {
        let mut cap = gpui::PathBuilder::fill();
        let cap_radius = stroke / 2.;
        let cap_center = point(
            px(f32::from(center.x) + radius * angle.cos()),
            px(f32::from(center.y) + radius * angle.sin()),
        );
        push_arc(&mut cap, cap_center, cap_radius, 0., std::f32::consts::TAU);
        if let Ok(cap) = cap.build() {
            window.paint_path(cap, color.opacity(0.92));
        }
    }
}

fn session_busy_spinner(
    session_id: &str,
    color: gpui::Rgba,
    absolute_in_crisp_gutter: bool,
) -> AnyElement {
    use gpui::AnimationExt;
    let progress = std::rc::Rc::new(std::cell::Cell::new(0.0_f32));
    let paint_progress = progress.clone();
    let animation_progress = progress;
    let debug_id = session_id.to_owned();
    let spinner = div()
        .id(SharedString::from(format!("session-busy-{}", session_id)))
        .debug_selector(move || format!("session-busy-{debug_id}"))
        .role(Role::Status)
        .aria_label("Processing prompt")
        .size(px(14.))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .when(absolute_in_crisp_gutter, |spinner| {
            spinner.absolute().left(px(9.)).top(px(8.))
        })
        .child(
            gpui::canvas(
                |_, _, _| (),
                move |bounds, _, window, _| {
                    paint_ring_spinner(window, bounds, paint_progress.get(), color);
                },
            )
            .size_full(),
        )
        .with_animation(
            SharedString::from(format!("session-row-spinner-{}", session_id)),
            gpui::Animation::new(Duration::from_millis(850)).repeat(),
            move |element, progress| {
                animation_progress.set(progress);
                element
            },
        );
    spinner.into_any_element()
}

/// The Projects dropdown grows with its rows until this cap; past it the list
/// scrolls inside the fixed viewport.
const PROJECTS_SECTION_MAX_HEIGHT: f32 = 162.0;

/// The section whose sessions are being selected. A project header selects only
/// that project; the Projects header selects sessions across all saved projects.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SessionBulkScope {
    Recents,
    Pinned,
    Project(String),
    AllProjects,
}

#[derive(Clone, Debug)]
pub(crate) struct SessionBulkSelection {
    pub(crate) scope: SessionBulkScope,
    pub(crate) selected: HashSet<String>,
}

#[derive(Default)]
pub(crate) struct SessionBulkDeleteProgress {
    pub(crate) remaining: usize,
    pub(crate) deleted: usize,
    pub(crate) errors: Vec<String>,
}

#[derive(Clone)]
struct DragProject(String);

impl Render for DragProject {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::default();
        div().px(px(10.)).py(px(6.)).rounded(px(7.)).bg(theme.elevated)
            .text_color(theme.text).text_size(px(13.)).child(self.0.clone())
    }
}

impl VelaApp {
    fn reorder_project(&mut self, source: &str, target: &str, cx: &mut Context<Self>) {
        let projects = &mut self.settings.workspaces;
        let index = |path: &str| projects.iter().position(|p| p.directory == path);
        let (Some(from), Some(to)) = (index(source), index(target)) else { return; };
        if from == to { return; }
        let project = projects.remove(from);
        projects.insert(to, project);
        self.persist_preferences(cx);
        cx.notify();
    }

    pub(super) fn finish_session_deletion(
        &mut self,
        request_id: u64,
        id: &str,
        error: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if !self
            .session_deletions
            .get(id)
            .is_some_and(|(request, _)| *request == request_id)
        {
            return;
        }
        let (_, title) = self.session_deletions.remove(id).unwrap();
        if error.is_none()
            && self.settings.compaction_baselines.remove(id).is_some()
        {
            self.persist_preferences(cx);
        }
        if let Some(progress) = &mut self.session_bulk_delete_progress {
            progress.remaining = progress.remaining.saturating_sub(1);
            match &error {
                Some(error) => progress.errors.push(error.clone()),
                None => progress.deleted += 1,
            }
            if progress.remaining == 0 {
                let progress = self.session_bulk_delete_progress.take().unwrap();
                let (message, is_error) = if progress.errors.is_empty() {
                    (
                        format!(
                            "Deleted {} session{}",
                            progress.deleted,
                            if progress.deleted == 1 { "" } else { "s" }
                        ),
                        false,
                    )
                } else {
                    (
                        format!(
                            "Deleted {} of {} sessions; {} failed: {}",
                            progress.deleted,
                            progress.deleted + progress.errors.len(),
                            progress.errors.len(),
                            progress.errors[0]
                        ),
                        true,
                    )
                };
                self.toasts.update(cx, |toasts, cx| {
                    toasts.push(message, is_error, cx);
                });
                cx.notify();
                return;
            }
            cx.notify();
            return;
        }
        self.toasts.update(cx, |toasts, cx| match error {
            Some(error) => toasts.push(error, true, cx),
            None => toasts.push(format!("Deleted session {title}"), false, cx),
        });
        cx.notify();
    }

    /// Source deletes immediately from the context menu; its menu labels the
    /// action as permanent and shows no confirmation prompt.
    pub(super) fn session_title_for_delete(&self, id: &str) -> String {
        self.panels
            .entries()
            .iter()
            .find(|panel| panel.session == id)
            .map(|panel| panel.title.clone())
            .or_else(|| {
                self.sessions
                    .iter()
                    .find(|session| session.id == id)
                    .map(|session| session.display_title().to_owned())
            })
            .unwrap_or_else(|| id.to_owned())
    }

    /// Source asks `window.confirm` before deleting; use the native alert with
    /// the same title, detail and OK/Cancel order.
    pub(super) fn request_session_deletion(
        &mut self,
        id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.session_deletions.contains_key(&id) || self.session_delete_prompt.is_some() {
            return;
        }
        let title = self.session_title_for_delete(&id);
        self.session_delete_prompt = Some(id.clone());
        let confirmation = crate::platform_prompt::document(
            window,
            &format!("Delete session \"{title}\"?"),
            Some("This permanently removes it from opencode and cannot be undone."),
            &[
                gpui::PromptButton::ok("OK"),
                gpui::PromptButton::cancel("Cancel"),
            ],
            cx,
        );
        cx.spawn(async move |this, cx| {
            let accepted = confirmation.await == 0;
            let _ = this.update(cx, |app, cx| {
                if app.session_delete_prompt.as_deref() != Some(id.as_str()) {
                    return;
                }
                app.session_delete_prompt = None;
                if accepted {
                    app.begin_session_deletion(id, cx);
                }
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn begin_session_deletion(&mut self, id: String, cx: &mut Context<Self>) -> bool {
        if self.session_deletions.contains_key(&id) {
            return false;
        }
        let title = self.session_title_for_delete(&id);
        if self.panels.contains(&id) {
            self.close_panel(id.clone(), cx);
        }
        self.file_request += 1;
        let request_id = self.file_request;
        self.session_deletions.insert(id.clone(), (request_id, title));
        self.engine.delete_session(request_id, id);
        cx.notify();
        true
    }

    pub(super) fn navigate_session_context(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if event.keystroke.key == "escape" {
            if self.session_bulk_menu.take().is_some() {
                window.focus(&self.session_filter_focus, cx);
                cx.notify();
                cx.stop_propagation();
                return true;
            }
            if self.session_bulk_selection.is_some() {
                self.cancel_session_bulk_selection(cx);
                window.focus(&self.session_filter_focus, cx);
                cx.stop_propagation();
                return true;
            }
        }
        if self.session_context_menu.is_none() {
            return false;
        }
        match event.keystroke.key.as_str() {
            "escape" => {
                self.session_context_menu = None;
                window.focus(&self.session_filter_focus, cx);
            }
            "down" | "up" | "tab" => {
                let current = self
                    .session_context_focus
                    .iter()
                    .position(|focus| focus.is_focused(window))
                    .unwrap_or(0);
                let open = self.session_context_menu.as_ref().is_some_and(|(id, _)| self.panels.contains(id));
                let order: &[usize] = match (self.is_crisp(), open) {
                    (true, true) => &[0, 4, 5, 1, 2, 3],
                    (true, false) => &[0, 4, 5, 1, 3],
                    (false, true) => &[0, 5, 1, 2, 3],
                    (false, false) => &[0, 5, 1, 3],
                };
                let pos = order.iter().position(|i| *i == current).unwrap_or(0);
                let reverse = event.keystroke.key == "up" || event.keystroke.modifiers.shift;
                let step = if reverse { order.len() - 1 } else { 1 };
                window.focus(&self.session_context_focus[order[(pos + step) % order.len()]], cx);
            }
            _ => return false,
        }
        cx.notify();
        cx.stop_propagation();
        true
    }

    pub(super) fn render_session_context_menu(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some((id, position)) = &self.session_context_menu else {
            return div().into_any_element();
        };
        let theme = Theme::default();
        let size = window.viewport_size();
        let crisp = theme.is_crisp();
        let width = px(270.).min(size.width - px(8.));
        let height = if self.panels.contains(id) { 190. } else { 160. } + if crisp { 30. } else { 0. };
        let copy_id = id.clone();
        let title = self.panel_title(id);
        let pinned = self.settings.pinned_sessions.contains(id);
        let pin_id = id.clone();
        let archive_id = id.clone();
        let close_id = id.clone();
        let delete_id = id.clone();
        let is_open = self.panels.contains(id);
        let pin_label = if pinned {
            "Unpin from Pinned"
        } else {
            "Pin chat"
        };
        let menu = div()
            .id("session-context-menu")
            .debug_selector(|| "session-context-menu".into())
            .role(Role::Menu)
            .absolute()
            .left(
                position
                    .x
                    .max(px(4.))
                    .min((size.width - width - px(4.)).max(px(4.))),
            )
            .top(
                position
                    .y
                    .max(px(4.))
                    .min((size.height - px(height)).max(px(4.))),
            )
            .w(width)
            .p(px(4.))
            .rounded(px(if crisp { 14. } else { 6. }))
            .border_1()
            .border_color(theme.border_strong)
            .bg(theme.elevated)
            .shadow(theme.large_shadow())
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_down_out(cx.listener(|app, _, window, cx| {
                app.session_context_menu = None;
                window.focus(&app.session_filter_focus, cx);
                cx.notify();
            }))
            .child(div().h(px(24.)).px(px(8.)).truncate().text_size(px(11.))
                .text_color(theme.dim).child(id.clone()))
            .child(
                div()
                    .id("session-menu-pin")
                    .debug_selector(|| "session-menu-pin".into())
                    .role(Role::MenuItem)
                    .aria_label(pin_label)
                    .track_focus(&self.session_context_focus[0])
                    .px(px(8.))
                    .py(px(6.))
                    .rounded(px(if crisp { 8. } else { 4. }))
                    .text_size(px(if crisp { 13. } else { 11.5 }))
                    .cursor_pointer()
                    .hover(|style| style.bg(theme.selected))
                    .on_click(cx.listener(move |app, _, window, cx| {
                        cx.stop_propagation();
                        app.session_context_menu = None;
                        app.toggle_session_pin(&pin_id, cx);
                        window.focus(&app.session_filter_focus, cx);
                    }))
                    .when(crisp, |row| row.h(px(30.)).flex().items_center().gap(px(9.))
                        .child(crate::icons::inherited_glyph("pin", 14.)))
                    .child(pin_label),
            )
            .when(crisp, |menu| menu.child(
                div().id("session-menu-copy").role(Role::MenuItem).aria_label("Copy title")
                    .track_focus(&self.session_context_focus[4])
                    .h(px(30.)).px(px(8.)).rounded(px(8.)).flex().items_center().gap(px(9.))
                    .cursor_pointer().text_size(px(13.)).hover(|style| style.bg(theme.selected))
                    .on_click(cx.listener(move |app,_,window,cx| {
                        cx.stop_propagation();
                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(title.clone()));
                        app.session_context_menu = None;
                        window.focus(&app.composer_focus, cx);
                        cx.notify();
                    }))
                    .child(crate::icons::inherited_glyph("copy",14.)).child("Copy title")
            ))
            .child(
                div().id("session-menu-copy-id")
                    .debug_selector(|| "session-menu-copy-id".into())
                    .role(Role::MenuItem).aria_label("Copy session ID")
                    .track_focus(&self.session_context_focus[5])
                    .h(px(30.)).px(px(8.)).rounded(px(8.)).flex().items_center().gap(px(9.))
                    .cursor_pointer().text_size(px(if crisp { 13. } else { 11.5 }))
                    .hover(|style| style.bg(theme.selected))
                    .on_click(cx.listener(move |app, _, window, cx| {
                        cx.stop_propagation();
                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(copy_id.clone()));
                        app.session_context_menu = None;
                        window.focus(&app.session_filter_focus, cx);
                        cx.notify();
                    }))
                    .when(crisp, |row| row.child(crate::icons::inherited_glyph("copy", 14.)))
                    .child("Copy session ID")
            )
            .child(
                div()
                    .id("session-menu-archive")
                    .debug_selector(|| "session-menu-archive".into())
                    .role(Role::MenuItem)
                    .aria_label("Archive session")
                    .track_focus(&self.session_context_focus[1])
                    .px(px(8.))
                    .py(px(6.))
                    .rounded(px(if crisp { 8. } else { 4. }))
                    .text_size(px(if crisp { 13. } else { 11.5 }))
                    .cursor_pointer()
                    .hover(|style| style.bg(theme.selected))
                    .on_click(cx.listener(move |app, _, window, cx| {
                        cx.stop_propagation();
                        app.session_context_menu = None;
                        app.archive_session(&archive_id, cx);
                        window.focus(&app.session_filter_focus, cx);
                    }))
                    .when(crisp, |row| row.h(px(30.)).flex().items_center().gap(px(9.))
                        .child(crate::icons::inherited_glyph("archive", 14.)))
                    .child("Archive session"),
            )
            .when(is_open, |menu| {
                menu.child(
                    div()
                        .id("session-menu-close")
                        .debug_selector(|| "session-menu-close".into())
                        .role(Role::MenuItem)
                        .aria_label("Close panel")
                        .track_focus(&self.session_context_focus[2])
                        .px(px(8.))
                        .py(px(6.))
                        .rounded(px(4.))
                        .text_size(px(if crisp { 13. } else { 11.5 }))
                        .cursor_pointer()
                        .hover(|style| style.bg(theme.selected))
                        .on_click(cx.listener(move |app, _, window, cx| {
                            cx.stop_propagation();
                            app.session_context_menu = None;
                            app.close_panel(close_id.clone(), cx);
                            window.focus(&app.session_filter_focus, cx);
                        }))
                        .when(crisp, |row| row.h(px(30.)).flex().items_center().gap(px(9.))
                        .child(crate::icons::inherited_glyph("close", 14.)))
                    .child("Close panel"),
                )
            })
            .child(
                div()
                    .id("session-menu-delete")
                    .debug_selector(|| "session-menu-delete".into())
                    .role(Role::MenuItem)
                    .aria_label("Delete session")
                    .track_focus(&self.session_context_focus[3])
                    .px(px(8.))
                    .py(px(6.))
                    .rounded(px(if crisp { 8. } else { 4. }))
                    .text_size(px(if crisp { 13. } else { 11.5 }))
                    .text_color(theme.red)
                    .cursor_pointer()
                    .hover(|style| style.bg(theme.selected))
                    .on_click(cx.listener(move |app, _, window, cx| {
                        cx.stop_propagation();
                        app.session_context_menu = None;
                        app.request_session_deletion(delete_id.clone(), window, cx);
                    }))
                    .when(crisp, |row| row.h(px(30.)).flex().items_center().gap(px(9.))
                        .child(div().font_family("codicon").text_size(px(14.)).child(icon("ea81"))))
                    .child("Delete session"),
            );
        div()
            .id("session-context-layer")
            .absolute()
            .size_full()
            .occlude()
            .on_click(cx.listener(|app, _, _, cx| {
                app.session_context_menu = None;
                cx.notify();
            }))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|app, _, _, cx| {
                    app.session_context_menu = None;
                    cx.notify();
                }),
            )
            .child(menu)
            .into_any_element()
    }

    pub(super) fn retire_session_ui(&mut self, id: &str, cx: &mut Context<Self>) {
        if self
            .session_context_menu
            .as_ref()
            .is_some_and(|(owner, _)| owner == id)
        {
            self.session_context_menu = None;
        }
        self.settings.pinned_sessions.remove(id);
        self.single_files.remove(id);
        self.revert_requests.retain(|_, (owner, _)| owner != id);
        self.staged_reverts.remove(id);
        self.commit_revert_requests.retain(|_, owner| owner != id);
        self.clear_revert_requests.retain(|_, owner| owner != id);
        self.form_requests.retain(|_, (owner, _)| owner != id);
        self.slash_requests.retain(|_, owner| owner != id);
        let live_requests = self
            .slash_requests
            .keys()
            .copied()
            .collect::<std::collections::HashSet<_>>();
        self.slash_command_names
            .retain(|request, _| live_requests.contains(request));
        self.panel_close_saves.remove(id);
        if self
            .hidden_agent_anchor
            .as_ref()
            .is_some_and(|panel| panel.session == id)
        {
            self.hidden_agent_anchor = None;
        }
        self.clear_agent_menu_for(id);
        self.forget_panel_widgets(id);
        if self.session_delete_prompt.as_deref() == Some(id) {
            self.session_delete_prompt = None;
        }
        self.settings
            .recent_sessions
            .retain(|session| session != id);
        if self.settings.last_session.as_deref() == Some(id) {
            self.settings.last_session = None;
        }
        // Editor ownership outlives its conversation. Keep the workspace token
        // until Documents releases that workspace: Save All uses it even after
        // runtime deletion, and the retained observation lease saves by root.
        // Removing it here would also prevent release_unused_document_workspaces
        // from releasing the editor lease later.
        let was_active = self.active_id.as_deref() == Some(id);
        self.panels.close(id);
        self.clear_active_session_ui(id, cx);
        if self.agent_mode && self.panels.is_empty() {
            self.agent_mode = false;
            if let Some(open) = self.sidebar_before_agent_mode.take() {
                self.sidebar_open = open;
            }
        }
        // Workspace documents/recovery survive session deletion, including
        // dirty buffers; deleting a conversation must not discard source edits.
        self.sessions = Arc::new(self.engine.sessions());
        self.refresh_session_filter();
        self.persist_preferences(cx);
        if was_active && let Some(next) = self.panels.active().map(|panel| panel.session.clone()) {
            self.reopen_session(next, cx);
        }
        cx.notify();
    }

    pub(super) fn clear_active_session_ui(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.active_id.as_deref() == Some(id) {
            self.active_id = None;
            self.workspace_hint = None;
            self.loading = false;
            self.attachments.clear();
            self.attachment_drag_over = false;
            self.composer.clear();
            self.composer_input
                .update(cx, |input, cx| input.set_text(String::new(), cx));
            self.blocks = Arc::new(Vec::new());
            self.transcript_rows = Arc::new(Vec::new());
            self.transcript_ui = Default::default();
            self.transcript_viewport = Default::default();
            self.transcript_list.reset(0);
            self.permissions.clear();
            self.todos.clear();
            self.usage = None;
            self.models.clear();
            self.agents.clear();
            self.selected_model = None;
            self.selected_agent = None;
            self.catalog_session = None;
            self.provider_catalog.clear();
            self.clear_provider_forms(cx);
            self.picker = None;
            self.inbox.clear();
            self.inbox_session = None;
            self.forms
                .update(cx, |dock, cx| dock.set_forms(Vec::new(), cx));
            self.forms_session = None;
            self.form_requests.clear();
            self.slash_requests.clear();
            self.command_catalog.clear();
            self.command_session = None;
            self.slash_selected = 0;
            self.reference_files.clear();
            self.reference_pending = None;
            self.reference_selected = 0;
            self.phase = SessionPhase::Idle;
            self.revision = u64::MAX;
            self.directory_requests.clear();
            self.status_request = None;
            self.diff_request = None;
            self.files.clear();
            self.children.clear();
            self.expanded.clear();
            self.changes.clear();
            self.diff = None;
            self.problems.clear();
            self.problem_path = None;
            self.validation_requests.clear();
            self.validation_summary = None;
            self.recovery_records.clear();
            self.usage_open = false;
            self.usage_anchor = None;
            self.sass = Default::default();
            self.sidebar_tab = SidebarTab::Sessions;
            self.composer_focus_pending = true;
        }
    }

    pub(super) fn choose_saved_workspace(&mut self, cx: &mut Context<Self>) {
        self.choose_workspace_dialog(true, cx);
    }

    pub(super) fn choose_workspace_dialog(&mut self, save: bool, cx: &mut Context<Self>) {
        if self.workspace_chooser_pending {
            return;
        }
        self.workspace_chooser_pending = true;
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(
                if save {
                    "Save a workspace in Vela"
                } else {
                    "Open a workspace"
                }
                .into(),
            ),
        });
        cx.spawn(async move |this, cx| {
            let result = receiver.await;
            let directory = match result {
                Ok(Ok(Some(paths))) => paths
                    .first()
                    .map(|path| path.to_string_lossy().to_string()),
                _ => None,
            };
            let _ = this.update(cx, |app, cx| {
                app.workspace_chooser_pending = false;
                app.finish_workspace_choice(save, directory, cx);
            });
        })
        .detach();
    }

    /// Applies a completed workspace chooser. A cancelled or dismissed chooser
    /// must clear the add-panel intent, otherwise the next workspace open
    /// silently attaches another agent panel.
    pub(super) fn start_session_bulk_selection(
        &mut self,
        scope: SessionBulkScope,
        cx: &mut Context<Self>,
    ) {
        match &scope {
            SessionBulkScope::Project(directory) => {
                self.session_projects_open = true;
                self.expanded_session_projects
                    .insert(directory.clone());
            }
            SessionBulkScope::AllProjects => {
                self.session_projects_open = true;
                let directories = self
                    .settings
                    .workspaces
                    .iter()
                    .map(|workspace| workspace.directory.clone())
                    .collect::<Vec<_>>();
                self.expanded_session_projects
                    .extend(directories);
            }
            SessionBulkScope::Recents | SessionBulkScope::Pinned => {}
        }
        self.session_bulk_selection = Some(SessionBulkSelection {
            scope,
            selected: HashSet::new(),
        });
        self.session_bulk_menu = None;
        self.session_context_menu = None;
        cx.notify();
    }

    pub(super) fn toggle_session_bulk_selection(
        &mut self,
        id: String,
        cx: &mut Context<Self>,
    ) {
        let Some(selection) = &mut self.session_bulk_selection else {
            return;
        };
        if !selection.selected.remove(&id) {
            selection.selected.insert(id);
        }
        cx.notify();
    }

    pub(super) fn cancel_session_bulk_selection(&mut self, cx: &mut Context<Self>) {
        self.session_bulk_selection = None;
        self.session_bulk_menu = None;
        cx.notify();
    }

    pub(super) fn apply_session_bulk_pin(&mut self, pin: bool, cx: &mut Context<Self>) {
        let Some(selection) = self.session_bulk_selection.take() else {
            return;
        };
        for id in selection.selected {
            if pin {
                self.settings.pinned_sessions.insert(id);
            } else {
                self.settings.pinned_sessions.remove(&id);
            }
        }
        self.persist_preferences(cx);
        self.refresh_session_filter();
        cx.notify();
    }

    pub(super) fn request_session_bulk_delete(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.session_bulk_delete_prompt {
            return;
        }
        let Some(selection) = &self.session_bulk_selection else {
            return;
        };
        let count = selection.selected.len();
        if count == 0 {
            return;
        }
        self.session_bulk_delete_prompt = true;
        let ids = selection.selected.iter().cloned().collect::<Vec<_>>();
        let confirmation = crate::platform_prompt::document(
            window,
            &format!("Delete {count} session{}?", if count == 1 { "" } else { "s" }),
            Some("This permanently removes the selected sessions from opencode and cannot be undone."),
            &[
                gpui::PromptButton::ok("OK"),
                gpui::PromptButton::cancel("Cancel"),
            ],
            cx,
        );
        cx.spawn(async move |this, cx| {
            let accepted = confirmation.await == 0;
            let _ = this.update(cx, |app, cx| {
                app.session_bulk_delete_prompt = false;
                if !accepted {
                    return;
                }
                app.session_bulk_selection = None;
                let mut progress = SessionBulkDeleteProgress::default();
                for id in ids {
                    if app.begin_session_deletion(id, cx) {
                        progress.remaining += 1;
                    }
                }
                if progress.remaining > 0 {
                    app.session_bulk_delete_progress = Some(progress);
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn render_session_bulk_button(
        &self,
        scope: SessionBulkScope,
        group: String,
        debug_id: String,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = Theme::default();
        let selector = format!("bulk-menu-{debug_id}");
        div()
            .id(SharedString::from(selector.clone()))
            .debug_selector(move || selector.clone())
            .role(Role::Button)
            .aria_label("Session selection actions")
            .size(px(20.))
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(4.))
            .text_size(px(15.))
            .line_height(px(18.))
            .text_color(theme.faint)
            .opacity(0.)
            .group_hover(group, |style| style.opacity(1.))
            .focus_visible(|style| style.opacity(1.))
            .cursor_pointer()
            .hover(|style| style.bg(theme.selected).text_color(theme.text))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |app, event: &gpui::ClickEvent, window, cx| {
                cx.stop_propagation();
                app.session_context_menu = None;
                app.saved_workspace_menu = None;
                let position = event.position();
                app.session_bulk_menu = Some((scope.clone(), position));
                window.focus(&app.session_filter_focus, cx);
                cx.notify();
            }))
            .child("⋮")
            .into_any_element()
    }

    pub(super) fn render_session_bulk_menu(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some((scope, position)) = &self.session_bulk_menu else {
            return div().into_any_element();
        };
        let theme = Theme::default();
        let size = window.viewport_size();
        let scope_for_select = scope.clone();
        let menu = div()
            .id("session-bulk-menu")
            .debug_selector(|| "session-bulk-menu".into())
            .role(Role::Menu)
            .absolute()
            .left(
                position
                    .x
                    .max(px(4.))
                    .min((size.width - px(194.)).max(px(4.))),
            )
            .top(
                position
                    .y
                    .max(px(4.))
                    .min((size.height - px(42.)).max(px(4.))),
            )
            .w(px(190.))
            .p(px(4.))
            .rounded(px(6.))
            .border_1()
            .border_color(theme.border_strong)
            .bg(theme.elevated)
            .shadow(theme.large_shadow())
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_down_out(cx.listener(|app, _, window, cx| {
                app.session_bulk_menu = None;
                window.focus(&app.session_filter_focus, cx);
                cx.notify();
            }))
            .child(
                div()
                    .id("session-bulk-select")
                    .debug_selector(|| "session-bulk-select".into())
                    .role(Role::MenuItem)
                    .aria_label("Select sessions")
                    .px(px(8.))
                    .py(px(6.))
                    .rounded(px(4.))
                    .text_size(px(11.5))
                    .cursor_pointer()
                    .hover(|style| style.bg(theme.selected))
                    .on_click(cx.listener(move |app, _, window, cx| {
                        cx.stop_propagation();
                        app.start_session_bulk_selection(scope_for_select.clone(), cx);
                        window.focus(&app.session_filter_focus, cx);
                    }))
                    .child("Select sessions"),
            );
        div()
            .id("session-bulk-menu-layer")
            .absolute()
            .size_full()
            .occlude()
            .on_click(cx.listener(|app, _, _, cx| {
                app.session_bulk_menu = None;
                cx.notify();
            }))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|app, _, _, cx| {
                    app.session_bulk_menu = None;
                    cx.notify();
                }),
            )
            .child(menu)
            .into_any_element()
    }

    pub(super) fn render_session_bulk_bar(
        &self,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(selection) = &self.session_bulk_selection else {
            return div().into_any_element();
        };
        let theme = Theme::default();
        let count = selection.selected.len();
        let pin_label = if selection.scope == SessionBulkScope::Pinned {
            "Unpin"
        } else {
            "Pin"
        };
        let pin = selection.scope != SessionBulkScope::Pinned;
        div()
            .id("session-bulk-bar")
            .debug_selector(|| "session-bulk-bar".into())
            .mx(px(6.))
            .mt(px(4.))
            .mb(px(4.))
            .px(px(8.))
            .py(px(6.))
            .rounded(px(8.))
            .border_1()
            .border_color(theme.accent.opacity(0.45))
            .bg(theme.inset)
            .flex()
            .items_center()
            .gap(px(6.))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(px(11.5))
                    .text_color(theme.text)
                    .child(format!(
                        "{count} selected",
                    )),
            )
            .child(
                div()
                    .id("session-bulk-pin")
                    .debug_selector(|| "session-bulk-pin".into())
                    .role(Role::Button)
                    .aria_label(pin_label)
                    .px(px(6.))
                    .py(px(3.))
                    .rounded(px(5.))
                    .cursor_pointer()
                    .text_size(px(11.))
                    .text_color(theme.accent)
                    .hover(|style| style.bg(theme.selected))
                    .on_click(cx.listener(move |app, _, _, cx| {
                        app.apply_session_bulk_pin(pin, cx);
                    }))
                    .child(pin_label),
            )
            .child(
                div()
                    .id("session-bulk-delete")
                    .debug_selector(|| "session-bulk-delete".into())
                    .role(Role::Button)
                    .aria_label("Delete selected sessions")
                    .px(px(6.))
                    .py(px(3.))
                    .rounded(px(5.))
                    .cursor_pointer()
                    .text_size(px(11.))
                    .text_color(theme.red)
                    .hover(|style| style.bg(theme.selected))
                    .on_click(cx.listener(|app, _, window, cx| {
                        app.request_session_bulk_delete(window, cx);
                    }))
                    .child("Delete"),
            )
            .child(
                div()
                    .id("session-bulk-cancel")
                    .debug_selector(|| "session-bulk-cancel".into())
                    .role(Role::Button)
                    .aria_label("Cancel selection")
                    .px(px(6.))
                    .py(px(3.))
                    .rounded(px(5.))
                    .cursor_pointer()
                    .text_size(px(11.))
                    .text_color(theme.dim)
                    .hover(|style| style.bg(theme.selected))
                    .on_click(cx.listener(|app, _, _, cx| {
                        app.cancel_session_bulk_selection(cx);
                    }))
                    .child("Cancel"),
            )
            .into_any_element()
    }

    fn resolve_saved_workspace(
        &mut self,
        directory: String,
        cx: &mut Context<Self>,
    ) -> Option<String> {
        let requested = std::path::Path::new(&directory);
        let (directory, changed) = match vela_engine::migration::resolve_and_relocate(
            &mut self.settings,
            requested,
        ) {
            vela_engine::migration::RelocateOutcome::Resolved {
                directory,
                changed,
            } => (directory.to_string_lossy().into_owned(), changed),
            vela_engine::migration::RelocateOutcome::Ambiguous {
                previous_root,
                candidates,
            } => {
                let message = vela_engine::migration::ambiguous_relocation_message(
                    &previous_root,
                    &candidates,
                );
                self.toasts
                    .update(cx, |toasts, cx| toasts.push(message, true, cx));
                cx.notify();
                return None;
            }
            vela_engine::migration::RelocateOutcome::Missing => (directory, false),
        };
        if changed {
            self.persist_preferences(cx);
        }
        Some(directory)
    }

    pub(super) fn open_saved_workspace(
        &mut self,
        directory: String,
        cx: &mut Context<Self>,
    ) {
        let Some(directory) = self.resolve_saved_workspace(directory, cx) else {
            return;
        };
        let existing = self
            .sessions
            .iter()
            .find(|session| {
                session_visible_in_sidebar(session) && session.directory == directory
            })
            .map(|session| session.id.clone());
        match existing {
            // Opening a project swaps the focused panel, matching the
            // folder-picker path; only the titlebar add control grows the grid.
            Some(id) => self.reopen_session(id, cx),
            None => {
                self.loading = true;
                self.workspace_open_adds = false;
                self.engine.open_draft_workspace(directory);
                cx.notify();
            }
        }
    }

    /// Always create a fresh OpenCode session for a saved project, even when
    /// that project already has sessions.
    pub(super) fn new_session_in_saved_workspace(
        &mut self,
        directory: String,
        cx: &mut Context<Self>,
    ) {
        let Some(directory) = self.resolve_saved_workspace(directory, cx) else {
            return;
        };
        self.session_projects_open = true;
        self.expanded_session_projects.insert(directory.clone());
        self.loading = true;
        self.workspace_open_adds = false;
        self.engine.open_draft_workspace(directory);
        cx.notify();
    }

    pub(super) fn remove_saved_workspace(
        &mut self,
        directory: String,
        cx: &mut Context<Self>,
    ) {
        self.settings
            .workspaces
            .retain(|bookmark| bookmark.directory != directory);
        self.settings
            .removed_workspaces
            .insert(directory.clone());
        self.expanded_session_projects.remove(&directory);
        self.crisp_more.remove(&directory);
        self.refresh_session_filter();
        self.saved_workspace_menu = None;
        self.persist_preferences(cx);
        cx.notify();
    }

    pub(super) fn finish_workspace_choice(
        &mut self,
        save: bool,
        directory: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let Some(directory) = directory else {
            self.workspace_open_adds = false;
            return;
        };
        if save {
            let name = std::path::Path::new(&directory)
                .file_name()
                .map(|name| name.to_string_lossy().to_string())
                .unwrap_or_else(|| directory.clone());
            if !self
                .settings
                .workspaces
                .iter()
                .any(|bookmark| bookmark.directory == directory)
            {
                self.settings.removed_workspaces.remove(&directory);
                self.expanded_session_projects
                    .insert(directory.clone());
                self.settings
                    .workspaces
                    .push(vela_engine::migration::WorkspaceBookmark { directory, name });
                self.refresh_session_filter();
                self.persist_preferences(cx);
            }
            // Saving a workspace never opens one; drop any stale add intent.
            self.workspace_open_adds = false;
            self.session_projects_open = true;
        } else {
            self.workspace_hint = Some(directory.clone());
            self.loading = true;
            self.engine.open_draft_workspace(directory);
        }
        cx.notify();
    }

    pub(super) fn refresh_session_filter(&mut self) {
        let needle = self.session_filter.trim().to_lowercase();
        let runtime = self.active_harness();
        let mut recent = Vec::new();
        let mut pinned = Vec::new();
        let open = self
            .panels
            .entries()
            .iter()
            .map(|panel| panel.session.clone())
            .collect::<HashSet<_>>();
        for (index, session) in self.sessions.iter().enumerate() {
            // Subagent child sessions stay reachable through the agent header
            // switcher, never through the workspace session lists.
            if !session_visible_in_sidebar(session) {
                continue;
            }
            // The engine connects one runtime at a time; never merge the
            // previous runtime's sessions into the active list.
            if session.runtime != runtime {
                continue;
            }
            if !needle.is_empty() && !session.title.to_lowercase().contains(&needle) {
                continue;
            }
            if self.settings.archived_sessions.contains(&session.id)
                && !open.contains(&session.id)
            {
                continue;
            }
            if self.settings.pinned_sessions.contains(&session.id) {
                pinned.push(index);
            } else if !self.is_crisp() || !needle.is_empty()
                || !self.settings.workspaces.iter().any(|w| w.directory == session.directory)
            {
                recent.push(index);
            }
        }
        sort_session_indices(&self.sessions, &open, &mut recent);
        if !self.is_crisp() { recent.truncate(30); }
        sort_session_indices(&self.sessions, &open, &mut pinned);
        self.filtered_sessions = Arc::new(recent);
        self.filtered_pinned_sessions = Arc::new(pinned);
        self.session_list.reset(self.filtered_sessions.len());
        self.pinned_session_list
            .reset(self.filtered_pinned_sessions.len());
    }

    /// Open or close the harness picker anchored at `position`. The Vela brand
    /// in the session header is the affordance; it is deliberately not a focus
    /// target so opening the menu cannot steal focus from the session filter.
    pub(super) fn toggle_harness_menu(
        &mut self,
        position: gpui::Point<gpui::Pixels>,
        cx: &mut Context<Self>,
    ) {
        self.saved_workspace_menu = None;
        self.session_context_menu = None;
        self.session_bulk_menu = None;
        self.harness_menu = if self.harness_menu.is_some() {
            None
        } else {
            Some(position)
        };
        cx.notify();
    }

    pub(super) fn render_harness_menu(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(position) = self.harness_menu else {
            return div().into_any_element();
        };
        let theme = Theme::default();
        let size = window.viewport_size();
        let active = self.active_harness();
        let width = px(176.);
        let height = px(18. + 30. * Harness::ALL.len() as f32);
        let mut menu = div()
            .id("session-harness-menu")
            .debug_selector(|| "session-harness-menu".into())
            .role(Role::Menu)
            .absolute()
            .left(
                position
                    .x
                    .max(px(4.))
                    .min((size.width - width - px(4.)).max(px(4.))),
            )
            .top(
                (position.y + px(4.))
                    .min((size.height - height - px(4.)).max(px(4.))),
            )
            .w(width)
            .p(px(4.))
            .rounded(px(8.))
            .border_1()
            .border_color(theme.border_strong)
            .bg(theme.elevated)
            .shadow(theme.medium_shadow())
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .flex()
            .flex_col();
        for harness in Harness::ALL {
            let selected = harness == active;
            menu = menu.child(
                div()
                    .id(SharedString::from(format!(
                        "session-harness-menu-{}",
                        harness.id()
                    )))
                    .debug_selector({
                        let id = harness.id();
                        move || format!("session-harness-menu-{id}")
                    })
                    .role(Role::MenuItem)
                    .aria_label(if selected {
                        format!("{} (active harness)", session_harness_name(harness))
                    } else {
                        format!("Use {} harness", session_harness_name(harness))
                    })
                    .focusable()
                    .tab_stop(true)
                    .h(px(28.))
                    .px(px(8.))
                    .rounded(px(4.))
                    .flex()
                    .items_center()
                    .gap(px(7.))
                    .text_size(px(11.5))
                    .text_color(if selected { theme.text } else { theme.dim })
                    .hover(|style| style.bg(theme.selected).text_color(theme.text))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.harness_menu = None;
                        // Same engine-owned settings path as Settings >
                        // Harnesses; there is no UI-side persistence here.
                        this.select_harness(harness, cx);
                        this.refresh_session_filter();
                        cx.notify();
                    }))
                    .child(
                        div()
                            .size(px(6.))
                            .flex_shrink_0()
                            .rounded_full()
                            .bg(harness_color(harness)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child(session_harness_name(harness)),
                    )
                    .child(
                        div()
                            .w(px(12.))
                            .flex_shrink_0()
                            .text_size(px(10.))
                            .text_color(theme.accent)
                            .when(selected, |check| {
                                let id = harness.id();
                                check.debug_selector(move || {
                                    format!("session-harness-menu-active-{id}")
                                })
                            })
                            .child(if selected { "✓" } else { "" }),
                    ),
            );
        }
        div()
            .id("session-harness-menu-layer")
            .absolute()
            .size_full()
            .occlude()
            .on_click(cx.listener(|this, _, _, cx| {
                this.harness_menu = None;
                cx.notify();
            }))
            .child(menu)
            .into_any_element()
    }

    /// The list belongs to the connected runtime. While a harness switch is in
    /// flight, or after it failed, the list area itself explains the state so
    /// an empty list is never the only feedback.
    pub(super) fn render_session_connection_state(
        &self,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = Theme::default();
        let active = self.active_harness();
        let name = session_harness_name(active);
        let connecting = self.connection == ConnectionState::Connecting;
        let color = if connecting { theme.yellow } else { theme.red };
        let title = if connecting {
            format!("Connecting to {name}…")
        } else {
            format!("{name} is not connected")
        };
        let detail = if connecting {
            format!("Vela is starting the {name} runtime. Sessions appear when it connects.")
        } else {
            self.error
                .clone()
                .or_else(|| self.engine.last_error())
                .unwrap_or_else(|| {
                    format!("Vela could not connect to {name}. Retry to try again.")
                })
        };
        let mut card = div()
            .id("session-connection-status")
            .debug_selector(move || {
                if connecting {
                    "session-connection-connecting".into()
                } else {
                    "session-connection-error".into()
                }
            })
            .role(Role::Region)
            .aria_label(format!("{title} {detail}"))
            .w_full()
            .min_w_0()
            .mx(px(6.))
            .mt(px(4.))
            .mb(px(6.))
            .p(px(9.))
            .rounded(px(7.))
            .border_1()
            .border_color(color.opacity(0.45))
            .bg(color.opacity(0.08))
            .flex()
            .flex_col()
            .gap(px(5.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(div().size(px(6.)).flex_shrink_0().rounded_full().bg(color))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(11.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(color)
                            .child(SharedString::from(title)),
                    ),
            )
            .child(
                div()
                    .debug_selector(|| "session-connection-detail".into())
                    .w_full()
                    .min_w_0()
                    .whitespace_normal()
                    .text_size(px(10.5))
                    .line_height(gpui::relative(1.4))
                    .text_color(theme.dim)
                    .child(SharedString::from(detail)),
            );
        if !connecting {
            card = card.child(
                div()
                    .id("session-connection-retry")
                    .debug_selector(|| "session-connection-retry".into())
                    .role(Role::Button)
                    .aria_label(format!("Retry {name} connection"))
                    .self_start()
                    .h(px(22.))
                    .px(px(9.))
                    .rounded(px(999.))
                    .border_1()
                    .border_color(theme.border_strong)
                    .bg(theme.inset)
                    .text_size(px(10.))
                    .text_color(theme.text)
                    .cursor_pointer()
                    .hover(|style| style.bg(theme.elevated).text_color(theme.accent))
                    .on_click(
                        cx.listener(|this, _, _, cx| this.retry_session_harness_connection(cx)),
                    )
                    .child("Retry"),
            );
        }
        card.into_any_element()
    }

    /// Ask the engine to tear down and reconnect the active harness. The
    /// engine keeps the persisted selection and the session inventory, and
    /// publishes Connecting/Ready/Disconnected like any connect; this path
    /// never writes settings.
    pub(super) fn retry_session_harness_connection(&mut self, cx: &mut Context<Self>) {
        if self.connection == ConnectionState::Connecting {
            return;
        }
        self.engine.reconnect();
        cx.notify();
    }

    pub(super) fn archive_session(&mut self, id: &str, cx: &mut Context<Self>) {
        self.settings.archived_sessions.insert(id.to_owned());
        self.settings.pinned_sessions.remove(id);
        self.persist_preferences(cx);
        if self.panels.contains(id) {
            self.close_panel(id.to_owned(), cx);
        }
        self.refresh_session_filter();
        cx.notify();
    }

    fn toggle_session_pin(&mut self, id: &str, cx: &mut Context<Self>) {
        if !self.settings.pinned_sessions.remove(id) {
            self.settings.pinned_sessions.insert(id.to_owned());
        }
        self.persist_preferences(cx);
        self.refresh_session_filter();
        cx.notify();
    }

    /// Sessions the engine reports as busy (or active panels whose measured
    /// phase is busy/retrying). Highlights their sidebar row with a spinner.
    fn busy_session_ids(&self) -> HashSet<String> {
        let mut busy = HashSet::new();
        if let Some(active) = self.active_id.as_deref()
            && self.phase.is_active()
        {
            busy.insert(active.to_owned());
        }
        for panel in self.panels.entries() {
            if panel.phase.is_active() {
                busy.insert(panel.session.clone());
            }
        }
        for session in self.sessions.iter() {
            if busy.contains(&session.id) {
                continue;
            }
            if self
                .engine
                .view(&session.id)
                .is_some_and(|view| view.phase().is_active())
            {
                busy.insert(session.id.clone());
            }
        }
        busy
    }

    pub(super) fn render_session_rows(
        &self,
        filtered: Arc<Vec<usize>>,
        state: ListState,
        scope: SessionBulkScope,
        cx: &mut Context<Self>,
    ) -> gpui::List {
        let sessions = self.sessions.clone();
        let active = self.active_id.clone();
        let weak = cx.weak_entity();
        let pinned = self.settings.pinned_sessions.clone();
        let open = self
            .panels
            .entries()
            .iter()
            .map(|panel| panel.session.clone())
            .collect::<HashSet<_>>();
        let busy = self.busy_session_ids();
        let pin_focus = self.session_pin_focus.clone();
        let default_shell = self.is_default_shell();
        let bulk_state = self.session_bulk_selection.clone();
        list(state, move |ix, _window, cx| {
            let Some(session) = filtered.get(ix).and_then(|index| sessions.get(*index)) else {
                return div().into_any_element();
            };
            let focus = pin_focus
                .borrow_mut()
                .entry(session.id.clone())
                .or_insert_with(|| cx.focus_handle().tab_stop(true))
                .clone();
            let bulk_selected = bulk_state
                .as_ref()
                .filter(|selection| selection.scope == scope)
                .map(|selection| selection.selected.contains(&session.id));
            session_row(
                session,
                active.as_deref() == Some(session.id.as_str()),
                pinned.contains(&session.id),
                open.contains(&session.id),
                busy.contains(&session.id),
                focus,
                None,
                default_shell,
                bulk_selected,
                weak.clone(),
            )
        })
        .flex_1()
        .w_full()
    }
    pub(super) fn render_saved_workspace_menu(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some((directory, position)) = &self.saved_workspace_menu else {
            return div().into_any_element();
        };
        let directory = directory.clone();
        let open_directory = directory.clone();
        let remove_directory = directory.clone();
        let theme = Theme::default();
        let size = window.viewport_size();
        let menu = div()
            .id("saved-workspace-menu")
            .debug_selector(|| "saved-workspace-menu".into())
            .role(Role::Menu)
            .absolute()
            .left(
                position
                    .x
                    .max(px(4.))
                    .min((size.width - px(194.)).max(px(4.))),
            )
            .top(
                position
                    .y
                    .max(px(4.))
                    .min((size.height - px(70.)).max(px(4.))),
            )
            .w(px(190.))
            .p(px(4.))
            .rounded(px(6.))
            .border_1()
            .border_color(theme.border_strong)
            .bg(theme.elevated)
            .shadow(theme.large_shadow())
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_down_out(cx.listener(|app, _, window, cx| {
                app.saved_workspace_menu = None;
                window.focus(&app.saved_workspace_menu_focus, cx);
                cx.notify();
            }))
            .child(
                div()
                    .id("open-saved-workspace")
                    .debug_selector(|| "open-saved-workspace".into())
                    .role(Role::MenuItem)
                    .aria_label("Open workspace")
                    .px(px(8.))
                    .py(px(6.))
                    .rounded(px(4.))
                    .text_size(px(11.5))
                    .cursor_pointer()
                    .hover(|style| style.bg(theme.selected))
                    .on_click(cx.listener(move |app, _, window, cx| {
                        cx.stop_propagation();
                        app.open_saved_workspace(open_directory.clone(), cx);
                        app.saved_workspace_menu = None;
                        window.focus(&app.session_filter_focus, cx);
                    }))
                    .child("Open workspace"),
            )
            .child(
                div()
                    .id("remove-saved-workspace")
                    .role(Role::MenuItem)
                    .aria_label("Remove from Vela")
                    .track_focus(&self.saved_workspace_menu_focus)
                    .px(px(8.))
                    .py(px(6.))
                    .rounded(px(4.))
                    .text_size(px(11.5))
                    .cursor_pointer()
                    .hover(|style| style.bg(theme.selected))
                    .on_click(cx.listener(move |app, _, window, cx| {
                        cx.stop_propagation();
                        app.remove_saved_workspace(remove_directory.clone(), cx);
                        window.focus(&app.session_filter_focus, cx);
                    }))
                    .child("Remove from Vela"),
            );
        div()
            .id("saved-workspace-menu-layer")
            .absolute()
            .size_full()
            .occlude()
            .on_click(cx.listener(|app, _, _, cx| {
                app.saved_workspace_menu = None;
                cx.notify();
            }))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|app, _, _, cx| {
                    app.saved_workspace_menu = None;
                    cx.notify();
                }),
            )
            .child(menu)
            .into_any_element()
    }

    pub(super) fn render_workspaces(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::default();
        let sessions = self.sessions.clone();
        let open_sessions = self
            .panels
            .entries()
            .iter()
            .map(|panel| panel.session.clone())
            .collect::<HashSet<_>>();
        let busy_sessions = self.busy_session_ids();
        let aurora = theme.is_aurora();
        let mut column = div().px(px(6.0)).flex().flex_col().gap(px(1.0));
        let project_row_height = if aurora {
            crate::theme::AURORA_SESSION_ROW_HEIGHT
        } else if self.is_default_shell() {
            30.0
        } else {
            28.0
        };
        // The section is exactly its rendered rows plus the 1px gaps between
        // the column's direct children: every project header is one child and
        // an expanded project's rows share one child. Deriving the height from
        // the row count (rather than adding a row plus a gap for every history
        // entry) keeps the clamp and the scrollbar decision in step with what
        // is actually laid out, instead of over- or under-reserving space.
        let mut section_rows = 0usize;
        let mut section_children = 0usize;
        for (ix, bookmark) in self.settings.workspaces.iter().enumerate() {
            let directory = bookmark.directory.clone();
            let name = bookmark.name.clone();
            let history_indices = project_history_indices(
                &sessions,
                &self.settings.pinned_sessions,
                &self.settings.archived_sessions,
                &open_sessions,
                &directory,
                self.active_harness(),
            );
            let mut history = history_indices
                .into_iter()
                .map(|index| &sessions[index])
                .collect::<Vec<_>>();
            let expanded = self.expanded_session_projects.contains(&directory);
            let more = theme.is_crisp() && history.len() > 5 && !self.crisp_more.contains(&directory);
            if more { history.truncate(5); }
            section_children += 1;
            section_rows += 1;
            let toggle_directory = directory.clone();
            let row_toggle_directory = directory.clone();
            let menu_directory = directory.clone();
            let drop_directory = directory.clone();
            let drag_label = name.clone();
            let project_group = format!("project-section-{ix}");
            let bulk_directory = directory.clone();
            let new_session_directory = directory.clone();
            let focus = self
                .session_project_focus
                .borrow_mut()
                .entry(directory.clone())
                .or_insert_with(|| cx.focus_handle().tab_stop(true))
                .clone();
            column = column.child(crate::scroll::FocusReveal::element(
                format!("workspace-reveal-{ix}"),
                self.session_projects_scroll.clone(),
                focus.clone(),
                div()
                    .id(SharedString::from(format!("workspace-{ix}")))
                    .on_drag(DragProject(directory.clone()), move |_, _, _, cx| {
                        cx.new(|_| DragProject(drag_label.clone()))
                    })
                    .drag_over::<DragProject>(|s, _, _, _| s.bg(Theme::default().selected))
                    .on_drop(cx.listener(move |app, drag: &DragProject, _, cx| {
                        app.reorder_project(&drag.0, &drop_directory, cx);
                    }))
                    .debug_selector({
                        let selector = format!("workspace-{ix}");
                        move || selector.clone()
                    })
                    .role(Role::Button)
                    .group(project_group.clone())
                    .aria_label(SharedString::from(format!(
                        "{} {name} sessions",
                        if expanded { "Collapse" } else { "Expand" }
                    )))
                    .track_focus(&focus)
                    .h(px(project_row_height))
                    .px(px(8.0))
                    .rounded(px(if aurora {
                        8.0
                    } else if self.is_default_shell() {
                        10.0
                    } else {
                        999.0
                    }))
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .gap(px(7.0))
                    .text_size(px(theme::CHAT_SIZE))
                    .font_weight(if aurora {
                        FontWeight::MEDIUM
                    } else {
                        FontWeight::NORMAL
                    })
                    .text_color(if aurora { theme.faint } else { theme.text })
                    .hover(|style| style.bg(theme.selected).text_color(theme.text))
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |app, event: &gpui::MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            app.saved_workspace_menu =
                                Some((menu_directory.clone(), event.position));
                            window.focus(&app.saved_workspace_menu_focus, cx);
                            cx.notify();
                        }),
                    )
                    .on_click(cx.listener(move |app, _: &gpui::ClickEvent, _, cx| {
                        // A project header expands or collapses its sessions. It
                        // is not a launcher: a double click must not open a
                        // workspace or start a session behind the user's back.
                        let directory = row_toggle_directory.clone();
                        if !app.expanded_session_projects.remove(&directory) {
                            app.expanded_session_projects.insert(directory);
                            cx.notify();
                        } else {
                            cx.notify();
                        }
                    }))
                    .child(
                        div()
                            .id(SharedString::from(format!("project-open-{ix}")))
                            .debug_selector({
                                let selector = format!("project-open-{ix}");
                                move || selector.clone()
                            })
                            .flex_shrink_1()
                            .flex_grow_0()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap(px(7.))
                            .when(!aurora, |row| {
                                row.child(
                                    div()
                                        .id(SharedString::from(format!("project-folder-{ix}")))
                                        .debug_selector({
                                            let selector = format!("project-folder-{ix}");
                                            move || selector.clone()
                                        })
                                        .flex_shrink_0()
                                        .font_family("codicon")
                                        .text_size(px(15.))
                                        .line_height(px(15.))
                                        .text_color(theme.dim)
                                        .child(icon("ea83")),
                                )
                            })
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .child(SharedString::from(name)),
                            )
                            .child(
                                div()
                                    .id(format!("project-history-toggle-{ix}"))
                                    .debug_selector({
                                        let selector = format!("project-history-toggle-{ix}");
                                        move || selector.clone()
                                    })
                                    .role(Role::Button)
                                    .tab_index(0)
                                    .aria_label(SharedString::from(format!(
                                        "{} {} sessions",
                                        if expanded { "Collapse" } else { "Expand" },
                                        bookmark.name
                                    )))
                                    .w(px(26.))
                                    .h(px(26.))
                                    .mr(px(4.))
                                    .rounded(px(999.))
                                    .opacity(0.)
                                    .group_hover(project_group.clone(), |style| style.opacity(1.))
                                    .focus_visible(|style| style.opacity(1.))
                                    .cursor_pointer()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .hover(|style| style.bg(theme.selected).text_color(theme.text))
                                    .child(if expanded { "⌄" } else { "›" })
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                    .on_click(cx.listener(move |app, _, _, cx| {
                                        cx.stop_propagation();
                                        if !app.expanded_session_projects.remove(&toggle_directory) {
                                            app.expanded_session_projects
                                                .insert(toggle_directory.clone());
                                        }
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(div().flex_1())
                    .child(
                        div()
                            .id(SharedString::from(format!(
                                "project-new-session-button-{ix}"
                            )))
                            .debug_selector({
                                let selector = format!(
                                    "project-new-session-button-{ix}"
                                );
                                move || selector.clone()
                            })
                            .role(Role::Button)
                            .aria_label(SharedString::from(format!(
                                "New session in {}",
                                bookmark.name
                            )))
                            .tab_index(0)
                            .size(px(18.))
                            .flex_shrink_0()
                            .rounded(px(4.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(14.))
                            .line_height(px(18.))
                            .text_color(theme.faint)
                            .opacity(if aurora { 1. } else { 0. })
                            .group_hover(project_group.clone(), |style| style.opacity(1.))
                            .focus_visible(|style| style.opacity(1.))
                            .cursor_pointer()
                            .hover(|style| style.bg(theme.selected).text_color(theme.text))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(move |app, _, _, cx| {
                                cx.stop_propagation();
                                app.new_session_in_saved_workspace(
                                    new_session_directory.clone(),
                                    cx,
                                );
                            }))
                            .child("+"),
                    )
                    .when(!aurora, |row| {
                        row.child(self.render_session_bulk_button(
                            SessionBulkScope::Project(bulk_directory.clone()),
                            project_group.clone(),
                            format!("project-{ix}"),
                            cx,
                        ))
                    })
                    .map(|row| {
                        crate::focus::outline(
                            row,
                            &focus,
                            7.,
                            1.,
                            0.,
                            theme.accent.into(),
                            &self.picker_anchors.keyboard,
                        )
                    }),
            ));
            if expanded {
                section_children += 1;
                section_rows += history.len();
                let mut children = div()
                    .pl(px(if aurora || theme.is_crisp() { 0. } else { 23. }))
                    .flex()
                    .flex_col();
                for session in history {
                    let identity = format!("project:{ix}:{}", session.id);
                    let row_focus = self
                        .session_project_focus
                        .borrow_mut()
                        .entry(identity.clone())
                        .or_insert_with(|| cx.focus_handle().tab_stop(true))
                        .clone();
                    let pin_focus = self
                        .session_pin_focus
                        .borrow_mut()
                        .entry(identity.clone())
                        .or_insert_with(|| cx.focus_handle().tab_stop(true))
                        .clone();
                    let bulk_selected = self
                        .session_bulk_selection
                        .as_ref()
                        .filter(|selection| {
                            selection.scope == SessionBulkScope::Project(bulk_directory.clone())
                                || selection.scope == SessionBulkScope::AllProjects
                        })
                        .map(|selection| selection.selected.contains(&session.id));
                    let row = session_row(
                        session,
                        self.active_id.as_deref() == Some(session.id.as_str()),
                        self.settings.pinned_sessions.contains(&session.id),
                        self.panels.contains(&session.id),
                        busy_sessions.contains(&session.id),
                        pin_focus.clone(),
                        Some(row_focus.clone()),
                        self.is_default_shell(),
                        bulk_selected,
                        cx.weak_entity(),
                    );
                    let row = crate::scroll::FocusReveal::element(
                        format!("{identity}:pin"),
                        self.session_projects_scroll.clone(),
                        pin_focus,
                        row,
                    );
                    children = children.child(crate::scroll::FocusReveal::element(
                        identity,
                        self.session_projects_scroll.clone(),
                        row_focus,
                        row,
                    ));
                }
                if more {
                    section_rows += 1;
                    children = children.child(div().id(("crisp-more", ix)).role(Role::Button)
                        .aria_label("Show more project sessions").tab_index(0)
                        .h(px(project_row_height)).pl(px(32.)).flex().items_center()
                        .text_size(px(14.)).text_color(theme.faint).cursor_pointer()
                        .hover(|s| s.text_color(theme.text))
                        .on_click(cx.listener(move |app,_,_,cx| {
                            app.crisp_more.insert(directory.clone());
                            cx.notify();
                        })).child("Show more"));
                }
                column = column.child(children);
            }
        }
        let section_content_height = section_rows as f32 * project_row_height
            + section_children.saturating_sub(1) as f32;
        // The gutter is a pure function of the height above. It cannot depend
        // on a measurement the gutter itself changes, so declaring it keeps
        // the opening frame identical to every following frame; geometry still
        // corrects a mistaken declaration one frame later.
        let limit = if theme.is_crisp() { 340. } else { PROJECTS_SECTION_MAX_HEIGHT };
        let section_height = section_content_height.min(limit);
        let section_scrolls = section_content_height > limit;
        div()
            .debug_selector(|| "saved-projects-section".into())
            .h(px(section_height))
            .when(!theme.is_crisp(), |section| section.flex_shrink_0())
            .min_h_0()
            .child(
                crate::scroll::AutoScroll::new(
                    self.session_projects_scroll.clone(),
                    move |handle, gutter| {
                        div()
                            .id("saved-projects-scroll")
                            .debug_selector(|| "saved-projects-scroll".into())
                            .h_full()
                            .w_full()
                            .overflow_y_scroll()
                            .track_scroll(&handle)
                            .scrollbar_width(gutter)
                            .child(column)
                            .into_any_element()
                    },
                )
                .with_gutter(section_scrolls),
            )
            .into_any_element()
    }
}

/// Short header label. `RuntimeId::label()` is the full "DeepSeek Harness",
/// which is too wide for the compact session header.
fn session_harness_name(harness: Harness) -> &'static str {
    match harness {
        Harness::OpenCode => "OpenCode",
        Harness::DeepSeek => "DeepSeek",
    }
}

fn harness_color(harness: Harness) -> gpui::Rgba {
    let theme = Theme::default();
    match harness {
        Harness::OpenCode => theme.accent,
        Harness::DeepSeek => theme.green,
    }
}

/// Subagent child sessions never appear in workspace sidebar lists; they are
/// surfaced only through their parent's agent-header switcher.
pub(super) fn session_visible_in_sidebar(session: &SessionSummary) -> bool {
    session.parent_id.is_none()
}

/// Keep a project's 30 newest non-pinned sessions; pinned sessions are exempt
/// and remain available forever in the Pinned section and project history.
fn project_history_indices(
    sessions: &[SessionSummary],
    pinned: &std::collections::BTreeSet<String>,
    archived: &std::collections::BTreeSet<String>,
    open: &HashSet<String>,
    directory: &str,
    runtime: vela_core::runtime::RuntimeId,
) -> Vec<usize> {
    let mut indices = sessions
        .iter()
        .enumerate()
        .filter(|(_, session)| {
            session_visible_in_sidebar(session)
                && session.runtime == runtime
                && session.directory == directory
                && (!archived.contains(&session.id) || open.contains(&session.id))
        })
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    sort_session_indices(sessions, open, &mut indices);
    let mut unpinned = 0usize;
    indices.retain(|index| {
        if pinned.contains(&sessions[*index].id) {
            true
        } else if unpinned < 30 {
            unpinned += 1;
            true
        } else {
            false
        }
    });
    indices
}

/// Source orders Recents/Pinned with open sessions first, then by updatedAt.
fn sort_session_indices(
    sessions: &[SessionSummary],
    open: &HashSet<String>,
    indices: &mut [usize],
) {
    indices.sort_by(|left, right| {
        let left = &sessions[*left];
        let right = &sessions[*right];
        open.contains(&right.id)
            .cmp(&open.contains(&left.id))
            .then_with(|| right.updated_at.cmp(&left.updated_at))
    });
}

#[allow(clippy::too_many_arguments)]
fn session_row(
    session: &SessionSummary,
    is_active: bool,
    is_pinned: bool,
    _is_open: bool,
    is_busy: bool,
    focus: gpui::FocusHandle,
    row_focus: Option<gpui::FocusHandle>,
    default_shell: bool,
    bulk_selected: Option<bool>,
    weak: gpui::WeakEntity<VelaApp>,
) -> AnyElement {
    let theme = Theme::default();
    let aurora = theme.is_aurora();
    let crisp = theme.is_crisp();
    let bulk = bulk_selected.is_some();
    let selected = bulk_selected == Some(true);
    let id = session.id.clone();
    let group = format!("session-row:{}", session.id);
    let weak = weak.clone();
    let pin_weak = weak.clone();
    let menu_weak = weak.clone();
    let menu_id = id.clone();
    let pin_id = id.clone();
    let clicked_focus = focus.clone();
    let title = if session.title.trim().is_empty() {
        "Untitled session".to_string()
    } else {
        session.title.clone()
    };
    div()
        .id(SharedString::from(format!("session-{}", session.id)))
        .debug_selector({
            let row_id = session.id.clone();
            move || format!("session-row-{row_id}")
        })
        .role(Role::Button)
        .aria_label(SharedString::from(format!("{title}, session {}", session.id)))
        .tab_index(0)
        .group(group.clone())
        .relative()
        .when_some(row_focus, |row, focus| row.track_focus(&focus))
        .w_full()
        .flex()
        .items_center()
        .gap(px(if aurora { 8. } else { 7. }))
        .h(px(if aurora {
            crate::theme::AURORA_SESSION_ROW_HEIGHT
        } else if default_shell {
            30.
        } else {
            28.
        }))
        .pl(px(if theme.is_crisp() { 32. } else { 8. }))
        .pr(px(8.))
        .rounded(px(if aurora {
            6.
        } else if default_shell {
            10.
        } else {
            999.
        }))
        .cursor_pointer()
        .bg(if selected || is_active {
            theme.selected
        } else if aurora {
            theme::rgba(0, 0, 0, 0.)
        } else {
            theme.panel
        })
        .when(selected, |row| {
            row.border_1().border_color(theme.accent)
        })
        .text_size(px(theme::CHAT_SIZE))
        .text_color(if is_active { theme.text } else { theme.dim })
        .hover(|style| {
            style
                .bg(if aurora {
                    theme.aurora.hover
                } else {
                    theme.selected
                })
                .text_color(theme.text)
        })
        .when(aurora && !is_busy, |row| {
            row.child(
                div()
                    .debug_selector(|| "session-row-bullet".into())
                    .size(px(4.))
                    .flex_shrink_0()
                    .rounded(px(99.))
                    .bg(if is_active || session.parent_id.is_some() || session.agent.is_some() {
                        theme.accent
                    } else {
                        theme.faint
                    }),
            )
        })
        .when(is_busy, |row| {
            row.child(session_busy_spinner(
                &session.id,
                theme.faint,
                crisp,
            ))
        })
        .when(!bulk, |row| {
            row.on_mouse_down(MouseButton::Right, move |event, window, cx| {
                cx.stop_propagation();
                let _ = menu_weak.update(cx, |app, cx| {
                    app.saved_workspace_menu = None;
                    app.session_context_menu = Some((menu_id.clone(), event.position));
                    window.focus(&app.session_context_focus[0], cx);
                    cx.notify();
                });
            })
        })
        .on_click(move |_, window, cx| {
            let _ = weak.update(cx, |app, cx| {
                if bulk {
                    app.toggle_session_bulk_selection(id.clone(), cx);
                } else {
                    if app.crisp_overlays_sidebar(window) { app.sidebar_open = false; }
                    app.reopen_session(id.clone(), cx);
                }
            });
        })
        .when_some(bulk_selected, |row, selected| {
            row.child(
                div()
                    .debug_selector(|| "session-row-selection".into())
                    .size(px(14.))
                    .flex_shrink_0()
                    .rounded(px(99.))
                    .border_1()
                    .border_color(if selected {
                        theme.accent
                    } else {
                        theme.border_strong
                    })
                    .bg(if selected {
                        theme.accent
                    } else {
                        theme.panel
                    })
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(9.))
                    .text_color(theme.bg)
                    .child(if selected { "✓" } else { "" }),
            )
        })
        .child(
            div()
                .debug_selector({
                    let title_id = session.id.clone();
                    move || format!("session-title:{title_id}")
                })
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .child(FadingTitle::new(title)),
        )
        .when(!bulk, |row| {
            let visible = session_row_actions_visible(is_pinned);
            row.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(2.))
                    .when((crisp || aurora) && !visible, |actions| actions.absolute().right(px(5.))
                        .rounded(px(6.)).bg(theme.selected))
                    .opacity(if visible { 1. } else { 0. })
                    .group_hover(group.clone(), |style| style.opacity(1.))
                    .child(
                        div()
                            .id(SharedString::from(format!("pin-session-{}", pin_id)))
                            .debug_selector({
                                let pin_id = pin_id.clone();
                                move || format!("pin-session:{pin_id}")
                            })
                            .role(Role::Button)
                            .track_focus(&focus)
                            .aria_label(if is_pinned {
                                "Unpin session"
                            } else {
                                "Pin session"
                            })
                            .size(px(20.))
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(4.))
                            .cursor_pointer()
                            .text_color(theme.faint)
                            .hover(|style| {
                                style
                                    .bg(theme.text.opacity(0.07))
                                    .text_color(theme.text)
                            })
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(move |_, window, cx| {
                                cx.stop_propagation();
                                let _ = pin_weak.update(cx, |app, cx| {
                                    app.toggle_session_pin(&pin_id, cx);
                                    window.focus(&clicked_focus, cx);
                                });
                            })
                            .child(crate::icons::inherited_glyph("pin", 14.)),
                    ),
            )
        })
        .into_any_element()
}

/// Source's `.sessions-row-pin`/`.sessions-row-close` rest at `opacity: 0` and
/// only `.sessions-row:hover` (or a pinned pin) reveals them. An active row is
/// not a hover state, so it keeps its actions hidden.
fn session_row_actions_visible(is_pinned: bool) -> bool {
    is_pinned
}

#[cfg(test)]
mod tests {
    use super::*;

    fn summary(id: &str, updated_at: i64) -> SessionSummary {
        SessionSummary {
            id: id.into(),
            title: id.into(),
            directory: "/workspace".into(),
            updated_at,
            parent_id: None,
            agent: None,
            runtime: vela_core::runtime::RuntimeId::OpenCode,
        }
    }

    #[test]
    fn fading_title_samples_reach_zero_at_the_clipped_edge() {
        assert_eq!(title_fade_opacity(10., 100., 80.), 1.0);
        assert_eq!(title_fade_opacity(10., 100., 100.), 1.0);
        let fade_start = 100. - TITLE_FADE_WIDTH;
        assert_eq!(title_fade_opacity(fade_start, 100., 140.), 1.0);
        assert!((title_fade_opacity(100., 100., 140.) - 0.0).abs() < f32::EPSILON);
        let mid = title_fade_opacity(fade_start + TITLE_FADE_WIDTH / 2., 100., 140.);
        assert!((mid - 0.5).abs() < 0.01, "midpoint fade was {mid}");
        assert!(title_fade_opacity(0., 0., 140.) == 1.0);
    }

    #[test]
    fn session_row_actions_are_hover_only_except_a_pinned_pin() {
        assert!(
            !session_row_actions_visible(false),
            "Source hides row actions on resting and active rows"
        );
        assert!(
            session_row_actions_visible(true),
            "a pinned row keeps its pin visible"
        );
    }

    #[test]
    fn project_history_keeps_thirty_newest_unpinned_sessions_plus_pinned() {
        let sessions = (0..40)
            .map(|index| summary(&format!("s{index}"), index))
            .collect::<Vec<_>>();
        let mut pinned = std::collections::BTreeSet::new();
        pinned.insert("s1".to_string());
        pinned.insert("s2".to_string());
        let indices = project_history_indices(
            &sessions,
            &pinned,
            &std::collections::BTreeSet::new(),
            &HashSet::new(),
            "/workspace",
            vela_core::runtime::RuntimeId::OpenCode,
        );
        assert_eq!(indices.len(), 32, "30 unpinned plus both pinned sessions");
        assert!(indices.contains(&1));
        assert!(indices.contains(&2));
        assert!(indices.contains(&39));
        assert!(!indices.contains(&3), "older unpinned sessions are hidden");
    }

    #[test]
    fn child_subagent_sessions_are_hidden_from_sidebar_lists() {
        let mut root = summary("root", 10);
        root.parent_id = None;
        let mut child = summary("child", 20);
        child.parent_id = Some("root".into());
        assert!(session_visible_in_sidebar(&root));
        assert!(!session_visible_in_sidebar(&child));

        let sessions = vec![root, child];
        let pinned = std::collections::BTreeSet::from(["child".to_string()]);
        let open = HashSet::from(["child".to_string()]);
        let indices = project_history_indices(
            &sessions,
            &pinned,
            &std::collections::BTreeSet::new(),
            &open,
            "/workspace",
            vela_core::runtime::RuntimeId::OpenCode,
        );
        assert_eq!(
            indices
                .into_iter()
                .map(|index| sessions[index].id.as_str())
                .collect::<Vec<_>>(),
            ["root"],
            "child sessions stay hidden even when pinned and open"
        );
    }

    #[test]
    fn archived_sessions_leave_project_history_unless_open() {
        let sessions = (0..3)
            .map(|index| summary(&format!("s{index}"), index))
            .collect::<Vec<_>>();
        let mut archived = std::collections::BTreeSet::new();
        archived.insert("s2".to_string());
        let indices = project_history_indices(
            &sessions,
            &std::collections::BTreeSet::new(),
            &archived,
            &HashSet::new(),
            "/workspace",
            vela_core::runtime::RuntimeId::OpenCode,
        );
        assert!(!indices.contains(&2));
        let open = HashSet::from(["s2".to_string()]);
        let indices = project_history_indices(
            &sessions,
            &std::collections::BTreeSet::new(),
            &archived,
            &open,
            "/workspace",
            vela_core::runtime::RuntimeId::OpenCode,
        );
        assert!(indices.contains(&2), "an open archived session stays accessible");
    }

    #[test]
    fn session_order_puts_open_sessions_first_then_updated_at() {
        let sessions = vec![
            summary("newer", 300),
            summary("older-open", 100),
            summary("middle", 200),
            summary("newer-open", 50),
        ];
        let open = ["older-open", "newer-open"]
            .into_iter()
            .map(str::to_owned)
            .collect::<HashSet<_>>();
        let mut indices = vec![0, 1, 2, 3];
        sort_session_indices(&sessions, &open, &mut indices);
        let order = indices
            .into_iter()
            .map(|index| sessions[index].id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(order, ["older-open", "newer-open", "newer", "middle"]);
    }
}
