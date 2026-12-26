use std::collections::{HashMap, HashSet};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, mpsc, watch};
use tokio::task::JoinHandle;
use crate::linux::xdg_config_dir;
use crate::time::Timestamp;
use crate::zip_io::write_zip_files;
use crate::{log_error, log_info, log_warn};

use crate::acp::{
    AcpBackend, AcpClient, AcpProfile, AcpTurnOutcome, AcpUpdate, McpInjectionSpec, SessionStore,
};
use crate::cache::LocalCache;
use crate::discord::DiscordClient;
use crate::error::{DceError, Result};
use crate::gateway::{GatewayEvent, run_gateway_loop};
use crate::models::{Channel, Guild, Message, RateLimitPreference};
use crate::snowflake::Snowflake;
use crate::vault::AccountVault;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BotConfig {
    pub bot_token: String,
    pub owner_ids: Vec<String>,
    #[serde(default)]
    pub control_guild_ids: Vec<String>,
    #[serde(default)]
    pub ai_backend: AcpBackend,
    #[serde(default)]
    pub ai_bin: Option<PathBuf>,
    #[serde(default = "default_ai_timeout")]
    pub ai_timeout_secs: u64,
    #[serde(default = "default_session_ttl")]
    pub session_ttl_secs: u64,
}

fn default_ai_timeout() -> u64 {
    180
}

fn default_session_ttl() -> u64 {
    3600
}

impl BotConfig {
    pub fn default_path() -> PathBuf {
        xdg_config_dir().join("dce").join("bot.json")
    }

    pub fn load(path: &Path) -> Result<Self> {
        let raw = fs::read_to_string(path)?;
        Ok(serde_json::from_str(&raw)?)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, serde_json::to_string_pretty(self)?)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        Ok(())
    }

    pub fn owner_set(&self) -> HashSet<Snowflake> {
        self.owner_ids
            .iter()
            .filter_map(|s| s.trim().parse::<Snowflake>().ok())
            .collect()
    }

    pub fn control_guild_set(&self) -> HashSet<Snowflake> {
        self.control_guild_ids
            .iter()
            .filter_map(|s| s.trim().parse::<Snowflake>().ok())
            .collect()
    }
}

pub fn is_authorized_owner(author_id: Snowflake, owners: &HashSet<Snowflake>) -> bool {
    !owners.is_empty() && owners.contains(&author_id)
}

pub fn is_allowed_control_guild(
    guild_id: Option<Snowflake>,
    control_guilds: &HashSet<Snowflake>,
) -> bool {
    match guild_id {
        None => true,
        Some(gid) => control_guilds.is_empty() || control_guilds.contains(&gid),
    }
}

pub fn resolve_data_plane_aliases(
    requested_alias: Option<&str>,
    include_all_servers: bool,
    default_alias: Option<&str>,
    all_aliases: &[String],
) -> Vec<String> {
    if let Some(req) = requested_alias
        && all_aliases.iter().any(|a| a == req)
    {
        return vec![req.to_string()];
    }
    if include_all_servers {
        return all_aliases.to_vec();
    }
    if let Some(def) = default_alias
        && all_aliases.iter().any(|a| a == def)
    {
        return vec![def.to_string()];
    }
    all_aliases.to_vec()
}

pub fn split_discord_message(text: &str, max_chars: usize) -> Vec<String> {
    let limit = max_chars.max(200);
    if text.chars().count() <= limit {
        return vec![text.to_string()];
    }
    let mut chunks = Vec::new();
    let mut current = String::new();
    for line in text.lines() {
        let add_len = line.chars().count() + 1;
        if current.chars().count() + add_len > limit && !current.is_empty() {
            chunks.push(current.trim_end().to_string());
            current.clear();
        }
        if line.chars().count() > limit {
            let chars: Vec<char> = line.chars().collect();
            for part in chars.chunks(limit) {
                chunks.push(part.iter().collect());
            }
        } else {
            current.push_str(line);
            current.push('\n');
        }
    }
    if !current.trim().is_empty() {
        chunks.push(current.trim_end().to_string());
    }
    chunks
}

