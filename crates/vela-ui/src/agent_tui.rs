//! Embedded Agent TUI hosting. Source mounts `AgentTui` inside the agent
//! panel; its terminal is independent from the terminal tray's tab set.
use super::*;

/// Source's `.icon-btn` inherits `--icon-size: 16px` for the agent header's
/// `IconMoreHorizontal` menu glyph (`components/AgentPanel.tsx`).
pub(super) const AGENT_HEADER_MENU_ICON_SIZE: f32 = 16.;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AgentPanelMode {
    Gui,
    Tui,
}

impl AgentPanelMode {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Gui => "gui",
            Self::Tui => "tui",
        }
    }

    fn from_saved(value: Option<&String>) -> Self {
        match value.map(String::as_str) {
            Some("tui") => Self::Tui,
            _ => Self::Gui,
        }
    }
}

pub(super) struct AgentTuiView {
    pub view: TerminalView,
    pub workspace: String,
    sanitizer: BackgroundSanitizer,
}

#[derive(Default)]
pub(super) struct AgentTuiState {
    pub views: HashMap<String, AgentTuiView>,
    pub notices: HashMap<String, String>,
    pub menu: Option<String>,
    /// Session whose agent-header Subagents switcher menu is open.
    pub subagent_menu: Option<String>,
    /// Child row currently hovered in the switcher menu (shows details).
    pub subagent_hover: Option<String>,
}

impl AgentTuiState {
    fn get_mut(&mut self, session: &str) -> Option<&mut AgentTuiView> {
        self.views.get_mut(session)
    }

    #[cfg(test)]
    pub(super) fn insert_view(&mut self, session: &str, workspace: &str, view: TerminalView) {
        self.views.insert(
            session.to_owned(),
            AgentTuiView {
                view,
                workspace: workspace.to_owned(),
                sanitizer: BackgroundSanitizer::default(),
            },
        );
    }
}

/// Source strips SGR background colors from the Kitty glass theme so the
/// runtime TUI stays transparent. Escape sequences can be split across PTY
/// reads, so the last incomplete sequence is retained until the next chunk.
#[derive(Default)]
struct BackgroundSanitizer {
    pending: Vec<u8>,
}

impl BackgroundSanitizer {
    fn reset(&mut self) {
        self.pending.clear();
    }

    fn strip(&mut self, input: &[u8]) -> Vec<u8> {
        let mut value = std::mem::take(&mut self.pending);
        value.extend_from_slice(input);
        let mut output = Vec::with_capacity(value.len());
        let mut cursor = 0;
        while cursor < value.len() {
            let Some(relative) = value[cursor..]
                .windows(2)
                .position(|window| window == b"\x1b[")
            else {
                output.extend_from_slice(&value[cursor..]);
                break;
            };
            let start = cursor + relative;
            output.extend_from_slice(&value[cursor..start]);
            let mut final_index = start + 2;
            while final_index < value.len()
                && !(0x40..=0x7e).contains(&value[final_index])
            {
                final_index += 1;
            }
            if final_index >= value.len() {
                self.pending.extend_from_slice(&value[start..]);
                break;
            }
            let final_byte = value[final_index];
            if final_byte == b'm' {
                output.extend_from_slice(&strip_sgr_backgrounds(
                    &value[start + 2..final_index],
                ));
            } else {
                output.extend_from_slice(&value[start..=final_index]);
            }
            cursor = final_index + 1;
        }
        output
    }
}

fn strip_sgr_backgrounds(params: &[u8]) -> Vec<u8> {
    let parts = params
        .split(|byte| *byte == b';')
        .map(|part| String::from_utf8_lossy(part).into_owned())
        .collect::<Vec<_>>();
    let mut kept = Vec::new();
    let mut index = 0;
    while index < parts.len() {
        let part = parts[index].as_str();
        if part.contains(':') {
            if part.split(':').next() != Some("48") {
                kept.push(part.to_owned());
            }
            index += 1;
            continue;
        }
        if part == "48" {
            match parts.get(index + 1).map(String::as_str) {
                Some("5") => index += 3,
                Some("2") => index += 5,
                _ => index += 1,
            }
            continue;
        }
        if let Ok(code) = part.parse::<u16>()
            && ((40..=47).contains(&code) || (100..=107).contains(&code))
        {
            index += 1;
            continue;
        }
        kept.push(part.to_owned());
        index += 1;
    }
    if kept.is_empty() {
        return Vec::new();
    }
    format!("\u{1b}[{}m", kept.join(";")).into_bytes()
}

/// Source scales the embedded TUI down inside narrow panels.
pub(super) fn tui_metrics_for_width(width: f32) -> (f32, f32) {
    if width > 0. && width <= 520. {
        (10., 11.5)
    } else if width > 0. && width <= 720. {
        (11., 13.2)
    } else {
        (12., 15.)
    }
}

pub(super) fn tui_args_for_session(session: &str) -> Vec<String> {
    vec!["--session".into(), session.into()]
}

/// Source passes a child-only OpenCode config with its system theme while
/// preserving any inline preferences. `OPENCODE_CLI_CONFIG_CONTENT` is JSON5
/// in Source; native accepts JSON and rejects invalid inline config the same
/// way the IPC command does.
pub(super) fn tui_environment(
    inline: Option<&str>,
) -> Result<Vec<(String, String)>, String> {
    let mut preferences = match inline.filter(|value| !value.trim().is_empty()) {
        Some(value) => serde_json::from_str::<serde_json::Value>(value)
            .map_err(|error| format!("Could not parse OPENCODE_CLI_CONFIG_CONTENT: {error}"))?,
        None => serde_json::json!({}),
    };
    let object = preferences
        .as_object_mut()
        .ok_or_else(|| "OPENCODE_CLI_CONFIG_CONTENT must be a JSON object".to_owned())?;
    object.insert(
        "theme".into(),
        serde_json::json!({ "name": "system", "mode": "system" }),
    );
    Ok(vec![(
        "OPENCODE_CLI_CONFIG_CONTENT".into(),
        serde_json::to_string(&preferences).map_err(|error| error.to_string())?,
    )])
}

/// Source's session-choice subtitle wording.
fn close_panel_detail(agent_mode: bool) -> &'static str {
    if agent_mode {
        "Remove this model panel"
    } else {
        "Hide the agent panel"
    }
}

fn agent_session_choice_detail(is_visible: bool, tiled: bool) -> &'static str {
    if is_visible {
        if tiled {
            "In Agent Mode"
        } else {
            "Current coding workspace"
        }
    } else if tiled {
        "Add to Agent Mode"
    } else {
        "Switch workspace"
    }
}

fn subagent_status_icon(
    running: bool,
    theme: &Theme,
    debug_selector: String,
    id_suffix: String,
    animation_id: String,
) -> AnyElement {
    let status_id = format!("subagent-status-{id_suffix}");
    if running {
        use gpui::AnimationExt;
        div()
            .id(SharedString::from(status_id))
            .debug_selector(move || debug_selector.clone())
            .w(px(14.))
            .h(px(14.))
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_center()
            .child(
                glyph("working-spinner", 13., theme.faint).with_animation(
                    SharedString::from(animation_id),
                    gpui::Animation::new(Duration::from_millis(700)).repeat(),
                    |svg, progress| {
                        svg.with_transformation(gpui::Transformation::rotate(
                            gpui::percentage(progress),
                        ))
                    },
                ),
            )
            .into_any_element()
    } else {
        div()
            .id(SharedString::from(status_id))
            .debug_selector(move || debug_selector.clone())
            .size(px(14.))
            .flex_shrink_0()
            .rounded(px(999.))
            .bg(theme.green)
            .flex()
            .items_center()
            .justify_center()
            .child(glyph("check", 9., gpui::rgb(0xffffff)))
            .into_any_element()
    }
}

