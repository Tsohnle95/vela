use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

const SETTINGS_VERSION: u32 = 3;

/// A tangent shares the parent runtime session for context. Recovery may
/// remove only a verified sequence of side turns after the last main message.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TangentBoundary {
    /// Owning runtime session. Duplicated from the map key so a boundary read
    /// on its own still names its session.
    #[serde(default)]
    pub session_id: String,
    /// Ordered fingerprints of the submitted side prompts. Never store their text.
    #[serde(default)]
    pub prompt_hashes: Vec<String>,
    /// Last main message to KEEP. Never pass this ID to inclusive revert.
    #[serde(default)]
    pub boundary_message_id: String,
    /// Wall-clock millis at Begin. A boundary older than the running engine was
    /// written by a previous process and therefore needs recovery on next open.
    #[serde(default)]
    pub started_at: i64,
    /// Revert policy: `false` keeps the tangent's file edits. A tangent is for
    /// questions, so ending one must never silently discard the working tree.
    #[serde(default)]
    pub files: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Settings {
    #[serde(default)]
    pub schema_version: u32,
    #[serde(default)]
    pub last_session: Option<String>,
    #[serde(default)]
    pub recent_sessions: Vec<String>,
    #[serde(default)]
    pub pinned_sessions: BTreeSet<String>,
    /// Sessions archived from the sidebar. Archived conversations stay intact
    /// on disk and can still be opened by id.
    #[serde(default)]
    pub archived_sessions: BTreeSet<String>,
    /// One-time marker: Source keeps pins only in renderer localStorage, so a
    /// completed scan must never be repeated or it would resurrect native
    /// unpins on the next launch.
    #[serde(default)]
    pub legacy_pins_imported: bool,
    #[serde(default = "default_warm_sessions")]
    pub warm_sessions: usize,
    #[serde(default = "default_warm_bytes")]
    pub warm_bytes: usize,
    #[serde(default)]
    pub appearance: String,
    #[serde(default = "default_shell")]
    pub shell: String,
    #[serde(default = "default_experimental_art")]
    pub experimental_art: bool,
    #[serde(default)]
    pub auto_approve_tools: bool,
    /// Active agent harness (`opencode` or `deepseek`). The engine owns the
    /// snapshot and the selection gates which runtime connects; it defaults to
    /// OpenCode.
    #[serde(default = "default_harness")]
    pub harness: String,
    #[serde(default)]
    pub last_workspace: Option<String>,
    #[serde(default)]
    pub workspaces: Vec<crate::migration::WorkspaceBookmark>,
    /// Projects the user removed locally. Legacy import must not resurrect
    /// them on the next launch.
    #[serde(default)]
    pub removed_workspaces: std::collections::BTreeSet<String>,
    #[serde(default)]
    pub workspace_locations: Vec<crate::migration::WorkspaceLocation>,
    #[serde(default)]
    pub favorite_models: BTreeSet<String>,
    #[serde(default)]
    pub hidden_models: BTreeSet<String>,
    #[serde(default)]
    pub hidden_providers: BTreeSet<String>,
    #[serde(default)]
    pub follow_up_behavior: crate::message_queue::FollowUpBehavior,
    /// Source keeps the agent panel's GUI/TUI choice in renderer localStorage
    /// per session. Native settings persist the same session-keyed choice.
    #[serde(default)]
    pub agent_panel_modes: std::collections::BTreeMap<String, String>,
    /// Source persists its per-session post-compaction context estimate in
    /// renderer localStorage. Native settings own the same session-keyed map.
    #[serde(default)]
    pub compaction_baselines: std::collections::BTreeMap<String, i64>,
    /// Tangent conversations that have not been ended yet, keyed by runtime
    /// session. They share the atomic settings document with the other
    /// session-keyed runtime state instead of introducing a second file format.
    #[serde(default)]
    pub tangents: std::collections::BTreeMap<String, TangentBoundary>,
}

fn default_shell() -> String {
    "default".into()
}

fn default_harness() -> String {
    crate::harness::Harness::default().id().into()
}

