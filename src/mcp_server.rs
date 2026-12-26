use std::path::PathBuf;
use std::sync::Arc;

use futures_util::stream::{self, StreamExt};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::bot::BotConfig;
use crate::cache::LocalCache;
use crate::discord::DiscordClient;
use crate::error::{DceError, Result};
use crate::export::{ExportFormat, ExportRequest, export_channel};
use crate::filter::MessageFilter;
use crate::models::{Channel, Message, RateLimitPreference, ThreadInclusionMode};
use crate::partition::PartitionLimit;
use crate::snowflake::Snowflake;
use crate::time::Timestamp;
use crate::vault::AccountVault;

#[derive(Debug, Clone)]
pub struct McpServerConfig {
    pub vault_path: PathBuf,
    pub cache_path: PathBuf,
    pub vault_secret: Option<String>,
    pub api_base_override: Option<String>,
    pub export_dir: PathBuf,
    pub bot_config_path: Option<PathBuf>,
}

impl McpServerConfig {
    pub fn default_config() -> Self {
        Self {
            vault_path: AccountVault::default_path(),
            cache_path: LocalCache::default_path(),
            vault_secret: None,
            api_base_override: None,
            export_dir: std::env::temp_dir().join("dce-mcp-exports"),
            bot_config_path: Some(BotConfig::default_path()),
        }
    }
}

pub async fn run_mcp_stdio_server(cfg: McpServerConfig) -> Result<()> {
    let vault = Arc::new(AccountVault::open(cfg.vault_path.clone(), cfg.vault_secret.clone())?);
    let stdin = tokio::io::stdin();
    let mut stdout = tokio::io::stdout();
    let mut reader = BufReader::new(stdin).lines();

    while let Some(line) = reader.next_line().await? {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let req: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                let err = json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": { "code": -32700, "message": format!("Parse error: {e}") }
                });
                write_json_line(&mut stdout, &err).await?;
                continue;
            }
        };

        let id = req.get("id").cloned();
        let method = req.get("method").and_then(Value::as_str).unwrap_or("");
        let params = req.get("params").cloned().unwrap_or(Value::Null);

        let Some(req_id) = id else {
            continue;
        };

        let response = match method {
            "initialize" => json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "protocolVersion": "2024-11-05",
                    "capabilities": { "tools": {} },
                    "serverInfo": {
                        "name": "dce-discord",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                }
            }),
            "ping" => json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {}
            }),
            "tools/list" => json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": { "tools": tool_definitions() }
            }),
            "tools/call" => {
                let name = params.get("name").and_then(Value::as_str).unwrap_or("");
                let args = params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                match dispatch_tool(&cfg, &vault, name, &args).await {
                    Ok(payload) => json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": {
                            "content": [{
                                "type": "text",
                                "text": format_mcp_output(name, &payload)
                            }],
                            "isError": false
                        }
                    }),
                    Err(err) => json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": {
                            "content": [{
                                "type": "text",
                                "text": format!("Error: {err}")
                            }],
                            "isError": true
                        }
                    }),
                }
            }
            _ => json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "error": { "code": -32601, "message": format!("Method not found: {method}") }
            }),
        };

        write_json_line(&mut stdout, &response).await?;
    }

    Ok(())
}

async fn write_json_line(stdout: &mut tokio::io::Stdout, value: &Value) -> Result<()> {
    let mut line = serde_json::to_string(value)?;
    line.push('\n');
    stdout.write_all(line.as_bytes()).await?;
    stdout.flush().await?;
    Ok(())
}

