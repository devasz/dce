use std::collections::{HashMap, HashSet};
use std::env;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, mpsc, oneshot, watch};
use crate::{log_debug, log_info, log_warn};

use crate::error::{DceError, Result};
use crate::mcp_server::allowed_mcp_tool_names;

const MAX_STDERR_BYTES: usize = 8 * 1024;
const DEFAULT_CANCEL_GRACE_MS: u64 = 5000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AcpBackend {
    #[default]
    Auto,
    Agy,
    Claude,
}

impl FromStr for AcpBackend {
    type Err = DceError;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "agy" => Ok(Self::Agy),
            "claude" => Ok(Self::Claude),
            _ => Err(DceError::InvalidInput(format!(
                "Invalid ACP backend '{s}'. Expected auto, agy, or claude."
            ))),
        }
    }
}

#[derive(Debug, Clone)]
pub struct McpInjectionSpec {
    pub name: String,
    pub command: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}

impl McpInjectionSpec {
    pub fn to_acp_json(&self) -> Value {
        let env_list: Vec<Value> = self
            .env
            .iter()
            .map(|(k, v)| json!({ "name": k, "value": v }))
            .collect();
        json!({
            "name": self.name,
            "type": "stdio",
            "command": self.command.to_string_lossy(),
            "args": self.args,
            "env": env_list
        })
    }
}

#[derive(Debug, Clone)]
pub struct AcpProfile {
    pub backend: AcpBackend,
    pub argv: Vec<String>,
    pub extra_env: Vec<(String, String)>,
    pub cwd: PathBuf,
    pub cancel_grace: Duration,
    pub turn_timeout: Duration,
    pub mcp_server: McpInjectionSpec,
}

impl AcpProfile {
    pub fn resolve(
        requested: AcpBackend,
        explicit_bin: Option<&Path>,
        mcp_server: McpInjectionSpec,
        cwd: PathBuf,
        turn_timeout_secs: u64,
    ) -> Result<Self> {
        let cancel_grace_ms = env::var("DCE_ACP_CANCEL_GRACE_MS")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|&v| v > 0)
            .unwrap_or(DEFAULT_CANCEL_GRACE_MS);

        if let Some(bin) = explicit_bin {
            let backend = match requested {
                AcpBackend::Auto => {
                    let fname = bin
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    if fname.contains("claude") {
                        AcpBackend::Claude
                    } else {
                        AcpBackend::Agy
                    }
                }
                other => other,
            };
            let mut argv = vec![bin.to_string_lossy().into_owned()];
            if backend == AcpBackend::Agy && bin.file_name().and_then(|n| n.to_str()) == Some("agy")
            {
                argv.push("acp".to_string());
                argv.push("--sandbox".to_string());
            }
            let mut extra_env = Vec::new();
            if backend == AcpBackend::Claude
                && let Some(claude_bin) = find_in_path("claude")
            {
                extra_env.push((
                    "CLAUDE_CODE_EXECUTABLE".to_string(),
                    claude_bin.to_string_lossy().into_owned(),
                ));
            }
            return Ok(Self {
                backend,
                argv,
                extra_env,
                cwd,
                cancel_grace: Duration::from_millis(cancel_grace_ms),
                turn_timeout: Duration::from_secs(turn_timeout_secs.max(15)),
                mcp_server,
            });
        }

        let chosen = match requested {
            AcpBackend::Auto => {
                if env::var("AGY_ACP_CMD").is_ok() || find_in_path("agy").is_some() {
                    AcpBackend::Agy
                } else {
                    AcpBackend::Claude
                }
            }
            other => other,
        };