fn default_experimental_art() -> bool {
    true
}

fn default_warm_sessions() -> usize {
    6
}

fn default_warm_bytes() -> usize {
    96 * 1024 * 1024
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            schema_version: SETTINGS_VERSION,
            last_session: None,
            recent_sessions: Vec::new(),
            pinned_sessions: BTreeSet::new(),
            archived_sessions: BTreeSet::new(),
            legacy_pins_imported: false,
            warm_sessions: default_warm_sessions(),
            warm_bytes: default_warm_bytes(),
            appearance: "daybreak".into(),
            shell: default_shell(),
            experimental_art: true,
            auto_approve_tools: false,
            harness: default_harness(),
            last_workspace: None,
            workspaces: Vec::new(),
            removed_workspaces: BTreeSet::new(),
            workspace_locations: Vec::new(),
            favorite_models: BTreeSet::new(),
            hidden_models: BTreeSet::new(),
            hidden_providers: BTreeSet::new(),
            follow_up_behavior: Default::default(),
            agent_panel_modes: Default::default(),
            compaction_baselines: Default::default(),
            tangents: Default::default(),
        }
    }
}

pub fn default_data_dir() -> Option<PathBuf> {
    if let Some(directory) = std::env::var_os("VELA_DATA_DIR") {
        return Some(PathBuf::from(directory));
    }
    dirs::data_dir().map(|base| base.join("vela-native"))
}

fn settings_path(directory: Option<&Path>) -> Option<PathBuf> {
    // `None` means the caller has no profile. Do not fall back to the user's
    // real data directory: test engines and embedded callers use `None` and
    // must not read or write the production profile.
    directory.map(|dir| dir.join("settings.json"))
}

impl Settings {
    /// Typed runtime tag for the persisted harness selection. `harness` keeps
    /// its string form because it is the on-disk contract; every consumer that
    /// needs to reason about the runtime reads this instead.
    pub fn active_runtime(&self) -> vela_core::runtime::RuntimeId {
        crate::harness::Harness::from_id(&self.harness).unwrap_or_default()
    }

    /// Clamp persisted values that would otherwise disable the warm cache or
    /// overflow the recent-session list. Shared by load and engine handoff so
    /// an in-memory update and the next launch behave identically.
    pub fn normalized(mut self) -> Self {
        if self.schema_version > SETTINGS_VERSION {
            return Self::default();
        }
        // Unknown legacy appearance ids fall back to Daybreak through
        // `appearance::profile`, so they need no separate migration table.
        if self.schema_version < 3 || self.shell == "classic" {
            self.shell = "default".into();
        }
        if !vela_core::appearance::profiles()
            .iter()
            .any(|profile| profile.id == self.appearance)
        {
            self.appearance = "daybreak".into();
        }
        if crate::harness::Harness::from_id(&self.harness).is_none() {
            self.harness = default_harness();
        }
        self.schema_version = SETTINGS_VERSION;
        if self.warm_sessions == 0 {
            self.warm_sessions = default_warm_sessions();
        }
        if self.warm_bytes < 8 * 1024 * 1024 {
            self.warm_bytes = default_warm_bytes();
        }
        self.recent_sessions.truncate(64);
        let mut seen = std::collections::HashSet::new();
        self.workspace_locations
            .retain(|location| seen.insert(location.directory.clone()));
        if self.workspace_locations.len() > 512 {
            self.workspace_locations
                .drain(..self.workspace_locations.len() - 512);
        }
        // Legacy markers and empty previews cannot prove ownership of any messages.
        self.tangents
            .retain(|id, boundary| !id.is_empty() && !boundary.boundary_message_id.is_empty()
                && !boundary.prompt_hashes.is_empty());
        for (id, boundary) in &mut self.tangents {
            boundary.session_id.clone_from(id);
        }
        self
    }

