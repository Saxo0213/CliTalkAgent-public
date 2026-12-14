use super::*;

const FILE_SEARCH_MAX_FILES: usize = 5000;
const FILE_SEARCH_MAX_BYTES: u64 = 32 * 1024 * 1024;

pub(super) fn file_roots(reference: Option<String>) -> Value {
    json!({
        "type": "ack",
        "kind": "file.roots",
        "reference": reference,
        "ok": true,
        "entries": directory_roots(),
    })
}

pub(super) fn folder_pick(reference: Option<String>, payload: Value) -> Value {
    let input = serde_json::from_value::<FolderPickPayload>(payload).ok();
    let initial_path = input
        .and_then(|value| value.initial_path)
        .map(clean_text)
        .filter(|value| !value.is_empty());

    match pick_folder_with_native_dialog(initial_path.as_deref()) {
        Ok(Some(path)) => json!({
            "type": "ack",
            "kind": "folder.pick",
            "reference": reference,
            "ok": true,
            "path": path,
        }),
        Ok(None) => json!({
            "type": "ack",
            "kind": "folder.pick",
            "reference": reference,
            "ok": true,
            "cancelled": true,
        }),
        Err(err) => error_response(reference, &format!("folder picker failed: {err}")),
    }
}

pub(super) fn folder_tree(reference: Option<String>, payload: Value) -> Value {
    let Ok(input) = serde_json::from_value::<FileTreePayload>(payload) else {
        return error_response(reference, "invalid folder tree payload");
    };
    let raw_path = input
        .path
        .map(clean_text)
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| String::from("."));
    let path = match PathBuf::from(raw_path).canonicalize() {
        Ok(path) => path,
        Err(_) => return error_response(reference, "folder path not found"),
    };
    if !path.is_dir() {
        return error_response(reference, "folder tree path must be a directory");
    }
    let limit = input.limit.unwrap_or(400).clamp(1, 1000);
    match list_directory(&path, limit) {
        Ok(entries) => json!({
            "type": "ack",
            "kind": "folder.tree",
            "reference": reference,
            "ok": true,
            "path": path.display().to_string(),
            "entries": entries,
        }),
        Err(err) => error_response(reference, &format!("folder tree failed: {err}")),
    }
}

pub(super) fn file_tree(state: &AppState, reference: Option<String>, payload: Value) -> Value {
    let Ok(input) = serde_json::from_value::<FileTreePayload>(payload) else {
        return error_response(reference, "invalid file tree payload");
    };
    let root = clean_text(input.root.unwrap_or_else(|| String::from(".")));
    let base = match sandbox_existing_path(state, &PathBuf::from(root)) {
        Ok(path) => path,
        Err(err) => return error_response(reference, &err),
    };
    let raw_path = input
        .path
        .map(clean_text)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| base.clone());
    let path = match sandbox_existing_path(state, &raw_path) {
        Ok(path) => path,
        Err(err) => return error_response(reference, &err),
    };
    if !path.is_dir() {
        return error_response(reference, "file tree path must be a directory");
    }
    let limit = input.limit.unwrap_or(400).clamp(1, 1000);
    match list_directory(&path, limit) {
        Ok(entries) => json!({
            "type": "ack",
            "kind": "file.tree",
            "reference": reference,
            "ok": true,
            "root": base.display().to_string(),
            "path": path.display().to_string(),
            "entries": entries,
        }),
        Err(err) => error_response(reference, &format!("file tree failed: {err}")),
    }
}

/// 沙箱範圍內的檔案清單（遞迴）。命令面板 Ctrl+P 用它來找尚未展開的資料夾內的檔案。
pub(super) fn file_list(state: &AppState, reference: Option<String>, payload: Value) -> Value {
    let Ok(input) = serde_json::from_value::<FileListPayload>(payload) else {
        return error_response(reference, "invalid file list payload");
    };
    let root = clean_text(input.root.unwrap_or_else(|| String::from(".")));
    let base = match sandbox_existing_path(state, &PathBuf::from(root)) {
        Ok(path) => path,
        Err(err) => return error_response(reference, &err),
    };
    if !base.is_dir() {
        return error_response(reference, "file list path must be a directory");
    }
    let limit = input.limit.unwrap_or(4000).clamp(1, 20000);
    let mut entries = Vec::new();
    collect_files(&base, &base, 0, limit, &mut entries);
    let truncated = entries.len() >= limit;
    json!({
        "type": "ack",
        "kind": "file.list",
        "reference": reference,
        "ok": true,
        "root": base.display().to_string(),
        "entries": entries,
        "truncated": truncated,
    })
}