pub fn strip_bot_mention(content: &str, bot_user_id: Snowflake) -> Option<String> {
    let p1 = format!("<@{bot_user_id}>");
    let p2 = format!("<@!{bot_user_id}>");
    if content.contains(&p1) || content.contains(&p2) {
        let cleaned = content.replace(&p1, "").replace(&p2, "").trim().to_string();
        Some(cleaned)
    } else {
        None
    }
}

struct RunningJob {
    description: String,
    cancel_tx: watch::Sender<bool>,
    handle: JoinHandle<()>,
}

#[derive(Default)]
struct JobRegistry {
    next_id: AtomicU64,
    jobs: Mutex<HashMap<u64, RunningJob>>,
}

impl JobRegistry {
    async fn insert(
        &self,
        description: String,
        cancel_tx: watch::Sender<bool>,
        handle: JoinHandle<()>,
    ) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        self.jobs.lock().await.insert(
            id,
            RunningJob {
                description,
                cancel_tx,
                handle,
            },
        );
        id
    }

    async fn list(&self) -> Vec<(u64, String)> {
        let mut guard = self.jobs.lock().await;
        guard.retain(|_, j| !j.handle.is_finished());
        guard
            .iter()
            .map(|(id, j)| (*id, j.description.clone()))
            .collect()
    }

    async fn cancel(&self, id: u64) -> bool {
        if let Some(job) = self.jobs.lock().await.remove(&id) {
            let _ = job.cancel_tx.send(true);
            true
        } else {
            false
        }
    }

    async fn cancel_all(&self) {
        let mut guard = self.jobs.lock().await;
        for (_, job) in guard.drain() {
            let _ = job.cancel_tx.send(true);
            job.handle.abort();
        }
    }
}

pub struct BotRuntime {
    pub bot_client: DiscordClient,
    pub owners: HashSet<Snowflake>,
    pub control_guilds: HashSet<Snowflake>,
    pub vault: Arc<AccountVault>,
    pub mcp_spec: McpInjectionSpec,
    pub acp: Arc<AcpClient>,
    pub sessions: Arc<SessionStore>,
    pub turn_timeout_secs: u64,
    jobs: Arc<JobRegistry>,
}

