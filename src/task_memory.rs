use crate::memory_store::SaveMemoryInput;
use crate::model::Task;
use crate::state::AppState;

/// 取 summary 開頭的有意義行：跳過前導空白行，合併連續非空行到第一個空白行為止，用單一空格接起來。
fn first_meaningful_lines(summary: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    for line in summary.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if out.is_empty() {
                continue;
            }
            break;
        }
        out.push(trimmed);
    }
    out.join(" ")
}

/// 在字元邊界安全截斷到最多 max 個字元（非位元組）。
fn truncate_chars(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((idx, _)) => s[..idx].to_string(),
        None => s.to_string(),
    }
}

pub fn record_task_completion_memory(state: &AppState, task: &Task) -> Option<String> {
    let summary = task.summary.as_deref().unwrap_or_default().trim();
    if summary.is_empty() {
        return None;
    }
    let source = format!("task:{}", task.id);
    let store = state.memory();
    if store
        .list()
        .map(|entries| {
            entries
                .iter()
                .any(|entry| entry.source.as_deref() == Some(source.as_str()))
        })
        .unwrap_or(false)
    {
        return None;
    }
    let scope = String::from("global");
    let essence = truncate_chars(&first_meaningful_lines(summary), 200);
    let text = truncate_chars(
        &format!(
            "完成任務「{}」（{}）：{}",
            task.title,
            task.kind.as_str(),
            essence
        ),
        300,
    );
    match store.save(SaveMemoryInput {
        scope: Some(scope),
        text,
        tags: Some(vec![
            String::from("task-summary"),
            String::from("task-state"),
            task.kind.as_str().to_string(),
        ]),
        source: Some(source),
    }) {
        Ok(entry) => Some(entry.id),
        Err(err) => {
            state.record_error_event(format!("task memory save failed: {err}"));
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::record_task_completion_memory;
    use crate::config::RuntimeConfig;
    use crate::memory_store::MemoryStore;
    use crate::model::TaskKind;
    use crate::registry::CreateTask;
    use crate::state::AppState;

    #[test]
    fn task_completion_memory_is_saved_once_with_global_scope() {
        let dir = std::env::temp_dir().join(format!(
            "clitalk-task-memory-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_millis())
                .unwrap_or_default()
        ));
        let mut config = RuntimeConfig::default();
        config.data_dir = Some(dir.clone());
        let state = AppState::new(config);
        let task = state
            .registry
            .create_task(CreateTask {
                butler_id: String::from("butler_default"),
                kind: TaskKind::Chore,
                title: String::from("finish memory"),
                description: String::new(),
                session_id: None,
                requested_by: None,
                requester_session_id: None,
                requester_agent_id: None,
            })
            .expect("task");
        let completed = state
            .registry
            .complete_task(&task.id, Some(String::from("saved the decision")))
            .expect("complete");

        let first = record_task_completion_memory(&state, &completed);
        let second = record_task_completion_memory(&state, &completed);
        let entries = MemoryStore::new(Some(dir.clone())).list().expect("memory");

        assert!(first.is_some());
        assert!(second.is_none());
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].scope, "global");
        assert_eq!(
            entries[0].source.as_deref(),
            Some(format!("task:{}", task.id).as_str())
        );
        assert!(entries[0].tags.iter().any(|tag| tag == "task-summary"));
        assert!(entries[0].tags.iter().any(|tag| tag == "task-state"));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// 建一個帶指定 title/kind/summary 的已完成任務並存記憶，回傳存下的記憶文字與資料夾。
    fn record_with(title: &str, kind: TaskKind, summary: &str) -> (String, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "clitalk-task-memory-{}-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default(),
            title.len()
        ));
        let mut config = RuntimeConfig::default();
        config.data_dir = Some(dir.clone());
        let state = AppState::new(config);
        let task = state
            .registry
            .create_task(CreateTask {
                butler_id: String::from("butler_default"),
                kind,
                title: title.to_string(),
                description: String::new(),
                session_id: None,
                requested_by: None,
                requester_session_id: None,
                requester_agent_id: None,
            })
            .expect("task");
        let completed = state
            .registry
            .complete_task(&task.id, Some(summary.to_string()))
            .expect("complete");
        let id = record_task_completion_memory(&state, &completed).expect("saved");
        let entries = MemoryStore::new(Some(dir.clone())).list().expect("memory");
        let text = entries
            .iter()
            .find(|e| e.id == id)
            .expect("entry")
            .text
            .clone();
        (text, dir)
    }

    #[test]
    fn long_cjk_summary_is_capped_and_char_boundary_safe() {
        let summary = "第一行有意義的內容".repeat(80);
        let (text, dir) = record_with("超長任務", TaskKind::Persistent, &summary);
        assert!(
            text.chars().count() <= 300,
            "chars={}",
            text.chars().count()
        );
        assert!(text.starts_with("完成任務「超長任務」（persistent）："));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn short_summary_keeps_full_shape() {
        let (text, dir) = record_with("小任務", TaskKind::Persistent, "改好了設定");
        assert_eq!(text, "完成任務「小任務」（persistent）：改好了設定");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn title_and_kind_are_preserved() {
        let (text, dir) = record_with("雜務收尾", TaskKind::Chore, "rebase 完成");
        assert!(text.contains("「雜務收尾」"));
        assert!(text.contains("（chore）"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn essence_takes_first_paragraph_only() {
        let summary = "核心結論這一行\n\n細節段落一大堆不該進記憶";
        let (text, dir) = record_with("多段任務", TaskKind::Persistent, summary);
        assert!(text.contains("核心結論這一行"));
        assert!(!text.contains("細節段落"));
        let _ = std::fs::remove_dir_all(dir);
    }
}
