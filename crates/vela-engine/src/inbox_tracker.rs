//! Runtime inbox metadata and visible queue state tracked between
//! `session.inbox.enqueued` and `session.inbox.delivered`.
//!
//! OpenCode emits the full item when work is admitted and only the `inboxID`
//! when it is delivered. Delivery events are the canonical transcript trigger,
//! and lifecycle events are the primary queue-strip truth. The engine retains
//! admitted metadata from live events, inbox snapshots, and Vela's own prompt
//! submissions until delivery or cancellation, while HTTP inbox snapshots are
//! only reconciliation reads.
//!
//! Delivered/cancelled IDs are tombstones: a late enqueue, prompt response, or
//! stale list snapshot must never resurrect a queued chip or trigger a second
//! canonical row. Hidden-but-pending entries (a steered or reconciled
//! non-queue send) keep their delivery metadata while staying out of the
//! published queue strip until delivery or cancellation clears them.

use std::collections::{HashMap, HashSet, VecDeque};

use serde_json::Value;
use vela_core::event::{InboxInput, InboxInputKind};
use vela_core::runtime::{InboxItem, PromptFile, is_subagent_background_result};

pub(crate) enum DeliveryResolution {
    Input(InboxInput),
    AlreadyHandled,
    Unknown,
}

#[derive(Clone)]
struct PendingEntry {
    input: InboxInput,
    item: InboxItem,
    /// Whether this entry belongs in the user-facing queue strip. Synthetic
    /// and control entries stay false; optimistic steer/cancel/non-queue
    /// reconciliation hides an entry without discarding delivery metadata.
    visible: bool,
    /// False once an authoritative snapshot reports the item gone. The delivery
    /// metadata is retained for a late `delivered`/`cancelled` event, but the
    /// item neither renders nor blocks FIFO delivery.
    present: bool,
    seq: u64,
}

#[derive(Default)]
pub(crate) struct InboxTracker {
    pending: HashMap<(String, String), PendingEntry>,
    /// Delivered/cancelled inbox IDs whose late enqueue/snapshot/response
    /// metadata must not resurrect pending state or trigger another re-read.
    terminal: HashSet<(String, String)>,
    /// Prompts submitted before the runtime returned an inbox ID, keyed by
    /// session in submission order. Used only as a fallback when the enqueue
    /// event and inbox snapshot were both missed.
    locals: HashMap<String, VecDeque<(u64, InboxInput)>>,
    next_local: u64,
    next_seq: u64,
    /// Latest inbox refresh request per session. Older list responses are
    /// stale after an inbox event or mutation and must not re-add chips.
    refresh_generation: HashMap<String, u64>,
}

fn snapshot_kind(kind: &str) -> InboxInputKind {
    if kind.eq_ignore_ascii_case("synthetic") || kind.eq_ignore_ascii_case("system") {
        InboxInputKind::Synthetic
    } else if kind.eq_ignore_ascii_case("user") {
        InboxInputKind::User
    } else {
        InboxInputKind::Other
    }
}

fn input_from_snapshot(item: &InboxItem) -> InboxInput {
    InboxInput {
        kind: snapshot_kind(&item.kind),
        text: item.text.clone(),
        // Snapshot items carry only an attachment count; file names arrive via
        // `enqueued` or the prompt response. Preserve empty names rather than
        // fabricating placeholders in the transcript.
        attachments: Vec::new(),
        delivery: Some(item.delivery.clone()).filter(|value| !value.is_empty()),
    }
}

fn visible_input(input: &InboxInput) -> bool {
    input.kind == InboxInputKind::User && !is_subagent_background_result(&input.text)
}

fn visible_snapshot(item: &InboxItem) -> bool {
    snapshot_kind(&item.kind) == InboxInputKind::User
        && !is_subagent_background_result(&item.text)
}