impl BotRuntime {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        bot_client: DiscordClient,
        owners: HashSet<Snowflake>,
        control_guilds: HashSet<Snowflake>,
        vault: Arc<AccountVault>,
        mcp_spec: McpInjectionSpec,
        acp: Arc<AcpClient>,
        session_ttl_secs: u64,
        turn_timeout_secs: u64,
    ) -> Self {
        Self {
            bot_client,
            owners,
            control_guilds,
            vault,
            mcp_spec,
            acp,
            sessions: Arc::new(SessionStore::new(Duration::from_secs(
                session_ttl_secs.max(60),
            ))),
            turn_timeout_secs,
            jobs: Arc::new(JobRegistry::default()),
        }
    }

    pub async fn handle_incoming_message(
        self: &Arc<Self>,
        bot_user_id: Snowflake,
        channel_id: Snowflake,
        guild_id: Option<Snowflake>,
        message: Message,
    ) {
        if message.author.is_bot
            || !is_authorized_owner(message.author.id, &self.owners)
            || !is_allowed_control_guild(guild_id, &self.control_guilds)
        {
            return;
        }

        let trimmed = message.content.trim();
        if trimmed.starts_with("!account") {
            self.handle_account_command(channel_id, guild_id, &message, trimmed)
                .await;
            return;
        }
        if trimmed == "!reset" {
            let had = self.sessions.reset(channel_id.0).await;
            let msg = if had {
                "ACP session reset for this channel. Next message starts fresh."
            } else {
                "No active ACP session in this channel."
            };
            let _ = self
                .bot_client
                .send_bot_message(channel_id, msg, Some(message.id))
                .await;
            return;
        }
        if let Some(rest) = trimmed.strip_prefix("!backend") {
            self.handle_backend_command(channel_id, message.id, rest.trim())
                .await;
            return;
        }
        if trimmed == "!jobs" {
            let list = self.jobs.list().await;
            let body = if list.is_empty() {
                "No active jobs.".to_string()
            } else {
                list.into_iter()
                    .map(|(id, desc)| format!("#{id}: {desc}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            let _ = self
                .bot_client
                .send_bot_message(channel_id, &body, Some(message.id))
                .await;
            return;
        }
        if let Some(rest) = trimmed.strip_prefix("!cancel ") {
            if let Ok(id) = rest.trim().parse::<u64>() {
                let msg = if self.jobs.cancel(id).await {
                    format!("Sent ACP session/cancel for job #{id}.")
                } else {
                    format!("Job #{id} not found.")
                };
                let _ = self
                    .bot_client
                    .send_bot_message(channel_id, &msg, Some(message.id))
                    .await;
            }
            return;
        }

        let prompt = if let Some(cleaned) = strip_bot_mention(trimmed, bot_user_id) {
            cleaned
        } else if guild_id.is_none() && !trimmed.is_empty() {
            trimmed.to_string()
        } else {
            return;
        };

        if prompt.is_empty() {
            return;
        }

        let (cancel_tx, cancel_rx) = watch::channel(false);
        let rt = Arc::clone(self);
        let desc: String = prompt.chars().take(60).collect();
        let reply_to = message.id;
        let handle = tokio::spawn(async move {
            rt.execute_acp_job(channel_id, reply_to, prompt, cancel_rx)
                .await;
        });
        let _ = self.jobs.insert(desc, cancel_tx, handle).await;
    }

    async fn handle_backend_command(
        &self,
        channel_id: Snowflake,
        reply_to: Snowflake,
        arg: &str,
    ) {
        if arg.is_empty() {
            let current = self.acp.backend().await;
            let _ = self
                .bot_client
                .send_bot_message(
                    channel_id,
                    &format!("Current ACP backend: `{current:?}`. Switch with `!backend agy` or `!backend claude`."),
                    Some(reply_to),
                )
                .await;
            return;
        }
        let Ok(target) = arg.parse::<AcpBackend>() else {
            let _ = self
                .bot_client
                .send_bot_message(
                    channel_id,
                    "Invalid backend. Usage: `!backend agy` | `!backend claude` | `!backend auto`",
                    Some(reply_to),
                )
                .await;
            return;
        };
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/tmp"));
        match AcpProfile::resolve(
            target,
            None,
            self.mcp_spec.clone(),
            cwd,
            self.turn_timeout_secs,
        ) {
            Ok(profile) => {
                let resolved_kind = profile.backend;
                self.acp.switch_profile(profile).await;
                self.sessions.clear_all().await;
                let _ = self
                    .bot_client
                    .send_bot_message(
                        channel_id,
                        &format!("Switched ACP backend to `{resolved_kind:?}` and cleared warm sessions."),
                        Some(reply_to),
                    )
                    .await;
            }
            Err(e) => {
                let _ = self
                    .bot_client
                    .send_bot_message(
                        channel_id,
                        &format!("Failed to switch backend: {e}"),
                        Some(reply_to),
                    )
                    .await;
            }
        }
    }

    async fn handle_account_command(
        &self,
        channel_id: Snowflake,
        guild_id: Option<Snowflake>,
        message: &Message,
        cmd: &str,
    ) {
        let parts: Vec<&str> = cmd.split_whitespace().collect();
        match parts.as_slice() {
            ["!account", "add", alias, token] => {
                if guild_id.is_some() {
                    let _ = self
                        .bot_client
                        .delete_bot_message(channel_id, message.id)
                        .await;
                    let _ = self
                        .bot_client
                        .send_bot_message(
                            channel_id,
                            "Security refusal: send `!account add` via DM only (or use CLI `dce account add`). Deleted your message.",
                            None,
                        )
                        .await;
                    return;
                }
                let reply = match self.vault.add_account(alias, token) {
                    Ok(()) => format!("Stored encrypted account alias `{alias}`."),
                    Err(e) => format!("Failed to add account: {e}"),
                };
                let _ = self
                    .bot_client
                    .send_bot_message(channel_id, &reply, Some(message.id))
                    .await;
            }
            ["!account", "list"] => {
                let default_alias = self.vault.get_default_alias().ok().flatten();
                let reply = match self.vault.list_aliases() {
                    Ok(list) if list.is_empty() => "No accounts registered.".to_string(),
                    Ok(list) => list
                        .into_iter()
                        .map(|(a, ts)| {
                            let tag = if default_alias.as_deref() == Some(a.as_str()) {
                                " (default)"
                            } else {
                                ""
                            };
                            format!("- `{a}`{tag} (added {ts})")
                        })
                        .collect::<Vec<_>>()
                        .join("\n"),
                    Err(e) => format!("Vault error: {e}"),
                };
                let _ = self
                    .bot_client
                    .send_bot_message(channel_id, &reply, Some(message.id))
                    .await;
            }
            ["!account", "set-default", alias] | ["!account", "default", alias] => {
                let reply = match self.vault.set_default(alias) {
                    Ok(()) => format!("Default data-plane account set to `{alias}`."),
                    Err(e) => format!("Vault error: {e}"),
                };
                let _ = self
                    .bot_client
                    .send_bot_message(channel_id, &reply, Some(message.id))
                    .await;
            }
            ["!account", "remove", alias] => {
                let reply = match self.vault.remove_account(alias) {
                    Ok(true) => format!("Removed account `{alias}`."),
                    Ok(false) => format!("Account `{alias}` not found."),
                    Err(e) => format!("Vault error: {e}"),
                };
                let _ = self
                    .bot_client
                    .send_bot_message(channel_id, &reply, Some(message.id))
                    .await;
            }
            _ => {
                let _ = self
                    .bot_client
                    .send_bot_message(
                        channel_id,
                        "Usage: `!account list` | `!account set-default <alias>` | `!account remove <alias>` | (DM only) `!account add <alias> <token>`",
                        Some(message.id),
                    )
                    .await;
            }
        }
    }

    pub async fn run_acp_turn(
        &self,
        channel_id: Snowflake,
        user_prompt: &str,
        update_tx: Option<mpsc::Sender<AcpUpdate>>,
        cancel_rx: watch::Receiver<bool>,
    ) -> Result<AcpTurnOutcome> {
        let existing_sid = self.sessions.get(channel_id.0).await;
        let full_prompt = if existing_sid.is_none() {
            format!(
                "You are a fast Discord assistant connected to MCP server `dce-discord` (never ask for raw tokens). NEVER use run_command, shell, python, or read_file on MCP outputs—all `dce-discord` outputs are compact inline text. Call tools directly without reading schema files:\n1. Instant Local DB First (<1ms, zero network — actively indexed from history + real-time Gateway stream):\n   - `discord_search_database`: {{query, guild_id?, channel_id?, author?, account?, after?, before?, limit?}} — search ALL indexed servers/channels.\n   - `discord_bot_search_database`: {{query, guild_id?, channel_id?, author?, after?, before?, limit?}} — search local bot-side copy.\n2. Context & Timeline:\n   - `discord_read_context`: {{channel_id, message_id, limit?, source?: 'auto'|'user'|'bot'|'db'}} — read surrounding conversation around a search hit.\n   - `discord_read_timeline`: {{channel_id? | guild+channel, after?, before?, limit?, account?}} — read recent chronological chat.\n3. Live 1-Channel Search & Discovery (when DB lacks fresh/unindexed channels):\n   - `discord_search_live`: {{query, channel_id? | guild+channel, after?, before?, scan_limit?, limit?, account?}} — live scraper, 1 channel at a time.\n   - `discord_bot_search_live`: {{query, channel_id, after?, before?, scan_limit?, limit?}} — live Scout bot, 1 readable channel at a time.\n   - `discord_list_servers`, `discord_list_channels`, `discord_list_threads`, `discord_list_dms` (user/scraper).\n   - `discord_bot_list_channels`, `discord_bot_list_threads_live` (Scout bot).\n4. Exports & Accounts: `discord_export_channel`, `discord_export_guild`, `vault_list_accounts`.\nReply concisely in the user's language and cite exact Discord jump URLs.\n\nUser request:\n{user_prompt}"
            )
        } else {
            user_prompt.to_string()
        };

        let outcome = self
            .acp
            .prompt_session(existing_sid.as_deref(), &full_prompt, update_tx, cancel_rx)
            .await?;
        self.sessions
            .set(channel_id.0, outcome.session_id.clone())
            .await;
        Ok(outcome)
    }

    async fn execute_acp_job(
        &self,
        channel_id: Snowflake,
        reply_to: Snowflake,
        prompt: String,
        cancel_rx: watch::Receiver<bool>,
    ) {
        let status_id = self
            .bot_client
            .send_bot_message(channel_id, thinking_frame(0), Some(reply_to))
            .await
            .ok();

        let (upd_tx, mut upd_rx) = mpsc::channel::<AcpUpdate>(64);
        let progress_client = self.bot_client.clone();
        let progress_task = status_id.map(|sid| {
            tokio::spawn(async move {
                let mut frame_idx: usize = 1;
                let mut last_edit = Instant::now();
                let mut streamed = String::new();
                let mut tick = tokio::time::interval(Duration::from_millis(1200));
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                tick.tick().await;
                loop {
                    tokio::select! {
                        biased;
                        ev = upd_rx.recv() => {
                            let Some(ev) = ev else {
                                break;
                            };
                            match ev {
                                AcpUpdate::ToolStatus { .. } | AcpUpdate::ThoughtChunk(_) => {}
                                AcpUpdate::PermissionDenied(tool) => {
                                    let msg = format!("Blocked unauthorized tool `{tool}`.");
                                    let _ = progress_client
                                        .edit_bot_message(channel_id, sid, &msg)
                                        .await;
                                    last_edit = Instant::now();
                                }
                                AcpUpdate::MessageChunk(chunk) => {
                                    streamed.push_str(&chunk);
                                    if last_edit.elapsed() >= Duration::from_millis(1200) {
                                        let preview: String = streamed.chars().take(1900).collect();
                                        if !preview.is_empty() {
                                            let _ = progress_client
                                                .edit_bot_message(channel_id, sid, &preview)
                                                .await;
                                            last_edit = Instant::now();
                                        }
                                    }
                                }
                            }
                        }
                        _ = tick.tick() => {
                            if streamed.is_empty()
                                && last_edit.elapsed() >= Duration::from_millis(1100)
                            {
                                let label = thinking_frame(frame_idx);
                                frame_idx = frame_idx.wrapping_add(1);
                                let _ = progress_client
                                    .edit_bot_message(channel_id, sid, label)
                                    .await;
                                last_edit = Instant::now();
                            }
                        }
                    }
                }
            })
        });

        let result = self
            .run_acp_turn(channel_id, &prompt, Some(upd_tx), cancel_rx)
            .await;

        if let Some(handle) = progress_task {
            let _ = handle.await;
        }

        match result {
            Ok(outcome) => {
                let mut answer = if outcome.response.is_empty() {
                    "(ACP completed with no text output)".to_string()
                } else {
                    outcome.response
                };
                if !outcome.denied_permissions.is_empty() {
                    answer.push_str(&format!(
                        "\n\n[Security guard blocked: {}]",
                        outcome.denied_permissions.join(", ")
                    ));
                }
                let chunks = split_discord_message(&answer, 1950);
                if let Some(sid) = status_id {
                    if let Some(first) = chunks.first() {
                        let _ = self
                            .bot_client
                            .edit_bot_message(channel_id, sid, first)
                            .await;
                    }
                    for extra in chunks.iter().skip(1) {
                        let _ = self
                            .bot_client
                            .send_bot_message(channel_id, extra, None)
                            .await;
                    }
                } else {
                    for chunk in &chunks {
                        let _ = self
                            .bot_client
                            .send_bot_message(channel_id, chunk, Some(reply_to))
                            .await;
                    }
                }
                if !outcome.exported_files.is_empty()
                    && let Ok(bundle) = prepare_attachment(&outcome.exported_files)
                {
                    let _ = self
                        .bot_client
                        .send_bot_file(channel_id, "Exported attachment:", &bundle)
                        .await;
                }
            }
            Err(e) => {
                log_error!("ACP job failed: {e}");
                let err_msg = format!("Error: {e}");
                if let Some(sid) = status_id {
                    let _ = self
                        .bot_client
                        .edit_bot_message(channel_id, sid, &err_msg)
                        .await;
                } else {
                    let _ = self
                        .bot_client
                        .send_bot_message(channel_id, &err_msg, Some(reply_to))
                        .await;
                }
            }
        }
    }

    pub async fn shutdown(&self) {
        self.jobs.cancel_all().await;
        self.acp.shutdown().await;
    }
}

fn prepare_attachment(files: &[PathBuf]) -> Result<PathBuf> {
    if files.len() == 1 {
        return Ok(files[0].clone());
    }
    let zip_path = std::env::temp_dir().join(format!(
        "dce-export-{}.zip",
        Timestamp::now().timestamp_millis()
    ));
    write_zip_files(&zip_path, files)?;
    Ok(zip_path)
}

pub fn build_default_mcp_spec(vault_path: &Path, cache_path: &Path) -> Result<McpInjectionSpec> {
    let exe = std::env::current_exe()?;
    let bot_cfg = BotConfig::default_path();
    Ok(McpInjectionSpec {
        name: "dce-discord".to_string(),
        command: exe,
        args: vec![
            "mcp-server".to_string(),
            "--vault-path".to_string(),
            vault_path.to_string_lossy().into_owned(),
            "--cache-path".to_string(),
            cache_path.to_string_lossy().into_owned(),
            "--bot-config".to_string(),
            bot_cfg.to_string_lossy().into_owned(),
        ],
        env: Vec::new(),
    })
}

enum IngestEvent {
    GuildDirectory {
        guild: Guild,
        channels: Vec<Channel>,
    },
    LiveMessage {
        guild_id: Snowflake,
        channel_id: Snowflake,
        message: Box<Message>,
    },
}

fn spawn_realtime_ingest_worker(
    cache_path: PathBuf,
    mut rx: mpsc::Receiver<IngestEvent>,
) -> JoinHandle<()> {
    tokio::task::spawn_blocking(move || {
        let Ok(mut cache) = LocalCache::open(&cache_path) else {
            log_error!("Failed to open LocalCache for realtime ingest");
            return;
        };
        while let Some(ev) = rx.blocking_recv() {
            match ev {
                IngestEvent::GuildDirectory { guild, channels } => {
                    let _ = cache.upsert_guild("__bot__", &guild);
                    for ch in &channels {
                        let _ = cache.upsert_channel("__bot__", ch);
                    }
                }
                IngestEvent::LiveMessage {
                    guild_id,
                    channel_id,
                    message,
                } => {
                    let mid = message.id;
                    let _ = cache.insert_messages_batch_with_flag(
                        "__bot__",
                        guild_id,
                        channel_id,
                        &[*message],
                        true,
                    );
                    let _ = cache.set_last_synced_id("__bot__", channel_id, mid);
                }
            }
        }
    })
}

async fn sync_client_channels(
    client: &DiscordClient,
    alias: &str,
    is_bot_copy: bool,
    cache_path: &Path,
    initial_limit: usize,
    shutdown: &watch::Receiver<bool>,
) -> usize {
    let Ok(guilds) = client.get_user_guilds().await else {
        return 0;
    };
    let mut total_inserted = 0usize;
    for g in guilds {
        if *shutdown.borrow() {
            break;
        }
        if g.id == Snowflake::ZERO && is_bot_copy {
            continue;
        }
        if let Ok(cache) = LocalCache::open(cache_path) {
            let _ = cache.upsert_guild(alias, &g);
        }
        let Ok(mut chans) = client.get_guild_channels(g.id).await else {
            continue;
        };
        if let Ok(threads) = client
            .get_channel_threads_bounded(&chans, false, None, None, Some(2))
            .await
        {
            chans.extend(threads);
        }
        for ch in chans {
            if *shutdown.borrow() {
                return total_inserted;
            }
            if ch.is_category() || ch.is_voice() || ch.is_forum() {
                continue;
            }
            let last_id = match LocalCache::open(cache_path) {
                Ok(c) => {
                    let _ = c.upsert_channel(alias, &ch);
                    c.get_last_synced_id(alias, ch.id).ok().flatten()
                }
                Err(_) => None,
            };
            if let (Some(known), Some(remote_last)) = (last_id, ch.last_message_id)
                && remote_last <= known
            {
                continue;
            }
            let msgs = if let Some(after) = last_id {
                let (tx, mut rx) = mpsc::channel(256);
                let cli2 = client.clone();
                let cid = ch.id;
                let h = tokio::spawn(async move {
                    cli2.fetch_messages_streaming(cid, Some(after), None, false, tx)
                        .await
                });
                let mut acc = Vec::new();
                while let Some(m) = rx.recv().await {
                    acc.push(m);
                }
                let _ = h.await;
                acc
            } else {
                client
                    .fetch_recent_messages(ch.id, None, None, initial_limit)
                    .await
                    .unwrap_or_default()
            };
            if let Some(max_id) = msgs.iter().map(|m| m.id).max()
                && let Ok(mut c) = LocalCache::open(cache_path)
            {
                if let Ok(n) =
                    c.insert_messages_batch_with_flag(alias, g.id, ch.id, &msgs, is_bot_copy)
                {
                    total_inserted += n;
                }
                let _ = c.set_last_synced_id(alias, ch.id, max_id);
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
    total_inserted
}

fn spawn_active_background_indexer(
    bot_client: DiscordClient,
    vault: Arc<AccountVault>,
    cache_path: PathBuf,
    mut shutdown: watch::Receiver<bool>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(3)) => {}
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    return;
                }
            }
        }
        loop {
            if *shutdown.borrow() {
                return;
            }
            let bot_new =
                sync_client_channels(&bot_client, "__bot__", true, &cache_path, 300, &shutdown)
                    .await;
            let mut user_new = 0usize;
            if let Ok(aliases) = vault.list_aliases() {
                for (alias, _) in aliases {
                    if *shutdown.borrow() {
                        return;
                    }
                    if let Ok(tok) = vault.get_token(&alias)
                        && let Ok(cli) = DiscordClient::new(tok, RateLimitPreference::RespectAll)
                    {
                        user_new +=
                            sync_client_channels(&cli, &alias, false, &cache_path, 200, &shutdown)
                                .await;
                    }
                }
            }
            if bot_new > 0 || user_new > 0 {
                log_info!(
                    "Active indexer cycle complete: bot_new={bot_new} scraper_new={user_new}"
                );
            }
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(600)) => {}
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        return;
                    }
                }
            }
        }
    })
}

