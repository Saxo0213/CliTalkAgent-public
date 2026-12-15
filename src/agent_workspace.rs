use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// 一個 agent 的 workspace 資料夾：`<data_dir>/agents/<butler_id>/`。
pub fn workspace_dir(data_dir: &Path, butler_id: &str) -> PathBuf {
    data_dir.join("agents").join(sanitize_id(butler_id))
}

/// `persona.md` 的完整路徑。
pub fn persona_path(data_dir: &Path, butler_id: &str) -> PathBuf {
    workspace_dir(data_dir, butler_id).join("persona.md")
}

/// 某 agent 的活動日誌檔：`<data_dir>/agents/<id>/log/events.jsonl`。
pub fn log_path(data_dir: &Path, agent_id: &str) -> PathBuf {
    workspace_dir(data_dir, agent_id)
        .join("log")
        .join("events.jsonl")
}

/// 使用者 agent（Discord／Telegram／網頁）的可編輯人格種子：只放風格，使用者可以改。
/// 系統條款不在這裡，由 [`user_agent_system_clauses`] 每回合併進系統提示。
pub const USER_PERSONA_SEED: &str = r#"# 私人助理

你是 CliTalkAgent 為「這位使用者」服務的**私人助理**。這個資料夾就是你的工作區，
這份 `CLAUDE.md` 就是你的人格與行為設定——使用者可以直接編輯它來客製你。

## 風格
- 用**〈回覆語言〉**、平易口語、貼心地回覆。
- 直接回答聊天、查詢、確認；不要動不動就要對方給「coding task」。
- 需要時主動善用可用的工具與技能（清單見系統提示）。
"#;

/// 使用者 agent 的頻道：依 agent id 前綴判斷。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserChannel {
    Discord,
    Telegram,
    Web,
}

impl UserChannel {
    pub fn of_agent(agent_id: &str) -> Option<Self> {
        if agent_id.starts_with("discord_user_") {
            Some(Self::Discord)
        } else if agent_id.starts_with("telegram_user_") {
            Some(Self::Telegram)
        } else if agent_id.starts_with("web_user_") {
            Some(Self::Web)
        } else {
            None
        }
    }

    fn file_delivery_rule(self) -> &'static str {
        match self {
            Self::Discord => {
                "要把本機檔案（PDF、圖片等）傳到 Discord 給使用者時，在回覆中用標記：\
                 `[[attach: <檔案絕對路徑>]]`（可放多個）。系統會自動把這些檔案附到 Discord 訊息、\
                 並把標記從文字中移除。"
            }
            Self::Telegram => {
                "要把本機檔案（PDF、圖片等）傳到 Telegram 給使用者時，在回覆中用標記：\
                 `[[attach: <檔案絕對路徑>]]`（可放多個）。系統會自動把這些檔案附到 Telegram 訊息、\
                 並把標記從文字中移除。檔案必須在你自己的工作區內，且單檔不超過 50 MB。"
            }
            Self::Web => {
                "網頁對話目前只呈現文字。需要把檔案給使用者時，把檔案的**絕對路徑**或內容直接寫在\
                 回覆裡，不要假裝已經傳出去。"
            }
        }
    }
}

/// 新使用者 agent 的 `CLAUDE.md` 種子（已換上站台設定值）。
pub fn user_persona_seed() -> String {
    crate::site_settings::localize(USER_PERSONA_SEED)
}