fn input_kind_label(kind: InboxInputKind) -> &'static str {
    match kind {
        InboxInputKind::User => "user",
        InboxInputKind::Synthetic => "synthetic",
        InboxInputKind::Other => "control",
    }
}

fn item_for_input(
    session_id: &str,
    inbox_id: &str,
    input: &InboxInput,
    existing: Option<&InboxItem>,
) -> InboxItem {
    InboxItem {
        id: inbox_id.to_string(),
        session_id: session_id.to_string(),
        text: input.text.clone(),
        delivery: input
            .delivery
            .clone()
            .filter(|value| !value.is_empty())
            .or_else(|| {
                existing
                    .map(|item| item.delivery.clone())
                    .filter(|value| !value.is_empty())
            })
            .unwrap_or_else(|| "queue".to_string()),
        kind: input_kind_label(input.kind).to_string(),
        attachment_count: existing
            .map_or(0, |item| item.attachment_count)
            .max(input.attachments.len()),
    }
}

impl InboxTracker {
    pub(crate) fn has_queued_inputs(&self, session_id: &str) -> bool {
        let queued = |input: &InboxInput| {
            input.kind == InboxInputKind::User && input.delivery.as_deref() != Some("steer")
        };
        self.pending.iter().any(|((session, _), entry)| {
            session == session_id && entry.present && entry.visible && queued(&entry.input)
        }) || self
            .locals
            .get(session_id)
            .is_some_and(|locals| locals.iter().any(|(_, input)| queued(input)))
    }

    pub(crate) fn has_pending_matching(
        &self,
        session_id: &str,
        text: &str,
        attachments: &[String],
    ) -> bool {
        self.pending.iter().any(|((session, _), entry)| {
            session == session_id
                && entry.present
                && entry.visible
                && visible_input(&entry.input)
                && entry.input.text == text
                && (attachments.is_empty()
                    || entry.input.attachments.len() == attachments.len())
        })
    }

    /// Queue-strip entries for a session in admission/snapshot order. Only
    /// user prompts are published; synthetic/control inputs still retain
    /// metadata for canonical delivery but never render as queued chips.
    pub(crate) fn visible_items(&self, session_id: &str) -> Vec<InboxItem> {
        let mut entries = self
            .pending
            .iter()
            .filter(|((session, _), entry)| {
                session == session_id
                    && entry.present
                    && entry.visible
                    && visible_input(&entry.input)
            })
            .collect::<Vec<_>>();
        entries.sort_by_key(|(_, entry)| entry.seq);
        entries
            .into_iter()
            .map(|((_, id), entry)| {
                let mut item = item_for_input(session_id, id, &entry.input, Some(&entry.item));
                // A snapshot may know an attachment count that predates the
                // enqueue payload (or vice versa); keep the strongest evidence.
                item.attachment_count = item
                    .attachment_count
                    .max(entry.item.attachment_count)
                    .max(entry.input.attachments.len());
                if entry.input.text.is_empty() && !entry.item.text.is_empty() {
                    item.text = entry.item.text.clone();
                }
                item
            })
            .collect()
    }

    pub(crate) fn begin_refresh(&mut self, session_id: &str) -> u64 {
        let generation = self
            .refresh_generation
            .get(session_id)
            .copied()
            .unwrap_or(0)
            .wrapping_add(1);
        self.refresh_generation
            .insert(session_id.to_string(), generation);
        generation
    }

    pub(crate) fn current_refresh(&self, session_id: &str, generation: u64) -> bool {
        self.refresh_generation.get(session_id).copied() == Some(generation)
    }

    pub(crate) fn apply_snapshot(
        &mut self,
        session_id: &str,
        generation: u64,
        items: &[InboxItem],
    ) -> Option<Vec<InboxItem>> {
        if !self.current_refresh(session_id, generation) {
            return None;
        }
        self.record_snapshot(session_id, items);
        Some(self.visible_items(session_id))
    }

