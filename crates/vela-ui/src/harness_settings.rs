//! Settings > Harnesses.
//!
//! The selection is engine-owned and gates which runtime connects. This page
//! only persists the choice and reports what is actually installed; it must not
//! claim a disconnected runtime is running.
use super::*;
use vela_engine::harness::Harness;

impl VelaApp {
    pub(super) fn render_settings_harnesses(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = Theme::default();
        let active = self.active_harness();
        let description = format!(
            "Choose the agent harness Vela uses. Active harness: {}.",
            active.label()
        );
        let opencode_selected = active == Harness::OpenCode;
        let deepseek_selected = active == Harness::DeepSeek;

        let opencode = div()
            .debug_selector(|| "harness-opencode-card".into())
            .w_full()
            .min_w_0()
            .child(settings_list(
                div()
                    .flex()
                    .flex_col()
                    .child(
                        setting_row(
                            Harness::OpenCode.label(),
                            "Vela's default runtime. Vela connects it when OpenCode is the active harness.",
                            if opencode_selected {
                                crate::settings::badge("Active")
                            } else {
                                self.harness_select_control(Harness::OpenCode, cx)
                            },
                        )
                        .debug_selector(|| "harness-opencode-header".into()),
                    )
                    .child(
                        setting_row(
                            "Installed CLI",
                            "The version resolved from Vela's PATH.",
                            crate::settings::badge(
                                self.runtime_cli_version.as_deref().unwrap_or("Not found"),
                            ),
                        )
                        .debug_selector(|| "harness-opencode-version".into())
                        .border_b_1()
                        .border_color(theme.border),
                    )
                    .child(
                        setting_row(
                            "Sync installed version",
                            "Restart the shared service to use the CLI version already installed.",
                            self.runtime_button(vela_engine::runtime::RuntimeAction::Sync, cx),
                        )
                        .debug_selector(|| "harness-opencode-sync".into())
                        .border_b_1()
                        .border_color(theme.border),
                    )
                    .child(
                        setting_row(
                            "Update to latest",
                            "Run OpenCode's updater for its detected install method, then sync the service.",
                            self.runtime_button(vela_engine::runtime::RuntimeAction::Update, cx),
                        )
                        .debug_selector(|| "harness-opencode-update".into()),
                    ),
            ));

        let deepseek = div()
            .debug_selector(|| "harness-deepseek-card".into())
            .w_full()
            .min_w_0()
            .child(settings_list(
                div()
                    .flex()
                    .flex_col()
                    .child(
                        setting_row(
                            Harness::DeepSeek.label(),
                            "A local harness CLI. Vela starts and connects it when it is the active harness.",
                            if deepseek_selected {
                                crate::settings::badge("Active")
                            } else {
                                crate::settings::badge("Not active")
                            },
                        )
                        .debug_selector(|| "harness-deepseek-header".into()),
                    )
                    .child(
                        setting_row(
                            "Installed CLI",
                            "The version reported by `dsh --version`.",
                            crate::settings::badge(
                                self.harness_cli_version.as_deref().unwrap_or("Not found"),
                            ),
                        )
                        .debug_selector(|| "harness-deepseek-version".into())
                        .border_b_1()
                        .border_color(theme.border),
                    )
                    .child(
                        setting_row(
                            "Use this harness",
                            "Select DeepSeek Harness as Vela's active harness. Vela stops the OpenCode adapter, then starts and connects the DeepSeek Harness runtime.",
                            if deepseek_selected {
                                crate::settings::badge("Active")
                            } else {
                                self.harness_select_control(Harness::DeepSeek, cx)
                            },
                        )
                        .debug_selector(|| "harness-deepseek-use".into())
                        .border_b_1()
                        .border_color(theme.border),
                    )
                    .child(
                        setting_row(
                            "Sync",
                            "Vela does not manage the DSH child lazily: selecting the harness starts it and a failed start is reported in the connection banner.",
                            disabled_harness_control(
                                "harness-deepseek-sync",
                                "Sync",
                                "DeepSeek Harness has no Vela-managed sync",
                            ),
                        )
                        .debug_selector(|| "harness-deepseek-sync-row".into())
                        .border_b_1()
                        .border_color(theme.border),
                    )
                    .child(
                        setting_row(
                            "Update",
                            "Vela does not own the DeepSeek Harness installation.",
                            disabled_harness_control(
                                "harness-deepseek-update",
                                "Update",
                                "DeepSeek Harness updates itself through its own app",
                            ),
                        )
                        .debug_selector(|| "harness-deepseek-update-row".into()),
                    ),
            ));

        let mut body = div().w_full().min_w_0().flex().flex_col();
        if deepseek_selected {
            body = body.child(
                div()
                    .debug_selector(|| "harness-deepseek-notice".into())
                    .w_full()
                    .min_w_0()
                    .mb(px(4.))
                    .child(crate::settings::callout(
                        "DeepSeek Harness is selected.",
                        "Vela connects the DeepSeek Harness runtime and publishes its capability manifest. If the CLI cannot start, Vela reports the failure and stays disconnected instead of falling back to OpenCode.",
                    )),
            );
        }
        let body = body
            .child(settings_group_title("OPENCODE"))
            .child(opencode)
            .child(settings_group_title("DEEPSEEK HARNESS"))
            .child(deepseek)
            .when(!self.runtime_feedback.is_empty(), |body| {
                body.child(
                    div()
                        .id("runtime-feedback")
                        .debug_selector(|| "runtime-feedback".into())
                        .mt(px(12.))
                        .mx(px(2.))
                        .text_size(px(11.))
                        .line_height(gpui::relative(1.5))
                        .text_color(theme.dim)
                        .whitespace_normal()
                        .role(gpui::Role::Label)
                        .aria_label(self.runtime_feedback.clone())
                        .child(self.runtime_feedback.clone()),
                )
            });

        self.render_settings_body(
            "Harnesses",
            description,
            body.into_any_element(),
            window,
            cx,
        )
    }

