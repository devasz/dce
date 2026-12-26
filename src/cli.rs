use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use futures_util::stream::{self, StreamExt};

use crate::acp::AcpBackend;
use crate::bot::{BotConfig, install_systemd_service, start_bot_daemon};
use crate::cache::LocalCache;
use crate::cli_parse::{AccountCommand, BotCommand, Command, DiscordArgs, ExportArgs};
use crate::discord::DiscordClient;
use crate::dump::DataDump;
use crate::error::{DceError, Result};
use crate::export::{ExportContext, ExportFormat, ExportRequest, MessageExporter, export_channel};
use crate::filter::MessageFilter;
use crate::log_warn;
use crate::markdown;
use crate::mcp_server::{McpServerConfig, run_mcp_stdio_server};
use crate::models::{Channel, Guild, Member, Message, RateLimitPreference, ThreadInclusionMode};
use crate::partition::PartitionLimit;
use crate::snowflake::Snowflake;
use crate::time::Timestamp;
use crate::vault::AccountVault;

pub enum RuntimeRequirement {
    Sync,
    CurrentThread,
    MultiThread(usize),
}

pub fn runtime_requirement(cmd: &Command) -> RuntimeRequirement {
    match cmd {
        Command::Guide
        | Command::Bench { .. }
        | Command::Account {
            action:
                AccountCommand::Add { .. }
                | AccountCommand::List
                | AccountCommand::SetDefault { .. }
                | AccountCommand::Remove { .. },
        }
        | Command::Bot {
            action: BotCommand::Init { .. } | BotCommand::InstallSystemd { .. },
        } => RuntimeRequirement::Sync,
        Command::Bot {
            action: BotCommand::Start { .. },
        } => RuntimeRequirement::MultiThread(4),
        Command::Export { export, .. }
        | Command::Exportguild { export, .. }
        | Command::Exportdm { export }
        | Command::Exportall { export, .. }
            if export.parallel > 1 =>
        {
            RuntimeRequirement::MultiThread(export.parallel.clamp(2, 4))
        }
        _ => RuntimeRequirement::CurrentThread,
    }
}

pub fn dispatch_sync(cmd: Command) -> Result<()> {
    match cmd {
        Command::Guide => {
            println!("DiscordChatExporter (Linux Native)");
            println!(
                "1. User token: DevTools -> Network -> Authorization header (use at your own risk)"
            );
            println!(
                "2. Bot token: Discord Developer Portal -> Bot -> Reset Token (enable MESSAGE_CONTENT intent)"
            );
            println!(
                "3. Channel/Guild IDs: Discord Settings -> Advanced -> Developer Mode -> Right-click Copy ID"
            );
            println!("4. Vault: dce account add main --token <TOKEN>");
            println!(
                "5. AI Bot: dce bot init --bot-token <BOT_TOKEN> --owners <YOUR_USER_ID> && dce bot start"
            );
            Ok(())
        }
        Command::Bench { count } => run_internal_benchmark(count),
        Command::Account { action } => {
            let vault = AccountVault::open(AccountVault::default_path(), None)?;
            match action {
                AccountCommand::Add { alias, token } => {
                    vault.add_account(&alias, &token)?;
                    let is_def = vault.get_default_alias()?.as_deref() == Some(alias.as_str());
                    if is_def {
                        println!("Saved encrypted account '{alias}' (default).");
                    } else {
                        println!("Saved encrypted account '{alias}'.");
                    }
                    Ok(())
                }
                AccountCommand::List => {
                    let list = vault.list_aliases()?;
                    let def = vault.get_default_alias()?;
                    if list.is_empty() {
                        println!("No accounts stored.");
                    } else {
                        for (alias, ts) in list {
                            let tag = if def.as_deref() == Some(alias.as_str()) {
                                " [default]"
                            } else {
                                ""
                            };
                            println!("{alias}{tag} | added {ts}");
                        }
                    }
                    Ok(())
                }
                AccountCommand::SetDefault { alias } => {
                    vault.set_default(&alias)?;
                    println!("Default data-plane account set to '{alias}'.");
                    Ok(())
                }
                AccountCommand::Remove { alias } => {
                    if vault.remove_account(&alias)? {
                        println!("Removed account '{alias}'.");
                    } else {
                        println!("Account '{alias}' not found.");
                    }
                    Ok(())
                }
                AccountCommand::Test { .. } => {
                    Err(DceError::fatal("Async command routed to sync dispatcher"))
                }
            }
        }
        Command::Bot { action } => match action {
            BotCommand::Init {
                bot_token,
                owners,
                control_guilds,
                ai,
                ai_bin,
            } => {
                let cfg = BotConfig {
                    bot_token,
                    owner_ids: owners,
                    control_guild_ids: control_guilds,
                    ai_backend: ai,
                    ai_bin,
                    ai_timeout_secs: 180,
                    session_ttl_secs: 3600,
                };
                let path = BotConfig::default_path();
                cfg.save(&path)?;
                println!("Saved bot configuration to {}", path.display());
                Ok(())
            }
            BotCommand::InstallSystemd { ai, ai_bin } => {
                let exe = std::env::current_exe()?;
                let path = install_systemd_service(&exe, ai, ai_bin.as_deref())?;
                println!("Installed systemd user service at {}", path.display());
                println!(
                    "Enable & start with: systemctl --user daemon-reload && systemctl --user enable --now dce-bot.service"
                );
                Ok(())
            }
            BotCommand::Start { .. } => {
                Err(DceError::fatal("Async command routed to sync dispatcher"))
            }
        },
        _ => Err(DceError::fatal("Async command routed to sync dispatcher")),
    }
}

