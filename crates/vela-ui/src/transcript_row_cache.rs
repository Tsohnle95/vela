//! Native view boundaries for settled rows and independent delegated agents.
//!
//! GPUI remains the height authority: an entry first renders without caching,
//! then reuses only a height measured by the owning native list. Measurements
//! are captured before entering its render callback, which holds a list borrow.
use super::*;

/// A 1,000-message transcript projects thousands of rows, so a smaller cap
/// guarantees a cold rebuild whenever the reader revisits a region. Keep the
/// whole ordinary transcript resident; eviction only matters for very large
/// sessions.
const ROWS_PER_SESSION: usize = 8192;

/// Evict in batches instead of scanning the whole cache for every new row.
/// Once the cache is full, one scan buys this many insertions.
const EVICTION_BATCH: usize = ROWS_PER_SESSION / 8;

/// Rows within this many realized indices of the row being cached are treated
/// as viewport residents and evicted only when no colder rows exist.
const VIEWPORT_EVICTION_MARGIN: usize = 96;

#[derive(Default)]
pub(super) struct TranscriptRowCache {
    sessions: HashMap<String, SessionRows>,
    window_size: Option<gpui::Size<Pixels>>,
}

#[derive(Default)]
struct SessionRows {
    entries: HashMap<SharedString, Entry>,
    clock: u64,
    viewport_width: Option<Pixels>,
    /// Rows realized this frame that are waiting for GPUI to lay them out.
    /// Walking this instead of the whole cache keeps measurement capture
    /// proportional to the viewport, not to the session's row count.
    pending: Vec<SharedString>,
    /// Presentation epoch for cached row views. Mutable UI access bumps this
    /// without dropping heights; the next visible row render repaints at its
    /// existing measurement instead of paying a remeasure.
    paint_epoch: u64,
    /// Width changes that actually dropped measurements, for rendered tests.
    #[cfg(test)]
    width_reflows: u64,
}

struct Entry {
    entity: gpui::Entity<CachedTranscriptRow>,
    revision: crate::transcript_viewport::RowRevision,
    measured: Option<gpui::Size<Pixels>>,
    pending_measurement: Option<usize>,
    last_used: u64,
    /// Last transcript index this row occupied when it was realized.
    last_index: usize,
    paint_epoch: u64,
    #[cfg(test)]
    renders: Rc<std::cell::Cell<u64>>,
}

impl SessionRows {
    /// Drop a batch of the coldest rows. Rows still near the row being
    /// realized keep their measurements, so the viewport never pays a
    /// remeasure just because the session grew past the cap.
    fn evict(&mut self, current_index: usize) {
        let batch = EVICTION_BATCH.min(self.entries.len());
        let selected = select_evictions(
            self.entries
                .iter()
                .map(|(id, entry)| (id.clone(), entry.last_used, entry.last_index)),
            current_index,
            batch,
        );
        for id in selected {
            self.entries.remove(&id);
        }
    }
}

/// Choose which cached rows to drop. Rows outside the viewport band are
/// always preferred; the overall coldest rows are the fallback when the whole
/// cache fits in the band. Batching keeps the O(cache) scan off the per-row
/// path.
fn select_evictions(
    entries: impl Iterator<Item = (SharedString, u64, usize)>,
    current_index: usize,
    batch: usize,
) -> Vec<SharedString> {
    let entries: Vec<(SharedString, u64, usize)> = entries.collect();
    let mut candidates: Vec<(u64, SharedString)> = entries
        .iter()
        .filter(|(_, _, index)| index.abs_diff(current_index) > VIEWPORT_EVICTION_MARGIN)
        .map(|(id, last_used, _)| (*last_used, id.clone()))
        .collect();
    if candidates.is_empty() {
        candidates = entries
            .iter()
            .map(|(id, last_used, _)| (*last_used, id.clone()))
            .collect();
    }
    candidates.sort_unstable_by_key(|(last_used, _)| *last_used);
    candidates.truncate(batch);
    candidates.into_iter().map(|(_, id)| id).collect()
}

struct CachedTranscriptRow {
    owner: gpui::WeakEntity<VelaApp>,
    session: String,
    row: transcript_view::Row,
    #[cfg(test)]
    renders: Rc<std::cell::Cell<u64>>,
}

impl Render for CachedTranscriptRow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(test)]
        self.renders.set(self.renders.get() + 1);
        self.owner
            .update(cx, |app, cx| {
                app.render_panel_transcript_row(&self.session, &self.row, window, cx)
            })
            .unwrap_or_else(|_| div().into_any_element())
    }
}

