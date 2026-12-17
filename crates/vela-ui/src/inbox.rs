//! Runtime inbox plus durable local recovery, matching Vela's combined queue.
use super::*;

pub(super) fn first_line(text: &str) -> String {
    let first = text.split('\n').next().unwrap_or_default();
    // JavaScript's substring limit is measured in UTF-16 code units. A split
    // surrogate displays as a replacement glyph in the reference as well.
    let mut units = first.encode_utf16();
    let prefix = units.by_ref().take(100).collect::<Vec<_>>();
    let long = units.next().is_some();
    let mut line = String::from_utf16_lossy(&prefix);
    if long || text.contains('\n') {
        line.push_str("...");
    }
    line
}

fn preview(item: &InboxItem, theme: Theme) -> StyledText {
    let mut text = first_line(&item.text);
    let prefix = text.len();
    if item.attachment_count > 0 {
        text.push_str(&format!(
            "  {} attachment{}",
            item.attachment_count,
            if item.attachment_count == 1 { "" } else { "s" }
        ));
    }
    let run = |len, color: gpui::Rgba| TextRun {
        len,
        font: gpui::font(theme::FONT_UI),
        color: color.into(),
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    let mut runs = Vec::new();
    if prefix > 0 {
        runs.push(run(prefix, theme.text));
    }
    if text.len() > prefix {
        runs.push(run(text.len() - prefix, theme.faint));
    }
    StyledText::new(SharedString::from(text)).with_runs(runs)
}

fn preview_label(item: &InboxItem) -> String {
    let mut label = first_line(&item.text);
    if item.attachment_count > 0 {
        label.push_str(&format!(
            " {} attachment{}",
            item.attachment_count,
            if item.attachment_count == 1 { "" } else { "s" }
        ));
    }
    label
}

/// Active inline edit of one queued row. The input is a retained entity so
/// focus, selection, undo and IME survive rerenders of the queue strip.
#[derive(Clone)]
pub(crate) struct InboxEdit {
    pub(crate) session_id: String,
    pub(crate) item_id: String,
    pub(crate) local: bool,
    pub(crate) input: gpui::Entity<TextInput>,
}

fn action_button(
    id: String,
    label: &'static str,
    glyph: &'static str,
    action: impl Fn(&mut VelaApp, &mut Window, &mut Context<VelaApp>) + 'static,
    scroll: crate::scroll::AutoScrollHandle,
    cx: &mut Context<VelaApp>,
) -> AnyElement {
    let theme = Theme::default();
    let selector = id.clone();
    crate::scroll::focus_control(
        SharedString::from(format!("queue-focus-{id}")),
        scroll,
        true,
        div()
            .id(SharedString::from(id))
            .debug_selector(move || selector.clone())
            .role(gpui::Role::Button)
            .aria_label(label)
            .size(px(22.))
            .flex_shrink_0()
            .rounded(px(6.))
            .flex()
            .items_center()
            .justify_center()
            .text_color(theme.faint)
            .cursor_pointer()
            .hover(|s| s.bg(theme.text.opacity(0.07)).text_color(theme.text))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |app, _, window, cx| action(app, window, cx)))
            .child(crate::icons::inherited_glyph(glyph, 15.)),
    )
    .into_any_element()
}

impl VelaApp {
    pub(super) fn discard_inbox_item(&mut self, item: &InboxItem) {
        if self
            .inbox_edit
            .as_ref()
            .is_some_and(|edit| edit.item_id == item.id)
        {
            self.inbox_edit = None;
        }
        self.turn_anchors.discard_queued(&item.session_id, &item.text);
        if item.kind == "local-recovery" {
            self.engine.remove_queued(
                self.workspace_directory(),
                item.session_id.clone(),
                item.id.clone(),
            );
        } else {
            self.engine
                .cancel_inbox(item.session_id.clone(), item.id.clone());
        }
    }

    fn start_inbox_edit(
        &mut self,
        item: InboxItem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_id.as_deref() != Some(item.session_id.as_str()) {
            return;
        }
        let text = item.text.clone();
        let input = cx.new(|cx| {
            let mut input = TextInput::new(true, "Edit queued message", cx);
            input.set_text(text, cx);
            input.use_line_height(px(18.));
            input.use_multiline_limit(160.);
            input.use_debug_id("queue-edit-input");
            input
        });
        let focus = input.focus_handle(cx);
        self.inbox_edit = Some(InboxEdit {
            session_id: item.session_id,
            item_id: item.id,
            local: item.kind == "local-recovery",
            input,
        });
        self.inbox_expanded = true;
        window.focus(&focus, cx);
        cx.notify();
    }

