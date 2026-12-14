use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{Value, json};

use super::model::{
    Acceptance, Alignment, Decision, Feasibility, Instance, Job, JobStatus, ParamSpec, ParamType,
    Params, TaskCard, ToolSpec,
};
use crate::config::RuntimeConfig;
use crate::state::AppState;

pub fn temp_dir(tag: &str) -> PathBuf {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let dir = std::env::temp_dir().join(format!("clitalk-factory2-{tag}-{nonce}"));
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

pub fn state_with(dir: &Path) -> Arc<AppState> {
    let mut config = RuntimeConfig::default();
    config.data_dir = Some(dir.to_path_buf());
    Arc::new(AppState::new(config))
}

pub fn obj(value: Value) -> Params {
    value.as_object().cloned().expect("object")
}

/// `node --version` 的主版號；沒有 node → `None`。
pub fn node_major() -> Option<u32> {
    let output = std::process::Command::new("node")
        .arg("--version")
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    text.trim()
        .trim_start_matches('v')
        .split('.')
        .next()?
        .parse()
        .ok()
}

/// 沙箱權限模型穩定（Node ≥ 24）才跑真沙箱測試。
pub fn sandbox_node_available() -> bool {
    node_major().is_some_and(|major| major >= 24)
}

pub fn city_spec() -> Vec<ParamSpec> {
    vec![
        ParamSpec {
            name: String::from("city"),
            kind: ParamType::String,
            required: true,
            default: None,
            description: String::from("要查的城市"),
            example: Some(json!("Taichung")),
        },
        ParamSpec {
            name: String::from("days"),
            kind: ParamType::Integer,
            required: false,
            default: Some(json!(3)),
            description: String::from("要看幾天"),
            example: None,
        },
    ]
}

pub fn card(tool_name: &str) -> TaskCard {
    TaskCard {
        goal: String::from("查城市天氣"),
        program: ToolSpec {
            name: tool_name.to_string(),
            purpose: String::from("查指定城市的天氣預報"),
            keywords: Vec::new(),
            params: city_spec(),
            limits: Vec::new(),
            endpoints: vec![String::from("https://example.invalid/weather")],
        },
        instance: Instance {
            params: obj(json!({"city": "Taichung", "days": 3})),
        },
        example_params: obj(json!({"city": "Chiayi", "days": 5})),
        sources: Vec::new(),
        feasibility: vec![Feasibility {
            item: String::from("天氣預報"),
            feasible: true,
            reason: String::from("公開 API"),
        }],
        output_example: String::from("台中 3 天：晴"),
        acceptance: vec![Acceptance {
            target: String::from("有輸出"),
            check: String::from("看 stdout"),
            pass: String::from("非空"),
        }],
        privacy: Default::default(),
        guidance_used: Vec::new(),
    }
}

pub fn job(id: &str, status: JobStatus) -> Job {
    Job {
        id: id.to_string(),
        requirement: String::from("每天告訴我台中天氣"),
        prior_work: None,
        requester_identity: None,
        requester_session_id: None,
        requester_agent_id: None,
        deliver: None,
        conversation: None,
        evidence: Default::default(),
        status,
        alignment: None,
        task_card: None,
        guidance_snapshot: Vec::new(),
        tool_name: None,
        base_version: None,
        repair_round: 0,
        last_findings: None,
        pending_questions: Vec::new(),
        info_resume_status: None,
        info_round_count: 0,
        info_rounds: Vec::new(),
        reuse: None,
        published: None,
        created_at: 1,
        updated_at: 1,
    }
}

/// 已有任務卡（NEW）的工作。
pub fn job_with_card(id: &str, status: JobStatus, tool_name: &str) -> Job {
    let mut job = job(id, status);
    job.alignment = Some(Alignment {
        goal: String::from("查城市天氣"),
        items: Vec::new(),
        assumptions: Vec::new(),
        decision: Decision::New {
            reason: String::from("目錄沒有"),
        },
    });
    job.task_card = Some(card(tool_name));
    job.tool_name = Some(tool_name.to_string());
    job
}