pub async fn start_bot_daemon(
    cfg: BotConfig,
    vault_path: PathBuf,
    cache_path: PathBuf,
) -> Result<()> {
    let owners = cfg.owner_set();
    if owners.is_empty() {
        return Err(DceError::InvalidInput(
            "BOT_OWNER_IDS must contain at least one Discord user ID.".into(),
        ));
    }

    let mcp_spec = build_default_mcp_spec(&vault_path, &cache_path)?;
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/tmp"));
    let profile = AcpProfile::resolve(
        cfg.ai_backend,
        cfg.ai_bin.as_deref(),
        mcp_spec.clone(),
        cwd,
        cfg.ai_timeout_secs,
    )?;
    log_info!(
        "Native ACP orchestrator ready backend={:?} argv={:?}",
        profile.backend,
        profile.argv
    );

    let acp = Arc::new(AcpClient::new(profile));
    let bot_client = DiscordClient::new(cfg.bot_token.clone(), RateLimitPreference::RespectAll)?;
    let gateway_url = bot_client.get_gateway_url().await?;
    let vault = Arc::new(AccountVault::open(vault_path, None)?);
    let control_guilds = cfg.control_guild_set();
    let runtime = Arc::new(BotRuntime::new(
        bot_client.clone(),
        owners,
        control_guilds,
        Arc::clone(&vault),
        mcp_spec,
        acp,
        cfg.session_ttl_secs,
        cfg.ai_timeout_secs,
    ));

    let (tx, mut rx) = mpsc::channel::<GatewayEvent>(256);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let (ingest_tx, ingest_rx) = mpsc::channel::<IngestEvent>(2048);
    let ingest_handle = spawn_realtime_ingest_worker(cache_path.clone(), ingest_rx);
    let indexer_handle = spawn_active_background_indexer(
        bot_client,
        vault,
        cache_path,
        shutdown_rx.clone(),
    );

    let gw_token = cfg.bot_token.clone();
    let gw_handle = tokio::spawn(async move {
        if let Err(e) = run_gateway_loop(gateway_url, gw_token, tx, shutdown_rx).await {
            log_error!("Gateway terminated: {e}");
        }
    });

    let mut bot_user_id = Snowflake::ZERO;
    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);
    let mut sigterm =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;

    loop {
        tokio::select! {
            _ = &mut ctrl_c => {
                log_info!("Received SIGINT, shutting down bot");
                let _ = shutdown_tx.send(true);
                break;
            }
            _ = sigterm.recv() => {
                log_info!("Received SIGTERM, shutting down bot");
                let _ = shutdown_tx.send(true);
                break;
            }
            ev = rx.recv() => {
                let Some(event) = ev else {
                    log_warn!("Gateway event channel closed");
                    break;
                };
                match event {
                    GatewayEvent::Ready { bot_user_id: id, .. } => {
                        bot_user_id = id;
                    }
                    GatewayEvent::GuildCreate { guild, channels } => {
                        let _ = ingest_tx.try_send(IngestEvent::GuildDirectory { guild, channels });
                    }
                    GatewayEvent::MessageCreate { channel_id, guild_id, message } => {
                        let _ = ingest_tx.try_send(IngestEvent::LiveMessage {
                            guild_id: guild_id.unwrap_or(Snowflake::ZERO),
                            channel_id,
                            message: message.clone(),
                        });
                        if bot_user_id != Snowflake::ZERO {
                            runtime.handle_incoming_message(bot_user_id, channel_id, guild_id, *message).await;
                        }
                    }
                }
            }
        }
    }

    drop(ingest_tx);
    runtime.shutdown().await;
    let _ = gw_handle.await;
    let _ = indexer_handle.await;
    let _ = ingest_handle.await;
    Ok(())
}