/// Paint one short accent segment clockwise around a rounded-rect border.
/// `progress` is a `0..1` animation phase; the pill's regular border remains
/// the static track underneath.
fn paint_perimeter_spinner(
    window: &mut Window,
    bounds: Bounds<Pixels>,
    progress: f32,
    color: gpui::Rgba,
    corner_radius: f32,
) {
    const INSET: f32 = 0.75;
    let x0 = f32::from(bounds.origin.x) + INSET;
    let y0 = f32::from(bounds.origin.y) + INSET;
    let width = (f32::from(bounds.size.width) - INSET * 2.).max(2.);
    let height = (f32::from(bounds.size.height) - INSET * 2.).max(2.);
    let radius = corner_radius.min(width / 2.).min(height / 2.);
    let straight_width = (width - 2. * radius).max(0.);
    let straight_height = (height - 2. * radius).max(0.);
    let arc = std::f32::consts::FRAC_PI_2 * radius;
    let total = 2. * straight_width + 2. * straight_height + 4. * arc;
    if total <= 0. {
        return;
    }
    let point_at = |distance: f32| -> (f32, f32) {
        let mut d = distance.rem_euclid(total);
        if d < straight_width {
            return (x0 + radius + d, y0);
        }
        d -= straight_width;
        if d < arc {
            let angle = -std::f32::consts::FRAC_PI_2
                + (d / arc) * std::f32::consts::FRAC_PI_2;
            let cx = x0 + width - radius;
            let cy = y0 + radius;
            return (cx + radius * angle.cos(), cy + radius * angle.sin());
        }
        d -= arc;
        if d < straight_height {
            return (x0 + width, y0 + radius + d);
        }
        d -= straight_height;
        if d < arc {
            let angle = (d / arc) * std::f32::consts::FRAC_PI_2;
            let cx = x0 + width - radius;
            let cy = y0 + height - radius;
            return (cx + radius * angle.cos(), cy + radius * angle.sin());
        }
        d -= arc;
        if d < straight_width {
            return (x0 + width - radius - d, y0 + height);
        }
        d -= straight_width;
        if d < arc {
            let angle = std::f32::consts::FRAC_PI_2
                + (d / arc) * std::f32::consts::FRAC_PI_2;
            let cx = x0 + radius;
            let cy = y0 + height - radius;
            return (cx + radius * angle.cos(), cy + radius * angle.sin());
        }
        d -= arc;
        if d < straight_height {
            return (x0, y0 + height - radius - d);
        }
        d -= straight_height;
        let angle = std::f32::consts::PI + (d / arc) * std::f32::consts::FRAC_PI_2;
        let cx = x0 + radius;
        let cy = y0 + radius;
        (cx + radius * angle.cos(), cy + radius * angle.sin())
    };
    let segment = (total * 0.22).clamp(8., total * 0.6);
    let start = progress.rem_euclid(1.0) * total;
    let steps = 40;
    let mut path = gpui::PathBuilder::stroke(px(1.6));
    let (sx, sy) = point_at(start);
    path.move_to(point(px(sx), px(sy)));
    for step in 1..=steps {
        let distance = start + segment * (step as f32 / steps as f32);
        let (x, y) = point_at(distance);
        path.line_to(point(px(x), px(y)));
    }
    if let Ok(path) = path.build() {
        window.paint_path(path, color);
    }
}

impl VelaApp {
    pub(super) fn saved_agent_panel_mode(&self, session: &str) -> AgentPanelMode {
        AgentPanelMode::from_saved(self.settings.agent_panel_modes.get(session))
    }

    /// A saved TUI choice stays selected while the runtime capability is
    /// temporarily unavailable, but the panel renders GUI until it returns.
    pub(super) fn agent_panel_mode(&self, session: &str) -> AgentPanelMode {
        match self.saved_agent_panel_mode(session) {
            AgentPanelMode::Tui if self.runtime_capabilities.tui => AgentPanelMode::Tui,
            _ => AgentPanelMode::Gui,
        }
    }

    pub(super) fn agent_panel_menu_open(&self, session: &str) -> bool {
        self.agent_tui.menu.as_deref() == Some(session)
    }

    pub(super) fn toggle_agent_panel_menu(&mut self, session: &str, cx: &mut Context<Self>) {
        if self.agent_panel_menu_open(session) {
            self.agent_tui.menu = None;
        } else {
            self.agent_tui.subagent_menu = None;
            self.agent_tui.menu = Some(session.to_owned());
        }
        cx.notify();
    }

    /// Subagent child sessions stay out of session pickers; they are reachable
    /// through the parent conversation's Subagents switcher instead.
    fn is_child_session_id(&self, id: &str) -> bool {
        self.sessions
            .iter()
            .any(|session| session.id == id && session.parent_id.is_some())
            || self
                .engine
                .view(id)
                .is_some_and(|view| view.summary().parent_id.is_some())
    }

    /// Source's `sessionChoices`: open views first, then this window's panels,
    /// deduplicated with the panel title and directory.
    pub(super) fn agent_panel_session_choices(&self) -> Vec<(String, String, String)> {
        let mut seen = std::collections::HashSet::new();
        let mut choices = Vec::new();
        for id in self.engine.open_session_ids() {
            if self.is_child_session_id(&id) || !seen.insert(id.clone()) {
                continue;
            }
            let directory = self
                .sessions
                .iter()
                .find(|session| session.id == id)
                .map(|session| session.directory.clone())
                .unwrap_or_default();
            choices.push((id.clone(), self.panel_title(&id), directory));
        }
        for panel in self.panels.entries() {
            if self.is_child_session_id(&panel.session) || !seen.insert(panel.session.clone()) {
                continue;
            }
            let directory = self
                .sessions
                .iter()
                .find(|session| session.id == panel.session)
                .map(|session| session.directory.clone())
                .unwrap_or_default();
            choices.push((panel.session.clone(), panel.title.clone(), directory));
        }
        if let Some(anchor) = &self.hidden_agent_anchor
            && !self.is_child_session_id(&anchor.session)
            && seen.insert(anchor.session.clone())
        {
            let directory = self
                .sessions
                .iter()
                .find(|session| session.id == anchor.session)
                .map(|session| session.directory.clone())
                .unwrap_or_default();
            choices.push((anchor.session.clone(), anchor.title.clone(), directory));
        }
        choices
    }

    /// Source's `selectAgentSession`: focus an attached session, otherwise
    /// replace the coding panel or add a panel while tiled.
    pub(super) fn choose_agent_panel_session(
        &mut self,
        session: String,
        cx: &mut Context<Self>,
    ) {
        if self.panels.contains(&session) {
            self.activate_panel(session, cx);
            return;
        }
        if self
            .hidden_agent_anchor
            .as_ref()
            .is_some_and(|panel| panel.session == session)
        {
            self.agent_panel_open = true;
            self.restore_hidden_agent_anchor(cx);
            if self.panels.contains(&session) {
                self.panels.activate(&session);
                self.active_id = Some(session);
            }
            cx.notify();
            return;
        }
        if self.agent_mode {
            self.show_session(session, false, cx);
        } else {
            self.show_session(session, true, cx);
        }
    }

    pub(super) fn close_agent_panel_menu(&mut self, cx: &mut Context<Self>) {
        if self.agent_tui.menu.take().is_some() {
            cx.notify();
        }
    }

    pub(super) fn close_subagent_menu(&mut self, cx: &mut Context<Self>) {
        let had_menu = self.agent_tui.subagent_menu.take().is_some();
        let had_hover = self.agent_tui.subagent_hover.take().is_some();
        if had_menu || had_hover {
            cx.notify();
        }
    }

    pub(super) fn subagent_menu_open(&self) -> bool {
        self.agent_tui.subagent_menu.is_some()
    }

