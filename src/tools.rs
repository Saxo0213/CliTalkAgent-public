use std::path::PathBuf;

use crate::adapters::{check_health, provider_name};
use crate::cx_tool::{CxCommand, CxRequest, run_cx};
use crate::model::{Provider, ToolKind, ToolStatus};
use crate::registry::Registry;

pub fn list_tools(registry: &Registry, data_dir: Option<PathBuf>) -> Vec<ToolStatus> {
    let mut tools = Vec::new();
    let skills =
        serde_json::from_str::<Vec<crate::model::ImportedSkill>>(&registry.list_skills_json())
            .unwrap_or_default();
    for skill in skills {
        tools.push(ToolStatus {
            name: skill.name,
            kind: ToolKind::Skill,
            enabled: skill.enabled,
            available: !skill.quarantined,
            source: skill.source_path,
            note: skill.quarantine_reason,
        });
    }

    let mcps =
        serde_json::from_str::<Vec<crate::model::ImportedMcpServer>>(&registry.list_mcps_json())
            .unwrap_or_default();
    for mcp in mcps {
        tools.push(ToolStatus {
            name: mcp.name,
            kind: ToolKind::Mcp,
            enabled: mcp.enabled,
            available: true,
            source: mcp.source_path,
            note: Some(
                format!("{} {}", mcp.command, mcp.args.join(" "))
                    .trim()
                    .to_string(),
            ),
        });
    }

    for provider in [Provider::Claude, Provider::Codex] {
        let health = check_health(provider.clone());
        tools.push(ToolStatus {
            name: provider_name(&provider).to_string(),
            kind: ToolKind::Adapter,
            enabled: true,
            available: health.available,
            source: None,
            note: health.version.or(health.error),
        });
    }

    let cx_available = run_cx(
        CxRequest {
            command: CxCommand::Skill,
            root: None,
            path: None,
            name: None,
            from: None,
            file: None,
            kind: None,
            full: false,
            context: false,
            no_tests: false,
            limit: Some(1),
            offset: None,
            all: false,
            json: false,
        },
        data_dir,
    )
    .map(|result| result.ok)
    .unwrap_or(false);
    tools.push(ToolStatus {
        name: String::from("cx"),
        kind: ToolKind::Cx,
        enabled: true,
        available: cx_available,
        source: Some(String::from("external CLI")),
        note: Some(String::from("semantic code navigation")),
    });

    for tool in crate::mcp_bridge::list_mcp_tools() {
        let enabled = registry.builtin_tool_enabled(&tool.name);
        tools.push(ToolStatus {
            name: tool.name,
            kind: ToolKind::Mcp,
            enabled,
            available: true,
            source: Some(String::from("builtin")),
            note: None,
        });
    }

    tools
}

#[cfg(test)]
mod tests {
    use crate::registry::Registry;

    use super::list_tools;

    #[test]
    fn lists_builtin_tools() {
        let registry = Registry::with_data_dir(None);
        let tools = list_tools(&registry, None);

        assert!(tools.iter().any(|tool| tool.name == "claude"));
        assert!(tools.iter().any(|tool| tool.name == "codex"));
        assert!(tools.iter().any(|tool| tool.name == "cx"));
    }

    #[test]
    fn lists_builtin_clitalk_tools_with_enabled_state() {
        use crate::model::ToolKind;

        let registry = Registry::with_data_dir(None);
        let sample = crate::mcp_bridge::list_mcp_tools()[0].name.clone();

        let tools = list_tools(&registry, None);
        let entry = tools
            .iter()
            .find(|tool| tool.name == sample && tool.source.as_deref() == Some("builtin"))
            .expect("builtin tool should be listed");
        assert_eq!(entry.kind, ToolKind::Mcp);
        assert!(entry.enabled);
        assert!(entry.available);

        assert!(registry.set_builtin_tool_enabled(&sample, false));
        let tools = list_tools(&registry, None);
        let entry = tools
            .iter()
            .find(|tool| tool.name == sample && tool.source.as_deref() == Some("builtin"))
            .expect("builtin tool should still be listed when disabled");
        assert!(!entry.enabled);
    }
}