    fn alloc_seq(&mut self) -> u64 {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);
        seq
    }

    pub(crate) fn record_enqueued(&mut self, session_id: &str, inbox_id: &str, input: InboxInput) {
        let key = (session_id.to_string(), inbox_id.to_string());
        if self.terminal.contains(&key) {
            return;
        }
        let existing = self.pending.get(&key).cloned();
        let seq = existing
            .as_ref()
            .map_or_else(|| self.alloc_seq(), |entry| entry.seq);
        let item = item_for_input(
            session_id,
            inbox_id,
            &input,
            existing.as_ref().map(|entry| &entry.item),
        );
        let visible = visible_input(&input)
            && existing.as_ref().is_none_or(|entry| entry.visible);
        self.pending.insert(
            key,
            PendingEntry {
                input: input.clone(),
                item,
                visible,
                present: true,
                seq,
            },
        );
        self.remove_matching_local(session_id, &input);
    }

    pub(crate) fn record_response(&mut self, session_id: &str, inbox_id: &str, input: InboxInput) {
        let key = (session_id.to_string(), inbox_id.to_string());
        if self.terminal.contains(&key) {
            return;
        }
        let existing = self.pending.get(&key).cloned();
        let seq = existing
            .as_ref()
            .map_or_else(|| self.alloc_seq(), |entry| entry.seq);
        let item = item_for_input(
            session_id,
            inbox_id,
            &input,
            existing.as_ref().map(|entry| &entry.item),
        );
        // The prompt response acknowledges admission. A queued response is a
        // real pending chip; immediate/steer responses are already on their way
        // into the live turn and must not linger as queued work.
        let visible = visible_input(&input)
            && input.delivery.as_deref() == Some("queue")
            && existing.as_ref().is_none_or(|entry| entry.visible);
        self.pending.insert(
            key,
            PendingEntry {
                input: input.clone(),
                item,
                visible,
                present: true,
                seq,
            },
        );
        self.remove_matching_local(session_id, &input);
    }

    pub(crate) fn record_snapshot(&mut self, session_id: &str, items: &[InboxItem]) {
        // Mark known metadata absent until the snapshot proves it still
        // pending. Absent entries stop rendering and stop blocking FIFO
        // delivery, but their metadata survives for a late terminal event.
        for ((session, _), entry) in self.pending.iter_mut() {
            if session == session_id {
                entry.present = false;
            }
        }
        let base = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(items.len() as u64 + 1);
        for (index, item) in items.iter().enumerate() {
            let key = (session_id.to_string(), item.id.clone());
            if self.terminal.contains(&key) {
                continue;
            }
            if is_subagent_background_result(&item.text) {
                continue;
            }
            let seq = base.wrapping_add(index as u64);
            if let Some(entry) = self.pending.get_mut(&key) {
                entry.present = true;
                entry.seq = seq;
                if !item.text.is_empty() {
                    entry.item.text = item.text.clone();
                    if entry.input.text.is_empty() {
                        entry.input.text = item.text.clone();
                    }
                }
                if !item.delivery.is_empty() {
                    entry.item.delivery = item.delivery.clone();
                    entry.input.delivery = Some(item.delivery.clone());
                }
                entry.item.attachment_count = entry
                    .item
                    .attachment_count
                    .max(item.attachment_count)
                    .max(entry.input.attachments.len());
                let tagged_user = visible_snapshot(item);
                // Preserve explicit optimistic dismissal and synthetic/control
                // visibility; a snapshot restores presence/order only.
                entry.visible = entry.visible && tagged_user;
            } else {
                let input = input_from_snapshot(item);
                let visible = visible_snapshot(item);
                let snapshot_item = InboxItem {
                    session_id: session_id.to_string(),
                    ..item.clone()
                };
                self.pending.insert(
                    key,
                    PendingEntry {
                        input: input.clone(),
                        item: snapshot_item,
                        visible,
                        present: true,
                        seq,
                    },
                );
                self.remove_matching_local(session_id, &input);
            }
        }
        // Entries the snapshot omitted stop blocking FIFO delivery and cannot
        // resurrect on a duplicate event; their delivery metadata remains.
        for ((session, _), entry) in self.pending.iter_mut() {
            if session == session_id && !entry.present {
                entry.visible = false;
            }
        }
    }

    pub(crate) fn record_local(&mut self, session_id: &str, input: InboxInput) -> u64 {
        let token = self.next_local;
        self.next_local = self.next_local.wrapping_add(1);
        self.locals
            .entry(session_id.to_string())
            .or_default()
            .push_back((token, input));
        token
    }

    pub(crate) fn discard_local(&mut self, session_id: &str, token: u64) {
        let Some(locals) = self.locals.get_mut(session_id) else {
            return;
        };
        locals.retain(|(local, _)| *local != token);
        if locals.is_empty() {
            self.locals.remove(session_id);
        }
    }

    pub(crate) fn cancel(&mut self, session_id: &str, inbox_id: &str) {
        let key = (session_id.to_string(), inbox_id.to_string());
        if let Some(entry) = self.pending.remove(&key) {
            self.remove_matching_local(session_id, &entry.input);
        }
        self.terminal.insert(key);
    }

    /// Hide a pending chip optimistically while retaining metadata for
    /// delivery. Used by explicit Send now and Remove actions.
    pub(crate) fn dismiss(&mut self, session_id: &str, inbox_id: &str) -> bool {
        let key = (session_id.to_string(), inbox_id.to_string());
        if let Some(entry) = self.pending.get_mut(&key)
            && entry.visible
        {
            entry.visible = false;
            return true;
        }
        false
    }

    /// Restore a chip after a non-conflict mutation failure where the runtime
    /// still reports the item pending.
    pub(crate) fn restore_visible(&mut self, session_id: &str, inbox_id: &str) -> bool {
        let key = (session_id.to_string(), inbox_id.to_string());
        if let Some(entry) = self.pending.get_mut(&key)
            && entry.present
            && !entry.visible
            && visible_input(&entry.input)
        {
            entry.visible = true;
            return true;
        }
        false
    }

    /// Reconcile a successful prompt response like Source's
    /// `reconcileDeliveredPrompt`: a non-queue prompt that succeeded consumes
    /// matching non-queue pending entries instead of leaving a stale chip.
    pub(crate) fn reconcile_prompt(
        &mut self,
        session_id: &str,
        text: &str,
        delivery: Option<&str>,
    ) -> bool {
        if delivery == Some("queue") {
            return false;
        }
        let mut changed = false;
        for ((session, _), entry) in self.pending.iter_mut() {
            if session == session_id
                && entry.present
                && entry.visible
                && entry.input.kind == InboxInputKind::User
                && entry.input.text == text
                && entry.input.delivery.as_deref() != Some("queue")
            {
                entry.visible = false;
                changed = true;
            }
        }
        changed
    }

    pub(crate) fn take_delivered(
        &mut self,
        session_id: &str,
        inbox_id: &str,
        embedded: Option<InboxInput>,
    ) -> DeliveryResolution {
        let key = (session_id.to_string(), inbox_id.to_string());
        let cached = self.pending.remove(&key).map(|entry| entry.input);
        if let Some(input) = embedded.or(cached) {
            self.terminal.insert(key);
            self.remove_matching_local(session_id, &input);
            return DeliveryResolution::Input(input);
        }
        if self.terminal.contains(&key) {
            return DeliveryResolution::AlreadyHandled;
        }
        if let Some(locals) = self.locals.get_mut(session_id)
            && let Some((_, input)) = locals.pop_front()
        {
            if locals.is_empty() {
                self.locals.remove(session_id);
            }
            self.terminal.insert(key);
            return DeliveryResolution::Input(input);
        }
        // Delivery happened even though no local metadata survived (reconnect
        // gap or pre-connect admission). Tombstone the ID so a late enqueue or
        // prompt response cannot resurrect a queued chip; history rehydration
        // recovers the canonical row.
        self.terminal.insert(key);
        DeliveryResolution::Unknown
    }

    pub(crate) fn retire(&mut self, session_id: &str) {
        self.pending.retain(|(session, _), _| session != session_id);
        self.terminal.retain(|(session, _)| session != session_id);
        self.locals.remove(session_id);
        self.refresh_generation.remove(session_id);
    }

    fn remove_matching_local(&mut self, session_id: &str, input: &InboxInput) {
        let Some(locals) = self.locals.get_mut(session_id) else {
            return;
        };
        let index = locals
            .iter()
            .position(|(_, candidate)| {
                candidate.text == input.text && candidate.attachments == input.attachments
            })
            .or_else(|| {
                locals
                    .iter()
                    .position(|(_, candidate)| candidate.text == input.text)
            });
        if let Some(index) = index {
            locals.remove(index);
        }
        if locals.is_empty() {
            self.locals.remove(session_id);
        }
    }
}

