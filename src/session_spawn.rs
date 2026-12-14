use std::path::{Path, PathBuf};

use crate::state::AppState;

/// 從 session 推導「已認證身分」（discord_user_<id> → discord:<id>）；推導不出時退到操作者身分。
pub(crate) fn agent_identity_for_session(session: &crate::model::Session) -> Option<String> {
    session
        .root_agent_id
        .as_deref()
        .and_then(crate::memory_runtime::identity_key_for_agent)
        .or_else(|| Some(crate::memory_runtime::operator_identity()))
}

/// 解析 Git Bash（`bash.exe`）位置 → `CLAUDE_CODE_GIT_BASH_PATH` env 對（找不到/非 Windows 回 None）。
/// 環境已設該變數時回 None，不覆寫。
#[cfg(windows)]
pub fn git_bash_env() -> Option<(String, String)> {
    if std::env::var_os("CLAUDE_CODE_GIT_BASH_PATH").is_some() {
        return None;
    }
    let mut candidates: Vec<std::path::PathBuf> = Vec::new();
    for var in ["ProgramW6432", "ProgramFiles", "ProgramFiles(x86)"] {
        if let Some(dir) = std::env::var_os(var) {
            candidates.push(
                std::path::PathBuf::from(dir)
                    .join("Git")
                    .join("bin")
                    .join("bash.exe"),
            );
        }
    }
    candidates.push(std::path::PathBuf::from(
        "C:\\Program Files\\Git\\bin\\bash.exe",
    ));
    candidates.push(std::path::PathBuf::from(
        "C:\\Program Files (x86)\\Git\\bin\\bash.exe",
    ));
    let found = candidates.into_iter().find(|path| path.is_file())?;
    Some((
        String::from("CLAUDE_CODE_GIT_BASH_PATH"),
        found.display().to_string(),
    ))
}

#[cfg(not(windows))]
pub fn git_bash_env() -> Option<(String, String)> {
    None
}

/// 回傳 spawn 時的接續參數：該 cwd 之前啟動過（標記檔存在）→ `--continue`；第一次 → 空並寫入標記。
/// 標記放 `<data_dir>/pty-continue/`。
pub(crate) fn continue_args(state: &AppState, cwd: &Path) -> Vec<String> {
    let Some(data_dir) = state.config.data_dir.as_ref() else {
        return Vec::new();
    };
    let marker = continue_marker_path(data_dir, cwd);
    if marker.exists() {
        return vec![String::from("--continue")];
    }
    if let Some(parent) = marker.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(&marker, cwd.to_string_lossy().as_bytes());
    Vec::new()
}

/// 某 cwd 的接續標記檔路徑（檔名由 cwd 路徑 slug 化）。
fn continue_marker_path(data_dir: &Path, cwd: &Path) -> PathBuf {
    let slug: String = cwd
        .to_string_lossy()
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '_' })
        .collect();
    let slug = if slug.len() > 180 {
        slug[slug.len() - 180..].to_string()
    } else {
        slug
    };
    data_dir.join("pty-continue").join(slug)
}

/// 在 Windows 上把指令名解析成 PATH 上的實際可執行檔（含 PATHEXT）；找不到就原樣回傳。
/// 非 Windows、或名稱已含路徑就直接回原名。
pub(crate) fn resolve_program(name: &str) -> String {
    if !cfg!(windows) || name.contains('\\') || name.contains('/') {
        return name.to_string();
    }
    let exts = std::env::var("PATHEXT").unwrap_or_else(|_| String::from(".COM;.EXE;.BAT;.CMD"));
    let Ok(path_var) = std::env::var("PATH") else {
        return name.to_string();
    };
    for dir in path_var.split(';').filter(|dir| !dir.is_empty()) {
        let base = Path::new(dir).join(name);
        for ext in exts.split(';').map(str::trim).filter(|ext| !ext.is_empty()) {
            let candidate = base.with_extension(ext.trim_start_matches('.'));
            if candidate.is_file() {
                return candidate.to_string_lossy().to_string();
            }
        }
        if base.is_file() {
            return base.to_string_lossy().to_string();
        }
    }
    name.to_string()
}