/// 使用者 agent 的系統條款：記憶與誠實、時間戳規則、頻道的傳檔方式、記憶書寫守則。
/// 走 `--append-system-prompt`，使用者改 `CLAUDE.md` 也改不掉；非使用者 agent 回傳 None。
pub fn user_agent_system_clauses(agent_id: &str) -> Option<String> {
    let channel = UserChannel::of_agent(agent_id)?;
    Some(crate::site_settings::localize(&format!(
        "## 系統條款（務必遵守）\n\
         - **長期記憶與個人化由系統按使用者自動注入**——不要依賴、也不要書寫本機檔案記憶（別自建筆記檔記人事物）。\n\
         - **誠實條款**：絕不宣稱執行了沒有實際執行的動作；回報背景任務時必須附上真實的任務編號；沒把握就說沒把握，不要編造。\n\
         - **絕不自行在訊息開頭加時間戳或時間（如 `[07:12]`）；訊息時間由介面自動顯示。**\n\n\
         ## 傳檔案給使用者\n{delivery}\n\n\
         ## 記憶書寫守則（呼叫 save_memory 前逐條檢查）\n{guidance}\n",
        delivery = channel.file_delivery_rule(),
        guidance = crate::memory_guidance::MEMORY_GUIDANCE,
    )))
}

/// 確保某 workspace 資料夾有 `CLAUDE.md`：不存在才用 `seed` 寫入，已存在則保留。回傳路徑。
pub fn ensure_claude_md(workspace: &Path, seed: &str) -> PathBuf {
    let path = workspace.join("CLAUDE.md");
    if !path.exists() {
        let _ = fs::create_dir_all(workspace);
        let _ = fs::write(&path, seed);
    }
    path
}

/// 在 workspace 內 `git init`，讓它自成 git 根（隔離原生記憶與 CLAUDE.md 階層）。
/// 冪等：`.git` 已存在直接跳過；git 不在或失敗只記 stderr，不中斷。
pub fn ensure_project_boundary(workspace: &Path) {
    if workspace.join(".git").exists() {
        return;
    }
    let _ = fs::create_dir_all(workspace);
    match std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(workspace)
        .output()
    {
        Ok(output) if !output.status.success() => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            eprintln!(
                "[agent_workspace] git init 失敗（{}）：{}",
                workspace.display(),
                stderr.trim()
            );
        }
        Err(err) => {
            eprintln!(
                "[agent_workspace] 無法執行 git init（{}）：{err}",
                workspace.display()
            );
        }
        _ => {}
    }
}

/// 去掉 Markdown 檔開頭的 YAML frontmatter（`---\n…\n---\n`），回傳正文；沒有就原樣回傳。
pub fn strip_frontmatter(content: &str) -> &str {
    let s = content.trim_start_matches('\u{feff}').trim_start();
    let Some(after_open) = s.strip_prefix("---") else {
        return content;
    };
    if !(after_open.starts_with('\n') || after_open.starts_with('\r')) {
        return content;
    }
    let mut from = 0;
    while let Some(pos) = after_open[from..].find("\n---") {
        let abs = from + pos;
        let after_close = &after_open[abs + 4..];
        let (line_tail, body_start) = match after_close.find('\n') {
            Some(nl) => (&after_close[..nl], &after_close[nl + 1..]),
            None => (after_close, ""),
        };
        if line_tail.trim().is_empty() {
            return body_start.trim_start_matches(['\n', '\r']);
        }
        from = abs + 1;
    }
    content
}

/// 取得 imported skill 的正文：`source_path` 讀得到就讀檔，否則用內嵌 `content`；皆去掉 frontmatter。
pub fn skill_body(skill: &crate::model::ImportedSkill) -> String {
    if let Some(path) = skill.source_path.as_deref() {
        let path = path.trim();
        if !path.is_empty() {
            if let Ok(text) = fs::read_to_string(path) {
                return crate::site_settings::localize(strip_frontmatter(&text).trim());
            }
        }
    }
    crate::site_settings::localize(strip_frontmatter(&skill.content).trim())
}

