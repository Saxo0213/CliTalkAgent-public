use std::collections::BTreeSet;

/// 一個 toolset 定義：直接成員（tools）+ 遞迴包含的其他 toolset（includes）。
pub struct ToolsetDef {
    pub name: &'static str,
    pub description: &'static str,
    pub tools: &'static [&'static str],
    pub includes: &'static [&'static str],
}

pub const TOOLSETS: &[ToolsetDef] = &[
    ToolsetDef {
        name: "assistant",
        description: "通用助理（任意需求）",
        tools: &["general"],
        includes: &[],
    },
    ToolsetDef {
        name: "full",
        description: "所有內建工具（assistant）",
        tools: &[],
        includes: &["assistant"],
    },
];

/// 把一個 toolset 名稱遞迴展開成一組工具 id（已排序、去重）。
/// - `"all"` / `"*"` → 所有 toolset 的聯集。
/// - 未知名稱 → 空。
/// - `includes` 會遞迴展開，並偵測環避免無限遞迴。
pub fn resolve_toolset(name: &str) -> Vec<String> {
    let mut out = BTreeSet::new();
    if name == "all" || name == "*" {
        for def in TOOLSETS {
            collect(def.name, &mut out, &mut Vec::new());
        }
    } else {
        collect(name, &mut out, &mut Vec::new());
    }
    out.into_iter().collect()
}

/// 列出所有具名 toolset 的 (name, description)。
pub fn list_toolsets() -> Vec<(&'static str, &'static str)> {
    TOOLSETS
        .iter()
        .map(|def| (def.name, def.description))
        .collect()
}

fn collect(name: &str, out: &mut BTreeSet<String>, stack: &mut Vec<String>) {
    if stack.iter().any(|visited| visited == name) {
        return;
    }
    let Some(def) = TOOLSETS.iter().find(|def| def.name == name) else {
        return;
    };
    stack.push(name.to_string());
    for tool in def.tools {
        out.insert((*tool).to_string());
    }
    for included in def.includes {
        collect(included, out, stack);
    }
    stack.pop();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_direct_members() {
        assert_eq!(resolve_toolset("assistant"), vec![String::from("general")]);
    }

    #[test]
    fn resolves_includes_recursively() {
        let full = resolve_toolset("full");
        assert!(full.contains(&String::from("general")));
        assert_eq!(full.len(), 1);
    }

    #[test]
    fn all_alias_is_union_of_every_toolset() {
        let all = resolve_toolset("all");
        let star = resolve_toolset("*");
        assert_eq!(all, star);
        assert!(all.contains(&String::from("general")));
    }

    #[test]
    fn unknown_toolset_is_empty() {
        assert!(resolve_toolset("does-not-exist").is_empty());
    }

    #[test]
    fn lists_all_named_toolsets() {
        let names: Vec<&str> = list_toolsets().into_iter().map(|(name, _)| name).collect();
        assert!(names.contains(&"assistant"));
        assert!(names.contains(&"full"));
    }
}