    /// Workspace conversation breadcrumb shown while a subagent conversation
    /// is active: the main session pill on the left swaps back to the main
    /// conversation, followed by `/` and the bold active subagent title with
    /// a selector chevron for the subagent switcher menu.
    pub(super) fn render_conversation_tabs(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::default();
        let Some(active) = self.active_id.clone() else {
            return div().into_any_element();
        };
        let active_summary = self
            .sessions
            .iter()
            .find(|candidate| candidate.id == active)
            .cloned()
            .or_else(|| self.engine.view(&active).map(|view| view.summary()));
        let parent_hint = self
            .session_parent(&active)
            .map(|(parent, _)| parent)
            .or_else(|| {
                active_summary
                    .as_ref()
                    .and_then(|candidate| candidate.parent_id.clone())
            });
        let active_is_child = active_summary
            .as_ref()
            .is_some_and(|candidate| candidate.parent_id.is_some())
            || parent_hint.is_some();
        if !active_is_child {
            return div().into_any_element();
        }
        let root_id = if active_summary
            .as_ref()
            .is_some_and(|candidate| candidate.parent_id.is_some())
        {
            crate::subagent::root_session_id(&self.sessions, &active)
        } else if let Some(parent) = parent_hint.clone() {
            parent
        } else {
            crate::subagent::root_session_id(&self.sessions, &active)
        };
        if root_id.is_empty() || root_id == active {
            return div().into_any_element();
        }
        let main_title = self.panel_title(&root_id);
        let current_title = self.panel_title(&active);
        let menu_open = self.agent_tui.subagent_menu.as_deref() == Some(active.as_str());
        let main_target = root_id.clone();
        let menu_owner = active.clone();
        let main_aria = format!("Switch to main session {main_title}");
        div()
            .id("conversation-tabs")
            .debug_selector(|| "conversation-tabs".into())
            .role(Role::Navigation)
            .aria_label("Conversation breadcrumb")
            .w_full()
            .h(px(36.))
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap(px(6.))
            .px(px(8.))
            .bg(theme.agent)
            .border_b_1()
            .border_color(theme.border)
            .overflow_hidden()
            .child(
                div()
                    .id("conversation-main-session")
                    .debug_selector(|| "conversation-main-session".into())
                    .role(Role::Button)
                    .aria_label(SharedString::from(main_aria))
                    .h(px(28.))
                    .min_w_0()
                    .max_w(px(210.))
                    .px(px(10.))
                    .rounded(px(8.))
                    .bg(theme.selected)
                    .text_color(theme.dim)
                    .text_size(px(12.5))
                    .line_height(px(16.))
                    .flex()
                    .items_center()
                    .cursor_pointer()
                    .hover(|style| style.text_color(theme.text))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |app, _, _, cx| {
                        cx.stop_propagation();
                        app.agent_tui.subagent_menu = None;
                        app.agent_tui.subagent_hover = None;
                        app.agent_tui.menu = None;
                        app.activate_conversation_tab(main_target.clone(), cx);
                    }))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .child(SharedString::from(main_title)),
                    ),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .text_size(px(13.))
                    .text_color(theme.faint)
                    .child("/"),
            )
            .child(
                div()
                    .id("conversation-current-session")
                    .debug_selector(|| "conversation-current-session".into())
                    .role(Role::Label)
                    .aria_label(SharedString::from(current_title.clone()))
                    .min_w_0()
                    .max_w(px(260.))
                    .truncate()
                    .text_size(px(12.5))
                    .line_height(px(16.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.text)
                    .child(SharedString::from(current_title)),
            )
            .child(
                div()
                    .id("conversation-switcher")
                    .debug_selector(|| "conversation-switcher".into())
                    .role(Role::Button)
                    .aria_label("Switch subagent")
                    .aria_expanded(menu_open)
                    .size(px(20.))
                    .flex_shrink_0()
                    .rounded(px(5.))
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .text_color(theme.faint)
                    .hover(|style| style.bg(theme.selected).text_color(theme.text))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |app, _, _, cx| {
                        cx.stop_propagation();
                        if app.agent_tui.subagent_menu.as_deref()
                            == Some(menu_owner.as_str())
                        {
                            app.agent_tui.subagent_menu = None;
                            app.agent_tui.subagent_hover = None;
                        } else {
                            app.agent_tui.menu = None;
                            app.agent_tui.subagent_hover = None;
                            app.agent_tui.subagent_menu = Some(menu_owner.clone());
                        }
                        cx.notify();
                    }))
                    .child(crate::icons::inherited_glyph("chevron-up", 9.))
                    .child(crate::icons::inherited_glyph("chevron-down", 9.)),
            )
            .into_any_element()
    }

    /// Session-family switcher pill for the agent header. Shows the parent and
    /// every subagent child of the active conversation's root; while any
    /// subagent work is active an accent segment travels around its border.
    pub(super) fn render_subagent_switcher(
        &mut self,
        session: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = Theme::default();
        let active_summary = self
            .sessions
            .iter()
            .find(|candidate| candidate.id == session)
            .cloned()
            .or_else(|| self.engine.view(session).map(|view| view.summary()));
        let parent_hint = self
            .session_parent(session)
            .map(|(parent, _)| parent)
            .or_else(|| {
                active_summary
                    .as_ref()
                    .and_then(|candidate| candidate.parent_id.clone())
            });
        let active_is_child = active_summary
            .as_ref()
            .is_some_and(|candidate| candidate.parent_id.is_some())
            || parent_hint.is_some();
        let root_id = if active_summary
            .as_ref()
            .is_some_and(|candidate| candidate.parent_id.is_some())
        {
            crate::subagent::root_session_id(&self.sessions, session)
        } else if let Some(parent) = parent_hint.clone() {
            parent
        } else {
            crate::subagent::root_session_id(&self.sessions, session)
        };
        let mut children = crate::subagent::session_children(&self.sessions, &root_id);
        if active_is_child && !children.iter().any(|child| child.id == session) {
            let workspace = self.workspace_directory();
            children.insert(
                0,
                vela_core::session::SessionSummary {
                    id: session.to_owned(),
                    title: self.panel_title(session),
                    directory: workspace,
                    updated_at: active_summary
                        .as_ref()
                        .map(|candidate| candidate.updated_at)
                        .unwrap_or(0),
                    parent_id: Some(root_id.clone()),
                    agent: active_summary
                        .as_ref()
                        .and_then(|candidate| candidate.agent.clone()),
                    runtime: active_summary
                        .as_ref()
                        .map(|candidate| candidate.runtime)
                        .unwrap_or_default(),
                },
            );
        }
        if children.is_empty() && !active_is_child {
            return div().into_any_element();
        }
        let count = children.len();
        let menu_open = self.agent_tui.subagent_menu.as_deref() == Some(session);
        let child_busy = children.iter().any(|child| {
            self.engine
                .view(&child.id)
                .is_some_and(|view| view.phase().is_active())
        }) || self.panels.entries().iter().any(|panel| {
            panel.phase.is_active()
                && children.iter().any(|child| child.id == panel.session)
        });
        let active = crate::subagent::subagent_processing(
            &self.blocks,
            active_is_child,
            self.phase.is_active(),
            child_busy,
        );
        let owner = session.to_owned();
        // Crisp hairline pill: quiet 2% fill, 8% hairline, 20px tall so it
        // reads level with the header's icon controls instead of towering
        // over them. Width is tuned to ~30% narrower than the old chip while
        // keeping the robot glyph, "Subagents" label and count visible.
        const PILL_RADIUS: f32 = 6.;
        let on_hover = String::from("subagent-pill");
        let icon_hover = on_hover.clone();
        let label_hover = on_hover.clone();
        let count_hover = on_hover.clone();
        let mut pill = div()
            .id("subagent-switcher")
            .debug_selector(|| "subagent-switcher".into())
            .role(Role::Button)
            .aria_label(SharedString::from(format!("Subagents, {count}")))
            .aria_expanded(menu_open)
            .group(on_hover)
            .relative()
            .h(px(20.))
            .pl(px(2.))
            .pr(px(3.))
            .flex()
            .items_center()
            .gap(px(2.))
            .rounded(px(PILL_RADIUS))
            .border_1()
            .border_color(theme.text.opacity(0.08))
            .bg(theme.text.opacity(0.015))
            .text_color(theme.faint)
            .cursor_pointer()
            .hover(move |style| {
                style
                    .bg(theme.text.opacity(0.04))
                    .border_color(theme.text.opacity(0.16))
                    .text_color(theme.text)
            })
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |app, _, _, cx| {
                cx.stop_propagation();
                if app.agent_tui.subagent_menu.as_deref() == Some(owner.as_str()) {
                    app.agent_tui.subagent_menu = None;
                    app.agent_tui.subagent_hover = None;
                } else {
                    app.agent_tui.menu = None;
                    app.agent_tui.subagent_hover = None;
                    app.agent_tui.subagent_menu = Some(owner.clone());
                }
                cx.notify();
            }))
            .child(
                div()
                    .flex_shrink_0()
                    .text_color(theme.faint.opacity(0.86))
                    .group_hover(icon_hover, move |style| {
                        style.text_color(theme.text.opacity(0.88))
                    })
                    .child(crate::icons::inherited_glyph("robot", 12.)),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(2.))
                    .child(
                        div()
                            .whitespace_nowrap()
                            .text_size(px(10.))
                            .line_height(px(13.))
                            .text_color(theme.dim)
                            .group_hover(label_hover, move |style| {
                                style.text_color(theme.text)
                            })
                            .child("Subagents"),
                    )
                    .child(
                        div()
                            .whitespace_nowrap()
                            .text_size(px(10.))
                            .line_height(px(13.))
                            .text_color(theme.faint)
                            .group_hover(count_hover, move |style| {
                                style.text_color(theme.text)
                            })
                            .child(SharedString::from(count.to_string())),
                    ),
            );
        if active {
            use gpui::AnimationExt;
            let paint_progress = Rc::new(std::cell::Cell::new(0.0_f32));
            let anim_progress = paint_progress.clone();
            let accent = theme.accent;
            let overlay = div()
                .debug_selector(|| "subagent-switcher-spinner".into())
                .absolute()
                .inset_0()
                .child(
                    gpui::canvas(
                        |_, _, _| (),
                        move |bounds, _, window, _| {
                            paint_perimeter_spinner(
                                window,
                                bounds,
                                paint_progress.get(),
                                accent,
                                PILL_RADIUS,
                            );
                        },
                    )
                    .size_full(),
                )
                .with_animation(
                    SharedString::from(format!("subagent-pill-spinner-{session}")),
                    gpui::Animation::new(Duration::from_millis(1400)).repeat(),
                    move |element, progress| {
                        anim_progress.set(progress);
                        element
                    },
                );
            pill = pill.child(overlay);
        }
        let menu_top = 24.;
        let mut root = div().relative().flex_shrink_0().child(pill);
        if menu_open {
            let root_summary = self
                .sessions
                .iter()
                .find(|candidate| candidate.id == root_id)
                .cloned()
                .or_else(|| self.engine.view(&root_id).map(|view| view.summary()));
            let root_directory = root_summary
                .as_ref()
                .map(|summary| summary.directory.clone())
                .filter(|directory| !directory.is_empty())
                .unwrap_or_else(|| self.workspace_directory());
            let home = std::env::var("HOME").ok();
            let (environment_name, environment_path) =
                crate::subagent::environment_label(&root_directory, home.as_deref());
            let now_ms = crate::browser_downloads::now_ms();
            let mut menu = div()
                .id("subagent-menu")
                .debug_selector(|| "subagent-menu".into())
                .role(Role::Menu)
                .aria_label("Subagent sessions")
                .absolute()
                .top(px(menu_top))
                .right(px(0.))
                .w(px(300.))
                .p(px(8.))
                .bg(if theme.is_kitty() {
                    theme::rgba(16, 22, 36, 0.96)
                } else {
                    theme.elevated
                })
                .border_1()
                .border_color(theme.border)
                .rounded(px(12.))
                .shadow(theme.small_shadow())
                .flex()
                .flex_col()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|_, _, _, cx| cx.stop_propagation()))
                .on_mouse_down_out(cx.listener(|app, _, _, cx| {
                    app.close_subagent_menu(cx);
                }));
            menu = menu.child(
                div()
                    .debug_selector(|| "subagent-menu-environment-heading".into())
                    .px(px(8.))
                    .pt(px(2.))
                    .pb(px(4.))
                    .text_size(px(10.5))
                    .line_height(px(14.))
                    .text_color(theme.dim)
                    .child("Environment"),
            );
            let environment_target = root_id.clone();
            menu = menu.child(
                div()
                    .id("subagent-menu-environment")
                    .debug_selector(|| "subagent-menu-environment".into())
                    .role(Role::MenuItem)
                    .aria_label(SharedString::from(format!(
                        "Switch to workspace {environment_name}"
                    )))
                    .w_full()
                    .h(px(32.))
                    .px(px(8.))
                    .rounded(px(7.))
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .text_size(px(12.5))
                    .line_height(px(16.))
                    .cursor_pointer()
                    .hover(|style| style.bg(theme.selected))
                    .on_click(cx.listener(move |app, _, _, cx| {
                        cx.stop_propagation();
                        app.agent_tui.subagent_menu = None;
                        app.agent_tui.subagent_hover = None;
                        app.agent_tui.menu = None;
                        if app
                            .conversation_tabs
                            .iter()
                            .any(|id| id == &environment_target)
                        {
                            app.activate_conversation_tab(
                                environment_target.clone(),
                                cx,
                            );
                        } else {
                            app.reopen_session(environment_target.clone(), cx);
                        }
                    }))
                    .child(glyph("folder", 14., theme.dim))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .flex()
                            .items_center()
                            .gap(px(4.))
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .whitespace_nowrap()
                                    .text_color(theme.text)
                                    .child(SharedString::from(environment_name.clone())),
                            )
                            .when(!environment_path.is_empty(), |row| {
                                row.child(
                                    div()
                                        .flex_shrink_0()
                                        .text_color(theme.faint)
                                        .child("·"),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_color(theme.faint)
                                        .child(SharedString::from(environment_path.clone())),
                                )
                            }),
                    ),
            );
            menu = menu.child(
                div()
                    .h(px(1.))
                    .mx(px(4.))
                    .my(px(6.))
                    .bg(theme.border),
            );
            menu = menu.child(
                div()
                    .debug_selector(|| "subagent-menu-subagents-heading".into())
                    .px(px(8.))
                    .pt(px(1.))
                    .pb(px(5.))
                    .flex()
                    .items_center()
                    .gap(px(7.))
                    .child(
                        div()
                            .text_size(px(11.))
                            .line_height(px(15.))
                            .text_color(theme.dim)
                            .child("Subagents"),
                    )
                    .child(
                        div()
                            .debug_selector(|| "subagent-menu-count".into())
                            .min_w(px(18.))
                            .h(px(16.))
                            .px(px(5.))
                            .rounded(px(999.))
                            .bg(theme.selected)
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(10.))
                            .line_height(px(12.))
                            .text_color(theme.dim)
                            .child(SharedString::from(count.to_string())),
                    ),
            );
            for child in &children {
                let is_current = child.id == session;
                let title = if child.title.trim().is_empty() {
                    child.id.clone()
                } else {
                    child.title.clone()
                };
                let item_id = child.id.clone();
                let row_selector = format!("subagent-menu-item-{}", child.id);
                let meta_selector = format!("subagent-menu-meta-{}", child.id);
                let running = crate::subagent::child_processing(
                    &self.blocks,
                    &child.id,
                    session,
                    self.phase.is_active(),
                    self.engine
                        .view(&child.id)
                        .is_some_and(|view| view.phase().is_active()),
                    self.panels.entries().iter().any(|panel| {
                        panel.session == child.id && panel.phase.is_active()
                    }),
                );
                // Session summaries carry epoch milliseconds; ignore ordinal
                // fixture timestamps rather than rendering a bogus age.
                let meta = if child.updated_at >= 1_000_000_000_000 {
                    crate::subagent::subagent_status_meta(
                        running,
                        child.updated_at,
                        now_ms,
                    )
                } else {
                    String::new()
                };
                let status_selector = if running {
                    format!("subagent-menu-status-running-{}", child.id)
                } else {
                    format!("subagent-menu-status-complete-{}", child.id)
                };
                let status_icon = subagent_status_icon(
                    running,
                    &theme,
                    status_selector,
                    format!("row-{}", child.id),
                    format!("subagent-menu-spinner-{}", child.id),
                );
                let root_target = root_id.clone();
                let hover_id = child.id.clone();
                let unhover_id = child.id.clone();
                menu = menu.child(
                    div()
                        .id(SharedString::from(format!("subagent-menu-item-{}", child.id)))
                        .debug_selector(move || row_selector.clone())
                        .role(Role::MenuItem)
                        .aria_label(SharedString::from(format!("Switch to {title}")))
                        .aria_selected(is_current)
                        .w_full()
                        .h(px(32.))
                        .px(px(8.))
                        .rounded(px(7.))
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .text_size(px(12.5))
                        .line_height(px(16.))
                        .text_color(theme.text)
                        .when(is_current, |row| row.bg(theme.selected))
                        .cursor_pointer()
                        .hover(|style| style.bg(theme.selected))
                        .on_hover(cx.listener(move |app, hovered: &bool, _, cx| {
                            if *hovered {
                                if app.agent_tui.subagent_hover.as_deref()
                                    != Some(hover_id.as_str())
                                {
                                    app.agent_tui.subagent_hover =
                                        Some(hover_id.clone());
                                    cx.notify();
                                }
                            } else if app.agent_tui.subagent_hover.as_deref()
                                == Some(unhover_id.as_str())
                            {
                                app.agent_tui.subagent_hover = None;
                                cx.notify();
                            }
                        }))
                        .on_click(cx.listener(move |app, _, _, cx| {
                            cx.stop_propagation();
                            app.open_subagent_tab(
                                item_id.clone(),
                                root_target.clone(),
                                cx,
                            );
                        }))
                        .child(status_icon)
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .child(SharedString::from(title)),
                        )
                        .when(!meta.is_empty(), |row| {
                            row.child(
                                div()
                                    .debug_selector(move || meta_selector.clone())
                                    .flex_shrink_0()
                                    .whitespace_nowrap()
                                    .text_size(px(11.))
                                    .line_height(px(15.))
                                    .text_color(theme.faint)
                                    .child(SharedString::from(meta)),
                            )
                        })
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_color(theme.faint)
                                .child(crate::icons::inherited_glyph("chevron-right", 12.)),
                        ),
                );
            }
            root = root.child(menu);
            if let Some(hovered) = self.agent_tui.subagent_hover.clone()
                && let Some(index) = children.iter().position(|child| child.id == hovered)
            {
                let child = &children[index];
                let title = if child.title.trim().is_empty() {
                    child.id.clone()
                } else {
                    child.title.clone()
                };
                let running = crate::subagent::child_processing(
                    &self.blocks,
                    &child.id,
                    session,
                    self.phase.is_active(),
                    self.engine
                        .view(&child.id)
                        .is_some_and(|view| view.phase().is_active()),
                    self.panels.entries().iter().any(|panel| {
                        panel.session == child.id && panel.phase.is_active()
                    }),
                );
                let failed = self
                    .engine
                    .view(&child.id)
                    .is_some_and(|view| view.phase() == SessionPhase::Error);
                let status_text = crate::subagent::subagent_status_line(running, failed);
                let status_color = if failed {
                    theme.red
                } else if running {
                    theme.accent
                } else {
                    theme.green
                };
                let age = if child.updated_at >= 1_000_000_000_000 {
                    crate::subagent::subagent_status_meta(false, child.updated_at, now_ms)
                } else {
                    String::new()
                };
                let name = child
                    .agent
                    .as_deref()
                    .map(str::trim)
                    .filter(|agent| !agent.is_empty())
                    .unwrap_or("Subagent");
                let tokens = self
                    .engine
                    .usage(&child.id)
                    .map(|usage| usage.total_tokens())
                    .filter(|total| *total > 0)
                    .or_else(|| {
                        self.engine
                            .usage_totals_by_session()
                            .into_iter()
                            .find(|row| row.session_id == child.id)
                            .map(|row| row.totals.total)
                            .filter(|total| *total > 0)
                    });
                let duration_ms =
                    crate::subagent::subagent_duration_ms(&self.blocks, &child.id, now_ms)
                        .or_else(|| {
                            self.engine.view(&root_id).and_then(|view| {
                                crate::subagent::subagent_duration_ms(
                                    &view.blocks(),
                                    &child.id,
                                    now_ms,
                                )
                            })
                        })
                        .or_else(|| {
                            self.engine.view(&child.id).and_then(|view| {
                                crate::subagent::transcript_duration_ms(&view.blocks())
                            })
                        });
                let status_selector = if running {
                    format!("subagent-tooltip-status-running-{}", child.id)
                } else {
                    format!("subagent-tooltip-status-complete-{}", child.id)
                };
                let tooltip = div()
                    .id("subagent-tooltip")
                    .debug_selector(|| "subagent-tooltip".into())
                    .role(Role::Tooltip)
                    .aria_label(SharedString::from(format!("{title}, {status_text}")))
                    .absolute()
                    .top(px(menu_top + 94. + 32. * index as f32 + 2.))
                    .right(px(310.))
                    .w(px(222.))
                    .p(px(12.))
                    .rounded(px(12.))
                    .border_1()
                    .border_color(theme.border)
                    .bg(if theme.is_kitty() {
                        theme::rgba(16, 22, 36, 0.96)
                    } else {
                        theme.elevated
                    })
                    .shadow(theme.medium_shadow())
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .text_size(px(11.))
                    .line_height(px(15.))
                    .text_color(theme.dim)
                    .child(
                        div()
                            .debug_selector(|| "subagent-tooltip-title".into())
                            .text_size(px(13.))
                            .line_height(px(17.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.text)
                            .line_clamp(2)
                            .child(SharedString::from(title)),
                    )
                    .child(
                        div()
                            .debug_selector(|| "subagent-tooltip-status".into())
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(subagent_status_icon(
                                running,
                                &theme,
                                status_selector,
                                format!("tooltip-{}", child.id),
                                format!("subagent-tooltip-spinner-{}", child.id),
                            ))
                            .child(
                                div()
                                    .text_color(status_color)
                                    .child(SharedString::from(status_text)),
                            ),
                    )
                    .when(!age.is_empty(), |tip| {
                        tip.child(
                            div()
                                .debug_selector(|| "subagent-tooltip-age".into())
                                .text_color(theme.faint)
                                .child(SharedString::from(age)),
                        )
                    })
                    .child(
                        div()
                            .debug_selector(|| "subagent-tooltip-name".into())
                            .text_color(theme.faint)
                            .child(SharedString::from(format!("Name: {name}"))),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(10.))
                            .when_some(tokens, |row, tokens| {
                                row.child(
                                    div()
                                        .debug_selector(|| "subagent-tooltip-tokens".into())
                                        .flex()
                                        .items_center()
                                        .gap(px(4.))
                                        .text_color(theme.faint)
                                        .child(glyph("database", 13., theme.faint))
                                        .child(SharedString::from(format!(
                                            "{} tok",
                                            crate::subagent::format_subagent_tokens(tokens)
                                        ))),
                                )
                            })
                            .when_some(duration_ms, |row, duration| {
                                row.child(
                                    div()
                                        .debug_selector(|| "subagent-tooltip-duration".into())
                                        .flex()
                                        .items_center()
                                        .gap(px(4.))
                                        .text_color(theme.faint)
                                        .child(glyph("clock", 13., theme.faint))
                                        .child(SharedString::from(
                                            crate::subagent::format_subagent_duration(
                                                duration,
                                            ),
                                        )),
                                )
                            }),
                    );
                root = root.child(tooltip);
            }
        }
        root.into_any_element()
    }

    pub(super) fn choose_agent_panel_mode(
        &mut self,
        session: &str,
        mode: AgentPanelMode,
        cx: &mut Context<Self>,
    ) {
        self.agent_tui.menu = None;
        if mode == AgentPanelMode::Tui && !self.runtime_capabilities.tui {
            self.agent_tui
                .notices
                .insert(session.to_owned(), "TUI is unavailable for this runtime.".into());
            cx.notify();
            return;
        }
        self.agent_tui.notices.remove(session);
        self.settings
            .agent_panel_modes
            .insert(session.to_owned(), mode.as_str().to_owned());
        self.persist_preferences(cx);
        match mode {
            AgentPanelMode::Gui => self.stop_agent_tui(session),
            AgentPanelMode::Tui => self.ensure_agent_tui(session, cx),
        }
        cx.notify();
    }

    /// Source keeps the GUI/TUI switch, the runtime capability reason and the
    /// close action in one options menu opened from the panel header.
    pub(super) fn render_agent_panel_options(
        &mut self,
        session: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = Theme::default();
        let open = self.agent_panel_menu_open(session);
        let owner = session.to_owned();
        let selector = format!("agent-panel-options-{session}");
        let mut root = div().relative().flex_shrink_0().child(
            div()
                .id(SharedString::from(format!("agent-panel-options-{session}")))
                .debug_selector(move || selector.clone())
                .role(Role::Button)
                .aria_label("Agent panel options")
                .aria_expanded(open)
                .focusable()
                .tab_stop(true)
                .size(px(28.))
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(7.))
                .text_color(if open { theme.accent } else { theme.dim })
                .cursor_pointer()
                .hover(|style| style.bg(theme.selected).text_color(theme.text))
                .on_click(cx.listener(move |app, _, _, cx| {
                    cx.stop_propagation();
                    app.toggle_agent_panel_menu(&owner, cx);
                }))
                .on_key_down(cx.listener(move |app, event: &KeyDownEvent, _, cx| {
                    if event.keystroke.key == "escape" {
                        app.close_agent_panel_menu(cx);
                        cx.stop_propagation();
                    }
                }))
                .child(
                    div()
                        .debug_selector({
                            let selector = format!("agent-panel-options-glyph-{session}");
                            move || selector.clone()
                        })
                        .flex_shrink_0()
                        .size(px(AGENT_HEADER_MENU_ICON_SIZE))
                        .child(crate::icons::inherited_glyph(
                            "more-horizontal",
                            AGENT_HEADER_MENU_ICON_SIZE,
                        )),
                ),
        );
        if open {
            let menu_selector = format!("agent-panel-options-menu-{session}");
            let mut menu = div()
                .id(SharedString::from(format!(
                    "agent-panel-options-menu-{session}"
                )))
                .debug_selector(move || menu_selector.clone())
                .role(Role::Menu)
                .aria_label("Agent panel options")
                .absolute()
                .top(px(32.))
                .right(px(0.))
                .w(px(260.))
                .p(px(4.))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|_, _, _, cx| cx.stop_propagation()))
                .on_mouse_down_out(cx.listener(|app, _, _, cx| {
                    app.close_agent_panel_menu(cx);
                }))
                .bg(if theme.is_kitty() {
                    theme::rgba(16, 22, 36, 0.96)
                } else {
                    theme.elevated
                })
                .border_1()
                .border_color(theme.border_strong)
                .rounded(px(10.))
                .shadow(theme.small_shadow())
                .flex()
                .flex_col();
            menu = menu.child(
                self.agent_mode_menu_item(session, AgentPanelMode::Gui, cx),
            );
            menu = menu.child(
                self.agent_mode_menu_item(session, AgentPanelMode::Tui, cx),
            );
            menu = menu.child(
                div()
                    .h(px(1.))
                    .mx(px(2.))
                    .my(px(4.))
                    .bg(theme.border),
            );
            menu = menu.child(self.render_usage_button(session, cx));
            let choices = self.agent_panel_session_choices();
            if !choices.is_empty() {
                let agent_mode = self.agent_mode;
                let mut visible = self
                    .panels
                    .entries()
                    .iter()
                    .map(|panel| panel.session.clone())
                    .collect::<std::collections::HashSet<_>>();
                if let Some(anchor) = &self.hidden_agent_anchor {
                    visible.insert(anchor.session.clone());
                }
                menu = menu.child(
                    div()
                        .h(px(1.))
                        .mx(px(2.))
                        .my(px(4.))
                        .bg(theme.border),
                );
                menu = menu.child(
                    div()
                        .debug_selector(|| "agent-panel-sessions-heading".into())
                        .px(px(8.))
                        .pt(px(4.))
                        .pb(px(3.))
                        .text_size(px(10.))
                        .text_color(theme.faint)
                        .child("Active sessions"),
                );
                for (id, title, _directory) in choices {
                    let is_visible = visible.contains(&id);
                    let detail = agent_session_choice_detail(is_visible, agent_mode);
                    let row_id = format!("agent-panel-session-choice-{id}");
                    let debug_id = row_id.clone();
                    let choose = id.clone();
                    menu = menu.child(
                        div()
                            .id(SharedString::from(row_id))
                            .debug_selector(move || debug_id.clone())
                            .role(Role::MenuItem)
                            .aria_label(SharedString::from(title.clone()))
                            .aria_toggled(if is_visible {
                                gpui::Toggled::True
                            } else {
                                gpui::Toggled::False
                            })
                            .w_full()
                            .px(px(8.))
                            .py(px(6.))
                            .rounded(px(6.))
                            .flex()
                            .flex_col()
                            .items_start()
                            .gap(px(1.))
                            .text_size(px(11.))
                            .text_color(if is_visible {
                                theme.accent
                            } else {
                                theme.text
                            })
                            .cursor_pointer()
                            .hover(|style| style.bg(theme.selected))
                            .on_click(cx.listener(move |app, _, _, cx| {
                                cx.stop_propagation();
                                app.close_agent_panel_menu(cx);
                                app.choose_agent_panel_session(choose.clone(), cx);
                            }))
                            .child(
                                div()
                                    .w_full()
                                    .min_w_0()
                                    .truncate()
                                    .child(SharedString::from(title)),
                            )
                            .child(
                                div()
                                    .text_size(px(10.))
                                    .text_color(theme.dim)
                                    .child(detail),
                            ),
                    );
                }
            }
            menu = menu.child(
                div()
                    .h(px(1.))
                    .mx(px(2.))
                    .my(px(4.))
                    .bg(theme.border),
            );
            let close_session = session.to_owned();
            let close_selector = format!("agent-panel-options-close-{session}");
            menu = menu.child(
                div()
                    .id(SharedString::from(format!(
                        "agent-panel-options-close-{session}"
                    )))
                    .debug_selector(move || close_selector.clone())
                    .role(Role::MenuItem)
                    .aria_label("Close panel")
                    .w_full()
                    .px(px(8.))
                    .py(px(7.))
                    .rounded(px(6.))
                    .flex()
                    .flex_col()
                    .items_start()
                    .gap(px(2.))
                    .text_size(px(11.))
                    .text_color(theme.text)
                    .cursor_pointer()
                    .hover(|style| style.bg(theme.selected))
                    .on_click(cx.listener(move |app, _, _, cx| {
                        cx.stop_propagation();
                        app.close_agent_panel_menu(cx);
                        app.close_panel(close_session.clone(), cx);
                    }))
                    .child("Close panel")
                    .child(
                        div()
                            .text_size(px(10.))
                            .text_color(theme.faint)
                            .child(close_panel_detail(self.agent_mode)),
                    ),
            );
            root = root.child(menu);
        }
        root.into_any_element()
    }

    fn agent_mode_menu_item(
        &self,
        session: &str,
        mode: AgentPanelMode,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = Theme::default();
        let title = match mode {
            AgentPanelMode::Gui => "GUI",
            AgentPanelMode::Tui => "TUI",
        };
        let selected = self.agent_panel_mode(session) == mode;
        let disabled = mode == AgentPanelMode::Tui && !self.runtime_capabilities.tui;
        let detail = match mode {
            AgentPanelMode::Gui => "Vela agent panel",
            AgentPanelMode::Tui if disabled => "Unavailable",
            AgentPanelMode::Tui => "Terminal interface",
        };
        let owner = session.to_owned();
        let selector = format!("agent-panel-mode-{}-{session}", mode.as_str());
        let mut item = div()
            .id(SharedString::from(format!(
                "agent-panel-mode-{}-{session}",
                mode.as_str()
            )))
            .debug_selector(move || selector.clone())
            .role(Role::MenuItemRadio)
            .aria_label(title)
            .aria_selected(selected)
            .w_full()
            .px(px(8.))
            .py(px(7.))
            .rounded(px(6.))
            .flex()
            .flex_col()
            .items_start()
            .gap(px(2.))
            .text_size(px(11.))
            .text_color(if disabled { theme.faint } else { theme.text })
            .when(selected, |item| item.bg(theme.selected))
            .when(disabled, |item| item.opacity(0.55));
        // Source styles the TUI row disabled but leaves the click handler in
        // place so it can explain why the runtime cannot host a TUI.
        item = item.cursor_pointer().hover(|style| style.bg(theme.selected)).on_click(
            cx.listener(move |app, _, _, cx| {
                cx.stop_propagation();
                app.choose_agent_panel_mode(&owner, mode, cx);
            }),
        );
        item.child(title)
            .child(
                div()
                    .text_size(px(10.))
                    .text_color(if selected { theme.accent } else { theme.faint })
                    .child(detail),
            )
            .into_any_element()
    }

    pub(super) fn ensure_agent_tui_views(&mut self, cx: &mut Context<Self>) {
        let sessions = self
            .panels
            .entries()
            .iter()
            .map(|panel| panel.session.clone())
            .collect::<HashSet<_>>();
        let stale = self
            .agent_tui
            .views
            .keys()
            .filter(|session| !sessions.contains(*session))
            .cloned()
            .collect::<Vec<_>>();
        for session in stale {
            self.stop_agent_tui(&session);
        }
        for session in sessions {
            self.ensure_agent_tui(&session, cx);
        }
    }

    fn ensure_agent_tui(&mut self, session: &str, cx: &mut Context<Self>) {
        if self.agent_panel_mode(session) != AgentPanelMode::Tui {
            self.stop_agent_tui(session);
            return;
        }
        let Some(view) = self.engine.view(session) else {
            return;
        };
        let workspace = view.summary().directory.clone();
        if workspace.is_empty() {
            return;
        }
        if let Some(existing) = self.agent_tui.views.get(session)
            && existing.workspace != workspace
        {
            self.stop_agent_tui(session);
        }
        if self.agent_tui.views.contains_key(session) {
            return;
        }
        if !self.start_agent_tui(session, &workspace, cx) {
            let notice = self
                .agent_tui
                .notices
                .get(session)
                .cloned()
                .unwrap_or_else(|| "Could not start the agent TUI".into());
            self.agent_tui.notices.insert(session.to_owned(), notice);
            self.settings
                .agent_panel_modes
                .insert(session.to_owned(), AgentPanelMode::Gui.as_str().into());
            self.persist_preferences(cx);
        }
    }

    fn start_agent_tui(
        &mut self,
        session: &str,
        workspace: &str,
        cx: &mut Context<Self>,
    ) -> bool {
        let configured = std::env::var_os("VELA_OPENCODE_BINARY");
        let path_var = std::env::var_os("PATH");
        let Some(program) = find_tui_program(configured.as_deref(), path_var.as_deref()) else {
            self.agent_tui.notices.insert(
                session.to_owned(),
                "OpenCode CLI was not found. Install OpenCode or set VELA_OPENCODE_BINARY.".into(),
            );
            return false;
        };
        let program = program.to_string_lossy().into_owned();
        let envs = match tui_environment(
            std::env::var("OPENCODE_CLI_CONFIG_CONTENT")
                .ok()
                .as_deref(),
        ) {
            Ok(envs) => envs,
            Err(error) => {
                self.agent_tui.notices.insert(session.to_owned(), error);
                return false;
            }
        };
        let id = format!("term-{}", uuid::Uuid::new_v4());
        let mut terminal = TerminalView::new(id.clone(), 100, 24, cx);
        let input_id = id.clone();
        terminal.input_subscriptions.push(cx.subscribe(
            &terminal.input,
            move |app, _, event: &terminal_composition::Committed, cx| {
                let Some(view) = app.agent_tui.get_mut(&input_id) else {
                    return;
                };
                if !view.view.running {
                    return;
                }
                view.view.emulator.clear_selection();
                view.view.emulator.scroll_to_bottom();
                view.view.selecting = false;
                app.engine
                    .terminal_input(view.view.id.clone(), event.0.as_bytes().to_vec());
                cx.notify();
            },
        ));
        let composition_id = id.clone();
        terminal.input_subscriptions.push(cx.observe(
            &terminal.input,
            move |app, input, cx| {
                if input.read(cx).buffer.marked.is_some()
                    && let Some(entry) = app.agent_tui.views.get_mut(&composition_id)
                {
                    entry.view.emulator.scroll_to_bottom();
                }
                cx.notify();
            },
        ));
        terminal
            .input_subscriptions
            .push(cx.observe(&terminal.blink, |_, _, cx| {
                cx.notify();
            }));
        self.agent_tui.views.insert(
            session.to_owned(),
            AgentTuiView {
                view: terminal,
                workspace: workspace.to_owned(),
                sanitizer: BackgroundSanitizer::default(),
            },
        );
        self.engine
            .start_terminal_command(vela_engine::TerminalCommand {
                id,
                cwd: workspace.to_owned(),
                program,
                args: tui_args_for_session(session),
                envs,
                cols: 100,
                rows: 24,
            });
        true
    }

    pub(super) fn stop_agent_tui(&mut self, session: &str) {
        if let Some(entry) = self.agent_tui.views.remove(session) {
            self.engine.stop_terminal(entry.view.id);
        }
    }

    /// Feed terminal output into the embedded TUI when the id belongs to it.
    /// Returns `false` so the tray handler can try its own registry.
    pub(super) fn feed_agent_tui(
        &mut self,
        id: &str,
        data: &[u8],
        cx: &mut Context<Self>,
    ) -> bool {
        let kitty = Theme::default().is_kitty();
        for entry in self.agent_tui.views.values_mut() {
            if entry.view.id != id {
                continue;
            }
            let bytes = if kitty {
                entry.sanitizer.strip(data)
            } else {
                entry.sanitizer.reset();
                data.to_vec()
            };
            let replies = entry.view.emulator.feed(&bytes);
            if !replies.is_empty() {
                self.engine.terminal_input(id.to_owned(), replies);
            }
            cx.notify();
            return true;
        }
        false
    }

    pub(super) fn handle_agent_tui_exit(
        &mut self,
        id: &str,
        code: Option<i32>,
        cx: &mut Context<Self>,
    ) -> bool {
        let session = self
            .agent_tui
            .views
            .iter()
            .find(|(_, entry)| entry.view.id == id)
            .map(|(session, _)| session.clone());
        let Some(session) = session else {
            return false;
        };
        self.stop_agent_tui(&session);
        self.settings
            .agent_panel_modes
            .insert(session.clone(), AgentPanelMode::Gui.as_str().into());
        self.persist_preferences(cx);
        self.agent_tui
            .notices
            .insert(session.clone(), tui_exit_notice(code));
        if self.active_id.as_deref() == Some(session.as_str()) {
            self.composer_focus_pending = true;
        }
        cx.notify();
        true
    }

    pub(super) fn agent_tui_visible(&self, id: &str) -> bool {
        self.agent_tui.views.iter().any(|(session, entry)| {
            entry.view.id == id
                && self.agent_panel_mode(session) == AgentPanelMode::Tui
        })
    }

    pub(super) fn install_agent_tui_focus_reporting(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let pending = self
            .agent_tui
            .views
            .iter()
            .filter(|(_, entry)| !entry.view.focus_reporting)
            .map(|(session, entry)| {
                (
                    session.clone(),
                    entry.view.id.clone(),
                    entry.view.focus.clone(),
                    entry.view.input.clone(),
                )
            })
            .collect::<Vec<_>>();
        for (session, id, focus, input) in pending {
            let entered = id.clone();
            let enter = cx.on_focus(&focus, window, move |app, _, cx| {
                app.report_terminal_focus(&entered, true);
                cx.notify();
            });
            let left = id.clone();
            let leave = cx.on_blur(&focus, window, move |app, _, cx| {
                app.report_terminal_focus(&left, false);
                cx.notify();
            });
            let cancel =
                terminal_composition::cancel_composition_on_blur(&focus, input, window, cx);
            if let Some(entry) = self.agent_tui.views.get_mut(&session) {
                entry.view.focus_reporting = true;
                entry.view.input_subscriptions.push(enter);
                entry.view.input_subscriptions.push(leave);
                entry.view.input_subscriptions.push(cancel);
            }
        }
    }

    pub(super) fn render_agent_tui(
        &mut self,
        session: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.install_agent_tui_focus_reporting(window, cx);
        let Some(entry) = self.agent_tui.views.get_mut(session) else {
            return div().into_any_element();
        };
        let terminal = &mut entry.view;
        let focused = terminal.focus.is_focused(window) && window.is_window_active();
        terminal.blink.update(cx, |blink, cx| {
            blink.update_state(terminal.emulator.cursor_blinking(), focused, cx)
        });
        let cursor_blink_visible = terminal.blink.read(cx).cursor_visible();
        let width = terminal
            .geometry
            .get()
            .map(|(bounds, ..)| f32::from(bounds.size.width))
            .unwrap_or(AGENT_WIDTH);
        let (font_size, row_height) = tui_metrics_for_width(width);
        let cell_width = f32::from(
            window
                .text_system()
                .shape_line(
                    "W".into(),
                    px(font_size),
                    &[TextRun {
                        len: 1,
                        font: theme::source_editor_font(),
                        color: Theme::default().text.into(),
                        background_color: None,
                        underline: None,
                        strikethrough: None,
                    }],
                    None,
                )
                .width(),
        )
        .max(1.);
        let rows = terminal.rows as usize;
        let cols = terminal.cols as usize;
        let geometry = terminal.geometry.clone();
        terminal
            .input
            .read(cx)
            .anchor
            .set(terminal.emulator.cursor());
        let input_entity = terminal.input.clone();
        let input_focus = terminal.focus.clone();
        let focus = terminal.focus.clone();
        let terminal_mouse = terminal.emulator.mouse_report_mode()
            != vela_terminal::emulator::MouseReportMode::Off;
        let id = terminal.id.clone();
        let workspace = entry.workspace.clone();
        let session_for_fit = session.to_owned();
        let weak = cx.weak_entity();
        let grid = render_terminal_grid(
            terminal,
            cell_width,
            (rows, cols),
            cursor_blink_visible,
            (font_size, row_height),
            &Theme::default(),
            cx,
        );
        let owner = session.to_owned();
        div()
            .id(SharedString::from(format!("agent-tui-{session}")))
            .debug_selector({
                let selector = format!("agent-tui-{session}");
                move || selector.clone()
            })
            .role(Role::Group)
            .aria_label("Agent TUI")
            .key_context("VelaTerminal")
            .relative()
            .flex_1()
            .min_h_0()
            .w_full()
            .px(px(8.))
            .pt(px(6.))
            .bg(Theme::default().agent)
            .overflow_hidden()
            .track_focus(&focus)
            .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                window.focus(&focus, cx)
            })
            .on_mouse_down(MouseButton::Left, {
                let owner = owner.clone();
                cx.listener(move |app, event: &MouseDownEvent, window, cx| {
                    app.begin_agent_tui_selection(&owner, event, window, cx)
                })
            })
            .on_mouse_down(MouseButton::Right, {
                let owner = owner.clone();
                cx.listener(move |app, event: &MouseDownEvent, window, cx| {
                    app.begin_agent_tui_selection(&owner, event, window, cx)
                })
            })
            .on_mouse_down(MouseButton::Middle, {
                let owner = owner.clone();
                cx.listener(move |app, event: &MouseDownEvent, window, cx| {
                    app.begin_agent_tui_selection(&owner, event, window, cx)
                })
            })
            .on_scroll_wheel(cx.listener({
                let owner = owner.clone();
                move |app, event: &gpui::ScrollWheelEvent, _, cx| {
                    app.scroll_agent_tui(&owner, event, cx)
                }
            }))
            .on_key_down(cx.listener({
                let owner = owner.clone();
                move |app, event: &KeyDownEvent, window, cx| {
                    app.on_agent_tui_key(&owner, event, window, cx)
                }
            }))
            .on_action(cx.listener({
                let owner = owner.clone();
                move |app, _: &crate::input::Copy, _, cx| {
                    app.copy_agent_tui(&owner, cx)
                }
            }))
            .on_action(cx.listener({
                let owner = owner.clone();
                move |app, _: &crate::input::Paste, _, cx| {
                    app.paste_agent_tui(&owner, cx)
                }
            }))
            .cursor(if terminal_mouse {
                gpui::CursorStyle::Arrow
            } else {
                gpui::CursorStyle::IBeam
            })
            .child(grid)
            .child(
                gpui::canvas(
                    move |bounds, window, _| {
                        geometry.set(Some((bounds, cell_width, font_size, row_height)));
                        let Some(size) = vela_terminal::size::fit(
                            f32::from(bounds.size.width),
                            f32::from(bounds.size.height),
                            cell_width,
                            row_height,
                        ) else {
                            return;
                        };
                        let id = id.clone();
                        let workspace = workspace.clone();
                        let weak = weak.clone();
                        let owner = session_for_fit.clone();
                        window.on_next_frame(move |_, cx| {
                            let _ = weak.update(cx, |app, cx| {
                                app.fit_agent_tui(&owner, &id, &workspace, size, cx)
                            });
                        });
                    },
                    move |bounds, _, window, cx| {
                        window.handle_input(
                            &input_focus,
                            gpui::ElementInputHandler::new(bounds, input_entity.clone()),
                            cx,
                        );
                    },
                )
                .absolute()
                .inset_0(),
            )
            .into_any_element()
    }

    fn fit_agent_tui(
        &mut self,
        session: &str,
        id: &str,
        workspace: &str,
        size: vela_terminal::size::Size,
        cx: &mut Context<Self>,
    ) {
        let visible = self.agent_panel_mode(session) == AgentPanelMode::Tui;
        let Some(entry) = self.agent_tui.views.get_mut(session) else {
            return;
        };
        if entry.workspace != workspace || entry.view.id != id || !visible {
            return;
        }
        if entry.view.cols == size.cols && entry.view.rows == size.rows {
            return;
        }
        entry.view.cols = size.cols;
        entry.view.rows = size.rows;
        entry.view.emulator.resize(size.cols, size.rows);
        self.engine.terminal_resize(id, size.cols, size.rows);
        cx.notify();
    }

    pub(super) fn on_agent_tui_key(
        &mut self,
        session: &str,
        event: &KeyDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.agent_tui.views.contains_key(session) {
            return;
        }
        let key = event.keystroke.key.as_str();
        if event.keystroke.modifiers.platform && key == "c" {
            self.copy_agent_tui(session, cx);
            return;
        }
        if matches!(key, "pageup" | "pagedown") && event.keystroke.modifiers.shift {
            let lines = if key == "pageup" { 8 } else { -8 };
            if let Some(entry) = self.agent_tui.views.get_mut(session) {
                entry.view.emulator.scroll(lines);
            }
            cx.stop_propagation();
            cx.notify();
            return;
        }
        let paste = (event.keystroke.modifiers.platform && key == "v")
            || (event.keystroke.modifiers.shift && key == "insert");
        if paste {
            self.paste_agent_tui(session, cx);
            return;
        }
        let Some(entry) = self.agent_tui.views.get_mut(session) else {
            return;
        };
        if !entry.view.running {
            return;
        }
        if terminal_composition::platform_text(
            event,
            entry.view.input.read(cx).buffer.marked.is_some(),
        ) {
            return;
        }
        let bytes = encode_terminal_key(event, entry.view.emulator.app_cursor_mode());
        if !bytes.is_empty() {
            entry.view.input.update(cx, |input, cx| input.cancel(cx));
            entry.view.emulator.clear_selection();
            entry.view.selecting = false;
            entry.view.emulator.scroll_to_bottom();
            self.engine.terminal_input(entry.view.id.clone(), bytes);
        }
        cx.stop_propagation();
        cx.notify();
    }

    pub(super) fn paste_agent_tui(&mut self, session: &str, cx: &mut Context<Self>) {
        let Some(entry) = self.agent_tui.views.get_mut(session) else {
            return;
        };
        if !entry.view.running {
            return;
        }
        let Some(text) = cx
            .read_from_clipboard()
            .and_then(|item| item.text())
        else {
            return;
        };
        let bytes =
            vela_terminal::input::paste_bytes(&text, entry.view.emulator.bracketed_paste_mode());
        entry.view.emulator.scroll_to_bottom();
        entry.view.emulator.clear_selection();
        entry.view.selecting = false;
        entry.view.input.update(cx, |input, cx| input.cancel(cx));
        self.engine.terminal_input(entry.view.id.clone(), bytes);
        cx.stop_propagation();
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn close_panel_detail_follows_agent_mode() {
        assert_eq!(close_panel_detail(true), "Remove this model panel");
        assert_eq!(close_panel_detail(false), "Hide the agent panel");
    }

    #[test]
    fn agent_session_choice_details_match_source_wording() {
        assert_eq!(
            agent_session_choice_detail(true, false),
            "Current coding workspace"
        );
        assert_eq!(agent_session_choice_detail(true, true), "In Agent Mode");
        assert_eq!(agent_session_choice_detail(false, false), "Switch workspace");
        assert_eq!(agent_session_choice_detail(false, true), "Add to Agent Mode");
    }

    #[test]
    fn sanitizer_strips_kitty_backgrounds_and_keeps_other_sgr() {
        let mut state = BackgroundSanitizer::default();
        assert_eq!(
            state.strip(b"\x1b[101mbright"),
            b"bright".to_vec(),
            "bright background is removed while the text remains"
        );
        assert_eq!(
            state.strip(b"\x1b[1;48;5;0mglass"),
            b"\x1b[1mglass".to_vec(),
            "background color arguments are removed with the 48 parameter"
        );
        assert_eq!(
            state.strip(b"\x1b[48;2;12;80;35mdiff\x1b[49m"),
            b"diff\x1b[49m".to_vec()
        );
        assert_eq!(
            state.strip(b"\x1b[48:2::12:80:35mcolon"),
            b"colon".to_vec()
        );
    }

    #[test]
    fn sanitizer_handles_background_sequences_split_across_reads() {
        let mut state = BackgroundSanitizer::default();
        assert!(state.strip(b"\x1b[48;2;2;").is_empty());
        assert_eq!(state.strip(b"2;4mglass"), b"glass".to_vec());
        assert_eq!(state.strip(b"\x1b[1mbold"), b"\x1b[1mbold".to_vec());
    }

    #[test]
    fn tui_metrics_match_source_width_breakpoints() {
        assert_eq!(tui_metrics_for_width(480.), (10., 11.5));
        assert_eq!(tui_metrics_for_width(520.), (10., 11.5));
        assert_eq!(tui_metrics_for_width(521.), (11., 13.2));
        assert_eq!(tui_metrics_for_width(720.), (11., 13.2));
        assert_eq!(tui_metrics_for_width(721.), (12., 15.));
    }

    #[test]
    fn tui_command_matches_source_session_and_theme_contract() {
        assert_eq!(
            tui_args_for_session("session-1"),
            vec!["--session".to_owned(), "session-1".to_owned()]
        );
        let envs = tui_environment(None).unwrap();
        assert_eq!(envs.len(), 1);
        assert_eq!(envs[0].0, "OPENCODE_CLI_CONFIG_CONTENT");
        let value: serde_json::Value = serde_json::from_str(&envs[0].1).unwrap();
        assert_eq!(
            value["theme"],
            serde_json::json!({ "name": "system", "mode": "system" })
        );
    }

    #[test]
    fn tui_environment_preserves_inline_preferences_and_rejects_invalid_json() {
        let envs = tui_environment(Some(
            r#"{"theme":{"name":"catppuccin"},"animations":true}"#,
        ))
        .unwrap();
        let value: serde_json::Value = serde_json::from_str(&envs[0].1).unwrap();
        assert_eq!(value["animations"], true);
        assert_eq!(
            value["theme"],
            serde_json::json!({ "name": "system", "mode": "system" })
        );
        assert!(tui_environment(Some("{not json")).is_err());
    }
}