        let (argv, extra_env) = match chosen {
            AcpBackend::Agy | AcpBackend::Auto => {
                if let Ok(raw) = env::var("AGY_ACP_CMD")
                    && !raw.trim().is_empty()
                {
                    (parse_cmd_json(&raw, "AGY_ACP_CMD")?, Vec::new())
                } else {
                    let agy = find_in_path("agy")
                        .ok_or_else(|| DceError::Ai("Binary 'agy' not found in PATH".into()))?;
                    let base = vec![
                        agy.to_string_lossy().into_owned(),
                        "acp".to_string(),
                        "--sandbox".to_string(),
                    ];
                    (maybe_wrap_autofs_bwrap(base, &cwd), Vec::new())
                }
            }
            AcpBackend::Claude => {
                let mut env_pairs = Vec::new();
                if let Some(claude_bin) = find_in_path("claude") {
                    env_pairs.push((
                        "CLAUDE_CODE_EXECUTABLE".to_string(),
                        claude_bin.to_string_lossy().into_owned(),
                    ));
                }
                if let Ok(raw) = env::var("CLAUDE_ACP_CMD")
                    && !raw.trim().is_empty()
                {
                    (parse_cmd_json(&raw, "CLAUDE_ACP_CMD")?, env_pairs)
                } else if let Some(bin) = find_in_path("claude-agent-acp") {
                    (vec![bin.to_string_lossy().into_owned()], env_pairs)
                } else if let Some(npx) = find_in_path("npx") {
                    (
                        vec![
                            npx.to_string_lossy().into_owned(),
                            "-y".to_string(),
                            "@agentclientprotocol/claude-agent-acp".to_string(),
                        ],
                        env_pairs,
                    )
                } else {
                    return Err(DceError::Ai(
                        "Neither 'claude-agent-acp' nor 'npx' found in PATH. Install @agentclientprotocol/claude-agent-acp or set CLAUDE_ACP_CMD.".into(),
                    ));
                }
            }
        };

        Ok(Self {
            backend: chosen,
            argv,
            extra_env,
            cwd,
            cancel_grace: Duration::from_millis(cancel_grace_ms),
            turn_timeout: Duration::from_secs(turn_timeout_secs.max(15)),
            mcp_server,
        })
    }
}

#[derive(Debug, Clone)]
pub enum AcpUpdate {
    MessageChunk(String),
    ThoughtChunk(String),
    ToolStatus { title: String, status: String },
    PermissionDenied(String),
}

#[derive(Debug, Clone)]
pub struct AcpTurnOutcome {
    pub session_id: String,
    pub response: String,
    pub exported_files: Vec<PathBuf>,
    pub tool_calls_count: u64,
    pub denied_permissions: Vec<String>,
    pub stop_reason: String,
}

#[derive(Default)]
struct ActiveTurn {
    response: String,
    exported_files: Vec<PathBuf>,
    tool_calls_count: u64,
    denied_permissions: Vec<String>,
    update_tx: Option<mpsc::Sender<AcpUpdate>>,
    cancelling: bool,
}