impl TranscriptRowCache {
    /// Call before building the list element, never from its item renderer.
    pub(super) fn capture_measurements(
        &mut self,
        session: &str,
        list: &ListState,
        rows: &[transcript_view::Row],
        window: &Window,
    ) {
        let window_size = window.viewport_size();
        if self.window_size != Some(window_size) {
            self.invalidate_all();
            self.window_size = Some(window_size);
        }
        let Some(state) = self.sessions.get_mut(session) else {
            return;
        };
        let viewport_width = list.viewport_bounds().size.width;
        if state.viewport_width != Some(viewport_width) {
            for entry in state.entries.values_mut() {
                entry.measured = None;
            }
            state.viewport_width = Some(viewport_width);
        }

        // Only newly laid-out rows can supply a missing measurement. The
        // pending queue is cleared every frame, so this stays proportional to
        // realized rows rather than to the cached session.
        let pending = std::mem::take(&mut state.pending);
        for id in pending {
            let Some(entry) = state.entries.get_mut(&id) else {
                continue;
            };
            let Some(index) = entry.pending_measurement.take() else {
                continue;
            };
            // A stream update may splice or revise this row before capture.
            if rows.get(index).is_some_and(|row| row.id == *id && row.revision() == entry.revision) {
                entry.measured = list.bounds_for_item(index)
                    .map(|bounds| bounds.size)
                    .filter(|size| size.width > px(0.) && size.height > px(0.));
            }
        }
    }

    /// Source revisions, Markdown dependencies and explicit UI invalidation
    /// refresh these boundaries. A growing answer keeps its own view while
    /// revisions continue to invalidate its natural height.
    pub(super) fn element(
        &mut self,
        owner: gpui::WeakEntity<VelaApp>,
        session: &str,
        row: &transcript_view::Row,
        index: usize,
        natural_height: bool,
        cx: &mut Context<VelaApp>,
    ) -> AnyElement {
        let state = self.sessions.entry(session.to_owned()).or_default();
        state.clock = state.clock.wrapping_add(1);
        if !state.entries.contains_key(&row.id) && state.entries.len() >= ROWS_PER_SESSION {
            state.evict(index);
        }
        let revision = row.revision();
        let entry = state.entries.entry(row.id.clone()).or_insert_with(|| {
            #[cfg(test)]
            let renders = Rc::new(std::cell::Cell::new(0));
            let entity = cx.new(|_| CachedTranscriptRow {
                owner,
                session: session.to_owned(),
                row: row.clone(),
                #[cfg(test)]
                renders: renders.clone(),
            });
            Entry {
                entity,
                revision: revision.clone(),
                measured: None,
                pending_measurement: None,
                last_used: state.clock,
                last_index: index,
                paint_epoch: state.paint_epoch,
                #[cfg(test)]
                renders,
            }
        });
        entry.last_used = state.clock;
        entry.last_index = index;
        if entry.revision != revision {
            entry.entity.update(cx, |view, cx| {
                view.row = row.clone();
                cx.notify();
            });
            entry.revision = revision;
            entry.measured = None;
            entry.pending_measurement = None;
        }
        // A mutable UI access repaints the row at its existing measurement.
        // Notifying the view keeps layout stable; only an explicit row
        // invalidation is allowed to drop the height.
        if entry.paint_epoch != state.paint_epoch {
            entry.paint_epoch = state.paint_epoch;
            entry.entity.update(cx, |_, cx| cx.notify());
        }
        // GPUI lends unused turn space to the last row. Never carry that
        // artificial height into another row or beyond the reservation.
        let mut measure_now = false;
        if natural_height {
            entry.measured = None;
            entry.pending_measurement = None;
        } else if entry.measured.is_none() && entry.pending_measurement.is_none() {
            entry.pending_measurement = Some(index);
            measure_now = true;
        }
        let element = match entry.measured {
            Some(size) => entry
                .entity
                .clone()
                .cached(gpui::StyleRefinement::default().w_full().h(size.height))
                .into_any_element(),
            None => entry.entity.clone().into_any_element(),
        };
        if measure_now {
            state.pending.push(row.id.clone());
        }
        element
    }

    /// Drop the session's measured heights when its list paints at a new
    /// width. A row's wrapped height is only valid for the width that measured
    /// it, so pinning it at another width paints text over the next row.
    ///
    /// `ListState::viewport_bounds()` only reflects the previous prepaint, so
    /// a render-pass width check observes the change one frame after the list
    /// has already laid out at the new width. The transcript's list wrapper
    /// calls this from its own prepaint, before the list prepaints, with the
    /// width of this frame. Heights are dropped and the list is asked to
    /// re-measure in the same frame; the anchor row (index plus pixel offset)
    /// is captured first and restored, or tail follow stays pinned to the end.
    pub(super) fn invalidate_for_width(&mut self, session: &str, width: Pixels, list: &ListState) {
        let Some(state) = self.sessions.get_mut(session) else {
            // No height has been cached yet, so the first frame at this width
            // has nothing to invalidate. Remember the width without allocating
            // on later frames' comparison path.
            self.sessions.insert(
                session.to_owned(),
                SessionRows {
                    viewport_width: Some(width),
                    ..Default::default()
                },
            );
            return;
        };
        if state.viewport_width == Some(width) {
            return;
        }
        #[cfg(test)]
        {
            state.width_reflows = state.width_reflows.saturating_add(1);
        }
        let following_tail = list.is_following_tail();
        let anchor = list.logical_scroll_top();
        for entry in state.entries.values_mut() {
            entry.measured = None;
            entry.pending_measurement = None;
        }
        state.pending.clear();
        state.viewport_width = Some(width);
        // Re-measure every item in this frame instead of the next one. GPUI
        // records the absolute anchor for a reading position; a following
        // list ignores it and stays pinned to the tail.
        list.remeasure_items(0..list.item_count());
        if !following_tail {
            list.scroll_to(anchor);
        }
    }

