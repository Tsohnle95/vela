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
        let mut body = div().w_full().min_w_0().flex().flex_col();
        for (harness, version, prefix) in [
            (
                Harness::OpenCode,
                self.runtime_cli_version.as_deref(),
                "harness-opencode",
            ),
            (
                Harness::DeepSeek,
                self.harness_cli_version.as_deref(),
                "harness-deepseek",
            ),
        ] {
            let control = if active == harness {
                crate::settings::badge("Active")
            } else {
                self.harness_select_control(harness, cx)
            };
            body = body.child(
                div()
                    .debug_selector(move || format!("{prefix}-card"))
                    .w_full()
                    .min_w_0()
                    .child(
                        setting_row(
                            harness.label(),
                            version.unwrap_or("CLI not found").to_owned(),
                            div()
                                .debug_selector(move || format!("{prefix}-use"))
                                .child(control),
                        )
                        .debug_selector(move || format!("{prefix}-header")),
                    )
                    .when(harness == Harness::DeepSeek && active == harness, |row| {
                        row.child(
                            div()
                                .debug_selector(|| "harness-deepseek-notice".into())
                                .text_size(px(13.))
                                .text_color(theme.dim)
                                .py(px(6.))
                                .child("Manage updates in DeepSeek Harness."),
                        )
                    }),
            );
        }
        let body = body
            .child(settings_group_title("OpenCode maintenance"))
            .child(
                setting_row(
                    "Sync service",
                    "Restart using the installed CLI.",
                    self.runtime_button(vela_engine::runtime::RuntimeAction::Sync, cx),
                )
                .debug_selector(|| "harness-opencode-sync".into()),
            )
            .child(
                setting_row(
                    "Update CLI",
                    "Install the latest release and restart the service.",
                    self.runtime_button(vela_engine::runtime::RuntimeAction::Update, cx),
                )
                .debug_selector(|| "harness-opencode-update".into()),
            )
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
            "Switching runtimes stops the current connection.",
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
            .rounded(px(8.))
            .bg(theme.inset)
            .text_size(px(13.))
            .text_color(theme.text)
            .cursor_pointer()
            .hover(|style| style.text_color(theme.accent).border_color(theme.accent))
            .on_click(cx.listener(move |this, _, _, cx| this.select_harness(harness, cx)))
            .child("Use");
        crate::scroll::focus_control(id, self.settings_scroll.clone(), true, control)
            .into_any_element()
    }
}
