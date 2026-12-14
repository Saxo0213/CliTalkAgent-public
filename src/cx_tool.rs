use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::process_runner::{ProcessRequest, ProcessRunner};

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CxRequest {
    pub command: CxCommand,
    pub root: Option<String>,
    pub path: Option<String>,
    pub name: Option<String>,
    pub from: Option<String>,
    pub file: Option<String>,
    pub kind: Option<String>,
    #[serde(default)]
    pub full: bool,
    #[serde(default)]
    pub context: bool,
    #[serde(default)]
    pub no_tests: bool,
    pub limit: Option<usize>,
    pub offset: Option<usize>,
    #[serde(default)]
    pub all: bool,
    #[serde(default)]
    pub json: bool,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum CxCommand {
    Overview,
    Symbols,
    Definition,
    References,
    Skill,
    LangList,
    CachePath,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CxResult {
    pub ok: bool,
    pub command: CxCommandResult,
    pub stdout: String,
    pub stderr: String,
    pub code: Option<i32>,
    pub timed_out: bool,
    pub json: Option<Value>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CxCommandResult {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: Option<String>,
}

pub fn run_cx(request: CxRequest, data_dir: Option<PathBuf>) -> Result<CxResult, String> {
    let command = build_cx_command(&request)?;
    let result = ProcessRunner::run(ProcessRequest {
        program: command.program.clone(),
        args: command.args.clone(),
        cwd: command.cwd.as_ref().map(PathBuf::from),
        timeout: Some(Duration::from_secs(30)),
        env: data_dir
            .map(|dir| {
                vec![(
                    String::from("CX_CACHE_DIR"),
                    dir.join("cx-cache").display().to_string(),
                )]
            })
            .unwrap_or_default(),
        stdin: None,
        env_remove: Vec::new(),
        env_clear: false,
    })
    .map_err(|err| format!("cx failed to start: {err}"))?;

    let parsed_json = request
        .json
        .then(|| serde_json::from_str::<Value>(&result.stdout).ok())
        .flatten();
    Ok(CxResult {
        ok: result.code == Some(0),
        command,
        stdout: result.stdout,
        stderr: result.stderr,
        code: result.code,
        timed_out: result.timed_out,
        json: parsed_json,
    })
}

pub fn build_cx_command(request: &CxRequest) -> Result<CxCommandResult, String> {
    let mut args = Vec::new();

    if let Some(root) = clean_optional(&request.root) {
        args.push(String::from("--root"));
        args.push(root);
    }
    if request.json {
        args.push(String::from("--json"));
    }
    if request.no_tests {
        args.push(String::from("--no-tests"));
    }
    if request.all {
        args.push(String::from("--all"));
    }
    if let Some(limit) = request.limit {
        args.push(String::from("--limit"));
        args.push(limit.to_string());
    }
    if let Some(offset) = request.offset {
        args.push(String::from("--offset"));
        args.push(offset.to_string());
    }

    match request.command {
        CxCommand::Overview => {
            args.push(String::from("overview"));
            args.push(clean_required(&request.path, "path")?);
            if request.full {
                args.push(String::from("--full"));
            }
        }
        CxCommand::Symbols => {
            args.push(String::from("symbols"));
            push_opt(&mut args, "--file", &request.file);
            push_opt(&mut args, "--name", &request.name);
            push_opt(&mut args, "--kind", &request.kind);
        }
        CxCommand::Definition => {
            args.push(String::from("definition"));
            args.push(String::from("--name"));
            args.push(clean_required(&request.name, "name")?);
            push_opt(&mut args, "--from", &request.from);
            push_opt(&mut args, "--kind", &request.kind);
        }
        CxCommand::References => {
            args.push(String::from("references"));
            args.push(String::from("--name"));
            args.push(clean_required(&request.name, "name")?);
            push_opt(&mut args, "--file", &request.file);
            if request.context {
                args.push(String::from("--context"));
            }
        }
        CxCommand::Skill => args.push(String::from("skill")),
        CxCommand::LangList => {
            args.push(String::from("lang"));
            args.push(String::from("list"));
        }
        CxCommand::CachePath => {
            args.push(String::from("cache"));
            args.push(String::from("path"));
        }
    }

    Ok(CxCommandResult {
        program: String::from("cx"),
        args,
        cwd: None,
    })
}

fn push_opt(args: &mut Vec<String>, flag: &str, value: &Option<String>) {
    if let Some(value) = clean_optional(value) {
        args.push(String::from(flag));
        args.push(value);
    }
}

fn clean_required(value: &Option<String>, name: &str) -> Result<String, String> {
    clean_optional(value).ok_or_else(|| format!("cx {name} is required"))
}

fn clean_optional(value: &Option<String>) -> Option<String> {
    value
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}

#[cfg(test)]
mod tests {
    use super::{CxCommand, CxRequest, build_cx_command};

    #[test]
    fn builds_overview_command() {
        let command = build_cx_command(&CxRequest {
            command: CxCommand::Overview,
            root: Some(String::from("E:\\LegacyApp")),
            path: Some(String::from("src")),
            name: None,
            from: None,
            file: None,
            kind: None,
            full: true,
            context: false,
            no_tests: true,
            limit: Some(20),
            offset: Some(0),
            all: false,
            json: true,
        })
        .expect("cx command");

        assert_eq!(command.program, "cx");
        assert_eq!(
            command.args,
            vec![
                "--root",
                "E:\\LegacyApp",
                "--json",
                "--no-tests",
                "--limit",
                "20",
                "--offset",
                "0",
                "overview",
                "src",
                "--full"
            ]
        );
    }

    #[test]
    fn requires_definition_name() {
        let err = build_cx_command(&CxRequest {
            command: CxCommand::Definition,
            root: None,
            path: None,
            name: None,
            from: None,
            file: None,
            kind: None,
            full: false,
            context: false,
            no_tests: false,
            limit: None,
            offset: None,
            all: false,
            json: false,
        })
        .expect_err("name is required");

        assert_eq!(err, "cx name is required");
    }
}
