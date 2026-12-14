use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LockResult, Mutex, MutexGuard, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::json;

use crate::config::RuntimeConfig;
use crate::memory_distill::{ToolUse, TurnRecord};
use crate::state::{AppState, DeliverPlatform, DeliverTarget};

/// 啟動一隻常駐 stream-json claude 所需的規格（程式、參數、cwd、env）。
pub struct StreamSpawnSpec {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub env: Vec<(String, String)>,
    pub env_remove: Vec<String>,
}

const MAX_EVENT_LOG: usize = 4096;

const TURN_POLL_INTERVAL: Duration = Duration::from_millis(500);

pub const TURN_STALLED_MARKER: &str = "turn-stalled";

/// 這個 IO 錯誤是不是 `run_turn` 的「回合停滯」判定（而非一般 IO/spawn 失敗）。
pub fn is_turn_stalled_error(err: &std::io::Error) -> bool {
    err.kind() == std::io::ErrorKind::TimedOut && err.to_string().contains(TURN_STALLED_MARKER)
}

fn turn_stalled_error(idle: Duration) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::TimedOut,
        format!(
            "{TURN_STALLED_MARKER}: no stream-json activity for {}s",
            idle.as_secs()
        ),
    )
}

/// 回合等下一行事件的結果（見 [`wait_next_event`]）。
#[derive(Debug)]
enum TurnWait {
    Line(String),
    Stalled(Duration),
    Ended,
}

/// 等本回合的下一行 stream-json 事件，並存三道退出條件：
/// `cancel` 取消、`deadline` 總時長上限、`stall` 停滯門檻（`None` ＝停用）。
/// 停滯以 `last_event` 為時鐘，每次輪詢重讀；收到事件即把時鐘歸零。
fn wait_next_event(
    rx: &mpsc::Receiver<String>,
    deadline: Instant,
    stall: Option<Duration>,
    last_event: &Mutex<Instant>,
    cancel: &AtomicBool,
) -> TurnWait {
    let poll = match stall {
        Some(limit) if limit < TURN_POLL_INTERVAL => limit.max(Duration::from_millis(1)),
        _ => TURN_POLL_INTERVAL,
    };
    loop {
        if cancel.load(Ordering::Relaxed) {
            return TurnWait::Ended;
        }
        let now = Instant::now();
        if let Some(limit) = stall {
            let idle = now.saturating_duration_since(*recover(last_event.lock()));
            if idle >= limit {
                return TurnWait::Stalled(idle);
            }
        }
        let remaining = deadline.saturating_duration_since(now);
        if remaining.is_zero() {
            return TurnWait::Ended;
        }
        match rx.recv_timeout(remaining.min(poll)) {
            Ok(line) => {
                *recover(last_event.lock()) = Instant::now();
                return TurnWait::Line(line);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => return TurnWait::Ended,
        }
    }
}

/// 一隻跑在管道裡的常駐 claude 子行程；stdout 的 NDJSON 由背景執行緒逐行推出。
struct StreamSession {
    child: Mutex<Child>,
    stdin: Mutex<ChildStdin>,
}

impl StreamSession {
    /// spawn `program`（含 `args`/`cwd`/`env`），stdin/stdout/stderr 全接管道。
    /// `on_line` 由背景讀取執行緒在每讀到一行 stdout 時呼叫（原始 JSON 字串），直到 EOF。
    fn spawn<F>(
        program: &str,
        args: &[String],
        cwd: Option<&Path>,
        env: &[(String, String)],
        env_remove: &[String],
        on_line: F,
    ) -> std::io::Result<Self>
    where
        F: Fn(String) + Send + 'static,
    {
        let mut command = Command::new(program);
        command.args(args);
        if let Some(cwd) = cwd {
            command.current_dir(cwd);
        }
        for key in env_remove {
            command.env_remove(key);
        }
        for (key, value) in env {
            command.env(key, value);
        }
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = command.spawn()?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::Other, "no stdin"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::Other, "no stdout"))?;
        if let Some(mut stderr) = child.stderr.take() {
            thread::spawn(move || {
                let mut buf = [0u8; 4096];
                while let Ok(n) = stderr.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                }
            });
        }

        thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let trimmed = line.trim_end_matches(['\r', '\n']);
                        if !trimmed.is_empty() {
                            on_line(trimmed.to_string());
                        }
                    }
                }
            }
        });

        Ok(Self {
            child: Mutex::new(child),
            stdin: Mutex::new(stdin),
        })
    }

    /// 把一輪 user 訊息包成 stream-json 的 `user` 事件寫進 stdin（一行 + 換行）。
    fn write_user_turn(&self, message: &str) -> std::io::Result<()> {
        let payload = json!({
            "type": "user",
            "message": { "role": "user", "content": message }
        });
        let mut stdin = recover(self.stdin.lock());
        stdin.write_all(payload.to_string().as_bytes())?;
        stdin.write_all(b"\n")?;
        stdin.flush()
    }

    /// 結束子行程連同它底下的整棵行程樹（bash、python、瀏覽器、MCP 伺服器），不留孤兒。
    fn kill(&self) {
        let mut child = recover(self.child.lock());
        crate::process_tree::kill_tree(child.id());
        let _ = child.kill();
        let _ = child.try_wait();
    }
}

/// 一個常駐 entry：活著的 claude、事件記錄、訂閱者、回合鎖與近期回合紀錄。
struct StreamEntry {
    session: StreamSession,
    event_log: Arc<Mutex<Vec<String>>>,
    subscribers: Arc<Mutex<Vec<mpsc::Sender<String>>>>,
    turn_lock: Mutex<()>,
    recent_turns: Arc<Mutex<Vec<TurnRecord>>>,
    turns_completed: Mutex<u64>,
    last_activity: Arc<Mutex<Instant>>,
    last_turn_event: Mutex<Instant>,
    last_review_turns: Mutex<u64>,
    captured_session_id: Mutex<Option<String>>,
    checkpoint_requested: Mutex<Option<u64>>,
    sync_active: Arc<AtomicBool>,
    relay_queue: Arc<Mutex<Vec<RelayResult>>>,
    relay_high_water: Mutex<u64>,
}

/// sink 排進中繼佇列的一顆 result 及其判定訊號。
struct RelayResult {
    seq: u64,
    text: String,
    sync_active_at_emit: bool,
    saw_activity: bool,
    within_grace: bool,
    origin_task_notification: bool,
}

const MAX_RELAY_QUEUE: usize = 128;
const RELAY_SPAWN_GRACE: Duration = Duration::from_secs(4);

/// 依 sessionId 持久化 stream-json claude：重連重接同一隻、明確 reset 才殺。
#[derive(Default)]
pub struct StreamJsonManager {
    entries: Mutex<std::collections::HashMap<String, Arc<StreamEntry>>>,
}

impl StreamJsonManager {
    /// 取得（或建立）某 session 的常駐 entry。回 (entry, fresh)。
    fn ensure_entry(
        &self,
        session_id: &str,
        spawn: impl FnOnce() -> std::io::Result<StreamSpawnSpec>,
    ) -> std::io::Result<(Arc<StreamEntry>, bool)> {
        let mut entries = recover(self.entries.lock());
        if let Some(entry) = entries.get(session_id) {
            return Ok((Arc::clone(entry), false));
        }
        let spec = spawn()?;
        let event_log: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let subscribers: Arc<Mutex<Vec<mpsc::Sender<String>>>> = Arc::new(Mutex::new(Vec::new()));
        let sync_active = Arc::new(AtomicBool::new(false));
        let relay_queue: Arc<Mutex<Vec<RelayResult>>> = Arc::new(Mutex::new(Vec::new()));
        let spawned_at = Instant::now();
        let sink_log = Arc::clone(&event_log);
        let sink_subs = Arc::clone(&subscribers);
        let sink_sync_active = Arc::clone(&sync_active);
        let sink_result_seq = Arc::new(Mutex::new(0u64));
        let sink_saw_activity = Arc::new(AtomicBool::new(false));
        let sink_relay_queue = Arc::clone(&relay_queue);
        let sink_origin_task_notification = Arc::new(AtomicBool::new(false));
        let last_activity: Arc<Mutex<Instant>> = Arc::new(Mutex::new(Instant::now()));
        let sink_last_activity = Arc::clone(&last_activity);
        let session = StreamSession::spawn(
            &spec.program,
            &spec.args,
            spec.cwd.as_deref(),
            &spec.env,
            &spec.env_remove,
            move |line| {
                *recover(sink_last_activity.lock()) = Instant::now();
                {
                    let mut log = recover(sink_log.lock());
                    log.push(line.clone());
                    let overflow = log.len().saturating_sub(MAX_EVENT_LOG);
                    if overflow > 0 {
                        log.drain(0..overflow);
                    }
                }
                if crate::adapters::claude_stream_is_turn_activity(&line) {
                    sink_saw_activity.store(true, Ordering::SeqCst);
                }
                if crate::adapters::claude_stream_user_origin_is_task_notification(&line) {
                    sink_origin_task_notification.store(true, Ordering::SeqCst);
                }
                if let Some(text) = crate::adapters::claude_stream_result_text(&line) {
                    let seq = {
                        let mut seq = recover(sink_result_seq.lock());
                        *seq += 1;
                        *seq
                    };
                    let record = RelayResult {
                        seq,
                        text,
                        sync_active_at_emit: sink_sync_active.load(Ordering::SeqCst),
                        saw_activity: sink_saw_activity.swap(false, Ordering::SeqCst),
                        within_grace: spawned_at.elapsed() < RELAY_SPAWN_GRACE,
                        origin_task_notification: sink_origin_task_notification
                            .swap(false, Ordering::SeqCst),
                    };
                    let mut queue = recover(sink_relay_queue.lock());
                    queue.push(record);
                    let overflow = queue.len().saturating_sub(MAX_RELAY_QUEUE);
                    if overflow > 0 {
                        queue.drain(0..overflow);
                    }
                }
                recover(sink_subs.lock()).retain(|tx| tx.send(line.clone()).is_ok());
            },
        )?;
        let entry = Arc::new(StreamEntry {
            session,
            event_log,
            subscribers,
            turn_lock: Mutex::new(()),
            recent_turns: Arc::new(Mutex::new(Vec::new())),
            turns_completed: Mutex::new(0),
            last_activity,
            last_turn_event: Mutex::new(Instant::now()),
            last_review_turns: Mutex::new(0),
            captured_session_id: Mutex::new(None),
            checkpoint_requested: Mutex::new(None),
            sync_active,
            relay_queue,
            relay_high_water: Mutex::new(0),
        });
        entries.insert(session_id.to_string(), Arc::clone(&entry));
        Ok((entry, true))
    }

    /// 新增一個訂閱者，回 (目前 event_log 快照, 接收端)。
    pub fn attach(
        &self,
        session_id: &str,
        spawn: impl FnOnce() -> std::io::Result<StreamSpawnSpec>,
    ) -> std::io::Result<(Vec<String>, mpsc::Receiver<String>)> {
        let (entry, _fresh) = self.ensure_entry(session_id, spawn)?;
        let (tx, rx) = mpsc::channel();
        recover(entry.subscribers.lock()).push(tx);
        let snapshot = recover(entry.event_log.lock()).clone();
        Ok((snapshot, rx))
    }