/// 遞迴掃描時要略過的資料夾名稱（版控、相依套件、建置產物等龐大目錄）。
pub(super) fn is_ignored_dir(name: &str) -> bool {
    matches!(
        name,
        ".git"
            | "node_modules"
            | "target"
            | "dist"
            | "build"
            | "out"
            | ".clitalk-rust"
            | ".clitalk"
            | ".next"
            | ".cache"
            | ".turbo"
            | "vendor"
            | "__pycache__"
    )
}

/// 遞迴收集 `dir` 底下的所有檔案；`root` 用來算相對路徑，`depth` 上限避免符號連結成環。
pub(super) fn collect_files(
    root: &PathBuf,
    dir: &PathBuf,
    depth: usize,
    limit: usize,
    out: &mut Vec<Value>,
) {
    if out.len() >= limit || depth > 16 {
        return;
    }
    let Ok(canonical_dir) = dir.canonicalize() else {
        return;
    };
    if !path_contains(root, &canonical_dir) {
        return;
    }
    let Ok(read) = fs::read_dir(dir) else {
        return;
    };
    let mut children: Vec<_> = read.filter_map(Result::ok).collect();
    children.sort_by_key(|entry| entry.file_name());
    for entry in children {
        if out.len() >= limit {
            return;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        let path = entry.path();
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if metadata.file_type().is_symlink() {
            continue;
        }
        if metadata.is_dir() {
            if is_ignored_dir(&name) {
                continue;
            }
            let Ok(canonical_child) = path.canonicalize() else {
                continue;
            };
            if path_contains(root, &canonical_child) {
                collect_files(root, &canonical_child, depth + 1, limit, out);
            }
        } else if metadata.is_file() {
            let rel = path
                .strip_prefix(root)
                .map(|value| value.to_string_lossy().replace('\\', "/"))
                .unwrap_or_else(|_| name.clone());
            out.push(json!({
                "name": name,
                "path": path.display().to_string(),
                "relativePath": rel,
                "kind": "file",
                "size": metadata.len(),
            }));
        }
    }
}

/// 在沙箱範圍內搜尋檔案「內容」，回傳命中的檔案與行號。
pub(super) fn file_search(state: &AppState, reference: Option<String>, payload: Value) -> Value {
    let Ok(input) = serde_json::from_value::<FileSearchPayload>(payload) else {
        return error_response(reference, "invalid file search payload");
    };
    let query = clean_text(input.query);
    if query.is_empty() {
        return error_response(reference, "file search query is required");
    }
    let root = clean_text(input.root.unwrap_or_else(|| String::from(".")));
    let base = match sandbox_existing_path(state, &PathBuf::from(root)) {
        Ok(path) => path,
        Err(err) => return error_response(reference, &err),
    };
    if !base.is_dir() {
        return error_response(reference, "file search path must be a directory");
    }
    let limit = input.limit.unwrap_or(200).clamp(1, 2000);
    let case_sensitive = input.case_sensitive.unwrap_or(false);
    let needle = if case_sensitive {
        query.clone()
    } else {
        query.to_lowercase()
    };

    let mut files = Vec::new();
    collect_files(&base, &base, 0, FILE_SEARCH_MAX_FILES, &mut files);

    let mut results = Vec::new();
    let mut match_count = 0usize;
    let mut scanned_bytes = 0u64;
    for entry in &files {
        if match_count >= limit {
            break;
        }
        let Some(path_str) = entry.get("path").and_then(Value::as_str) else {
            continue;
        };
        let path = PathBuf::from(path_str);
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if metadata.file_type().is_symlink() || metadata.len() > 2_000_000 {
            continue;
        }
        scanned_bytes = scanned_bytes.saturating_add(metadata.len());
        if scanned_bytes > FILE_SEARCH_MAX_BYTES {
            continue;
        }
        if fs::metadata(&path)
            .map(|meta| meta.len() > 2_000_000)
            .unwrap_or(true)
        {
            continue;
        }
        let Ok(content) = fs::read_to_string(&path) else {
            continue;
        };
        let mut matches = Vec::new();
        for (index, line) in content.lines().enumerate() {
            let haystack = if case_sensitive {
                line.to_string()
            } else {
                line.to_lowercase()
            };
            if haystack.contains(&needle) {
                matches.push(json!({
                    "line": index + 1,
                    "text": line.trim().chars().take(200).collect::<String>(),
                }));
                match_count += 1;
                if matches.len() >= 50 || match_count >= limit {
                    break;
                }
            }
        }
        if !matches.is_empty() {
            results.push(json!({
                "name": entry.get("name").cloned().unwrap_or(Value::Null),
                "path": path_str,
                "relativePath": entry.get("relativePath").cloned().unwrap_or(Value::Null),
                "matches": matches,
            }));
        }
    }
    let truncated = match_count >= limit;
    json!({
        "type": "ack",
        "kind": "file.search",
        "reference": reference,
        "ok": true,
        "root": base.display().to_string(),
        "query": query,
        "results": results,
        "matchCount": match_count,
        "truncated": truncated,
    })
}

pub(super) fn file_read(state: &AppState, reference: Option<String>, payload: Value) -> Value {
    let Ok(input) = serde_json::from_value::<FileReadPayload>(payload) else {
        return error_response(reference, "invalid file read payload");
    };
    let path = match sandbox_existing_path(state, &PathBuf::from(clean_text(input.path))) {
        Ok(path) => path,
        Err(err) => return error_response(reference, &err),
    };
    if !path.is_file() {
        return error_response(reference, "file not found");
    }
    match fs::read_to_string(&path) {
        Ok(content) => json!({
            "type": "ack",
            "kind": "file.read",
            "reference": reference,
            "ok": true,
            "file": {
                "path": path.display().to_string(),
                "name": path.file_name().and_then(|name| name.to_str()).unwrap_or_default(),
                "content": content,
            },
        }),
        Err(err) => error_response(reference, &format!("file read failed: {err}")),
    }
}

pub(super) fn file_write(state: &AppState, reference: Option<String>, payload: Value) -> Value {
    let Ok(input) = serde_json::from_value::<FileWritePayload>(payload) else {
        return error_response(reference, "invalid file write payload");
    };
    let path = match sandbox_writable_path(state, &PathBuf::from(clean_text(input.path))) {
        Ok(path) => path,
        Err(err) => return error_response(reference, &err),
    };
    if path.is_dir() {
        return error_response(reference, "cannot write a directory");
    }
    if let Some(parent) = path.parent() {
        if let Err(err) = fs::create_dir_all(parent) {
            return error_response(reference, &format!("file parent create failed: {err}"));
        }
    }
    match fs::write(&path, input.content) {
        Ok(_) => {
            let event = state.record_system_event(format!("file saved: {}", path.display()));
            json!({
                "type": "ack",
                "kind": "file.write",
                "reference": reference,
                "ok": true,
                "file": {
                    "path": path.display().to_string(),
                },
                "event": event,
            })
        }
        Err(err) => error_response(reference, &format!("file write failed: {err}")),
    }
}

pub(super) fn file_create(state: &AppState, reference: Option<String>, payload: Value) -> Value {
    let Ok(input) = serde_json::from_value::<FileCreatePayload>(payload) else {
        return error_response(reference, "invalid file create payload");
    };
    let path = match sandbox_writable_path(state, &PathBuf::from(clean_text(input.path))) {
        Ok(path) => path,
        Err(err) => return error_response(reference, &err),
    };
    if path.exists() {
        return error_response(reference, "file already exists");
    }
    let is_directory = input.directory.unwrap_or(false);
    let result = if is_directory {
        fs::create_dir_all(&path)
    } else {
        if let Some(parent) = path.parent() {
            if let Err(err) = fs::create_dir_all(parent) {
                return error_response(reference, &format!("file parent create failed: {err}"));
            }
        }
        fs::write(&path, input.content.unwrap_or_default())
    };
    match result {
        Ok(_) => {
            let event = state.record_system_event(format!("file created: {}", path.display()));
            json!({
                "type": "ack",
                "kind": "file.create",
                "reference": reference,
                "ok": true,
                "file": {
                    "path": path.display().to_string(),
                    "kind": if is_directory { "directory" } else { "file" },
                },
                "event": event,
            })
        }
        Err(err) => error_response(reference, &format!("file create failed: {err}")),
    }
}

pub(super) fn file_delete(state: &AppState, reference: Option<String>, payload: Value) -> Value {
    let Ok(input) = serde_json::from_value::<FileDeletePayload>(payload) else {
        return error_response(reference, "invalid file delete payload");
    };
    let path = match sandbox_existing_path(state, &PathBuf::from(clean_text(input.path))) {
        Ok(path) => path,
        Err(err) => return error_response(reference, &err),
    };
    let result = if path.is_dir() {
        fs::remove_dir(&path)
    } else {
        fs::remove_file(&path)
    };
    match result {
        Ok(_) => {
            let event = state.record_system_event(format!("file deleted: {}", path.display()));
            json!({
                "type": "ack",
                "kind": "file.delete",
                "reference": reference,
                "ok": true,
                "path": path.display().to_string(),
                "event": event,
            })
        }
        Err(err) => error_response(reference, &format!("file delete failed: {err}")),
    }
}

pub(super) fn file_rename(state: &AppState, reference: Option<String>, payload: Value) -> Value {
    let Ok(input) = serde_json::from_value::<FileRenamePayload>(payload) else {
        return error_response(reference, "invalid file rename payload");
    };
    let source = match sandbox_existing_path(state, &PathBuf::from(clean_text(input.path))) {
        Ok(path) => path,
        Err(err) => return error_response(reference, &err),
    };
    let target = match sandbox_writable_path(state, &PathBuf::from(clean_text(input.new_path))) {
        Ok(path) => path,
        Err(err) => return error_response(reference, &err),
    };
    if target.exists() {
        return error_response(reference, "target path already exists");
    }
    if let Some(parent) = target.parent() {
        if let Err(err) = fs::create_dir_all(parent) {
            return error_response(reference, &format!("file parent create failed: {err}"));
        }
    }
    match fs::rename(&source, &target) {
        Ok(_) => {
            let event = state.record_system_event(format!(
                "file renamed: {} -> {}",
                source.display(),
                target.display()
            ));
            json!({
                "type": "ack",
                "kind": "file.rename",
                "reference": reference,
                "ok": true,
                "file": {
                    "path": target.display().to_string(),
                },
                "event": event,
            })
        }
        Err(err) => error_response(reference, &format!("file rename failed: {err}")),
    }
}

fn sandbox_existing_path(state: &AppState, path: &PathBuf) -> Result<PathBuf, String> {
    if path.as_os_str().is_empty() {
        return Err(String::from("file path is required"));
    }
    if !path.is_absolute() {
        return Err(String::from("file path must be absolute"));
    }
    let candidate = path
        .canonicalize()
        .map_err(|_| String::from("file path not found"))?;
    ensure_sandbox_path(state, candidate)
}

fn sandbox_writable_path(state: &AppState, path: &PathBuf) -> Result<PathBuf, String> {
    if path.as_os_str().is_empty() {
        return Err(String::from("file path is required"));
    }
    if !path.is_absolute() {
        return Err(String::from("file path must be absolute"));
    }
    if path.exists() {
        return sandbox_existing_path(state, path);
    }
    let ancestor =
        first_existing_ancestor(path).ok_or_else(|| String::from("file parent path not found"))?;
    let canonical_ancestor = ancestor
        .canonicalize()
        .map_err(|_| String::from("file parent path not found"))?;
    let rest = path
        .strip_prefix(ancestor)
        .map_err(|_| String::from("file path is not writable"))?;
    ensure_sandbox_path(state, lexical_normalize(canonical_ancestor.join(rest)))
}

fn first_existing_ancestor(path: &PathBuf) -> Option<&std::path::Path> {
    let mut current = path.parent();
    while let Some(candidate) = current {
        if candidate.exists() {
            return Some(candidate);
        }
        current = candidate.parent();
    }
    None
}

/// 檔案沙箱的根目錄清單。
///
/// 以 `<data_dir>/agents` 為唯一根；沒有 data_dir 或建不出該資料夾時回傳空清單。
fn sandbox_roots(state: &AppState) -> Vec<PathBuf> {
    let Some(data_dir) = state.config.data_dir.as_ref() else {
        return Vec::new();
    };
    let agents = data_dir.join("agents");
    let _ = std::fs::create_dir_all(&agents);
    agents
        .canonicalize()
        .map(|root| vec![root])
        .unwrap_or_default()
}

/// 把候選路徑夾在沙箱根之內；不在任何根底下 → 拒絕。
fn ensure_sandbox_path(state: &AppState, candidate: PathBuf) -> Result<PathBuf, String> {
    let roots = sandbox_roots(state);
    if roots.is_empty() {
        return Err(String::from("no agent workspace folder is available"));
    }
    if roots.iter().any(|root| path_contains(root, &candidate)) {
        Ok(candidate)
    } else {
        Err(String::from(
            "file access denied: path is outside the agent workspace",
        ))
    }
}

fn path_contains(root: &std::path::Path, candidate: &std::path::Path) -> bool {
    let root = path_key(root);
    let candidate = path_key(candidate);
    candidate == root || candidate.starts_with(&format!("{root}\\"))
}

fn path_key(path: &std::path::Path) -> String {
    path.to_string_lossy()
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_ascii_lowercase()
}

fn lexical_normalize(path: PathBuf) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

pub(super) fn agent_event(state: &AppState, reference: Option<String>, payload: Value) -> Value {
    let Ok(input) = serde_json::from_value::<AgentEventPayload>(payload) else {
        return error_response(reference, "invalid agent event payload");
    };
    let session_id = clean_text(input.session_id);
    let kind = clean_text(input.kind);
    if session_id.is_empty() || kind.is_empty() {
        return error_response(reference, "sessionId and kind are required");
    }
    let event = state.record_agent_event(
        session_id,
        input
            .agent_id
            .map(clean_text)
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| String::from("agent")),
        kind,
        input.text.map(clean_text).unwrap_or_default(),
    );
    json!({
        "type": "ack",
        "kind": "agent.event",
        "reference": reference,
        "ok": true,
        "agentEvent": event,
    })
}