/// 純算路徑版的 [`compute_session_cwd`]：只解析 cwd，不建目錄、不種任何檔案。
pub(crate) fn resolve_session_cwd(state: &AppState, session: &crate::model::Session) -> PathBuf {
    if let Some(butler_id) = session.root_agent_id.as_deref() {
        if butler_id == crate::registry::SYSTEM_BUTLER_ID {
            if let Some(dir) = system_butler_dir(state) {
                if dir.is_dir() {
                    return dir;
                }
            }
        }
        if let Some(data_dir) = &state.config.data_dir {
            return crate::agent_workspace::workspace_dir(data_dir, butler_id);
        }
    }

    let raw = session.cwd.trim();
    if !raw.is_empty() {
        let path = PathBuf::from(raw);
        if path.is_dir() {
            return path;
        }
    }
    state
        .config
        .data_dir
        .clone()
        .unwrap_or_else(|| PathBuf::from("."))
}

/// 計算 session 的 cwd（系統管家→system-butler/；其他管家→agents/<id>/；無管家→session.cwd），
/// 並把 agents/<id>/ workspace 種子化（建目錄、git 邊界、persona → CLAUDE.md）。
pub fn compute_session_cwd(state: &AppState, session: &crate::model::Session) -> PathBuf {
    let cwd = resolve_session_cwd(state, session);

    if let Some(butler_id) = session.root_agent_id.as_deref() {
        if let Some(data_dir) = &state.config.data_dir {
            let workspace = crate::agent_workspace::workspace_dir(data_dir, butler_id);
            if cwd != workspace {
                return cwd;
            }
            let _ = std::fs::create_dir_all(&workspace);
            crate::agent_workspace::ensure_project_boundary(&workspace);
            if let Ok(persona) =
                std::fs::read_to_string(crate::agent_workspace::persona_path(data_dir, butler_id))
            {
                let persona = persona.trim();
                if !persona.is_empty() {
                    crate::agent_workspace::ensure_claude_md(&workspace, persona);
                }
            }
            if crate::agent_workspace::UserChannel::of_agent(butler_id).is_some() {
                crate::agent_workspace::ensure_claude_md(
                    &workspace,
                    &crate::agent_workspace::user_persona_seed(),
                );
            }
        }
    }
    cwd
}

/// 系統管家 workspace `system-butler/` 的路徑，專案根由 data_dir 上層或行程當前目錄推導。
fn system_butler_dir(state: &AppState) -> Option<PathBuf> {
    let root = state
        .config
        .data_dir
        .as_ref()
        .filter(|dir| dir.is_absolute())
        .and_then(|dir| dir.parent().map(Path::to_path_buf))
        .or_else(|| std::env::current_dir().ok())?;
    Some(root.join("system-butler"))
}

#[cfg(test)]
mod tests {
    #[test]
    fn system_butler_dir_is_sibling_of_absolute_data_dir() {
        use crate::config::RuntimeConfig;
        use crate::state::AppState;
        let mut config = RuntimeConfig::default();
        let base = std::env::temp_dir().join("clitalk_sysbutler_dir_test");
        config.data_dir = Some(base.join(".clitalk-rust"));
        let state = AppState::new(config);
        let dir = super::system_butler_dir(&state).expect("system butler dir");
        assert_eq!(dir, base.join("system-butler"));
    }

