# CliTalkAgent 執行資料夾

這裡是正式運作中的 CliTalkAgent：後端 exe、啟動腳本與系統資料。
原始碼與開發文件在 開發資料夾（本 repo）；這裡的腳本由開發資料夾的部署腳本安裝，更新請改 `main\runtime\` 後重新部署。

## 操作

| 腳本 | 作用 |
|---|---|
| `start-backend.bat` | 啟動後端（`http://127.0.0.1:4318`） |
| `stop-backend.bat` | 停止後端 |
| `restart-all.bat` | 重啟後端與桌面視窗 |
| `start-desktop.bat` | 開桌面視窗 |
| `install-watchdog.bat` | 安裝每 5 分鐘檢查後端的排程 |

## 內容

| 位置 | 內容 |
|---|---|
| `.clitalk-rust\` | 系統資料：registry、記憶、排程、agent 工作目錄、log |
| `.run-data\` | 各版本 exe、版本紀錄、部署 log |
| `.env` | 執行設定（Discord／Telegram token 等） |
| `onnxruntime.dll` | 語意檢索的執行期函式庫 |
