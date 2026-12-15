# CliTalkAgent

[繁體中文](README.zh-TW.md)

CliTalkAgent hosts the Claude Code CLI (`claude`) as a personal assistant service on Windows.
Each agent is one resident `claude` process. You talk to it from the web panel, Discord, or Telegram.
The assistant remembers what it learns and turns repeated work into programs that use no tokens.

## Features

- **One resident agent per person**: each agent is a long-running `claude` process in its own workspace folder. The backend talks to it over `stream-json` events.
- **Three entrances**: the web panel, Discord, and Telegram. Each Discord or Telegram user gets their own agent. Accounts linked with `/link` share one memory.
- **Memory**: the agent saves facts, scores them, reflects on them, and recalls them by meaning (local ONNX embeddings). Relevant memory is injected before each turn. SQLite is built in; PostgreSQL is optional.
- **Skills**: short instructions the agent can load. The agent can create and update its own skills. Unused agent-made skills are marked stale and then archived (with a backup). Pin a skill to keep it.
- **Self-review**: after some turns, the agent reviews the conversation and saves memory or skills.
- **Zero-token schedules**: script schedules run sandboxed Node.js on a cron timer and send results to Discord or Telegram without an LLM call. Prompt schedules send a message to the agent on a timer.
- **Tool factory**: turn a repeated request into a token-free tool through build, security review, and publish steps.
- **MCP management**: add, enable, or disable MCP servers and agent tools from the web panel.
- **Pairing**: new web devices, Discord users, and Telegram users must be approved by the owner with a pairing code.
- **LLM sources**: use the system `claude` login or managed accounts. Optional quota failover moves new turns to another account when one is exhausted. The Codex CLI is also supported.
- **Desktop shell**: an optional Tauri window with a Windows tray icon.

## Requirements

- Windows 10 or 11
- [Rust toolchain](https://rustup.rs/)
- Node.js (for script schedules and the web checks)
- Claude Code CLI installed and logged in (`claude --version`)
- Optional: a Discord bot token, a Telegram bot token

## Install

1. Choose a runtime folder, for example `C:\CliTalkAgent`. It holds the program and its data. Keep it separate from the source folder.
2. Set the runtime folder once (new terminals read it):

   ```powershell
   setx CLITALK_RUNTIME_DIR "C:\CliTalkAgent"
   ```

3. Copy `.env.example` to `C:\CliTalkAgent\.env`. Fill in only what you use. With no tokens, the web panel still works.
4. Open a new terminal in this repository and run:

   ```powershell
   .\rebuild-restart-backend.bat
   ```

   The script builds the backend, copies the exe and the scripts in `runtime\` to the runtime folder, and starts the backend.
5. Open `http://127.0.0.1:4318` in a browser.

To update, pull the new source and run `rebuild-restart-backend.bat` again. Your data, skills, tools, and settings are kept.

## Usage

### Web panel

- Type in the message box to talk to your agent. Replies stream in as the agent works.
- Use the settings to manage agents, skills, MCP servers, tools, schedules, and LLM sources.

### Chat commands

| Command | What it does |
|---|---|
| `/learn [topic]` | Ask the agent to save what it just did as a skill |
| `/link` | Get a code (valid for 5 minutes) to link this platform account to your other accounts |
| `/link <code>` | Enter the code on another platform; both accounts then share one memory |

`%learn` and `%link` also work, for clients that capture `/`.

### Discord and Telegram

1. Put `CLITALK_DISCORD_TOKEN` and `CLITALK_DISCORD_GUILD`, or `TELEGRAM_BOT_TOKEN`, in `.env`, then restart.
2. A new user sends a message to the bot and receives a pairing code.
3. The owner asks their own agent to list or approve requests, for example "list pairing requests" or "approve Telegram pairing code ABCD1234". The agent uses `list_discord_pairings` (lists Discord and Telegram, each entry marked with its platform) and `approve_discord_pairing` (with `platform: "telegram"` for Telegram). After that, the user talks to their own agent.

Each user gets a separate agent and workspace. On Telegram, only private chats are handled; group messages are ignored.

The agent can send files to Discord and Telegram users: it writes `[[attach: <absolute path>]]` in its reply. Only files in that user's agent workspace (or a configured tool output folder) are sent. On Telegram, one file can be at most 50 MB.

### Runtime scripts

These are in the runtime folder after install.

| Script | What it does |
|---|---|
| `start-backend.bat` | Start the backend |
| `stop-backend.bat` | Stop the backend |
| `restart-all.bat` | Restart the backend and the desktop window |
| `start-desktop.bat` | Open the desktop window |
| `install-watchdog.bat` | Add a scheduled task that checks the backend every 5 minutes |

## Configuration

- `.env` in the runtime folder: tokens and switches. See `.env.example` for all keys. Process environment variables win over `.env`.
- `.clitalk-rust\config.json` in the runtime folder: site settings such as `timeZone`, `replyLanguage`, `defaultModel`, `subagentModel`, and `port` (default `4318`).
- The web and API need an access token. If `CLITALK_AUTH_TOKEN` is not set, one is made and kept in the data folder.

## Development

Run these in this folder before you deliver a change:

```powershell
cargo fmt --check
cargo test
cargo build
node --check web/app.js
```

## License

MIT. See [LICENSE](LICENSE).