impl ActiveTurn {
    fn apply_update(&mut self, update: &Value) {
        if self.cancelling {
            return;
        }
        let kind = update
            .get("sessionUpdate")
            .and_then(Value::as_str)
            .unwrap_or("");
        match kind {
            "agent_message_chunk" => {
                if let Some(txt) = update
                    .get("content")
                    .and_then(|c| c.get("text"))
                    .and_then(Value::as_str)
                    && !txt.is_empty()
                {
                    self.response.push_str(txt);
                    if let Some(ref tx) = self.update_tx {
                        let _ = tx.try_send(AcpUpdate::MessageChunk(txt.to_string()));
                    }
                }
            }
            "agent_thought_chunk" => {
                if let Some(txt) = update
                    .get("content")
                    .and_then(|c| c.get("text"))
                    .and_then(Value::as_str)
                    && !txt.is_empty()
                    && let Some(ref tx) = self.update_tx
                {
                    let _ = tx.try_send(AcpUpdate::ThoughtChunk(txt.to_string()));
                }
            }
            "tool_call" | "tool_call_update" => {
                if kind == "tool_call" {
                    self.tool_calls_count += 1;
                }
                let title = update
                    .get("title")
                    .or_else(|| update.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("tool")
                    .to_string();
                let status = update
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("running")
                    .to_string();
                extract_exported_paths_from_value(update, &mut self.exported_files);
                if let Some(ref tx) = self.update_tx {
                    let _ = tx.try_send(AcpUpdate::ToolStatus { title, status });
                }
            }
            _ => {}
        }
    }
}

pub fn is_permitted_mcp_tool(tool_call: &Value) -> bool {
    let kind = tool_call
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    if matches!(
        kind.as_str(),
        "execute" | "edit" | "write" | "delete" | "shell" | "terminal"
    ) {
        return false;
    }

    let candidates = [
        tool_call.get("name").and_then(Value::as_str),
        tool_call.get("title").and_then(Value::as_str),
        tool_call.get("toolName").and_then(Value::as_str),
        tool_call.get("server").and_then(Value::as_str),
    ];

    for raw in candidates.into_iter().flatten() {
        let lower = raw.to_ascii_lowercase();
        if lower.contains("dce-discord") {
            return true;
        }
        for allowed in allowed_mcp_tool_names() {
            if lower == *allowed
                || lower.ends_with(&format!("__{allowed}"))
                || lower.ends_with(&format!(":{allowed}"))
                || lower.ends_with(&format!("/{allowed}"))
                || lower.ends_with(&format!(".{allowed}"))
            {
                return true;
            }
        }
    }
    false
}

pub fn decide_permission_outcome(params: &Value) -> (Value, Option<String>) {
    let call = params.get("toolCall").unwrap_or(&Value::Null);
    let options = params
        .get("options")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let find_opt = |pred: &dyn Fn(&str) -> bool| -> Option<String> {
        options
            .iter()
            .find(|o| o.get("kind").and_then(Value::as_str).is_some_and(pred))
            .and_then(|o| o.get("optionId").and_then(Value::as_str))
            .map(ToString::to_string)
    };

    if is_permitted_mcp_tool(call)
        && let Some(opt_id) = find_opt(&|k| k == "allow_once")
    {
        return (json!({ "outcome": "selected", "optionId": opt_id }), None);
    }

    let denied_name = call
        .get("name")
        .or_else(|| call.get("title"))
        .or_else(|| call.get("kind"))
        .and_then(Value::as_str)
        .unwrap_or("unknown_tool")
        .to_string();

    if let Some(opt_id) =
        find_opt(&|k| k == "reject_once").or_else(|| find_opt(&|k| k.starts_with("reject")))
    {
        (
            json!({ "outcome": "selected", "optionId": opt_id }),
            Some(denied_name),
        )
    } else {
        (json!({ "outcome": "cancelled" }), Some(denied_name))
    }
}

struct AcpProcess {
    outbound: mpsc::UnboundedSender<String>,
    pending: Mutex<HashMap<u64, oneshot::Sender<std::result::Result<Value, String>>>>,
    turns: Mutex<HashMap<String, Arc<Mutex<ActiveTurn>>>>,
    replaying: Mutex<HashSet<String>>,
    stderr_tail: Mutex<Vec<u8>>,
    next_id: AtomicU64,
    alive: AtomicBool,
    retired: AtomicBool,
    child: Mutex<Option<Child>>,
    known_sessions: Mutex<HashSet<String>>,
}

impl AcpProcess {
    async fn spawn(profile: &AcpProfile) -> Result<Arc<Self>> {
        if profile.argv.is_empty() {
            return Err(DceError::Ai("Empty ACP command argv".into()));
        }
        let mut cmd = Command::new(&profile.argv[0]);
        cmd.args(&profile.argv[1..])
            .current_dir(&profile.cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        for (k, _) in env::vars() {
            if k.starts_with("CLAUDE_PLUGIN_") {
                cmd.env_remove(k);
            }
        }
        for (k, v) in &profile.extra_env {
            cmd.env(k, v);
        }

        let mut child = cmd.spawn().map_err(|e| {
            DceError::Ai(format!(
                "Failed to spawn ACP process '{}': {e}",
                profile.argv[0]
            ))
        })?;

        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| DceError::Ai("ACP child stdin unavailable".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| DceError::Ai("ACP child stdout unavailable".into()))?;
        let stderr = child.stderr.take();

        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
        tokio::spawn(async move {
            while let Some(line) = out_rx.recv().await {
                if stdin.write_all(line.as_bytes()).await.is_err() {
                    break;
                }
                let _ = stdin.flush().await;
            }
        });

        let proc = Arc::new(Self {
            outbound: out_tx,
            pending: Mutex::new(HashMap::new()),
            turns: Mutex::new(HashMap::new()),
            replaying: Mutex::new(HashSet::new()),
            stderr_tail: Mutex::new(Vec::new()),
            next_id: AtomicU64::new(1),
            alive: AtomicBool::new(true),
            retired: AtomicBool::new(false),
            child: Mutex::new(Some(child)),
            known_sessions: Mutex::new(HashSet::new()),
        });

        if let Some(mut err_pipe) = stderr {
            let p = Arc::clone(&proc);
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                while let Ok(n) = err_pipe.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let mut tail = p.stderr_tail.lock().await;
                    tail.extend_from_slice(&buf[..n]);
                    let excess = tail.len().saturating_sub(MAX_STDERR_BYTES);
                    if excess > 0 {
                        tail.drain(..excess);
                    }
                }
            });
        }