    /// User interaction, theme/layout changes and explicit remeasurement may
    /// alter presentation independently of immutable stream source revisions.
    pub(super) fn invalidate_all(&mut self) {
        for state in self.sessions.values_mut() {
            for entry in state.entries.values_mut() {
                entry.measured = None;
                entry.pending_measurement = None;
            }
        }
    }

    /// Request a one-frame repaint of the session's realized rows without
    /// discarding their measurements. This is the mutable-UI default: a new
    /// hover/decode/copy state usually paints differently but measures the
    /// same.
    pub(super) fn repaint_session(&mut self, session: &str) {
        if let Some(state) = self.sessions.get_mut(session) {
            state.paint_epoch = state.paint_epoch.wrapping_add(1);
        }
    }

    /// Drop only one row's measured height. Presentation changes that are
    /// scoped to a single row (hover, disclosure, image decode) must not cost
    /// every other visible row an extra uncached render and remeasure.
    pub(super) fn invalidate_row(&mut self, session: &str, key: impl AsRef<str>) {
        if let Some(state) = self.sessions.get_mut(session)
            && let Some(entry) = state.entries.get_mut(key.as_ref())
        {
            entry.measured = None;
            entry.pending_measurement = None;
        }
    }

    pub(super) fn remove_session(&mut self, session: &str) {
        self.sessions.remove(session);
    }

    #[cfg(test)]
    pub(super) fn width_reflows(&self, session: &str) -> u64 {
        self.sessions.get(session).map_or(0, |state| state.width_reflows)
    }

    #[cfg(test)]
    pub(super) fn measured_height(&self, session: &str, id: &str) -> Option<Pixels> {
        self.sessions.get(session)?.entries.get(id)?.measured.map(|size| size.height)
    }

    #[cfg(test)]
    pub(super) fn render_count(&self, session: &str, id: &str) -> Option<u64> {
        self.sessions
            .get(session)?
            .entries
            .get(id)
            .map(|entry| entry.renders.get())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(index: usize) -> SharedString {
        SharedString::from(format!("row-{index}"))
    }

    #[test]
    fn eviction_prefers_rows_outside_the_viewport_band() {
        let viewport = 150usize;
        let entries = (0..300usize).map(|index| {
            let used = if index.abs_diff(viewport) <= VIEWPORT_EVICTION_MARGIN {
                index as u64
            } else {
                1_000 + index as u64
            };
            (id(index), used, index)
        });
        let evicted = select_evictions(entries, viewport, 5);
        assert_eq!(evicted, vec![id(0), id(1), id(2), id(3), id(4)]);
        assert!(
            evicted.iter().all(|id| {
                let index: usize = id.as_ref().trim_start_matches("row-").parse().unwrap();
                index.abs_diff(viewport) > VIEWPORT_EVICTION_MARGIN
            }),
            "cold rows near the viewport must not be evicted: {evicted:?}"
        );
    }

    #[test]
    fn eviction_falls_back_to_the_coldest_rows_when_everything_is_near() {
        let entries = (0..8).map(|index| (id(index), index as u64, 100));
        assert_eq!(select_evictions(entries, 100, 3), vec![id(0), id(1), id(2)]);
    }
}

/// Rendered regressions for Agent Mode toggling the transcript between the
/// full-width workspace and the 325px agent column. Row heights cached at one
/// width must never paint wrapped content at another width.
#[cfg(test)]
mod width_reflow_tests {
    use super::*;

    const SESSION: &str = "reflow-session";

    struct IsolatedEngine {
        runtime: tokio::runtime::Runtime,
        engine: Engine,
        _profile: tempfile::TempDir,
    }

    impl IsolatedEngine {
        fn new() -> Self {
            let profile = tempfile::tempdir().unwrap();
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let engine = Engine::spawn(
                vela_engine::EngineConfig {
                    data_dir: Some(profile.path().join("profile")),
                    service_file: Some(profile.path().join("absent-service.json")),
                    opencode_binary: Some(profile.path().join("absent-opencode")),
                    ..Default::default()
                },
                runtime.handle(),
            );
            Self {
                runtime,
                engine,
                _profile: profile,
            }
        }
    }

    impl Drop for IsolatedEngine {
        fn drop(&mut self) {
            self.runtime.block_on(self.engine.shutdown_and_wait());
        }
    }