    pub(super) fn active_harness(&self) -> Harness {
        Harness::from_id(&self.settings.harness).unwrap_or_default()
    }

    pub(super) fn select_harness(&mut self, harness: Harness, cx: &mut Context<Self>) {
        if self.settings.harness == harness.id() {
            return;
        }
        self.settings.harness = harness.id().into();
        // Settings are engine-owned: hand the snapshot to the engine, which
        // persists it and keeps the authoritative copy.
        self.persist_preferences(cx);
        cx.notify();
    }

    fn harness_select_control(&self, harness: Harness, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::default();
        let id = SharedString::from(format!("harness-select-{}", harness.id()));
        let control = div()
            .id(id.clone())
            .debug_selector({
                let id = id.clone();
                move || id.to_string()
            })
            .role(gpui::Role::Button)
            .aria_label(format!("Use this harness: {}", harness.label()))
            .flex_shrink_0()
            .px(px(12.))
            .py(px(7.))
            .border_1()
            .border_color(theme.border_strong)
            .rounded(px(999.))
            .bg(theme.inset)
            .text_size(px(10.5))
            .text_color(theme.text)
            .cursor_pointer()
            .hover(|style| style.text_color(theme.accent).border_color(theme.accent))
            .on_click(cx.listener(move |this, _, _, cx| this.select_harness(harness, cx)))
            .child("Use this harness");
        crate::scroll::focus_control(id, self.settings_scroll.clone(), true, control)
            .into_any_element()
    }
}

/// A visibly disabled control with its reason next to it. Used where Vela has
/// no capability to offer rather than pretending the action will work.
fn disabled_harness_control(
    id: &'static str,
    label: &'static str,
    reason: &'static str,
) -> AnyElement {
    let theme = Theme::default();
    div()
        .flex()
        .flex_col()
        .items_end()
        .gap(px(4.))
        .child(
            div()
                .id(id)
                .debug_selector(move || id.to_owned())
                .role(gpui::Role::Button)
                .aria_label(format!("{label} (unavailable): {reason}"))
                .flex_shrink_0()
                .px(px(12.))
                .py(px(7.))
                .border_1()
                .border_color(theme.border_strong)
                .rounded(px(999.))
                .bg(theme.inset)
                .text_size(px(10.5))
                .text_color(theme.text)
                .opacity(0.5)
                .child(label),
        )
        .child(
            div()
                .id(SharedString::from(format!("{id}-reason")))
                .debug_selector(move || format!("{id}-reason"))
                .max_w(px(230.))
                .text_size(px(9.5))
                .line_height(gpui::relative(1.4))
                .text_color(theme.faint)
                .whitespace_normal()
                .text_right()
                .role(gpui::Role::Label)
                .aria_label(reason)
                .child(reason),
        )
        .into_any_element()
}