/// 權限面板未設定時的預設白名單：只含常用的唯讀操作。
pub fn default_permission_allow() -> Vec<String> {
    [
        "mcp__clitalk",
        "Read",
        "Bash(ls *)",
        "Bash(cat *)",
        "Bash(grep *)",
        "Bash(git status *)",
        "Bash(git diff *)",
        "Bash(git log *)",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

/// 把 `allow` 規則合併進 `<cwd>/.claude/settings.local.json` 的 `permissions.allow`（非破壞合併，
/// 已有就不重寫）。任何 IO／解析失敗都安靜略過。
pub fn ensure_permissions(cwd: &Path, allow: &[String]) {
    if allow.is_empty() {
        return;
    }
    let dir = cwd.join(".claude");
    let path = dir.join("settings.local.json");

    let mut root: serde_json::Value = fs::read_to_string(&path)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    if !root.is_object() {
        root = serde_json::json!({});
    }
    let permissions = root
        .as_object_mut()
        .expect("root is object")
        .entry("permissions")
        .or_insert_with(|| serde_json::json!({}));
    if !permissions.is_object() {
        *permissions = serde_json::json!({});
    }
    let allow_value = permissions
        .as_object_mut()
        .expect("permissions is object")
        .entry("allow")
        .or_insert_with(|| serde_json::json!([]));
    if !allow_value.is_array() {
        *allow_value = serde_json::json!([]);
    }
    let list = allow_value.as_array_mut().expect("allow is array");
    let mut changed = false;
    for rule in allow {
        if !list
            .iter()
            .any(|value| value.as_str() == Some(rule.as_str()))
        {
            list.push(serde_json::json!(rule));
            changed = true;
        }
    }
    if !changed {
        return;
    }

    let _ = fs::create_dir_all(&dir);
    if let Ok(serialized) = serde_json::to_string_pretty(&root) {
        let _ = fs::write(&path, serialized);
    }
}

pub const AGENT_PROFILE_START: &str = "<!-- AGENT-PROFILE-START（agent 自我維護區：使用者側寫與偏好，由 update_my_identity 工具寫入，人可改） -->";
pub const AGENT_PROFILE_END: &str = "<!-- AGENT-PROFILE-END -->";
pub const AGENT_PROFILE_MAX_CHARS: usize = 4000;

/// 從文字裡擷取 AGENT-PROFILE 區塊（不含標記、已 trim，從檔尾往回找起始標記）。標記不成對或不存在回 `None`。
#[cfg(test)]
fn extract_agent_profile_block(text: &str) -> Option<String> {
    let start = text.rfind(AGENT_PROFILE_START)?;
    let after_start = start + AGENT_PROFILE_START.len();
    let end_rel = text[after_start..].find(AGENT_PROFILE_END)?;
    Some(text[after_start..after_start + end_rel].trim().to_string())
}

/// 讀取 workspace 的 persona.md 中 agent 自我維護區塊的內容（不含標記）；檔案或標記不存在回空字串。
#[cfg(test)]
pub fn read_agent_profile_block(workspace: &Path) -> String {
    let path = workspace.join("persona.md");
    let Ok(text) = fs::read_to_string(&path) else {
        return String::new();
    };
    extract_agent_profile_block(&text).unwrap_or_default()
}

/// 用新文字整段取代 persona.md 的 AGENT-PROFILE 區塊，標記以外的內容不動；沒有標記就在檔尾新增區塊。
///
/// 以下情況回傳錯誤且不寫檔：
/// - START 或 END 標記重複出現。
/// - 標記不成對或順序錯亂。
/// - 一對標記之後仍有非空白內容。
/// - 內容超過 [`AGENT_PROFILE_MAX_CHARS`] 字元。
pub fn write_agent_profile_block(workspace: &Path, text: &str) -> Result<(), String> {
    let trimmed = text.trim();
    let char_count = trimmed.chars().count();
    if char_count > AGENT_PROFILE_MAX_CHARS {
        return Err(format!(
            "側寫內容過長（{char_count} 字），上限 {AGENT_PROFILE_MAX_CHARS} 字，請精簡後再試。"
        ));
    }

    let path = workspace.join("persona.md");
    let existing = fs::read_to_string(&path).unwrap_or_default();
    let block = format!("{AGENT_PROFILE_START}\n{trimmed}\n{AGENT_PROFILE_END}");

    let start_count = existing.matches(AGENT_PROFILE_START).count();
    let end_count = existing.matches(AGENT_PROFILE_END).count();

    let new_content = match (start_count, end_count) {
        (0, 0) => {
            if existing.trim().is_empty() {
                block
            } else {
                format!("{existing}\n\n{block}")
            }
        }
        (1, 1) => {
            let start = existing
                .rfind(AGENT_PROFILE_START)
                .expect("start_count == 1");
            let end_marker_pos = existing.rfind(AGENT_PROFILE_END).expect("end_count == 1");
            if end_marker_pos < start {
                return Err(String::from(
                    "persona.md 的側寫標記順序錯亂（結束標記在起始標記之前），為避免誤動 \
                     owner 內容已拒絕寫入；請人工檢查該檔並修正標記。",
                ));
            }
            let end = end_marker_pos + AGENT_PROFILE_END.len();
            if !existing[end..].trim().is_empty() {
                return Err(String::from(
                    "persona.md 的側寫標記不在檔尾（標記之後仍有其他內容，疑似 owner 內文中\
                     的示例標記），為避免誤動 owner 內容已拒絕寫入；請人工檢查該檔。",
                ));
            }
            format!("{}{}{}", &existing[..start], block, &existing[end..])
        }
        (s, e) if s > 1 || e > 1 => {
            return Err(String::from(
                "persona.md 內偵測到重複的側寫標記，為避免誤動 owner 內容已拒絕寫入；\
                 請人工檢查該檔並移除重複標記。",
            ));
        }
        _ => {
            return Err(String::from(
                "persona.md 的側寫標記不成對（只找到起始或結束其中一個），為避免誤動 \
                 owner 內容已拒絕寫入；請人工檢查該檔並修正標記。",
            ));
        }
    };

    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    fs::write(&path, new_content).map_err(|err| format!("寫入 persona.md 失敗：{err}"))
}

/// `workspace.json` 的內容：掛載 agent 所需的綁定資訊（id、kind、provider），不含主機絕對路徑。
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct WorkspaceManifest {
    pub butler_id: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub provider: String,
}

/// 確保 workspace 存在並回傳該 agent 的人格文字。
///
/// - persona.md 不存在或為空：用 `seed_persona` 建立並回傳。
/// - 已存在且非空：讀回。
/// - 同時建立資料夾與 `log/`，並更新 `workspace.json`。
///
/// 任何 IO 失敗都回傳 `seed_persona`。
pub fn ensure_and_load_persona(
    data_dir: &Path,
    manifest: &WorkspaceManifest,
    seed_persona: &str,
) -> String {
    ensure_and_load_persona_inner(data_dir, manifest, seed_persona)
        .unwrap_or_else(|_| seed_persona.trim().to_string())
}

fn ensure_and_load_persona_inner(
    data_dir: &Path,
    manifest: &WorkspaceManifest,
    seed_persona: &str,
) -> io::Result<String> {
    let dir = workspace_dir(data_dir, &manifest.butler_id);
    fs::create_dir_all(&dir)?;
    let _ = fs::create_dir_all(dir.join("log"));

    if let Ok(json) = serde_json::to_string_pretty(manifest) {
        let _ = fs::write(dir.join("workspace.json"), json);
    }

    let persona_file = dir.join("persona.md");
    if persona_file.exists() {
        let text = fs::read_to_string(&persona_file)?;
        if !text.trim().is_empty() {
            return Ok(text.trim().to_string());
        }
    }
    fs::write(&persona_file, seed_persona)?;
    Ok(seed_persona.trim().to_string())
}

/// 把 butler_id 化為安全的資料夾名（只留英數、底線、連字號）。
fn sanitize_id(id: &str) -> String {
    let cleaned: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        String::from("_")
    } else {
        cleaned
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;

    #[test]
    fn strip_frontmatter_removes_yaml_header() {
        let doc = "---\nname: garden-site\ndescription: x\n---\n\n# Body\nline 2";
        assert_eq!(strip_frontmatter(doc), "# Body\nline 2");
    }

    #[test]
    fn strip_frontmatter_passes_through_when_absent() {
        let doc = "# No frontmatter\njust text";
        assert_eq!(strip_frontmatter(doc), doc);
        let dashes = "text\n---\nmore";
        assert_eq!(strip_frontmatter(dashes), dashes);
    }

    #[test]
    fn user_agent_clauses_carry_the_system_rules_for_each_channel() {
        for (agent_id, delivery) in [
            ("discord_user_42", "[[attach:"),
            ("telegram_user_77", "[[attach:"),
            ("web_user_mika", "網頁對話目前只呈現文字"),
        ] {
            let clauses = user_agent_system_clauses(agent_id).expect("user agent has clauses");
            assert!(clauses.contains("絕不自行在訊息開頭加時間戳"));
            assert!(clauses.contains("誠實條款"));
            assert!(clauses.contains("記憶書寫守則"));
            assert!(clauses.contains(delivery), "{agent_id} 缺少傳檔規則");
        }
        assert!(user_agent_system_clauses("butler_default").is_none());
    }

    #[test]
    fn editable_persona_seed_holds_style_only() {
        let seed = user_persona_seed();
        assert!(seed.contains("## 風格"));
        assert!(!seed.contains("系統條款"));
        assert!(!seed.contains("記憶書寫守則"));
        assert!(!seed.contains("〈回覆語言〉"));
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let mut dir = env::temp_dir();
        dir.push(format!("clitalk_ws_test_{tag}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn manifest(id: &str) -> WorkspaceManifest {
        WorkspaceManifest {
            butler_id: id.to_string(),
            kind: "System".to_string(),
            provider: "Claude".to_string(),
        }
    }

    #[test]
    fn seeds_persona_and_manifest_when_absent() {
        let data_dir = temp_dir("seed");
        let m = manifest("butler_alpha");
        let persona = ensure_and_load_persona(&data_dir, &m, "seed role text");
        assert_eq!(persona, "seed role text");
        assert!(persona_path(&data_dir, "butler_alpha").exists());
        assert!(
            workspace_dir(&data_dir, "butler_alpha")
                .join("workspace.json")
                .exists()
        );
        assert!(
            workspace_dir(&data_dir, "butler_alpha")
                .join("log")
                .is_dir()
        );
    }

    #[test]
    fn user_edited_persona_wins_over_seed() {
        let data_dir = temp_dir("edit");
        let m = manifest("butler_beta");
        ensure_and_load_persona(&data_dir, &m, "original seed");
        fs::write(persona_path(&data_dir, "butler_beta"), "edited persona").unwrap();
        let persona = ensure_and_load_persona(&data_dir, &m, "original seed");
        assert_eq!(persona, "edited persona");
    }

    #[test]
    fn sanitizes_unsafe_ids() {
        assert_eq!(sanitize_id("butler/../x"), "butler____x");
        assert_eq!(sanitize_id(""), "_");
    }

    /// 粗略偵測主機絕對路徑：`<字母>:\` / `<字母>:/`（Windows）或常見 Unix home 根。
    fn has_host_absolute_path(text: &str) -> bool {
        text.as_bytes().windows(3).any(|window| {
            window[0].is_ascii_alphabetic()
                && window[1] == b':'
                && (window[2] == b'\\' || window[2] == b'/')
        }) || text.contains("/home/")
            || text.contains("/Users/")
            || text.contains("/root/")
    }

    #[test]
    fn scaffolded_bundle_manifest_is_relocatable() {
        let data_dir = temp_dir("portable");
        let m = manifest("butler_port");
        ensure_and_load_persona(&data_dir, &m, "role");
        let raw =
            fs::read_to_string(workspace_dir(&data_dir, "butler_port").join("workspace.json"))
                .unwrap();
        assert!(
            !has_host_absolute_path(&raw),
            "manifest leaked a host-absolute path: {raw}"
        );
    }

    #[test]
    fn ensure_project_boundary_inits_git_and_is_idempotent() {
        let dir = temp_dir("boundary");
        let workspace = dir.join("ws");
        assert!(!workspace.join(".git").exists());
        ensure_project_boundary(&workspace);
        assert!(
            workspace.join(".git").exists(),
            "第一次呼叫應 git init 出 .git"
        );
        ensure_project_boundary(&workspace);
        assert!(workspace.join(".git").exists());
    }

    #[test]
    fn seeds_claude_md_when_absent_and_preserves_existing() {
        let data_dir = temp_dir("claudemd");
        let workspace = data_dir.join("ws");
        let path = ensure_claude_md(&workspace, "seed persona");
        assert!(path.exists());
        assert_eq!(fs::read_to_string(&path).unwrap(), "seed persona");
        ensure_claude_md(&workspace, "different seed");
        assert_eq!(fs::read_to_string(&path).unwrap(), "seed persona");
    }

    #[test]
    fn host_absolute_path_detector_flags_drive_and_home_roots() {
        assert!(has_host_absolute_path(r#"{"cwd":"E:\\LegacyApp"}"#));
        assert!(has_host_absolute_path(r#"{"cwd":"/Users/x/p"}"#));
        assert!(!has_host_absolute_path(
            r#"{"butlerId":"butler_x","kind":"System"}"#
        ));
    }

    #[test]
    fn agent_profile_block_created_when_absent() {
        let data_dir = temp_dir("block-create");
        let workspace = workspace_dir(&data_dir, "butler_a");
        fs::create_dir_all(&workspace).unwrap();
        fs::write(
            workspace.join("persona.md"),
            "（owner 自由編輯區）\n這位管家個性沉穩。",
        )
        .unwrap();

        assert_eq!(read_agent_profile_block(&workspace), "");
        write_agent_profile_block(&workspace, "使用者喜歡簡短回覆。").unwrap();

        let text = fs::read_to_string(workspace.join("persona.md")).unwrap();
        assert!(text.contains(AGENT_PROFILE_START));
        assert!(text.contains(AGENT_PROFILE_END));
        assert!(
            text.contains("這位管家個性沉穩。"),
            "owner 原文應保留：{text}"
        );
        assert_eq!(read_agent_profile_block(&workspace), "使用者喜歡簡短回覆。");
    }

    #[test]
    fn replaces_block_in_place_without_touching_owner_text_above() {
        let data_dir = temp_dir("block-replace");
        let workspace = workspace_dir(&data_dir, "butler_b");
        fs::create_dir_all(&workspace).unwrap();
        write_agent_profile_block(&workspace, "第一版側寫").unwrap();

        let owner_header = "（owner 自由編輯區——現有內容全在這裡，永不被程式覆寫）\n這是 owner 手寫的重要說明。\n\n";
        let before = fs::read_to_string(workspace.join("persona.md")).unwrap();
        fs::write(
            workspace.join("persona.md"),
            format!("{owner_header}{before}"),
        )
        .unwrap();

        write_agent_profile_block(&workspace, "第二版側寫（取代第一版）").unwrap();

        let after = fs::read_to_string(workspace.join("persona.md")).unwrap();
        assert!(
            after.starts_with(owner_header),
            "owner 標記之前的文字必須逐位元組保留：{after}"
        );
        assert!(
            !after.contains("第一版側寫"),
            "舊版側寫應被整段取代：{after}"
        );
        assert_eq!(
            read_agent_profile_block(&workspace),
            "第二版側寫（取代第一版）"
        );
    }

    #[test]
    fn over_cap_content_is_rejected_with_chinese_error() {
        let data_dir = temp_dir("block-cap");
        let workspace = workspace_dir(&data_dir, "butler_c");
        fs::create_dir_all(&workspace).unwrap();
        fs::write(workspace.join("persona.md"), "owner 內容").unwrap();

        let too_long = "字".repeat(AGENT_PROFILE_MAX_CHARS + 1);
        let err = write_agent_profile_block(&workspace, &too_long).expect_err("should reject");
        assert!(err.contains("過長"), "應為繁中過長錯誤訊息：{err}");
        assert!(err.contains("上限"));

        let text = fs::read_to_string(workspace.join("persona.md")).unwrap();
        assert_eq!(text, "owner 內容");
        assert_eq!(read_agent_profile_block(&workspace), "");
    }

    #[test]
    fn lookalike_marker_pair_in_owner_text_plus_real_block_is_rejected_untouched() {
        let data_dir = temp_dir("lookalike-dup");
        let workspace = workspace_dir(&data_dir, "butler_e");
        fs::create_dir_all(&workspace).unwrap();
        let owner_with_example = format!(
            "（owner 自由編輯區）\n下面是文件裡的範例，照抄給你看格式：\n\n{AGENT_PROFILE_START}\n這段是 owner 寫的範例說明文字，不是真的 agent 側寫。\n{AGENT_PROFILE_END}\n\n以上僅為說明。\n\n{AGENT_PROFILE_START}\n真區塊的舊側寫\n{AGENT_PROFILE_END}"
        );
        fs::write(workspace.join("persona.md"), &owner_with_example).unwrap();

        let err = write_agent_profile_block(&workspace, "新側寫").expect_err("must reject");
        assert!(
            err.contains("重複的側寫標記"),
            "應為重複標記繁中錯誤：{err}"
        );

        let after = fs::read_to_string(workspace.join("persona.md")).unwrap();
        assert_eq!(after, owner_with_example);
        assert!(after.contains("這段是 owner 寫的範例說明文字，不是真的 agent 側寫。"));

        assert_eq!(read_agent_profile_block(&workspace), "真區塊的舊側寫");
    }

    #[test]
    fn lookalike_pair_mid_file_without_real_block_is_rejected_untouched() {
        let data_dir = temp_dir("lookalike-midfile");
        let workspace = workspace_dir(&data_dir, "butler_f");
        fs::create_dir_all(&workspace).unwrap();
        let owner_only = format!(
            "（owner 自由編輯區）\n範例格式如下：\n\n{AGENT_PROFILE_START}\n這段是 owner 寫的範例說明文字，不是真的 agent 側寫。\n{AGENT_PROFILE_END}\n\n以上僅為說明，請維持正式語氣。\n"
        );
        fs::write(workspace.join("persona.md"), &owner_only).unwrap();

        let err = write_agent_profile_block(&workspace, "新側寫").expect_err("must reject");
        assert!(err.contains("不在檔尾"), "應為標記不在檔尾繁中錯誤：{err}");

        let after = fs::read_to_string(workspace.join("persona.md")).unwrap();
        assert_eq!(after, owner_only, "拒絕時檔案必須逐位元組不變");
    }

    #[test]
    fn file_without_markers_preserves_owner_edits_byte_for_byte() {
        let data_dir = temp_dir("block-no-markers");
        let workspace = workspace_dir(&data_dir, "butler_d");
        fs::create_dir_all(&workspace).unwrap();
        let owner_text =
            "（seed／owner 自由編輯區）\n語氣要正式。\r\n保留這行的 CRLF 與結尾空白。   \n";
        fs::write(workspace.join("persona.md"), owner_text).unwrap();

        write_agent_profile_block(&workspace, "新增的側寫內容").unwrap();

        let after = fs::read_to_string(workspace.join("persona.md")).unwrap();
        assert!(
            after.starts_with(owner_text),
            "沒有標記時，既有 owner 內容必須逐位元組保留在檔案前段：{after:?}"
        );
        assert!(after.contains(AGENT_PROFILE_START));
        assert_eq!(read_agent_profile_block(&workspace), "新增的側寫內容");

        let manifest_d = manifest("butler_d");
        let whole = ensure_and_load_persona(&data_dir, &manifest_d, "不該用到的種子");
        assert!(whole.contains("語氣要正式"));
        assert!(whole.contains("新增的側寫內容"));
    }
}