pub fn tool_definitions() -> Value {
    json!([
        {
            "name": "vault_list_accounts",
            "description": "List registered encrypted Discord data-plane account aliases and which alias is default. Never returns raw tokens.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "discord_list_servers",
            "description": "List all Discord servers accessible by a vault account (uses default account if omitted).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "account": { "type": "string", "description": "Optional vault account alias" }
                }
            }
        },
        {
            "name": "discord_list_guilds",
            "description": "Alias for discord_list_servers: list all Discord servers accessible by a vault account.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "account": { "type": "string", "description": "Optional vault account alias" }
                }
            }
        },
        {
            "name": "discord_list_channels",
            "description": "List channels (and optionally active/archived threads) inside a Discord server via vault account.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "guild_id": { "type": "string", "description": "Discord server/guild ID" },
                    "channel_id": { "type": "string", "description": "Optional single parent channel/forum ID" },
                    "account": { "type": "string", "description": "Optional vault account alias" },
                    "include_threads": { "type": "string", "enum": ["none", "active", "all"] },
                    "after": { "type": "string", "description": "Optional lookback ('24h', '7d', ISO date, or snowflake)" }
                },
                "required": ["guild_id"]
            }
        },
        {
            "name": "discord_list_threads",
            "description": "List active and optionally archived threads/forum posts in a server or single parent channel via vault account.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "guild_id": { "type": "string", "description": "Discord server/guild ID" },
                    "channel_id": { "type": "string", "description": "Optional single parent channel/forum ID" },
                    "include_archived": { "type": "boolean", "description": "Include archived threads (default false)" },
                    "after": { "type": "string", "description": "Optional lookback ('24h', '7d', ISO date, or snowflake)" },
                    "account": { "type": "string", "description": "Optional vault account alias" }
                },
                "required": ["guild_id"]
            }
        },
        {
            "name": "discord_list_dms",
            "description": "List direct message channels accessible by a vault account.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "account": { "type": "string", "description": "Optional vault account alias" }
                }
            }
        },
        {
            "name": "discord_search_database",
            "description": "Instant (<1ms, zero network) SQLite FTS5 BM25 keyword search across all actively indexed servers and channels.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Search keywords or phrase" },
                    "guild_id": { "type": "string", "description": "Optional guild ID or partial server name" },
                    "channel_id": { "type": "string", "description": "Optional channel/thread ID or partial name" },
                    "author": { "type": "string", "description": "Optional author username or user ID" },
                    "account": { "type": "string", "description": "Optional vault account alias" },
                    "after": { "type": "string", "description": "Optional start bound ('24h', '7d', ISO date, or snowflake)" },
                    "before": { "type": "string", "description": "Optional end bound" },
                    "limit": { "type": "integer", "description": "Max hits (default 25, max 100)" }
                },
                "required": ["query"]
            }
        },
        {
            "name": "discord_read_timeline",
            "description": "Read chronological messages from any Discord channel, thread, forum post, or DM (pass channel_id OR guild+channel). Also caches fetched messages to local DB.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "channel_id": { "type": "string" },
                    "guild": { "type": "string", "description": "Optional server name or ID (used with channel)" },
                    "channel": { "type": "string", "description": "Optional channel name or partial name" },
                    "account": { "type": "string" },
                    "after": { "type": "string" },
                    "before": { "type": "string" },
                    "limit": { "type": "integer", "description": "Max messages (default 100, max 250)" }
                }
            }
        },
        {
            "name": "discord_read_messages",
            "description": "Alias for discord_read_timeline: read chronological recent messages from a channel, thread, or DM.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "channel_id": { "type": "string" },
                    "guild": { "type": "string" },
                    "channel": { "type": "string" },
                    "account": { "type": "string" },
                    "after": { "type": "string" },
                    "before": { "type": "string" },
                    "limit": { "type": "integer" }
                }
            }
        },
        {
            "name": "discord_read_context",
            "description": "Read surrounding conversation messages around a specific message_id (before & after) using live ?around= API with automatic local DB fallback.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "channel_id": { "type": "string", "description": "Discord channel or thread ID" },
                    "message_id": { "type": "string", "description": "Anchor message ID to read context around" },
                    "limit": { "type": "integer", "description": "Total context window size (default 20, max 100)" },
                    "source": { "type": "string", "enum": ["auto", "user", "bot", "db"], "description": "Token/source preference (default auto)" },
                    "account": { "type": "string" }
                },
                "required": ["channel_id", "message_id"]
            }
        },
        {
            "name": "discord_search_live",
            "description": "Live single-channel scraper search using vault account (one channel at a time, only readable channels). Caches scanned messages into SQLite FTS5.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Search keywords or filter expression" },
                    "channel_id": { "type": "string", "description": "Single channel/thread/DM ID" },
                    "guild": { "type": "string", "description": "Optional server name/ID (used with channel)" },
                    "channel": { "type": "string", "description": "Optional channel name (used with guild)" },
                    "after": { "type": "string" },
                    "before": { "type": "string" },
                    "scan_limit": { "type": "integer", "description": "Max recent live messages to scan in this channel (default 500, max 2000)" },
                    "limit": { "type": "integer", "description": "Max matching hits to return (default 25, max 100)" },
                    "account": { "type": "string" }
                },
                "required": ["query"]
            }
        },
        {
            "name": "discord_bot_list_channels",
            "description": "List servers and readable channels accessible by the Scout bot token (bot-plane). Omit guild_id to list all bot servers and channels.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "guild_id": { "type": "string", "description": "Optional specific guild ID" }
                }
            }
        },
        {
            "name": "discord_bot_list_threads_live",
            "description": "List live active (and optionally archived) threads readable by the Scout bot token.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "guild_id": { "type": "string", "description": "Discord server/guild ID" },
                    "channel_id": { "type": "string", "description": "Optional parent channel/forum ID" },
                    "include_archived": { "type": "boolean", "description": "Include archived threads (default false)" },
                    "after": { "type": "string" }
                },
                "required": ["guild_id"]
            }
        },
        {
            "name": "discord_bot_search_database",
            "description": "Instant (<1ms, zero network) SQLite FTS5 search over the local bot-side copy populated live from Gateway MESSAGE_CREATE + Scout bot backfill.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Search keywords or phrase" },
                    "guild_id": { "type": "string" },
                    "channel_id": { "type": "string" },
                    "author": { "type": "string" },
                    "after": { "type": "string" },
                    "before": { "type": "string" },
                    "limit": { "type": "integer", "description": "Max hits (default 25, max 100)" }
                },
                "required": ["query"]
            }
        },
        {
            "name": "discord_bot_search_live",
            "description": "Live single-channel search via Scout bot token (one channel at a time, only channels the bot can read). Caches scanned messages into bot-side SQLite copy.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Search keywords or filter expression" },
                    "channel_id": { "type": "string", "description": "Single channel or thread ID readable by the Scout bot" },
                    "after": { "type": "string" },
                    "before": { "type": "string" },
                    "scan_limit": { "type": "integer", "description": "Max recent live messages to scan (default 500, max 2000)" },
                    "limit": { "type": "integer", "description": "Max matching hits to return (default 25, max 100)" }
                },
                "required": ["query", "channel_id"]
            }
        },
        {
            "name": "discord_search_messages",
            "description": "Incremental REST sync + SQLite FTS5 search across servers/channels (prefer discord_search_database for instant local queries or discord_search_live for 1 channel).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string" },
                    "guild_id": { "type": "string" },
                    "channel_id": { "type": "string" },
                    "account": { "type": "string" },
                    "after": { "type": "string" },
                    "before": { "type": "string" },
                    "limit": { "type": "integer" }
                },
                "required": ["query"]
            }
        },
        {
            "name": "discord_export_channel",
            "description": "Export a Discord channel (and optional threads) to HtmlDark, HtmlLight, Json, Csv, or PlainText, returning local file paths.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "channel_id": { "type": "string" },
                    "account": { "type": "string" },
                    "format": { "type": "string", "enum": ["HtmlDark", "HtmlLight", "Json", "Csv", "PlainText"] },
                    "filter": { "type": "string" },
                    "after": { "type": "string" },
                    "before": { "type": "string" },
                    "include_threads": { "type": "string", "enum": ["none", "active", "all"] },
                    "media": { "type": "boolean" }
                },
                "required": ["channel_id"]
            }
        },
        {
            "name": "discord_export_guild",
            "description": "Export all accessible channels of a Discord server to HtmlDark, HtmlLight, Json, Csv, or PlainText, returning local file paths.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "guild_id": { "type": "string" },
                    "account": { "type": "string" },
                    "format": { "type": "string", "enum": ["HtmlDark", "HtmlLight", "Json", "Csv", "PlainText"] },
                    "filter": { "type": "string" },
                    "after": { "type": "string" },
                    "before": { "type": "string" },
                    "include_threads": { "type": "string", "enum": ["none", "active", "all"] },
                    "include_vc": { "type": "boolean" },
                    "media": { "type": "boolean" }
                },
                "required": ["guild_id"]
            }
        }
    ])
}

pub fn allowed_mcp_tool_names() -> &'static [&'static str] {
    &[
        "vault_list_accounts",
        "discord_list_servers",
        "discord_list_guilds",
        "discord_list_channels",
        "discord_list_threads",
        "discord_list_dms",
        "discord_search_database",
        "discord_read_timeline",
        "discord_read_messages",
        "discord_read_context",
        "discord_search_live",
        "discord_bot_list_channels",
        "discord_bot_list_threads_live",
        "discord_bot_search_database",
        "discord_bot_search_live",
        "discord_search_messages",
        "discord_export_channel",
        "discord_export_guild",
    ]
}

pub fn parse_time_or_snowflake(raw: &str) -> Option<Snowflake> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    let unit_mult = if let Some(num) = lower.strip_suffix('m') {
        num.trim().parse::<i64>().ok().map(|v| (v, 60i64))
    } else if let Some(num) = lower.strip_suffix('h') {
        num.trim().parse::<i64>().ok().map(|v| (v, 3_600i64))
    } else if let Some(num) = lower.strip_suffix('d') {
        num.trim().parse::<i64>().ok().map(|v| (v, 86_400i64))
    } else if let Some(num) = lower.strip_suffix('w') {
        num.trim().parse::<i64>().ok().map(|v| (v, 604_800i64))
    } else {
        None
    };
    if let Some((amount, secs_per_unit)) = unit_mult
        && amount > 0
    {
        let secs = amount.saturating_mul(secs_per_unit);
        return Some(Snowflake::from_timestamp(
            Timestamp::now().add_secs(-secs),
        ));
    }
    Snowflake::try_parse(trimmed)
}

fn client_for_alias(
    cfg: &McpServerConfig,
    vault: &AccountVault,
    alias: Option<&str>,
) -> Result<(String, DiscordClient)> {
    let resolved_alias = match alias.filter(|s| !s.trim().is_empty()) {
        Some(a) => a.to_string(),
        None => vault.get_default_alias()?.ok_or_else(|| {
            DceError::Vault(
                "No accounts registered in vault. Add one via `dce account add <alias>`.".into(),
            )
        })?,
    };
    let token = vault.get_token(&resolved_alias)?;
    let client = match &cfg.api_base_override {
        Some(base) => DiscordClient::with_base_url(base, token, RateLimitPreference::RespectAll)?,
        None => DiscordClient::new(token, RateLimitPreference::RespectAll)?,
    };
    Ok((resolved_alias, client))
}

