# CliTalkAgent

[English](README.md)

CliTalkAgent 把 Claude Code CLI（`claude`）變成在 Windows 上常駐的個人助理服務。
每個 agent 是一隻常駐的 `claude` 行程，可以從網頁面板、Discord 或 Telegram 跟它對話。
助理會記住學到的事，並把重複性的工作做成不耗 token 的程式。

## 功能

- **一人一隻常駐 agent**：每個 agent 是一隻在自己工作資料夾裡長時間運作的 `claude` 行程，後端透過 `stream-json` 事件跟它溝通。
- **三個入口**：網頁面板、Discord、Telegram。每位 Discord 或 Telegram 使用者有自己的 agent；用 `/link` 綁定的帳號共用同一份記憶。
- **記憶**：agent 會存下事實、評分、反思，並以語意檢索（本機 ONNX embedding）找回。每回合開始前自動注入相關記憶。內建 SQLite，可選用 PostgreSQL。
- **技能**：agent 可載入的簡短操作說明，agent 也能自己建立與修改。agent 建立但長期沒用的技能會先標成過期、再封存（封存前備份）；用 pin 標記的技能會一直保留。
- **自我回顧**：累積一定回合後，agent 回頭檢視對話，把值得留下的內容存成記憶或技能。
- **零 token 排程**：腳本排程依 cron 時間在沙箱中執行 Node.js，結果直接送到 Discord 或 Telegram，不經過 LLM。提示詞排程則定時送一則訊息給 agent。
- **工具工廠**：把重複的需求經過建置、安全審查、發佈，做成不耗 token 的工具。
- **MCP 管理**：在網頁面板新增、啟用或停用 MCP server 與 agent 工具。
- **配對**：新的網頁裝置、Discord 使用者、Telegram 使用者都要由擁有者以配對碼核可。
- **LLM 來源**：可用系統的 `claude` 登入或受管帳號；可開啟額度輪替，在某個帳號額度用完時把新回合移到另一個帳號。也支援 Codex CLI。
- **桌面殼**：可選用的 Tauri 視窗，附 Windows 系統匣圖示。

## 需求

- Windows 10 或 11
- [Rust toolchain](https://rustup.rs/)
- Node.js（腳本排程與網頁檢查會用到）
- 已安裝並登入的 Claude Code CLI（`claude --version` 可執行）
- 選用：Discord bot token、Telegram bot token

## 安裝

1. 選一個執行資料夾，例如 `C:\CliTalkAgent`，用來放程式與資料。請跟原始碼資料夾分開。
2. 設定一次執行資料夾（之後新開的終端機都讀得到）：

   ```powershell
   setx CLITALK_RUNTIME_DIR "C:\CliTalkAgent"
   ```

3. 把 `.env.example` 複製成 `C:\CliTalkAgent\.env`，只填你要用的項目。不填任何 token，網頁面板一樣可以用。
4. 在本 repo 開一個新的終端機，執行：

   ```powershell
   .\rebuild-restart-backend.bat
   ```

   腳本會建置後端，把 exe 與 `runtime\` 裡的腳本複製到執行資料夾，然後啟動後端。
5. 用瀏覽器開 `http://127.0.0.1:4318`。

更新時，拉下新的原始碼，再執行一次 `rebuild-restart-backend.bat`。你的資料、技能、工具與設定都會保留。

## 用法

### 網頁面板

- 在訊息框輸入文字就能跟 agent 對話，回覆會隨 agent 的進度即時顯示。
- 在設定裡管理 agent、技能、MCP server、工具、排程與 LLM 來源。

### 對話指令

| 指令 | 作用 |
|---|---|
| `/learn [主題]` | 請 agent 把剛才做的事存成技能 |
| `/link` | 取得一組綁定碼（5 分鐘內有效），把這個平台的帳號跟你其他帳號綁在一起 |
| `/link <綁定碼>` | 在另一個平台輸入綁定碼，兩個帳號之後共用同一份記憶 |

用戶端會攔截 `/` 時，可改用 `%learn`、`%link`。

### Discord 與 Telegram

1. 在 `.env` 填 `CLITALK_DISCORD_TOKEN` 與 `CLITALK_DISCORD_GUILD`，或填 `TELEGRAM_BOT_TOKEN`，然後重新啟動。
2. 新使用者傳訊息給 bot，會收到一組配對碼。
3. 擁有者請自己的 agent 列出或核可請求，例如「列出配對請求」或「核可 Telegram 配對碼 ABCD1234」。agent 會用 `list_discord_pairings`（同時列出 Discord 與 Telegram，每筆標明平台）與 `approve_discord_pairing`（Telegram 要帶 `platform: "telegram"`）。核可後，該使用者就能跟自己的 agent 對話。

每位使用者有各自的 agent 與工作資料夾。Telegram 只處理私訊，群組訊息會被忽略。

agent 可以傳檔案給 Discord 與 Telegram 使用者：在回覆裡寫 `[[attach: <檔案絕對路徑>]]`。只會送出該使用者 agent 工作區（或設定的工具輸出目錄）裡的檔案；Telegram 單檔上限 50 MB。

### 執行資料夾的腳本

安裝後放在執行資料夾。

| 腳本 | 作用 |
|---|---|
| `start-backend.bat` | 啟動後端 |
| `stop-backend.bat` | 停止後端 |
| `restart-all.bat` | 重啟後端與桌面視窗 |
| `start-desktop.bat` | 開啟桌面視窗 |
| `install-watchdog.bat` | 新增每 5 分鐘檢查後端的排程工作 |

## 設定

- 執行資料夾的 `.env`：token 與開關，所有鍵見 `.env.example`。行程環境變數優先於 `.env`。
- 執行資料夾的 `.clitalk-rust\config.json`：站台設定，例如 `timeZone`、`replyLanguage`、`defaultModel`、`subagentModel`、`port`（預設 `4318`）。
- 網頁與 API 需要存取 token。沒設 `CLITALK_AUTH_TOKEN` 時，系統會自動產生並存在資料資料夾。

## 開發

交付修改前，在本資料夾執行：

```powershell
cargo fmt --check
cargo test
cargo build
node --check web/app.js
```

## 授權

MIT，見 [LICENSE](LICENSE)。
