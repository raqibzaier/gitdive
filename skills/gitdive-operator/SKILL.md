---
name: gitdive-operator
description: Fast Zero-VM operating protocol for any AI agent controlling a Windows desktop through GitDive MCP tools (prefer snapshot/invoke/batch/workflow/ocr over screenshot loops, with closed-loop observe/act fallback and human-override safety).
---

# GitDive Operator Protocol

Use this protocol whenever you control the desktop through the `gitdive` MCP server.

## 1. Prefer the Fast Zero-VM Path First

Always start with semantic UI Automation and direct pattern execution before taking screenshots or moving the mouse:

1. **Snapshot the window (`desktop_snapshot`)**:
   - Returns a compact UIA Shadow-DOM tree of the target window with element refs, names, control types, automation IDs, and supported UIA patterns — no screenshot required.
   - Use this first to inspect controls instead of `desktop_observe`.

2. **Invoke patterns directly (`desktop_invoke`)**:
   - Act on elements from the snapshot using direct Windows UIA patterns (`Invoke`, `Value`, `Toggle`, `Select`) with zero cursor movement and zero coordinate guessing.
   - Use `desktop_invoke` for buttons, text inputs, checkboxes, tabs, list items, and dialogs whenever the control exposes a pattern.

3. **Batch multi-step flows (`desktop_batch`)**:
   - Combine sequential steps inside the same window into a single `desktop_batch` call for safe, fail-fast execution.
   - If any step fails or mismatches, execution stops immediately and reports which step failed without continuing blindly.

4. **Reuse app workflows (`desktop_workflow`)**:
   - Save proven multi-step sequences with `desktop_workflow` so they can be listed and replayed across runs instead of re-discovering the UI every time.

5. **Read owner-drawn canvases (`desktop_ocr`)**:
   - For custom-rendered or owner-drawn surfaces that do not expose UIA nodes, use `desktop_ocr` (local OCR, with optional OmniParser V2 fallback) to locate visible text and targets without immediately falling back to manual coordinate guesses.

### Concrete Example: `CASTeR.exe`

To select **Depth vs. Moisture Content** and click **OK** inside `CASTeR.exe`:

1. Call `desktop_snapshot` targeting `CASTeR.exe` to get the Shadow-DOM refs for the list/tree item `Depth vs. Moisture Content` and the `OK` button.
2. Call `desktop_batch` (or two `desktop_invoke` calls) using direct UIA patterns:
   - Step 1: `desktop_invoke` (`Select` pattern) on `Depth vs. Moisture Content`.
   - Step 2: `desktop_invoke` (`Invoke` pattern) on `OK`.
3. No mouse movement, no screenshot loop, and if Step 1 fails to match, Step 2 does not run.
4. If you repeat this flow across runs, save it with `desktop_workflow` and replay it next time.

## 2. Visual Fallback Loop (When Semantic Execution Isn't Enough)

Fall back to `desktop_observe` -> `desktop_act` **only** when UIA pattern execution is unavailable, a custom canvas requires pointer/drag input, or visual confirmation is required:

1. **Observe first (`desktop_observe`)**:
   - Inspect available `monitors` and `active_window`.
   - If multiple monitors exist and the user did not specify which monitor to open a new app on, ask the user once or target an already-open window's monitor.
   - Use `region` (`{ "around_pointer": true, "radius": 140 }` or `{ "x": ..., "y": ..., "width": ..., "height": ... }`) when verifying small UI details instead of full-screen captures.

2. **Locate semantically (`desktop_locate`) before guessing coordinates**:
   - Prefer `desktop_locate` (in-process Windows UI Automation) with `name`, `control_type`, or `scope` (`"active"`, `"taskbar"`, `"desktop"`).
   - Use `desktop_ocr` or screenshot coordinates only for canvas/custom-rendered controls (such as MS Paint canvas or games) that do not expose UIA nodes.

3. **Act with closed-loop verification (`desktop_act`)**:
   - Prefer `target: { "uia_name": "...", "control_type": "...", "scope": "..." }` when clicking standard controls.
   - Pass `expect: { "name": "...", "control_type": "..." }` on high-impact clicks so the controller aborts with `status: "mismatch"` if the element under the pointer is wrong.
   - Keep `verify: "pointer"` (default) or `"element"` / `"visual"`.

4. **Read the structured report before claiming success**:
   - Every `desktop_act` call returns JSON with `status`, `actual.error_px`, `under_pointer`, `cursor_shape`, `foreground.before/after`, `ui_changed`, and `events`.
   - **Never** report an action as succeeded unless `status == "ok"` AND either `foreground.after`, `ui_changed`, or a follow-up `desktop_snapshot` / `desktop_observe` confirms the intended effect.

5. **Respect human override (`aborted_human`)**:
   - If `status == "aborted_human"`, stop immediately, do **not** retry automatically, and inform the user that manual mouse input interrupted the action.

6. **Track background changes (`desktop_events`)**:
   - Call `desktop_events(since_seq)` when monitoring focus changes, cursor-shape changes, or user interference between turns.

## 3. Forbidden Actions

- Never fall back to screenshot + raw coordinates before checking `desktop_snapshot` / `desktop_invoke`.
- Never click without confirming monitor and target (`expect` or verified `desktop_snapshot` / `desktop_observe`).
- Never send `text` or `key` chords before confirming `active_window` matches the intended target app.
- Never claim completion on `status: "failed"`, `status: "mismatch"`, or `status: "aborted_human"`.
- Never interact with unidentified system dialogs, UAC prompts, or destructive confirmation buttons without explicit user instruction.

## Session Duration
- Always pass `session_duration_secs` (minimum `10` seconds) on `desktop_act` / `desktop_session` to match your planned automation duration so the Notch, blue border, and cursor stay steady without flickering.