fn build_discord_client(args: &DiscordArgs) -> Result<DiscordClient> {
    if args.is_bot_token {
        log_warn!("--bot is deprecated; token type is now inferred automatically.");
    }
    let token = if let Some(ref alias) = args.account {
        let vault = AccountVault::open(AccountVault::default_path(), None)?;
        vault.get_token(alias)?
    } else if let Some(ref t) = args.token {
        t.clone()
    } else {
        let vault = AccountVault::open(AccountVault::default_path(), None)?;
        if let Some(def) = vault.get_default_alias()? {
            vault.get_token(&def)?
        } else {
            return Err(DceError::InvalidInput(
                "Provide --token / DISCORD_TOKEN, --account <alias>, or set a default vault account via `dce account add`.".into(),
            ));
        }
    };
    let pref = if args.respect_rate_limits {
        RateLimitPreference::RespectAll
    } else {
        RateLimitPreference::IgnoreAll
    };
    DiscordClient::new(token, pref)
}

async fn run_export_batch(
    client: &DiscordClient,
    args: &ExportArgs,
    channels: Vec<Channel>,
) -> Result<()> {
    if args.reuse_media && !args.media {
        return Err(DceError::InvalidInput(
            "Option --reuse-media cannot be used without --media.".into(),
        ));
    }
    if args
        .media_dir
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty())
        && !args.media
    {
        return Err(DceError::InvalidInput(
            "Option --media-dir cannot be used without --media.".into(),
        ));
    }

    let may_multi = channels.len() > 1 || args.include_threads != ThreadInclusionMode::None;
    let out_path = PathBuf::from(&args.output);
    let valid_out = !may_multi
        || args.output.contains('%')
        || out_path.is_dir()
        || args.output.ends_with('/')
        || out_path.extension().is_none();
    if !valid_out {
        return Err(DceError::InvalidInput(format!(
            "Attempted to export multiple channels, but output '{}' is neither a directory nor a template.",
            args.output
        )));
    }

    let mut unwrapped = channels;
    if args.include_threads != ThreadInclusionMode::None {
        let threads = client
            .get_channel_threads(
                &unwrapped,
                args.include_threads == ThreadInclusionMode::All,
                args.before,
                args.after,
            )
            .await?;
        eprintln!("Fetched {} thread(s).", threads.len());
        unwrapped.extend(threads);
        unwrapped.retain(|c| !c.is_forum());
    }

    let total = unwrapped.len();
    eprintln!("Exporting {total} channel(s)...");
    let parallel = args.parallel.max(1);
    let client_arc = Arc::new(client.clone());
    let args_arc = Arc::new(args.clone());

    let results: Vec<(Channel, Result<u64>)> = stream::iter(unwrapped)
        .map(|ch| {
            let cli = Arc::clone(&client_arc);
            let cfg = Arc::clone(&args_arc);
            async move {
                let res = async {
                    let guild = cli.get_guild(ch.guild_id).await?;
                    let req = ExportRequest::new(
                        guild,
                        ch.clone(),
                        &cfg.output,
                        cfg.media_dir.as_deref(),
                        cfg.format,
                        cfg.after,
                        cfg.before,
                        cfg.partition,
                        cfg.filter.clone(),
                        cfg.reverse,
                        cfg.markdown,
                        cfg.media,
                        cfg.reuse_media,
                        cfg.locale.clone(),
                        cfg.utc,
                    );
                    let (count, _) = export_channel(&cli, req).await?;
                    Ok(count)
                }
                .await;
                (ch, res)
            }
        })
        .buffer_unordered(parallel)
        .collect()
        .await;

    let mut failures = 0usize;
    for (ch, res) in results {
        match res {
            Ok(_) => {}
            Err(DceError::ChannelEmpty(msg)) => {
                eprintln!("Warning [{}]: {msg}", ch.hierarchical_name());
            }
            Err(err) if !err.is_fatal() => {
                failures += 1;
                eprintln!("Failed [{}]: {err}", ch.hierarchical_name());
            }
            Err(err) => return Err(err),
        }
    }

    println!(
        "Successfully exported {} channel(s).",
        total.saturating_sub(failures)
    );
    if total > 0 && failures >= total {
        return Err(DceError::fatal("Export failed for all channels."));
    }
    Ok(())
}