    /// Load settings without ever rewriting an unreadable or newer file. A
    /// corrupt file falls back to defaults; the next explicit save repairs it.
    pub fn load(directory: Option<&Path>) -> Self {
        let Some(path) = settings_path(directory) else {
            return Self::default();
        };
        let Ok(text) = fs::read_to_string(path) else {
            return Self::default();
        };
        let Ok(settings) = serde_json::from_str::<Self>(&text) else {
            return Self::default();
        };
        settings.normalized()
    }

    pub fn save(&self, directory: Option<&Path>) -> io::Result<PathBuf> {
        let Some(path) = settings_path(directory) else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "no application data directory",
            ));
        };
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut value = self.clone();
        value.schema_version = SETTINGS_VERSION;
        value.recent_sessions.truncate(64);
        let bytes = serde_json::to_vec_pretty(&value)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        let temporary = path.with_extension("json.tmp");
        fs::write(&temporary, bytes)?;
        // Atomic replace: a crash leaves either the old file or the new one,
        // never a truncated settings document.
        fs::rename(&temporary, &path)?;
        Ok(path)
    }

    pub fn record_session(&mut self, id: &str) {
        self.recent_sessions.retain(|existing| existing != id);
        self.recent_sessions.insert(0, id.to_string());
        self.recent_sessions.truncate(64);
        self.last_session = Some(id.to_string());
    }
}

/// Quiet window a burst of settings requests is folded into.
const SETTINGS_SAVE_QUIET: Duration = Duration::from_millis(250);
/// Upper bound on that window so a steadily busy caller still persists.
const SETTINGS_SAVE_MAX_WAIT: Duration = Duration::from_secs(2);

/// One persisted snapshot and whether the change needs a completion event.
enum SettingsRequest {
    /// Recency bookkeeping from a session switch; nothing in the UI derives
    /// state from the completion, so a write is enough.
    Coalesced(Settings),
    /// A user-facing preference change. The engine reports completion so the UI
    /// can rebuild anything that depends on the saved snapshot.
    Applied(Settings),
}

impl SettingsRequest {
    fn take(self) -> (Settings, bool) {
        match self {
            Self::Coalesced(settings) => (settings, false),
            Self::Applied(settings) => (settings, true),
        }
    }
}

/// Background settings writer.
///
/// Session switches record the active session in settings. Saving that on the
/// GPUI thread meant a JSON encode, `create_dir_all`, write and rename per
/// switch. The engine keeps the authoritative copy in memory; this writer folds
/// a burst of requests into one atomic background replace. Cancelling the
/// engine flushes the newest queued snapshot, so shutdown and tests never lose
/// the last switch.
pub struct SettingsWriter {
    requests: mpsc::UnboundedSender<SettingsRequest>,
    /// Watch channel rather than a one-shot notification: quit and tests may
    /// both await the flush, and every waiter must observe it.
    flushed: watch::Sender<bool>,
}

impl SettingsWriter {
    /// `on_saved` receives a save error for each write performed on behalf of
    /// an [`SettingsRequest::Applied`] change; it never runs on the caller.
    pub fn spawn(
        runtime: &tokio::runtime::Handle,
        directory: Option<PathBuf>,
        cancel: CancellationToken,
        on_saved: impl Fn(Option<String>) + Send + Sync + 'static,
    ) -> Self {
        let (requests, receiver) = mpsc::unbounded_channel();
        let (flushed, _) = watch::channel(false);
        runtime.spawn(settings_writer_loop(
            directory,
            cancel,
            receiver,
            flushed.clone(),
            Arc::new(on_saved),
        ));
        Self { requests, flushed }
    }

    /// Queue a snapshot without a completion event. Never blocks and never
    /// touches the filesystem on the calling thread.
    pub fn queue(&self, settings: Settings) {
        let _ = self.requests.send(SettingsRequest::Coalesced(settings));
    }

    /// Queue a preference change that reports completion after its write.
    pub fn apply(&self, settings: Settings) {
        let _ = self.requests.send(SettingsRequest::Applied(settings));
    }

    /// Resolves once the writer has flushed and stopped after cancellation.
    pub async fn flushed(&self) {
        let mut flushed = self.flushed.subscribe();
        if *flushed.borrow() {
            return;
        }
        // `changed` also resolves when a later waiter sent the value before
        // this receiver subscribed; that race returns `borrow() == true`.
        let _ = flushed.changed().await;
    }
}