        let p_read = Arc::clone(&proc);
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                p_read.handle_line(&line).await;
            }
            p_read.mark_dead().await;
        });

        let init_reply = proc
            .request(
                "initialize",
                json!({
                    "protocolVersion": 1,
                    "clientCapabilities": {
                        "fs": { "readTextFile": false, "writeTextFile": false },
                        "terminal": false
                    },
                    "clientInfo": {
                        "name": "dce",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                }),
                Duration::from_secs(20),
            )
            .await?;

        if let Some(methods) = init_reply.get("authMethods").and_then(Value::as_array)
            && init_reply
                .get("requiresAuth")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            && let Some(method_id) = methods
                .first()
                .and_then(|m| m.get("id").and_then(Value::as_str))
        {
            let _ = proc
                .request(
                    "authenticate",
                    json!({ "methodId": method_id }),
                    Duration::from_secs(15),
                )
                .await;
        }

        log_info!("ACP child initialized backend={:?}", profile.backend);
        Ok(proc)
    }

    fn is_usable(&self) -> bool {
        self.alive.load(Ordering::Acquire) && !self.retired.load(Ordering::Acquire)
    }

    async fn mark_dead(&self) {
        self.alive.store(false, Ordering::Release);
        let tail = self.stderr_snapshot().await;
        let msg = if tail.is_empty() {
            "ACP process closed unexpectedly".to_string()
        } else {
            format!("ACP process closed unexpectedly (stderr: {tail})")
        };
        let mut pending = self.pending.lock().await;
        for (_, tx) in pending.drain() {
            let _ = tx.send(Err(msg.clone()));
        }
    }

    async fn stderr_snapshot(&self) -> String {
        let guard = self.stderr_tail.lock().await;
        String::from_utf8_lossy(&guard).trim().to_string()
    }

    fn send_raw(&self, payload: &Value) -> Result<()> {
        let mut line = serde_json::to_string(payload)?;
        line.push('\n');
        self.outbound
            .send(line)
            .map_err(|_| DceError::Ai("ACP stdin channel closed".into()))
    }

    async fn request(&self, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        if !self.alive.load(Ordering::Acquire) {
            return Err(DceError::Ai("ACP process is not alive".into()));
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(id, tx);
        self.send_raw(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        }))?;
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(Ok(val))) => Ok(val),
            Ok(Ok(Err(msg))) => Err(DceError::Ai(msg)),
            Ok(Err(_)) => Err(DceError::Ai(format!("ACP request '{method}' dropped"))),
            Err(_) => {
                self.pending.lock().await.remove(&id);
                Err(DceError::Ai(format!(
                    "ACP request '{method}' timed out after {}s",
                    timeout.as_secs()
                )))
            }
        }
    }

    fn notify(&self, method: &str, params: Value) {
        let _ = self.send_raw(&json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params
        }));
    }

    async fn handle_line(&self, line: &str) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return;
        }
        let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
            log_debug!("Ignoring non-JSON line from ACP stdout");
            return;
        };
        let id = msg.get("id").filter(|v| !v.is_null());
        let method = msg.get("method").and_then(Value::as_str);
        let params = msg.get("params").unwrap_or(&Value::Null);

        match (id, method) {
            (Some(id_val), None) => {
                let key = id_val
                    .as_u64()
                    .or_else(|| id_val.as_str().and_then(|s| s.parse().ok()));
                if let Some(k) = key
                    && let Some(tx) = self.pending.lock().await.remove(&k)
                {
                    if let Some(err) = msg.get("error").filter(|e| e.is_object()) {
                        let m = err
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("ACP JSON-RPC error")
                            .to_string();
                        let _ = tx.send(Err(m));
                    } else {
                        let _ = tx.send(Ok(msg.get("result").cloned().unwrap_or(Value::Null)));
                    }
                }
            }
            (Some(id_val), Some("session/request_permission")) => {
                let (outcome, denied) = decide_permission_outcome(params);
                if let Some(denied_name) = denied
                    && let Some(sid) = params.get("sessionId").and_then(Value::as_str)
                    && let Some(turn) = self.turns.lock().await.get(sid).cloned()
                {
                    let mut guard = turn.lock().await;
                    if !guard.denied_permissions.contains(&denied_name) {
                        guard.denied_permissions.push(denied_name.clone());
                    }
                    if let Some(ref tx) = guard.update_tx {
                        let _ = tx.try_send(AcpUpdate::PermissionDenied(denied_name));
                    }
                }
                let _ = self.send_raw(&json!({
                    "jsonrpc": "2.0",
                    "id": id_val,
                    "result": { "outcome": outcome }
                }));
            }
            (Some(id_val), Some(other)) => {
                let _ = self.send_raw(&json!({
                    "jsonrpc": "2.0",
                    "id": id_val,
                    "error": { "code": -32601, "message": format!("Unsupported client method: {other}") }
                }));
            }
            (None, Some("session/update")) => {
                let Some(sid) = params.get("sessionId").and_then(Value::as_str) else {
                    return;
                };
                if self.replaying.lock().await.contains(sid) {
                    return;
                }
                if let Some(turn) = self.turns.lock().await.get(sid).cloned()
                    && let Some(update) = params.get("update")
                {
                    turn.lock().await.apply_update(update);
                }
            }
            _ => {}
        }
    }

    async fn shutdown(&self) {
        self.retired.store(true, Ordering::Release);
        self.alive.store(false, Ordering::Release);
        if let Some(mut child) = self.child.lock().await.take() {
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
    }
}