fn bot_client_from_config(cfg: &McpServerConfig) -> Result<DiscordClient> {
    let token = if let Ok(env_tok) = std::env::var("BOT_TOKEN")
        && !env_tok.trim().is_empty()
    {
        env_tok.trim().to_string()
    } else if let Some(ref p) = cfg.bot_config_path
        && p.exists()
    {
        let bc = BotConfig::load(p)?;
        bc.bot_token.trim().to_string()
    } else {
        String::new()
    };
    if token.is_empty() {
        return Err(DceError::InvalidInput(
            "Bot token not configured. Run `dce bot init` or pass --bot-config / BOT_TOKEN."
                .into(),
        ));
    }
    match &cfg.api_base_override {
        Some(base) => DiscordClient::with_base_url(base, token, RateLimitPreference::RespectAll),
        None => DiscordClient::new(token, RateLimitPreference::RespectAll),
    }
}

fn serialize_message_compact(m: &Message) -> Value {
    let attachments: Vec<String> = m.attachments.iter().map(|a| a.file_name.clone()).collect();
    let embeds: Vec<String> = m
        .embeds
        .iter()
        .filter_map(|e| {
            e.title
                .clone()
                .or_else(|| e.description.clone().map(|d| d.chars().take(120).collect()))
        })
        .collect();
    json!({
        "id": m.id.to_string(),
        "author": m.author.full_name(),
        "timestamp": m.timestamp.format_md_hm_utc(),
        "content": m.content,
        "attachments": attachments,
        "embeds": embeds
    })
}

#[allow(clippy::too_many_arguments)]
async fn run_live_single_channel_search(
    cfg: &McpServerConfig,
    client: &DiscordClient,
    alias: &str,
    is_bot_copy: bool,
    ch: &Channel,
    query: &str,
    after: Option<Snowflake>,
    before: Option<Snowflake>,
    scan_limit: usize,
    hit_limit: usize,
) -> Result<Value> {
    let filter = MessageFilter::parse(query)?;
    let scanned = client
        .fetch_recent_messages(ch.id, after, before, scan_limit)
        .await?;
    let scanned_count = scanned.len();
    if let Some(max_id) = scanned.iter().map(|m| m.id).max() {
        let mut cache = LocalCache::open(&cfg.cache_path)?;
        let _ = cache.upsert_channel(alias, ch);
        let _ = cache.insert_messages_batch_with_flag(alias, ch.guild_id, ch.id, &scanned, is_bot_copy);
        let _ = cache.set_last_synced_id(alias, ch.id, max_id);
    }
    let jump_gid = if ch.guild_id == Snowflake::ZERO {
        "@me".to_string()
    } else {
        ch.guild_id.to_string()
    };
    let mut hits = Vec::new();
    for m in scanned.iter().rev() {
        if filter.is_match(m) {
            hits.push(json!({
                "guild_id": jump_gid,
                "guild_name": "",
                "channel_id": ch.id.to_string(),
                "channel_name": ch.hierarchical_name(),
                "message_id": m.id.to_string(),
                "author_name": m.author.full_name(),
                "timestamp": m.timestamp.format_md_hm_utc(),
                "content": m.content,
                "jump_url": format!("https://discord.com/channels/{jump_gid}/{}/{}", ch.id, m.id)
            }));
            if hits.len() >= hit_limit {
                break;
            }
        }
    }
    Ok(json!({
        "source": if is_bot_copy { "bot_live" } else { "user_live" },
        "account": alias,
        "query": query,
        "channel_id": ch.id.to_string(),
        "channel_name": ch.hierarchical_name(),
        "scanned": scanned_count,
        "hits": hits
    }))
}