pub async fn dispatch_async(cmd: Command) -> Result<()> {
    match cmd {
        Command::Guilds { discord } => {
            let client = build_discord_client(&discord)?;
            let mut guilds = client.get_user_guilds().await?;
            guilds.sort_by(|a, b| {
                let a_dm = a.id == Snowflake::ZERO;
                let b_dm = b.id == Snowflake::ZERO;
                b_dm.cmp(&a_dm).then_with(|| a.name.cmp(&b.name))
            });
            let width = guilds
                .iter()
                .map(|g| g.id.to_string().len())
                .max()
                .unwrap_or(1);
            for g in guilds {
                println!("{:<width$} | {}", g.id, g.name);
            }
            Ok(())
        }
        Command::Dm { discord } => {
            let client = build_discord_client(&discord)?;
            let mut channels = client.get_guild_channels(Snowflake::ZERO).await?;
            channels.sort_by(|a, b| {
                b.last_message_id
                    .cmp(&a.last_message_id)
                    .then_with(|| a.name.cmp(&b.name))
            });
            let width = channels
                .iter()
                .map(|c| c.id.to_string().len())
                .max()
                .unwrap_or(1);
            for c in channels {
                println!("{:<width$} | {}", c.id, c.hierarchical_name());
            }
            Ok(())
        }
        Command::Channels {
            discord,
            guild,
            include_vc,
            include_threads,
        } => {
            let client = build_discord_client(&discord)?;
            let all_channels = client.get_guild_channels(guild).await?;
            let mut channels: Vec<Channel> = all_channels
                .iter()
                .filter(|c| !c.is_category() && (include_vc || !c.is_voice()))
                .cloned()
                .collect();
            channels.sort_by(|a, b| {
                a.parent
                    .as_ref()
                    .and_then(|p| p.position)
                    .cmp(&b.parent.as_ref().and_then(|p| p.position))
                    .then_with(|| a.name.cmp(&b.name))
            });
            let threads = if include_threads != ThreadInclusionMode::None {
                client
                    .get_channel_threads(
                        &all_channels,
                        include_threads == ThreadInclusionMode::All,
                        None,
                        None,
                    )
                    .await?
            } else {
                Vec::new()
            };
            let width = channels
                .iter()
                .map(|c| c.id.to_string().len())
                .max()
                .unwrap_or(1);
            for c in &channels {
                println!("{:<width$} | {}", c.id, c.hierarchical_name());
                for t in threads
                    .iter()
                    .filter(|t| t.parent.as_ref().map(|p| p.id) == Some(c.id))
                {
                    let status = if t.is_archived { "Archived" } else { "Active" };
                    println!(" * {} | Thread / {} | {status}", t.id, t.name);
                }
            }
            Ok(())
        }
        Command::Export { export, channels } => {
            let client = build_discord_client(&export.discord)?;
            let mut resolved = Vec::new();
            let mut guild_cache: HashMap<Snowflake, Vec<Channel>> = HashMap::new();
            for cid in channels {
                let ch = client.get_channel(cid).await?;
                if ch.is_category() {
                    let g_chans = if let Some(cached) = guild_cache.get(&ch.guild_id) {
                        cached.clone()
                    } else {
                        let fetched = client.get_guild_channels(ch.guild_id).await?;
                        guild_cache.insert(ch.guild_id, fetched.clone());
                        fetched
                    };
                    for gc in g_chans {
                        if gc.parent.as_ref().map(|p| p.id) == Some(ch.id) {
                            resolved.push(gc);
                        }
                    }
                } else {
                    resolved.push(ch);
                }
            }
            run_export_batch(&client, &export, resolved).await
        }
        Command::Exportguild {
            export,
            guild,
            include_vc,
        } => {
            let client = build_discord_client(&export.discord)?;
            let channels: Vec<Channel> = client
                .get_guild_channels(guild)
                .await?
                .into_iter()
                .filter(|c| !c.is_category() && (include_vc || !c.is_voice()))
                .collect();
            eprintln!("Fetched {} channel(s).", channels.len());
            run_export_batch(&client, &export, channels).await
        }
        Command::Exportdm { export } => {
            let client = build_discord_client(&export.discord)?;
            let channels = client.get_guild_channels(Snowflake::ZERO).await?;
            run_export_batch(&client, &export, channels).await
        }
        Command::Exportall {
            export,
            include_dm,
            include_guilds,
            include_vc,
            data_package,
        } => {
            let client = build_discord_client(&export.discord)?;
            let mut channels = Vec::new();
            if let Some(zip_path) = data_package {
                let dump = DataDump::load_zip(&zip_path)?;
                let mut inaccessible = Vec::new();
                for dc in dump.channels {
                    match client.get_channel(dc.id).await {
                        Ok(ch) => channels.push(ch),
                        Err(_) => inaccessible.push(dc),
                    }
                }
                eprintln!("Fetched {} channel(s).", channels.len());
                if !inaccessible.is_empty() {
                    eprintln!("Failed to access {} channel(s):", inaccessible.len());
                    for dc in inaccessible {
                        eprintln!("  {} ({})", dc.name, dc.id);
                    }
                }
            } else {
                let guilds = client.get_user_guilds().await?;
                for g in guilds {
                    if let Ok(chans) = client.get_guild_channels(g.id).await {
                        for c in chans {
                            if !c.is_category() {
                                channels.push(c);
                            }
                        }
                    }
                }
            }
            channels.retain(|c| {
                (include_dm || !c.is_direct())
                    && (include_guilds || !c.is_guild())
                    && (include_vc || !c.is_voice())
            });
            run_export_batch(&client, &export, channels).await
        }
        Command::Account {
            action: AccountCommand::Test { alias },
        } => {
            let vault = AccountVault::open(AccountVault::default_path(), None)?;
            let token = vault.get_token(&alias)?;
            let client = DiscordClient::new(token, RateLimitPreference::RespectAll)?;
            let kind = client.resolve_token_kind().await?;
            let user = client.get_current_user().await?;
            println!(
                "Account '{alias}' OK: {} ({}) kind={kind:?}",
                user.full_name(),
                user.id
            );
            Ok(())
        }
        Command::Bot {
            action:
                BotCommand::Start {
                    config,
                    bot_token,
                    owners,
                    control_guilds,
                    ai,
                    ai_bin,
                },
        } => {
            let cfg_path = config.unwrap_or_else(BotConfig::default_path);
            let mut cfg = if cfg_path.exists() {
                BotConfig::load(&cfg_path)?
            } else {
                BotConfig {
                    bot_token: String::new(),
                    owner_ids: Vec::new(),
                    control_guild_ids: Vec::new(),
                    ai_backend: AcpBackend::Auto,
                    ai_bin: None,
                    ai_timeout_secs: 180,
                    session_ttl_secs: 3600,
                }
            };
            if let Some(t) = bot_token {
                cfg.bot_token = t;
            }
            if let Some(o) = owners {
                cfg.owner_ids = o;
            }
            if let Some(cg) = control_guilds {
                cfg.control_guild_ids = cg;
            }
            if let Some(backend) = ai {
                cfg.ai_backend = backend;
            }
            if let Some(bin) = ai_bin {
                cfg.ai_bin = Some(bin);
            }
            if cfg.bot_token.trim().is_empty() {
                return Err(DceError::InvalidInput(
                    "Missing bot token. Run `dce bot init` or pass --bot-token / BOT_TOKEN."
                        .into(),
                ));
            }
            start_bot_daemon(cfg, AccountVault::default_path(), LocalCache::default_path()).await
        }
        Command::McpServer {
            vault_path,
            cache_path,
            vault_secret,
            api_base,
            export_dir,
            bot_config,
        } => {
            let defaults = McpServerConfig::default_config();
            let cfg = McpServerConfig {
                vault_path: vault_path.unwrap_or(defaults.vault_path),
                cache_path: cache_path.unwrap_or(defaults.cache_path),
                vault_secret,
                api_base_override: api_base,
                export_dir: export_dir.unwrap_or(defaults.export_dir),
                bot_config_path: bot_config.or(defaults.bot_config_path),
            };
            run_mcp_stdio_server(cfg).await
        }
        other => dispatch_sync(other),
    }
}