pub struct AcpClient {
    profile: Mutex<AcpProfile>,
    active_proc: Mutex<Option<Arc<AcpProcess>>>,
}

impl AcpClient {
    pub fn new(profile: AcpProfile) -> Self {
        Self {
            profile: Mutex::new(profile),
            active_proc: Mutex::new(None),
        }
    }

    pub async fn backend(&self) -> AcpBackend {
        self.profile.lock().await.backend
    }

    pub async fn switch_profile(&self, new_profile: AcpProfile) {
        let old = self.active_proc.lock().await.take();
        *self.profile.lock().await = new_profile;
        if let Some(p) = old {
            p.shutdown().await;
        }
    }

    async fn ensure_process(&self) -> Result<(Arc<AcpProcess>, AcpProfile)> {
        let profile = self.profile.lock().await.clone();
        let mut slot = self.active_proc.lock().await;
        if let Some(ref existing) = *slot
            && existing.is_usable()
        {
            return Ok((Arc::clone(existing), profile));
        }
        let spawned = AcpProcess::spawn(&profile).await?;
        *slot = Some(Arc::clone(&spawned));
        Ok((spawned, profile))
    }

    pub async fn prompt_session(
        &self,
        existing_session_id: Option<&str>,
        prompt_text: &str,
        update_tx: Option<mpsc::Sender<AcpUpdate>>,
        mut cancel_rx: watch::Receiver<bool>,
    ) -> Result<AcpTurnOutcome> {
        let (proc, profile) = self.ensure_process().await?;
        let mcp_json = vec![profile.mcp_server.to_acp_json()];
        let cwd_str = profile.cwd.to_string_lossy().into_owned();

        let session_id = match existing_session_id {
            Some(sid) => {
                let is_warm = proc.known_sessions.lock().await.contains(sid);
                if is_warm {
                    sid.to_string()
                } else {
                    proc.replaying.lock().await.insert(sid.to_string());
                    let load_res = proc
                        .request(
                            "session/load",
                            json!({
                                "sessionId": sid,
                                "cwd": cwd_str,
                                "mcpServers": mcp_json
                            }),
                            Duration::from_secs(20),
                        )
                        .await;
                    proc.replaying.lock().await.remove(sid);
                    match load_res {
                        Ok(_) => {
                            proc.known_sessions.lock().await.insert(sid.to_string());
                            sid.to_string()
                        }
                        Err(e) => {
                            log_warn!("session/load failed for {sid}: {e}; creating fresh session");
                            self.create_new_session(&proc, &cwd_str, &mcp_json).await?
                        }
                    }
                }
            }
            None => self.create_new_session(&proc, &cwd_str, &mcp_json).await?,
        };

        let turn = Arc::new(Mutex::new(ActiveTurn {
            update_tx,
            ..ActiveTurn::default()
        }));
        proc.turns
            .lock()
            .await
            .insert(session_id.clone(), Arc::clone(&turn));

        let req_id = proc.next_id.fetch_add(1, Ordering::Relaxed);
        let (reply_tx, mut reply_rx) = oneshot::channel();
        proc.pending.lock().await.insert(req_id, reply_tx);
        proc.send_raw(&json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "method": "session/prompt",
            "params": {
                "sessionId": session_id,
                "prompt": [{ "type": "text", "text": prompt_text }]
            }
        }))?;

        let deadline = tokio::time::sleep(profile.turn_timeout);
        tokio::pin!(deadline);

        let rpc_result = tokio::select! {
            res = &mut reply_rx => {
                match res {
                    Ok(Ok(val)) => Ok(val),
                    Ok(Err(msg)) => Err(DceError::Ai(msg)),
                    Err(_) => Err(DceError::Ai("ACP prompt channel closed".into())),
                }
            }
            _ = &mut deadline => {
                self.cancel_turn(&proc, &session_id, &turn, profile.cancel_grace, reply_rx).await;
                Err(DceError::Ai(format!(
                    "ACP turn timed out after {}s",
                    profile.turn_timeout.as_secs()
                )))
            }
            _ = cancel_rx.changed() => {
                if *cancel_rx.borrow() {
                    self.cancel_turn(&proc, &session_id, &turn, profile.cancel_grace, reply_rx).await;
                    Err(DceError::non_fatal("Cancelled by user."))
                } else {
                    match reply_rx.await {
                        Ok(Ok(val)) => Ok(val),
                        Ok(Err(msg)) => Err(DceError::Ai(msg)),
                        Err(_) => Err(DceError::Ai("ACP prompt channel closed".into())),
                    }
                }
            }
        };

        proc.turns.lock().await.remove(&session_id);
        let final_turn = turn.lock().await;

        let val = rpc_result?;
        let stop_reason = val
            .get("stopReason")
            .and_then(Value::as_str)
            .unwrap_or("end_turn")
            .to_string();

        Ok(AcpTurnOutcome {
            session_id,
            response: final_turn.response.trim().to_string(),
            exported_files: final_turn.exported_files.clone(),
            tool_calls_count: final_turn.tool_calls_count,
            denied_permissions: final_turn.denied_permissions.clone(),
            stop_reason,
        })
    }

    async fn create_new_session(
        &self,
        proc: &Arc<AcpProcess>,
        cwd: &str,
        mcp_servers: &[Value],
    ) -> Result<String> {
        let reply = proc
            .request(
                "session/new",
                json!({
                    "cwd": cwd,
                    "mcpServers": mcp_servers
                }),
                Duration::from_secs(20),
            )
            .await?;
        let sid = reply
            .get("sessionId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| DceError::Ai("ACP session/new did not return a valid sessionId".into()))?
            .to_string();
        proc.known_sessions.lock().await.insert(sid.clone());
        Ok(sid)
    }

    async fn cancel_turn(
        &self,
        proc: &Arc<AcpProcess>,
        session_id: &str,
        turn: &Arc<Mutex<ActiveTurn>>,
        grace: Duration,
        reply_rx: oneshot::Receiver<std::result::Result<Value, String>>,
    ) {
        turn.lock().await.cancelling = true;
        proc.notify("session/cancel", json!({ "sessionId": session_id }));
        if tokio::time::timeout(grace, reply_rx).await.is_err() {
            log_warn!("ACP session {session_id} did not settle within cancel grace; retiring child");
            proc.retired.store(true, Ordering::Release);
            let mut slot = self.active_proc.lock().await;
            if slot.as_ref().is_some_and(|p| Arc::ptr_eq(p, proc)) {
                slot.take();
            }
        }
    }

    pub async fn shutdown(&self) {
        if let Some(p) = self.active_proc.lock().await.take() {
            p.shutdown().await;
        }
    }
}