async fn settings_writer_loop(
    directory: Option<PathBuf>,
    cancel: CancellationToken,
    mut requests: mpsc::UnboundedReceiver<SettingsRequest>,
    flushed: watch::Sender<bool>,
    on_saved: Arc<dyn Fn(Option<String>) + Send + Sync>,
) {
    loop {
        let first = tokio::select! {
            biased;
            _ = cancel.cancelled() => None,
            request = requests.recv() => request,
        };
        let Some(first) = first else {
            break;
        };
        let (mut snapshot, mut applied) = first.take();
        // Coalesce: keep only the newest snapshot and wait for a quiet window.
        let max_wait = tokio::time::Instant::now() + SETTINGS_SAVE_MAX_WAIT;
        let mut quiet_at = tokio::time::Instant::now() + SETTINGS_SAVE_QUIET;
        let stopping = loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => break true,
                request = requests.recv() => match request {
                    Some(request) => {
                        let (settings, wants_event) = request.take();
                        snapshot = settings;
                        applied |= wants_event;
                        quiet_at =
                            (tokio::time::Instant::now() + SETTINGS_SAVE_QUIET).min(max_wait);
                    }
                    None => break true,
                },
                _ = tokio::time::sleep_until(quiet_at) => break false,
            }
        };
        save_settings(&directory, snapshot, applied.then_some(&on_saved)).await;
        if stopping {
            break;
        }
    }
    // Final flush: the snapshot held when cancellation interrupted the
    // debounce plus anything queued while it was being written.
    let mut last: Option<(Settings, bool)> = None;
    while let Ok(request) = requests.try_recv() {
        last = Some(request.take());
    }
    if let Some((settings, applied)) = last {
        save_settings(&directory, settings, applied.then_some(&on_saved)).await;
    }
    // `send_replace` also updates late subscribers when nobody is waiting.
    flushed.send_replace(true);
}

