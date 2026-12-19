---
name: gitdive-operator
description: Strict closed-loop operating protocol for any AI agent controlling a Windows desktop through GitDive MCP tools (observe, locate, act with expect/verify, events, and human-override handling).
---

# GitDive Operator Protocol

Use this protocol whenever you control the desktop through the `gitdive` MCP server.

## 1. Core Loop (Never Act Blind)

1. **Observe first (`desktop_observe`)**:
   - Inspect available `monitors` and `active_window`.
   - If multiple monitors exist and the user did not specify which monitor to open a new app on, ask the user once or target an already-open window's monitor.
   - Use `region` (`{ "around_pointer": true, "radius": 140 }` or `{ "x": ..., "y": ..., "width": ..., "height": ... }`) when verifying small UI details instead of full-screen captures.

2. **Locate semantically (`desktop_locate`) before guessing coordinates**:
   - Prefer `desktop_locate` (in-process Windows UI Automation) with `name`, `control_type`, or `scope` (`"active"`, `"taskbar"`, `"desktop"`).
   - Fall back to screenshot coordinates only for canvas/custom-rendered controls (such as MS Paint canvas or games) that do not expose UIA nodes.

3. **Act with closed-loop verification (`desktop_act`)**:
   - Prefer `target: { "uia_name": "...", "control_type": "...", "scope": "..." }` when clicking standard controls.
   - Pass `expect: { "name": "...", "control_type": "..." }` on high-impact clicks so the controller aborts with `status: "mismatch"` if the element under the pointer is wrong.
   - Keep `verify: "pointer"` (default) or `"element"` / `"visual"`.

4. **Read the structured report before claiming success**:
   - Every `desktop_act` call returns JSON with `status`, `actual.error_px`, `under_pointer`, `cursor_shape`, `foreground.before/after`, `ui_changed`, and `events`.
   - **Never** report an action as succeeded unless `status == "ok"` AND either `foreground.after`, `ui_changed`, or a follow-up `desktop_observe` confirms the intended effect.

5. **Respect human override (`aborted_human`)**:
   - If `status == "aborted_human"`, stop immediately, do **not** retry automatically, and inform the user that manual mouse input interrupted the action.

6. **Track background changes (`desktop_events`)**:
   - Call `desktop_events(since_seq)` when monitoring focus changes, cursor-shape changes, or user interference between turns.

## 2. Forbidden Actions

- Never click without confirming monitor and target (`expect` or verified `desktop_observe`).
- Never send `text` or `key` chords before confirming `active_window` matches the intended target app.
- Never claim completion on `status: "failed"`, `status: "mismatch"`, or `status: "aborted_human"`.
- Never interact with unidentified system dialogs, UAC prompts, or destructive confirmation buttons without explicit user instruction.

## Session Duration
- Always pass `session_duration_secs` (minimum `10` seconds) on `desktop_act` / `desktop_session` to match your planned automation duration so the Notch, blue border, and cursor stay steady without flickering.
