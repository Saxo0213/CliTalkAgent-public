use crate::model::ToolDef;
use crate::registry::Registry;

fn default_tools() -> Vec<ToolDef> {
    vec![ToolDef {
        id: String::from("general"),
        display_zh: String::from("一般助理"),
        mcp_tool: String::new(),
        keywords: Vec::new(),
        model: String::from(crate::site_settings::default_model()),
        skill: String::new(),
        direct: false,
        general: true,
        toolsets: vec![String::from("assistant")],
        enabled: true,
    }]
}

/// 判斷某工具 id 是否為預設工具。
pub fn is_default_tool_id(id: &str) -> bool {
    default_tools().iter().any(|tool| tool.id == id)
}

/// 把預設工具寫進 registry；已存在同 id、或使用者刪過的工具略過（不覆蓋使用者的修改）。回傳這次實際新增的 id。
pub fn seed_default_tools(registry: &Registry) -> Vec<String> {
    let mut added = Vec::new();
    for tool in default_tools() {
        let id = tool.id.clone();
        if registry.add_tool_def_if_missing(tool) {
            added.push(id);
        }
    }
    added
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 刪掉的預設工具重新載入後也不再種回；刪掉自訂工具不影響之後的種子。
    #[test]
    fn removed_default_tool_is_not_reseeded() {
        let dir = std::env::temp_dir().join(format!(
            "clitalk-rust-test-tool-tombstone-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let registry = Registry::with_data_dir(Some(dir.clone()));
        assert_eq!(seed_default_tools(&registry), vec![String::from("general")]);
        assert!(registry.remove_tool_def("general"));
        drop(registry);

        let registry = Registry::with_data_dir(Some(dir.clone()));
        assert!(
            seed_default_tools(&registry).is_empty(),
            "刪過的預設工具不能長回來"
        );
        assert!(!registry.list_tool_defs_json().contains("\"general\""));

        let mut custom = default_tools().remove(0);
        custom.id = String::from("garden-plan");
        custom.general = false;
        registry.upsert_tool_def(custom);
        assert!(registry.remove_tool_def("garden-plan"));
        assert!(!is_default_tool_id("garden-plan"));
        drop(registry);
        let _ = std::fs::remove_dir_all(&dir);

        let fresh = Registry::with_data_dir(None);
        assert_eq!(seed_default_tools(&fresh), vec![String::from("general")]);
    }
}