async fn save_settings(
    directory: &Option<PathBuf>,
    settings: Settings,
    on_saved: Option<&Arc<dyn Fn(Option<String>) + Send + Sync>>,
) {
    let directory = directory.clone();
    let result = tokio::task::spawn_blocking(move || settings.save(directory.as_deref())).await;
    let Some(on_saved) = on_saved else {
        return;
    };
    let error = match result {
        Ok(Ok(_)) => None,
        Ok(Err(error)) => Some(error.to_string()),
        Err(error) => Some(error.to_string()),
    };
    on_saved(error);
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use super::*;

    #[test]
    fn archived_sessions_survive_restart() {
        let temp = tempfile::tempdir().unwrap();
        let mut settings = Settings::default();
        settings.archived_sessions.insert("ses_archived".into());
        settings.save(Some(temp.path())).unwrap();
        let loaded = Settings::load(Some(temp.path()));
        assert!(loaded.archived_sessions.contains("ses_archived"));
    }

    #[test]
    fn workspace_locations_survive_restart_with_aliases_and_identity() {
        let temp = tempfile::tempdir().unwrap();
        let settings = Settings {
            workspace_locations: vec![
                crate::migration::WorkspaceLocation {
                    directory: "/old".into(),
                    device: Some(7),
                    inode: Some(11),
                    moved_to: None,
                    project_id: None,
                },
                crate::migration::WorkspaceLocation {
                    directory: "/old/root".into(),
                    device: None,
                    inode: None,
                    moved_to: Some("/new".into()),
                    project_id: None,
                },
            ],
            ..Default::default()
        };
        settings.save(Some(temp.path())).unwrap();
        let loaded = Settings::load(Some(temp.path()));
        assert_eq!(loaded.workspace_locations, settings.workspace_locations);
        let text = fs::read_to_string(temp.path().join("settings.json")).unwrap();
        assert!(text.contains("\"movedTo\": \"/new\""));
    }

    #[test]
    fn pinned_sessions_survive_restart_without_losing_unavailable_ids() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join("settings.json"), br#"{"shell":"classic"}"#).unwrap();
        let mut settings = Settings::load(Some(temp.path()));
        assert!(settings.pinned_sessions.is_empty());
        settings
            .pinned_sessions
            .extend(["session-unavailable".into(), "session-界".into()]);
        settings.save(Some(temp.path())).unwrap();
        assert_eq!(
            Settings::load(Some(temp.path())).pinned_sessions,
            settings.pinned_sessions
        );
        settings.pinned_sessions.remove("session-界");
        settings.save(Some(temp.path())).unwrap();
        assert_eq!(
            Settings::load(Some(temp.path()))
                .pinned_sessions
                .into_iter()
                .collect::<Vec<_>>(),
            ["session-unavailable"]
        );
    }

    #[test]
    fn model_preferences_survive_restart_and_older_settings_default_empty() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join("settings.json"), br#"{"shell":"classic"}"#).unwrap();
        let mut settings = Settings::load(Some(temp.path()));
        assert!(settings.favorite_models.is_empty());
        assert!(settings.hidden_models.is_empty());
        assert!(settings.hidden_providers.is_empty());
        settings.favorite_models.insert("provider::model".into());
        settings.hidden_models.insert("other::model".into());
        settings.hidden_providers.insert("hidden-provider".into());
        settings.save(Some(temp.path())).unwrap();
        let loaded = Settings::load(Some(temp.path()));
        assert_eq!(loaded.favorite_models, settings.favorite_models);
        assert_eq!(loaded.hidden_models, settings.hidden_models);
        assert_eq!(loaded.hidden_providers, settings.hidden_providers);
        assert_eq!(loaded.shell, "default");
    }

    #[test]
    fn round_trips_atomically() {
        let temp = tempfile::tempdir().unwrap();
        let mut settings = Settings::default();
        settings.record_session("ses_1");
        assert!(!settings.auto_approve_tools);
        settings.auto_approve_tools = true;
        settings
            .removed_workspaces
            .insert("/work/deleted-project".into());
        let path = settings.save(Some(temp.path())).unwrap();
        assert!(path.exists());
        let loaded = Settings::load(Some(temp.path()));
        assert_eq!(loaded.last_session.as_deref(), Some("ses_1"));
        assert!(loaded.auto_approve_tools);
        assert!(
            loaded
                .removed_workspaces
                .contains("/work/deleted-project")
        );
        assert_eq!(loaded.schema_version, SETTINGS_VERSION);
    }

    #[test]
    fn compaction_baselines_round_trip_per_session() {
        let temp = tempfile::tempdir().unwrap();
        let mut settings = Settings::load(Some(temp.path()));
        assert!(settings.compaction_baselines.is_empty());
        settings
            .compaction_baselines
            .insert("ses_one".into(), 21_000);
        settings
            .compaction_baselines
            .insert("ses_two".into(), 0);
        settings.save(Some(temp.path())).unwrap();
        let loaded = Settings::load(Some(temp.path()));
        assert_eq!(loaded.compaction_baselines, settings.compaction_baselines);
        assert_eq!(
            loaded.compaction_baselines.get("ses_one").copied(),
            Some(21_000)
        );
    }

    #[test]
    fn agent_panel_modes_round_trip_per_session() {
        let temp = tempfile::tempdir().unwrap();
        let mut settings = Settings::load(Some(temp.path()));
        assert!(settings.agent_panel_modes.is_empty());
        settings
            .agent_panel_modes
            .insert("ses_one".into(), "tui".into());
        settings
            .agent_panel_modes
            .insert("ses_two".into(), "gui".into());
        settings.save(Some(temp.path())).unwrap();
        let loaded = Settings::load(Some(temp.path()));
        assert_eq!(loaded.agent_panel_modes, settings.agent_panel_modes);
        assert_eq!(
            loaded.agent_panel_modes.get("ses_one").map(String::as_str),
            Some("tui")
        );
    }

    #[test]
    fn tangent_boundaries_round_trip_and_normalize_to_the_map_key() {
        let temp = tempfile::tempdir().unwrap();
        let mut settings = Settings::load(Some(temp.path()));
        assert!(settings.tangents.is_empty());
        settings.tangents.insert(
            "ses_one".into(),
            TangentBoundary {
                session_id: "wrong-key".into(),
                boundary_message_id: "msg_anchor".into(),
                prompt_hashes: vec!["example".into()],
                started_at: 1_700_000_000_000,
                files: false,
            },
        );
        // Unusable rows from a hand-edited or older document are dropped on
        // load rather than pinning a tangent that can never be reverted.
        settings.tangents.insert(
            "ses_legacy".into(),
            TangentBoundary {
                boundary_message_id: "msg_main".into(),
                ..Default::default()
            },
        );
        settings.tangents.insert(
            "ses_empty".into(),
            TangentBoundary::default(),
        );
        settings.save(Some(temp.path())).unwrap();
        let loaded = Settings::load(Some(temp.path()));
        assert_eq!(loaded.tangents.len(), 1);
        let boundary = loaded.tangents.get("ses_one").unwrap();
        assert_eq!(boundary.session_id, "ses_one");
        assert_eq!(boundary.boundary_message_id, "msg_anchor");
        assert_eq!(boundary.started_at, 1_700_000_000_000);
        assert!(!boundary.files);
    }

    #[test]
    fn legacy_settings_without_tangents_load_empty() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join("settings.json"), br#"{"shell":"classic"}"#).unwrap();
        assert!(Settings::load(Some(temp.path())).tangents.is_empty());
    }

    #[test]
    fn legacy_immediate_follow_up_aliases_steer() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(
            temp.path().join("settings.json"),
            br#"{"follow_up_behavior":"immediate"}"#,
        )
        .unwrap();
        assert_eq!(
            Settings::load(Some(temp.path())).follow_up_behavior,
            crate::message_queue::FollowUpBehavior::Steer
        );
    }

    #[test]
    fn shell_preference_defaults_to_default_and_round_trips() {
        let temp = tempfile::tempdir().unwrap();
        let defaults = Settings::load(Some(temp.path()));
        assert_eq!(defaults.shell, "default");
        assert_eq!(
            defaults.follow_up_behavior,
            crate::message_queue::FollowUpBehavior::Queue
        );
        let mut settings = defaults;
        settings.shell = "crisp".into();
        settings.follow_up_behavior = crate::message_queue::FollowUpBehavior::Steer;
        settings.save(Some(temp.path())).unwrap();
        assert_eq!(Settings::load(Some(temp.path())).shell, "crisp");
        assert_eq!(
            Settings::load(Some(temp.path())).follow_up_behavior,
            crate::message_queue::FollowUpBehavior::Steer
        );
    }

    #[test]
    fn active_harness_defaults_to_opencode_and_round_trips() {
        let temp = tempfile::tempdir().unwrap();
        let defaults = Settings::load(Some(temp.path()));
        assert_eq!(defaults.harness, "opencode");
        assert_eq!(defaults.harness, crate::harness::Harness::default().id());

        fs::write(
            temp.path().join("settings.json"),
            br#"{"harness":"deepseek"}"#,
        )
        .unwrap();
        assert_eq!(Settings::load(Some(temp.path())).harness, "deepseek");

        fs::write(
            temp.path().join("settings.json"),
            br#"{"harness":"an-invented-harness"}"#,
        )
        .unwrap();
        assert_eq!(Settings::load(Some(temp.path())).harness, "opencode");

        let settings = Settings {
            harness: "deepseek".into(),
            ..Default::default()
        };
        settings.save(Some(temp.path())).unwrap();
        assert_eq!(Settings::load(Some(temp.path())).harness, "deepseek");
    }

    #[test]
    fn retired_shell_falls_back_in_current_profiles() {
        let mut settings = Settings { shell: "classic".into(), ..Default::default() };
        let temp = tempfile::tempdir().unwrap();
        settings.save(Some(temp.path())).unwrap();
        assert_eq!(Settings::load(Some(temp.path())).shell, "default");
        settings.shell = "aurora".into();
        settings.save(Some(temp.path())).unwrap();
        assert_eq!(Settings::load(Some(temp.path())).shell, "aurora");
    }

    #[test]
    fn old_inherited_classic_shell_migrates_once() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(
            temp.path().join("settings.json"),
            br#"{"schema_version":2,"shell":"classic","appearance":"legacy-theme"}"#,
        )
        .unwrap();
        let loaded = Settings::load(Some(temp.path()));
        assert_eq!(loaded.shell, "default");
        assert_eq!(loaded.appearance, "daybreak");
        assert_eq!(loaded.schema_version, SETTINGS_VERSION);

        let mut settings = loaded;
        settings.shell = "crisp".into();
        settings.save(Some(temp.path())).unwrap();
        assert_eq!(Settings::load(Some(temp.path())).shell, "crisp");
    }

    #[test]
    fn a_profileless_settings_load_or_save_never_reaches_the_default_profile() {
        assert!(settings_path(None).is_none());
        assert_eq!(Settings::load(None).shell, "default");
        assert!(Settings::default().save(None).is_err());
    }

    #[test]
    fn settings_writer_folds_a_burst_and_flushes_on_cancel() {
        let temp = tempfile::tempdir().unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let cancel = CancellationToken::new();
        let writes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = writes.clone();
        let writer = SettingsWriter::spawn(
            runtime.handle(),
            Some(temp.path().to_path_buf()),
            cancel.clone(),
            move |_| {
                counted.fetch_add(1, Ordering::SeqCst);
            },
        );
        // A switch burst never waits on disk and never writes once per switch.
        for index in 0..10 {
            let mut settings = Settings::default();
            settings.record_session(&format!("ses_{index}"));
            if index % 2 == 0 {
                writer.queue(settings);
            } else {
                writer.apply(settings);
            }
        }
        cancel.cancel();
        runtime.block_on(writer.flushed());
        // Waiting again is idempotent: quit and tests may both flush.
        runtime.block_on(writer.flushed());
        assert_eq!(writes.load(Ordering::SeqCst), 1);
        let loaded = Settings::load(Some(temp.path()));
        assert_eq!(loaded.last_session.as_deref(), Some("ses_9"));
        assert_eq!(
            loaded.recent_sessions.first().map(String::as_str),
            Some("ses_9")
        );
    }

    #[test]
    fn applied_settings_requests_report_after_their_write() {
        let temp = tempfile::tempdir().unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let cancel = CancellationToken::new();
        let observed = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = observed.clone();
        let directory = temp.path().to_path_buf();
        let writer = SettingsWriter::spawn(
            runtime.handle(),
            Some(temp.path().to_path_buf()),
            cancel.clone(),
            move |error| {
                let shell = Settings::load(Some(&directory)).shell;
                seen.lock().unwrap().push((error, shell));
            },
        );
        let settings = Settings {
            shell: "crisp".into(),
            ..Default::default()
        };
        writer.apply(settings);
        cancel.cancel();
        runtime.block_on(writer.flushed());
        let observed = observed.lock().unwrap();
        assert_eq!(observed.len(), 1);
        assert!(observed[0].0.is_none());
        // The file was written before completion was reported.
        assert_eq!(observed[0].1, "crisp");
    }

    #[test]
    fn corrupt_file_falls_back_without_deleting_it() {

        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("settings.json");
        fs::write(&path, b"{not json").unwrap();
        let loaded = Settings::load(Some(temp.path()));
        assert_eq!(loaded.schema_version, SETTINGS_VERSION);
        assert!(path.exists());
    }

    #[test]
    fn future_schema_is_not_downgraded_silently() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("settings.json");
        fs::write(&path, br#"{"schema_version": 99, "warm_sessions": 3}"#).unwrap();
        let loaded = Settings::load(Some(temp.path()));
        assert_eq!(loaded.schema_version, SETTINGS_VERSION);
        assert_eq!(loaded.warm_sessions, default_warm_sessions());
    }
}
