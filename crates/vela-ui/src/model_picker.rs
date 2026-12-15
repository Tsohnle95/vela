//! Composer model catalog and its persistent, provider-qualified preferences.
use super::*;
use std::collections::BTreeSet;

fn model_key(model: &ModelInfo) -> String {
    format!("{}::{}", model.provider_id, model.id)
}
fn same_model(a: &ModelInfo, b: &ModelInfo) -> bool {
    a.id == b.id && a.provider_id == b.provider_id
}
fn visible(model: &ModelInfo, selected: Option<&ModelInfo>, settings: &Settings) -> bool {
    selected.is_some_and(|current| same_model(current, model))
        || (!settings.hidden_providers.contains(&model.provider_id)
            && !settings.hidden_models.contains(&model_key(model)))
}
fn toggle(keys: &mut BTreeSet<String>, key: String) {
    if !keys.remove(&key) {
        keys.insert(key);
    }
}

/// Provider headers show the integration's display name. OpenCode's catalog
/// carries ids only, so a known brand is spelled out; other single-word ids get
/// a leading capital, while slugs such as `opencode-go` stay untouched.
fn provider_display_name(provider: &str) -> String {
    match provider.to_ascii_lowercase().as_str() {
        "deepseek" => return "DeepSeek".into(),
        "openai" => return "OpenAI".into(),
        "anthropic" => return "Anthropic".into(),
        _ => {}
    }
    let mut characters = provider.chars();
    match characters.next() {
        Some(first)
            if first.is_ascii_lowercase() && !provider.contains(['-', '_', ' ']) =>
        {
            first.to_ascii_uppercase().to_string() + characters.as_str()
        }
        _ => provider.to_owned(),
    }
}

fn favorite_models(models: &[ModelInfo], settings: &Settings, query: &str) -> Vec<ModelInfo> {
    let mut favorites: Vec<_> = models
        .iter()
        .filter(|model| settings.favorite_models.contains(&model_key(model)))
        .filter(|model| composer::model_matches(model, query))
        .cloned()
        .collect();
    favorites.sort_by_key(|model| model.name.to_lowercase());
    favorites
}

impl VelaApp {
    /// Source resets the model menu to its list view every time it opens and
    /// requests the catalog when the cached list is still empty.
    pub(super) fn open_model_picker(&mut self, cx: &mut Context<Self>) {
        self.open_model_page(cx);
    }

    /// Source refreshes the agent catalog when its menu opens empty.
    pub(super) fn toggle_agent_picker(&mut self, cx: &mut Context<Self>) {
        if self.picker == Some(PickerKind::Agent) {
            self.picker = None;
            self.picker_cursor = None;
            self.picker_anchors.pending = Some(PickerKind::Agent);
            cx.notify();
            return;
        }
        self.picker = Some(PickerKind::Agent);
        self.picker_origin = PickerKind::Agent;
        self.picker_cursor = None;
        self.picker_focus_search = false;
        self.picker_anchors.pending = Some(PickerKind::Agent);
        if self.agents.is_empty()
            && let Some(session) = self.active_id.clone()
        {
            self.engine.load_catalog(session);
        }
        cx.notify();
    }

    /// Models the model page lists, in display order. The keyboard cursor and
    /// the rendering share this order so a row index is unambiguous.
    pub(super) fn model_page_rows(&self) -> Vec<ModelInfo> {
        let (favorites, groups) = self.model_page_catalog();
        let mut rows = Vec::new();
        if !self.model_collapsed.contains("favorites") {
            rows.extend(favorites);
        }
        for (provider, models) in groups {
            if self.model_collapsed.contains(&provider) {
                continue;
            }
            rows.extend(models);
        }
        rows
    }

    /// Filtered, sorted model page content: the favorites group and the
    /// provider groups, before collapse state is applied.
    fn model_page_catalog(&self) -> (Vec<ModelInfo>, Vec<(String, Vec<ModelInfo>)>) {
        let query = self.model_search.trim().to_lowercase();
        let settings = self.model_menu_settings;
        let mut models: Vec<_> = self
            .models
            .iter()
            .filter(|model| composer::model_matches(model, &query))
            .cloned()
            .collect();
        models.sort_by_key(|model| (model.provider_id.to_lowercase(), model.name.to_lowercase()));
        let favorites = if settings {
            Vec::new()
        } else {
            favorite_models(&models, &self.settings, &query)
        };
        let mut groups: Vec<(String, Vec<ModelInfo>)> = Vec::new();
        for model in models.into_iter().filter(|model| {
            settings || visible(model, self.selected_model.as_ref(), &self.settings)
        }) {
            if let Some((_, items)) = groups
                .last_mut()
                .filter(|(provider, _)| provider == &model.provider_id)
            {
                items.push(model);
            } else {
                groups.push((model.provider_id.clone(), vec![model]));
            }
        }
        (favorites, groups)
    }

