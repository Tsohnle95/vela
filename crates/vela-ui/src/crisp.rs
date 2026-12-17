//! Crisp keeps the workspace and navigation in independent surfaces. All
//! session actions still go through the same VelaApp handlers as the rail.
use super::*;

#[derive(Default)]
pub(super) struct History {
    back: Vec<String>,
    forward: Vec<String>,
    navigating: bool,
}

impl History {
    pub(super) fn visit(&mut self, previous: Option<&str>, next: &str) {
        if !self.navigating
            && let Some(id) = previous.filter(|id| *id != next)
        {
            self.back.push(id.to_owned());
            if self.back.len() > 100 {
                self.back.remove(0);
            }
            self.forward.clear();
        }
    }
}

impl VelaApp {
    pub(super) fn is_crisp(&self) -> bool {
        self.ui_shell == UiShell::Crisp
    }

    pub(super) fn stacked_agent_height(&self) -> f32 {
        if self.is_crisp() { self.crisp_stacked_agent_height } else { 0. }
    }

    pub(super) fn terminal_display_height(&self, window: &Window) -> f32 {
        if self.stacked_agent_height() == 0. { return self.tray.height; }
        let available = f32::from(window.viewport_size().height)
            - self.crisp_header_height() - self.stacked_agent_height();
        self.tray.height.min((available - 164.).max(40.))
    }

    pub(super) fn crisp_overlays_sidebar(&self, window: &Window) -> bool {
        self.is_crisp() && f32::from(window.viewport_size().width) < self.sidebar_width + 340.
    }

    pub(super) fn close_crisp_pane(
        &mut self,
        group: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let workspace = self.document_workspace();
        if group > 0 {
            self.close_editor_group(group - 1, window, cx);
        } else if self.editor_group_layout(&workspace).is_empty() {
            if let Some(key) = self.editor_group_main_document(&workspace) {
                self.close_document(key, 0, window, cx);
            }
        } else {
            // Promote the first surviving pane with its own caret and scroll.
            // Keep the removed pane's documents open like close_editor_group.
            self.flush_autosave(cx);
            let promoted = self.editor_group_layout_mut(&workspace).remove(0);
            self.shift_editor_group_views(&workspace, 0, cx);
            self.set_editor_group_main(&workspace, promoted);
            self.retarget_editor_group_main(&workspace);
            self.editor_group_drag = None;
            self.editor_tab_drag_target = None;
            let next = self.active_editor_group(&workspace).saturating_sub(1);
            self.activate_editor_group(
                next,
                self.editor_group_document(next, &workspace),
                window,
                cx,
            );
            cx.notify();
        }
    }

    pub(super) fn crisp_header_height(&self) -> f32 {
        if self.crisp_stacked_groups {
            104.
        } else if self.crisp_compact_header {
            72.
        } else {
            40.
        }
    }