pub struct SessionStore {
    ttl: Duration,
    entries: Mutex<HashMap<u64, (String, Instant)>>,
}

impl SessionStore {
    pub fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            entries: Mutex::new(HashMap::new()),
        }
    }

    pub async fn get(&self, channel_key: u64) -> Option<String> {
        let mut guard = self.entries.lock().await;
        let now = Instant::now();
        if let Some((sid, touched)) = guard.get(&channel_key)
            && now.duration_since(*touched) <= self.ttl
        {
            return Some(sid.clone());
        }
        guard.remove(&channel_key);
        None
    }

    pub async fn set(&self, channel_key: u64, session_id: String) {
        self.entries
            .lock()
            .await
            .insert(channel_key, (session_id, Instant::now()));
    }

    pub async fn reset(&self, channel_key: u64) -> bool {
        self.entries.lock().await.remove(&channel_key).is_some()
    }

    pub async fn clear_all(&self) {
        self.entries.lock().await.clear();
    }
}

fn extract_exported_paths_from_value(val: &Value, out: &mut Vec<PathBuf>) {
    match val {
        Value::Object(map) => {
            if let Some(Value::Array(arr)) = map.get("dce_exported_files") {
                for item in arr {
                    if let Some(p) = item.as_str() {
                        let pb = PathBuf::from(p);
                        if !out.contains(&pb) {
                            out.push(pb);
                        }
                    }
                }
            }
            for v in map.values() {
                extract_exported_paths_from_value(v, out);
            }
        }
        Value::Array(arr) => {
            for v in arr {
                extract_exported_paths_from_value(v, out);
            }
        }
        Value::String(s) => {
            if s.contains("dce_exported_files")
                && let Ok(parsed) = serde_json::from_str::<Value>(s)
            {
                extract_exported_paths_from_value(&parsed, out);
            }
        }
        _ => {}
    }
}