pub async fn dispatch_tool(
    cfg: &McpServerConfig,
    vault: &AccountVault,
    name: &str,
    args: &Value,
) -> Result<Value> {
    match name {
        "vault_list_accounts" => {
            let def = vault.get_default_alias()?;
            let accounts: Vec<Value> = vault
                .list_aliases()?
                .into_iter()
                .map(|(alias, added_at)| {
                    json!({
                        "alias": alias,
                        "is_default": def.as_deref() == Some(alias.as_str()),
                        "added_at": added_at
                    })
                })
                .collect();
            let cache = LocalCache::open(&cfg.cache_path)?;
            let (total_msgs, bot_msgs, total_chans) = cache.stats().unwrap_or((0, 0, 0));
            Ok(json!({
                "accounts": accounts,
                "db_stats": {
                    "indexed_messages": total_msgs,
                    "bot_copy_messages": bot_msgs,
                    "indexed_channels": total_chans
                }
            }))
        }
        "discord_list_servers" | "discord_list_guilds" => {
            let requested = args.get("account").and_then(Value::as_str);
            let (alias, client) = client_for_alias(cfg, vault, requested)?;
            let guilds = client.get_user_guilds().await?;
            let cache = LocalCache::open(&cfg.cache_path)?;
            let mut items = Vec::with_capacity(guilds.len());
            for g in &guilds {
                let _ = cache.upsert_guild(&alias, g);
                items.push(json!({ "id": g.id.to_string(), "name": g.name }));
            }
            Ok(json!({ "account": alias, "guilds": items }))
        }
        "discord_list_channels" => {
            let guild_id: Snowflake = args
                .get("guild_id")
                .and_then(Value::as_str)
                .ok_or_else(|| DceError::InvalidInput("Missing guild_id".into()))?
                .parse()?;
            let channel_filter = args
                .get("channel_id")
                .and_then(Value::as_str)
                .and_then(|s| s.trim().parse::<Snowflake>().ok());
            let requested = args.get("account").and_then(Value::as_str);
            let after = args
                .get("after")
                .and_then(Value::as_str)
                .and_then(parse_time_or_snowflake);
            let thread_mode = args
                .get("include_threads")
                .and_then(Value::as_str)
                .map(ThreadInclusionMode::parse_loose)
                .transpose()
                .map_err(DceError::InvalidInput)?
                .unwrap_or(ThreadInclusionMode::None);
            let (alias, client) = client_for_alias(cfg, vault, requested)?;
            let mut channels = client.get_guild_channels(guild_id).await?;
            if let Some(cid) = channel_filter {
                channels.retain(|c| c.id == cid);
            }
            if thread_mode != ThreadInclusionMode::None {
                let threads = client
                    .get_channel_threads_bounded(
                        &channels,
                        thread_mode == ThreadInclusionMode::All,
                        None,
                        after,
                        Some(4),
                    )
                    .await?;
                channels.extend(threads);
            }
            let cache = LocalCache::open(&cfg.cache_path)?;
            let mut items = Vec::new();
            for ch in channels.into_iter().filter(|c| !c.is_category()) {
                let _ = cache.upsert_channel(&alias, &ch);
                items.push(json!({
                    "id": ch.id.to_string(),
                    "name": ch.name,
                    "hierarchical_name": ch.hierarchical_name(),
                    "kind": ch.kind.display_name(),
                    "is_thread": ch.is_thread(),
                    "is_archived": ch.is_archived,
                    "last_message_id": ch.last_message_id.map(|s| s.to_string())
                }));
            }
            Ok(json!({ "account": alias, "guild_id": guild_id.to_string(), "channels": items }))
        }
        "discord_list_threads" => {
            let guild_id: Snowflake = args
                .get("guild_id")
                .and_then(Value::as_str)
                .ok_or_else(|| DceError::InvalidInput("Missing guild_id".into()))?
                .parse()?;
            let channel_filter = args
                .get("channel_id")
                .and_then(Value::as_str)
                .and_then(|s| s.trim().parse::<Snowflake>().ok());
            let include_archived = args
                .get("include_archived")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let after = args
                .get("after")
                .and_then(Value::as_str)
                .and_then(parse_time_or_snowflake);
            let requested = args.get("account").and_then(Value::as_str);
            let (alias, client) = client_for_alias(cfg, vault, requested)?;
            let mut parents = client.get_guild_channels(guild_id).await?;
            if let Some(cid) = channel_filter {
                parents.retain(|c| c.id == cid);
            }
            let threads = client
                .get_channel_threads_bounded(&parents, include_archived, None, after, Some(4))
                .await?;
            let cache = LocalCache::open(&cfg.cache_path)?;
            let mut items = Vec::with_capacity(threads.len());
            for th in threads {
                let _ = cache.upsert_channel(&alias, &th);
                items.push(json!({
                    "id": th.id.to_string(),
                    "name": th.name,
                    "hierarchical_name": th.hierarchical_name(),
                    "kind": th.kind.display_name(),
                    "is_thread": true,
                    "is_archived": th.is_archived,
                    "last_message_id": th.last_message_id.map(|s| s.to_string())
                }));
            }
            Ok(json!({ "account": alias, "guild_id": guild_id.to_string(), "channels": items }))
        }
        "discord_list_dms" => {
            let requested = args.get("account").and_then(Value::as_str);
            let (alias, client) = client_for_alias(cfg, vault, requested)?;
            let mut dms = client.get_guild_channels(Snowflake::ZERO).await?;
            dms.sort_by_key(|a| std::cmp::Reverse(a.last_message_id));
            let items: Vec<Value> = dms
                .into_iter()
                .map(|c| {
                    json!({
                        "id": c.id.to_string(),
                        "name": c.name,
                        "last_message_id": c.last_message_id.map(|s| s.to_string())
                    })
                })
                .collect();
            Ok(json!({ "account": alias, "dms": items }))
        }
        "discord_search_database" => {
            let query = args
                .get("query")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| DceError::InvalidInput("Missing non-empty query".into()))?;
            let guild_filter = args
                .get("guild_id")
                .or_else(|| args.get("guild"))
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty());
            let channel_filter = args
                .get("channel_id")
                .or_else(|| args.get("channel"))
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty());
            let author_filter = args
                .get("author")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty());
            let account_filter = args
                .get("account")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty());
            let after = args
                .get("after")
                .and_then(Value::as_str)
                .and_then(parse_time_or_snowflake);
            let before = args
                .get("before")
                .and_then(Value::as_str)
                .and_then(parse_time_or_snowflake);
            let limit = args
                .get("limit")
                .and_then(Value::as_u64)
                .map(|v| (v as usize).clamp(1, 100))
                .unwrap_or(25);

            let cache = LocalCache::open(&cfg.cache_path)?;
            let hits = cache.search_fts_filtered(
                query,
                account_filter,
                false,
                guild_filter,
                channel_filter,
                author_filter,
                after,
                before,
                limit,
            )?;
            let (total_msgs, _, _) = cache.stats().unwrap_or((0, 0, 0));
            Ok(json!({
                "source": "database",
                "query": query,
                "indexed_total": total_msgs,
                "hits": hits
            }))
        }
        "discord_bot_search_database" => {
            let query = args
                .get("query")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| DceError::InvalidInput("Missing non-empty query".into()))?;
            let guild_filter = args
                .get("guild_id")
                .or_else(|| args.get("guild"))
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty());
            let channel_filter = args
                .get("channel_id")
                .or_else(|| args.get("channel"))
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty());
            let author_filter = args
                .get("author")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty());
            let after = args
                .get("after")
                .and_then(Value::as_str)
                .and_then(parse_time_or_snowflake);
            let before = args
                .get("before")
                .and_then(Value::as_str)
                .and_then(parse_time_or_snowflake);
            let limit = args
                .get("limit")
                .and_then(Value::as_u64)
                .map(|v| (v as usize).clamp(1, 100))
                .unwrap_or(25);

            let cache = LocalCache::open(&cfg.cache_path)?;
            let hits = cache.search_fts_filtered(
                query,
                None,
                true,
                guild_filter,
                channel_filter,
                author_filter,
                after,
                before,
                limit,
            )?;
            let (_, bot_msgs, _) = cache.stats().unwrap_or((0, 0, 0));
            Ok(json!({
                "source": "bot_database",
                "query": query,
                "indexed_total": bot_msgs,
                "hits": hits
            }))
        }
        "discord_read_timeline" | "discord_read_messages" => {
            let requested = args.get("account").and_then(Value::as_str);
            let after = args
                .get("after")
                .and_then(Value::as_str)
                .and_then(parse_time_or_snowflake);
            let before = args
                .get("before")
                .and_then(Value::as_str)
                .and_then(parse_time_or_snowflake);
            let limit = args
                .get("limit")
                .and_then(Value::as_u64)
                .map(|v| (v as usize).clamp(1, 250))
                .unwrap_or(100);
            let (alias, client) = client_for_alias(cfg, vault, requested)?;

            let ch = if let Some(cid_str) = args
                .get("channel_id")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            {
                let channel_id: Snowflake = cid_str.parse()?;
                client.get_channel(channel_id).await?
            } else {
                let guild_q = args
                    .get("guild")
                    .or_else(|| args.get("guild_id"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| {
                        DceError::InvalidInput(
                            "Provide either channel_id or guild + channel.".into(),
                        )
                    })?;
                let chan_q = args
                    .get("channel")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| {
                        DceError::InvalidInput("Missing channel name alongside guild.".into())
                    })?;
                resolve_channel_by_guild_and_name(&client, guild_q, chan_q).await?
            };

            let msgs = client
                .fetch_recent_messages(ch.id, after, before, limit)
                .await?;
            if let Some(max_id) = msgs.iter().map(|m| m.id).max() {
                let mut cache = LocalCache::open(&cfg.cache_path)?;
                let _ = cache.upsert_channel(&alias, &ch);
                let _ = cache.insert_messages_batch(&alias, ch.guild_id, ch.id, &msgs);
                let _ = cache.set_last_synced_id(&alias, ch.id, max_id);
            }
            let jump_gid = if ch.guild_id == Snowflake::ZERO {
                "@me".to_string()
            } else {
                ch.guild_id.to_string()
            };
            let items: Vec<Value> = msgs.iter().map(serialize_message_compact).collect();
            Ok(json!({
                "account": alias,
                "guild_id": jump_gid,
                "channel_id": ch.id.to_string(),
                "channel_name": ch.hierarchical_name(),
                "is_thread": ch.is_thread(),
                "message_count": items.len(),
                "messages": items
            }))
        }
        "discord_read_context" => {
            let channel_id: Snowflake = args
                .get("channel_id")
                .and_then(Value::as_str)
                .ok_or_else(|| DceError::InvalidInput("Missing channel_id".into()))?
                .parse()?;
            let message_id: Snowflake = args
                .get("message_id")
                .and_then(Value::as_str)
                .ok_or_else(|| DceError::InvalidInput("Missing message_id".into()))?
                .parse()?;
            let limit = args
                .get("limit")
                .and_then(Value::as_u64)
                .map(|v| (v as usize).clamp(3, 100))
                .unwrap_or(20);
            let source = args
                .get("source")
                .and_then(Value::as_str)
                .unwrap_or("auto")
                .to_ascii_lowercase();
            let requested = args.get("account").and_then(Value::as_str);

            if source != "db" {
                let try_user = source == "user" || source == "auto";
                let try_bot = source == "bot" || source == "auto";

                if try_user
                    && let Ok((alias, client)) = client_for_alias(cfg, vault, requested)
                    && let Ok(msgs) = client.fetch_messages_around(channel_id, message_id, limit).await
                    && !msgs.is_empty()
                {
                    let ch = client.try_get_channel(channel_id).await.ok().flatten();
                    let gid = ch.as_ref().map(|c| c.guild_id).unwrap_or(Snowflake::ZERO);
                    let cname = ch
                        .as_ref()
                        .map(Channel::hierarchical_name)
                        .unwrap_or_else(|| channel_id.to_string());
                    let mut cache = LocalCache::open(&cfg.cache_path)?;
                    if let Some(ref c) = ch {
                        let _ = cache.upsert_channel(&alias, c);
                    }
                    let _ = cache.insert_messages_batch(&alias, gid, channel_id, &msgs);
                    let jump_gid = if gid == Snowflake::ZERO {
                        "@me".to_string()
                    } else {
                        gid.to_string()
                    };
                    let items: Vec<Value> = msgs.iter().map(serialize_message_compact).collect();
                    return Ok(json!({
                        "account": alias,
                        "guild_id": jump_gid,
                        "channel_id": channel_id.to_string(),
                        "channel_name": cname,
                        "anchor_message_id": message_id.to_string(),
                        "message_count": items.len(),
                        "messages": items
                    }));
                }

                if try_bot
                    && let Ok(bot_cli) = bot_client_from_config(cfg)
                    && let Ok(msgs) = bot_cli.fetch_messages_around(channel_id, message_id, limit).await
                    && !msgs.is_empty()
                {
                    let ch = bot_cli.try_get_channel(channel_id).await.ok().flatten();
                    let gid = ch.as_ref().map(|c| c.guild_id).unwrap_or(Snowflake::ZERO);
                    let cname = ch
                        .as_ref()
                        .map(Channel::hierarchical_name)
                        .unwrap_or_else(|| channel_id.to_string());
                    let mut cache = LocalCache::open(&cfg.cache_path)?;
                    if let Some(ref c) = ch {
                        let _ = cache.upsert_channel("__bot__", c);
                    }
                    let _ = cache.insert_messages_batch_with_flag("__bot__", gid, channel_id, &msgs, true);
                    let jump_gid = if gid == Snowflake::ZERO {
                        "@me".to_string()
                    } else {
                        gid.to_string()
                    };
                    let items: Vec<Value> = msgs.iter().map(serialize_message_compact).collect();
                    return Ok(json!({
                        "account": "__bot__",
                        "guild_id": jump_gid,
                        "channel_id": channel_id.to_string(),
                        "channel_name": cname,
                        "anchor_message_id": message_id.to_string(),
                        "message_count": items.len(),
                        "messages": items
                    }));
                }
            }

            let half = limit / 2;
            let cache = LocalCache::open(&cfg.cache_path)?;
            let local_hits = cache.read_context_local(channel_id, message_id, half, half)?;
            let jump_gid = local_hits
                .first()
                .map(|h| {
                    if h.guild_id == "0" {
                        "@me".to_string()
                    } else {
                        h.guild_id.clone()
                    }
                })
                .unwrap_or_else(|| "@me".to_string());
            let cname = local_hits
                .first()
                .map(|h| h.channel_name.clone())
                .unwrap_or_else(|| channel_id.to_string());
            let items: Vec<Value> = local_hits
                .into_iter()
                .map(|h| {
                    json!({
                        "id": h.message_id,
                        "author": h.author_name,
                        "timestamp": h.timestamp,
                        "content": h.content,
                        "attachments": [],
                        "embeds": []
                    })
                })
                .collect();
            Ok(json!({
                "account": "local_db",
                "guild_id": jump_gid,
                "channel_id": channel_id.to_string(),
                "channel_name": cname,
                "anchor_message_id": message_id.to_string(),
                "message_count": items.len(),
                "messages": items
            }))
        }
        "discord_search_live" => {
            let query = args
                .get("query")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| DceError::InvalidInput("Missing non-empty query".into()))?;
            let requested = args.get("account").and_then(Value::as_str);
            let after = args
                .get("after")
                .and_then(Value::as_str)
                .and_then(parse_time_or_snowflake);
            let before = args
                .get("before")
                .and_then(Value::as_str)
                .and_then(parse_time_or_snowflake);
            let scan_limit = args
                .get("scan_limit")
                .and_then(Value::as_u64)
                .map(|v| (v as usize).clamp(10, 2000))
                .unwrap_or(500);
            let limit = args
                .get("limit")
                .and_then(Value::as_u64)
                .map(|v| (v as usize).clamp(1, 100))
                .unwrap_or(25);

            let (alias, client) = client_for_alias(cfg, vault, requested)?;
            let ch = if let Some(cid_str) = args
                .get("channel_id")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            {
                let cid: Snowflake = cid_str.parse()?;
                client.get_channel(cid).await?
            } else {
                let guild_q = args
                    .get("guild")
                    .or_else(|| args.get("guild_id"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| {
                        DceError::InvalidInput("Provide either channel_id or guild + channel.".into())
                    })?;
                let chan_q = args
                    .get("channel")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| DceError::InvalidInput("Missing channel name.".into()))?;
                resolve_channel_by_guild_and_name(&client, guild_q, chan_q).await?
            };

            run_live_single_channel_search(
                cfg,
                &client,
                &alias,
                false,
                &ch,
                query,
                after,
                before,
                scan_limit,
                limit,
            )
            .await
        }
        "discord_bot_list_channels" => {
            let bot_cli = bot_client_from_config(cfg)?;
            let target_gid = args
                .get("guild_id")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(|s| s.parse::<Snowflake>())
                .transpose()?;
            let guilds = match target_gid {
                Some(gid) => vec![bot_cli.get_guild(gid).await?],
                None => bot_cli
                    .get_user_guilds()
                    .await?
                    .into_iter()
                    .filter(|g| g.id != Snowflake::ZERO)
                    .collect(),
            };
            let cache = LocalCache::open(&cfg.cache_path)?;
            let mut items = Vec::new();
            for g in guilds {
                let _ = cache.upsert_guild("__bot__", &g);
                let Ok(chans) = bot_cli.get_guild_channels(g.id).await else {
                    continue;
                };
                for ch in chans.into_iter().filter(|c| !c.is_category()) {
                    let _ = cache.upsert_channel("__bot__", &ch);
                    items.push(json!({
                        "guild_id": g.id.to_string(),
                        "guild_name": g.name,
                        "id": ch.id.to_string(),
                        "name": ch.name,
                        "hierarchical_name": format!("{} / {}", g.name, ch.hierarchical_name()),
                        "kind": ch.kind.display_name(),
                        "is_thread": ch.is_thread(),
                        "is_archived": ch.is_archived,
                        "last_message_id": ch.last_message_id.map(|s| s.to_string())
                    }));
                }
            }
            Ok(json!({
                "account": "__bot__",
                "guild_id": target_gid.map(|g| g.to_string()).unwrap_or_else(|| "all".to_string()),
                "channels": items
            }))
        }
        "discord_bot_list_threads_live" => {
            let guild_id: Snowflake = args
                .get("guild_id")
                .and_then(Value::as_str)
                .ok_or_else(|| DceError::InvalidInput("Missing guild_id".into()))?
                .parse()?;
            let channel_filter = args
                .get("channel_id")
                .and_then(Value::as_str)
                .and_then(|s| s.trim().parse::<Snowflake>().ok());
            let include_archived = args
                .get("include_archived")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let after = args
                .get("after")
                .and_then(Value::as_str)
                .and_then(parse_time_or_snowflake);
            let bot_cli = bot_client_from_config(cfg)?;
            let mut parents = bot_cli.get_guild_channels(guild_id).await?;
            if let Some(cid) = channel_filter {
                parents.retain(|c| c.id == cid);
            }
            let threads = bot_cli
                .get_channel_threads_bounded(&parents, include_archived, None, after, Some(4))
                .await?;
            let cache = LocalCache::open(&cfg.cache_path)?;
            let mut items = Vec::with_capacity(threads.len());
            for th in threads {
                let _ = cache.upsert_channel("__bot__", &th);
                items.push(json!({
                    "id": th.id.to_string(),
                    "name": th.name,
                    "hierarchical_name": th.hierarchical_name(),
                    "kind": th.kind.display_name(),
                    "is_thread": true,
                    "is_archived": th.is_archived,
                    "last_message_id": th.last_message_id.map(|s| s.to_string())
                }));
            }
            Ok(json!({ "account": "__bot__", "guild_id": guild_id.to_string(), "channels": items }))
        }
        "discord_bot_search_live" => {
            let query = args
                .get("query")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| DceError::InvalidInput("Missing non-empty query".into()))?;
            let channel_id: Snowflake = args
                .get("channel_id")
                .and_then(Value::as_str)
                .ok_or_else(|| DceError::InvalidInput("Missing channel_id".into()))?
                .parse()?;
            let after = args
                .get("after")
                .and_then(Value::as_str)
                .and_then(parse_time_or_snowflake);
            let before = args
                .get("before")
                .and_then(Value::as_str)
                .and_then(parse_time_or_snowflake);
            let scan_limit = args
                .get("scan_limit")
                .and_then(Value::as_u64)
                .map(|v| (v as usize).clamp(10, 2000))
                .unwrap_or(500);
            let limit = args
                .get("limit")
                .and_then(Value::as_u64)
                .map(|v| (v as usize).clamp(1, 100))
                .unwrap_or(25);

            let bot_cli = bot_client_from_config(cfg)?;
            let ch = bot_cli.get_channel(channel_id).await?;
            run_live_single_channel_search(
                cfg,
                &bot_cli,
                "__bot__",
                true,
                &ch,
                query,
                after,
                before,
                scan_limit,
                limit,
            )
            .await
        }
        "discord_search_messages" => {
            let query = args
                .get("query")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| DceError::InvalidInput("Missing non-empty query".into()))?;
            let guild_filter = args.get("guild_id").and_then(Value::as_str);
            let channel_filter = args.get("channel_id").and_then(Value::as_str);
            let account_arg = args.get("account").and_then(Value::as_str);
            let after = args
                .get("after")
                .and_then(Value::as_str)
                .and_then(parse_time_or_snowflake);
            let before = args
                .get("before")
                .and_then(Value::as_str)
                .and_then(parse_time_or_snowflake);
            let limit = args
                .get("limit")
                .and_then(Value::as_u64)
                .map(|v| (v as usize).clamp(1, 100))
                .unwrap_or(25);

            let aliases: Vec<String> = match account_arg.filter(|s| !s.trim().is_empty()) {
                Some(a) => vec![a.to_string()],
                None if guild_filter.is_none() => {
                    vault.list_aliases()?.into_iter().map(|(a, _)| a).collect()
                }
                None => match vault.get_default_alias()? {
                    Some(d) => vec![d],
                    None => Vec::new(),
                },
            };

            if aliases.is_empty() {
                return Err(DceError::Vault("No vault accounts registered.".into()));
            }

            let mut synced_new = 0usize;
            for alias in &aliases {
                let (_, client) = client_for_alias(cfg, vault, Some(alias))?;
                let mut targets: Vec<(Snowflake, Channel, Option<Snowflake>)> = Vec::new();
                if let Some(cf_id) = channel_filter.and_then(|s| s.trim().parse::<Snowflake>().ok())
                    && let Ok(direct_ch) = client.get_channel(cf_id).await
                {
                    let last_id = {
                        let cache = LocalCache::open(&cfg.cache_path)?;
                        cache.upsert_channel(alias, &direct_ch)?;
                        cache.get_last_synced_id(alias, direct_ch.id)?
                    };
                    targets.push((direct_ch.guild_id, direct_ch, last_id));
                } else {
                    let guilds = client.get_user_guilds().await?;
                    for g in guilds {
                        if let Some(gf) = guild_filter {
                            let q = gf.to_ascii_lowercase();
                            if !g.name.to_ascii_lowercase().contains(&q) && g.id.to_string() != gf {
                                continue;
                            }
                        }
                        {
                            let cache = LocalCache::open(&cfg.cache_path)?;
                            cache.upsert_guild(alias, &g)?;
                        }
                        let Ok(channels) = client.get_guild_channels(g.id).await else {
                            continue;
                        };
                        for ch in channels {
                            if ch.is_category() || ch.is_voice() || ch.is_forum() {
                                continue;
                            }
                            if let Some(cf) = channel_filter {
                                let q = cf.to_ascii_lowercase();
                                if !ch.name.to_ascii_lowercase().contains(&q)
                                    && ch.id.to_string() != cf
                                {
                                    continue;
                                }
                            }
                            let last_id = {
                                let cache = LocalCache::open(&cfg.cache_path)?;
                                cache.upsert_channel(alias, &ch)?;
                                cache.get_last_synced_id(alias, ch.id)?
                            };
                            targets.push((g.id, ch, last_id));
                        }
                    }
                }

                let fetched: Vec<(Snowflake, Snowflake, Vec<Message>)> = stream::iter(targets)
                    .map(|(gid, ch, last_id)| {
                        let fetch_cli = client.clone();
                        async move {
                            let sync_after = after.or(last_id);
                            let msgs = if sync_after.is_none() {
                                fetch_cli
                                    .fetch_recent_messages(ch.id, None, before, 300)
                                    .await
                                    .unwrap_or_default()
                            } else {
                                let (tx, mut rx) = tokio::sync::mpsc::channel(256);
                                let cli2 = fetch_cli.clone();
                                let cid = ch.id;
                                let task = tokio::spawn(async move {
                                    cli2.fetch_messages_streaming(
                                        cid, sync_after, before, false, tx,
                                    )
                                    .await
                                });
                                let mut collected = Vec::new();
                                while let Some(m) = rx.recv().await {
                                    collected.push(m);
                                }
                                let _ = task.await;
                                collected
                            };
                            (gid, ch.id, msgs)
                        }
                    })
                    .buffer_unordered(4)
                    .collect()
                    .await;

                let mut cache = LocalCache::open(&cfg.cache_path)?;
                for (gid, cid, msgs) in fetched {
                    if let Some(max_id) = msgs.iter().map(|m| m.id).max() {
                        synced_new += cache.insert_messages_batch(alias, gid, cid, &msgs)?;
                        cache.set_last_synced_id(alias, cid, max_id)?;
                    }
                }
            }

            let cache = LocalCache::open(&cfg.cache_path)?;
            let hits = cache.search_fts(query, guild_filter, channel_filter, limit)?;
            Ok(json!({
                "query": query,
                "synced_new_messages": synced_new,
                "hits": hits
            }))
        }
        "discord_export_channel" => {
            let channel_id: Snowflake = args
                .get("channel_id")
                .and_then(Value::as_str)
                .ok_or_else(|| DceError::InvalidInput("Missing channel_id".into()))?
                .parse()?;
            let requested = args.get("account").and_then(Value::as_str);
            let format = args
                .get("format")
                .and_then(Value::as_str)
                .map(|s| s.parse::<ExportFormat>())
                .transpose()?
                .unwrap_or(ExportFormat::HtmlDark);
            let filter = args
                .get("filter")
                .and_then(Value::as_str)
                .map(MessageFilter::parse)
                .transpose()?
                .unwrap_or_default();
            let after = args
                .get("after")
                .and_then(Value::as_str)
                .and_then(parse_time_or_snowflake);
            let before = args
                .get("before")
                .and_then(Value::as_str)
                .and_then(parse_time_or_snowflake);
            let thread_mode = args
                .get("include_threads")
                .and_then(Value::as_str)
                .map(ThreadInclusionMode::parse_loose)
                .transpose()
                .map_err(DceError::InvalidInput)?
                .unwrap_or(ThreadInclusionMode::None);
            let media = args.get("media").and_then(Value::as_bool).unwrap_or(false);

            let (alias, client) = client_for_alias(cfg, vault, requested)?;
            let ch = client.get_channel(channel_id).await?;
            let mut targets = vec![ch];
            if thread_mode != ThreadInclusionMode::None {
                let threads = client
                    .get_channel_threads(
                        &targets,
                        thread_mode == ThreadInclusionMode::All,
                        before,
                        after,
                    )
                    .await?;
                targets.extend(threads);
                targets.retain(|c| !c.is_forum());
            }

            let out_dir = cfg.export_dir.join(format!(
                "ch-{}-{}",
                channel_id,
                Timestamp::now().timestamp_millis()
            ));
            std::fs::create_dir_all(&out_dir)?;

            let mut total_msgs = 0u64;
            let mut files = Vec::new();
            for t in targets {
                let guild = client.get_guild(t.guild_id).await?;
                let req = ExportRequest::new(
                    guild,
                    t,
                    &format!("{}/", out_dir.display()),
                    None,
                    format,
                    after,
                    before,
                    PartitionLimit::FileSizeBytes(7_500_000),
                    filter.clone(),
                    false,
                    true,
                    media,
                    media,
                    None,
                    true,
                );
                match export_channel(&client, req).await {
                    Ok((n, paths)) => {
                        total_msgs += n;
                        for p in paths {
                            files.push(p.to_string_lossy().into_owned());
                        }
                    }
                    Err(DceError::ChannelEmpty(_)) => {}
                    Err(e) => return Err(e),
                }
            }
            Ok(json!({
                "account": alias,
                "exported_messages": total_msgs,
                "dce_exported_files": files
            }))
        }
        "discord_export_guild" => {
            let guild_id: Snowflake = args
                .get("guild_id")
                .and_then(Value::as_str)
                .ok_or_else(|| DceError::InvalidInput("Missing guild_id".into()))?
                .parse()?;
            let requested = args.get("account").and_then(Value::as_str);
            let format = args
                .get("format")
                .and_then(Value::as_str)
                .map(|s| s.parse::<ExportFormat>())
                .transpose()?
                .unwrap_or(ExportFormat::HtmlDark);
            let filter = args
                .get("filter")
                .and_then(Value::as_str)
                .map(MessageFilter::parse)
                .transpose()?
                .unwrap_or_default();
            let after = args
                .get("after")
                .and_then(Value::as_str)
                .and_then(parse_time_or_snowflake);
            let before = args
                .get("before")
                .and_then(Value::as_str)
                .and_then(parse_time_or_snowflake);
            let thread_mode = args
                .get("include_threads")
                .and_then(Value::as_str)
                .map(ThreadInclusionMode::parse_loose)
                .transpose()
                .map_err(DceError::InvalidInput)?
                .unwrap_or(ThreadInclusionMode::None);
            let include_vc = args
                .get("include_vc")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let media = args.get("media").and_then(Value::as_bool).unwrap_or(false);

            let (alias, client) = client_for_alias(cfg, vault, requested)?;
            let guild = client.get_guild(guild_id).await?;
            let all_ch = client.get_guild_channels(guild_id).await?;
            let mut targets: Vec<Channel> = all_ch
                .iter()
                .filter(|c| !c.is_category() && (include_vc || !c.is_voice()))
                .cloned()
                .collect();
            if thread_mode != ThreadInclusionMode::None {
                let threads = client
                    .get_channel_threads(
                        &targets,
                        thread_mode == ThreadInclusionMode::All,
                        before,
                        after,
                    )
                    .await?;
                targets.extend(threads);
            }
            targets.retain(|c| !c.is_forum());

            let out_dir = cfg.export_dir.join(format!(
                "guild-{}-{}",
                guild_id,
                Timestamp::now().timestamp_millis()
            ));
            std::fs::create_dir_all(&out_dir)?;

            let mut total_msgs = 0u64;
            let mut channels_exported = 0usize;
            let mut files = Vec::new();
            for ch in targets {
                let req = ExportRequest::new(
                    guild.clone(),
                    ch,
                    &format!("{}/", out_dir.display()),
                    None,
                    format,
                    after,
                    before,
                    PartitionLimit::FileSizeBytes(7_500_000),
                    filter.clone(),
                    false,
                    true,
                    media,
                    media,
                    None,
                    true,
                );
                match export_channel(&client, req).await {
                    Ok((n, paths)) => {
                        total_msgs += n;
                        channels_exported += 1;
                        for p in paths {
                            files.push(p.to_string_lossy().into_owned());
                        }
                    }
                    Err(DceError::ChannelEmpty(_)) => {}
                    Err(e) if !e.is_fatal() => {}
                    Err(e) => return Err(e),
                }
            }
            Ok(json!({
                "account": alias,
                "guild": guild.name,
                "channels_exported": channels_exported,
                "exported_messages": total_msgs,
                "dce_exported_files": files
            }))
        }
        other => Err(DceError::InvalidInput(format!("Unknown MCP tool '{other}'"))),
    }
}