    fn block(index: usize) -> Block {
        let prose = format!(
            "Row {index}: the transcript wraps differently at each panel width, so a cached height must not outlive the width that measured it. "
        );
        Block {
            id: format!("reflow-{index}").into(),
            message_id: format!("reflow-{index}").into(),
            part_id: format!("reflow-{index}").into(),
            kind: if index.is_multiple_of(2) {
                BlockKind::User
            } else {
                BlockKind::Assistant
            },
            text: prose.repeat(2).into(),
            detail: "".into(),
            output: "".into(),
            progress: "".into(),
            status: ToolStatus::None,
            streaming: false,
            interrupted: false,
            agent: None,
            model: None,
            created_at: 1000,
            completed_at: Some(2000),
            child_session_id: None,
            files: Vec::new(),
            sub_calls: Vec::new(),
            attachments: Vec::new(),
        }
    }

    fn initialize(app: &mut VelaApp, cx: &mut Context<VelaApp>) {
        app.bootstrapped = true;
        app.loading = false;
        app.workspace_closed = false;
        app.ui_shell = UiShell::Default;
        app.changes_open = true;
        app.settings_open = false;
        app.sidebar_open = false;
        app.agent_panel_open = true;
        app.agent_mode = false;
        app.active_id = Some(SESSION.into());
        app.phase = SessionPhase::Idle;
        app.stick = true;
        let blocks = Arc::new((0..48).map(block).collect::<Vec<_>>());
        app.transcript_ui.markdown.install(Arc::new(
            vela_core::markdown::PreparedMarkdown::refresh(&Default::default(), 1, &blocks, &[]),
        ));
        app.blocks = blocks;
        app.rebuild_conversation_rows(SESSION, cx);
    }

    fn setup(
        cx: &mut gpui::TestAppContext,
    ) -> (
        IsolatedEngine,
        gpui::Entity<VelaApp>,
        &mut gpui::VisualTestContext,
    ) {
        let isolated = IsolatedEngine::new();
        let engine = isolated.engine.clone();
        let settings = engine.settings();
        let (app, cx) = cx.add_window_view(move |_, cx| {
            VelaApp::new(engine, settings, None, Default::default(), cx)
        });
        cx.simulate_resize(size(px(1440.), px(900.)));
        app.update(cx, initialize);
        (isolated, app, cx)
    }

    fn draw(app: &gpui::Entity<VelaApp>, cx: &mut gpui::VisualTestContext) {
        cx.draw(point(px(0.), px(0.)), size(px(1440.), px(900.)), |_, _| {
            app.clone().into_any_element()
        });
    }

    fn settle(app: &gpui::Entity<VelaApp>, cx: &mut gpui::VisualTestContext) {
        for _ in 0..3 {
            draw(app, cx);
            cx.run_until_parked();
        }
    }

    /// Painted item height keyed by stable row id, for every laid-out row.
    fn painted_heights(
        app: &gpui::Entity<VelaApp>,
        cx: &gpui::VisualTestContext,
    ) -> HashMap<SharedString, Pixels> {
        app.read_with(cx, |app, _| {
            let list = app.transcript_list.clone();
            app.transcript_rows
                .iter()
                .enumerate()
                .filter_map(|(index, row)| {
                    list.bounds_for_item(index)
                        .map(|bounds| (row.id.clone(), bounds.size.height))
                })
                .collect()
        })
    }

    fn row_bounds(
        app: &gpui::Entity<VelaApp>,
        cx: &gpui::VisualTestContext,
        index: usize,
    ) -> Option<Bounds<Pixels>> {
        app.read_with(cx, |app, _| app.transcript_list.bounds_for_item(index))
    }

    fn set_agent_mode(app: &gpui::Entity<VelaApp>, cx: &mut gpui::VisualTestContext, on: bool) {
        app.update(cx, |app, cx| {
            app.agent_mode = on;
            cx.notify();
        });
    }

    fn assert_heights_match_content(
        app: &gpui::Entity<VelaApp>,
        cx: &mut gpui::VisualTestContext,
        painted: &HashMap<SharedString, Pixels>,
        direction: &str,
    ) {
        // Drop every cached height and re-render at the same width: whatever
        // the rows measure now is their true content height at this width.
        app.update(cx, |app, _| app.row_cache.invalidate_all());
        draw(app, cx);
        let natural = painted_heights(app, cx);
        let mut compared = 0;
        for (id, painted) in painted {
            let Some(natural) = natural.get(id) else {
                continue;
            };
            assert!(
                (*painted - *natural).abs() < px(0.5),
                "{direction}: row {id} painted {} but its content measures {natural} at this width",
                painted
            );
            compared += 1;
        }
        assert!(compared >= 4, "{direction}: only {compared} rows compared");
    }

