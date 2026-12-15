//! Explorer creation retains the requesting workspace through asynchronous I/O.
use super::*;
use vela_engine::files::CreateEntryRequest;

pub(super) struct CreateForm {
    pub(super) workspace: String,
    pub(super) session: String,
    pub(super) parent: String,
    pub(super) is_dir: bool,
    pub(super) request: Option<u64>,
    pub(super) error: Option<String>,
    pub(super) rename_from: Option<String>,
    pub(super) waiting: bool,
}
impl VelaApp {
    pub(super) fn start_create_entry(
        &mut self,
        workspace: String,
        parent: String,
        is_dir: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.workspace_directory() != workspace {
            return;
        }
        let Some(session) = self.active_id.clone() else {
            return;
        };
        self.file_trees.entry(workspace.clone()).or_default().show();
        if !parent.is_empty() {
            self.expanded.insert(parent.clone());
            self.request_directory(parent.clone());
        }
        self.pending_create = Some(CreateForm {
            workspace,
            session,
            parent,
            is_dir,
            request: None,
            error: None,
            rename_from: None,
            waiting: false,
        });
        self.focus_entry_name(
            if is_dir {
                "untitled folder"
            } else {
                "untitled.txt"
            },
            window,
            cx,
        );
    }

    pub(super) fn start_rename_entry(
        &mut self,
        workspace: String,
        rel: String,
        is_dir: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if rel.is_empty() || self.workspace_directory() != workspace {
            return;
        }
        let Some(session) = self.active_id.clone() else {
            return;
        };
        let (parent, name) = rel.rsplit_once('/').unwrap_or(("", &rel));
        let initial = name.to_owned();
        self.pending_create = Some(CreateForm {
            workspace,
            session,
            parent: parent.to_owned(),
            is_dir,
            request: None,
            error: None,
            rename_from: Some(rel),
            waiting: false,
        });
        self.focus_entry_name(&initial, window, cx);
    }

    fn focus_entry_name(&mut self, initial: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.entry_name.update(cx, |input, cx| {
            input.set_text(initial.to_owned(), cx);
            input.buffer.select_all();
        });
        let focus = self.entry_name.focus_handle(cx);
        if self.create_blur.is_none() {
            self.create_blur =
                Some(cx.on_blur(&focus, window, |app, _, cx| app.commit_create_entry(cx)));
        }
        window.focus(&focus, cx);
        cx.notify();
    }

    fn commit_create_entry(&mut self, cx: &mut Context<Self>) {
        let Some(form) = &self.pending_create else {
            return;
        };
        if form.request.is_some() {
            return;
        }
        if form.workspace != self.workspace_directory()
            || self.active_id.as_deref() != Some(form.session.as_str())
        {
            self.pending_create = None;
            cx.notify();
            return;
        }
        let name = self.entry_name.read(cx).buffer.text().trim().to_owned();
        if name.is_empty() {
            self.pending_create = None;
            cx.notify();
            return;
        }
        if name.contains('/')
            || name.contains('\\')
            || name.contains('\0')
            || name == "."
            || name == ".."
        {
            self.pending_create.as_mut().unwrap().error = Some("Invalid name".into());
            cx.notify();
            return;
        }
        if let Some(rel) = form.rename_from.clone() {
            self.file_request += 1;
            let request = vela_engine::files::RenameEntryRequest {
                id: self.file_request,
                target_parent: None,
                session: form.session.clone(),
                workspace: form.workspace.clone(),
                rel,
                name,
            };
            let form = self.pending_create.as_mut().unwrap();
            form.request = Some(request.id);
            form.waiting = true;
            form.error = None;
            self.rename_waiting.insert(request.id, request);
            self.pump_entry_renames(cx);
            cx.notify();
            return;
        }
        self.file_request += 1;
        let request = CreateEntryRequest {
            id: self.file_request,
            session: form.session.clone(),
            workspace: form.workspace.clone(),
            parent: form.parent.clone(),
            name,
            is_dir: form.is_dir,
        };
        self.pending_create.as_mut().unwrap().request = Some(request.id);
        self.create_requests.insert(request.id, request.clone());
        self.engine.create_entry(request);
        cx.notify();
    }