    /// 把一個程式化回合餵進該 session 的常駐 claude，從事件流抽出回覆。
    /// 寫 user JSON、累積 assistant 文字/工具/MCP，收到 `result` 事件即回。
    ///
    /// - `timeout`：總時長上限，到了回 `Ok(None)`。
    /// - `stall`：停滯門檻（`None` ＝停用），連續這麼久沒有事件即回 `Err`（[`is_turn_stalled_error`] 可辨識）。
    /// - `emit`：回合期間的即時事件廣播回呼（`agent.partial` / `status`，以 `session_id` 為 key），發送失敗非致命。
    ///
    /// 同時產一筆 [`TurnRecord`] 存進 `recent_turns`。
    pub fn run_turn(
        &self,
        session_id: &str,
        agent_id: &str,
        spawn: impl FnOnce() -> std::io::Result<StreamSpawnSpec>,
        message: &str,
        timeout: Duration,
        stall: Option<Duration>,
        cancel: &Arc<AtomicBool>,
        emit: impl Fn(&str),
    ) -> std::io::Result<Option<String>> {
        let (entry, fresh) = self.ensure_entry(session_id, spawn)?;
        let _turn = recover(entry.turn_lock.lock());
        *recover(entry.last_activity.lock()) = Instant::now();
        entry.sync_active.store(true, Ordering::SeqCst);
        let _sync_guard = SyncActiveGuard(entry.sync_active.as_ref());

        let (tx, rx) = mpsc::channel();
        recover(entry.subscribers.lock()).push(tx);

        if fresh {
            let drain_cap = Instant::now() + Duration::from_secs(2);
            while Instant::now() < drain_cap {
                match rx.recv_timeout(Duration::from_millis(300)) {
                    Ok(_) => continue,
                    Err(_) => break,
                }
            }
        }

        entry.session.write_user_turn(message)?;

        emit(
            &serde_json::json!({
                "type": "status",
                "status": {
                    "sessionId": session_id,
                    "agentId": agent_id,
                    "kind": "thinking",
                    "text": "思考中",
                },
            })
            .to_string(),
        );

        let deadline = Instant::now() + timeout;
        *recover(entry.last_turn_event.lock()) = Instant::now();
        let mut assistant_text = String::new();
        let mut tool_uses: Vec<ToolUse> = Vec::new();
        let mut last_label: Option<String> = None;
        let mut saw_activity = false;
        let mut had_effective_output = false;
        let mut had_tool_activity = false;

        loop {
            let line = match wait_next_event(
                &rx,
                deadline,
                stall,
                &entry.last_turn_event,
                cancel.as_ref(),
            ) {
                TurnWait::Line(line) => line,
                TurnWait::Stalled(idle) => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        crate::adapters::ProviderTurnFailure {
                            detail: turn_stalled_error(idle).to_string(),
                            had_tool_activity,
                            had_effective_output,
                        },
                    ));
                }
                TurnWait::Ended => {
                    return Err(std::io::Error::other(
                        crate::adapters::ProviderTurnFailure {
                            detail: "provider turn ended without result".into(),
                            had_tool_activity,
                            had_effective_output,
                        },
                    ));
                }
            };

            if crate::adapters::claude_stream_is_turn_activity(&line) {
                saw_activity = true;
            }
            had_effective_output |= crate::adapters::provider_line_has_effective_output(
                &crate::model::Provider::Claude,
                &line,
            );
            had_tool_activity |= crate::adapters::provider_line_has_tool_activity(
                &crate::model::Provider::Claude,
                &line,
            );
            tool_uses.extend(crate::adapters::claude_stream_tool_uses(&line));
            if let Some(delta) = crate::adapters::claude_stream_text_delta(&line) {
                assistant_text.push_str(&delta);
                emit(
                    &serde_json::json!({
                        "type": "agent.partial",
                        "sessionId": session_id,
                        "agentId": agent_id,
                        "text": assistant_text,
                        "timestampMs": now_ms(),
                    })
                    .to_string(),
                );
            }
            if let Some(label) = crate::adapters::claude_stream_status_label(&line) {
                if last_label.as_deref() != Some(label.as_str()) {
                    let kind =
                        crate::adapters::claude_stream_status_kind(&line).unwrap_or("thinking");
                    emit(
                        &serde_json::json!({
                            "type": "status",
                            "status": {
                                "sessionId": session_id,
                                "agentId": agent_id,
                                "kind": kind,
                                "text": label,
                            },
                        })
                        .to_string(),
                    );
                    last_label = Some(label);
                }
            }
            if let Some(sid) = crate::adapters::claude_stream_session_id(&line) {
                *recover(entry.captured_session_id.lock()) = Some(sid);
            }

            if let Some(result_text) = crate::adapters::claude_stream_result_text(&line) {
                if !saw_activity && crate::adapters::claude_stream_result_error(&line).is_none() {
                    continue;
                }
                if let Some(error) = crate::adapters::claude_stream_result_error(&line) {
                    return Err(std::io::Error::other(
                        crate::adapters::ProviderTurnFailure {
                            detail: error,
                            had_tool_activity,
                            had_effective_output,
                        },
                    ));
                }
                let reply = if !result_text.trim().is_empty() {
                    result_text
                } else {
                    assistant_text.clone()
                };
                let record = TurnRecord {
                    user_text: strip_injection_fences(message),
                    assistant_text: reply.trim().to_string(),
                    tool_uses,
                };
                push_recent_turn(&entry.recent_turns, record);
                *recover(entry.turns_completed.lock()) += 1;
                let reply = strip_leading_timestamp(reply.trim());
                return Ok(Some(reply));
            }
        }
    }

    /// 從事件流之外回報一次進展，把停滯時鐘歸零（entry 不存在 → `false`）。
    pub fn note_turn_activity(&self, session_id: &str) -> bool {
        let entries = recover(self.entries.lock());
        let Some(entry) = entries.get(session_id) else {
            return false;
        };
        *recover(entry.last_turn_event.lock()) = Instant::now();
        true
    }

    /// 取出某 session 最近一回合從 claude stream-json 擷取到的 `session_id`。
    pub fn captured_session_id(&self, session_id: &str) -> Option<String> {
        recover(self.entries.lock())
            .get(session_id)
            .and_then(|entry| recover(entry.captured_session_id.lock()).clone())
    }

    /// 讀某 session 目前累積完成的回合數；entry 不存在 → `None`。
    pub fn turns_completed(&self, session_id: &str) -> Option<u64> {
        recover(self.entries.lock())
            .get(session_id)
            .map(|entry| *recover(entry.turns_completed.lock()))
    }

    /// 為某 session 掛上「段落結束」旗標（`at_ms`＝請求時間戳）；entry 不存在 → `false`。
    pub fn arm_checkpoint(&self, session_id: &str, at_ms: u64) -> bool {
        let entries = recover(self.entries.lock());
        let Some(entry) = entries.get(session_id) else {
            return false;
        };
        *recover(entry.checkpoint_requested.lock()) = Some(at_ms);
        true
    }

    /// 測試專用：讀出某 session 目前的 checkpoint 旗標（`Some(request_at_ms)`）。
    #[cfg(test)]
    pub(crate) fn checkpoint_requested_for_test(&self, session_id: &str) -> Option<u64> {
        recover(self.entries.lock())
            .get(session_id)
            .and_then(|entry| *recover(entry.checkpoint_requested.lock()))
    }

    /// 取出（並清空）某 session 的近期回合紀錄——session.closed / reset 時交給 D2 濃縮。
    pub fn drain_recent_turns(&self, session_id: &str) -> Vec<TurnRecord> {
        if let Some(entry) = recover(self.entries.lock()).get(session_id) {
            let mut turns = recover(entry.recent_turns.lock());
            std::mem::take(&mut *turns)
        } else {
            Vec::new()
        }
    }

    /// 回傳「已閒置 ≥ `min_idle` 且自上次自省後累積 ≥ `every_turns` 完成回合」的 session id 清單。
    /// `turns_completed == 0` 的 fresh entry 不算。
    pub(crate) fn self_review_candidates(
        &self,
        min_idle: Duration,
        every_turns: u64,
    ) -> Vec<String> {
        let now = Instant::now();
        recover(self.entries.lock())
            .iter()
            .filter(|(_, entry)| {
                let idle_ok = now.duration_since(*recover(entry.last_activity.lock())) >= min_idle;
                let turns = *recover(entry.turns_completed.lock());
                let reviewed = *recover(entry.last_review_turns.lock());
                idle_ok && turns > 0 && turns.saturating_sub(reviewed) >= every_turns
            })
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// 把某 session 的自省錨點推到目前累積回合數（含剛跑完的自省回合本身）。
    pub(crate) fn mark_self_reviewed(&self, session_id: &str) {
        if let Some(entry) = recover(self.entries.lock()).get(session_id) {
            let turns = *recover(entry.turns_completed.lock());
            *recover(entry.last_review_turns.lock()) = turns;
        }
    }

    /// 唯讀快照某 session 最近 `n` 筆回合紀錄（不 drain）。
    pub(crate) fn recent_turns_snapshot(&self, session_id: &str, n: usize) -> Vec<TurnRecord> {
        recover(self.entries.lock())
            .get(session_id)
            .map(|entry| {
                let turns = recover(entry.recent_turns.lock());
                let start = turns.len().saturating_sub(n);
                turns[start..].to_vec()
            })
            .unwrap_or_default()
    }

    /// 明確重置：殺掉並移除該 session 的 claude，下次 attach/run_turn 會重開一隻。
    pub fn reset(&self, session_id: &str) {
        if let Some(entry) = recover(self.entries.lock()).remove(session_id) {
            entry.session.kill();
        }
    }

    /// 結束所有常駐 claude 連同各自的行程樹，回傳結束的數量。
    pub fn kill_all(&self) -> usize {
        let entries: Vec<Arc<StreamEntry>> = recover(self.entries.lock())
            .drain()
            .map(|(_, entry)| entry)
            .collect();
        for entry in &entries {
            entry.session.kill();
        }
        entries.len()
    }

    /// 是否已有某 session 的常駐 claude。
    pub fn has_session(&self, session_id: &str) -> bool {
        recover(self.entries.lock()).contains_key(session_id)
    }

    /// 回傳所有「閒置超過 `idle`」的 session id（last_activity 早於 now-idle）。
    fn idle_session_ids(&self, idle: Duration) -> Vec<String> {
        let now = Instant::now();
        recover(self.entries.lock())
            .iter()
            .filter(|(_, entry)| now.duration_since(*recover(entry.last_activity.lock())) >= idle)
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// 嘗試回收一個閒置 entry：`try_lock` turn_lock 成功且鎖內重判仍閒置時，
    /// drain 出回合紀錄、移出 map 並殺掉 claude，回傳回合與判定用的原始訊號。
    /// 回 `None` ＝session 不在、正在跑回合或已不閒置。
    fn try_reap_if_idle(&self, session_id: &str, idle: Duration) -> Option<ReapedSession> {
        let entry = recover(self.entries.lock()).get(session_id).cloned()?;
        let _turn = entry.turn_lock.try_lock().ok()?;
        if Instant::now().duration_since(*recover(entry.last_activity.lock())) < idle {
            return None;
        }
        let turns = std::mem::take(&mut *recover(entry.recent_turns.lock()));
        let turns_completed = *recover(entry.turns_completed.lock());
        let captured_session_id = recover(entry.captured_session_id.lock()).clone();
        let checkpoint_requested = *recover(entry.checkpoint_requested.lock());
        recover(self.entries.lock()).remove(session_id);
        entry.session.kill();
        Some(ReapedSession {
            turns,
            turns_completed,
            captured_session_id,
            checkpoint_requested,
        })
    }
}

/// `try_reap_if_idle` 的回收結果：回合紀錄、累積回合數、provider session id 與 checkpoint 旗標。
struct ReapedSession {
    turns: Vec<TurnRecord>,
    turns_completed: u64,
    captured_session_id: Option<String>,
    checkpoint_requested: Option<u64>,
}

/// 去掉系統注入的 fence 區塊（memory-context、memory-nudge、internal-turn、system-updates、tool-progress），
/// 只留真正的使用者訊息；找不到 fence → 原樣回（trim）。
pub(crate) fn strip_injection_fences(message: &str) -> String {
    let mut out = strip_fenced_block(
        message,
        crate::memory_inject::MEMORY_FENCE_OPEN,
        crate::memory_inject::MEMORY_FENCE_CLOSE,
    );
    out = strip_fenced_block(
        &out,
        crate::memory_guidance::MEMORY_NUDGE_OPEN,
        crate::memory_guidance::MEMORY_NUDGE_CLOSE,
    );
    out = strip_fenced_block(
        &out,
        crate::internal_turn::INTERNAL_TURN_OPEN,
        crate::internal_turn::INTERNAL_TURN_CLOSE,
    );
    out = strip_fenced_block(
        &out,
        crate::system_updates::UPDATES_FENCE_OPEN,
        crate::system_updates::UPDATES_FENCE_CLOSE,
    );
    out = strip_fenced_block(
        &out,
        crate::tool_progress::PROGRESS_FENCE_OPEN,
        crate::tool_progress::PROGRESS_FENCE_CLOSE,
    );
    out.trim().to_string()
}

/// 把一種 fence 的所有成對區塊（含標記本身）從訊息中移除；不成對（只有 open）→ 原樣保留。
fn strip_fenced_block(message: &str, open_tag: &str, close_tag: &str) -> String {
    let mut out = String::new();
    let mut rest = message;
    loop {
        let Some(open) = rest.find(open_tag) else {
            out.push_str(rest);
            break;
        };
        let Some(close_rel) = rest[open..].find(close_tag) else {
            out.push_str(rest);
            break;
        };
        let close = open + close_rel + close_tag.len();
        out.push_str(&rest[..open]);
        rest = &rest[close..];
    }
    out.trim().to_string()
}

/// 砍掉回覆開頭那一顆 `[HH:MM]` 形狀的時間戳 token（含其後空白）；
/// 只有 `[` 是第一個非空白內容且括號內嚴格符合時間形狀才砍，其餘原樣回。
fn strip_leading_timestamp(reply: &str) -> String {
    let trimmed = reply.trim_start();
    if !trimmed.starts_with('[') {
        return reply.to_string();
    }
    let close = match trimmed.find(']') {
        Some(i) => i,
        None => return reply.to_string(),
    };
    let inner = &trimmed[1..close];
    if !is_timestamp_shape(inner) {
        return reply.to_string();
    }
    trimmed[close + 1..]
        .trim_start_matches(|c: char| c == ' ' || c == '\t' || c == '\u{3000}')
        .to_string()
}

/// 括號內文字是否為時間戳形狀：`HH:MM` 或 `M/D HH:MM`（含 `MM/DD HH:MM`）。
fn is_timestamp_shape(inner: &str) -> bool {
    if is_hh_mm(inner) {
        return true;
    }
    if let Some((date, time)) = inner.split_once(' ') {
        return is_m_d(date) && is_hh_mm(time);
    }
    false
}

/// `HH:MM`：時 1-2 位（0-23）、分正好 2 位（00-59）。
fn is_hh_mm(s: &str) -> bool {
    let (h, m) = match s.split_once(':') {
        Some(p) => p,
        None => return false,
    };
    if h.is_empty() || h.len() > 2 || !h.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    if m.len() != 2 || !m.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let hh: u32 = h.parse().unwrap_or(99);
    let mm: u32 = m.parse().unwrap_or(99);
    hh <= 23 && mm <= 59
}

/// `M/D`：月 1-2 位（1-12）、日 1-2 位（1-31）。
fn is_m_d(s: &str) -> bool {
    let (mo, d) = match s.split_once('/') {
        Some(p) => p,
        None => return false,
    };
    let ok = |x: &str| !x.is_empty() && x.len() <= 2 && x.bytes().all(|b| b.is_ascii_digit());
    if !ok(mo) || !ok(d) {
        return false;
    }
    let mm: u32 = mo.parse().unwrap_or(0);
    let dd: u32 = d.parse().unwrap_or(0);
    (1..=12).contains(&mm) && (1..=31).contains(&dd)
}

/// 把一筆回合紀錄塞進 bounded buffer。
fn push_recent_turn(buffer: &Arc<Mutex<Vec<TurnRecord>>>, record: TurnRecord) {
    const MAX_RECENT: usize = 256;
    let mut turns = recover(buffer.lock());
    turns.push(record);
    let overflow = turns.len().saturating_sub(MAX_RECENT);
    if overflow > 0 {
        turns.drain(0..overflow);
    }
}

/// 解析某 session 要啟動的常駐 stream-json claude 規格（cwd、指令、env）：
/// 組 cwd、身分、profile 與 resume/continue 參數；session 不存在回 `Err`。
pub(crate) fn resolve_stream_spawn_spec(
    state: &AppState,
    session_id: &str,
) -> Result<StreamSpawnSpec, String> {
    let session = state
        .registry
        .find_session(session_id)
        .ok_or_else(|| String::from("session not found"))?;
    let cwd = crate::session_spawn::compute_session_cwd(state, &session);
    if session.root_agent_id.is_some() {
        crate::agent_workspace::ensure_permissions(&cwd, &state.claude_permission_allow());
    }
    let butler = session
        .root_agent_id
        .as_deref()
        .and_then(|id| state.registry.find_butler(id));
    let agent_identity = crate::session_spawn::agent_identity_for_session(&session);
    let profile = crate::provider_profile::build_adapter_profile(
        state,
        &crate::model::Provider::Claude,
        butler.as_ref(),
        agent_identity.as_deref(),
        false,
        Some(session_id),
    )
    .ok()
    .map(|mut p| {
        if p.model.is_none() {
            p.model = Some(
                state
                    .registry
                    .session_model(session_id)
                    .unwrap_or_else(|| String::from(crate::site_settings::default_model())),
            );
        }
        p
    });
    let resume_id = session
        .provider_session_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .filter(|_| session.provider == crate::model::Provider::Claude);
    let sources = state.registry.llm_sources_state();
    let source_id = session.source_id.clone().unwrap_or_else(|| {
        crate::llm_sources::effective_default(&sources, crate::llm_sources::SYSTEM_CLAUDE_ID)
    });
    let source_env = crate::llm_sources::provider_runtime_env_for_source(
        &sources,
        &crate::model::Provider::Claude,
        &source_id,
        state.config.data_dir.as_deref(),
    )?;
    let env_remove = crate::llm_sources::provider_runtime_env_remove_for_source(
        &sources,
        &crate::model::Provider::Claude,
        &source_id,
    )?;
    let is_fresh_spawn = resume_id.is_none() && state.take_fresh_spawn(session_id);
    let mut system_prompt = crate::protocol::resolve_session_system_prompt(state, &session);
    system_prompt.push_str(CHECKPOINT_TOOL_INSTRUCTION);
    system_prompt.push_str(SCHEDULE_TOOL_INSTRUCTION);
    if is_fresh_spawn {
        system_prompt.push_str(&fresh_spawn_identity_banner(&session));
    }
    let (program, mut args) = crate::adapters::build_stream_json_claude_args(
        Some(system_prompt.as_str()),
        profile.as_ref(),
        resume_id,
    );
    if resume_id.is_none() {
        if is_fresh_spawn {
            state.record_system_event(format!(
                "freshReset：session={session_id} 開全新對話（不 --resume / 不 --continue）"
            ));
        } else if session.source_id.is_none() {
            args.extend(crate::session_spawn::continue_args(state, &cwd));
        }
    }
    state.spill_long_claude_args(&mut args);
    Ok(StreamSpawnSpec {
        program: crate::session_spawn::resolve_program(&program),
        args,
        cwd: Some(cwd),
        env: crate::session_spawn::git_bash_env()
            .into_iter()
            .chain(crate::headless_guard::python_env(
                state.config.data_dir.as_deref(),
            ))
            .chain(source_env)
            .collect(),
        env_remove,
    })
}

const CHECKPOINT_TOOL_INSTRUCTION: &str = "\n\n當你完成一個獨立的任務段落、且沒有待續事項時，\
呼叫 checkpoint_session 工具宣告段落結束（系統會在你閒置時自動翻頁，將精華蒸餾進記憶）。";

const SCHEDULE_TOOL_INSTRUCTION: &str = "\n\n需要定期監控、提醒或循環任務時，用 create_schedule \
建立持久排程（重啟不掉、結果可自動送達你的頻道），不要在對話裡自行輪詢。";

/// 產生 fresh spawn 的身分聲明系統提示片段；身分來源取自 session 記錄本身（顯示名、root agent id、工作區 cwd）。
fn fresh_spawn_identity_banner(session: &crate::model::Session) -> String {
    let root_agent_id = session
        .root_agent_id
        .as_deref()
        .filter(|id| !id.trim().is_empty())
        .unwrap_or("(無，非管家 session)");
    format!(
        "\n\n## 身分聲明（段落翻頁／自動瘦身後的全新起點）\n\
         你是 CliTalkAgent 常駐 agent「{name}」（session id：{id}；root agent id：{root_agent_id}；\
         工作區 cwd：{cwd}）。這是翻頁後的全新對話起點，先前對話的精華已蒸餾進記憶——\
         **不要**從任何共用聊天室或歷史脈絡誤認自己是別的 agent，你的身分以此聲明為準。",
        name = session.name,
        id = session.id,
        cwd = session.cwd,
    )
}

/// 判斷某 entry 是否過肥：回合數或 transcript 位元組數過門檻，回傳觸發標籤（兩者皆中時位元組優先）。
/// `auto_slim_enabled` 關閉 → 一律 `None`。
fn slim_reason(turns: u64, transcript_bytes: u64, cfg: &RuntimeConfig) -> Option<&'static str> {
    if !cfg.auto_slim_enabled {
        return None;
    }
    if transcript_bytes >= cfg.auto_slim_max_transcript_bytes {
        return Some("bytes");
    }
    if turns >= cfg.auto_slim_max_turns {
        return Some("turns");
    }
    None
}

