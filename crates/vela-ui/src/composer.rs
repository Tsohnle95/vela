//! Native composer controls share the acknowledged runtime model selection.
use super::*;

/// Source's `Composer` placeholder, shared by focused and tiled composers.
pub(crate) const COMPOSER_PLACEHOLDER: &str = "Do anything";

/// The composer's 16px prompt sits on a 20px (1.25) line box. The input element
/// must adopt the same metric: it reserves one line box per measured placeholder
/// row, and a shorter reserved height clips the wrapped row.
const COMPOSER_LINE_HEIGHT: f32 = 20.;

/// Rendered-test selector for the composer's input surface and its placeholder.
const COMPOSER_INPUT_DEBUG_ID: &str = "composer-input";

/// Menu rows are transient; their owning toolbar controls survive view changes.
pub(super) struct PickerAnchors {
    pub(super) keyboard: crate::focus::KeyboardMode,
    attach: gpui::FocusHandle,
    send: gpui::FocusHandle,
    agent: gpui::FocusHandle,
    model: gpui::FocusHandle,
    strength: gpui::FocusHandle,
    root: gpui::FocusHandle,
    pub(super) scope: gpui::FocusHandle,
    pub(super) pending: Option<PickerKind>,
}
impl PickerAnchors {
    pub(super) fn new(cx: &mut App) -> Self {
        Self {
            keyboard: crate::focus::KeyboardMode::default(),
            attach: cx.focus_handle().tab_stop(true),
            send: cx.focus_handle(),
            agent: cx.focus_handle().tab_stop(true),
            model: cx.focus_handle().tab_stop(true),
            strength: cx.focus_handle().tab_stop(true),
            root: cx.focus_handle().tab_stop(true),
            scope: cx.focus_handle().tab_stop(false),
            pending: None,
        }
    }
    pub(super) fn handle(&self, kind: PickerKind) -> gpui::FocusHandle {
        match kind {
            PickerKind::Root => self.root.clone(),
            PickerKind::Agent => self.agent.clone(),
            PickerKind::Model => self.model.clone(),
            PickerKind::Strength => self.strength.clone(),
        }
    }
    pub(super) fn take_pending(&mut self) -> Option<gpui::FocusHandle> {
        self.pending.take().map(|kind| self.handle(kind))
    }
}

/// Window-space placement for one picker page. `right`/`bottom` are the
/// bottom-right corner the page grows up and left from.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct PickerPlacement {
    pub(super) right: Pixels,
    pub(super) bottom: Pixels,
}

impl PickerPlacement {
    /// Anchor every page to the composer card, not to the panel column: the
    /// card's right edge less the toolbar inset, just above its top edge.
    /// `panel` is the composer slot (the panel's content width), which lets a
    /// page wider than the card slide right instead of escaping the panel; the
    /// left edge is clamped to the panel's left plus the same 8px inset.
    pub(super) fn new(
        composer: Bounds<Pixels>,
        panel: Option<Bounds<Pixels>>,
        width: Pixels,
    ) -> Self {
        const GAP: f32 = 8.;
        let desired_right = composer.right() - px(GAP);
        let right = panel.map_or(desired_right, |panel| {
            desired_right.min(panel.right() - px(GAP))
        });
        let panel_left = panel.map_or(px(0.), |panel| panel.left()) + px(GAP);
        let left = (right - width).max(panel_left);
        Self {
            right: left + width,
            bottom: composer.top() - px(GAP),
        }
    }
}

impl VelaApp {
    /// Placement for the open page, or `None` until the composer card has been
    /// measured (the first frame after launch and before a session opens).
    pub(super) fn picker_placement(&self, width: Pixels) -> Option<PickerPlacement> {
        let composer = self.composer_bounds?;
        Some(PickerPlacement::new(
            composer,
            self.composer_slot_bounds,
            width,
        ))
    }

    /// Mount a picker page. Measured composer bounds anchor it to the card and
    /// let it grow upward; without them, keep the original column-relative
    /// absolute placement the import shipped with.
    pub(super) fn mount_picker(&self, menu: impl IntoElement, width: Pixels) -> AnyElement {
        let menu = menu.into_any_element();
        match self.picker_placement(width) {
            Some(placement) => anchored()
                .anchor(Anchor::BottomRight)
                .position(point(placement.right, placement.bottom))
                .snap_to_window_with_margin(px(8.))
                .child(menu)
                .into_any_element(),
            None => div()
                .absolute()
                .right(px(22.))
                .bottom(px(100.))
                .child(menu)
                .into_any_element(),
        }
    }
}

impl VelaApp {
    /// Display name of the acknowledged model, shared by the toolbar button and
    /// the combined popover's root page.
    fn model_display_label(&self) -> String {
        self.selected_model
            .as_ref()
            .map(|model| {
                if model.name.is_empty() {
                    model.id.clone()
                } else {
                    model.name.clone()
                }
            })
            .unwrap_or_else(|| "Model".into())
    }

    fn effort_display_label(&self) -> String {
        variant_label(
            self.selected_model
                .as_ref()
                .and_then(|model| model.variant.as_deref()),
        )
    }

