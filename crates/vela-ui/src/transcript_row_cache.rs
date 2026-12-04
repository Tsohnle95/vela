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

    pub(super) fn invalidate_session(&mut self, session: &str) {
        if let Some(state) = self.sessions.get_mut(session) {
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