/// 某 session 目前 transcript 檔案大小；沒有 `provider_session_id` 或檔案不存在 → 0。
/// `cwd` 為該 session 跑 claude 的工作目錄，用來挑對 transcript 檔。
fn transcript_bytes_for(provider_session_id: Option<&str>, cwd: Option<&Path>) -> u64 {
    provider_session_id
        .and_then(|id| crate::live_reflection::claude_transcript_path(id, cwd))
        .and_then(|path| std::fs::metadata(path).ok())
        .map(|meta| meta.len())
        .unwrap_or(0)
}

/// 切斷某 session 的 resume 鏈：清掉 `provider_session_id` 並標記下次 spawn 開全新對話。
pub(crate) fn cut_resume_chain(state: &AppState, session_id: &str) {
    state.registry.clear_session_provider_session_id(session_id);
    state.mark_fresh_spawn(session_id);
}

/// 一段回合是否有實質對話（任一回合 user/assistant 文字非空）。
fn has_substantive_turns(turns: &[TurnRecord]) -> bool {
    turns
        .iter()
        .any(|t| !t.user_text.trim().is_empty() || !t.assistant_text.trim().is_empty())
}

/// 把已 drain 出的回合串濃縮成事實存進記憶：背景 `-p`（唯讀 profile）產出文字後解析並 `store.save`。
/// best-effort：背景執行失敗或逾時只記系統事件；無實質對話或無身分的 session 直接略過。
pub(crate) fn distill_turns(state: &AppState, session_id: &str, turns: Vec<TurnRecord>) {
    if !has_substantive_turns(&turns) {
        return;
    }
    let Some(session) = state.registry.find_session(session_id) else {
        return;
    };
    let Some(identity) = crate::session_spawn::agent_identity_for_session(&session) else {
        return;
    };
    let scope = session
        .root_agent_id
        .clone()
        .filter(|id| !id.trim().is_empty())
        .unwrap_or_else(|| String::from("global"));

    let prompt = crate::memory_distill::build_distill_prompt(&turns);
    let butler = session
        .root_agent_id
        .as_deref()
        .and_then(|id| state.registry.find_butler(id));
    let profile = crate::provider_profile::build_adapter_profile(
        state,
        &crate::model::Provider::Claude,
        butler.as_ref(),
        None,
        true,
        None,
    )
    .ok();
    let cwd = crate::session_spawn::compute_session_cwd(state, &session);
    let mut command = distill_command(prompt, cwd, profile.as_ref());
    state.spill_long_claude_args(&mut command.args);
    let timeout = Duration::from_secs(state.config.provider_turn_timeout_seconds.clamp(30, 600));
    let result = match crate::process_runner::ProcessRunner::run(
        crate::process_runner::ProcessRequest {
            program: command.program,
            args: command.args,
            cwd: command.cwd,
            timeout: Some(timeout),
            env: command.env,
            stdin: command.stdin,
            env_remove: Vec::new(),
            env_clear: false,
        },
    ) {
        Ok(result) if result.code == Some(0) => result,
        _ => {
            state.record_system_event(format!(
                    "stream-json distill：背景 -p 失敗/逾時 session={session_id}（best-effort，略過存檔）"
                ));
            return;
        }
    };
    let text =
        match crate::adapters::parse_turn_output(&crate::model::Provider::Claude, &result.stdout) {
            Ok(turn) => turn.text,
            Err(_) => return,
        };
    let facts = crate::memory_distill::parse_memory_delta_tagged(&text);
    if facts.is_empty() {
        return;
    }
    let count = facts.len();
    let store = state.memory_for_identity(&identity);
    for (fact, tags) in facts {
        let tags = if tags.is_empty() { None } else { Some(tags) };
        let _ = store.save(crate::memory_store::SaveMemoryInput {
            scope: Some(scope.clone()),
            text: fact,
            tags,
            source: Some(String::from("session-distill")),
        });
    }
    state.record_system_event(format!(
        "stream-json distill：session={session_id} 存 {count} 條濃縮事實（scope={scope}）"
    ));
}