    pub(super) fn finish_create_entry(
        &mut self,
        request: CreateEntryRequest,
        rel: Option<String>,
        error: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if self.create_requests.remove(&request.id).is_none() {
            return;
        }
        let owns_form = self
            .pending_create
            .as_ref()
            .is_some_and(|form| form.request == Some(request.id));
        if let Some(error) = error {
            if owns_form {
                let form = self.pending_create.as_mut().unwrap();
                form.request = None;
                form.error = Some(error.clone());
            }
            self.toasts
                .update(cx, |toasts, cx| toasts.push(error, true, cx));
        } else {
            if owns_form {
                self.pending_create = None;
            }
            if self.workspace_directory() == request.workspace {
                self.request_directory(request.parent);
                if let Some(rel) = rel {
                    if let Some(scope) = self.document_scopes.get(&request.session)
                        && let Some(review) = self.change_reviews.get(scope)
                    {
                        review.update(cx, |view, cx| view.unhide(&rel, cx));
                    }
                    if request.is_dir {
                        self.expanded.insert(rel.clone());
                        self.request_directory(rel);
                    } else if owns_form
                        && self.explorer_menu.is_none()
                        && self.active_id.as_deref() == Some(request.session.as_str())
                        && self.sidebar_tab == SidebarTab::Files
                        && !self.settings_open
                    {
                        self.created_files_to_open.push(DocumentKey::in_workspace(
                            self.document_workspace(),
                            request.workspace,
                            rel,
                        ));
                    }
                }
            }
        }
        cx.notify();
    }

    /// Return keyboard focus to the tree after canceling the row. The tree
    /// owns explorer navigation; the composer is only a fallback before the
    /// workspace's focus handle exists.
    fn focus_explorer_after_entry(&self, window: &mut Window, cx: &mut Context<Self>) {
        let focus = self
            .file_trees
            .get(&self.workspace_directory())
            .and_then(|tree| tree.focus_handle());
        window.focus(focus.as_ref().unwrap_or(&self.composer_focus), cx);
    }