fn normalize_name(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if ch.is_alphanumeric() {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
        }
    }
    out
}

async fn resolve_channel_by_guild_and_name(
    client: &DiscordClient,
    guild_query: &str,
    channel_query: &str,
) -> Result<Channel> {
    let guild_id = if let Ok(id) = guild_query.trim().parse::<Snowflake>() {
        id
    } else {
        let guilds = client.get_user_guilds().await?;
        let gq_low = guild_query.trim().to_ascii_lowercase();
        let gq_norm = normalize_name(guild_query);
        let matched = guilds
            .iter()
            .find(|g| g.name.eq_ignore_ascii_case(guild_query.trim()))
            .or_else(|| {
                guilds
                    .iter()
                    .find(|g| g.name.to_ascii_lowercase().contains(&gq_low))
            })
            .or_else(|| {
                guilds
                    .iter()
                    .find(|g| !gq_norm.is_empty() && normalize_name(&g.name).contains(&gq_norm))
            })
            .ok_or_else(|| {
                DceError::InvalidInput(format!("Guild matching '{guild_query}' not found."))
            })?;
        matched.id
    };

    let channels = client.get_guild_channels(guild_id).await?;
    let cq_raw = channel_query.trim().trim_start_matches('#');
    if let Ok(cid) = cq_raw.parse::<Snowflake>()
        && let Some(c) = channels.iter().find(|c| c.id == cid)
    {
        return Ok(c.clone());
    }
    let cq_low = cq_raw.to_ascii_lowercase();
    let cq_norm = normalize_name(cq_raw);

    let candidates: Vec<&Channel> = channels
        .iter()
        .filter(|c| !c.is_category() && !c.is_voice() && !c.is_forum())
        .collect();

    if let Some(ch) = candidates
        .iter()
        .find(|c| c.name.eq_ignore_ascii_case(cq_raw))
        .or_else(|| {
            candidates
                .iter()
                .find(|c| !cq_norm.is_empty() && normalize_name(&c.name) == cq_norm)
        })
        .or_else(|| {
            candidates
                .iter()
                .find(|c| c.name.to_ascii_lowercase().contains(&cq_low))
        })
        .or_else(|| {
            candidates
                .iter()
                .find(|c| !cq_norm.is_empty() && normalize_name(&c.name).contains(&cq_norm))
        })
    {
        return Ok((*ch).clone());
    }

    let threads = client
        .get_channel_threads_bounded(&channels, false, None, None, Some(2))
        .await
        .unwrap_or_default();
    if let Some(th) = threads
        .iter()
        .find(|t| t.name.to_ascii_lowercase().contains(&cq_low))
        .or_else(|| {
            threads
                .iter()
                .find(|t| !cq_norm.is_empty() && normalize_name(&t.name).contains(&cq_norm))
        })
    {
        return Ok(th.clone());
    }

    Err(DceError::InvalidInput(format!(
        "Channel matching '{channel_query}' not found in guild {guild_id}."
    )))
}