/// 組出蒸餾用的一次性 `-p` 指令（一律使用 Claude）。
fn distill_command(
    prompt: String,
    cwd: PathBuf,
    profile: Option<&crate::adapters::AdapterProfile>,
) -> crate::adapters::AdapterCommand {
    crate::adapters::turn_command_from_parts_with_profile(
        &crate::model::Provider::Claude,
        crate::adapters::AdapterPrompt {
            system_prompt: None,
            user_prompt: prompt,
        },
        Some(cwd),
        None,
        profile,
    )
}

/// 掃描所有閒置的 stream-json session 並回收，回收的回合在獨立 thread distill；
/// 判定肥胖或有 checkpoint 旗標時切斷 resume 鏈。
pub(crate) fn reap_idle_sessions(state: &Arc<AppState>, idle: Duration) {
    for session_id in state.stream_json_manager.idle_session_ids(idle) {
        let Some(reaped) = state
            .stream_json_manager
            .try_reap_if_idle(&session_id, idle)
        else {
            continue;
        };
        state.record_system_event(format!("stream-json idle reaped session={session_id}"));

        let session_cwd = state
            .registry
            .find_session(&session_id)
            .map(|session| crate::session_spawn::resolve_session_cwd(state, &session));
        let transcript_bytes = transcript_bytes_for(
            reaped.captured_session_id.as_deref(),
            session_cwd.as_deref(),
        );
        let auto_slim_reason = slim_reason(reaped.turns_completed, transcript_bytes, &state.config);
        if let Some(reason) = auto_slim_reason {
            cut_resume_chain(state, &session_id);
            state.record_system_event(format!(
                "🧹 session 自動瘦身：對話精華已蒸餾進記憶，下次發話以乾淨狀態接續（觸發：{reason}）"
            ));
        }

        if reaped.checkpoint_requested.is_some() {
            if auto_slim_reason.is_none() {
                cut_resume_chain(state, &session_id);
            }
            state.record_checkpoint_executed(&session_id, now_ms() as u64);
            state.record_system_event(String::from(
                "📖 段落翻頁完成：對話精華已蒸餾進記憶，下次發話以乾淨狀態接續",
            ));
        }

        let turns = reaped.turns;
        let state_for_distill = Arc::clone(state);
        std::thread::spawn(move || {
            distill_turns(&state_for_distill, &session_id, turns);
        });
    }
}

/// 啟動 idle-reaper 背景緒：週期性先跑到期的自省、再回收閒置的 stream-json session；單輪 panic 只跳過該輪。
pub fn spawn_idle_reaper(state: Arc<AppState>) {
    std::thread::spawn(move || {
        loop {
            let idle_secs = state.config.terminal_idle_timeout_seconds.max(60);
            let idle = Duration::from_secs(idle_secs);
            let interval = Duration::from_secs((idle_secs / 4).clamp(30, 300));
            std::thread::sleep(interval);
            crate::panic_guard::guard_iteration(&state, "idle_reaper", || {
                if state.config.stream_json_enabled {
                    crate::self_review::run_due_self_reviews(&state);
                    reap_idle_sessions(&state, idle);
                }
            });
        }
    });
}

/// 同步回合旗標的 RAII guard：drop 時把 `sync_active` 歸零。
struct SyncActiveGuard<'a>(&'a AtomicBool);
impl Drop for SyncActiveGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// 一顆 result 中繼判定所需的精簡欄位。
struct ResultMeta {
    seq: u64,
    autonomous: bool,
    text_nonempty: bool,
}

/// `plan_relay` 的結果：本輪要中繼的文字、更新後的高水位、以及要延到下輪再判的殘留。
struct RelayPlan {
    deliver: Vec<String>,
    high_water: u64,
    deferred: Vec<RelayResult>,
}

/// 純函式：某顆 result 是否為自主回合（非同步回合的產物）。
/// 同步回合產物與 spawn grace 內的殘留一律 false；否則 `origin_task_notification || saw_activity`。
fn classify_autonomous(
    sync_active_at_emit: bool,
    saw_activity: bool,
    within_grace: bool,
    origin_task_notification: bool,
) -> bool {
    if sync_active_at_emit {
        return false;
    }
    if within_grace {
        return false;
    }
    origin_task_notification || saw_activity
}

/// 純函式：某顆 result 是否要中繼。需有投遞目標、為自主、文字非空、序號大於高水位且當下無同步回合。
fn should_relay(
    meta: &ResultMeta,
    has_target: bool,
    high_water: u64,
    sync_active_now: bool,
) -> bool {
    has_target && meta.autonomous && meta.text_nonempty && meta.seq > high_water && !sync_active_now
}

/// 純函式：對一批（依 seq 遞增）待判 result 規劃中繼動作。
/// 符合條件者回傳已 strip 的文字；非自主或無目標者只推進高水位；自主且當下有同步回合者與其後全部延到下輪。
fn plan_relay(
    items: Vec<RelayResult>,
    has_target: bool,
    mut high_water: u64,
    sync_active_now: bool,
) -> RelayPlan {
    let mut deliver = Vec::new();
    let mut deferred = Vec::new();
    let mut iter = items.into_iter();
    while let Some(item) = iter.next() {
        if item.seq <= high_water {
            continue;
        }
        let autonomous = classify_autonomous(
            item.sync_active_at_emit,
            item.saw_activity,
            item.within_grace,
            item.origin_task_notification,
        );
        if autonomous && has_target && sync_active_now {
            deferred.push(item);
            deferred.extend(iter);
            break;
        }
        let stripped = strip_leading_timestamp(item.text.trim());
        let meta = ResultMeta {
            seq: item.seq,
            autonomous,
            text_nonempty: !stripped.trim().is_empty(),
        };
        if should_relay(&meta, has_target, high_water, sync_active_now) {
            deliver.push(stripped);
        }
        high_water = item.seq;
    }
    RelayPlan {
        deliver,
        high_water,
        deferred,
    }
}

impl StreamJsonManager {
    /// 所有目前活著的 stream session id。
    fn relay_session_ids(&self) -> Vec<String> {
        recover(self.entries.lock()).keys().cloned().collect()
    }