    pub(super) fn render_create_name(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let form = self.pending_create.as_ref()?;
        if form.workspace != self.workspace_directory() {
            return None;
        }
        let theme = Theme::default();
        // One indent level per parent segment, exactly like the tree rows. A
        // root create aligns with the workspace's children; a create inside
        // `css/` aligns with `css`'s children. The parent path is conveyed by
        // that position, so the row never restates it as text.
        let depth = if form.parent.is_empty() {
            0
        } else {
            form.parent.split('/').count()
        };
        let indent = px(depth as f32 * super::explorer::EXPLORER_INDENT);
        let typed = self.entry_name.read(cx).buffer.text().to_owned();
        let renaming = form.rename_from.is_some();
        // Reference `TreeNameInput`: the glyph tracks the typed name for files
        // and the row keeps the directory chevron for folders.
        let leading: AnyElement = if form.is_dir {
            div()
                .size(px(16.))
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_center()
                .font_family("codicon")
                .text_size(px(16.))
                .line_height(px(16.))
                .text_color(theme.faint)
                .child(icon("eab6"))
                .into_any_element()
        } else {
            div()
                .size(px(super::explorer::EXPLORER_DISCLOSURE_SIZE))
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_center()
                .child(crate::tree_icons::glyph(if typed.is_empty() {
                    "untitled.txt"
                } else {
                    typed.as_str()
                }))
                .into_any_element()
        };
        let row = div()
            .id("explorer-create-row")
            .debug_selector(|| "explorer-create-row".into())
            .role(Role::Group)
            .aria_label(if renaming { "Rename entry" } else { "New entry" })
            .ml(indent)
            .h(px(super::explorer::EXPLORER_ROW_HEIGHT))
            .pl(px(super::explorer::EXPLORER_ROW_PADDING_LEFT))
            .pr(px(super::explorer::EXPLORER_ROW_PADDING_RIGHT))
            .flex()
            .items_center()
            .gap(px(super::explorer::EXPLORER_ROW_GAP))
            .child(leading)
            .child(
                // The field fills this 20px band while leaving the row's
                // vertical breathing room intact, so the placeholder line box
                // is never clipped. The only focus affordance is the accent
                // underline: this row is a tree row, not a bordered dialog.
                div()
                    .flex_1()
                    .min_w_0()
                    .h(px(20.))
                    .flex()
                    .items_center()
                    .border_b_1()
                    .border_color(theme.accent)
                    .child(self.entry_name.clone()),
            )
            .when(form.request.is_some(), |row| {
                let status = if form.waiting {
                    "Waiting for file operations…"
                } else if renaming {
                    "Renaming…"
                } else {
                    "Creating…"
                };
                row.child(
                    div()
                        .id("entry-create-progress")
                        .debug_selector(|| "entry-create-progress".into())
                        .role(Role::Label)
                        .aria_label(if form.rename_from.is_some() {
                            "Renaming entry"
                        } else {
                            "Creating entry"
                        })
                        .flex_shrink_0()
                        .max_w(px(140.))
                        .truncate()
                        .text_size(px(10.5))
                        .line_height(px(14.))
                        .text_color(theme.faint)
                        .child(status),
                )
            });
        let mut column = div()
            .id("explorer-create")
            .debug_selector(|| "explorer-create".into())
            .flex_shrink_0()
            .w_full()
            .px(px(6.))
            .flex()
            .flex_col()
            .on_key_down(cx.listener(|app, event: &KeyDownEvent, window, cx| {
                match event.keystroke.key.as_str() {
                    "enter" => app.commit_create_entry(cx),
                    "escape" => {
                        app.pending_create = None;
                        app.focus_explorer_after_entry(window, cx);
                        cx.notify();
                    }
                    _ => return,
                }
                cx.stop_propagation();
            }))
            .child(row);
        if let Some(error) = form.error.clone() {
            // The single red line sits under the row at the input's inset and
            // adds nothing beyond its own line height.
            column = column.child(
                div()
                    .id("entry-create-error")
                    .debug_selector(|| "entry-create-error".into())
                    .role(Role::Label)
                    .aria_label(error.clone())
                    .ml(indent)
                    .pl(px(27.))
                    .pr(px(8.))
                    .h(px(14.))
                    .flex()
                    .items_center()
                    .truncate()
                    .text_size(px(11.))
                    .line_height(px(14.))
                    .text_color(theme.red)
                    .child(error),
            );
        }
        Some(column.into_any_element())
    }
}

pub(super) fn create_action(
    workspace: String,
    parent: String,
    is_dir: bool,
    owner: gpui::WeakEntity<VelaApp>,
    group: &str,
    right: f32,
) -> AnyElement {
    let theme = Theme::default();
    let hover_group = group.to_owned();
    let selector = format!(
        "create-{}-{parent}",
        if is_dir { "folder" } else { "file" }
    );
    let button = div()
        .id(SharedString::from(selector.clone()))
        .debug_selector({
            let selector = selector.clone();
            move || selector.clone()
        })
        .role(Role::Button)
        .aria_label(if is_dir { "New Folder" } else { "New File" })
        .tab_index(0)
        .px(px(3.))
        .font_family("codicon")
        .text_size(px(14.))
        .text_color(theme.faint)
        .cursor_pointer()
        .hover(|style| style.text_color(theme.text))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(move |_, window, cx| {
            cx.stop_propagation();
            let _ = owner.update(cx, |app, cx| {
                app.start_create_entry(workspace.clone(), parent.clone(), is_dir, window, cx)
            });
        })
        .child(icon(if is_dir { "ea80" } else { "ea7f" }));
    div()
        .absolute()
        .right(px(right))
        .top(px(1.))
        .bottom(px(1.))
        .flex()
        .items_center()
        .opacity(0.)
        .group_hover(hover_group, |style| style.opacity(1.))
        .child(button)
        .into_any_element()
}
