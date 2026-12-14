pub const DEFAULT_LOCALE: &str = "zh-TW";
pub const FALLBACK_LOCALE: &str = "en-US";

pub fn translate<'a>(locale: &str, key: &'a str) -> &'a str {
    match (locale, key) {
        ("zh-TW", "app.title") => "CliTalkAgent",
        ("zh-TW", "status.connecting") => "連線中",
        ("zh-TW", "status.connected") => "已連線",
        ("zh-TW", "status.reconnecting") => "重新連線中",
        ("zh-TW", "status.failed") => "連線失敗",
        ("zh-TW", "butler.title") => "智能管家",
        ("zh-TW", "butler.intro") => "統一管理 session、任務與 Discord、Telegram、網頁訊息的入口。",
        ("zh-TW", "action.health") => "檢查核心",
        ("zh-TW", "composer.placeholder") => "傳送訊息給 Rust core...",
        ("zh-TW", "action.send") => "送出",
        ("zh-TW", "permission.auto") => "權限：自動",
        ("zh-TW", "permission.manual") => "權限：手動",
        ("zh-TW", "registry.sessions") => "Session",
        ("zh-TW", "registry.tasks") => "任務帳本",
        ("zh-TW", "registry.butlers") => "管家",
        ("zh-TW", "registry.recentTasks") => "最近任務",
        ("zh-TW", "registry.recentSessions") => "最近 Session",
        ("zh-TW", "table.source") => "表格",
        ("zh-TW", "defaults.untitled") => "未命名",
        ("en-US", "app.title") => "CliTalkAgent",
        ("en-US", "status.connecting") => "Connecting",
        ("en-US", "status.connected") => "Connected",
        ("en-US", "status.reconnecting") => "Reconnecting",
        ("en-US", "status.failed") => "Connection failed",
        ("en-US", "butler.title") => "Smart Butler",
        ("en-US", "butler.intro") => {
            "A single entry point for sessions, tasks, and messages from Discord, Telegram, and the web."
        }
        ("en-US", "action.health") => "Check core",
        ("en-US", "composer.placeholder") => "Send a message to Rust core...",
        ("en-US", "action.send") => "Send",
        ("en-US", "permission.auto") => "Permission: Auto",
        ("en-US", "permission.manual") => "Permission: Manual",
        ("en-US", "registry.sessions") => "Sessions",
        ("en-US", "registry.tasks") => "Task ledger",
        ("en-US", "registry.butlers") => "Butlers",
        ("en-US", "registry.recentTasks") => "Recent tasks",
        ("en-US", "registry.recentSessions") => "Recent sessions",
        ("en-US", "table.source") => "Table",
        ("en-US", "defaults.untitled") => "Untitled",
        _ if locale != FALLBACK_LOCALE => translate(FALLBACK_LOCALE, key),
        _ => key,
    }
}