    #[gpui::test]
    fn rich_answer_reflows_while_streaming_and_settles_at_the_same_height(
        cx: &mut gpui::TestAppContext,
    ) {
        let (_engine, app, cx) = setup(cx);
        let publish = |cx: &mut gpui::VisualTestContext, width: f32, streaming: bool, tail: &str| {
            app.update(cx, |app, cx| {
                app.agent_width = width;
                app.agent_mode = width > 720.;
                app.phase = if streaming { SessionPhase::Busy } else { SessionPhase::Idle };
                let source = [
                    "## Test results",
                    "**All checks passed.** Only the two files below changed.",
                    "9. Updated `src/telemetry.test.ts`.\n10. Ran `npm_config_cache=/tmp/fixture-cache npx vitest run`.",
                    "| Check | Result |\n|---|---|\n| Startup | Passed |",
                    "> A signal above the average is flagged.",
                    "```typescript-with-a-very-long-language-name\nconst degraded = latency > average;\n```",
                    tail,
                ];
                let blocks = source.iter().enumerate().map(|(i, text)| {
                    let mut item = block(i * 2 + 1);
                    item.message_id = "answer".into();
                    item.text = (*text).into();
                    item.streaming = streaming;
                    item.completed_at = (!streaming).then_some(2000);
                    item
                }).collect::<Vec<_>>();
                let old = app.transcript_ui.markdown.snapshot();
                let next = vela_core::markdown::PreparedMarkdown::refresh(&old, old.revision + 1, &blocks, &[]);
                app.transcript_ui.markdown.install(Arc::new(next));
                app.blocks = Arc::new(blocks);
                app.rebuild_conversation_rows(SESSION, cx);
                cx.notify();
            });
            draw(&app, cx);
        };
        let mut tail = String::from("Next");
        for width in [280., 296., 325., 411., 512., 720., 1440., 333., 280.] {
            tail.push_str(" step");
            publish(cx, width, true, &tail);
            let first = painted_heights(&app, cx);
            assert_heights_match_content(&app, cx, &first, "live resize");
            let panel = cx.debug_bounds("agent-panel-root").unwrap();
            let toggle = cx.debug_bounds("code-action:reflow-11:0:wrap").unwrap();
            let copy = cx.debug_bounds("code-action:reflow-11:0").unwrap();
            assert!(toggle.left() >= panel.left() && toggle.right() <= copy.left());
            assert!(copy.right() <= panel.right());
            let marker = cx.debug_bounds("list-marker:reflow-5:0:1").unwrap();
            let item = cx.debug_bounds("label:reflow-5:0:1:0").unwrap();
            assert!(marker.left() >= panel.left() && marker.right() <= item.left());
            assert_eq!(item.left(), cx.debug_bounds("label:reflow-5:0:0:0").unwrap().left());
            publish(cx, width, false, &tail);
            let settled = painted_heights(&app, cx);
            for (id, height) in first {
                if let Some(actual) = settled.get(&id) {
                    assert_eq!(*actual, height, "{id} shifted on settlement at {width}");
                }
            }
        }
        let selector = "answer-copy:reflow-session:answer";
        let button = cx.debug_bounds(selector).unwrap();
        cx.simulate_click(button.center(), gpui::Modifiers::default());
        draw(&app, cx);
        let copied = cx.read_from_clipboard().and_then(|item| item.text()).unwrap();
        assert!(copied.starts_with("## Test results"));
        assert!(copied.contains("`src/telemetry.test.ts`"));
        assert!(copied.ends_with(&tail));
        assert_eq!(button, cx.debug_bounds(selector).unwrap());
    }

    #[gpui::test]
    fn narrow_to_full_reflow_measures_rows_in_the_same_frame(cx: &mut gpui::TestAppContext) {
        let (_engine, app, cx) = setup(cx);
        settle(&app, cx);
        let narrow = app.read_with(cx, |app, _| {
            app.transcript_list.viewport_bounds().size.width
        });
        assert!(
            (px(280.)..px(340.)).contains(&narrow),
            "expected the 325px agent column, got {narrow}"
        );
        let painted = painted_heights(&app, cx);
        let reflows = app.read_with(cx, |app, _| app.row_cache.width_reflows(SESSION));
        set_agent_mode(&app, cx, true);
        draw(&app, cx);
        let full = app.read_with(cx, |app, _| {
            app.transcript_list.viewport_bounds().size.width
        });
        assert!(full > px(1000.), "expected the full workspace, got {full}");
        assert_eq!(
            app.read_with(cx, |app, _| app.row_cache.width_reflows(SESSION)),
            reflows + 1,
            "the width change must invalidate row heights before the toggle frame paints"
        );
        let after = painted_heights(&app, cx);
        assert_heights_match_content(&app, cx, &after, "narrow -> full");
        assert!(
            after.values().sum::<Pixels>() <= painted.values().sum::<Pixels>(),
            "the wide transcript must not be taller than the narrow one"
        );
    }