    pub(super) fn cycle_favorite_model(&mut self, cx: &mut Context<Self>) {
        let favorites = favorite_models(
            &self.models,
            &self.settings,
            &self.model_search.trim().to_lowercase(),
        );
        if !favorites.is_empty() {
            let next = self
                .selected_model
                .as_ref()
                .and_then(|selected| favorites.iter().position(|m| same_model(m, selected)))
                .map_or(0, |index| (index + 1) % favorites.len());
            self.choose_model(favorites[next].clone(), cx);
            self.picker_anchors.pending = None;
        }
    }

    pub(super) fn cycle_response_strength(&mut self) {
        if let Some(mut model) = self
            .selected_model
            .clone()
            .filter(|m| !m.variants.is_empty())
            && let Some(session) = self.active_id.clone()
        {
            let index = model
                .variant
                .as_ref()
                .and_then(|v| model.variants.iter().position(|s| s == v))
                .map_or(0, |i| i + 1);
            model.variant = model.variants.get(index).cloned();
            self.engine.switch_model(session, model);
        }
    }
    fn model_option(
        &self,
        model: ModelInfo,
        favorite_row: bool,
        cursor: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = Theme::default();
        let key = model_key(&model);
        let favorite = self.settings.favorite_models.contains(&key);
        let selected = self
            .selected_model
            .as_ref()
            .is_some_and(|m| same_model(m, &model));
        let settings = self.model_menu_settings;
        let shown = !self.settings.hidden_providers.contains(&model.provider_id)
            && !self.settings.hidden_models.contains(&key);
        let name = if model.name.is_empty() {
            model.id.clone()
        } else {
            model.name.clone()
        };
        let selection = model.clone();
        let toggle_key = key.clone();
        let row_selector = format!("model-row-{key}");
        let favorite_selector = format!("favorite-{key}");
        // The keyboard cursor's row paints a measurement overlay so the scroll
        // handle can reveal it, mirroring `FocusReveal` for focused controls.
        let reveal = cursor && self.picker_reveal_cursor;
        let reveal_scroll = self.model_picker_scroll.clone();
        let measured = cx.weak_entity();
        let row = div()
            .id(SharedString::from(format!(
                "model-{}-{key}",
                if favorite_row { "favorite" } else { "catalog" }
            )))
            .debug_selector(move || row_selector.clone())
            .role(gpui::Role::Button)
            .aria_label(SharedString::from(if settings {
                format!("{} {name}", if shown { "Hide" } else { "Show" })
            } else {
                name.clone()
            }))
            .aria_selected(selected && !settings)
            .focusable()
            .tab_stop(true)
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
            .bg(if cursor || (selected && !settings) {
                theme.selected
            } else {
                theme::rgba(0, 0, 0, 0.)
            })
            .text_color(theme.text)
            .when(settings && !shown, |row| row.opacity(0.5))
            .cursor_pointer()
            .hover(|style| style.bg(theme.selected).text_color(theme.text))
            .on_click(cx.listener(move |app, _, _, cx| {
                if settings {
                    toggle(&mut app.settings.hidden_models, toggle_key.clone());
                    app.persist_preferences(cx);
                    cx.notify();
                } else {
                    app.choose_model_from_picker(selection.clone(), cx);
                }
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
            .when(settings, |row| {
                row.child(
                    div()
                        .w(px(16.))
                        .flex_shrink_0()
                        .font_family("codicon")
                        .text_size(px(16.))
                        .text_color(if shown { theme.green } else { theme.faint })
                        .child(icon(if shown { "ea70" } else { "eae7" })),
                )
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .child(SharedString::from(name.clone())),
            )
            .when(selected && !settings, |row| {
                row.child(
                    div()
                        .font_family("codicon")
                        .text_size(px(15.))
                        .text_color(theme.text)
                        .child(icon("eab2")),
                )
            })
            .when(!settings, |row| {
                row.child(crate::scroll::focus_control(
                    SharedString::from(format!("favorite-focus-{favorite_row}-{key}")),
                    self.model_picker_scroll.clone(),
                    true,
                    div()
                        .id(SharedString::from(format!(
                            "favorite-{}-{key}",
                            if favorite_row { "favorite" } else { "catalog" }
                        )))
                        .debug_selector(move || favorite_selector.clone())
                        .role(gpui::Role::Button)
                        .aria_label(SharedString::from(format!(
                            "{} {name} {} favorites",
                            if favorite { "Remove" } else { "Add" },
                            if favorite { "from" } else { "to" }
                        )))
                        .focusable()
                        .tab_stop(true)
                        .px(px(2.))
                        .text_size(px(13.))
                        .line_height(px(13.))
                        .text_color(if favorite { theme.yellow } else { theme.faint })
                        .hover(|style| style.text_color(theme.yellow))
                        .on_click(cx.listener(move |app, _, _, cx| {
                            cx.stop_propagation();
                            toggle(&mut app.settings.favorite_models, key.clone());
                            if favorite_row {
                                // Removing a favorite destroys this row and its focus node.
                                app.picker_anchors.pending = Some(PickerKind::Model);
                            }
                            app.persist_preferences(cx);
                            cx.notify();
                        }))
                        .child(if favorite { "★" } else { "☆" }),
                ))
            });
        crate::scroll::focus_control(
            SharedString::from(format!("model-focus-{favorite_row}-{}", model_key(&model))),
            self.model_picker_scroll.clone(),
            true,
            row,
        )
        .into_any_element()
    }

    fn model_group_heading(
        &self,
        provider: String,
        favorites: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = Theme::default();
        let collapsed = self.model_collapsed.contains(&provider);
        let hidden = self.settings.hidden_providers.contains(&provider);
        let label = if favorites {
            "Favorites".to_owned()
        } else {
            provider_display_name(&provider)
        };
        let group = provider.clone();
        let collapse_selector = format!("collapse-models-{provider}");
        let visibility_selector = format!("visibility-provider-{provider}");
        let visibility_provider = provider.clone();
        div()
            .flex()
            .flex_shrink_0()
            .line_height(px(16.))
            .items_center()
            .gap(px(4.))
            .px(px(8.))
            .pt(px(6.))
            .pb(px(3.))
            .child(
                div()
                    .id(SharedString::from(format!("collapse-models-{provider}")))
                    .debug_selector(move || collapse_selector.clone())
                    .role(gpui::Role::Button)
                    .aria_label(SharedString::from(format!(
                        "{} {label}",
                        if collapsed { "Expand" } else { "Collapse" }
                    )))
                    .focusable()
                    .tab_stop(true)
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(px(5.))
                    .cursor_pointer()
                    .text_color(theme.faint)
                    .hover(|s| s.text_color(theme.dim))
                    .on_click(cx.listener(move |app, _, _, cx| {
                        if !app.model_collapsed.remove(&group) {
                            app.model_collapsed.insert(group.clone());
                        }
                        app.picker_cursor = None;
                        cx.notify();
                    }))
                    .child(
                        div()
                            .font_family("codicon")
                            .text_size(px(16.))
                            .child(icon(if collapsed { "eab6" } else { "eab4" })),
                    )
                    .when(favorites, |row| {
                        row.child(
                            div()
                                .font_family("codicon")
                                .text_size(px(16.))
                                .child(icon("eb59")),
                        )
                    })
                    .child(
                        div()
                            .text_size(px(10.))
                            .font_weight(FontWeight::BOLD)
                            .child(crate::typography::TrackedText::new(label, px(0.6))),
                    ),
            )
            .when(self.model_menu_settings && !favorites, |row| {
                row.child(
                    div()
                        .id(SharedString::from(format!(
                            "visibility-provider-{provider}"
                        )))
                        .debug_selector(move || visibility_selector.clone())
                        .role(gpui::Role::Button)
                        .aria_label(SharedString::from(format!(
                            "{} {provider}",
                            if hidden { "Show" } else { "Hide" }
                        )))
                        .focusable()
                        .tab_stop(true)
                        .size(px(20.))
                        .flex_shrink_0()
                        .rounded(px(6.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .font_family("codicon")
                        .text_size(px(16.))
                        .text_color(theme.faint)
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.selected).text_color(theme.text))
                        .on_click(cx.listener(move |app, _, _, cx| {
                            toggle(
                                &mut app.settings.hidden_providers,
                                visibility_provider.clone(),
                            );
                            app.persist_preferences(cx);
                            cx.notify();
                        }))
                        .child(icon(if hidden { "eae7" } else { "ea70" })),
                )
            })
            .into_any_element()
    }

    pub(super) fn render_model_picker(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::default();
        let settings = self.model_menu_settings;
        let width = self
            .composer_bounds
            .map(|bounds| (bounds.size.width - px(24.)).clamp(px(0.), px(310.)))
            .unwrap_or(px(310.));
        let (favorites, groups) = self.model_page_catalog();
        let search = div()
            .id("model-search")
            .debug_selector(|| "model-search".into())
            .h(px(28.))
            .flex_1()
            .min_w_0()
            .px(px(8.))
            .border_1()
            .border_color(theme.border)
            .rounded(px(6.))
            .bg(theme.inset)
            .flex()
            .items_center()
            .text_size(px(11.5))
            .child(self.model_search_input.clone());
        let menu = div()
            .id("model-picker-menu")
            .debug_selector(|| "model-picker-menu".into())
            .track_focus(&self.picker_anchors.handle(PickerKind::Model))
            .role(gpui::Role::Menu)
            .aria_label(if settings {
                "Model settings"
            } else {
                "Model selection"
            })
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
                            window.focus(&app.picker_anchors.handle(PickerKind::Model), cx);
                        }
                        app.dismiss_picker(cx);
                    }
                }),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .mb(px(4.))
                    .child(search)
                    .child(
                        div()
                            .id("model-menu-settings")
                            .debug_selector(|| "model-menu-settings".into())
                            .role(gpui::Role::Button)
                            .aria_label(if settings {
                                "Back to model list"
                            } else {
                                "Choose which models appear here"
                            })
                            .focusable()
                            .tab_stop(true)
                            .size(px(24.))
                            .flex_shrink_0()
                            .rounded(px(6.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .font_family("codicon")
                            .text_size(px(16.))
                            .text_color(theme.dim)
                            .cursor_pointer()
                            .hover(|style| style.bg(theme.selected).text_color(theme.text))
                            .on_click(cx.listener(|app, _, _, cx| {
                                app.model_menu_settings = !app.model_menu_settings;
                                app.picker_cursor = None;
                                app.model_picker_scroll
                                    .native_handle()
                                    .set_offset(point(px(0.), px(0.)));
                                // The control remains mounted while its label and glyph change.
                                cx.notify();
                            }))
                            .child(icon(if settings { "ea9b" } else { "eb51" })),
                    ),
            );
        let no_results = favorites.is_empty() && groups.is_empty();
        // The search field stays pinned; only the grouped list scrolls. The
        // list must fill the bounded viewport above it: an auto-height list
        // sizes to its rows, so `overflow_y_scroll` never has a scroll range
        // and the rows paint past the card's rounded bottom.
        let mut list = div()
            .id("model-picker-list")
            .debug_selector(|| "model-picker-list".into())
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .overflow_y_scroll();
        let mut first = true;
        let mut row = 0usize;
        if !favorites.is_empty() {
            let mut group = div()
                .flex()
                .flex_col()
                .flex_shrink_0()
                .mb(px(4.))
                .pb(px(4.))
                .child(self.model_group_heading("favorites".into(), true, cx));
            if !self.model_collapsed.contains("favorites") {
                for model in favorites {
                    let cursor = self.picker_cursor == Some(row);
                    row += 1;
                    group = group.child(self.model_option(model, true, cursor, cx));
                }
            }
            list = list.child(group);
            first = false;
        }
        // Every provider keeps its heading so it can collapse and reveal its
        // visibility control. A single-provider catalog previously dropped the
        // heading, which left the user with no provider drop-down at all.
        for (provider, models) in groups {
            let mut group = div()
                .flex()
                .flex_col()
                .flex_shrink_0()
                .mb(px(4.))
                .when(!first, |group| {
                    group.border_t_1().border_color(theme.border).pt(px(4.))
                })
                .child(self.model_group_heading(provider.clone(), false, cx));
            first = false;
            if !self.model_collapsed.contains(&provider) {
                for model in models {
                    let cursor = self.picker_cursor == Some(row);
                    row += 1;
                    group = group.child(self.model_option(model, false, cursor, cx));
                }
            }
            list = list.child(group);
        }
        if no_results {
            list = list.child(
                div()
                    .py(px(10.))
                    .px(px(8.))
                    .text_size(px(12.))
                    .text_color(theme.faint)
                    .text_center()
                    .child("No models found."),
            );
        }
        let scroll = crate::scroll::AutoScroll::new(
            self.model_picker_scroll.clone(),
            move |scroll, gutter| {
                list.track_scroll(&scroll)
                    .scrollbar_width(gutter)
                    .into_any_element()
            },
        );
        // The viewport is the menu's flex child and the list's flex parent:
        // both links need `min_h_0`, otherwise the list's row content sets the
        // minimum and neither the card cap nor the scroll range constrains it.
        let menu = menu.child(
            div()
                .debug_selector(|| "model-picker-viewport".into())
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .child(scroll),
        );
        self.mount_picker(menu, width)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn picker_viewport() -> gpui::Size<Pixels> {
        size(px(1200.), px(800.))
    }

    fn picker_model(provider: &str, index: usize) -> ModelInfo {
        ModelInfo {
            id: format!("model-{index}"),
            name: format!("{provider} model {index:02}"),
            provider_id: provider.into(),
            context_limit: None,
            variant: None,
            variants: Vec::new(),
        }
    }

    fn picker_models(providers: &[&str], per_provider: usize) -> Vec<ModelInfo> {
        let mut models = Vec::new();
        for provider in providers {
            for index in 0..per_provider {
                models.push(picker_model(provider, index));
            }
        }
        models
    }

    fn picker_row_selector(provider: &str, index: usize) -> String {
        format!("model-row-{provider}::model-{index}")
    }

    /// Open the model page over a catalog large enough to overflow the 340px
    /// card, with a composer wide enough for the page's full 310px width.
    fn model_picker_layout_app<'a>(
        cx: &'a mut gpui::TestAppContext,
        runtime: &tokio::runtime::Runtime,
        providers: &[&str],
        per_provider: usize,
    ) -> (
        Engine,
        gpui::Entity<VelaApp>,
        &'a mut gpui::VisualTestContext,
    ) {
        let engine = Engine::spawn(vela_engine::EngineConfig::default(), runtime.handle());
        let settings = engine.settings();
        let pending = Rc::new(RefCell::new(PendingOpenPaths::default()));
        let engine_for_app = engine.clone();
        let (app, cx) = cx.add_window_view(move |_, cx| {
            VelaApp::new(engine_for_app, settings, None, pending, cx)
        });
        cx.simulate_resize(picker_viewport());
        app.update(cx, |app, _| {
            app.bootstrapped = true;
            app.active_id = Some("ses_model_picker_layout".into());
            // A draft keeps the choice local instead of waiting for an engine echo.
            app.draft_workspace = Some("ses_model_picker_layout".into());
            app.loading = false;
            app.workspace_closed = false;
            app.models = picker_models(providers, per_provider);
            app.selected_model = app.models.first().cloned();
            app.model_menu_settings = false;
            app.model_search.clear();
        });
        (engine, app, cx)
    }

    /// Let the shell measure the composer card first, then open the model page
    /// exactly like the toolbar does. Opening it before the first shell frame
    /// leaves the anchored page's hitboxes a frame behind its painted bounds.
    fn open_rendered_picker(app: &gpui::Entity<VelaApp>, cx: &mut gpui::VisualTestContext) {
        draw_picker(app, cx);
        app.update(cx, |app, cx| {
            app.picker = Some(PickerKind::Model);
            app.model_search.clear();
            app.model_menu_settings = false;
            app.picker_cursor = None;
            app.model_picker_scroll
                .native_handle()
                .set_offset(point(px(0.), px(0.)));
            cx.notify();
        });
        draw_picker(app, cx);
    }

    /// Redraw through the app's own root view. `VisualTestContext::draw`
    /// paints a standalone element into the next frame without swapping it;
    /// the test harness's subsequent flush draw would then register every
    /// listener twice (a wheel tick would apply twice). Notifying the entity
    /// draws the same root exactly once, with current anchor geometry.
    fn draw_picker(app: &gpui::Entity<VelaApp>, cx: &mut gpui::VisualTestContext) {
        app.update(cx, |_, cx| cx.notify());
    }

    fn wheel(cx: &mut gpui::VisualTestContext, position: gpui::Point<Pixels>, delta_y: f32) {
        cx.simulate_event(gpui::ScrollWheelEvent {
            position,
            delta: gpui::ScrollDelta::Pixels(point(px(0.), px(delta_y))),
            ..Default::default()
        });
    }

    /// Bounds of a model row. `debug_bounds` takes a `'static` selector, so the
    /// test-only name is leaked; the cardinality is a handful of strings.
    fn row_bounds(
        cx: &mut gpui::VisualTestContext,
        provider: &str,
        index: usize,
    ) -> Bounds<Pixels> {
        let selector: &'static str =
            Box::leak(picker_row_selector(provider, index).into_boxed_str());
        cx.debug_bounds(selector)
            .unwrap_or_else(|| panic!("model row {provider}::{index} should be rendered"))
    }

    fn provider_control_bounds(cx: &mut gpui::VisualTestContext, provider: &str) -> Bounds<Pixels> {
        let selector: &'static str =
            Box::leak(format!("visibility-provider-{provider}").into_boxed_str());
        cx.debug_bounds(selector)
            .unwrap_or_else(|| panic!("provider visibility row {provider} should be rendered"))
    }

    fn scroll_geometry(
        app: &gpui::Entity<VelaApp>,
        cx: &mut gpui::VisualTestContext,
    ) -> (Pixels, Pixels, Bounds<Pixels>) {
        app.read_with(cx, |app, _| {
            let handle = app.model_picker_scroll.native_handle();
            (handle.max_offset().y, handle.offset().y, handle.bounds())
        })
    }

    /// The card cap and the scroll viewport are the two geometry invariants
    /// that make painted rows stop at the rounded container: a 340px card and
    /// a list whose bounds live inside it.
    fn assert_picker_card_bounded(
        app: &gpui::Entity<VelaApp>,
        cx: &mut gpui::VisualTestContext,
    ) -> (Bounds<Pixels>, Bounds<Pixels>) {
        let menu = cx
            .debug_bounds("model-picker-menu")
            .expect("the model card is rendered");
        let list = cx
            .debug_bounds("model-picker-list")
            .expect("the scrolling list is rendered");
        assert!(
            menu.size.height <= px(340.5),
            "the model card must respect its 340px cap, got {}",
            menu.size.height
        );
        assert!(
            list.top() >= menu.top() && list.bottom() <= menu.bottom() + px(0.5),
            "the scroll viewport {list:?} must be vertically inside the card {menu:?}"
        );
        assert!(
            list.left() >= menu.left() && list.right() <= menu.right() + px(0.5),
            "the scroll viewport {list:?} must be horizontally inside the card {menu:?}"
        );
        assert!(
            list.size.height > px(0.),
            "the scroll viewport needs a definite height, got {}",
            list.size.height
        );
        let (max, _, handle_bounds) = scroll_geometry(app, cx);
        assert!(
            max > px(0.),
            "an overflowing catalog must have a positive scroll maximum"
        );
        assert!(
            (handle_bounds.size.height - list.size.height).abs() <= px(0.5),
            "the scroll handle must track the bounded viewport {} vs {list:?}",
            handle_bounds.size
        );
        (menu, list)
    }

    /// Wheel over the card, then clamp the offset to the measured maximum by
    /// scrolling well past it. The native list clamps on the next prepaint.
    fn scroll_to_bottom(
        app: &gpui::Entity<VelaApp>,
        cx: &mut gpui::VisualTestContext,
        list: Bounds<Pixels>,
    ) -> (Pixels, Pixels) {
        wheel(cx, list.center(), -10000.);
        draw_picker(app, cx);
        let (max, offset, _) = scroll_geometry(app, cx);
        assert!(
            offset < px(0.),
            "the wheel must move the model list, offset stayed {offset}"
        );
        assert!(
            (offset + max).abs() <= px(0.5),
            "a full wheel clamp must land on the scroll maximum, offset {offset}, max {max}"
        );
        (max, offset)
    }

    #[gpui::test]
    fn model_picker_list_scrolls_inside_the_card(cx: &mut gpui::TestAppContext) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (engine, app, cx) = model_picker_layout_app(cx, &runtime, &["opencode"], 14);
        open_rendered_picker(&app, cx);
        let (menu, list) = assert_picker_card_bounded(&app, cx);
        assert!(
            cx.debug_bounds("collapse-models-opencode").is_some(),
            "a single-provider catalog must still show its provider dropdown"
        );
        let search_before = cx.debug_bounds("model-search").expect("search row");
        let (_, offset, _) = scroll_geometry(&app, cx);
        assert_eq!(offset, px(0.), "opening the page resets the list offset");

        scroll_to_bottom(&app, cx, list);
        let menu_after = cx
            .debug_bounds("model-picker-menu")
            .expect("the card survives the wheel");
        assert_eq!(
            menu_after.size, menu.size,
            "scrolling must not resize the card"
        );
        let search_after = cx.debug_bounds("model-search").expect("search row");
        assert_eq!(
            search_after.origin, search_before.origin,
            "the search row stays pinned while the list scrolls"
        );

        // At the clamped bottom no row may extend past the rounded bottom; the
        // last row must be fully visible inside the bounded list.
        let last = row_bounds(cx, "opencode", 13);
        assert!(
            last.top() >= list.top() && last.bottom() <= list.bottom() + px(0.5),
            "the last model {last:?} should be visible inside the list {list:?}"
        );
        for index in 0..14 {
            let row = row_bounds(cx, "opencode", index);
            assert!(
                row.bottom() <= menu.bottom() + px(0.5),
                "row {index} paints below the card bottom: {row:?} vs {menu:?}"
            );
            assert!(
                row.left() >= menu.left() && row.right() <= menu.right() + px(0.5),
                "row {index} paints outside the card's horizontal bounds: {row:?}"
            );
        }
        runtime.block_on(engine.shutdown_and_wait());
    }