    fn crisp_tool(
        &self,
        id: &'static str,
        label: &'static str,
        code: &'static str,
        action: fn(&mut VelaApp, &mut Window, &mut Context<VelaApp>),
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = Theme::default();
        div()
            .id(id)
            .debug_selector(move || id.to_owned())
            .role(Role::Button)
            .aria_label(label)
            .tab_index(0)
            .size(px(30.))
            .flex_shrink_0()
            .rounded(px(8.))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .text_color(theme.dim)
            .hover(|s| s.bg(theme.selected).text_color(theme.text))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |app, _, window, cx| {
                cx.stop_propagation();
                action(app, window, cx)
            }))
            .child(if code == "split-editor" {
                crate::icons::inherited_glyph(code, 16.)
            } else {
                div()
                    .font_family(RAIL_CODICON_FAMILY)
                    .text_size(px(if code == "eaf0" { 13. } else { 16. }))
                    .line_height(px(16.))
                    .child(icon(code))
                    .into_any_element()
            })
            .into_any_element()
    }

    fn crisp_switch(&self, cx: &mut Context<Self>) -> AnyElement {
        if self.sidebar_tab == SidebarTab::Files {
            self.crisp_tool(
                "rail-eac7",
                "Sessions",
                "eac7",
                |app, _, cx| app.activate_sidebar_tab(SidebarTab::Sessions, cx),
                cx,
            )
        } else {
            self.crisp_tool(
                "rail-eaf0",
                "Files",
                "eaf0",
                |app, _, cx| app.activate_sidebar_tab(SidebarTab::Files, cx),
                cx,
            )
        }
    }

    pub(super) fn crisp_sidebar_controls(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::default();
        div()
            .h(px(40.))
            .flex_shrink_0()
            .w_full()
            .pl(px(88.))
            .pr(px(10.))
            .flex()
            .items_center()
            .text_color(theme.dim)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|app, _, window, cx| {
                    app.begin_window_drag(window);
                    cx.stop_propagation();
                }),
            )
            .child(
                div()
                    .id("crisp-hide-sidebar")
                    .debug_selector(|| "crisp-hide-sidebar".into())
                    .role(Role::Button)
                    .aria_label("Hide left panel")
                    .tab_index(0)
                    .size(px(30.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(8.))
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.selected))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(|app, _, _, cx| app.toggle_sidebar_from_titlebar(cx)))
                    .child(crate::icons::inherited_glyph("panel-left", 16.)),
            )
            .child(self.crisp_switch(cx))
            .child(div().flex_1())
            .children(
                [
                    (false, "arrow-left", "Previous session"),
                    (true, "arrow-right", "Next session"),
                ]
                .map(|(forward, glyph, label)| {
                    let target = self.crisp_destination(forward);
                    div()
                        .id(label)
                        .role(Role::Button)
                        .aria_label(label)
                        .size(px(32.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(8.))
                        .opacity(if target.is_some() { 0.85 } else { 0.30 })
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .when_some(target, |button, (index, id)| {
                            button
                                .tab_index(0)
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.selected))
                                .on_click(cx.listener(move |app, _, _, cx| {
                                    let history = &mut app.crisp_history;
                                    let (from, to) = if forward {
                                        (&mut history.forward, &mut history.back)
                                    } else {
                                        (&mut history.back, &mut history.forward)
                                    };
                                    from.truncate(index);
                                    if let Some(active) = &app.active_id {
                                        to.push(active.clone());
                                    }
                                    history.navigating = true;
                                    app.reopen_session(id.clone(), cx);
                                    app.crisp_history.navigating = false;
                                }))
                        })
                        .child(crate::icons::inherited_glyph(glyph, 13.))
                }),
            )
            .into_any_element()
    }

    fn crisp_destination(&self, forward: bool) -> Option<(usize, String)> {
        let stack = if forward {
            &self.crisp_history.forward
        } else {
            &self.crisp_history.back
        };
        stack.iter().enumerate().rev().find_map(|(ix, id)| {
            (self.active_id.as_ref() != Some(id)
                && !self.settings.archived_sessions.contains(id)
                && self
                    .sessions
                    .iter()
                    .any(|s| s.runtime == self.active_harness() && s.id == *id))
            .then(|| (ix, id.clone()))
        })
    }

    pub(super) fn render_crisp_shell(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = Theme::default();
        let visible = self.sidebar_open && !self.agent_mode;
        let overlay = visible && self.crisp_overlays_sidebar(window);
        let available = f32::from(window.viewport_size().width)
            - if visible && !overlay {
                self.sidebar_width
            } else {
                0.
            };
        let (files, pages) = self.crisp_tab_counts();
        let groups = !self.agent_mode && files + pages > 0;
        self.crisp_stacked_groups = groups && available < 330.;
        self.crisp_compact_header = available
            < (if visible && !overlay { 425. } else { 560. }) + if !groups { 0. } else if pages == 0 { 85. } else { 170. };
        let beside_editor = !self.agent_mode && self.agent_panel_open
            && self.active_id.is_some() && self.editor_owns_workspace();
        self.crisp_stacked_agent_height = if beside_editor && available < self.agent_width + 280. {
            let height = f32::from(window.viewport_size().height) - self.crisp_header_height();
            (height * 0.38).clamp(180., 320.).min((height - 160.).max(0.))
        } else {
            0.
        };
        self.crisp_editor_width = if beside_editor && self.crisp_stacked_agent_height == 0. {
            available - self.agent_width
        } else {
            available
        };
        let sidebar = visible.then(|| self.render_sidebar(cx));
        let chat = self.connection == ConnectionState::Ready
            && self.agent_panel_open
            && !self.agent_mode
            && !self.editor_owns_workspace()
            && !self.tangent_open
            && self.active_id.as_ref().is_none_or(|id| {
                self.agent_panel_mode(id) != AgentPanelMode::Tui
                    && self.session_parent(id).is_none()
            });
        self.crisp_header_over_chat = chat;
        let workspace = self.render_workspace(window, cx);
        let recovery = self.render_connection_recovery(cx);
        let title = self.render_titlebar(cx);
        let mut root = div()
            .debug_selector(|| "crisp-shell".into())
            .relative()
            .size_full()
            .flex()
            .bg(theme.panel);
        let drawer = if overlay {
            sidebar
        } else {
            root = root.children(sidebar);
            None
        };
        root.child(
            div()
                .relative()
                .flex_1()
                .min_w_0()
                .h_full()
                .flex()
                .bg(theme.agent)
                .overflow_hidden()
                .rounded(px(11.))
                .when(!chat, |host| host.pt(px(self.crisp_header_height())))
                .flex_col()
                .when(self.connection != ConnectionState::Ready, |host| {
                    host.child(recovery)
                })
                .child(div().flex_1().w_full().min_h_0().flex().child(workspace))
                .child(title),
        )
        .when_some(drawer, |root, sidebar| {
            root.child(
                div()
                    .absolute()
                    .inset_0()
                    .occlude()
                    .bg(gpui::black().opacity(0.3))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|app, _, _, cx| {
                            app.sidebar_open = false;
                            cx.stop_propagation();
                            cx.notify();
                        }),
                    )
                    .child(
                        div()
                            .h_full()
                            .w(px(self.sidebar_width))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .child(sidebar),
                    ),
            )
        })
        .child(self.panel_drag_observer(cx))
        .into_any_element()
    }

    pub(super) fn crisp_header(
        &mut self,
        sidebar: AnyElement,
        mode: AnyElement,
        agent: AnyElement,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = Theme::default();
        let visible = self.sidebar_open && !self.agent_mode;
        let active = self.active_id.clone();
        let options = active
            .as_deref()
            .filter(|id| {
                self.agent_panel_open
                    && !self.agent_mode
                    && self.agent_panel_mode(id) != AgentPanelMode::Tui
            })
            .map(|id| self.render_agent_panel_options(id, cx));
        let subagent_pill = active
            .as_deref()
            .filter(|id| {
                self.agent_panel_open
                    && !self.agent_mode
                    && self.agent_panel_mode(id) != AgentPanelMode::Tui
            })
            .map(|id| self.render_subagent_switcher(id, cx));
        let compact = self.crisp_compact_header;
        let (files, pages) = self.crisp_tab_counts();
        let groups = !self.agent_mode && files + pages > 0;
        let mut switcher = div()
            .flex()
            .items_center()
            .gap(px(3.))
            .flex_shrink_0()
            .when(compact, |bar| bar.absolute().top(px(39.)).left(px(7.)));
        for (page, name, count, id) in [
            (false, "Files", files, "crisp-files"),
            (true, "Pages", pages, "crisp-pages"),
        ] {
            if page && count == 0 {
                continue;
            }
            let selected = page == self.browser_open;
            switcher = switcher.child(
                div()
                    .id(id)
                    .debug_selector(move || id.to_owned())
                    .role(Role::Tab)
                    .aria_label(format!("{name}, {count} open"))
                    .aria_selected(selected)
                    .tab_index(0)
                    .cursor_pointer()
                    .h(px(27.))
                    .px(px(if compact { 5. } else { 10. }))
                    .flex()
                    .items_center()
                    .gap(px(5.))
                    .rounded(px(8.))
                    .text_size(px(13.))
                    .text_color(if selected { theme.text } else { theme.dim })
                    .when(selected, |s| s.bg(theme.selected))
                    .hover(|s| s.bg(theme.selected))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |app, _, window, cx| {
                        cx.stop_propagation();
                        app.show_crisp_group(page, window, cx);
                    }))
                    .child(name)
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(theme.dim)
                            .child(count.to_string()),
                    ),
            );
        }
        let tools = div()
            .flex()
            .items_center()
            .gap(px(3.))
            .flex_shrink_0()
            .when(compact, |r| {
                r.absolute()
                    .right(px(7.))
                    .top(px(if self.crisp_stacked_groups { 70. } else { 38. }))
            })
            .child(self.crisp_tool(
                "rail-ea85",
                "Terminal",
                "ea85",
                |a, w, c| a.toggle_terminal(w, c),
                cx,
            ))
            .child(self.crisp_tool(
                "rail-eae1",
                "Changes",
                "eae1",
                |a, _, c| a.toggle_changes(c),
                cx,
            ))
            .child(self.crisp_tool(
                "rail-eb01",
                "Open a browser tab",
                "eb01",
                |a, w, c| a.new_browser_tab(w, c),
                cx,
            ))
            .child(mode)
            .child(agent);
        let can_split = !self.agent_mode
            && !self.browser_open
            && !self.changes_open
            && self.active_document_key().is_some()
            && 1 + self.editor_group_layout(&self.document_workspace()).len()
                < crate::editor_groups::MAX_EDITOR_GROUPS;
        div()
            .id("titlebar")
            .debug_selector(|| "crisp-header".into())
            .absolute()
            .left_0()
            .top_0()
            .right_0()
            .h(px(self.crisp_header_height()))
            .pb(px(self.crisp_header_height() - 40.))
            .flex()
            .items_center()
            .pl(px(if visible { 7. } else { 83. }))
            .pr(px(7.))
            .gap(px(3.))
            .text_color(theme.text)
            .child(
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .right_0()
                    .h(px(self.crisp_header_height()
                        + if self.crisp_header_over_chat { 15. } else { 0. }))
                    .bg(gpui::linear_gradient(
                        180.,
                        gpui::linear_color_stop(theme.agent, if compact { 0.79 } else { 0.55 }),
                        gpui::linear_color_stop(theme.agent.opacity(0.), 1.),
                    )),
            )
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|app, _, window, cx| {
                            app.begin_window_drag(window);
                            cx.stop_propagation();
                        }),
                    ),
            )
            .when(!visible, |bar| {
                bar.child(sidebar).child(self.crisp_switch(cx))
            })
            .when_some(active, |bar, id| {
                let title = self.panel_title(&id);
                bar.child(
                    div()
                        .id("crisp-conversation")
                        .debug_selector(|| "crisp-conversation".into())
                        .min_w_0()
                        .h(px(28.))
                        .px(px(7.))
                        .rounded(px(10.))
                        .flex()
                        .items_center()
                        .gap(px(7.))
                        .role(Role::Button)
                        .aria_label("Conversation actions")
                        .tab_index(0)
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.selected))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(move |app, _, window, cx| {
                            app.saved_workspace_menu = None;
                            let anchor = point(
                                px(if visible {
                                    app.sidebar_width + 4.
                                } else {
                                    147.
                                }),
                                px(35.),
                            );
                            app.session_context_menu = Some((id.clone(), anchor));
                            window.focus(&app.session_context_focus[0], cx);
                            cx.stop_propagation();
                            cx.notify();
                        }))
                        .text_size(px(13.))
                        .font_weight(FontWeight::MEDIUM)
                        .child(div().min_w_0().truncate().child(title))
                        .child(crate::icons::inherited_glyph("chevron-down", 11.)),
                )
            })
            .when(can_split, |bar| {
                bar.child(self.crisp_tool(
                    "editor-group-split",
                    "Split editor right",
                    "split-editor",
                    |a, w, c| a.add_editor_group(w, c),
                    cx,
                ))
            })
            .child(div().flex_1())
            .when(groups, |bar| bar.child(switcher).child(div().flex_1()))
            .when_some(subagent_pill, |bar, pill| bar.child(pill))
            .children(options)
            .child(tools)
            .into_any_element()
    }
}
