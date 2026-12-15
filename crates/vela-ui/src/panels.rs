//! Single agent-panel activation state. The engine retains transcript/draft
//! data per session; this model owns the UI-side selection, composer and scroll
//! snapshot so switching sessions does not reset them.
use std::sync::Arc;

use gpui::ListOffset;
use vela_core::event::{PermissionRequest, TodoItem};
use vela_core::session::{SessionPhase, SessionUsage};
use vela_core::transcript::Block;
#[cfg(test)]
use vela_core::transcript::BlockKind;
use vela_opencode::{FormRequest, ModelInfo};

#[derive(Clone)]
pub struct PanelState {
    pub session: String,
    pub title: String,
    pub composer: String,
    pub blocks: Arc<Vec<Block>>,
    pub transcript_revision: u64,
    pub markdown: Arc<vela_core::markdown::PreparedMarkdown>,
    pub phase: SessionPhase,
    pub permissions: Vec<PermissionRequest>,
    pub todos: Vec<TodoItem>,
    pub forms: Vec<FormRequest>,
    pub usage: Option<SessionUsage>,
    pub selected_model: Option<ModelInfo>,
    pub selected_agent: Option<String>,
    pub scroll: ListOffset,
    pub stick: bool,
}

impl PanelState {
    pub fn new(session: impl Into<String>, title: impl Into<String>) -> Self {
        Self {
            session: session.into(),
            title: title.into(),
            composer: String::new(),
            blocks: Arc::new(Vec::new()),
            transcript_revision: u64::MAX,
            markdown: Arc::new(vela_core::markdown::PreparedMarkdown::default()),
            phase: SessionPhase::Idle,
            permissions: Vec::new(),
            todos: Vec::new(),
            forms: Vec::new(),
            usage: None,
            selected_model: None,
            selected_agent: None,
            scroll: ListOffset {
                item_ix: 0,
                offset_in_item: gpui::px(0.),
            },
            stick: true,
        }
    }
}

/// The single agent panel. Opening a different session replaces the current
/// one; there is no multi-panel grid or add path.
#[derive(Default)]
pub struct Panels {
    state: Option<PanelState>,
}

impl Panels {
    pub fn len(&self) -> usize {
        usize::from(self.state.is_some())
    }
    pub fn is_empty(&self) -> bool {
        self.state.is_none()
    }
    pub fn active(&self) -> Option<&PanelState> {
        self.state.as_ref()
    }
    pub fn entries(&self) -> &[PanelState] {
        self.state.as_slice()
    }
    pub fn contains(&self, session: &str) -> bool {
        self.state
            .as_ref()
            .is_some_and(|state| state.session == session)
    }

    /// Show the session in the single panel. Returns `true` when the panel now
    /// shows a different session; focusing the visible session returns `false`.
    pub fn open(&mut self, state: PanelState) -> Result<bool, &'static str> {
        if self.contains(&state.session) {
            return Ok(false);
        }
        self.state = Some(state);
        Ok(true)
    }
    /// Drill-down uses the same single slot: the visible session is focused,
    /// a different one replaces it in place.
    pub fn replace_active(&mut self, state: PanelState) -> Result<bool, &'static str> {
        self.open(state)
    }
    pub fn activate(&mut self, session: &str) -> bool {
        self.contains(session)
    }
    pub fn save(&mut self, state: PanelState) {
        if self.contains(&state.session) {
            self.state = Some(state);
        }
    }
    pub fn close(&mut self, session: &str) -> Option<PanelState> {
        if !self.contains(session) {
            return None;
        }
        self.state.take()
    }
    pub fn replace_title(&mut self, session: &str, title: impl Into<String>) {
        if let Some(state) = self.state.as_mut()
            && state.session == session
        {
            state.title = title.into();
        }
    }
    pub fn update(&mut self, session: &str, update: impl FnOnce(&mut PanelState)) {
        if let Some(state) = self.state.as_mut()
            && state.session == session
        {
            update(state);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opening_a_session_replaces_the_single_panel() {
        let mut panels = Panels::default();
        assert!(panels.open(PanelState::new("a", "A")).unwrap());
        assert_eq!(panels.len(), 1);
        assert!(!panels.open(PanelState::new("a", "A again")).unwrap());
        assert_eq!(panels.active().unwrap().title, "A");
        assert!(panels.open(PanelState::new("b", "B")).unwrap());
        assert_eq!(panels.len(), 1);
        assert_eq!(panels.active().unwrap().session, "b");
        assert!(!panels.contains("a"));
    }

    #[test]
    fn replace_active_swaps_the_visible_session_and_refocuses_duplicates() {
        let mut panels = Panels::default();
        panels.open(PanelState::new("parent", "Parent")).unwrap();
        assert!(
            panels
                .replace_active(PanelState::new("child", "Child"))
                .unwrap()
        );
        assert_eq!(panels.len(), 1);
        assert_eq!(panels.active().unwrap().session, "child");
        assert!(
            !panels
                .replace_active(PanelState::new("child", "Child again"))
                .unwrap()
        );
        assert_eq!(panels.active().unwrap().title, "Child");
    }

    #[test]
    fn saving_and_closing_keep_composer_state_without_a_conversation() {
        let mut panels = Panels::default();
        panels.open(PanelState::new("s", "S")).unwrap();
        let mut state = panels.active().unwrap().clone();
        state.composer = "retained draft".into();
        state.stick = false;
        panels.save(state);
        assert_eq!(panels.active().unwrap().composer, "retained draft");
        assert!(!panels.active().unwrap().stick);
        let removed = panels.close("s").unwrap();
        assert_eq!(removed.session, "s");
        assert!(panels.is_empty());
        assert!(panels.active().is_none());
        assert!(panels.close("s").is_none());
    }

    fn block(kind: BlockKind, text: &str) -> Block {
        Block {
            id: text.into(),
            message_id: text.into(),
            part_id: text.into(),
            kind,
            text: text.into(),
            detail: "".into(),
            output: "".into(),
            status: vela_core::transcript::ToolStatus::None,
            streaming: false,
            agent: None,
            model: None,
            created_at: 0,
            completed_at: None,
            child_session_id: None,
            files: Vec::new(),
            sub_calls: Vec::new(),
            attachments: Vec::new(),
            progress: Arc::from(""),
            interrupted: false,
        }
    }

    #[test]
    fn shared_conversation_keeps_every_panel_block_with_source_indexes() {
        let blocks = vec![
            block(BlockKind::User, "first"),
            block(BlockKind::Assistant, "second"),
            block(BlockKind::Tool, "third"),
        ];
        let conversation = vela_core::conversation::project(&blocks);
        let rows = conversation.nodes;
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].block.text.as_ref(), "first");
        assert_eq!(rows[1].block.text.as_ref(), "second");
        assert_eq!(rows[1].block.kind, BlockKind::Assistant);
        assert_eq!(rows[2].block.text.as_ref(), "third");
        assert_eq!(
            rows.iter()
                .map(|node| node.source_index)
                .collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
        assert!(vela_core::conversation::project(&[]).nodes.is_empty());
    }
}