    #[gpui::test]
    fn provider_headings_collapse_expand_and_clamp_the_scroll(cx: &mut gpui::TestAppContext) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (engine, app, cx) = model_picker_layout_app(cx, &runtime, &["alpha", "beta"], 8);
        open_rendered_picker(&app, cx);
        let (_, list) = assert_picker_card_bounded(&app, cx);
        for heading in ["collapse-models-alpha", "collapse-models-beta"] {
            assert!(
                cx.debug_bounds(heading).is_some(),
                "every provider keeps its collapsible heading ({heading})"
            );
        }
        assert_eq!(
            app.read_with(cx, |app, _| app.model_page_rows().len()),
            16,
            "both providers' rows start expanded"
        );
        let (max_expanded, _, _) = scroll_geometry(&app, cx);

        // A partial wheel keeps the second heading on screen for the click.
        wheel(cx, list.center(), -150.);
        draw_picker(&app, cx);
        let (_, offset_before, _) = scroll_geometry(&app, cx);
        assert_eq!(
            offset_before,
            px(-150.),
            "the wheel moves the list by pixels"
        );
        let beta = cx
            .debug_bounds("collapse-models-beta")
            .expect("the beta heading is visible after a partial scroll");
        assert!(
            beta.top() >= list.top() && beta.bottom() <= list.bottom(),
            "fixture must leave the collapse target visible: {beta:?} in {list:?}"
        );
        cx.simulate_click(beta.center(), gpui::Modifiers::default());
        draw_picker(&app, cx);
        assert!(app.read_with(cx, |app, _| app.model_collapsed.contains("beta")));
        assert!(
            cx.debug_bounds("model-row-beta::model-0").is_none(),
            "collapsed provider rows unmount"
        );
        assert!(
            cx.debug_bounds("model-row-alpha::model-0").is_some(),
            "the other provider stays expanded"
        );
        assert_eq!(app.read_with(cx, |app, _| app.model_page_rows().len()), 8);
        let (max_collapsed, offset_collapsed, _) = scroll_geometry(&app, cx);
        assert!(
            max_collapsed < max_expanded,
            "collapsing rows must shrink the scroll maximum {max_collapsed} vs {max_expanded}"
        );
        assert!(
            (offset_collapsed + max_collapsed).abs() <= px(0.5),
            "the offset must clamp to the new maximum, offset {offset_collapsed}, max {max_collapsed}"
        );
        draw_picker(&app, cx);
        assert!(
            cx.debug_bounds("model-row-beta::model-0").is_none(),
            "collapse state persists across redraws while the picker stays open"
        );