    #[gpui::test]
    fn full_to_narrow_reflow_measures_rows_in_the_same_frame(cx: &mut gpui::TestAppContext) {
        let (_engine, app, cx) = setup(cx);
        set_agent_mode(&app, cx, true);
        settle(&app, cx);
        let full = app.read_with(cx, |app, _| {
            app.transcript_list.viewport_bounds().size.width
        });
        assert!(full > px(1000.), "expected the full workspace, got {full}");
        let reflows = app.read_with(cx, |app, _| app.row_cache.width_reflows(SESSION));
        set_agent_mode(&app, cx, false);
        draw(&app, cx);
        let narrow = app.read_with(cx, |app, _| {
            app.transcript_list.viewport_bounds().size.width
        });
        assert!(
            (px(280.)..px(340.)).contains(&narrow),
            "expected the 325px agent column, got {narrow}"
        );
        assert_eq!(
            app.read_with(cx, |app, _| app.row_cache.width_reflows(SESSION)),
            reflows + 1,
            "the width change must invalidate row heights before the toggle frame paints"
        );
        let after = painted_heights(&app, cx);
        assert_heights_match_content(&app, cx, &after, "full -> narrow");
    }

    #[gpui::test]
    fn publication_in_the_wheel_dispatch_keeps_the_reading_position(cx: &mut gpui::TestAppContext) {
        let (_engine, app, cx) = setup(cx);
        for width in [280., 450., 720., 1440.] {
            app.update(cx, |app, cx| {
                app.agent_mode = width > 720.;
                app.agent_width = width;
                app.stick = true;
                app.phase = SessionPhase::Busy;
                app.rebuild_conversation_rows(SESSION, cx);
            });
            settle(&app, cx);
            let list = app.read_with(cx, |app, _| app.transcript_list.clone());
            assert!(list.is_following_tail());
            let anchor = cx.update(|window, cx| {
                window.dispatch_event(gpui::PlatformInput::ScrollWheel(gpui::ScrollWheelEvent {
                    position: list.viewport_bounds().center(),
                    delta: gpui::ScrollDelta::Pixels(point(px(0.), px(600.))),
                    ..Default::default()
                }), cx);
                assert!(!list.is_following_tail());
                let anchor = list.logical_scroll_top();
                // A publication can reach the list before deferred geometry
                // observers have seen the new position.
                app.update(cx, |app, cx| {
                    let tail = Arc::make_mut(&mut app.blocks).last_mut().unwrap();
                    tail.streaming = true;
                    tail.text = format!("{} More text.", tail.text).into();
                    app.rebuild_conversation_rows(SESSION, cx);
                });
                anchor
            });
            draw(&app, cx);
            let after = list.logical_scroll_top();
            assert_eq!((after.item_ix, after.offset_in_item), (anchor.item_ix, anchor.offset_in_item),
                "stream stole the reading position at {width}px");
            assert!(!app.read_with(cx, |app, _| app.stick));
        }
    }

    #[gpui::test]
    fn toggling_agent_mode_preserves_a_mid_transcript_anchor(cx: &mut gpui::TestAppContext) {
        let (_engine, app, cx) = setup(cx);
        settle(&app, cx);
        app.update(cx, |app, cx| {
            app.stick = false;
            app.stop_conversation_follow(SESSION);
            app.transcript_list.scroll_to(ListOffset {
                item_ix: 20,
                offset_in_item: px(10.),
            });
            cx.notify();
        });
        draw(&app, cx);
        let anchor = app.read_with(cx, |app, _| app.transcript_list.logical_scroll_top());
        assert_eq!((anchor.item_ix, anchor.offset_in_item), (20, px(10.)));
        let before = row_bounds(&app, cx, anchor.item_ix).expect("anchor row is laid out").top();
        set_agent_mode(&app, cx, true);
        draw(&app, cx);
        let after = row_bounds(&app, cx, anchor.item_ix).expect("anchor row is laid out").top();
        assert!(
            (after - before).abs() <= px(1.),
            "anchor row {} moved from {before} to {after} across the toggle",
            anchor.item_ix
        );
        let retained = app.read_with(cx, |app, _| app.transcript_list.logical_scroll_top());
        assert_eq!(
            (retained.item_ix, retained.offset_in_item),
            (anchor.item_ix, anchor.offset_in_item)
        );
    }

    fn local_prompt(text: &str) -> Block {
        Block {
            id: "local:ef414253".into(),
            message_id: "local:ef414253".into(),
            part_id: "local:ef414253".into(),
            kind: BlockKind::User,
            text: text.into(),
            detail: "".into(),
            output: "".into(),
            progress: "".into(),
            status: ToolStatus::None,
            streaming: false,
            interrupted: false,
            agent: None,
            model: None,
            created_at: 1000,
            completed_at: Some(1000),
            child_session_id: None,
            files: Vec::new(),
            sub_calls: Vec::new(),
            attachments: Vec::new(),
        }
    }

    fn live_answer(text: &str) -> Block {
        Block {
            id: "answer".into(),
            message_id: "answer".into(),
            part_id: "answer".into(),
            kind: BlockKind::Assistant,
            text: text.into(),
            detail: "".into(),
            output: "".into(),
            progress: "".into(),
            status: ToolStatus::None,
            streaming: true,
            interrupted: false,
            agent: None,
            model: None,
            created_at: 2000,
            completed_at: None,
            child_session_id: None,
            files: Vec::new(),
            sub_calls: Vec::new(),
            attachments: Vec::new(),
        }
    }

