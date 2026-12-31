<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/gitdive-logo-dark.svg" />
    <source media="(prefers-color-scheme: light)" srcset="docs/assets/gitdive-logo.svg" />
    <img src="docs/assets/gitdive-logo.svg" alt="GitDive" width="320" />
  </picture>
</p>

<p align="center">
  Give your AI agent a mouse and keyboard for the Windows desktop over MCP.
</p>

<p align="center">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT%20%2F%20Apache--2.0-blue.svg" alt="License" /></a>
  <img src="https://img.shields.io/badge/platform-Windows%2010%2F11-0078D4.svg" alt="Platform" />
  <img src="https://img.shields.io/badge/protocol-MCP-111111.svg" alt="MCP" />
</p>

---

AI agents can already open tabs, click buttons, and fill forms inside a web browser. Once they leave the browser, though, they are stuck. They cannot click a desktop app, open the Start menu, or move your mouse.

**GitDive** fixes that. It is an open-source MCP server for Windows that lets an AI agent see your screen, move the cursor, click UI elements, and type text in any native desktop app.

While the agent is running, GitDive shows a small Notch at the top of your screen and a blue border around the workspace so you always know which agent is in control and whether it is working, thinking, or hit an error.

## What it does

- **Real mouse and keyboard control:** Moves the cursor, clicks, drags, scrolls, and types across Windows apps, handling multi-monitor and DPI scaling (`GetCursorPos` + Per-Monitor DPI).
- **UI Automation support:** Finds and clicks buttons or fields by name, control type, or automation ID via Windows UIA instead of guessing raw coordinates.
- **Visible agent status:** Shows the connected agent's name, provider icon, and state (`Working`, `Thinking`, `Error`) in a floating Notch, and hides automatically when the session stops.
- **Safety guard:** Locks out accidental physical mouse bumps during an automated run. Press `Esc` twice at any time to take back control.

## MCP Tools

| Tool | What it does |
| :--- | :--- |
| `desktop_snapshot` | Builds a compact UIA Shadow-DOM snapshot of a window without taking a screenshot. |
| `desktop_invoke` | Runs direct UIA patterns (`Invoke`, `Value`, `Toggle`, `Select`) on an element without moving the mouse. |
| `desktop_batch` | Executes a multi-step sequence inside one window with fail-fast stopping on error. |
| `desktop_workflow` | Saves, lists, and replays reusable app workflows across runs. |
| `desktop_ocr` | Reads text and finds targets on owner-drawn canvases using local OCR (with optional OmniParser V2 fallback). |
| `desktop_observe` | Takes a screenshot of all monitors, one monitor, or a cropped region, and returns screen geometry. |
| `desktop_act` | Runs `move`, `click`, `drag`, `scroll`, `text`, or `key`, with optional UIA targeting and position checks. |
| `desktop_locate` | Finds UI elements through Windows UI Automation without moving the mouse. |
| `desktop_uia` | Reads the UIA element tree under the cursor or inside a window. |
| `desktop_events` | Returns recent pointer and input events. |
| `desktop_stop` | Ends the current session and hides the Notch and border. |

## Getting Started

### Build from source

```powershell
npm install
npx @tauri-apps/cli build
```

### Add to your MCP client

Point your MCP client (Antigravity IDE, Claude Desktop, Cursor, etc.) to `gitdive.exe`:

```json
{
  "mcpServers": {
    "gitdive": {
      "command": "C:\\Users\\<USER>\\AppData\\Local\\GitDive\\gitdive.exe",
      "args": ["mcp"]
    }
  }
}
```

## Trademarks

Gemini, Claude, and ChatGPT names and logos belong to their respective owners (Google, Anthropic, OpenAI). GitDive displays them only to show which AI agent is connected, for a better user experience. They are not owned by this project, are not covered by its license, and GitDive is not affiliated with or endorsed by these companies. If a rights holder asks, the logo will be removed promptly.

## License

Licensed under either [Apache License, Version 2.0](LICENSE-APACHE) or [MIT License](LICENSE-MIT) at your option. See [LICENSE](LICENSE) and [NOTICE](NOTICE) for copyright and third-party attribution details.