    fn cancel_inbox_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.inbox_edit.take().is_some() {
            window.focus(&self.composer_focus, cx);
            cx.notify();
        }
    }

    fn confirm_inbox_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(edit) = self.inbox_edit.clone() else {
            return;
        };
        if self.active_id.as_deref() != Some(edit.session_id.as_str()) {
            self.inbox_edit = None;
            cx.notify();
            return;
        }
        let text = edit.input.read(cx).buffer.text().to_owned();
        if text.trim().is_empty() {
            // Ignore an empty edit rather than dropping the queued message.
            return;
        }
        let session = edit.session_id.clone();
        let directory = self.workspace_directory();
        let local = self
            .engine
            .local_queue(&directory, &session)
            .into_iter()
            .find(|queued| queued.id == edit.item_id);
        let runtime = self
            .inbox
            .iter()
            .find(|entry| entry.id == edit.item_id)
            .cloned();
        let (files, old_text) = if let Some(queued) = local {
            self.engine
                .remove_queued(directory, session.clone(), edit.item_id.clone());
            (queued.files, queued.text)
        } else if let Some(entry) = runtime {
            if !self.runtime_capabilities.inbox_cancel {
                return;
            }
            self.inbox.retain(|item| item.id != edit.item_id);
            self.engine
                .cancel_inbox(session.clone(), edit.item_id.clone());
            (Vec::new(), entry.text)
        } else {
            self.inbox_edit = None;
            window.focus(&self.composer_focus, cx);
            cx.notify();
            return;
        };
        self.inbox_edit = None;
        self.turn_anchors.discard_queued(&session, &old_text);
        // The runtime has no inbox edit endpoint: cancel the old entry and
        // re-queue the edited prompt through the normal queue path. Local
        // recovery preserves its staged files; runtime entries only expose an
        // attachment count.
        self.engine.prompt_with_behavior(
            session,
            text,
            files,
            Some(vela_engine::message_queue::FollowUpBehavior::Queue),
        );
        window.focus(&self.composer_focus, cx);
        cx.notify();
    }

    /// `Cmd/Ctrl+Enter`: steer every queued message now. Runtime entries use
    /// the runtime steer endpoint when advertised; local-recovery entries
    /// retry immediately. An active inline edit with text is applied as a
    /// steer of the edited content and replaces its original queued entry.
    pub(super) fn steer_all_queued(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.active_id.clone() else {
            return;
        };
        let directory = self.workspace_directory();
        let local_items = self.engine.local_queue(&directory, &session);
        let local_ids = local_items
            .iter()
            .map(|item| item.id.clone())
            .collect::<HashSet<_>>();
        let mut replaced: Option<String> = None;
        if let Some(edit) = self.inbox_edit.take() {
            let text = edit.input.read(cx).buffer.text().to_owned();
            if edit.session_id == session && !text.trim().is_empty() {
                let id = edit.item_id.clone();
                let local_entry = local_items.iter().find(|item| item.id == id);
                let runtime_entry = self.inbox.iter().find(|item| item.id == id).cloned();
                let (files, old_text) = if let Some(queued) = local_entry {
                    self.engine
                        .remove_queued(directory.clone(), session.clone(), id.clone());
                    (queued.files.clone(), queued.text.clone())
                } else if let Some(entry) = runtime_entry {
                    self.inbox.retain(|item| item.id != id);
                    if self.runtime_capabilities.inbox_cancel {
                        self.engine.cancel_inbox(session.clone(), id.clone());
                    }
                    (Vec::new(), entry.text)
                } else {
                    (Vec::new(), String::new())
                };
                if !old_text.is_empty() {
                    self.turn_anchors.discard_queued(&session, &old_text);
                }
                self.engine.prompt_with_behavior(
                    session.clone(),
                    text,
                    files,
                    Some(vela_engine::message_queue::FollowUpBehavior::Steer),
                );
                replaced = Some(id);
            }
        }
        if self.runtime_capabilities.inbox_steer {
            for item in self.inbox.clone() {
                if replaced.as_deref() == Some(item.id.as_str()) {
                    continue;
                }
                if item.session_id != session {
                    continue;
                }
                self.inbox.retain(|entry| entry.id != item.id);
                self.turn_anchors.discard_queued(&session, &item.text);
                self.engine
                    .steer_inbox(session.clone(), item.id.clone());
            }
        }
        for item in local_items {
            if replaced.as_deref() == Some(item.id.as_str()) {
                continue;
            }
            if !local_ids.contains(&item.id) {
                continue;
            }
            self.turn_anchors.discard_queued(&session, &item.text);
            self.engine
                .retry_queued(directory.clone(), session.clone(), item.id.clone());
        }
        window.focus(&self.composer_focus, cx);
        cx.notify();
    }

    pub(super) fn render_inbox(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::default();
        let Some(session) = self.active_id.clone() else {
            return div().into_any_element();
        };
        let directory = self.workspace_directory();
        let mut items = self.inbox.clone();
        items.extend(
            self.engine
                .local_queue(&directory, &session)
                .into_iter()
                .map(|item| InboxItem {
                    id: item.id,
                    session_id: session.clone(),
                    text: item.text,
                    attachment_count: item.files.len(),
                    kind: "local-recovery".into(),
                    delivery: "queue".into(),
                }),
        );
        if items.is_empty() {
            return div().into_any_element();
        }
        let count = items.len();
        let multi = count > 1;
        let editing_id = self
            .inbox_edit
            .as_ref()
            .filter(|edit| {
                edit.session_id == session
                    && items.iter().any(|item| item.id == edit.item_id)
            })
            .map(|edit| edit.item_id.clone());
        let expanded = !multi || self.inbox_expanded || editing_id.is_some();

        let mut card = div()
            .id("queued-message-list")
            .debug_selector(|| "queued-message-list".into())
            .role(gpui::Role::List)
            .aria_label("Queued messages")
            .w_full()
            .flex_shrink_0()
            .rounded(px(12.))
            .border_1()
            .border_color(theme.border)
            .bg(theme.compose)
            .overflow_hidden()
            .flex()
            .flex_col();

        if multi {
            let chevron = if expanded {
                "chevron-down"
            } else {
                "chevron-up"
            };
            card = card.child(
                div()
                    .id("queue-toggle")
                    .debug_selector(|| "queue-toggle".into())
                    .role(gpui::Role::Button)
                    .aria_label(SharedString::from(format!(
                        "{count} queued messages, {}",
                        if expanded { "expanded" } else { "collapsed" }
                    )))
                    .aria_expanded(expanded)
                    .w_full()
                    .h(px(38.))
                    .px(px(12.))
                    .flex()
                    .items_center()
                    .gap(px(9.))
                    .cursor_pointer()
                    .hover(|style| style.bg(theme.panel.opacity(0.6)))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(|app, _, _, cx| {
                        app.inbox_expanded = !app.inbox_expanded;
                        cx.notify();
                    }))
                    .child(glyph("speech-bubble", 16., theme.dim))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(12.5))
                            .line_height(px(16.))
                            .text_color(theme.text)
                            .child(SharedString::from(format!("{count} queued messages"))),
                    )
                    .child(glyph(chevron, 14., theme.faint)),
            );
        }

        if expanded {
            let mut rows = div()
                .id("queue-rows")
                .w_full()
                .flex()
                .flex_col()
                .when(multi, |rows| rows.max_h(px(220.)).overflow_y_scroll());
            for item in &items {
                let local_recovery = item.kind == "local-recovery";
                let is_editing = editing_id.as_deref() == Some(item.id.as_str());
                let mut row = div()
                    .id(SharedString::from(format!("queue-row-{}", item.id)))
                    .debug_selector({
                        let selector = format!("queue-row-{}", item.id);
                        move || selector.clone()
                    })
                    .w_full()
                    .flex_shrink_0()
                    .when(multi, |row| {
                        row.border_t_1().border_color(theme.border)
                    })
                    .px(px(12.))
                    .py(px(if multi { 7. } else { 9. }))
                    .flex()
                    .items_center()
                    .gap(px(4.));
                if !multi {
                    row = row.child(glyph("speech-bubble", 16., theme.dim));
                }
                if is_editing {
                    let Some(edit) = self
                        .inbox_edit
                        .clone()
                        .filter(|edit| edit.item_id == item.id)
                    else {
                        continue;
                    };
                    let edit_selector = format!("queue-edit-row-{}", item.id);
                    let input = edit.input.clone();
                    let input_wrapper = div()
                        .debug_selector(move || edit_selector.clone())
                        .flex_1()
                        .min_w_0()
                        .rounded(px(8.))
                        .border_1()
                        .border_color(theme.accent)
                        .bg(theme.panel)
                        .px(px(8.))
                        .py(px(6.))
                        .text_size(px(12.5))
                        .line_height(px(18.))
                        .text_color(theme.text)
                        .on_key_down(cx.listener(|app, event: &KeyDownEvent, window, cx| {
                            let key = &event.keystroke;
                            if key.key == "escape" {
                                app.cancel_inbox_edit(window, cx);
                                cx.stop_propagation();
                                return;
                            }
                            if key.key == "enter"
                                && !key.modifiers.shift
                                && (key.modifiers.platform || key.modifiers.control)
                            {
                                if app.active_id.is_some() {
                                    app.steer_all_queued(window, cx);
                                } else {
                                    app.inbox_edit = None;
                                }
                                cx.stop_propagation();
                            }
                        }))
                        .child(input);
                    row = row
                        .items_center()
                        .gap(px(2.))
                        .child(input_wrapper)
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(0.))
                                .child(action_button(
                                    format!("queue-edit-confirm-{}", item.id),
                                    "Save queued message",
                                    "check",
                                    move |app, window, cx| app.confirm_inbox_edit(window, cx),
                                    self.inbox_scroll.clone(),
                                    cx,
                                ))
                                .child(action_button(
                                    format!("queue-edit-cancel-{}", item.id),
                                    "Cancel editing queued message",
                                    "close",
                                    move |app, window, cx| app.cancel_inbox_edit(window, cx),
                                    self.inbox_scroll.clone(),
                                    cx,
                                )),
                        );
                    rows = rows.child(row);
                    continue;
                }
                row = row.child(
                    div()
                        .id(SharedString::from(format!("queue-preview-{}", item.id)))
                        .debug_selector({
                            let selector = format!("queue-preview-{}", item.id);
                            move || selector.clone()
                        })
                        .role(gpui::Role::Label)
                        .aria_label(SharedString::from(preview_label(item)))
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(px(12.5))
                        .line_height(px(16.))
                        .text_color(theme.text)
                        .child(preview(item, theme)),
                );
                if local_recovery || self.runtime_capabilities.inbox_cancel {
                    let edit = item.clone();
                    row = row.child(action_button(
                        format!("queue-edit-{}", item.id),
                        "Edit queued message",
                        "edit",
                        move |app, window, cx| app.start_inbox_edit(edit.clone(), window, cx),
                        self.inbox_scroll.clone(),
                        cx,
                    ));
                }
                if local_recovery || self.runtime_capabilities.inbox_cancel {
                    let remove = item.clone();
                    row = row.child(action_button(
                        format!("queue-remove-{}", item.id),
                        "Remove queued message",
                        "trash",
                        move |app, _, cx| {
                            app.discard_inbox_item(&remove);
                            cx.notify();
                        },
                        self.inbox_scroll.clone(),
                        cx,
                    ));
                }
                if local_recovery || self.runtime_capabilities.inbox_steer {
                    let steer = item.clone();
                    row = row.child(action_button(
                        format!("queue-steer-{}", item.id),
                        "Send queued message now",
                        "arrow-up",
                        move |app, _, cx| {
                            if steer.kind == "local-recovery" {
                                app.engine.retry_queued(
                                    app.workspace_directory(),
                                    steer.session_id.clone(),
                                    steer.id.clone(),
                                );
                            } else {
                                // Source removes a runtime chip optimistically before
                                // awaiting steer; a failed steer refreshes it back.
                                app.inbox.retain(|entry| entry.id != steer.id);
                                if app
                                    .inbox_edit
                                    .as_ref()
                                    .is_some_and(|edit| edit.item_id == steer.id)
                                {
                                    app.inbox_edit = None;
                                }
                                app.turn_anchors
                                    .discard_queued(&steer.session_id, &steer.text);
                                app.engine
                                    .steer_inbox(steer.session_id.clone(), steer.id.clone());
                            }
                            cx.notify();
                        },
                        self.inbox_scroll.clone(),
                        cx,
                    ));
                }
                rows = rows.child(row);
            }
            card = card.child(crate::scroll::AutoScroll::new(
                self.inbox_scroll.clone(),
                move |scroll, gutter| {
                    rows.track_scroll(&scroll)
                        .scrollbar_width(gutter)
                        .into_any_element()
                },
            ));
        }

        div()
            .w_full()
            .flex_shrink_0()
            .pb(px(2.))
            .child(card)
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn queue_preview_is_a_first_line_with_bounded_unicode_text() {
        assert_eq!(first_line(""), "");
        assert_eq!(first_line("first\nsecond"), "first...");
        assert_eq!(first_line("first\n"), "first...");
        assert_eq!(
            first_line(&"🌍".repeat(101)),
            format!("{}...", "🌍".repeat(50))
        );
        assert_eq!(
            first_line(&format!("{}🌍", "a".repeat(99))),
            format!("{}�...", "a".repeat(99))
        );
    }
}