fn run_internal_benchmark(count: usize) -> Result<()> {
    let guild = Guild {
        id: Snowflake(100_000_000_000_000_001),
        name: "Benchmark Guild".to_string(),
        icon_url: "https://cdn.discordapp.com/embed/avatars/0.png".to_string(),
    };
    let channel = Channel::from_json(
        &serde_json::json!({
            "id": "200000000000000001",
            "type": 0,
            "guild_id": "100000000000000001",
            "name": "general",
            "topic": "Benchmark channel",
            "position": 1,
            "last_message_id": "300000000000010000"
        }),
        None,
        Some(1),
    );

    let base_ts = Timestamp::parse_rfc3339("2025-01-01T00:00:00Z").unwrap();
    let mut messages = Vec::with_capacity(count);
    for i in 0..count {
        let id = 300_000_000_000_000_000u64 + i as u64;
        let ts = base_ts.add_secs((i * 3) as i64).to_rfc3339_utc();
        let has_attach = i % 5 == 0;
        let has_embed = i % 4 == 0;
        let val = serde_json::json!({
            "id": id.to_string(),
            "type": 0,
            "timestamp": ts,
            "content": format!("Hello **world** _italic_ __under__ ~~strike~~ ||spoiler|| `code` <@100000000000000002> https://example.com/item/{i} :smile: <t:1735689600:R> benchmark keyword_{} msg {i}", i % 50),
            "pinned": i % 20 == 0,
            "author": {
                "id": (100_000_000_000_000_000u64 + (i % 10) as u64).to_string(),
                "username": format!("user_{}", i % 10),
                "discriminator": "0",
                "global_name": format!("User {}", i % 10),
                "bot": false
            },
            "attachments": if has_attach {
                serde_json::json!([{"id":"400000000000000001","filename":"pic.png","size":12345,"url":"https://cdn.discordapp.com/attachments/1/2/pic.png?ex=abc&is=def&hm=123"}])
            } else {
                serde_json::json!([])
            },
            "embeds": if has_embed {
                serde_json::json!([{"type":"rich","title":"Embed Title","url":"https://example.com","description":"Embed **description** text","fields":[{"name":"Field1","value":"Value1","inline":true}]}])
            } else {
                serde_json::json!([])
            },
            "reactions": [],
            "mentions": [{"id":"100000000000000002","username":"mentioned","discriminator":"0","bot":false}]
        });
        messages.push(Message::from_json(&val));
    }

    let t0 = Instant::now();
    let mut node_total = 0usize;
    for m in &messages {
        node_total += markdown::parse(&m.content).len();
    }
    println!(
        "RUST_MD_{count}_MS={:.2} NODES={node_total}",
        t0.elapsed().as_secs_f64() * 1000.0
    );

    let evil = format!("{}{}", "> ".repeat(300), "*a_b~c|d ".repeat(300));
    let t1 = Instant::now();
    let evil_nodes = markdown::parse(&evil).len();
    println!(
        "RUST_MD_EVIL_MS={:.2} NODES={evil_nodes}",
        t1.elapsed().as_secs_f64() * 1000.0
    );

    let filter = MessageFilter::parse("keyword_7 & (has:link | has:embed) -from:nonexistent")?;
    let t2 = Instant::now();
    let matched = messages.iter().filter(|m| filter.is_match(m)).count();
    println!(
        "RUST_FILTER_{count}_MS={:.2} MATCHED={matched}",
        t2.elapsed().as_secs_f64() * 1000.0
    );

    let bench_dir = std::env::temp_dir().join("dce-rust-bench");
    std::fs::create_dir_all(&bench_dir)?;

    let cache_path = bench_dir.join("bench_cache.db");
    let _ = std::fs::remove_file(&cache_path);
    let _ = std::fs::remove_file(bench_dir.join("bench_cache.db-wal"));
    let _ = std::fs::remove_file(bench_dir.join("bench_cache.db-shm"));
    let mut cache = LocalCache::open(&cache_path)?;
    cache.upsert_guild("bench", &guild)?;
    cache.upsert_channel("bench", &channel)?;
    let t_ins = Instant::now();
    cache.insert_messages_batch("bench", guild.id, channel.id, &messages)?;
    let ins_ms = t_ins.elapsed().as_secs_f64() * 1000.0;
    let t_fts = Instant::now();
    let fts_hits = cache.search_fts("keyword_7", None, None, 50)?;
    let fts_ms = t_fts.elapsed().as_secs_f64() * 1000.0;
    println!(
        "RUST_FTS5_INSERT_{count}_MS={ins_ms:.2} SEARCH_MS={fts_ms:.2} HITS={}",
        fts_hits.len()
    );

    for (label, fmt) in [
        ("JSON", ExportFormat::Json),
        ("CSV", ExportFormat::Csv),
        ("TXT", ExportFormat::PlainText),
        ("HTML", ExportFormat::HtmlDark),
    ] {
        let out_file = bench_dir.join(format!("out.{}", fmt.file_extension()));
        let req = ExportRequest::new(
            guild.clone(),
            channel.clone(),
            out_file.to_str().unwrap(),
            None,
            fmt,
            None,
            None,
            PartitionLimit::Null,
            MessageFilter::Null,
            false,
            true,
            false,
            false,
            Some("en-US".to_string()),
            true,
        );
        let mut ctx = ExportContext::new(req, None);
        for u in 0..10u64 {
            let user = crate::models::User {
                id: Snowflake(100_000_000_000_000_000 + u),
                is_bot: false,
                discriminator: None,
                name: format!("user_{u}"),
                display_name: format!("User {u}"),
                avatar_url: "https://cdn.discordapp.com/embed/avatars/0.png".to_string(),
            };
            ctx.insert_member(Member::create_fallback(user));
        }
        let t = Instant::now();
        let mut exporter = MessageExporter::new(ctx);
        for m in &messages {
            exporter.export_message(m)?;
        }
        exporter.finish()?;
        let elapsed = t.elapsed().as_secs_f64() * 1000.0;
        let size = std::fs::metadata(&out_file)?.len();
        println!("RUST_WRITE_{label}_{count}_MS={elapsed:.2} SIZE={size}");
    }

    let _ = std::fs::remove_dir_all(&bench_dir);
    Ok(())
}