        // Collapsing everything shrinks the card itself, not just its content.
        let alpha = cx
            .debug_bounds("collapse-models-alpha")
            .expect("the alpha heading");
        cx.simulate_click(alpha.center(), gpui::Modifiers::default());
        draw_picker(&app, cx);
        assert_eq!(app.read_with(cx, |app, _| app.model_page_rows().len()), 0);
        let menu_collapsed = cx
            .debug_bounds("model-picker-menu")
            .expect("the collapsed card");
        let list_collapsed = cx
            .debug_bounds("model-picker-list")
            .expect("the collapsed list");
        assert!(
            menu_collapsed.size.height < px(340.),
            "an all-collapsed catalog shrinks the card, got {}",
            menu_collapsed.size.height
        );
        assert!(
            list_collapsed.size.height < list.size.height,
            "the list height changes when the rows collapse: {} vs {}",
            list_collapsed.size.height,
            list.size.height
        );

        // Expand beta first: after beta's rows return, alpha's heading is
        // pinned at the top; expanding alpha last restores the full list.
        for provider in ["beta", "alpha"] {
            let selector: &'static str =
                Box::leak(format!("collapse-models-{provider}").into_boxed_str());
            let heading = cx.debug_bounds(selector).unwrap_or_else(|| {
                panic!("{provider} heading should remain rendered while collapsed")
            });
            cx.simulate_click(heading.center(), gpui::Modifiers::default());
            draw_picker(&app, cx);
        }
        assert_eq!(
            app.read_with(cx, |app, _| app.model_page_rows().len()),
            16,
            "expanding restores every provider's rows"
        );
        let menu_expanded = cx
            .debug_bounds("model-picker-menu")
            .expect("the expanded card");
        assert!(
            menu_expanded.size.height <= px(340.5),
            "the expanded card still respects the 340px cap"
        );
        let (max_restored, offset_restored, _) = scroll_geometry(&app, cx);
        assert!(
            max_restored > px(0.),
            "the expanded list is scrollable again"
        );
        assert!(
            offset_restored.abs() <= max_restored + px(0.5),
            "the restored offset stays inside the scroll range"
        );
        runtime.block_on(engine.shutdown_and_wait());
    }

    #[gpui::test]
    fn settings_provider_rows_scroll_inside_the_card(cx: &mut gpui::TestAppContext) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (engine, app, cx) = model_picker_layout_app(cx, &runtime, &["alpha", "beta"], 8);
        open_rendered_picker(&app, cx);
        let gear = cx
            .debug_bounds("model-menu-settings")
            .expect("the settings gear");
        cx.simulate_click(gear.center(), gpui::Modifiers::default());
        draw_picker(&app, cx);
        assert!(
            app.read_with(cx, |app, _| app.model_menu_settings),
            "the gear opens the provider-visibility view"
        );
        assert!(
            app.read_with(cx, |app, _| app.picker) == Some(PickerKind::Model),
            "the gear must not dismiss the picker"
        );
        let (menu, list) = assert_picker_card_bounded(&app, cx);
        for provider in ["alpha", "beta"] {
            let control = provider_control_bounds(cx, provider);
            assert!(
                control.left() >= menu.left() && control.right() <= menu.right(),
                "the {provider} visibility row starts inside the card's width"
            );
        }

        let (max, _) = scroll_to_bottom(&app, cx, list);
        let menu = cx
            .debug_bounds("model-picker-menu")
            .expect("the settings card survives the wheel");
        assert!(
            menu.size.height <= px(340.5),
            "the settings card still respects the 340px cap"
        );
        for provider in ["alpha", "beta"] {
            let control = provider_control_bounds(cx, provider);
            assert!(
                control.bottom() <= menu.bottom() + px(0.5),
                "the {provider} visibility row paints below the card: {control:?} vs {menu:?}"
            );
        }
        for provider in ["alpha", "beta"] {
            for index in 0..8 {
                let row = row_bounds(cx, provider, index);
                assert!(
                    row.bottom() <= menu.bottom() + px(0.5),
                    "{provider} row {index} paints below the card: {row:?} vs {menu:?}"
                );
                assert!(
                    row.left() >= menu.left() && row.right() <= menu.right() + px(0.5),
                    "{provider} row {index} paints outside the card's horizontal bounds"
                );
            }
        }
        let last = row_bounds(cx, "beta", 7);
        assert!(
            last.top() >= list.top() && last.bottom() <= list.bottom() + px(0.5),
            "the last settings row is reachable inside the bounded list: {last:?} vs {list:?}"
        );
        assert!(
            max > px(0.),
            "the settings provider list must scroll inside the card"
        );
        runtime.block_on(engine.shutdown_and_wait());
    }

    fn model(provider: &str) -> ModelInfo {
        ModelInfo {
            id: "shared-id".into(),
            name: "Shared".into(),
            provider_id: provider.into(),
            context_limit: None,
            variant: None,
            variants: Vec::new(),
        }
    }
    #[test]
    fn provider_headers_use_the_reference_display_names() {
        assert_eq!(provider_display_name("deepseek"), "DeepSeek");
        assert_eq!(provider_display_name("opencode-go"), "opencode-go");
        assert_eq!(provider_display_name("anthropic"), "Anthropic");
        assert_eq!(provider_display_name("moonshot-ai"), "moonshot-ai");
        assert_eq!(provider_display_name("Acme"), "Acme");
    }

    #[test]
    fn visibility_preserves_current_model_but_qualifies_provider_and_favorites_are_independent() {
        let a = model("a");
        let b = model("b");
        let mut settings = Settings::default();
        toggle(&mut settings.hidden_models, model_key(&a));
        assert!(!visible(&a, None, &settings));
        assert!(visible(&b, None, &settings));
        assert!(visible(&a, Some(&a), &settings));
        assert!(!visible(&a, Some(&b), &settings));
        toggle(&mut settings.hidden_providers, "b".into());
        assert!(!visible(&b, None, &settings));
        assert!(visible(&b, Some(&b), &settings));
        toggle(&mut settings.favorite_models, model_key(&a));
        assert!(settings.favorite_models.contains(&model_key(&a)));
        assert!(!settings.favorite_models.contains(&model_key(&b)));
        assert!(!visible(&a, None, &settings));
        toggle(&mut settings.favorite_models, model_key(&a));
        assert!(settings.favorite_models.is_empty());
    }
}