fn parse_cmd_json(raw: &str, var_name: &str) -> Result<Vec<String>> {
    let parsed: Value = serde_json::from_str(raw)
        .map_err(|_| DceError::InvalidInput(format!("{var_name} must be a JSON string array")))?;
    let arr = parsed
        .as_array()
        .ok_or_else(|| DceError::InvalidInput(format!("{var_name} must be a JSON string array")))?;
    let words: Vec<String> = arr
        .iter()
        .filter_map(|v| v.as_str().filter(|s| !s.trim().is_empty()).map(ToString::to_string))
        .collect();
    if words.is_empty() {
        return Err(DceError::InvalidInput(format!(
            "{var_name} must be a non-empty JSON string array"
        )));
    }
    Ok(words)
}

fn maybe_wrap_autofs_bwrap(argv: Vec<String>, cwd: &Path) -> Vec<String> {
    let Ok(mountinfo) = std::fs::read_to_string("/proc/self/mountinfo") else {
        return argv;
    };
    let home = env::var("HOME").unwrap_or_default();
    let cwd_str = cwd.to_string_lossy();
    let mut hidden = Vec::new();
    for line in mountinfo.lines() {
        let Some((head, tail)) = line.split_once(" - ") else {
            continue;
        };
        if tail.split(' ').next() != Some("autofs") {
            continue;
        }
        let Some(mount) = head.split(' ').nth(4) else {
            continue;
        };
        let Some(name) = mount.strip_prefix('/') else {
            continue;
        };
        if !name.is_empty()
            && !name.contains('/')
            && !is_under(&cwd_str, mount)
            && (home.is_empty() || !is_under(&home, mount))
            && !hidden.contains(&mount.to_string())
        {
            hidden.push(mount.to_string());
        }
    }
    if hidden.is_empty() || find_in_path("bwrap").is_none() {
        return argv;
    }
    let mut wrapped = vec![
        "bwrap".to_string(),
        "--bind".to_string(),
        "/".to_string(),
        "/".to_string(),
        "--dev-bind".to_string(),
        "/dev".to_string(),
        "/dev".to_string(),
        "--proc".to_string(),
        "/proc".to_string(),
        "--die-with-parent".to_string(),
    ];
    for m in hidden {
        wrapped.push("--tmpfs".to_string());
        wrapped.push(m);
    }
    wrapped.extend(argv);
    wrapped
}

fn is_under(path: &str, mount: &str) -> bool {
    path.strip_prefix(mount)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

pub fn find_in_path(binary: &str) -> Option<PathBuf> {
    let paths = env::var_os("PATH")?;
    for dir in env::split_paths(&paths) {
        let candidate = dir.join(binary);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}