    /// The screenshot state: one submitted local prompt followed by a live
    /// assistant message, agent busy. The prompt row and its rail tick must
    /// survive the reflow invalidation that the panel width change triggers.
    fn initialize_submitted_prompt(app: &mut VelaApp, cx: &mut Context<VelaApp>) {
        app.bootstrapped = true;
        app.loading = false;
        app.workspace_closed = false;
        app.ui_shell = UiShell::Default;
        app.changes_open = true;
        app.settings_open = false;
        app.sidebar_open = false;
        app.agent_panel_open = true;
        app.agent_mode = false;
        app.active_id = Some(SESSION.into());
        app.phase = SessionPhase::Busy;
        app.stick = true;
        let blocks = Arc::new(vec![
            self::tests_prompt_text(),
            live_answer("Pulling the colors out of the page now."),
        ]);
        app.transcript_ui.markdown.install(Arc::new(
            vela_core::markdown::PreparedMarkdown::refresh(&Default::default(), 1, &blocks, &[]),
        ));
        app.blocks = blocks;
        app.rebuild_conversation_rows(SESSION, cx);
    }

    fn tests_prompt_text() -> Block {
        local_prompt(
            "file:///Users/tdawg/notes/01/index.html - Pull all the colors used out of here and, return them to me here so I can use them.",
        )
    }

    fn prompt_row_index(app: &gpui::Entity<VelaApp>, cx: &mut gpui::VisualTestContext) -> usize {
        app.update(cx, |app, _| {
            let rows = app.transcript_rows.clone();
            let prompts = app.transcript_ui.prompt_positions(&rows);
            assert_eq!(
                prompts.len(),
                1,
                "the submitted prompt must project exactly one prompt row"
            );
            prompts[0]
        })
    }

    fn assert_prompt_row_and_tick_visible(
        app: &gpui::Entity<VelaApp>,
        cx: &mut gpui::VisualTestContext,
        stage: &str,
    ) {
        let index = prompt_row_index(app, cx);
        let bounds = row_bounds(app, cx, index)
            .unwrap_or_else(|| panic!("{stage}: the prompt row has no list bounds"));
        assert!(
            bounds.size.height > px(0.),
            "{stage}: the prompt row painted {} high at {bounds:?}",
            bounds.size.height
        );
        let painted = cx
            .debug_bounds("conversation-row:reflow-session:user:local:ef414253")
            .unwrap_or_else(|| panic!("{stage}: no painted user bubble for the prompt"));
        assert!(
            painted.size.height > px(0.),
            "{stage}: the user bubble painted {painted:?}"
        );
        assert!(
            cx.debug_bounds("prompt-tick-0").is_some(),
            "{stage}: the prompt rail has no tick for the only prompt"
        );
    }

    /// The prompt row must sit inside the viewport, not just exist in the
    /// list: a row scrolled above the top is what makes a submitted prompt
    /// "disappear" even though its item still has a height.
    fn assert_prompt_row_inside_viewport(
        app: &gpui::Entity<VelaApp>,
        cx: &mut gpui::VisualTestContext,
        stage: &str,
    ) {
        let index = prompt_row_index(app, cx);
        let bounds = row_bounds(app, cx, index).expect("prompt row bounds");
        let viewport = app.read_with(cx, |app, _| app.transcript_list.viewport_bounds());
        assert!(
            bounds.top() >= viewport.top() - px(1.) && bounds.top() <= viewport.top() + px(64.),
            "{stage}: the prompt row is at {bounds:?} outside the viewport top {viewport:?}"
        );
        assert!(
            bounds.bottom() <= viewport.bottom(),
            "{stage}: the prompt row is clipped below the viewport: {bounds:?} {viewport:?}"
        );
    }

    fn tool_block(id: &str, detail: &str, status: ToolStatus) -> Block {
        Block {
            id: format!("{id}_tool").into(),
            message_id: id.into(),
            part_id: format!("{id}_tool").into(),
            kind: BlockKind::Tool,
            text: "{}".into(),
            detail: detail.into(),
            output: "".into(),
            progress: "".into(),
            status,
            streaming: false,
            interrupted: false,
            agent: None,
            model: None,
            created_at: 1500,
            completed_at: Some(2000),
            child_session_id: None,
            files: Vec::new(),
            sub_calls: Vec::new(),
            attachments: Vec::new(),
        }
    }