pub fn thinking_frame(step: usize) -> &'static str {
    const FRAMES: [&str; 3] = ["Thinking...", "Thinking..", "Thinking."];
    FRAMES[step % FRAMES.len()]
}

pub fn generate_systemd_unit(
    binary_path: &Path,
    ai_backend: AcpBackend,
    ai_bin: Option<&Path>,
) -> String {
    let ai_arg = match ai_backend {
        AcpBackend::Auto => "auto",
        AcpBackend::Agy => "agy",
        AcpBackend::Claude => "claude",
    };
    let extra_bin = ai_bin
        .map(|p| format!(" --ai-bin {}", p.display()))
        .unwrap_or_default();
    let bin_dir = binary_path
        .parent()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "/usr/local/bin".to_string());
    format!(
        "[Unit]\nDescription=DCE Always-On ACP AI Discord Archive Bot\nAfter=network-online.target\nWants=network-online.target\n\n[Service]\nType=simple\nEnvironment=PATH={bin_dir}:/usr/local/bin:/usr/bin:/bin\nEnvironment=RUST_LOG=info\nExecStart={} bot start --ai {ai_arg}{extra_bin}\nRestart=on-failure\nRestartSec=5\nMemoryMax=512M\n\n[Install]\nWantedBy=default.target\n",
        binary_path.display()
    )
}

pub fn install_systemd_service(
    binary_path: &Path,
    ai_backend: AcpBackend,
    ai_bin: Option<&Path>,
) -> Result<PathBuf> {
    let unit_dir = xdg_config_dir().join("systemd").join("user");
    fs::create_dir_all(&unit_dir)?;
    let unit_path = unit_dir.join("dce-bot.service");
    let content = generate_systemd_unit(binary_path, ai_backend, ai_bin);
    fs::write(&unit_path, content)?;
    Ok(unit_path)
}