fn collapse_ws_truncate(text: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut prev_ws = false;
    let mut count = 0usize;
    for ch in text.chars() {
        if ch.is_whitespace() {
            if !prev_ws && !out.is_empty() {
                out.push(' ');
                count += 1;
                prev_ws = true;
            }
        } else {
            out.push(ch);
            count += 1;
            prev_ws = false;
        }
        if count >= max_chars {
            out.push_str("...");
            break;
        }
    }
    out.trim().to_string()
}

pub fn format_mcp_output(name: &str, payload: &Value) -> String {
    match name {
        "discord_list_servers" | "discord_list_guilds" => {
            let acc = payload
                .get("account")
                .and_then(Value::as_str)
                .unwrap_or("main");
            let guilds = payload
                .get("guilds")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let mut out = format!("account: {acc} | {} servers", guilds.len());
            for g in guilds {
                let id = g.get("id").and_then(Value::as_str).unwrap_or("");
                let gname = g.get("name").and_then(Value::as_str).unwrap_or("");
                out.push_str(&format!("\n{id} | {gname}"));
            }
            out
        }
        "discord_list_channels"
        | "discord_list_threads"
        | "discord_bot_list_channels"
        | "discord_bot_list_threads_live" => {
            let acc = payload
                .get("account")
                .and_then(Value::as_str)
                .unwrap_or("main");
            let gid = payload
                .get("guild_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let chans = payload
                .get("channels")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let mut out = format!("account: {acc} | guild: {gid} | {} channels", chans.len());
            for ch in chans {
                let id = ch.get("id").and_then(Value::as_str).unwrap_or("");
                let hname = ch
                    .get("hierarchical_name")
                    .or_else(|| ch.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let kind = ch.get("kind").and_then(Value::as_str).unwrap_or("");
                let is_thread = ch
                    .get("is_thread")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let is_archived = ch
                    .get("is_archived")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let mut line = format!("\n{id} | {hname} | {kind}");
                if is_thread {
                    line.push_str(if is_archived {
                        " | thread(archived)"
                    } else {
                        " | thread(active)"
                    });
                }
                if out.len() + line.len() > 7_400 {
                    out.push_str("\n[truncated]");
                    break;
                }
                out.push_str(&line);
            }
            out
        }
        "discord_read_timeline" | "discord_read_messages" | "discord_read_context" => {
            let acc = payload
                .get("account")
                .and_then(Value::as_str)
                .unwrap_or("main");
            let gid = payload
                .get("guild_id")
                .and_then(Value::as_str)
                .unwrap_or("@me");
            let cid = payload
                .get("channel_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let cname = payload
                .get("channel_name")
                .and_then(Value::as_str)
                .unwrap_or(cid);
            let anchor = payload.get("anchor_message_id").and_then(Value::as_str);
            let msgs = payload
                .get("messages")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let total = msgs.len();
            let mut lines_rev = Vec::new();
            let mut budget = 6_900usize;
            for m in msgs.iter().rev() {
                let id = m.get("id").and_then(Value::as_str).unwrap_or("");
                let author = m.get("author").and_then(Value::as_str).unwrap_or("?");
                let ts = m.get("timestamp").and_then(Value::as_str).unwrap_or("");
                let content = collapse_ws_truncate(
                    m.get("content").and_then(Value::as_str).unwrap_or(""),
                    200,
                );
                let atts: Vec<&str> = m
                    .get("attachments")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(Value::as_str).collect())
                    .unwrap_or_default();
                let embeds: Vec<String> = m
                    .get("embeds")
                    .and_then(Value::as_array)
                    .map(|e| {
                        e.iter()
                            .filter_map(Value::as_str)
                            .map(|s| collapse_ws_truncate(s, 80))
                            .collect()
                    })
                    .unwrap_or_default();
                let mark = if anchor == Some(id) { ">>> " } else { "" };
                let mut line = format!("{mark}[{ts}] {author} ({id}): {content}");
                if !atts.is_empty() {
                    line.push_str(&format!(" [att:{}]", atts.join(",")));
                }
                if !embeds.is_empty() {
                    line.push_str(&format!(" [embed:{}]", embeds.join(" | ")));
                }
                if line.len() + 1 > budget {
                    break;
                }
                budget -= line.len() + 1;
                lines_rev.push(line);
            }
            lines_rev.reverse();
            let shown = lines_rev.len();
            let mut out = format!(
                "account: {acc} | channel: {cname} ({cid}) | jump_base: https://discord.com/channels/{gid}/{cid}/ | showing {shown}/{total} msgs"
            );
            for line in lines_rev {
                out.push('\n');
                out.push_str(&line);
            }
            out
        }
        "discord_search_database"
        | "discord_bot_search_database"
        | "discord_search_live"
        | "discord_bot_search_live"
        | "discord_search_messages" => {
            let query = payload.get("query").and_then(Value::as_str).unwrap_or("");
            let source = payload
                .get("source")
                .and_then(Value::as_str)
                .unwrap_or("sync_search");
            let hits = payload
                .get("hits")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let extra = if let Some(n) = payload.get("indexed_total").and_then(Value::as_u64) {
                format!(" | indexed: {n}")
            } else if let Some(n) = payload.get("scanned").and_then(Value::as_u64) {
                format!(" | scanned_live: {n}")
            } else if let Some(n) = payload.get("synced_new_messages").and_then(Value::as_u64) {
                format!(" | synced_new: {n}")
            } else {
                String::new()
            };
            let mut out = format!("source: {source} | query: {query}{extra} | {} hits", hits.len());
            for h in hits {
                let gname = h.get("guild_name").and_then(Value::as_str).unwrap_or("");
                let cname = h.get("channel_name").and_then(Value::as_str).unwrap_or("");
                let author = h.get("author_name").and_then(Value::as_str).unwrap_or("");
                let ts = h.get("timestamp").and_then(Value::as_str).unwrap_or("");
                let content = collapse_ws_truncate(
                    h.get("content").and_then(Value::as_str).unwrap_or(""),
                    180,
                );
                let url = h.get("jump_url").and_then(Value::as_str).unwrap_or("");
                let loc = if gname.is_empty() {
                    cname.to_string()
                } else {
                    format!("{gname}/{cname}")
                };
                let line = format!("\n[{ts}] {loc} | {author}: {content} | {url}");
                if out.len() + line.len() > 7_400 {
                    out.push_str("\n[truncated]");
                    break;
                }
                out.push_str(&line);
            }
            out
        }
        _ => serde_json::to_string(payload).unwrap_or_else(|_| payload.to_string()),
    }
}
