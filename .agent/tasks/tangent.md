# Tangent conversations

## Goal
Let the user detour from any message into a side conversation that:
- has the full parent context **without re-sending or re-reading it** (same runtime session),
- never appears in the main transcript while it is live,
- disappears from the model's history when ended, leaving the main conversation exactly as it was.

## Mechanism
The runtime already supports revert at a message boundary (`stage_revert(messageID, files)` +
`commit_revert`), used by the composer's revert flow: after commit the engine re-opens the session
and the transcript is re-read from the runtime. A tangent therefore is:
1. record the boundary = id of the last message before the tangent,
2. send the tangent prompts to the SAME session,
3. filter everything after the boundary out of the main transcript view,
4. on end: revert to the boundary (files = false: keep any edits the tangent made? decide below),
5. on success the runtime's history no longer contains the tangent messages.

## Decisions
- Files: tangent ends with `files: false`. A tangent is for questions; if the model edited files we do
  not silently discard the user's working tree. (Open question for user.)
- Unfinished tangent (quit/crash): boundary persisted per session; on load the app completes the
  revert, because leaving the messages in history is exactly the pollution the feature exists to avoid.
- Boundary must sit on a completed assistant message; a tangent cannot end mid-stream (wait for idle).

## Slices
1. Engine/state: tangent boundary store (persisted), `EndTangent` command driving revert on the
   boundary with a files flag, recovery on session open, engine tests with the fake runtime.
2. UI: message `...` menu (Copy / Save / Go off on a tangent), tangent sheet with the branched-from
   excerpt, own transcript + composer, main-transcript filtering, Back control.
3. Adversarial review: leakage (tangent rows in main view), token duplication (no context resend),
   revert failure recovery, multi-panel/session isolation.