    /// Drain 某 session 待中繼的 result，回傳本輪要送出的（已 strip）文字。
    /// 內部推進高水位、把延後的殘留放回佇列前端；session 不存在回空。
    fn take_relay_texts(&self, session_id: &str, has_target: bool) -> Vec<String> {
        let entry = {
            let entries = recover(self.entries.lock());
            match entries.get(session_id) {
                Some(entry) => Arc::clone(entry),
                None => return Vec::new(),
            }
        };
        let items = std::mem::take(&mut *recover(entry.relay_queue.lock()));
        if items.is_empty() {
            return Vec::new();
        }
        let high_water = *recover(entry.relay_high_water.lock());
        let sync_now = entry.sync_active.load(Ordering::SeqCst);
        let plan = plan_relay(items, has_target, high_water, sync_now);
        *recover(entry.relay_high_water.lock()) = plan.high_water;
        if !plan.deferred.is_empty() {
            let mut queue = recover(entry.relay_queue.lock());
            let mut merged = plan.deferred;
            merged.append(&mut queue);
            *queue = merged;
        }
        plan.deliver
    }
}

const RELAY_POLL: Duration = Duration::from_secs(1);

/// 掃所有 stream session，把自主回覆送回其平台來源頻道；沒有投遞目標的 session 只結算高水位。
pub(crate) fn relay_autonomous_replies(state: &Arc<AppState>) {
    for session_id in state.stream_json_manager.relay_session_ids() {
        let target = state.session_delivery_target(&session_id);
        let texts = state
            .stream_json_manager
            .take_relay_texts(&session_id, target.is_some());
        let Some(target) = target else {
            continue;
        };
        for text in texts {
            deliver_relayed_text(state, &session_id, &target, &text);
        }
    }
}

/// 把一則自主回覆送到平台：Discord 先經 `judge_outbound_reply` 再分塊，Telegram 只分塊。
fn deliver_relayed_text(
    state: &Arc<AppState>,
    session_id: &str,
    target: &DeliverTarget,
    text: &str,
) {
    match target.platform {
        DeliverPlatform::Discord => {
            let synthetic = json!({
                "messages": crate::discord::prepare_discord_messages(text, None),
            });
            let chunks = crate::discord_client::judge_outbound_reply(&synthetic);
            for chunk in chunks {
                if chunk.trim().is_empty() {
                    continue;
                }
                if let Err(err) = state.send_to_discord_channel(&target.chat_id, &chunk) {
                    state.record_error_event(format!(
                        "自主回合中繼送 Discord 失敗 session={session_id}：{err}"
                    ));
                }
            }
        }
        DeliverPlatform::Telegram => {
            for msg in crate::discord::prepare_discord_messages(text, Some(4096)) {
                if msg.text.trim().is_empty() {
                    continue;
                }
                if let Err(err) = state.send_to_telegram_chat(&target.chat_id, &msg.text) {
                    state.record_error_event(format!(
                        "自主回合中繼送 Telegram 失敗 session={session_id}：{err}"
                    ));
                }
            }
        }
    }
}

/// 啟動自主回合中繼背景緒：週期掃描並中繼自主回覆，單輪 panic 只跳過該輪。
pub fn spawn_autonomous_relay(state: Arc<AppState>) {
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(RELAY_POLL);
            crate::panic_guard::guard_iteration(&state, "autonomous_relay", || {
                if state.config.stream_json_enabled {
                    relay_autonomous_replies(&state);
                }
            });
        }
    });
}

