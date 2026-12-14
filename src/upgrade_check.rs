//! Upgrade check against a copy of a site's data folder.
//!
//! Runs the startup sync (seed skills, MCPs, tools, manifest) the way a new
//! version does on its first start, then checks that every record the site
//! already had is still there and unchanged. Never point it at a live folder:
//!
//! `CLITALK_UPGRADE_COPY=<copy of .clitalk-rust> cargo test upgrade_keeps_site_data -- --ignored --nocapture`

use std::path::PathBuf;

use serde_json::Value;

fn record_key(value: &Value) -> String {
    for key in ["id", "name"] {
        if let Some(text) = value.get(key).and_then(Value::as_str) {
            return text.to_string();
        }
    }
    value.to_string()
}

fn changed_fields(before: &Value, after: &Value) -> Vec<String> {
    match (before.as_object(), after.as_object()) {
        (Some(old), Some(new)) => old
            .iter()
            .filter(|(key, value)| new.get(*key) != Some(*value))
            .map(|(key, _)| key.clone())
            .collect(),
        _ => vec![String::from("<value>")],
    }
}

/// Lists every record of `before` that is missing or different in `after`.
fn lost_or_changed(before: &Value, after: &Value) -> Vec<String> {
    let mut problems = Vec::new();
    let Some(old) = before.as_object() else {
        return problems;
    };
    for (section, old_value) in old {
        let new_value = after.get(section).unwrap_or(&Value::Null);
        match (old_value.as_array(), new_value.as_array()) {
            (Some(old_items), Some(new_items)) => {
                for item in old_items {
                    let key = record_key(item);
                    match new_items
                        .iter()
                        .find(|candidate| record_key(candidate) == key)
                    {
                        None => problems.push(format!("{section}: {key} removed")),
                        Some(found) if found != item => problems.push(format!(
                            "{section}: {key} changed {:?}",
                            changed_fields(item, found)
                        )),
                        Some(_) => {}
                    }
                }
            }
            _ if old_value != new_value => problems.push(format!(
                "{section}: changed {:?}",
                changed_fields(old_value, new_value)
            )),
            _ => {}
        }
    }
    problems
}

fn added(before: &Value, after: &Value, section: &str) -> Vec<String> {
    let old_items = before.get(section).and_then(Value::as_array);
    let new_items = after.get(section).and_then(Value::as_array);
    let (Some(old_items), Some(new_items)) = (old_items, new_items) else {
        return Vec::new();
    };
    new_items
        .iter()
        .map(record_key)
        .filter(|key| !old_items.iter().any(|item| &record_key(item) == key))
        .collect()
}

#[test]
#[ignore]
fn upgrade_keeps_site_data() {
    let dir = PathBuf::from(
        std::env::var("CLITALK_UPGRADE_COPY").expect("set CLITALK_UPGRADE_COPY to a copy"),
    );
    let read = |name: &str| std::fs::read(dir.join(name)).ok();
    let registry_before: Value =
        serde_json::from_slice(&read("registry.json").expect("registry.json")).unwrap();
    let config_before = read("config.json");
    let manifest_before = read("mcp_manifest.json");
    let site_tools_before = crate::mcp_manifest::load_site_manifest(Some(&dir)).len();

    let mut config = crate::config::RuntimeConfig::load_from_data_dir(Some(&dir))
        .expect("config.json must load")
        .unwrap_or_default();
    config.data_dir = Some(dir.clone());
    config.database_url = None;
    let state = crate::state::AppState::new(config);
    crate::skill_defaults::sync_builtin_defaults(&state);
    let manifest = crate::mcp_manifest::load_manifest(Some(&dir));
    state.registry.persist().expect("persist registry");

    let registry_after: Value =
        serde_json::from_slice(&read("registry.json").expect("registry.json")).unwrap();
    let problems = lost_or_changed(&registry_before, &registry_after);
    for section in ["importedSkills", "importedMcps", "tools"] {
        println!(
            "{section}: before {} after {} added {:?}",
            registry_before[section].as_array().map_or(0, Vec::len),
            registry_after[section].as_array().map_or(0, Vec::len),
            added(&registry_before, &registry_after, section)
        );
    }
    println!(
        "manifest tools: {} (site file entries kept: {site_tools_before})",
        manifest.len()
    );
    for problem in &problems {
        println!("PROBLEM {problem}");
    }
    assert_eq!(read("config.json"), config_before, "config.json changed");
    assert_eq!(
        read("mcp_manifest.json"),
        manifest_before,
        "mcp_manifest.json changed"
    );
    assert!(
        problems.is_empty(),
        "{} records lost or changed",
        problems.len()
    );
}