pub(super) fn directory_roots() -> Vec<Value> {
    #[cfg(windows)]
    {
        let mut roots = Vec::new();
        for letter in b'A'..=b'Z' {
            let path = format!("{}:\\", letter as char);
            if PathBuf::from(&path).exists() {
                roots.push(json!({
                    "name": path,
                    "path": path,
                    "kind": "directory",
                    "size": 0,
                }));
            }
        }
        return roots;
    }

    #[cfg(not(windows))]
    {
        vec![json!({
            "name": "/",
            "path": "/",
            "kind": "directory",
            "size": 0,
        })]
    }
}

pub(super) fn pick_folder_with_native_dialog(
    initial_path: Option<&str>,
) -> Result<Option<String>, String> {
    let _ = initial_path;
    Err(String::from(
        "native folder picker is disabled; use the built-in folder list or paste a path",
    ))
}

pub(super) fn list_directory(path: &PathBuf, limit: usize) -> std::io::Result<Vec<Value>> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(path)?.take(limit) {
        let entry = entry?;
        let metadata = entry.metadata()?;
        let name = entry.file_name().to_string_lossy().to_string();
        entries.push(json!({
            "name": name,
            "path": entry.path().display().to_string(),
            "kind": if metadata.is_dir() { "directory" } else { "file" },
            "size": if metadata.is_file() { metadata.len() } else { 0 },
        }));
    }
    entries.sort_by(|left, right| {
        let left_kind = left["kind"].as_str().unwrap_or_default();
        let right_kind = right["kind"].as_str().unwrap_or_default();
        left_kind.cmp(right_kind).then_with(|| {
            left["name"]
                .as_str()
                .unwrap_or_default()
                .to_ascii_lowercase()
                .cmp(
                    &right["name"]
                        .as_str()
                        .unwrap_or_default()
                        .to_ascii_lowercase(),
                )
        })
    });
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use crate::config::RuntimeConfig;
    use crate::protocol::execute_protocol_text;
    use crate::state::AppState;

    /// 建立乾淨的 data_dir，回傳 (state, agent workspace 目錄)。
    fn workspace_state(name: &str) -> (Arc<AppState>, std::path::PathBuf) {
        let data_dir = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&data_dir);
        let workspace = data_dir.join("agents").join("agent_test");
        std::fs::create_dir_all(&workspace).expect("agent workspace");
        let mut config = RuntimeConfig::default();
        config.data_dir = Some(data_dir);
        (Arc::new(AppState::new(config)), workspace)
    }

    #[test]
    fn file_commands_list_read_and_write_files() {
        let (state, dir) = workspace_state("clitalk-protocol-files");
        let file = dir.join("note.txt");

        let write = execute_protocol_text(
            Arc::clone(&state),
            &format!(
                r#"{{"kind":"file.write","payload":{{"path":"{}","content":"hello"}},"confirm":true}}"#,
                file.display().to_string().replace('\\', "\\\\")
            ),
        );
        assert_eq!(write["ok"], true);

        let tree = execute_protocol_text(
            Arc::clone(&state),
            &format!(
                r#"{{"kind":"file.tree","payload":{{"root":"{}"}}}}"#,
                dir.display().to_string().replace('\\', "\\\\")
            ),
        );
        assert!(
            tree["entries"]
                .as_array()
                .expect("entries")
                .iter()
                .any(|entry| entry["name"] == "note.txt"),
            "tree={:?}",
            tree["entries"]
        );

        let read = execute_protocol_text(
            Arc::clone(&state),
            &format!(
                r#"{{"kind":"file.read","payload":{{"path":"{}"}}}}"#,
                file.display().to_string().replace('\\', "\\\\")
            ),
        );
        assert_eq!(read["file"]["content"], "hello");

        let created = dir.join("new").join("created.txt");
        let create = execute_protocol_text(
            Arc::clone(&state),
            &format!(
                r#"{{"kind":"file.create","payload":{{"path":"{}","content":"new"}},"confirm":true}}"#,
                created.display().to_string().replace('\\', "\\\\")
            ),
        );
        assert_eq!(create["ok"], true);
        assert_eq!(std::fs::read_to_string(&created).unwrap(), "new");

        let renamed = dir.join("new").join("renamed.txt");
        let rename = execute_protocol_text(
            Arc::clone(&state),
            &format!(
                r#"{{"kind":"file.rename","payload":{{"path":"{}","newPath":"{}"}},"confirm":true}}"#,
                created.display().to_string().replace('\\', "\\\\"),
                renamed.display().to_string().replace('\\', "\\\\")
            ),
        );
        assert_eq!(rename["ok"], true);
        assert!(renamed.is_file());

        let delete = execute_protocol_text(
            Arc::clone(&state),
            &format!(
                r#"{{"kind":"file.delete","payload":{{"path":"{}"}},"confirm":true}}"#,
                renamed.display().to_string().replace('\\', "\\\\")
            ),
        );
        assert_eq!(delete["ok"], true);
        assert!(!renamed.exists());

        let _ = std::fs::remove_dir_all(state.config.data_dir.as_ref().unwrap());
    }

    #[test]
    fn file_list_returns_files_from_unexpanded_subfolders() {
        let (state, dir) = workspace_state("clitalk-protocol-file-list");
        std::fs::create_dir_all(dir.join("nested").join("deep")).expect("temp dirs");
        std::fs::write(dir.join("root.txt"), "root").expect("root file");
        std::fs::write(
            dir.join("nested").join("deep").join("buried.rs"),
            "fn main() {}",
        )
        .expect("buried file");

        let listing = execute_protocol_text(
            Arc::clone(&state),
            &format!(
                r#"{{"kind":"file.list","payload":{{"root":"{}"}}}}"#,
                dir.display().to_string().replace('\\', "\\\\")
            ),
        );
        assert_eq!(listing["ok"], true);
        let entries = listing["entries"].as_array().expect("entries");
        let rels: Vec<&str> = entries
            .iter()
            .filter_map(|entry| entry["relativePath"].as_str())
            .collect();
        assert!(rels.contains(&"root.txt"));
        assert!(rels.contains(&"nested/deep/buried.rs"));

        let _ = std::fs::remove_dir_all(state.config.data_dir.as_ref().unwrap());
    }

    #[test]
    fn file_search_finds_content_with_line_numbers() {
        let (state, dir) = workspace_state("clitalk-protocol-file-search");
        std::fs::create_dir_all(dir.join("sub")).expect("temp dirs");
        std::fs::write(dir.join("alpha.txt"), "first line\nNEEDLE here\nthird").expect("alpha");
        std::fs::write(
            dir.join("sub").join("beta.txt"),
            "nothing\nanother NEEDLE\n",
        )
        .expect("beta");
        std::fs::write(dir.join("gamma.txt"), "no match at all").expect("gamma");

        let search = execute_protocol_text(
            Arc::clone(&state),
            &format!(
                r#"{{"kind":"file.search","payload":{{"root":"{}","query":"needle"}}}}"#,
                dir.display().to_string().replace('\\', "\\\\")
            ),
        );
        assert_eq!(search["ok"], true);
        let results = search["results"].as_array().expect("results");
        assert_eq!(results.len(), 2);
        let alpha = results
            .iter()
            .find(|entry| entry["relativePath"] == "alpha.txt")
            .expect("alpha result");
        assert_eq!(alpha["matches"][0]["line"], 2);
        assert!(
            alpha["matches"][0]["text"]
                .as_str()
                .unwrap()
                .contains("NEEDLE")
        );

        let _ = std::fs::remove_dir_all(state.config.data_dir.as_ref().unwrap());
    }

    #[test]
    fn file_list_and_search_skip_symlinked_paths() {
        let (state, dir) = workspace_state("clitalk-protocol-file-symlink");
        let outside = std::env::temp_dir().join("clitalk-protocol-file-symlink-outside");
        let _ = std::fs::remove_dir_all(&outside);
        std::fs::create_dir_all(&outside).expect("outside dir");
        std::fs::write(outside.join("secret.txt"), "outside needle").expect("outside file");

        let link = dir.join("linked-outside");
        if create_dir_symlink(&outside, &link).is_err() {
            let _ = std::fs::remove_dir_all(state.config.data_dir.as_ref().unwrap());
            let _ = std::fs::remove_dir_all(&outside);
            return;
        }

        let listing = execute_protocol_text(
            Arc::clone(&state),
            &format!(
                r#"{{"kind":"file.list","payload":{{"root":"{}"}}}}"#,
                dir.display().to_string().replace('\\', "\\\\")
            ),
        );
        assert_eq!(listing["ok"], true);
        assert!(
            !listing["entries"]
                .as_array()
                .unwrap()
                .iter()
                .any(|entry| entry["relativePath"] == "linked-outside/secret.txt")
        );

        let search = execute_protocol_text(
            Arc::clone(&state),
            &format!(
                r#"{{"kind":"file.search","payload":{{"root":"{}","query":"outside needle"}}}}"#,
                dir.display().to_string().replace('\\', "\\\\")
            ),
        );
        assert_eq!(search["ok"], true);
        assert_eq!(search["results"].as_array().unwrap().len(), 0);

        let _ = std::fs::remove_dir_all(state.config.data_dir.as_ref().unwrap());
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[cfg(unix)]
    fn create_dir_symlink(source: &std::path::Path, link: &std::path::Path) -> std::io::Result<()> {
        std::os::unix::fs::symlink(source, link)
    }

    #[cfg(windows)]
    fn create_dir_symlink(source: &std::path::Path, link: &std::path::Path) -> std::io::Result<()> {
        std::os::windows::fs::symlink_dir(source, link)
    }

    #[test]
    fn file_roots_returns_directory_entries() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = Arc::new(AppState::new(config));

        let roots = execute_protocol_text(Arc::clone(&state), r#"{"kind":"file.roots"}"#);

        assert_eq!(roots["ok"], true);
        assert!(roots["entries"].as_array().unwrap().iter().all(|entry| {
            entry["kind"] == "directory" && entry["path"].as_str().unwrap_or_default().len() >= 1
        }));
    }

    #[test]
    fn folder_tree_lists_unregistered_directories_for_picker() {
        let dir = std::env::temp_dir().join("clitalk-folder-picker-tree");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("pick-me")).expect("picker dir");
        std::fs::write(dir.join("note.txt"), "ignored").expect("file");

        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = Arc::new(AppState::new(config));
        let tree = execute_protocol_text(
            Arc::clone(&state),
            &format!(
                r#"{{"kind":"folder.tree","payload":{{"path":"{}"}}}}"#,
                dir.display().to_string().replace('\\', "\\\\")
            ),
        );

        assert_eq!(tree["ok"], true);
        assert!(
            tree["entries"]
                .as_array()
                .unwrap()
                .iter()
                .any(|entry| { entry["kind"] == "directory" && entry["name"] == "pick-me" })
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// workspace 內可讀；workspace 外與沒有 data_dir 時一律拒絕。
    #[test]
    fn file_commands_reject_paths_outside_the_agent_workspace() {
        let (state, allowed) = workspace_state("clitalk-protocol-allowed");
        let inside = allowed.join("inside.txt");
        std::fs::write(&inside, "fine").expect("inside file");
        let outside = std::env::temp_dir().join("clitalk-protocol-outside.txt");
        let _ = std::fs::remove_file(&outside);
        std::fs::write(&outside, "secret").expect("outside file");

        let ok = execute_protocol_text(
            Arc::clone(&state),
            &format!(
                r#"{{"kind":"file.read","payload":{{"path":"{}"}}}}"#,
                inside.display().to_string().replace('\\', "\\\\")
            ),
        );
        assert_eq!(ok["ok"], true);
        assert_eq!(ok["file"]["content"], "fine");

        let read = execute_protocol_text(
            Arc::clone(&state),
            &format!(
                r#"{{"kind":"file.read","payload":{{"path":"{}"}}}}"#,
                outside.display().to_string().replace('\\', "\\\\")
            ),
        );
        assert_eq!(read["ok"], false);
        assert!(
            read["error"]
                .as_str()
                .unwrap_or_default()
                .contains("outside the agent workspace"),
            "error={:?}",
            read["error"]
        );

        let write = execute_protocol_text(
            Arc::clone(&state),
            &format!(
                r#"{{"kind":"file.write","payload":{{"path":"{}","content":"pwned"}},"confirm":true}}"#,
                outside.display().to_string().replace('\\', "\\\\")
            ),
        );
        assert_eq!(write["ok"], false);
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "secret");

        let mut no_data = RuntimeConfig::default();
        no_data.data_dir = None;
        let bare = Arc::new(AppState::new(no_data));
        let denied = execute_protocol_text(
            Arc::clone(&bare),
            &format!(
                r#"{{"kind":"file.read","payload":{{"path":"{}"}}}}"#,
                outside.display().to_string().replace('\\', "\\\\")
            ),
        );
        assert_eq!(denied["ok"], false);
        assert!(
            denied["error"]
                .as_str()
                .unwrap_or_default()
                .contains("no agent workspace folder is available"),
            "error={:?}",
            denied["error"]
        );

        let _ = std::fs::remove_dir_all(state.config.data_dir.as_ref().unwrap());
        let _ = std::fs::remove_file(&outside);
    }

    #[test]
    fn agent_events_are_queryable_through_protocol() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = Arc::new(AppState::new(config));

        let created = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"agent.event","payload":{"sessionId":"sess_1","agentId":"agent_1","kind":"message","text":"hello"}}"#,
        );
        assert_eq!(created["ok"], true);

        let queried = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"query","resource":"agentEvents"}"#,
        );
        assert_eq!(queried["data"][0]["text"], "hello");
    }
}