    /// telegram/web 使用者 session 的 cwd 解析到 agents/<id>/，該資料夾自成 git 根並種入可編輯的人格 CLAUDE.md。
    #[test]
    fn platform_user_sessions_resolve_to_isolated_seeded_workspace() {
        use crate::config::RuntimeConfig;
        use crate::model::Provider;
        use crate::state::AppState;

        let base = std::env::temp_dir().join("clitalk_platform_boundary_test");
        let _ = std::fs::remove_dir_all(&base);
        let data_dir = base.join(".clitalk-rust");
        let mut config = RuntimeConfig::default();
        config.data_dir = Some(data_dir.clone());
        let state = AppState::new(config);

        let tg = state
            .registry
            .ensure_telegram_user_session("42", "小安", Provider::Claude);
        let tg_cwd = super::compute_session_cwd(&state, &tg);
        assert_eq!(
            tg_cwd,
            crate::agent_workspace::workspace_dir(&data_dir, "telegram_user_42")
        );
        assert!(
            tg_cwd.join(".git").exists(),
            "telegram workspace 應有 git 邊界"
        );
        let tg_md = std::fs::read_to_string(tg_cwd.join("CLAUDE.md")).expect("telegram CLAUDE.md");
        assert!(
            tg_md.contains("私人助理"),
            "應種 telegram 私人助理人格：{tg_md}"
        );
        assert!(
            !tg_md.contains("誠實條款"),
            "系統條款走系統提示，不寫進可編輯的 CLAUDE.md"
        );
        assert!(!tg_md.contains("北極星"), "不得含開發/架構指示");

        let web = state
            .registry
            .ensure_web_user_session("abc", "小森", Provider::Claude);
        let web_cwd = super::compute_session_cwd(&state, &web);
        assert_eq!(
            web_cwd,
            crate::agent_workspace::workspace_dir(&data_dir, "web_user_abc")
        );
        assert!(web_cwd.join(".git").exists(), "web workspace 應有 git 邊界");
        let web_md = std::fs::read_to_string(web_cwd.join("CLAUDE.md")).expect("web CLAUDE.md");
        assert!(
            web_md.contains("私人助理"),
            "應種 web 私人助理人格：{web_md}"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// `resolve_session_cwd` 算出與 `compute_session_cwd` 相同的路徑，且不建立任何檔案或目錄。
    #[test]
    fn resolve_session_cwd_matches_compute_but_creates_nothing() {
        use crate::config::RuntimeConfig;
        use crate::model::Provider;
        use crate::state::AppState;

        let base = std::env::temp_dir().join("clitalk_resolve_cwd_pure_test");
        let _ = std::fs::remove_dir_all(&base);
        let data_dir = base.join(".clitalk-rust");
        let mut config = RuntimeConfig::default();
        config.data_dir = Some(data_dir.clone());
        let state = AppState::new(config);

        let tg = state
            .registry
            .ensure_telegram_user_session("77", "阿土", Provider::Claude);
        let resolved = super::resolve_session_cwd(&state, &tg);
        assert_eq!(
            resolved,
            crate::agent_workspace::workspace_dir(&data_dir, "telegram_user_77")
        );
        assert!(
            !resolved.exists(),
            "唯讀解析不得生出 workspace：{resolved:?}"
        );

        let computed = super::compute_session_cwd(&state, &tg);
        assert_eq!(computed, resolved);
        assert!(computed.join("CLAUDE.md").exists(), "spawn 路徑仍要種人格");

        let _ = std::fs::remove_dir_all(&base);
    }

    /// workspace 已有手編的 CLAUDE.md 時，`compute_session_cwd` 不覆寫。
    #[test]
    fn platform_user_seed_preserves_existing_edited_claude_md() {
        use crate::config::RuntimeConfig;
        use crate::model::Provider;
        use crate::state::AppState;

        let base = std::env::temp_dir().join("clitalk_platform_preserve_test");
        let _ = std::fs::remove_dir_all(&base);
        let data_dir = base.join(".clitalk-rust");
        let mut config = RuntimeConfig::default();
        config.data_dir = Some(data_dir.clone());
        let state = AppState::new(config);

        let workspace = crate::agent_workspace::workspace_dir(&data_dir, "telegram_user_99");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(workspace.join("CLAUDE.md"), "使用者手編的人格").unwrap();

        let tg = state
            .registry
            .ensure_telegram_user_session("99", "阿花", Provider::Claude);
        let cwd = super::compute_session_cwd(&state, &tg);
        assert_eq!(
            std::fs::read_to_string(cwd.join("CLAUDE.md")).unwrap(),
            "使用者手編的人格",
            "手編 CLAUDE.md 必須保留（編輯優先）"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn resolve_program_passes_through_unknown() {
        let name = "definitely_not_a_real_program_zzz";
        assert_eq!(super::resolve_program(name), name);
    }
}