    /// Rows of the combined popover's root page, with their live values.
    pub(super) fn picker_root_rows(&self) -> [(&'static str, String, PickerKind); 2] {
        [
            ("Model", self.model_display_label(), PickerKind::Model),
            ("Effort", self.effort_display_label(), PickerKind::Strength),
        ]
    }

    /// The reference's combined menu: two full-width rows that open the model
    /// and effort pages. It deliberately has no teamwork switch.
    pub(super) fn render_root_picker(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::default();
        let width = self
            .composer_bounds
            .map(|bounds| (bounds.size.width - px(24.)).clamp(px(0.), px(310.)))
            .unwrap_or(px(310.));
        let rows = self.picker_root_rows();
        let mut menu = div()
            .id("picker-root-menu")
            .debug_selector(|| "picker-root-menu".into())
            .track_focus(&self.picker_anchors.handle(PickerKind::Root))
            .role(gpui::Role::Menu)
            .aria_label("Model and effort")
            .w(width)
            .p(px(6.))
            .rounded(px(14.))
            .border_1()
            .border_color(theme.border_strong)
            .bg(theme.elevated)
            .shadow(theme.medium_shadow())
            .flex()
            .flex_col()
            .on_key_down(cx.listener(|app, event: &KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" {
                    app.picker_escape(cx);
                    cx.stop_propagation();
                }
            }))
            .on_mouse_down_out(
                cx.listener(|app, event: &gpui::MouseDownEvent, window, cx| {
                    if !app
                        .composer_bounds
                        .is_some_and(|bounds| bounds.contains(&event.position))
                    {
                        if app.picker_anchors.scope.contains_focused(window, cx) {
                            window.focus(&app.picker_anchors.handle(PickerKind::Root), cx);
                        }
                        app.dismiss_picker(cx);
                    }
                }),
            );
        for (index, (label, value, page)) in rows.into_iter().enumerate() {
            let selector = match index {
                0 => "picker-root-model",
                _ => "picker-root-effort",
            };
            let id = selector.to_owned();
            let aria = format!("{label}: {value}");
            let cursor = self.picker_cursor == Some(index);
            menu = menu.child(
                div()
                    .id(SharedString::from(id.clone()))
                    .debug_selector(move || selector.to_owned())
                    .role(gpui::Role::Button)
                    .aria_label(SharedString::from(aria))
                    .h(px(32.))
                    .flex_shrink_0()
                    .mb(px(1.))
                    .px(px(8.))
                    .rounded(px(8.))
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .text_size(px(13.5))
                    .text_color(theme.text)
                    .cursor_pointer()
                    .bg(if cursor {
                        theme.selected
                    } else {
                        theme::rgba(0, 0, 0, 0.)
                    })
                    .hover(|style| style.bg(theme.selected))
                    .on_click(cx.listener(move |app, _, _, cx| match page {
                        PickerKind::Model => app.open_model_page(cx),
                        _ => app.open_effort_page(cx),
                    }))
                    .child(div().flex_1().min_w_0().truncate().child(SharedString::from(label)))
                    .child(
                        div()
                            .text_size(px(12.5))
                            .text_color(theme.dim)
                            .child(SharedString::from(value)),
                    )
                    .child(
                        div()
                            .font_family("codicon")
                            .text_size(px(14.))
                            .text_color(theme.faint)
                            .child(icon("eab6")),
                    ),
            );
        }
        self.mount_picker(menu, width)
    }

    pub(super) fn render_agent_picker(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::default();
        let width = self
            .composer_bounds
            .map(|b| (b.size.width - px(24.)).clamp(px(0.), px(310.)))
            .unwrap_or(px(310.));
        let mut menu = div()
            .id("agent-picker-menu")
            .debug_selector(|| "agent-picker-menu".into())
            .track_focus(&self.picker_anchors.handle(PickerKind::Agent))
            .role(gpui::Role::Menu)
            .aria_label("Agent selection")
            .w(width)
            .max_h(px(340.))
            .p(px(6.))
            .rounded(px(14.))
            .border_1()
            .border_color(theme.border_strong)
            .bg(theme.elevated)
            .shadow(theme.medium_shadow())
            .flex()
            .flex_col()
            .overflow_y_scroll()
            .on_key_down(cx.listener(|app, event: &KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" {
                    app.picker = None;
                    app.picker_anchors.pending = Some(PickerKind::Agent);
                    cx.stop_propagation();
                    cx.notify();
                }
            }))
            .on_mouse_down_out(
                cx.listener(|app, event: &gpui::MouseDownEvent, window, cx| {
                    if !app
                        .composer_bounds
                        .is_some_and(|b| b.contains(&event.position))
                    {
                        if app.picker_anchors.scope.contains_focused(window, cx) {
                            window.focus(&app.picker_anchors.handle(PickerKind::Agent), cx);
                        }
                        app.picker = None;
                        cx.notify();
                    }
                }),
            );
        for agent in &self.agents {
            let selected = self.selected_agent.as_deref() == Some(agent.id.as_str());
            let choice = agent.clone();
            menu = menu.child(crate::scroll::focus_control(
                SharedString::from(format!("agent-focus-{}", agent.id)),
                self.agent_picker_scroll.clone(),
                true,
                div()
                    .id(SharedString::from(format!("agent-{}", agent.id)))
                    .role(gpui::Role::MenuItem)
                    .aria_label(SharedString::from(agent.name.clone()))
                    .aria_selected(selected)
                    .h(px(25.))
                    .flex_shrink_0()
                    .px(px(8.))
                    .rounded(px(6.))
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .text_size(px(12.5))
                    .line_height(px(15.))
                    .text_color(if selected { theme.text } else { theme.dim })
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.selected).text_color(theme.text))
                    .on_click(
                        cx.listener(move |app, _, _, cx| app.choose_agent(choice.clone(), cx)),
                    )
                    .child(
                        div()
                            .w(px(16.))
                            .flex_shrink_0()
                            .font_family("codicon")
                            .text_size(px(16.))
                            .text_color(theme.accent)
                            .child(if selected {
                                icon("eab2")
                            } else {
                                SharedString::default()
                            }),
                    )
                    .child(SharedString::from(agent.name.clone())),
            ));
        }
        if self.agents.is_empty() {
            menu = menu.child(
                div()
                    .py(px(10.))
                    .px(px(8.))
                    .text_center()
                    .text_size(px(12.))
                    .text_color(theme.faint)
                    .child("No agents available."),
            );
        }
        let scroll = crate::scroll::AutoScroll::new(
            self.agent_picker_scroll.clone(),
            move |scroll, gutter| {
                menu.track_scroll(&scroll)
                    .scrollbar_width(gutter)
                    .into_any_element()
            },
        )
        .into_any_element();
        self.mount_picker(scroll, width)
    }
    pub(super) fn render_strength_picker(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let Some(model) = self
            .selected_model
            .clone()
            .filter(|model| !model.variants.is_empty())
        else {
            // Nothing to list: close without leaving focus on an unmounted page.
            self.picker = None;
            self.picker_cursor = None;
            self.picker_anchors.pending = Some(self.picker_origin.toolbar_anchor());
            return div().into_any_element();
        };
        let theme = Theme::default();
        let width = self
            .composer_bounds
            .map(|bounds| (bounds.size.width - px(24.)).max(px(0.)))
            .unwrap_or(px(AGENT_WIDTH - 45.));
        let mut choices = div().flex().flex_col();
        for (index, variant) in std::iter::once(None)
            .chain(model.variants.iter().cloned().map(Some))
            .enumerate()
        {
            let label = variant_label(variant.as_deref());
            let chosen = model.variant == variant;
            let cursor = self.picker_cursor == Some(index);
            let reveal = cursor && self.picker_reveal_cursor;
            let mut selection = model.clone();
            selection.variant = variant;
            let reveal_scroll = self.strength_scroll.clone();
            let measured = cx.weak_entity();
            choices = choices.child(crate::scroll::focus_control(
                SharedString::from(format!("strength-focus-{index}")),
                self.strength_scroll.clone(),
                true,
                div()
                    .id(SharedString::from(format!("strength-option-{index}")))
                    .debug_selector({
                        let selector = format!("strength-option-{index}");
                        move || selector.clone()
                    })
                    .role(gpui::Role::MenuItem)
                    .aria_label(SharedString::from(label.clone()))
                    .aria_selected(chosen)
                    .h(px(30.))
                    .flex_shrink_0()
                    .mb(px(1.))
                    .px(px(8.))
                    .rounded(px(8.))
                    .border_1()
                    .border_color(if cursor {
                        theme.border_strong
                    } else {
                        theme::rgba(0, 0, 0, 0.)
                    })
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .text_size(px(13.))
                    .line_height(px(16.))
                    .text_color(if chosen || cursor {
                        theme.text
                    } else {
                        theme.dim
                    })
                    .cursor_pointer()
                    .bg(if chosen || cursor {
                        theme.selected
                    } else {
                        theme::rgba(0, 0, 0, 0.)
                    })
                    .hover(|style| style.bg(theme.selected).text_color(theme.text))
                    .on_click(cx.listener(move |app, _, _, cx| {
                        app.choose_strength(selection.clone(), cx)
                    }))
                    .when(reveal, |row| {
                        row.child(
                            gpui::canvas(
                                move |bounds, _, cx| {
                                    let _ = measured.update(cx, |app, _| {
                                        if app.picker_reveal_cursor {
                                            app.picker_reveal_cursor = false;
                                            reveal_scroll.reveal(bounds);
                                        }
                                    });
                                },
                                |_, _, _, _| {},
                            )
                            .absolute()
                            .size_full(),
                        )
                    })
                    .child(div().flex_1().min_w_0().truncate().child(label))
                    .child(
                        div()
                            .font_family("codicon")
                            .text_size(px(15.))
                            .text_color(theme.text)
                            .child(if chosen {
                                icon("eab2")
                            } else {
                                SharedString::default()
                            }),
                    ),
            ));
        }
        let menu = div()
            .id("response-strength-menu")
            .debug_selector(|| "response-strength-menu".into())
            .track_focus(&self.picker_anchors.handle(PickerKind::Strength))
            .role(gpui::Role::Menu)
            .aria_label("Effort")
            .w(width)
            .max_h(px(340.))
            .p(px(6.))
            .border_1()
            .border_color(theme.border_strong)
            .rounded(px(14.))
            .bg(theme.elevated)
            .shadow(theme.medium_shadow())
            .flex()
            .flex_col()
            .overflow_y_scroll()
            .on_key_down(cx.listener(|app, event: &KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" {
                    app.picker_escape(cx);
                    cx.stop_propagation();
                }
            }))
            .on_mouse_down_out(
                cx.listener(|app, event: &gpui::MouseDownEvent, window, cx| {
                    if !app
                        .composer_bounds
                        .is_some_and(|bounds| bounds.contains(&event.position))
                    {
                        if app.picker_anchors.scope.contains_focused(window, cx) {
                            window.focus(&app.picker_anchors.handle(PickerKind::Strength), cx);
                        }
                        app.dismiss_picker(cx);
                    }
                }),
            )
            .child(choices);
        let scroll = crate::scroll::AutoScroll::new(
            self.strength_scroll.clone(),
            move |scroll, gutter| {
                menu.track_scroll(&scroll)
                    .scrollbar_width(gutter)
                    .into_any_element()
            },
        )
        .into_any_element();
        self.mount_picker(scroll, width)
    }
    pub(super) fn choose_strength(&mut self, selection: ModelInfo, cx: &mut Context<Self>) {
        self.picker = None;
        self.picker_cursor = None;
        // Focus returns to whichever toolbar control opened the popover.
        self.picker_anchors.pending = Some(self.picker_origin.toolbar_anchor());
        let active = self.active_id.clone();
        if let Some(id) = active
            && self.draft_workspace.as_deref() != Some(id.as_str())
        {
            self.pending_model_choice = None;
            self.engine.switch_model(id, selection);
        } else {
            self.selected_model = Some(selection.clone());
            self.pending_model_choice = Some(selection);
        }
        cx.notify();
    }

    fn render_reference_menu(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.reference_files.is_empty() {
            return None;
        }
        let theme = Theme::default();
        let selected = self
            .reference_selected
            .min(self.reference_files.len().saturating_sub(1));
        let mut menu = div()
            .id("composer-reference-menu")
            .role(Role::Menu)
            .aria_label("File references")
            .w_full()
            .max_h(px(240.))
            .overflow_y_scroll()
            .rounded(px(10.))
            .border_1()
            .border_color(theme.border_strong)
            .bg(theme.panel)
            .p(px(4.))
            .flex()
            .flex_col()
            .gap(px(1.));
        for (index, path) in self.reference_files.iter().enumerate() {
            let path = path.clone();
            menu = menu.child(
                div()
                    .id(SharedString::from(format!("reference-{index}")))
                    .role(Role::MenuItem)
                    .aria_label(SharedString::from(format!("@{path}")))
                    .h(px(30.))
                    .px(px(8.))
                    .rounded(px(7.))
                    .flex()
                    .items_center()
                    .gap(px(7.))
                    .bg(if index == selected {
                        theme.selected
                    } else {
                        theme::rgba(0, 0, 0, 0.)
                    })
                    .cursor_pointer()
                    .hover(|style| style.bg(theme.inset))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.apply_reference_selection(index, window, cx);
                    }))
                    .child(
                        div()
                            .flex_shrink_0()
                            .font_family("codicon")
                            .text_size(px(13.))
                            .text_color(theme.faint)
                            .child(icon("ea7b")),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(11.))
                            .text_color(theme.text)
                            .child(path),
                    ),
            );
        }
        Some(menu.into_any_element())
    }

    fn render_slash_menu(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let items = self.slash_items();
        if items.is_empty() {
            return None;
        }
        let theme = Theme::default();
        let selected = self.slash_selected.min(items.len().saturating_sub(1));
        let mut menu = div()
            .id("composer-slash-menu")
            .debug_selector(|| "composer-slash-menu".into())
            .role(Role::Menu)
            .aria_label("Slash commands")
            .w_full()
            .max_h(px(220.))
            .overflow_y_scroll()
            .rounded(px(10.))
            .border_1()
            .border_color(theme.border_strong)
            .bg(theme.panel)
            .p(px(4.))
            .flex()
            .flex_col()
            .gap(px(1.));
        for (index, item) in items.iter().enumerate() {
            let name = item.name.clone();
            let kind = match item.kind {
                vela_opencode::CommandKind::Builtin => "built-in",
                vela_opencode::CommandKind::Command => "command",
                vela_opencode::CommandKind::Skill => "skill",
            };
            menu = menu.child(
                div()
                    .id(SharedString::from(format!("slash-command-{name}")))
                    .role(Role::MenuItem)
                    .aria_label(SharedString::from(format!("/{name}")))
                    .h(px(34.))
                    .px(px(8.))
                    .rounded(px(7.))
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .bg(if index == selected {
                        theme.selected
                    } else {
                        theme::rgba(0, 0, 0, 0.)
                    })
                    .cursor_pointer()
                    .hover(|style| style.bg(theme.inset))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.apply_slash_selection(index, window, cx);
                    }))
                    .child(
                        div()
                            .text_size(px(11.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.text)
                            .child(format!("/{name}")),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(10.5))
                            .text_color(theme.faint)
                            .child(item.description.clone().unwrap_or_default()),
                    )
                    .child(div().text_size(px(9.5)).text_color(theme.faint).child(kind)),
            );
        }
        Some(menu.into_any_element())
    }

    fn render_slash_argument_menu(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.slash_arg_files.is_empty() {
            return None;
        }
        let weak = cx.weak_entity();
        let on_select: crate::slash_args::SelectFn = std::rc::Rc::new(move |index, window, cx| {
            let _ = weak.update(cx, |app, cx| {
                app.apply_slash_argument(index, window, cx);
            });
        });
        Some(crate::slash_args::render_menu(
            &self.slash_arg_files,
            self.slash_arg_selected,
            on_select,
        ))
    }

    pub(super) fn render_composer(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = Theme::default();
        let has_local_queue = self.active_id.as_ref().is_some_and(|session| {
            !self
                .engine
                .local_queue(&self.workspace_directory(), session)
                .is_empty()
        });
        let model_label = self.model_display_label();
        let agent_label = self.selected_agent.as_ref().map(|id| {
            self.agents
                .iter()
                .find(|agent| &agent.id == id)
                .map(|agent| agent.name.clone())
                .unwrap_or_else(|| id.clone())
        });
        let can_send = self.can_send();
        let busy = self.phase.is_active();
        let can_stop = busy;
        // Source's `Composer` has one placeholder for every panel state: the
        // draft, a live session, Agent Mode tiles and TUI mode all share it.
        // The wrapper below declares the 20px line box, so the input measures,
        // paints and wraps its placeholder with that same metric. Without this
        // the placeholder's div layout used 20px rows while the input surface
        // reserved 17px rows, and `overflow_hidden` cut the second row in half
        // in a 325px panel.
        self.composer_input.update(cx, |input, _| {
            input.set_placeholder(COMPOSER_PLACEHOLDER);
            input.use_line_height(px(COMPOSER_LINE_HEIGHT));
            input.use_debug_id(COMPOSER_INPUT_DEBUG_ID);
        });
        let input = div()
            .id("composer")
            .debug_selector(|| "composer-field".into())
            .key_context("VelaComposer")
            .on_key_down(cx.listener(Self::on_composer_key))
            .w_full()
            .min_w_0()
            .min_h(px(36.))
            .max_h(px(120.))
            .px(px(3.))
            .pt(px(2.))
            .text_size(px(16.))
            .line_height(px(COMPOSER_LINE_HEIGHT))
            .text_color(theme.text)
            .child(self.composer_input.clone());
        let strength = self
            .selected_model
            .as_ref()
            .filter(|model| !model.variants.is_empty());
        let strength_label = strength.map(|model| variant_label(model.variant.as_deref()));
        let measured = cx.weak_entity();
        let card_measurement = gpui::canvas(
            move |bounds, _, cx| {
                // This borderless group includes staged chips and the card,
                // matching the source composer's complete popup anchor.
                let _ = measured.update(cx, |app, cx| {
                    if app.composer_bounds != Some(bounds) {
                        app.composer_bounds = Some(bounds);
                        cx.notify();
                    }
                });
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full();
        let reference_menu = self.render_reference_menu(cx);
        let slash_menu = self.render_slash_menu(cx);
        let slash_argument_menu = self.render_slash_argument_menu(cx);
        div()
            .relative()
            .pl(px(6.))
            .pr(px(12.))
            .pt(px(4.))
            .pb(px(6.))
            .flex()
            .flex_col()
            .gap(px(4.0))
            .when(!self.todos.is_empty(), |root| {
                let todos = self.todos.clone();
                root.child(self.render_todo_dock(None, todos, cx))
            })
            .when(self.staged_revert_active(), |root| {
                root.child(self.render_staged_revert(cx))
            })
            .when(!self.permissions.is_empty(), |root| {
                root.child(self.render_permissions(cx))
            })
            .when_some(reference_menu, |root, menu| root.child(menu))
            .when_some(slash_menu, |root, menu| root.child(menu))
            .when_some(slash_argument_menu, |root, menu| root.child(menu))
            .child(
                div()
                    .relative()
                    .flex()
                    .flex_col()
                    .gap(px(3.))
                    .child(card_measurement)
                    .when(!self.attachments.is_empty(), |root| {
                        root.child(self.render_attachments(cx))
                    })
                    .child(
                        div()
                            .relative()
                            .w_full()
                            .min_h(px(106.))
                            .rounded(px(16.0))
                            .border_1()
                            .border_color(theme.border_strong)
                            .bg(theme.compose)
                            .px(px(14.0))
                            .py(px(12.0))
                            .flex()
                            .flex_col()
                            .justify_between()
                            .gap(px(6.0))
                            .child(input)
                            .child(
                                div()
                                    .h(px(28.0))
                                    .w_full()
                                    .min_w_0()
                                    .flex()
                                    .items_center()
                                    .gap(px(3.0))
                                    .when(self.runtime_capabilities.attachments, |toolbar| {
                                        toolbar.child(
                                            div()
                                                .id("composer-add")
                                                .debug_selector(|| "composer-add".into())
                                                .role(gpui::Role::Button)
                                                .aria_label("Attach files")
                                                .track_focus(&self.picker_anchors.attach)
                                                .map(|button| {
                                                    crate::focus::outline(
                                                        button,
                                                        &self.picker_anchors.attach,
                                                        8.,
                                                        2.,
                                                        1.,
                                                        theme.accent.into(),
                                                        &self.picker_anchors.keyboard,
                                                    )
                                                })
                                                .on_click(cx.listener(|app, _, window, cx| {
                                                    app.attach_files(window, cx)
                                                }))
                                                .size(px(24.0))
                                                .flex_shrink_0()
                                                .rounded(px(6.0))
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .cursor_pointer()
                                                .text_size(px(17.0))
                                                .text_color(theme.dim)
                                                .hover(|style| style.bg(theme.inset))
                                                .font_family("codicon")
                                                .child(icon("ea60")),
                                        )
                                    })
                                    .when(self.runtime_capabilities.agents, |toolbar| {
                                        toolbar.child(
                                            div()
                                                .id("agent-picker")
                                                .debug_selector(|| "agent-picker".into())
                                                .role(gpui::Role::Button)
                                                .aria_label(SharedString::from(
                                                    agent_label
                                                        .map(|name| format!("Change agent: {name}"))
                                                        .unwrap_or_else(|| "Change agent".into()),
                                                ))
                                                .track_focus(
                                                    &self.picker_anchors.handle(PickerKind::Agent),
                                                )
                                                .map(|button| {
                                                    crate::focus::outline(
                                                        button,
                                                        &self
                                                            .picker_anchors
                                                            .handle(PickerKind::Agent),
                                                        8.,
                                                        1.,
                                                        0.,
                                                        theme.accent.into(),
                                                        &self.picker_anchors.keyboard,
                                                    )
                                                })
                                                .h(px(28.0))
                                                .w(px(24.))
                                                .flex_shrink_0()
                                                .justify_center()
                                                .rounded(px(8.0))
                                                .flex()
                                                .items_center()
                                                .gap(px(4.0))
                                                .cursor_pointer()
                                                .text_size(px(11.))
                                                .text_color(
                                                    if self.picker == Some(PickerKind::Agent) {
                                                        theme.accent
                                                    } else {
                                                        theme.dim
                                                    },
                                                )
                                                .hover(|style| style.bg(theme.inset))
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.toggle_agent_picker(cx);
                                                    this.picker_anchors.pending =
                                                        Some(PickerKind::Agent);
                                                }))
                                                .font_family("codicon")
                                                .text_size(px(16.))
                                                .line_height(px(16.))
                                                .child(icon("ec6f")),
                                        )
                                    })
                                    .child(div().flex_1())
                                    .child(
                                        div()
                                            .id("model-picker")
                                            .debug_selector(|| "model-picker".into())
                                            .role(gpui::Role::Button)
                                            .min_w_0()
                                            .overflow_hidden()
                                            .whitespace_nowrap()
                                            .text_ellipsis()
                                            .aria_label(SharedString::from(format!(
                                                "Change model: {model_label}"
                                            )))
                                            .track_focus(
                                                &self.picker_anchors.handle(PickerKind::Model),
                                            )
                                            .map(|button| {
                                                crate::focus::outline(
                                                    button,
                                                    &self.picker_anchors.handle(PickerKind::Model),
                                                    8.,
                                                    1.,
                                                    0.,
                                                    theme.accent.into(),
                                                    &self.picker_anchors.keyboard,
                                                )
                                            })
                                            .h(px(28.0))
                                            .px(px(5.0))
                                            .rounded(px(8.0))
                                            .flex()
                                            .items_center()
                                            .cursor_pointer()
                                            .text_size(px(13.5))
                                            .text_color(theme.text)
                                            .hover(|style| style.bg(theme.selected))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.toggle_root_picker(PickerKind::Model, cx);
                                            }))
                                            .child(SharedString::from(model_label)),
                                    )
                                    .when_some(strength_label.as_ref(), |row, label| {
                                        let label = label.clone();
                                        row.child(
                                            div()
                                                .id("effort-picker")
                                                .debug_selector(|| "effort-picker".into())
                                                .role(gpui::Role::Button)
                                                .aria_label(SharedString::from(format!(
                                                    "Change effort: {label}"
                                                )))
                                                .track_focus(
                                                    &self
                                                        .picker_anchors
                                                        .handle(PickerKind::Strength),
                                                )
                                                .map(|button| {
                                                    crate::focus::outline(
                                                        button,
                                                        &self
                                                            .picker_anchors
                                                            .handle(PickerKind::Strength),
                                                        8.,
                                                        1.,
                                                        0.,
                                                        theme.accent.into(),
                                                        &self.picker_anchors.keyboard,
                                                    )
                                                })
                                                .h(px(28.0))
                                                .min_w_0()
                                                .flex_shrink_1()
                                                .overflow_hidden()
                                                .whitespace_nowrap()
                                                .text_ellipsis()
                                                .px(px(5.0))
                                                .rounded(px(8.0))
                                                .flex()
                                                .items_center()
                                                .cursor_pointer()
                                                .text_size(px(13.5))
                                                .text_color(theme.dim)
                                                .hover(|style| {
                                                    style.bg(theme.selected).text_color(theme.text)
                                                })
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.toggle_root_picker(
                                                        PickerKind::Strength,
                                                        cx,
                                                    );
                                                }))
                                                .child(SharedString::from(label)),
                                        )
                                    })
                                    .child(
                                        div()
                                            .id("send")
                                            .debug_selector(|| "composer-send".into())
                                            .role(gpui::Role::Button)
                                            .aria_label(if can_stop {
                                                "Stop the agent"
                                            } else {
                                                "Send prompt"
                                            })
                                            .size(px(28.0))
                                            .flex_shrink_0()
                                            .rounded(px(999.0))
                                            .bg(if can_stop { theme.red } else { theme.accent })
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .cursor_pointer()
                                            .text_size(px(if can_stop { 10.0 } else { 14.0 }))
                                            .text_color(if can_stop {
                                                gpui::rgb(0xffffff)
                                            } else {
                                                theme.send_ink
                                            })
                                            .opacity(if can_stop || busy || can_send {
                                                1.0
                                            } else {
                                                0.55
                                            })
                                            .track_focus(&self.picker_anchors.send)
                                            .tab_stop(can_stop || can_send)
                                            .map(|button| {
                                                crate::focus::outline(
                                                    button,
                                                    &self.picker_anchors.send,
                                                    14.,
                                                    1.,
                                                    0.,
                                                    theme.accent.into(),
                                                    &self.picker_anchors.keyboard,
                                                )
                                            })
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                if this.phase.is_active() {
                                                    this.interrupt(cx);
                                                } else {
                                                    this.send(window, cx);
                                                }
                                            }))
                                            .child(crate::icons::inherited_glyph(
                                                if can_stop { "stop" } else { "arrow-up" },
                                                16.,
                                            )),
                                    ),
                            )
                            .when(self.attachment_drag_over && cx.has_active_drag(), |card| {
                                card.child(self.attachment_drop_hint())
                            }),
                    )
                    .when(
                        self.active_id.is_some() && (!self.inbox.is_empty() || has_local_queue),
                        |root| root.child(self.render_inbox(cx)),
                    ),
            )
            .into_any_element()
    }

    /// The reference composer: a single 641px row with the inline attach
    /// control, "Type / for commands" placeholder and round submit, followed by
    /// a footer on the panel colour (accept pill, model, effort). It reuses the
    /// retained composer input, picker anchors and send/stop actions.
    pub(super) fn render_aurora_composer(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = Theme::default();
        let can_send = self.can_send();
        let busy = self.phase.is_active();
        let can_stop = busy;
        let model_label = self.model_display_label();
        let effort_label = self.effort_display_label();
        self.composer_input.update(cx, |input, _| {
            input.set_placeholder("Type / for commands");
            input.use_line_height(px(18.));
            input.use_debug_id(COMPOSER_INPUT_DEBUG_ID);
        });
        let measured = cx.weak_entity();
        let card_measurement = gpui::canvas(
            move |bounds, _, cx| {
                let _ = measured.update(cx, |app, cx| {
                    if app.composer_bounds != Some(bounds) {
                        app.composer_bounds = Some(bounds);
                        cx.notify();
                    }
                });
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full();
        let input = div()
            .id("composer")
            .debug_selector(|| "composer-field".into())
            .key_context("VelaComposer")
            .on_key_down(cx.listener(Self::on_composer_key))
            .w_full()
            .min_w_0()
            .h(px(18.))
            .overflow_hidden()
            .text_size(px(12.5))
            .line_height(px(18.))
            .text_color(theme.text)
            .child(self.composer_input.clone());
        let card = div()
            .id("aurora-composer")
            .debug_selector(|| "aurora-composer-card".into())
            .relative()
            .h(px(crate::theme::AURORA_COMPOSER_HEIGHT))
            .w_full()
            .min_w_0()
            .rounded(px(8.))
            .bg(theme.aurora.composer)
            .flex()
            .items_center()
            .gap(px(6.))
            .pl(px(8.))
            .pr(px(4.))
            .child(card_measurement)
            .when(self.runtime_capabilities.attachments, |card| {
                card.child(
                    div()
                        .id("composer-add")
                        .debug_selector(|| "composer-add".into())
                        .role(gpui::Role::Button)
                        .aria_label("Attach files")
                        .track_focus(&self.picker_anchors.attach)
                        .size(px(18.))
                        .flex_shrink_0()
                        .rounded(px(4.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .text_size(px(15.))
                        .line_height(px(16.))
                        .text_color(theme.faint)
                        .hover(|style| style.text_color(theme.text))
                        .on_click(cx.listener(|app, _, window, cx| {
                            app.attach_files(window, cx)
                        }))
                        .child("+"),
                )
            })
            .child(div().flex_1().min_w_0().child(input))
            .child(
                div()
                    .id("aurora-send")
                    .debug_selector(|| "composer-send".into())
                    .role(gpui::Role::Button)
                    .aria_label(if can_stop {
                        "Stop the agent"
                    } else {
                        "Send prompt"
                    })
                    .size(px(24.))
                    .flex_shrink_0()
                    .rounded(px(999.))
                    .bg(if can_stop {
                        theme.red
                    } else if can_send || busy {
                        theme.accent
                    } else {
                        theme.aurora.submit
                    })
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .text_size(px(if can_stop { 10.0 } else { 13.0 }))
                    .text_color(if can_stop {
                        gpui::rgb(0xffffff)
                    } else if can_send || busy {
                        theme.send_ink
                    } else {
                        theme.faint
                    })
                    .track_focus(&self.picker_anchors.send)
                    .tab_stop(can_stop || can_send)
                    .on_click(cx.listener(|this, _, window, cx| {
                        if this.phase.is_active() {
                            this.interrupt(cx);
                        } else {
                            this.send(window, cx);
                        }
                    }))
                    .child(crate::icons::inherited_glyph(
                        if can_stop { "stop" } else { "arrow-up" },
                        13.,
                    )),
            );
        let pill = div()
            .debug_selector(|| "aurora-auto-accept".into())
            .h(px(crate::theme::AURORA_COMPOSER_FOOTER_HEIGHT))
            .flex_shrink_0()
            .rounded(px(6.))
            .bg(theme.aurora.auto_accept)
            .px(px(7.))
            .flex()
            .items_center()
            .text_size(px(10.5))
            .text_color(theme.text)
            .child("Auto-accept edits");
        let model = div()
            .id("aurora-model")
            .debug_selector(|| "aurora-model".into())
            .role(gpui::Role::Button)
            .aria_label(SharedString::from(format!(
                "Change model: {model_label}"
            )))
            .track_focus(&self.picker_anchors.handle(PickerKind::Model))
            .h(px(crate::theme::AURORA_COMPOSER_FOOTER_HEIGHT))
            .flex_shrink_0()
            .px(px(4.))
            .rounded(px(4.))
            .flex()
            .items_center()
            .gap(px(4.))
            .cursor_pointer()
            .text_size(px(10.5))
            .text_color(theme.text)
            .hover(|style| style.bg(theme.aurora.hover))
            .on_click(cx.listener(|this, _, _, cx| {
                this.toggle_root_picker(PickerKind::Model, cx);
            }))
            .child(
                div()
                    .font_family("codicon")
                    .text_size(px(10.))
                    .text_color(theme.faint)
                    .child(icon("eab7")),
            )
            .child(SharedString::from(model_label));
        let effort = div()
            .id("aurora-effort")
            .debug_selector(|| "aurora-effort".into())
            .role(gpui::Role::Button)
            .aria_label(SharedString::from(format!(
                "Change effort: {effort_label}"
            )))
            .track_focus(&self.picker_anchors.handle(PickerKind::Strength))
            .h(px(crate::theme::AURORA_COMPOSER_FOOTER_HEIGHT))
            .flex_shrink_0()
            .px(px(4.))
            .rounded(px(4.))
            .flex()
            .items_center()
            .gap(px(5.))
            .cursor_pointer()
            .text_size(px(10.5))
            .hover(|style| style.bg(theme.aurora.hover))
            .on_click(cx.listener(|this, _, _, cx| {
                this.toggle_root_picker(PickerKind::Strength, cx);
            }))
            .child(div().text_color(theme.faint).child("Effort"))
            .child(div().text_color(theme.text).child(SharedString::from(effort_label)));
        let footer = div()
            .debug_selector(|| "aurora-composer-footer".into())
            .mt(px(11.))
            .h(px(crate::theme::AURORA_COMPOSER_FOOTER_HEIGHT))
            .w_full()
            .flex()
            .items_center()
            .gap(px(10.))
            .child(div().flex_1())
            .child(pill)
            .child(model)
            .child(effort);
        let mut column = div().w_full().min_w_0().flex().flex_col();
        if !self.attachments.is_empty() {
            column = column.child(
                div()
                    .mb(px(4.))
                    .child(self.render_attachments(cx)),
            );
        }
        column
            .child(card)
            .child(footer)
            .when(self.attachment_drag_over && cx.has_active_drag(), |column| {
                column.child(self.attachment_drop_hint())
            })
            .into_any_element()
    }
}

pub(super) fn model_matches(model: &ModelInfo, query: &str) -> bool {
    query.is_empty()
        || format!("{} {} {}", model.name, model.id, model.provider_id)
            .to_lowercase()
            .contains(query)
}

pub(super) fn variant_label(variant: Option<&str>) -> String {
    let Some(variant) = variant.filter(|variant| !variant.is_empty()) else {
        return "Default".into();
    };
    let mut result = String::new();
    let mut separator = false;
    let mut previous_word = false;
    for character in variant.chars() {
        if character == '-' || character == '_' {
            if !separator {
                result.push(' ');
            }
            separator = true;
            previous_word = false;
        } else {
            separator = false;
            result.push(if !previous_word {
                character.to_ascii_uppercase()
            } else {
                character
            });
            previous_word = character.is_ascii_alphanumeric() || character == '_';
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    struct PickerSwap {
        anchors: PickerAnchors,
        back: gpui::FocusHandle,
        open: Option<PickerKind>,
        escaped: usize,
        quit: usize,
    }
    impl Render for PickerSwap {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            // The pre-fix render path left focus on the removed Back control.
            // Restoring the shared owner also keeps global actions reachable.
            if let Some(anchor) = self.anchors.take_pending() {
                window.focus(&anchor, cx);
            }
            div()
                .size_full()
                .flex()
                .flex_col()
                .on_action(cx.listener(|this, _: &crate::input::RequestQuit, _, cx| {
                    this.quit += 1;
                    cx.notify();
                }))
                .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                    if event.keystroke.key == "escape"
                        && let Some(kind) = this.open.take()
                    {
                        this.anchors.pending = Some(kind);
                        this.escaped += 1;
                        cx.notify();
                    }
                }))
                .child(
                    div()
                        .id("permanent-model-anchor")
                        .track_focus(&self.anchors.handle(PickerKind::Model))
                        .h(px(24.))
                        .child("Model"),
                )
                .when(self.open.is_some(), |root| {
                    root.child(
                        div()
                            .id("picker-swap-popup")
                            .track_focus(&self.anchors.scope)
                            .when(self.open == Some(PickerKind::Strength), |popup| {
                                popup.child(
                                    div()
                                        .id("transient-back")
                                        .track_focus(&self.back)
                                        .h(px(24.))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.open = Some(PickerKind::Model);
                                            this.anchors.pending = Some(PickerKind::Model);
                                            cx.notify();
                                        }))
                                        .child("Back to model list"),
                                )
                            })
                            .when(self.open == Some(PickerKind::Model), |popup| {
                                popup.child("Model choices")
                            }),
                    )
                })
        }
    }
    #[gpui::test]
    fn replacing_picker_restores_owner_and_keeps_escape_and_quit_reachable(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            cx.bind_keys([gpui::KeyBinding::new(
                "cmd-q",
                crate::input::RequestQuit,
                None,
            )])
        });
        let (view, cx) = cx.add_window_view(|window, cx| {
            let back = cx.focus_handle().tab_stop(true);
            window.focus(&back, cx);
            PickerSwap {
                anchors: PickerAnchors::new(cx),
                back,
                open: Some(PickerKind::Strength),
                escaped: 0,
                quit: 0,
            }
        });
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(300.), px(160.)), |_, _| {
                view.clone().into_any_element()
            });
        };
        cx.simulate_resize(size(px(300.), px(160.)));
        draw(cx);
        let enter = gpui::Keystroke::parse("enter").unwrap();
        cx.simulate_event(KeyDownEvent {
            keystroke: enter.clone(),
            is_held: false,
            prefer_character_input: false,
        });
        cx.simulate_event(gpui::KeyUpEvent { keystroke: enter });
        draw(cx);
        cx.update(|window, cx| {
            let state = view.read(cx);
            assert!(state.open == Some(PickerKind::Model));
            assert!(
                state.anchors.handle(PickerKind::Model).is_focused(window),
                "focus must leave the unmounted Back control"
            );
        });
        cx.simulate_keystrokes("escape");
        draw(cx);
        cx.simulate_keystrokes("cmd-q");
        cx.update(|_, cx| {
            let state = view.read(cx);
            assert!(state.open.is_none());
            assert_eq!(state.escaped, 1);
            assert_eq!(state.quit, 1);
        });
    }
    #[test]
    fn model_search_matches_name_id_provider_and_unicode() {
        let model = vela_opencode::client::model_from_value(&serde_json::json!({"id":"reasoning-29", "providerID":"Provider-X", "name":"Long Unicode 🌍 Model"})).unwrap();
        for query in ["", "unicode", "🌍", "reasoning-29", "provider-x"] {
            assert!(model_matches(&model, query));
        }
        assert!(!model_matches(&model, "missing-model"));
    }
    #[test]
    fn strength_labels_match_reference_default_and_ascii_word_formatting() {
        for (variant, label) in [
            (None, "Default"),
            (Some(""), "Default"),
            (Some("extra_high"), "Extra High"),
            (Some("very--low"), "Very Low"),
            (Some("level2_fast"), "Level2 Fast"),
            (Some("🌍high"), "🌍High"),
        ] {
            assert_eq!(variant_label(variant), label);
        }
    }

    /// The default shell and Classic shell share Source's single composer
    /// placeholder; it does not depend on draft/session or plan mode.
    fn chrome_test_app<'a>(
        cx: &'a mut gpui::TestAppContext,
        runtime: &tokio::runtime::Runtime,
        session: &str,
    ) -> (
        Engine,
        gpui::Entity<VelaApp>,
        &'a mut gpui::VisualTestContext,
    ) {
        let engine = Engine::spawn(vela_engine::EngineConfig::default(), runtime.handle());
        let settings = engine.settings();
        let pending = Rc::new(std::cell::RefCell::new(PendingOpenPaths::default()));
        let engine_for_app = engine.clone();
        let (app, cx) = cx.add_window_view(move |_, cx| {
            VelaApp::new(engine_for_app, settings, None, pending, cx)
        });
        cx.simulate_resize(size(px(1400.), px(900.)));
        app.update(cx, |app, _| {
            app.bootstrapped = true;
            app.loading = false;
            app.workspace_closed = false;
            app.ui_shell = UiShell::Default;
            app.agent_panel_open = true;
            app.active_id = Some(session.to_owned());
            app.panels
                .open(crate::panels::PanelState::new(session, "Chrome panel"))
                .expect("chrome panel");
            app.panels.activate(session);
        });
        (engine, app, cx)
    }

    #[gpui::test]
    fn composer_placeholder_matches_source_in_default_and_classic_shells(
        cx: &mut gpui::TestAppContext,
    ) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (engine, app, cx) = chrome_test_app(cx, &runtime, "ses_placeholder");
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(1400.), px(900.)), |_, _| {
                app.clone().into_any_element()
            });
        };
        draw(cx);
        cx.run_until_parked();
        let placeholder = app.read_with(cx, |app, cx| {
            app.composer_input.read(cx).placeholder_text().to_owned()
        });
        assert_eq!(
            placeholder, "Do anything",
            "Source Composer.tsx paints this exact string"
        );
        assert_eq!(placeholder, COMPOSER_PLACEHOLDER);

        app.update(cx, |app, _| app.ui_shell = UiShell::Classic);
        draw(cx);
        cx.run_until_parked();
        assert_eq!(
            app.read_with(cx, |app, cx| {
                app.composer_input.read(cx).placeholder_text().to_owned()
            }),
            COMPOSER_PLACEHOLDER,
            "the placeholder is not shell- or session-dependent"
        );
        runtime.block_on(engine.shutdown_and_wait());
    }

    #[gpui::test]
    fn the_send_button_stays_inside_a_narrow_composer(cx: &mut gpui::TestAppContext) {
        // Regression: the footer row could not shrink, so in the 325px agent
        // column the model label pushed Send past the card's right edge and out
        // of the window (`2026-12-10-224857-taWUZ4`).
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (engine, app, cx) = chrome_test_app(cx, &runtime, "ses_narrow");
        app.update(cx, |app, _| {
            app.changes_open = true;
            app.selected_model = Some(vela_core::runtime::ModelInfo {
                id: "deepseek-chat".into(),
                provider_id: "deepseek".into(),
                name: "DeepSeek V4.1 Flash Free".into(),
                context_limit: None,
                variant: None,
                variants: vec!["low".into(), "high".into(), "max".into()],
            });
        });
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(1400.), px(900.)), |_, _| {
                app.clone().into_any_element()
            });
        };
        draw(cx);
        cx.run_until_parked();
        let agent = cx
            .debug_bounds("agent-panel-root")
            .expect("agent panel renders beside the Changes surface");
        assert_eq!(agent.size.width, px(AGENT_WIDTH), "325px agent panel");
        let field = cx
            .debug_bounds("composer-field")
            .expect("composer input surface");
        let send = cx.debug_bounds("composer-send").expect("send button");
        assert!(
            send.origin.x + send.size.width <= field.origin.x + field.size.width + px(0.5),
            "Send must stay inside the card: send={send:?} field={field:?}"
        );
        assert!(
            send.origin.x + send.size.width <= agent.origin.x + agent.size.width,
            "Send must stay inside the agent panel: send={send:?} panel={agent:?}"
        );
        runtime.block_on(engine.shutdown_and_wait());
    }

    /// The composer wrapper declares a 20px line box. The input surface must
    /// reserve that same height for its wrapped placeholder: `InputElement`
    /// measured 17px rows while the placeholder layer laid out 20px rows, so a
    /// 325px panel clipped the second row halfway through at the input's
    /// `overflow_hidden` edge. Source's `field-sizing: content` composer grows
    /// with a wrapping placeholder instead of clipping it.
    #[gpui::test]
    fn composer_placeholder_is_a_single_unclipped_row_in_a_narrow_panel(
        cx: &mut gpui::TestAppContext,
    ) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (engine, app, cx) = chrome_test_app(cx, &runtime, "ses_composer_narrow");
        // A document/browser/diff/Changes surface owns the workspace here, so
        // the agent column renders at its real 325px width instead of taking
        // the conversation-first full-width layout.
        app.update(cx, |app, _| app.changes_open = true);
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(1400.), px(900.)), |_, _| {
                app.clone().into_any_element()
            });
        };
        draw(cx);
        cx.run_until_parked();
        let agent = cx
            .debug_bounds("agent-panel-root")
            .expect("the agent panel renders beside the Changes surface");
        assert_eq!(agent.size.width, px(AGENT_WIDTH), "325px agent panel");
        let input = cx
            .debug_bounds("composer-input")
            .expect("the composer's input surface is rendered");
        let placeholder = cx
            .debug_bounds("composer-input-placeholder")
            .expect("the empty composer paints its placeholder layer");
        let field = cx
            .debug_bounds("composer-field")
            .expect("the composer's height-constrained field is rendered");
        assert_eq!(
            placeholder.size.width, input.size.width,
            "the placeholder wraps at the input's width"
        );
        assert_eq!(
            placeholder.size.height,
            px(COMPOSER_LINE_HEIGHT),
            "the short placeholder fits one 20px row at 325px"
        );
        assert!(
            placeholder.size.height <= input.size.height,
            "placeholder layout ({:?}) must fit the input surface ({:?})",
            placeholder.size.height,
            input.size.height
        );
        assert!(
            placeholder.origin.y + placeholder.size.height <= input.origin.y + input.size.height,
            "the placeholder row's bottom ({:?}) is clipped by the input bottom ({:?})",
            placeholder.origin.y + placeholder.size.height,
            input.origin.y + input.size.height
        );
        assert!(
            input.size.height >= placeholder.size.height,
            "the input surface fits the placeholder row"
        );
        assert!(
            field.size.height >= px(36.) && field.size.height <= px(120.),
            "the field stays inside its 36/120px bounds, was {:?}",
            field.size.height
        );
        runtime.block_on(engine.shutdown_and_wait());
    }

    /// The composer column is capped at 814px; the wide composer shows the
    /// placeholder as a single unclipped line with the exact Source string.
    #[gpui::test]
    fn composer_placeholder_is_one_line_at_a_wide_width(cx: &mut gpui::TestAppContext) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (engine, app, cx) = chrome_test_app(cx, &runtime, "ses_composer_wide");
        // A 700px agent column beside an editor-owned workspace: the wrapped
        // placeholder has more than twice the width it needs, so it stays on a
        // single line exactly as Source's textarea does.
        app.update(cx, |app, _| {
            app.changes_open = true;
            app.agent_width = 700.;
        });
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(1400.), px(900.)), |_, _| {
                app.clone().into_any_element()
            });
        };
        draw(cx);
        cx.run_until_parked();
        let agent = cx
            .debug_bounds("agent-panel-root")
            .expect("the agent panel renders beside the Changes surface");
        assert_eq!(
            agent.size.width,
            px(700.),
            "a deliberately wide agent panel"
        );
        let placeholder = cx
            .debug_bounds("composer-input-placeholder")
            .expect("the wide composer still paints its placeholder");
        assert_eq!(
            placeholder.size.height,
            px(COMPOSER_LINE_HEIGHT),
            "the wide composer shows exactly one placeholder row"
        );
        let text = app.read_with(cx, |app, cx| {
            app.composer_input.read(cx).placeholder_text().to_owned()
        });
        assert_eq!(text, COMPOSER_PLACEHOLDER, "the exact Source string");
        assert_eq!(text, "Do anything");
        let field = cx.debug_bounds("composer-field").expect("composer field");
        assert_eq!(
            field.size.height,
            px(36.),
            "a one-line composer keeps Source's 36px minimum height"
        );
        runtime.block_on(engine.shutdown_and_wait());
    }

    /// Real multi-line input drives the same measured height path: one 20px row
    /// per line, bounded by the composer's 36/120px constraints.
    #[gpui::test]
    fn composer_grows_for_multiline_input_within_its_height_bounds(cx: &mut gpui::TestAppContext) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (engine, app, cx) = chrome_test_app(cx, &runtime, "ses_composer_multiline");
        // Keep the agent column at its 325px width, matching the narrow panel
        // that clipped the wrapped placeholder.
        app.update(cx, |app, cx| {
            app.changes_open = true;
            app.composer_input
                .update(cx, |input, cx| input.set_text("one\ntwo\nthree".into(), cx));
        });
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(1400.), px(900.)), |_, _| {
                app.clone().into_any_element()
            });
        };
        draw(cx);
        cx.run_until_parked();
        let input = cx.debug_bounds("composer-input").expect("composer input");
        let field = cx.debug_bounds("composer-field").expect("composer field");
        assert_eq!(
            input.size.height,
            px(3. * COMPOSER_LINE_HEIGHT),
            "three typed lines measure three 20px rows"
        );
        assert_eq!(
            field.size.height,
            px(3. * COMPOSER_LINE_HEIGHT + 2.),
            "the field grows with its input content"
        );
        assert!(
            cx.debug_bounds("composer-input-placeholder").is_none(),
            "the placeholder layer is dropped once the buffer has text"
        );

        let long = (0..40)
            .map(|line| format!("prompt line {line}"))
            .collect::<Vec<_>>()
            .join("\n");
        app.update(cx, |app, cx| {
            app.composer_input
                .update(cx, |input, cx| input.set_text(long, cx));
        });
        draw(cx);
        cx.run_until_parked();
        let input = cx.debug_bounds("composer-input").expect("composer input");
        let field = cx.debug_bounds("composer-field").expect("composer field");
        assert_eq!(
            field.size.height,
            px(120.),
            "the field stops at its 120px maximum instead of growing unbounded"
        );
        assert!(
            input.size.height <= px(120.),
            "the input height is clamped to the 120px maximum, was {:?}",
            input.size.height
        );
        runtime.block_on(engine.shutdown_and_wait());
    }

    /// Source's `.icon-btn` paints `IconMoreHorizontal` (three 16px-viewBox
    /// dots) at `--icon-size: 16px` in both shell layouts.
    #[gpui::test]
    fn agent_header_menu_uses_source_more_horizontal_glyph(cx: &mut gpui::TestAppContext) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (engine, app, cx) = chrome_test_app(cx, &runtime, "ses_header");
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(1400.), px(900.)), |_, _| {
                app.clone().into_any_element()
            });
        };
        draw(cx);
        cx.run_until_parked();
        app.read_with(cx, |app, _| {
            assert_eq!(app.ui_shell, UiShell::Default, "default shell chrome");
        });
        let toggle = cx
            .debug_bounds("agent-panel-options-ses_header")
            .expect("Source's agent header options control is present in the default shell");
        let glyph = cx
            .debug_bounds("agent-panel-options-glyph-ses_header")
            .expect("agent header menu glyph");
        assert_eq!(
            glyph.size,
            size(px(16.), px(16.)),
            "Source's --icon-size is 16px"
        );
        assert!(
            toggle.size.width >= glyph.size.width,
            "the 16px glyph sits inside the 28px header button"
        );
        let svg = include_str!("../assets/icons/more-horizontal.svg");
        assert!(
            svg.contains(r#"viewBox="0 0 16 16""#),
            "the glyph keeps Source's 16px viewBox"
        );
        assert_eq!(
            svg.matches("<circle").count(),
            3,
            "IconMoreHorizontal is three dots"
        );
        runtime.block_on(engine.shutdown_and_wait());
    }
}