/// 處理 `/ws/stream?sessionId=…` WebSocket：唯讀串出該 session 常駐 claude 的 NDJSON 事件。
/// 先送 `ready` 並回放 event_log，再串後續事件；client 輸入忽略；沒 session 就 spawn 一隻；
/// 缺 sessionId 或 spawn 失敗時送 `error` 訊息後結束。
pub fn handle_stream_events_websocket(
    stream: TcpStream,
    state: Arc<AppState>,
    session_id: Option<String>,
) -> std::io::Result<()> {
    stream.set_read_timeout(None)?;
    let mut read_stream = stream.try_clone()?;
    let mut write_stream = stream.try_clone()?;

    let Some(session_key) = session_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
    else {
        let _ = crate::websocket::send_text(
            &mut write_stream,
            &json!({ "type": "error", "message": "sessionId is required" }).to_string(),
        );
        return Ok(());
    };

    let spawn_state = Arc::clone(&state);
    let spawn_key = session_key.clone();
    let attached = state.stream_json_manager.attach(&session_key, || {
        resolve_stream_spawn_spec(&spawn_state, &spawn_key)
            .map_err(|message| std::io::Error::new(std::io::ErrorKind::Other, message))
    });
    let (snapshot, event_rx) = match attached {
        Ok(value) => value,
        Err(err) => {
            let _ = crate::websocket::send_text(
                &mut write_stream,
                &json!({ "type": "error", "message": format!("stream session failed: {err}") })
                    .to_string(),
            );
            return Ok(());
        }
    };

    let writer = thread::spawn(move || {
        let _ =
            crate::websocket::send_text(&mut write_stream, &json!({ "type": "ready" }).to_string());
        for line in snapshot {
            if crate::websocket::send_text(
                &mut write_stream,
                &json!({ "type": "event", "line": line }).to_string(),
            )
            .is_err()
            {
                return;
            }
        }
        while let Ok(line) = event_rx.recv() {
            if crate::websocket::send_text(
                &mut write_stream,
                &json!({ "type": "event", "line": line }).to_string(),
            )
            .is_err()
            {
                break;
            }
        }
    });

    loop {
        match crate::websocket::read_text_frame(&mut read_stream) {
            Ok(Some(_)) => continue,
            Ok(None) | Err(_) => break,
        }
    }
    let _ = read_stream.shutdown(Shutdown::Both);
    drop(writer);
    Ok(())
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn recover<T>(lock: LockResult<MutexGuard<'_, T>>) -> MutexGuard<'_, T> {
    match lock {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// 測試專用：插入一個假的常駐 entry（以輕量子行程占位），帶指定的累積回合數、閒置時間與 checkpoint 旗標。
#[cfg(test)]
pub(crate) fn insert_fake_stream_entry(
    manager: &StreamJsonManager,
    session_id: &str,
    turns_completed: u64,
    idle_for: Duration,
    checkpoint_requested: Option<u64>,
) {
    let session = StreamSession::spawn(
        "cmd",
        &[String::from("/c"), String::from("exit 0")],
        None,
        &[],
        &[],
        |_line| {},
    )
    .expect("spawn stub process for test");
    let entry = Arc::new(StreamEntry {
        session,
        event_log: Arc::new(Mutex::new(Vec::new())),
        subscribers: Arc::new(Mutex::new(Vec::new())),
        turn_lock: Mutex::new(()),
        recent_turns: Arc::new(Mutex::new(Vec::new())),
        turns_completed: Mutex::new(turns_completed),
        last_activity: Arc::new(Mutex::new(
            Instant::now()
                .checked_sub(idle_for)
                .unwrap_or_else(Instant::now),
        )),
        last_turn_event: Mutex::new(Instant::now()),
        last_review_turns: Mutex::new(0),
        captured_session_id: Mutex::new(None),
        checkpoint_requested: Mutex::new(checkpoint_requested),
        sync_active: Arc::new(AtomicBool::new(false)),
        relay_queue: Arc::new(Mutex::new(Vec::new())),
        relay_high_water: Mutex::new(0),
    });
    recover(manager.entries.lock()).insert(session_id.to_string(), entry);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn managed_claude_spawn_uses_bound_home_removes_host_auth_and_never_continues() {
        use crate::llm_sources::{KIND_ACCOUNT, LlmSource};
        use crate::model::Provider;

        let dir =
            std::env::temp_dir().join(format!("clitalk-stream-source-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let config = RuntimeConfig {
            data_dir: Some(dir.clone()),
            ..RuntimeConfig::default()
        };
        let state = AppState::new(config);
        state.registry.update_llm_sources(|sources| {
            sources.sources.push(LlmSource {
                id: String::from("claude-b"),
                provider: String::from("claude"),
                kind: String::from(KIND_ACCOUNT),
                label: String::from("Claude B"),
                fallback_enabled: true,
                base_url: String::new(),
                auth_style: String::new(),
                model_map: Default::default(),
                created_at: 1,
                updated_at: 1,
            });
            true
        });
        let account_home = crate::llm_sources::account_dir(&dir, "claude-b");
        std::fs::create_dir_all(&account_home).expect("account home");
        std::fs::write(account_home.join(".credentials.json"), "{}")
            .expect("managed credential marker");
        let legacy = state
            .registry
            .insert_legacy_session_for_test(Provider::Claude, None);
        let session = state
            .registry
            .bind_legacy_session_source(&legacy.id, Provider::Claude, String::from("claude-b"))
            .expect("bind source");

        let spec = resolve_stream_spawn_spec(&state, &session.id).expect("spawn spec");

        assert!(spec.env.iter().any(|(key, value)| {
            key == "CLAUDE_CONFIG_DIR" && value == &account_home.display().to_string()
        }));
        assert_eq!(
            spec.env_remove,
            crate::llm_sources::CLAUDE_HOST_AUTH_ENV
                .iter()
                .map(|key| (*key).to_string())
                .collect::<Vec<_>>()
        );
        assert!(!spec.args.iter().any(|arg| arg == "--continue"));
        assert!(!spec.args.iter().any(|arg| arg == "--resume"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn distillation_always_runs_claude() {
        let command = distill_command(String::from("濃縮這些回合"), PathBuf::from("."), None);
        assert_eq!(
            command.program,
            crate::adapters::provider_executable(crate::model::Provider::Claude).0
        );
        assert!(command.args.iter().any(|arg| arg == "-p"));
        assert!(command.args.iter().any(|arg| arg == "stream-json"));
        assert!(!command.args.iter().any(|arg| arg == "exec"));
    }

    /// 跑等事件迴圈直到非 Line 結果，回傳（收到的行數、結束原因、耗時）。
    fn drain_until_end(
        rx: &mpsc::Receiver<String>,
        deadline: Instant,
        stall: Option<Duration>,
        last_event: &Mutex<Instant>,
    ) -> (usize, TurnWait, Duration) {
        let cancel = AtomicBool::new(false);
        let started = Instant::now();
        let mut lines = 0usize;
        loop {
            match wait_next_event(rx, deadline, stall, last_event, &cancel) {
                TurnWait::Line(_) => lines += 1,
                other => return (lines, other, started.elapsed()),
            }
        }
    }

    #[test]
    fn stall_watch_does_not_kill_a_turn_that_keeps_producing_events() {
        let (tx, rx) = mpsc::channel();
        let sender = thread::spawn(move || {
            for i in 0..12 {
                thread::sleep(Duration::from_millis(60));
                if tx
                    .send(format!("{{\"type\":\"assistant\",\"seq\":{i}}}"))
                    .is_err()
                {
                    return;
                }
            }
        });
        let last_event = Mutex::new(Instant::now());
        let (lines, ending, elapsed) = drain_until_end(
            &rx,
            Instant::now() + Duration::from_secs(30),
            Some(Duration::from_millis(500)),
            &last_event,
        );
        sender.join().expect("sender thread");
        assert_eq!(lines, 12, "每一顆事件都要收到，一顆都不能被停滯判定吃掉");
        assert!(
            matches!(ending, TurnWait::Ended),
            "事件流正常結束應為 Ended（非 Stalled），實得 {ending:?}"
        );
        assert!(
            elapsed >= Duration::from_millis(500),
            "這個回合本身就活得比停滯門檻久（{elapsed:?}），才證明「長」不等於「停滯」"
        );
    }

    #[test]
    fn stall_watch_aborts_when_no_event_arrives_within_threshold() {
        let (_tx, rx) = mpsc::channel::<String>();
        let last_event = Mutex::new(Instant::now());
        let (lines, ending, elapsed) = drain_until_end(
            &rx,
            Instant::now() + Duration::from_secs(30),
            Some(Duration::from_millis(200)),
            &last_event,
        );
        assert_eq!(lines, 0);
        match ending {
            TurnWait::Stalled(idle) => assert!(
                idle >= Duration::from_millis(200),
                "回報的閒置時間要 >= 門檻，實得 {idle:?}"
            ),
            other => panic!("預期 Stalled，實得 {other:?}"),
        }
        assert!(
            elapsed < Duration::from_secs(5),
            "應在門檻附近就中止、不該陪跑到總逾時，實耗 {elapsed:?}"
        );
    }

    #[test]
    fn stall_watch_disabled_falls_back_to_total_timeout_only() {
        let (_tx, rx) = mpsc::channel::<String>();
        let last_event = Mutex::new(Instant::now());
        let (lines, ending, elapsed) = drain_until_end(
            &rx,
            Instant::now() + Duration::from_millis(300),
            None,
            &last_event,
        );
        assert_eq!(lines, 0);
        assert!(
            matches!(ending, TurnWait::Ended),
            "停用停滯偵測時只該因總逾時收束，實得 {ending:?}"
        );
        assert!(
            elapsed >= Duration::from_millis(300),
            "停用時不得提早中止，實耗 {elapsed:?}"
        );
    }

    #[test]
    fn run_turn_returns_claude_result_errors_instead_of_replying_with_them() {
        let manager = StreamJsonManager::default();
        let cancel = Arc::new(AtomicBool::new(false));
        let command = concat!(
            "$null = [Console]::In.ReadLine(); ",
            "[Console]::Out.WriteLine('{\"type\":\"assistant\",\"message\":{\"content\":[]}}'); ",
            "[Console]::Out.WriteLine('{\"type\":\"result\",\"is_error\":true,\"result\":\"weekly limit reached\"}')"
        );

        let error = manager
            .run_turn(
                "quota-session",
                "quota-agent",
                || {
                    Ok(StreamSpawnSpec {
                        program: String::from("powershell"),
                        args: vec![
                            String::from("-NoProfile"),
                            String::from("-Command"),
                            String::from(command),
                        ],
                        cwd: None,
                        env: Vec::new(),
                        env_remove: Vec::new(),
                    })
                },
                "test quota failover",
                Duration::from_secs(3),
                None,
                &cancel,
                |_| {},
            )
            .expect_err("Claude result errors must enter quota failover");

        assert_eq!(error.to_string(), "weekly limit reached");
    }

    #[test]
    fn stall_watch_counts_external_tool_progress_as_activity() {
        let (_tx, rx) = mpsc::channel::<String>();
        let last_event = Arc::new(Mutex::new(Instant::now()));
        let ticker = Arc::clone(&last_event);
        let bumper = thread::spawn(move || {
            for _ in 0..10 {
                thread::sleep(Duration::from_millis(100));
                *recover(ticker.lock()) = Instant::now();
            }
        });
        let (lines, ending, elapsed) = drain_until_end(
            &rx,
            Instant::now() + Duration::from_secs(30),
            Some(Duration::from_millis(400)),
            &last_event,
        );
        bumper.join().expect("bumper thread");
        assert_eq!(lines, 0, "這個情境本來就沒有 stream-json 事件");
        assert!(matches!(ending, TurnWait::Stalled(_)), "進度停了才收束");
        assert!(
            elapsed >= Duration::from_secs(1),
            "外部進度回報期間（約 1s）不得被判停滯，實耗 {elapsed:?}"
        );
    }

    #[test]
    fn stall_error_is_distinguishable_from_other_io_errors() {
        let stalled = turn_stalled_error(Duration::from_secs(120));
        assert!(is_turn_stalled_error(&stalled));
        assert!(stalled.to_string().contains("120"));
        let other = std::io::Error::new(std::io::ErrorKind::Other, "spawn failed");
        assert!(!is_turn_stalled_error(&other));
        let plain_timeout = std::io::Error::new(std::io::ErrorKind::TimedOut, "read timed out");
        assert!(!is_turn_stalled_error(&plain_timeout));
    }

    /// 建一顆測試用 RelayResult（預設自主、有實質產出、非 grace、無 origin 標記）。
    fn relay_result(seq: u64, text: &str) -> RelayResult {
        RelayResult {
            seq,
            text: text.to_string(),
            sync_active_at_emit: false,
            saw_activity: true,
            within_grace: false,
            origin_task_notification: false,
        }
    }

    #[test]
    fn classify_autonomous_truth_table() {
        assert!(!classify_autonomous(true, true, false, false));
        assert!(!classify_autonomous(true, false, false, true));
        assert!(!classify_autonomous(true, true, true, true));
        assert!(!classify_autonomous(false, true, true, false));
        assert!(!classify_autonomous(false, true, true, true));
        assert!(classify_autonomous(false, false, false, true));
        assert!(classify_autonomous(false, true, false, false));
        assert!(!classify_autonomous(false, false, false, false));
    }

    #[test]
    fn should_relay_requires_all_conditions() {
        let auto = ResultMeta {
            seq: 5,
            autonomous: true,
            text_nonempty: true,
        };
        assert!(should_relay(&auto, true, 4, false));
        assert!(!should_relay(&auto, false, 4, false));
        assert!(!should_relay(&auto, true, 5, false));
        assert!(!should_relay(&auto, true, 6, false));
        assert!(!should_relay(&auto, true, 4, true));
        let not_auto = ResultMeta {
            seq: 5,
            autonomous: false,
            text_nonempty: true,
        };
        assert!(!should_relay(&not_auto, true, 4, false));
        let empty = ResultMeta {
            seq: 5,
            autonomous: true,
            text_nonempty: false,
        };
        assert!(!should_relay(&empty, true, 4, false));
    }

    #[test]
    fn plan_relay_delivers_autonomous_once() {
        let plan = plan_relay(
            vec![relay_result(1, "  背景任務完成：42  ")],
            true,
            0,
            false,
        );
        assert_eq!(plan.deliver, vec![String::from("背景任務完成：42")]);
        assert_eq!(plan.high_water, 1);
        assert!(plan.deferred.is_empty());
    }

    #[test]
    fn plan_relay_skips_sync_result_no_double_delivery() {
        let mut sync = relay_result(1, "普通同步回覆");
        sync.sync_active_at_emit = true;
        let plan = plan_relay(vec![sync], true, 0, false);
        assert!(plan.deliver.is_empty());
        assert_eq!(plan.high_water, 1);
    }

    #[test]
    fn plan_relay_sync_result_with_task_notification_text_still_not_relayed() {
        let mut sync = relay_result(1, "請解釋 <task-notification> 是什麼");
        sync.sync_active_at_emit = true;
        sync.origin_task_notification = true;
        let plan = plan_relay(vec![sync], true, 0, false);
        assert!(plan.deliver.is_empty());
    }

    #[test]
    fn plan_relay_no_target_delivers_nothing_but_advances() {
        let plan = plan_relay(vec![relay_result(1, "自主回覆")], false, 0, false);
        assert!(plan.deliver.is_empty());
        assert_eq!(plan.high_water, 1);
    }

    #[test]
    fn plan_relay_two_autonomous_in_order_no_redelivery() {
        let plan = plan_relay(
            vec![relay_result(1, "第一"), relay_result(2, "第二")],
            true,
            0,
            false,
        );
        assert_eq!(
            plan.deliver,
            vec![String::from("第一"), String::from("第二")]
        );
        assert_eq!(plan.high_water, 2);
        let plan2 = plan_relay(
            vec![relay_result(1, "第一"), relay_result(2, "第二")],
            true,
            plan.high_water,
            false,
        );
        assert!(plan2.deliver.is_empty());
        assert_eq!(plan2.high_water, 2);
    }

    #[test]
    fn plan_relay_defers_autonomous_while_sync_active() {
        let plan = plan_relay(
            vec![relay_result(1, "自主A"), relay_result(2, "自主B")],
            true,
            0,
            true,
        );
        assert!(plan.deliver.is_empty());
        assert_eq!(plan.high_water, 0);
        assert_eq!(plan.deferred.len(), 2);
        let plan2 = plan_relay(plan.deferred, true, plan.high_water, false);
        assert_eq!(
            plan2.deliver,
            vec![String::from("自主A"), String::from("自主B")]
        );
        assert_eq!(plan2.high_water, 2);
    }

    #[test]
    fn deliver_relayed_text_discord_posts_through_hook() {
        let state = Arc::new(AppState::new(RuntimeConfig::default()));
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hook_count = Arc::clone(&count);
        state.set_discord_send_hook(Box::new(move |_chan, _content, _att| {
            hook_count.fetch_add(1, Ordering::SeqCst);
            Ok(None)
        }));
        let target = DeliverTarget::discord("chan-1");
        deliver_relayed_text(&state, "sess-1", &target, "背景任務完成：結果在此");
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn deliver_relayed_text_telegram_posts_through_hook() {
        let state = Arc::new(AppState::new(RuntimeConfig::default()));
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hook_count = Arc::clone(&count);
        state.set_telegram_send_hook(Box::new(move |_chat, _content| {
            hook_count.fetch_add(1, Ordering::SeqCst);
            Ok(None)
        }));
        let target = DeliverTarget::telegram("chat-1");
        deliver_relayed_text(&state, "sess-1", &target, "背景任務完成：結果在此");
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn session_delivery_target_absent_for_untracked_session() {
        let state = AppState::new(RuntimeConfig::default());
        assert!(state.session_delivery_target("nope").is_none());
        state.record_session_delivery_target("s1", DeliverTarget::discord("c1"));
        assert_eq!(
            state.session_delivery_target("s1"),
            Some(DeliverTarget::discord("c1"))
        );
    }

    #[test]
    fn strip_memory_fence_removes_injected_block() {
        let msg = "<memory-context>\n[note]\n- 偏好繁中\n</memory-context>\n\n幫我規劃花園";
        assert_eq!(strip_injection_fences(msg), "幫我規劃花園");
    }

    #[test]
    fn strip_memory_fence_passes_through_when_absent() {
        assert_eq!(strip_injection_fences("幫我規劃花園"), "幫我規劃花園");
    }

    #[test]
    fn strip_removes_tail_nudge_so_it_never_enters_turn_records() {
        let with_nudge = crate::memory_guidance::append_memory_nudge("幫我規劃花園");
        assert!(with_nudge.contains("<memory-nudge>"));
        assert_eq!(strip_injection_fences(&with_nudge), "幫我規劃花園");
        let full =
            format!("<memory-context>\n[note]\n- 偏好繁中\n</memory-context>\n\n{with_nudge}");
        assert_eq!(strip_injection_fences(&full), "幫我規劃花園");
    }

    #[test]
    fn strip_removes_internal_turn_wrapper_entirely() {
        let wrapped = crate::internal_turn::wrap_internal_prompt("【背景自省回合】檢查記憶");
        assert_eq!(strip_injection_fences(&wrapped), "");
        let broken = "<memory-nudge> 沒有關閉標記的內容";
        assert_eq!(strip_injection_fences(broken), broken);
    }

    #[test]
    fn self_review_candidates_require_idle_and_pending_turns() {
        let manager = StreamJsonManager::default();
        insert_fake_stream_entry(&manager, "busy-enough", 6, Duration::from_secs(120), None);
        insert_fake_stream_entry(&manager, "too-few", 3, Duration::from_secs(120), None);
        insert_fake_stream_entry(&manager, "still-active", 6, Duration::from_secs(0), None);
        insert_fake_stream_entry(&manager, "fresh", 0, Duration::from_secs(120), None);

        let candidates = manager.self_review_candidates(Duration::from_secs(30), 5);
        assert_eq!(candidates, vec![String::from("busy-enough")]);
    }

    #[test]
    fn self_review_mark_anchors_and_prevents_retrigger() {
        let manager = StreamJsonManager::default();
        insert_fake_stream_entry(&manager, "s1", 7, Duration::from_secs(120), None);
        assert_eq!(
            manager
                .self_review_candidates(Duration::from_secs(30), 5)
                .len(),
            1
        );
        manager.mark_self_reviewed("s1");
        assert!(
            manager
                .self_review_candidates(Duration::from_secs(30), 5)
                .is_empty(),
            "自省完成後 pending 歸零，不得立即重觸發"
        );
    }

    #[test]
    fn internal_turn_result_is_sync_and_never_relayed() {
        let mut internal = relay_result(1, "自省結論：已存 2 條記憶");
        internal.sync_active_at_emit = true;
        let plan = plan_relay(vec![internal], true, 0, false);
        assert!(plan.deliver.is_empty(), "內部回合輸出不得外送");
        assert_eq!(plan.high_water, 1);
    }

    #[test]
    fn strip_leading_timestamp_removes_hallucinated_prefix() {
        assert_eq!(strip_leading_timestamp("[07:12] 內容"), "內容");
        assert_eq!(strip_leading_timestamp("[7:12]  內容"), "內容");
        assert_eq!(strip_leading_timestamp("[23:59]了"), "了");
        assert_eq!(strip_leading_timestamp("[07/04 07:12] x"), "x");
        assert_eq!(strip_leading_timestamp("[7/4 7:12]內容"), "內容");
        assert_eq!(strip_leading_timestamp("[07:12]\u{3000}內容"), "內容");
        assert_eq!(strip_leading_timestamp("  [07:12] x"), "x");
    }

    #[test]
    fn strip_leading_timestamp_leaves_non_timestamps() {
        assert_eq!(strip_leading_timestamp("[重要] 通知"), "[重要] 通知");
        assert_eq!(strip_leading_timestamp("[1] 第一"), "[1] 第一");
        assert_eq!(strip_leading_timestamp("[TODO]"), "[TODO]");
        assert_eq!(strip_leading_timestamp("沒有前綴的內容"), "沒有前綴的內容");
        assert_eq!(
            strip_leading_timestamp("結果 [07:12] 出爐"),
            "結果 [07:12] 出爐"
        );
        assert_eq!(strip_leading_timestamp("[99:99] x"), "[99:99] x");
        assert_eq!(strip_leading_timestamp("[24:00] x"), "[24:00] x");
        assert_eq!(strip_leading_timestamp("[7:1] x"), "[7:1] x");
        assert_eq!(
            strip_leading_timestamp("[13/40 07:12] x"),
            "[13/40 07:12] x"
        );
    }

    #[test]
    fn seam_delivers_stripped_but_keeps_history_raw() {
        let raw = "[07:12] 今天幫你查好了";
        let stored = raw.trim().to_string();
        let delivered = strip_leading_timestamp(raw.trim());
        assert_eq!(stored, "[07:12] 今天幫你查好了");
        assert_eq!(delivered, "今天幫你查好了");
        let normal = "今天天氣不錯";
        assert_eq!(
            strip_leading_timestamp(normal.trim()),
            normal.trim().to_string()
        );
    }

    fn turn(user: &str, assistant: &str) -> TurnRecord {
        TurnRecord {
            user_text: user.to_string(),
            assistant_text: assistant.to_string(),
            tool_uses: Vec::new(),
        }
    }

    #[test]
    fn has_substantive_turns_skips_empty_sessions() {
        assert!(!has_substantive_turns(&[turn("  ", "")]));
        assert!(!has_substantive_turns(&[]));
        assert!(has_substantive_turns(&[turn("你好", "")]));
        assert!(has_substantive_turns(&[turn("", "已處理")]));
    }

    /// save → search → assemble_injected_message：注入字串以 `<memory-context>` 開頭、含 recall 到的事實、結尾接原訊息。
    #[test]
    fn e2e_step1_injection_assembly_chain() {
        use crate::memory_db::SqliteBackend;
        use crate::memory_inject::{InjectBudget, MEMORY_FENCE_OPEN, assemble_injected_message};
        use crate::memory_runtime::MemoryDb;
        use crate::memory_store::{MemoryStore, SaveMemoryInput, SearchMemoryInput};

        let sqlite = Arc::new(SqliteBackend::open_in_memory().expect("open in-memory sqlite"));
        let db = MemoryDb { pg: None, sqlite };
        let store = MemoryStore::with_db_owner(None, Some(db), String::from("p_e2e_test"));

        store
            .save(SaveMemoryInput {
                scope: Some(String::from("test")),
                text: String::from("使用者偏好用繁體中文回覆"),
                tags: None,
                source: Some(String::from("e2e-seed")),
            })
            .expect("save seed fact");

        let hits = store
            .search_semantic_ranked(SearchMemoryInput {
                query: String::from("繁體中文"),
                limit: Some(5),
                scope: None,
                tags: None,
            })
            .expect("search");
        let facts: Vec<String> = hits.into_iter().map(|hit| hit.entry.text).collect();
        assert!(
            facts.iter().any(|f| f.contains("繁體中文")),
            "search 應撈回剛存的事實，實得：{facts:?}"
        );

        let assembled =
            assemble_injected_message(&facts, "幫我回覆這封信", &InjectBudget::default());
        assert!(
            assembled.starts_with(MEMORY_FENCE_OPEN),
            "注入塊應以 memory-context fence 開頭"
        );
        assert!(assembled.contains("繁體中文"), "注入塊應含 recall 到的事實");
        assert!(
            assembled.ends_with("幫我回覆這封信"),
            "原始使用者訊息應接在 fence 之後"
        );
    }

    #[test]
    fn slim_reason_none_when_disabled() {
        let mut cfg = RuntimeConfig::default();
        cfg.auto_slim_enabled = false;
        assert_eq!(
            slim_reason(
                cfg.auto_slim_max_turns * 10,
                cfg.auto_slim_max_transcript_bytes * 10,
                &cfg
            ),
            None
        );
    }

    #[test]
    fn slim_reason_turns_threshold() {
        let cfg = RuntimeConfig::default();
        assert_eq!(slim_reason(cfg.auto_slim_max_turns, 0, &cfg), Some("turns"));
        assert_eq!(slim_reason(cfg.auto_slim_max_turns - 1, 0, &cfg), None);
    }

    #[test]
    fn slim_reason_bytes_threshold() {
        let cfg = RuntimeConfig::default();
        assert_eq!(
            slim_reason(0, cfg.auto_slim_max_transcript_bytes, &cfg),
            Some("bytes")
        );
        assert_eq!(
            slim_reason(0, cfg.auto_slim_max_transcript_bytes - 1, &cfg),
            None
        );
    }

    #[test]
    fn slim_reason_both_exceeded_bytes_wins() {
        let cfg = RuntimeConfig::default();
        assert_eq!(
            slim_reason(
                cfg.auto_slim_max_turns * 2,
                cfg.auto_slim_max_transcript_bytes * 2,
                &cfg
            ),
            Some("bytes")
        );
    }

    /// `insert_fake_stream_entry` 的簡寫（不帶 checkpoint 旗標）。
    fn insert_fake_entry(
        manager: &StreamJsonManager,
        session_id: &str,
        turns_completed: u64,
        idle_for: Duration,
    ) {
        insert_fake_stream_entry(manager, session_id, turns_completed, idle_for, None);
    }

    fn make_test_session(state: &AppState) -> String {
        use crate::model::{Provider, SessionKind};
        use crate::registry::CreateSession;
        let session = state.registry.create_session(CreateSession {
            name: String::from("auto-slim-test"),
            provider: Provider::Claude,
            kind: SessionKind::Butler,
            cwd: String::from("."),
            subsystem: None,
        });
        session.id
    }

    #[test]
    fn autonomous_activity_rescues_a_session_from_the_idle_reaper() {
        let manager = StreamJsonManager::default();
        let idle = Duration::from_secs(600);
        insert_fake_stream_entry(&manager, "s-working", 3, Duration::from_secs(1200), None);

        assert_eq!(
            manager.idle_session_ids(idle),
            vec![String::from("s-working")]
        );

        let entry = recover(manager.entries.lock())
            .get("s-working")
            .cloned()
            .expect("entry exists");
        *recover(entry.last_activity.lock()) = Instant::now();

        assert!(
            manager.idle_session_ids(idle).is_empty(),
            "模型還在產出事件時不可以被判定為閒置"
        );
        assert!(
            manager.try_reap_if_idle("s-working", idle).is_none(),
            "還在工作的 session 絕不能被回收"
        );
    }

    #[test]
    fn reap_cuts_resume_chain_when_fat() {
        let mut config = RuntimeConfig::default();
        config.auto_slim_max_turns = 5;
        config.auto_slim_max_transcript_bytes = u64::MAX;
        let state = Arc::new(AppState::new(config));
        let session_id = make_test_session(&state);
        state
            .registry
            .update_session_provider_session_id(&session_id, String::from("old-resume-id"));
        insert_fake_entry(
            &state.stream_json_manager,
            &session_id,
            10,
            Duration::from_secs(120),
        );

        reap_idle_sessions(&state, Duration::from_secs(60));

        let after = state
            .registry
            .find_session(&session_id)
            .expect("session still exists");
        assert!(
            after.provider_session_id.is_none(),
            "肥胖應清掉 resume id，實得：{:?}",
            after.provider_session_id
        );
        assert!(
            state.take_fresh_spawn(&session_id),
            "肥胖應標記下次開全新對話"
        );
    }

    #[test]
    fn reap_preserves_resume_id_when_not_fat() {
        let config = RuntimeConfig::default();
        let state = Arc::new(AppState::new(config));
        let session_id = make_test_session(&state);
        state
            .registry
            .update_session_provider_session_id(&session_id, String::from("keep-me"));
        insert_fake_entry(
            &state.stream_json_manager,
            &session_id,
            3,
            Duration::from_secs(120),
        );

        reap_idle_sessions(&state, Duration::from_secs(60));

        let after = state
            .registry
            .find_session(&session_id)
            .expect("session still exists");
        assert_eq!(
            after.provider_session_id.as_deref(),
            Some("keep-me"),
            "非肥胖應保留 resume id"
        );
        assert!(
            !state.take_fresh_spawn(&session_id),
            "非肥胖不應標記下次開全新對話"
        );
        assert!(
            state.checkpoint_last_executed_ms(&session_id).is_none(),
            "非 checkpoint、非肥胖不應記錄檢查點執行時間"
        );
    }

    #[test]
    fn reap_executes_checkpoint_even_when_not_fat() {
        let config = RuntimeConfig::default();
        let state = Arc::new(AppState::new(config));
        let session_id = make_test_session(&state);
        state
            .registry
            .update_session_provider_session_id(&session_id, String::from("old-resume-id"));
        insert_fake_stream_entry(
            &state.stream_json_manager,
            &session_id,
            3,
            Duration::from_secs(120),
            Some(1),
        );

        reap_idle_sessions(&state, Duration::from_secs(60));

        let after = state
            .registry
            .find_session(&session_id)
            .expect("session still exists");
        assert!(
            after.provider_session_id.is_none(),
            "checkpoint 應清掉 resume id，實得：{:?}",
            after.provider_session_id
        );
        assert!(
            state.take_fresh_spawn(&session_id),
            "checkpoint 應標記下次開全新對話"
        );
        assert!(
            !state.stream_json_manager.has_session(&session_id),
            "entry 應已被回收（旗標隨 entry 一起消失）"
        );
        assert!(
            state.checkpoint_last_executed_ms(&session_id).is_some(),
            "應記錄本次檢查點執行時間，供下次冷卻窗口比對"
        );
    }

    #[test]
    fn reap_checkpoint_and_auto_slim_both_hit_merge_without_double_cut() {
        let mut config = RuntimeConfig::default();
        config.auto_slim_max_turns = 5;
        config.auto_slim_max_transcript_bytes = u64::MAX;
        let state = Arc::new(AppState::new(config));
        let session_id = make_test_session(&state);
        state
            .registry
            .update_session_provider_session_id(&session_id, String::from("old-resume-id"));
        insert_fake_stream_entry(
            &state.stream_json_manager,
            &session_id,
            10,
            Duration::from_secs(120),
            Some(1),
        );

        reap_idle_sessions(&state, Duration::from_secs(60));

        let after = state
            .registry
            .find_session(&session_id)
            .expect("session still exists");
        assert!(after.provider_session_id.is_none());
        assert!(state.take_fresh_spawn(&session_id));
        assert!(
            state.checkpoint_last_executed_ms(&session_id).is_some(),
            "即使是 Auto-Slim 做的 cut，checkpoint 冷卻錨點仍應記錄"
        );
    }

    #[test]
    fn checkpoint_cooldown_violating_request_is_never_armed() {
        let mut config = RuntimeConfig::default();
        config.checkpoint_min_turns = 1;
        config.checkpoint_cooldown_seconds = 3600;
        let state = AppState::new(config);
        let session_id = make_test_session(&state);
        insert_fake_stream_entry(
            &state.stream_json_manager,
            &session_id,
            50,
            Duration::from_secs(0),
            None,
        );
        let now = now_ms() as u64;
        state.record_checkpoint_executed(&session_id, now);

        let response = crate::mcp_bridge::handle_mcp_call(
            &state,
            crate::mcp_bridge::McpCall {
                tool: String::from("checkpoint_session"),
                args: json!({"sessionId": session_id}),
            },
        );
        assert_eq!(response["ok"], false);
        assert!(
            state
                .stream_json_manager
                .checkpoint_requested_for_test(&session_id)
                .is_none(),
            "冷卻中被拒絕的請求不應掛上旗標"
        );
    }

    #[test]
    fn fresh_spawn_system_prompt_states_identity() {
        let config = RuntimeConfig::default();
        let state = AppState::new(config);
        use crate::model::{Provider, SessionKind};
        use crate::registry::CreateSession;
        let session = state.registry.create_session(CreateSession {
            name: String::from("小安的貼身助理"),
            provider: Provider::Claude,
            kind: SessionKind::Butler,
            cwd: String::from("workspace-fresh-spawn-test-distinctive-cwd-42"),
            subsystem: None,
        });
        let session_id = session.id.clone();
        state.mark_fresh_spawn(&session_id);

        let spec = resolve_stream_spawn_spec(&state, &session_id).expect("spawn spec");

        let idx = spec
            .args
            .iter()
            .position(|arg| arg == "--append-system-prompt")
            .expect("--append-system-prompt arg should be present");
        let system_prompt = &spec.args[idx + 1];

        assert!(
            system_prompt.contains(&session_id),
            "身分聲明應含 session id，實得：{system_prompt}"
        );
        assert!(
            system_prompt.contains("小安的貼身助理"),
            "身分聲明應含 session 顯示名，實得：{system_prompt}"
        );
        assert!(
            system_prompt.contains("workspace-fresh-spawn-test-distinctive-cwd-42"),
            "身分聲明應含工作區 cwd，實得：{system_prompt}"
        );
        assert!(
            system_prompt.contains("checkpoint_session"),
            "所有常駐 stream-json spawn 都應含 checkpoint_session 工具說明，實得：{system_prompt}"
        );
    }

    #[test]
    fn user_agent_spawn_prompt_carries_system_clauses() {
        let state = AppState::new(RuntimeConfig::default());
        let session = state.registry.ensure_telegram_user_session(
            "77001",
            "小橘",
            crate::model::Provider::Claude,
        );

        let spec = resolve_stream_spawn_spec(&state, &session.id).expect("spawn spec");
        let idx = spec
            .args
            .iter()
            .position(|arg| arg == "--append-system-prompt")
            .expect("--append-system-prompt arg should be present");
        let system_prompt = &spec.args[idx + 1];

        assert!(system_prompt.contains("誠實條款"), "實得：{system_prompt}");
        assert!(
            system_prompt.contains("Telegram 回覆目前只送文字"),
            "實得：{system_prompt}"
        );
        assert!(
            system_prompt.contains("記憶書寫守則"),
            "實得：{system_prompt}"
        );
    }

    #[test]
    fn non_fresh_spawn_system_prompt_has_no_identity_banner() {
        let config = RuntimeConfig::default();
        let state = AppState::new(config);
        let session_id = make_test_session(&state);

        let spec = resolve_stream_spawn_spec(&state, &session_id).expect("spawn spec");
        let idx = spec
            .args
            .iter()
            .position(|arg| arg == "--append-system-prompt")
            .expect("--append-system-prompt arg should be present");
        let system_prompt = &spec.args[idx + 1];

        assert!(
            !system_prompt.contains("身分聲明"),
            "非 fresh spawn 不應含身分聲明段落，實得：{system_prompt}"
        );
        assert!(
            system_prompt.contains("checkpoint_session"),
            "即使非 fresh spawn，checkpoint_session 的工具說明仍應存在，實得：{system_prompt}"
        );
    }

    const EXPECTED_CHECKPOINT_INSTRUCTION_SENTENCE: &str = "當你完成一個獨立的任務段落、且沒有待續事項時，呼叫 checkpoint_session 工具宣告段落結束\
         （系統會在你閒置時自動翻頁，將精華蒸餾進記憶）。";

    #[test]
    fn spawn_prompt_contains_verbatim_checkpoint_instruction_for_plain_session() {
        let config = RuntimeConfig::default();
        let state = AppState::new(config);
        let session_id = make_test_session(&state);

        let spec = resolve_stream_spawn_spec(&state, &session_id).expect("spawn spec");
        let idx = spec
            .args
            .iter()
            .position(|arg| arg == "--append-system-prompt")
            .expect("--append-system-prompt arg should be present");
        let system_prompt = &spec.args[idx + 1];

        assert!(
            system_prompt.contains(EXPECTED_CHECKPOINT_INSTRUCTION_SENTENCE),
            "一般 session 的系統提示應逐字含 Build Plan 15 指定文案，實得：{system_prompt}"
        );
    }

    #[test]
    fn spawn_prompt_contains_verbatim_checkpoint_instruction_for_butler_session() {
        let config = RuntimeConfig::default();
        let state = AppState::new(config);
        let butler_session = state.registry.ensure_active_butler_session();

        let spec =
            resolve_stream_spawn_spec(&state, &butler_session.id).expect("butler spawn spec");
        let idx = spec
            .args
            .iter()
            .position(|arg| arg == "--append-system-prompt")
            .expect("--append-system-prompt arg should be present");
        let system_prompt = &spec.args[idx + 1];

        assert!(
            system_prompt.contains(EXPECTED_CHECKPOINT_INSTRUCTION_SENTENCE),
            "管家 session 的系統提示也應逐字含 Build Plan 15 指定文案，實得：{system_prompt}"
        );
    }

    const EXPECTED_SCHEDULE_INSTRUCTION_SENTENCE: &str = "需要定期監控、提醒或循環任務時，用 create_schedule 建立持久排程\
         （重啟不掉、結果可自動送達你的頻道），不要在對話裡自行輪詢。";

    #[test]
    fn spawn_prompt_contains_verbatim_schedule_instruction_for_plain_session() {
        let config = RuntimeConfig::default();
        let state = AppState::new(config);
        let session_id = make_test_session(&state);

        let spec = resolve_stream_spawn_spec(&state, &session_id).expect("spawn spec");
        let idx = spec
            .args
            .iter()
            .position(|arg| arg == "--append-system-prompt")
            .expect("--append-system-prompt arg should be present");
        let system_prompt = &spec.args[idx + 1];

        assert!(
            system_prompt.contains(EXPECTED_SCHEDULE_INSTRUCTION_SENTENCE),
            "一般 session 的系統提示應逐字含 Build Plan 20 指定文案，實得：{system_prompt}"
        );
    }

    #[test]
    fn spawn_prompt_contains_verbatim_schedule_instruction_for_butler_session() {
        let config = RuntimeConfig::default();
        let state = AppState::new(config);
        let butler_session = state.registry.ensure_active_butler_session();

        let spec =
            resolve_stream_spawn_spec(&state, &butler_session.id).expect("butler spawn spec");
        let idx = spec
            .args
            .iter()
            .position(|arg| arg == "--append-system-prompt")
            .expect("--append-system-prompt arg should be present");
        let system_prompt = &spec.args[idx + 1];

        assert!(
            system_prompt.contains(EXPECTED_SCHEDULE_INSTRUCTION_SENTENCE),
            "管家 session 的系統提示也應逐字含 Build Plan 20 指定文案，實得：{system_prompt}"
        );
    }
}