    #[gpui::test]
    fn screenshot_turn_keeps_the_prompt_row_at_the_viewport_top(
        cx: &mut gpui::TestAppContext,
    ) {
        let isolated = IsolatedEngine::new();
        let engine = isolated.engine.clone();
        let settings = engine.settings();
        let (app, cx) = cx.add_window_view(move |_, cx| {
            VelaApp::new(engine, settings, None, Default::default(), cx)
        });
        cx.simulate_resize(size(px(1440.), px(900.)));
        app.update(cx, |app, cx| {
            app.bootstrapped = true;
            app.loading = false;
            app.workspace_closed = false;
            app.ui_shell = UiShell::Default;
            app.settings_open = false;
            app.sidebar_open = false;
            app.agent_panel_open = true;
            app.agent_mode = false;
            app.active_id = Some(SESSION.into());
            app.phase = SessionPhase::Busy;
            app.stick = true;
            let mut prompt = tests_prompt_text();
            prompt.completed_at = Some(1000);
            let blocks = Arc::new(vec![
                prompt,
                tool_block("read", "read", ToolStatus::Success),
                Block {
                    kind: BlockKind::Assistant,
                    id: "prose".into(),
                    message_id: "answer".into(),
                    part_id: "prose".into(),
                    text: "The HTML itself has no inline colors - they live in the linked stylesheet.".into(),
                    detail: "".into(),
                    output: "".into(),
                    progress: "".into(),
                    status: ToolStatus::None,
                    streaming: true,
                    interrupted: false,
                    agent: None,
                    model: None,
                    created_at: 2000,
                    completed_at: None,
                    child_session_id: None,
                    files: Vec::new(),
                    sub_calls: Vec::new(),
                    attachments: Vec::new(),
                },
                tool_block("shell", "shell", ToolStatus::Running),
            ]);
            app.transcript_ui.markdown.install(Arc::new(
                vela_core::markdown::PreparedMarkdown::refresh(&Default::default(), 1, &blocks, &[]),
            ));
            app.blocks = blocks;
            app.rebuild_conversation_rows(SESSION, cx);
            app.transcript_viewport.anchor_turn(
                &app.transcript_list,
                "user:local:ef414253",
                px(24.),
            );
        });
        settle(&app, cx);
        assert_prompt_row_and_tick_visible(&app, cx, "screenshot turn");
        assert_prompt_row_inside_viewport(&app, cx, "screenshot turn");
        set_agent_mode(&app, cx, true);
        settle(&app, cx);
        assert_prompt_row_and_tick_visible(&app, cx, "screenshot turn after width change");
        assert_prompt_row_inside_viewport(&app, cx, "screenshot turn after width change");
    }

    #[gpui::test]
    fn submitted_prompt_row_and_rail_tick_survive_a_width_change(
        cx: &mut gpui::TestAppContext,
    ) {
        let isolated = IsolatedEngine::new();
        let engine = isolated.engine.clone();
        let settings = engine.settings();
        let (app, cx) = cx.add_window_view(move |_, cx| {
            VelaApp::new(engine, settings, None, Default::default(), cx)
        });
        cx.simulate_resize(size(px(1440.), px(900.)));
        app.update(cx, initialize_submitted_prompt);
        settle(&app, cx);
        assert_prompt_row_and_tick_visible(&app, cx, "at the agent-column width");
        assert_prompt_row_inside_viewport(&app, cx, "at the agent-column width");

        // The width invalidation is only allowed to drop a measurement for a
        // width that actually changed. A settled list must keep the cached
        // height instead of re-rendering and re-measuring every frame.
        let settled = app.read_with(cx, |app, _| app.row_cache.width_reflows(SESSION));
        for _ in 0..3 {
            draw(&app, cx);
            cx.run_until_parked();
        }
        assert_eq!(
            app.read_with(cx, |app, _| app.row_cache.width_reflows(SESSION)),
            settled,
            "a fixed panel width must not invalidate row heights again"
        );
        assert!(
            app.read_with(cx, |app, _| app
                .row_cache
                .measured_height(SESSION, "user:local:ef414253"))
                .is_some_and(|height| height > px(0.)),
            "the prompt row must keep a cached height at a settled width"
        );

        set_agent_mode(&app, cx, true);
        settle(&app, cx);
        assert_prompt_row_and_tick_visible(&app, cx, "after the width change");
        assert_prompt_row_inside_viewport(&app, cx, "after the width change");
    }

    #[gpui::test]
    fn toggling_agent_mode_keeps_the_tail_pinned(cx: &mut gpui::TestAppContext) {
        let (_engine, app, cx) = setup(cx);
        settle(&app, cx);
        app.update(cx, |app, _| {
            app.stick = true;
            app.transcript_list.set_follow_mode(gpui::FollowMode::Tail);
            app.transcript_list.scroll_to_end();
        });
        draw(&app, cx);
        let last = app.read_with(cx, |app, _| app.transcript_list.item_count() - 1);
        let before = row_bounds(&app, cx, last).expect("last row is laid out").bottom();
        set_agent_mode(&app, cx, true);
        draw(&app, cx);
        let after = row_bounds(&app, cx, last).expect("last row is laid out").bottom();
        assert!(
            (after - before).abs() <= px(1.),
            "the last row moved from {before} to {after} across the toggle"
        );
        assert!(
            app.read_with(cx, |app, _| app.transcript_list.is_following_tail()),
            "tail follow must survive the width change"
        );
    }
}