pub(crate) fn input_for_prompt(
    text: &str,
    files: &[PromptFile],
    delivery: Option<&str>,
) -> InboxInput {
    InboxInput {
        kind: InboxInputKind::User,
        text: text.to_string(),
        attachments: files
            .iter()
            .filter_map(|file| {
                file.name
                    .clone()
                    .filter(|name| !name.is_empty())
                    .or_else(|| {
                        std::path::Path::new(&file.path)
                            .file_name()
                            .map(|name| name.to_string_lossy().into_owned())
                    })
            })
            .collect(),
        delivery: delivery
            .filter(|value| !value.is_empty())
            .map(str::to_string),
    }
}

/// Extract the inbox item ID returned by `POST /api/session/{id}/prompt`.
pub(crate) fn response_inbox_id(value: &Value) -> Option<String> {
    let data = value.get("data").unwrap_or(value);
    [
        "id",
        "inboxID",
        "inbox_id",
        "inboxId",
        "messageID",
        "messageId",
    ]
    .into_iter()
    .find_map(|key| {
        data.get(key)
            .or_else(|| value.get(key))
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_string)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(text: &str) -> InboxInput {
        InboxInput {
            kind: InboxInputKind::User,
            text: text.into(),
            attachments: Vec::new(),
            delivery: Some("queue".into()),
        }
    }

    fn item(id: &str, text: &str) -> InboxItem {
        InboxItem {
            id: id.into(),
            session_id: "ses_1".into(),
            text: text.into(),
            delivery: "queue".into(),
            kind: "user".into(),
            attachment_count: 0,
        }
    }

    fn delivered_text(tracker: &mut InboxTracker, session: &str, inbox_id: &str) -> Option<String> {
        match tracker.take_delivered(session, inbox_id, None) {
            DeliveryResolution::Input(input) => Some(input.text),
            DeliveryResolution::AlreadyHandled | DeliveryResolution::Unknown => None,
        }
    }

    fn unknown(tracker: &mut InboxTracker, session: &str, inbox_id: &str) -> bool {
        matches!(
            tracker.take_delivered(session, inbox_id, None),
            DeliveryResolution::Unknown
        )
    }

    #[test]
    fn enqueued_metadata_resolves_delivery_without_embedded_payload() {
        let mut tracker = InboxTracker::default();
        tracker.record_enqueued("ses_1", "msg_1", input("continue"));
        assert_eq!(
            delivered_text(&mut tracker, "ses_1", "msg_1").as_deref(),
            Some("continue")
        );
        assert!(!unknown(&mut tracker, "ses_1", "msg_1"));
        assert!(delivered_text(&mut tracker, "ses_1", "msg_1").is_none());
    }

    #[test]
    fn inbox_snapshot_seeds_missing_enqueue_metadata() {
        let mut tracker = InboxTracker::default();
        tracker.record_snapshot("ses_1", &[item("msg_snapshot", "from snapshot")]);
        assert_eq!(
            delivered_text(&mut tracker, "ses_1", "msg_snapshot").as_deref(),
            Some("from snapshot")
        );
    }

    #[test]
    fn local_fallback_is_consumed_once_and_cancelled_metadata_is_dropped() {
        let mut tracker = InboxTracker::default();
        let token = tracker.record_local("ses_1", input("local follow-up"));
        assert_eq!(
            delivered_text(&mut tracker, "ses_1", "msg_local").as_deref(),
            Some("local follow-up")
        );
        assert!(unknown(&mut tracker, "ses_1", "msg_other"));
        tracker.discard_local("ses_1", token);

        tracker.record_enqueued("ses_1", "msg_cancelled", input("drop me"));
        tracker.cancel("ses_1", "msg_cancelled");
        assert!(delivered_text(&mut tracker, "ses_1", "msg_cancelled").is_none());
        assert!(!unknown(&mut tracker, "ses_1", "msg_cancelled"));
        tracker.record_response("ses_1", "msg_cancelled", input("late response"));
        assert!(delivered_text(&mut tracker, "ses_1", "msg_cancelled").is_none());
    }

    #[test]
    fn enqueue_event_consumes_matching_provisional_local_entry() {
        let mut tracker = InboxTracker::default();
        let _ = tracker.record_local("ses_1", input("same text"));
        tracker.record_enqueued("ses_1", "msg_real", input("same text"));
        assert_eq!(
            delivered_text(&mut tracker, "ses_1", "msg_real").as_deref(),
            Some("same text")
        );
        assert!(unknown(&mut tracker, "ses_1", "msg_unknown"));
    }

    #[test]
    fn queued_input_detection_ignores_steer_controls_and_hidden_entries() {
        let mut tracker = InboxTracker::default();
        assert!(!tracker.has_queued_inputs("ses_1"));
        let mut steer = input("urgent");
        steer.delivery = Some("steer".into());
        tracker.record_enqueued("ses_1", "msg_steer", steer);
        assert!(!tracker.has_queued_inputs("ses_1"));
        tracker.record_enqueued("ses_1", "msg_queue", input("queued"));
        assert!(tracker.has_queued_inputs("ses_1"));
        assert!(!tracker.has_queued_inputs("ses_other"));
        tracker.record_enqueued(
            "ses_1",
            "msg_control",
            InboxInput {
                kind: InboxInputKind::Other,
                text: String::new(),
                attachments: Vec::new(),
                delivery: Some("queue".into()),
            },
        );
        assert!(tracker.dismiss("ses_1", "msg_queue"));
        assert!(!tracker.has_queued_inputs("ses_1"));
        assert!(tracker.restore_visible("ses_1", "msg_queue"));
        assert!(tracker.has_queued_inputs("ses_1"));
        tracker.cancel("ses_1", "msg_queue");
        assert!(!tracker.has_queued_inputs("ses_1"));
    }

    #[test]
    fn stale_inbox_refresh_snapshots_are_rejected() {
        let mut tracker = InboxTracker::default();
        let first = tracker.begin_refresh("ses_1");
        let second = tracker.begin_refresh("ses_1");
        assert!(!tracker.current_refresh("ses_1", first));
        assert!(tracker.current_refresh("ses_1", second));
        let stale = item("msg_stale", "stale");
        assert!(tracker
            .apply_snapshot("ses_1", first, std::slice::from_ref(&stale))
            .is_none());
        assert!(delivered_text(&mut tracker, "ses_1", "msg_stale").is_none());
        assert!(tracker
            .apply_snapshot("ses_1", second, std::slice::from_ref(&stale))
            .is_some());
        assert_eq!(
            delivered_text(&mut tracker, "ses_1", "msg_stale").as_deref(),
            Some("stale")
        );
    }

    #[test]
    fn delivered_snapshot_items_cannot_resurrect_queue_or_metadata() {
        let mut tracker = InboxTracker::default();
        tracker.record_enqueued("ses_1", "msg_delivered", input("shipped"));
        assert_eq!(tracker.visible_items("ses_1").len(), 1);
        assert_eq!(
            delivered_text(&mut tracker, "ses_1", "msg_delivered").as_deref(),
            Some("shipped")
        );
        assert!(tracker.visible_items("ses_1").is_empty());
        assert!(!tracker.has_queued_inputs("ses_1"));

        let generation = tracker.begin_refresh("ses_1");
        let snapshot = tracker
            .apply_snapshot(
                "ses_1",
                generation,
                &[item("msg_delivered", "shipped")],
            )
            .expect("current snapshot applies");
        assert!(
            snapshot.is_empty(),
            "a stale snapshot cannot re-add a delivered chip"
        );
        assert!(!tracker.has_queued_inputs("ses_1"));
        tracker.record_enqueued("ses_1", "msg_delivered", input("shipped"));
        tracker.record_response("ses_1", "msg_delivered", input("shipped"));
        assert!(tracker.visible_items("ses_1").is_empty());
        assert!(!tracker.has_queued_inputs("ses_1"));
    }

    #[test]
    fn unknown_delivery_tombstones_late_metadata_and_responses() {
        let mut tracker = InboxTracker::default();
        assert!(unknown(&mut tracker, "ses_1", "msg_late"));
        tracker.record_enqueued("ses_1", "msg_late", input("late enqueue"));
        tracker.record_response("ses_1", "msg_late", input("late response"));
        assert!(tracker.visible_items("ses_1").is_empty());
        assert!(!tracker.has_queued_inputs("ses_1"));
        assert!(!unknown(&mut tracker, "ses_1", "msg_late"));
        assert!(delivered_text(&mut tracker, "ses_1", "msg_late").is_none());
    }

    #[test]
    fn current_snapshot_removes_absent_chips_but_keeps_delivery_metadata() {
        let mut tracker = InboxTracker::default();
        tracker.record_enqueued("ses_1", "msg_gone", input("gone"));
        assert!(tracker.has_queued_inputs("ses_1"));
        let generation = tracker.begin_refresh("ses_1");
        let snapshot = tracker
            .apply_snapshot("ses_1", generation, &[])
            .expect("current snapshot applies");
        assert!(snapshot.is_empty());
        assert!(!tracker.has_queued_inputs("ses_1"));
        assert_eq!(
            delivered_text(&mut tracker, "ses_1", "msg_gone").as_deref(),
            Some("gone"),
            "delivery metadata survives after the queue snapshot drops the chip"
        );
    }

    #[test]
    fn synthetic_and_background_items_retain_metadata_without_rendering() {
        let mut tracker = InboxTracker::default();
        let mut synthetic = input("<system-reminder>Plan</system-reminder>");
        synthetic.kind = InboxInputKind::Synthetic;
        synthetic.delivery = None;
        tracker.record_enqueued("ses_1", "msg_synthetic", synthetic);
        tracker.record_enqueued(
            "ses_1",
            "msg_background",
            input("<background-result kind=\"subagent\">done</background-result>"),
        );
        assert!(tracker.visible_items("ses_1").is_empty());
        assert!(!tracker.has_queued_inputs("ses_1"));
        let generation = tracker.begin_refresh("ses_1");
        let snapshot = tracker
            .apply_snapshot(
                "ses_1",
                generation,
                &[
                    InboxItem {
                        kind: "synthetic".into(),
                        ..item("msg_snapshot_synth", "<system-reminder>Plan</system-reminder>")
                    },
                    item(
                        "msg_snapshot_bg",
                        "<background-result kind=\"subagent\">done</background-result>",
                    ),
                    item("msg_user", "visible"),
                ],
            )
            .expect("current snapshot applies");
        assert_eq!(
            snapshot.iter().map(|item| item.id.as_str()).collect::<Vec<_>>(),
            ["msg_user"]
        );
        assert_eq!(
            delivered_text(&mut tracker, "ses_1", "msg_synthetic").as_deref(),
            Some("<system-reminder>Plan</system-reminder>")
        );
        assert_eq!(
            delivered_text(&mut tracker, "ses_1", "msg_background").as_deref(),
            Some("<background-result kind=\"subagent\">done</background-result>")
        );
    }

    #[test]
    fn steer_and_non_queue_reconciliation_hide_chips_while_preserving_delivery() {
        let mut tracker = InboxTracker::default();
        tracker.record_enqueued("ses_1", "msg_steer", input("steer me"));
        let generation = tracker.begin_refresh("ses_1");
        let snapshot = tracker
            .apply_snapshot("ses_1", generation, &[item("msg_steer", "steer me")])
            .expect("current snapshot applies");
        assert_eq!(snapshot.len(), 1);
        assert!(tracker.dismiss("ses_1", "msg_steer"));
        assert!(tracker.visible_items("ses_1").is_empty());
        assert!(!tracker.has_queued_inputs("ses_1"));
        // A later authoritative snapshot still lists the steered item, but the
        // optimistic dismissal survives reconciliation.
        let generation = tracker.begin_refresh("ses_1");
        let snapshot = tracker
            .apply_snapshot("ses_1", generation, &[item("msg_steer", "steer me")])
            .expect("current snapshot applies");
        assert!(snapshot.is_empty());
        assert_eq!(
            delivered_text(&mut tracker, "ses_1", "msg_steer").as_deref(),
            Some("steer me")
        );

        tracker.record_enqueued("ses_1", "msg_immediate", {
            let mut immediate = input("same");
            immediate.delivery = None;
            immediate
        });
        assert_eq!(tracker.visible_items("ses_1").len(), 1);
        assert!(tracker.reconcile_prompt("ses_1", "same", None));
        assert!(tracker.visible_items("ses_1").is_empty());
        assert_eq!(
            delivered_text(&mut tracker, "ses_1", "msg_immediate").as_deref(),
            Some("same")
        );

        tracker.record_enqueued("ses_1", "msg_queue_same", input("same"));
        assert!(!tracker.reconcile_prompt("ses_1", "same", Some("queue")));
        assert_eq!(tracker.visible_items("ses_1").len(), 1);
    }

    #[test]
    fn prompt_response_visibility_matches_delivery_mode_and_order_is_fifo() {
        let mut tracker = InboxTracker::default();
        tracker.record_enqueued("ses_1", "msg_a", input("first"));
        tracker.record_enqueued("ses_1", "msg_b", input("second"));
        let mut steer = input("urgent");
        steer.delivery = Some("steer".into());
        tracker.record_response("ses_1", "msg_steer", steer);
        assert_eq!(
            tracker
                .visible_items("ses_1")
                .into_iter()
                .map(|item| item.id)
                .collect::<Vec<_>>(),
            ["msg_a", "msg_b"]
        );
        let mut immediate = input("now");
        immediate.delivery = None;
        tracker.record_response("ses_1", "msg_now", immediate);
        assert_eq!(tracker.visible_items("ses_1").len(), 2);
    }

    #[test]
    fn prompt_response_id_falls_back_to_direct_payload() {
        assert_eq!(
            response_inbox_id(&serde_json::json!({"data":{"id":"msg_1"}})).as_deref(),
            Some("msg_1")
        );
        assert_eq!(
            response_inbox_id(&serde_json::json!({"inboxID":"msg_2"})).as_deref(),
            Some("msg_2")
        );
        assert!(response_inbox_id(&Value::Null).is_none());
    }
}
