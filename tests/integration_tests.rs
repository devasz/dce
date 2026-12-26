use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;
use std::time::Instant;

use serde_json::json;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use dce::acp::{
    AcpBackend, AcpClient, AcpProfile, AcpUpdate, McpInjectionSpec, decide_permission_outcome,
    is_permitted_mcp_tool,
};
use dce::assets::{ExportAssetDownloader, file_name_from_url, legacy_file_names_from_url, normalize_url};
use dce::bot::{
    BotRuntime, generate_systemd_unit, is_allowed_control_guild, is_authorized_owner,
    resolve_data_plane_aliases, split_discord_message, strip_bot_mention, thinking_frame,
};
use dce::cache::LocalCache;
use dce::discord::DiscordClient;
use dce::dump::DataDump;
use dce::export::{
    ExportContext, ExportFormat, ExportRequest, MessageExporter, export_channel,
    format_path_template, resolve_output_base_path,
};
use dce::filter::MessageFilter;
use dce::markdown;
use dce::models::{
    Channel, Guild, Member, Message, RateLimitPreference, TokenKind, extract_youtube_video_id,
};
use dce::partition::{PartitionLimit, partition_file_path};
use dce::rate_limit::RouteRateLimiter;
use dce::cli_parse::{Command, ParseOutcome, parse_from_slice};
use dce::snowflake::Snowflake;
use dce::time::Timestamp;
use dce::vault::AccountVault;
use dce::zip_io::write_zip_entries;

fn sample_guild() -> Guild {
    Guild {
        id: Snowflake(111_222_333_444_555_666),
        name: "Server A".to_string(),
        icon_url: "https://cdn.discordapp.com/embed/avatars/0.png".to_string(),
    }
}

fn sample_channel() -> Channel {
    let parent = Channel::from_json(
        &json!({
            "id": "100000000000000000",
            "type": 4,
            "guild_id": "111222333444555666",
            "name": "Text Channels",
            "position": 2
        }),
        None,
        Some(2),
    );
    Channel::from_json(
        &json!({
            "id": "222333444555666777",
            "type": 0,
            "guild_id": "111222333444555666",
            "name": "general",
            "topic": "General discussion",
            "position": 5,
            "last_message_id": "900000000000000000"
        }),
        Some(parent),
        Some(5),
    )
}

fn sample_message(id: u64, content: &str, pinned: bool) -> Message {
    Message::from_json(&json!({
        "id": id.to_string(),
        "type": 0,
        "timestamp": "2025-05-01T12:00:00Z",
        "content": content,
        "pinned": pinned,
        "author": {
            "id": "555000111222333444",
            "username": "alice",
            "discriminator": "0",
            "global_name": "Alice",
            "bot": false
        },
        "attachments": [
            {
                "id": "777000111",
                "filename": "photo.png",
                "size": 2048,
                "url": "https://cdn.discordapp.com/attachments/1/2/photo.png?size=512&ex=111&is=222&hm=333"
            }
        ],
        "embeds": [
            {
                "type": "video",
                "title": "Demo Video",
                "url": "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
                "description": "Watch **now**",
                "color": 16711680,
                "fields": [{"name": "Note", "value": "EmbedFieldToken", "inline": true}]
            }
        ],
        "sticker_items": [{"id": "888111", "name": "Wave", "format_type": 1}],
        "reactions": [{"emoji": {"id": null, "name": "fire"}, "count": 3}],
        "mentions": [{"id": "999000111", "username": "bob", "discriminator": "0", "bot": false}],
        "poll": {
            "question": {"text": "Best language?"},
            "answers": [{"answer_id": 1, "poll_media": {"text": "Rust"}}],
            "results": {"is_finalized": true, "answer_counts": [{"id": 1, "count": 42}]}
        },
        "message_snapshots": [
            {
                "message": {
                    "timestamp": "2025-04-30T10:00:00Z",
                    "content": "Forwarded payload"
                }
            }
        ]
    }))
}

#[test]
fn test_snowflake_roundtrip_and_clamping() {
    let ts = Timestamp::parse_rfc3339("2025-01-15T08:30:00Z").unwrap();
    let sf = Snowflake::from_timestamp(ts);
    assert_eq!(sf.to_timestamp().timestamp_secs(), ts.timestamp_secs());

    let pre_epoch = Timestamp::parse_rfc3339("2010-01-01T00:00:00Z").unwrap();
    assert_eq!(Snowflake::from_timestamp(pre_epoch), Snowflake::ZERO);

    assert_eq!("123456789".parse::<Snowflake>().unwrap(), Snowflake(123456789));
    assert!(Snowflake::try_parse("2025-05-01").is_some());
}

#[test]
fn test_all_12_path_tokens_and_dir_heuristic() {
    let g = sample_guild();
    let c = sample_channel();
    let after = Snowflake::try_parse("2025-01-01");
    let before = Snowflake::try_parse("2025-12-31");

    let rendered = format_path_template(
        "%g-%G-%t-%T-%c-%C-%p-%P-%a-%b-%d-%%",
        &g,
        &c,
        after,
        before,
    );
    assert!(rendered.contains("111222333444555666-Server A"));
    assert!(rendered.contains("100000000000000000-Text Channels"));
    assert!(rendered.contains("222333444555666777-general-5-2-2025-01-01-2025-12-31-"));
    assert!(rendered.ends_with("-%"));

    let mut dotted_guild = g.clone();
    dotted_guild.name = "v2.0.release".to_string();
    let resolved = resolve_output_base_path(
        &dotted_guild,
        &c,
        "/tmp/exports/%G",
        ExportFormat::HtmlDark,
        None,
        None,
    );
    assert!(resolved.to_string_lossy().ends_with(".html"));
    assert!(resolved.to_string_lossy().contains("v2.0.release/"));
}

#[test]
fn test_filter_grammar_all_operators() {
    let msg = sample_message(1, "hello max https://discord.gg/abc123 check", true);

    assert!(MessageFilter::parse("max").unwrap().is_match(&msg));
    assert!(!MessageFilter::parse("maxi").unwrap().is_match(&msg));
    assert!(MessageFilter::parse("from:alice").unwrap().is_match(&msg));
    assert!(MessageFilter::parse("mentions:bob").unwrap().is_match(&msg));
    assert!(MessageFilter::parse("reaction:fire").unwrap().is_match(&msg));
    assert!(MessageFilter::parse("has:link").unwrap().is_match(&msg));
    assert!(MessageFilter::parse("has:embed").unwrap().is_match(&msg));
    assert!(MessageFilter::parse("has:file").unwrap().is_match(&msg));
    assert!(MessageFilter::parse("has:image").unwrap().is_match(&msg));
    assert!(!MessageFilter::parse("has:video").unwrap().is_match(&msg));
    assert!(!MessageFilter::parse("has:sound").unwrap().is_match(&msg));
    assert!(MessageFilter::parse("has:pin").unwrap().is_match(&msg));
    assert!(MessageFilter::parse("has:invite").unwrap().is_match(&msg));
    assert!(MessageFilter::parse("EmbedFieldToken").unwrap().is_match(&msg));
    assert!(MessageFilter::parse("Rust").unwrap().is_match(&msg));
    assert!(
        MessageFilter::parse("(from:alice & has:pin) | from:nobody")
            .unwrap()
            .is_match(&msg)
    );
    assert!(
        MessageFilter::parse("hello -from:nobody ~has:video")
            .unwrap()
            .is_match(&msg)
    );
    assert!(
        !MessageFilter::parse("-has:pin")
            .unwrap()
            .is_match(&msg)
    );
}

#[test]
fn test_markdown_linear_time_redos_and_xss_safety() {
    let evil = format!(
        "{}{}{}{}",
        "*".repeat(12_500),
        "_".repeat(12_500),
        "|".repeat(12_500),
        "> ".repeat(6_250)
    );
    let t0 = Instant::now();
    let nodes = markdown::parse(&evil);
    assert!(!nodes.is_empty());
    assert!(t0.elapsed().as_millis() < 500);

    let g = sample_guild();
    let c = sample_channel();
    let req = ExportRequest::new(
        g,
        c,
        "/tmp/x.html",
        None,
        ExportFormat::HtmlDark,
        None,
        None,
        PartitionLimit::Null,
        MessageFilter::Null,
        false,
        true,
        false,
        false,
        None,
        true,
    );
    let ctx = ExportContext::new(req, None);
    let xss = markdown::render_html("[click](javascript:alert(1)) [safe](https://example.com)", &ctx);
    assert!(!xss.contains("javascript:alert"));
    assert!(xss.contains("href=\"https://example.com\""));
}

#[test]
fn test_youtube_id_extractor_replaces_youtube_explode() {
    assert_eq!(
        extract_youtube_video_id("https://www.youtube.com/watch?v=dQw4w9WgXcQ").as_deref(),
        Some("dQw4w9WgXcQ")
    );
    assert_eq!(
        extract_youtube_video_id("https://youtu.be/dQw4w9WgXcQ?t=42").as_deref(),
        Some("dQw4w9WgXcQ")
    );
    assert_eq!(
        extract_youtube_video_id("https://youtube.com/shorts/dQw4w9WgXcQ").as_deref(),
        Some("dQw4w9WgXcQ")
    );
    assert_eq!(extract_youtube_video_id("https://example.com/watch?v=123"), None);
}

#[test]
fn test_all_five_writers_and_partitioning() {
    let dir = TempDir::new().unwrap();
    let g = sample_guild();
    let c = sample_channel();
    let m1 = sample_message(100, "Hello **bold** world", true);
    let m2 = sample_message(101, "Second _italic_ line", false);

    for fmt in [
        ExportFormat::PlainText,
        ExportFormat::Csv,
        ExportFormat::Json,
        ExportFormat::HtmlDark,
        ExportFormat::HtmlLight,
    ] {
        let out = dir.path().join(format!("test_{:?}.{}", fmt, fmt.file_extension()));
        let req = ExportRequest::new(
            g.clone(),
            c.clone(),
            out.to_str().unwrap(),
            None,
            fmt,
            None,
            None,
            PartitionLimit::MessageCount(1),
            MessageFilter::Null,
            false,
            true,
            false,
            false,
            None,
            true,
        );
        let mut ctx = ExportContext::new(req, None);
        ctx.insert_member(Member::create_fallback(m1.author.clone()));
        let mut exp = MessageExporter::new(ctx);
        exp.export_message(&m1).unwrap();
        exp.export_message(&m2).unwrap();
        let files = exp.finish().unwrap();
        assert_eq!(files.len(), 2);
        let p2 = partition_file_path(&out, 1);
        assert_eq!(files[1], p2);
        let first_content = fs::read_to_string(&files[0]).unwrap();
        assert!(!first_content.is_empty());
        if fmt == ExportFormat::Json {
            let parsed: serde_json::Value = serde_json::from_str(&first_content).unwrap();
            assert_eq!(parsed["messageCount"], 1);
            assert_eq!(parsed["messages"][0]["poll"]["question"], "Best language?");
        }
        if fmt == ExportFormat::HtmlDark || fmt == ExportFormat::HtmlLight {
            assert!(first_content.contains("<strong>bold</strong>"));
            assert!(first_content.contains("YouTube Video (dQw4w9WgXcQ)"));
            assert!(first_content.contains("Forwarded payload"));
        }
    }

    assert_eq!(
        PartitionLimit::try_parse("10mb"),
        Some(PartitionLimit::FileSizeBytes(10_000_000))
    );
    assert_eq!(
        PartitionLimit::try_parse("250"),
        Some(PartitionLimit::MessageCount(250))
    );
}

#[test]
fn test_normalize_url_preserves_question_mark_and_legacy_hash() {
    let raw = "https://cdn.discordapp.com/attachments/1/2/pic.png?size=512&ex=aaa&is=bbb&hm=ccc";
    let norm = normalize_url(raw);
    assert_eq!(
        norm,
        "https://cdn.discordapp.com/attachments/1/2/pic.png?size=512"
    );

    let raw_no_extra = "https://cdn.discordapp.com/attachments/1/2/pic.png?ex=aaa&is=bbb&hm=ccc";
    assert_eq!(
        normalize_url(raw_no_extra),
        "https://cdn.discordapp.com/attachments/1/2/pic.png"
    );

    let fname = file_name_from_url(raw);
    let legacy = legacy_file_names_from_url(raw);
    assert!(fname.starts_with("pic-"));
    assert!(fname.ends_with(".png"));
    assert_ne!(legacy[0], legacy[1]);
}

#[test]
fn test_data_package_zip_loader() {
    let dir = TempDir::new().unwrap();
    let zip_path = dir.path().join("package.zip");
    write_zip_entries(
        &zip_path,
        &[(
            "Messages/Index.json",
            br#"{"12345": "general", "67890": null, "99999": "Direct Message with Bob"}"#,
        )],
    )
    .unwrap();
    let dump = DataDump::load_zip(&zip_path).unwrap();
    assert_eq!(dump.channels.len(), 2);
}

#[test]
fn test_argon2_xchacha_vault_roundtrip_and_tamper() {
    let dir = TempDir::new().unwrap();
    let vpath = dir.path().join("vault.json");
    let vault = AccountVault::open(vpath.clone(), Some("test-master-secret".into())).unwrap();
    vault.add_account("main", "super.secret.discord.token").unwrap();
    assert_eq!(vault.get_token("main").unwrap(), "super.secret.discord.token");
    assert_eq!(vault.get_default_alias().unwrap().as_deref(), Some("main"));

    vault.add_account("alt1", "second.secret.token").unwrap();
    assert_eq!(vault.get_default_alias().unwrap().as_deref(), Some("main"));
    vault.set_default("alt1").unwrap();
    assert_eq!(vault.get_default_alias().unwrap().as_deref(), Some("alt1"));
    assert!(vault.set_default("nonexistent").is_err());

    assert!(vault.remove_account("alt1").unwrap());
    assert_eq!(vault.get_default_alias().unwrap().as_deref(), Some("main"));

    let mode = fs::metadata(&vpath).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);

    let raw = fs::read_to_string(&vpath).unwrap();
    assert!(!raw.contains("super.secret.discord.token"));

    let wrong = AccountVault::open(vpath, Some("wrong-secret".into())).unwrap();
    assert!(wrong.get_token("main").is_err());
}

#[test]
fn test_sqlite_fts5_cross_server_search() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("cache.db");
    let mut cache = LocalCache::open(&db_path).unwrap();

    let g1 = Guild {
        id: Snowflake(10),
        name: "Alpha Server".into(),
        icon_url: String::new(),
    };
    let g2 = Guild {
        id: Snowflake(20),
        name: "Beta Server".into(),
        icon_url: String::new(),
    };
    let c1 = Channel::from_json(&json!({"id":"100","type":0,"guild_id":"10","name":"dev"}), None, None);
    let c2 = Channel::from_json(&json!({"id":"200","type":0,"guild_id":"20","name":"ops"}), None, None);
    cache.upsert_guild("main", &g1).unwrap();
    cache.upsert_guild("main", &g2).unwrap();
    cache.upsert_channel("main", &c1).unwrap();
    cache.upsert_channel("main", &c2).unwrap();

    cache
        .insert_messages_batch("main", g1.id, c1.id, &[sample_message(1001, "deploy kubernetes cluster", false)])
        .unwrap();
    cache
        .insert_messages_batch("main", g2.id, c2.id, &[sample_message(2002, "kubernetes ingress timeout fix", false)])
        .unwrap();

    let all_hits = cache.search_fts("kubernetes", None, None, 10).unwrap();
    assert_eq!(all_hits.len(), 2);

    let alpha_only = cache
        .search_fts("kubernetes", Some("Alpha"), None, 10)
        .unwrap();
    assert_eq!(alpha_only.len(), 1);
    assert_eq!(alpha_only[0].guild_name, "Alpha Server");
    assert_eq!(alpha_only[0].jump_url, "https://discord.com/channels/10/100/1001");
}

#[test]
fn test_rate_limiter_route_normalization_and_bot_helpers() {
    assert_eq!(
        RouteRateLimiter::route_key("channels/12345/messages/99999?limit=100"),
        "channels/12345/messages/:id"
    );
    assert_eq!(
        RouteRateLimiter::route_key("guilds/555/members/777"),
        "guilds/555/members/:id"
    );

    let mut owners = HashSet::new();
    owners.insert(Snowflake(42));
    assert!(is_authorized_owner(Snowflake(42), &owners));
    assert!(!is_authorized_owner(Snowflake(99), &owners));

    let mut ctrl = HashSet::new();
    ctrl.insert(Snowflake(1000));
    assert!(is_allowed_control_guild(Some(Snowflake(1000)), &ctrl));
    assert!(!is_allowed_control_guild(Some(Snowflake(777)), &ctrl));
    assert!(is_allowed_control_guild(None, &ctrl));

    let all = vec!["main".to_string(), "alt".to_string()];
    assert_eq!(
        resolve_data_plane_aliases(None, false, Some("main"), &all),
        vec!["main".to_string()]
    );
    assert_eq!(
        resolve_data_plane_aliases(None, true, Some("main"), &all),
        vec!["main".to_string(), "alt".to_string()]
    );
    assert_eq!(
        resolve_data_plane_aliases(Some("alt"), false, Some("main"), &all),
        vec!["alt".to_string()]
    );

    assert_eq!(
        strip_bot_mention("<@123> cariin tentang rust", Snowflake(123)).as_deref(),
        Some("cariin tentang rust")
    );
    assert_eq!(strip_bot_mention("hello", Snowflake(123)), None);

    let big = "a".repeat(4500);
    let parts = split_discord_message(&big, 1950);
    assert_eq!(parts.len(), 3);

    let unit = generate_systemd_unit(std::path::Path::new("/usr/local/bin/dce"), AcpBackend::Agy, None);
    assert!(unit.contains("ExecStart=/usr/local/bin/dce bot start --ai agy"));
    assert!(unit.contains("MemoryMax=512M"));
    assert_eq!(thinking_frame(0), "Thinking...");
    assert_eq!(thinking_frame(1), "Thinking..");
    assert_eq!(thinking_frame(2), "Thinking.");
    assert_eq!(thinking_frame(3), "Thinking...");

    assert!(is_permitted_mcp_tool(&json!({"name": "mcp__dce-discord__discord_search_messages", "kind": "read"})));
    assert!(is_permitted_mcp_tool(&json!({"name": "discord_read_messages", "kind": "read"})));
    assert!(dce::mcp_server::parse_time_or_snowflake("24h").is_some());
    assert!(dce::mcp_server::parse_time_or_snowflake("7d").is_some());
    assert!(dce::mcp_server::parse_time_or_snowflake("30m").is_some());
    assert!(dce::mcp_server::parse_time_or_snowflake("invalid").is_none());
    assert!(!is_permitted_mcp_tool(&json!({"name": "bash", "kind": "execute"})));
    assert!(!is_permitted_mcp_tool(&json!({"name": "write_file", "kind": "edit"})));
    let (allow_out, denied1) = decide_permission_outcome(&json!({
        "toolCall": {"name": "discord_list_guilds", "kind": "read"},
        "options": [{"optionId": "allow-1", "kind": "allow_once"}, {"optionId": "deny-1", "kind": "reject_once"}]
    }));
    assert_eq!(allow_out["optionId"], "allow-1");
    assert!(denied1.is_none());
    let (deny_out, denied2) = decide_permission_outcome(&json!({
        "toolCall": {"name": "bash", "kind": "execute"},
        "options": [{"optionId": "allow-1", "kind": "allow_once"}, {"optionId": "deny-1", "kind": "reject_once"}]
    }));
    assert_eq!(deny_out["optionId"], "deny-1");
    assert_eq!(denied2.as_deref(), Some("bash"));
}

async fn spawn_mock_discord_server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let path = first_line.split_whitespace().nth(1).unwrap_or("/");
                let is_bot_auth = req.to_ascii_lowercase().contains("authorization: bot ");

                let (status, body) = if path.starts_with("/users/@me/guilds") {
                    (
                        "200 OK",
                        json!([{"id": "10", "name": "Server A", "icon": null}]).to_string(),
                    )
                } else if path == "/users/@me" {
                    if is_bot_auth {
                        (
                            "200 OK",
                            json!({"id": "1", "username": "mockbot", "discriminator": "0", "bot": true}).to_string(),
                        )
                    } else {
                        ("401 Unauthorized", json!({"message": "401"}).to_string())
                    }
                } else if path == "/guilds/10" {
                    (
                        "200 OK",
                        json!({"id": "10", "name": "Server A", "icon": null}).to_string(),
                    )
                } else if path == "/guilds/10/channels" {
                    (
                        "200 OK",
                        json!([{
                            "id": "100",
                            "type": 0,
                            "guild_id": "10",
                            "name": "general",
                            "position": 0,
                            "last_message_id": "5001"
                        }])
                        .to_string(),
                    )
                } else if path == "/guilds/10/roles" {
                    ("200 OK", "[]".to_string())
                } else if path.starts_with("/channels/100/messages") {
                    if path.contains("after=5001") {
                        ("200 OK", "[]".to_string())
                    } else {
                        (
                            "200 OK",
                            json!([{
                                "id": "5001",
                                "type": 0,
                                "timestamp": "2025-05-01T12:00:00Z",
                                "content": "Diskusi migrasi postgres ke rust selesai",
                                "pinned": false,
                                "author": {"id": "77", "username": "dev1", "discriminator": "0", "bot": false},
                                "attachments": [],
                                "embeds": [],
                                "reactions": [],
                                "mentions": []
                            }])
                            .to_string(),
                        )
                    }
                } else if path == "/assets/sample.png" {
                    ("200 OK", "PNGDATA".to_string())
                } else {
                    ("404 Not Found", "{}".to_string())
                };

                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nX-RateLimit-Remaining: 5\r\nX-RateLimit-Reset-After: 0.1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });
    format!("http://{addr}/")
}

#[tokio::test]
async fn test_mock_discord_export_and_asset_downloader() {
    let base_url = spawn_mock_discord_server().await;
    let client = DiscordClient::with_base_url(
        &base_url,
        "mock-secret-token-xyz",
        RateLimitPreference::RespectAll,
    )
    .unwrap();

    assert_eq!(client.resolve_token_kind().await.unwrap(), TokenKind::Bot);
    let guilds = client.get_user_guilds().await.unwrap();
    assert_eq!(guilds.len(), 2);

    let channels = client.get_guild_channels(Snowflake(10)).await.unwrap();
    assert_eq!(channels.len(), 1);

    let dir = TempDir::new().unwrap();
    let out_json = dir.path().join("mock_export.json");
    let req = ExportRequest::new(
        guilds[1].clone(),
        channels[0].clone(),
        out_json.to_str().unwrap(),
        None,
        ExportFormat::Json,
        None,
        None,
        PartitionLimit::Null,
        MessageFilter::Null,
        false,
        true,
        false,
        false,
        None,
        true,
    );
    let (count, files) = export_channel(&client, req).await.unwrap();
    assert_eq!(count, 1);
    assert_eq!(files.len(), 1);

    let dl = ExportAssetDownloader::new(client.http_client(), dir.path().join("media"), true);
    let asset_path = dl.download(&format!("{base_url}assets/sample.png")).await.unwrap();
    assert_eq!(fs::read_to_string(asset_path).unwrap(), "PNGDATA");
}

#[tokio::test]
async fn test_acp_protocol_lifecycle_permissions_cancel_and_crash_recovery() {
    let dir = TempDir::new().unwrap();
    let mock_acp = dir.path().join("mock_acp.py");
    let state_log = dir.path().join("acp_events.log");
    let py = format!(
        r#"#!/usr/bin/env python3
import sys, json, time, threading

LOG = {log:?}
def log(msg):
    with open(LOG, "a") as f:
        f.write(msg + "\n")

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

pending_perm = {{}}
perm_lock = threading.Lock()
cancel_flags = {{}}
next_req = 100

def ask_permission(sid, tool_name, kind):
    global next_req
    ev = threading.Event()
    holder = {{}}
    with perm_lock:
        rid = next_req
        next_req += 1
        pending_perm[rid] = (ev, holder)
    send({{
        "jsonrpc": "2.0",
        "id": rid,
        "method": "session/request_permission",
        "params": {{
            "sessionId": sid,
            "toolCall": {{"toolCallId": f"tc-{{rid}}", "name": tool_name, "kind": kind}},
            "options": [
                {{"optionId": "allow-once", "kind": "allow_once"}},
                {{"optionId": "reject-once", "kind": "reject_once"}}
            ]
        }}
    }})
    ev.wait(5.0)
    return holder.get("result", {{}})

def handle_prompt(req_id, sid, text):
    if "CRASH_NOW" in text:
        log("crashing")
        sys.exit(42)
    if "SLOW_CANCEL" in text:
        cancel_flags[sid] = False
        for _ in range(40):
            if cancel_flags.get(sid):
                log("cancelled:" + sid)
                send({{"jsonrpc": "2.0", "id": req_id, "result": {{"stopReason": "cancelled"}}}})
                return
            time.sleep(0.05)
        send({{"jsonrpc": "2.0", "id": req_id, "result": {{"stopReason": "end_turn"}}}})
        return
    p_ok = ask_permission(sid, "mcp__dce-discord__discord_search_messages", "read")
    p_no = ask_permission(sid, "bash", "execute")
    log("perm_ok=" + p_ok.get("outcome", {{}}).get("optionId", ""))
    log("perm_no=" + p_no.get("outcome", {{}}).get("optionId", ""))
    send({{"jsonrpc": "2.0", "method": "session/update", "params": {{"sessionId": sid, "update": {{"sessionUpdate": "agent_thought_chunk", "content": {{"type": "text", "text": "thinking"}}}}}}}})
    send({{"jsonrpc": "2.0", "method": "session/update", "params": {{"sessionId": sid, "update": {{"sessionUpdate": "tool_call", "toolCallId": "t1", "title": "discord_search_messages", "status": "completed"}}}}}})
    send({{"jsonrpc": "2.0", "method": "session/update", "params": {{"sessionId": sid, "update": {{"sessionUpdate": "agent_message_chunk", "content": {{"type": "text", "text": "Reply: "}}}}}}}})
    send({{"jsonrpc": "2.0", "method": "session/update", "params": {{"sessionId": sid, "update": {{"sessionUpdate": "agent_message_chunk", "content": {{"type": "text", "text": text}}}}}}}})
    send({{"jsonrpc": "2.0", "id": req_id, "result": {{"stopReason": "end_turn"}}}})

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    if "method" not in msg and "id" in msg:
        with perm_lock:
            pair = pending_perm.pop(msg["id"], None)
        if pair:
            ev, holder = pair
            holder["result"] = msg.get("result", {{}})
            ev.set()
        continue
    m = msg.get("method")
    p = msg.get("params", {{}})
    rid = msg.get("id")
    if m == "initialize":
        log("initialize")
        send({{"jsonrpc": "2.0", "id": rid, "result": {{"protocolVersion": 1, "agentCapabilities": {{}}}}}})
    elif m == "session/new":
        mcps = p.get("mcpServers", [])
        log("session/new:mcp=" + (mcps[0]["name"] if mcps else "none"))
        send({{"jsonrpc": "2.0", "id": rid, "result": {{"sessionId": "sess-1"}}}})
    elif m == "session/load":
        sid = p["sessionId"]
        log("session/load:" + sid)
        send({{"jsonrpc": "2.0", "method": "session/update", "params": {{"sessionId": sid, "update": {{"sessionUpdate": "agent_message_chunk", "content": {{"type": "text", "text": "REPLAYED_SHOULD_DROP"}}}}}}}})
        send({{"jsonrpc": "2.0", "id": rid, "result": {{"sessionId": sid}}}})
    elif m == "session/cancel":
        cancel_flags[p.get("sessionId", "")] = True
    elif m == "session/prompt":
        sid = p["sessionId"]
        txt = p["prompt"][0]["text"]
        threading.Thread(target=handle_prompt, args=(rid, sid, txt), daemon=True).start()
"#,
        log = state_log.to_string_lossy()
    );
    fs::write(&mock_acp, py).unwrap();
    fs::set_permissions(&mock_acp, fs::Permissions::from_mode(0o755)).unwrap();

    let mcp_spec = McpInjectionSpec {
        name: "dce-discord".to_string(),
        command: std::path::PathBuf::from(env!("CARGO_BIN_EXE_dce")),
        args: vec!["mcp-server".to_string()],
        env: Vec::new(),
    };
    let profile = AcpProfile::resolve(
        AcpBackend::Agy,
        Some(&mock_acp),
        mcp_spec,
        dir.path().to_path_buf(),
        30,
    )
    .unwrap();
    let client = Arc::new(AcpClient::new(profile));

    let (upd_tx, mut upd_rx) = tokio::sync::mpsc::channel(32);
    let (_cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
    let out1 = client
        .prompt_session(None, "first question", Some(upd_tx), cancel_rx)
        .await
        .unwrap();
    assert_eq!(out1.session_id, "sess-1");
    assert_eq!(out1.response, "Reply: first question");
    assert_eq!(out1.tool_calls_count, 1);
    assert_eq!(out1.denied_permissions, vec!["bash".to_string()]);

    let mut saw_thought = false;
    let mut saw_chunk = false;
    while let Ok(u) = upd_rx.try_recv() {
        match u {
            AcpUpdate::ThoughtChunk(_) => saw_thought = true,
            AcpUpdate::MessageChunk(_) => saw_chunk = true,
            _ => {}
        }
    }
    assert!(saw_thought);
    assert!(saw_chunk);

    let (_c2_tx, c2_rx) = tokio::sync::watch::channel(false);
    let out2 = client
        .prompt_session(Some("sess-1"), "warm follow up", None, c2_rx)
        .await
        .unwrap();
    assert_eq!(out2.response, "Reply: warm follow up");

    let (c3_tx, c3_rx) = tokio::sync::watch::channel(false);
    let c_clone = Arc::clone(&client);
    let slow_task = tokio::spawn(async move {
        c_clone
            .prompt_session(Some("sess-1"), "SLOW_CANCEL", None, c3_rx)
            .await
    });
    tokio::time::sleep(std::time::Duration::from_millis(120)).await;
    let _ = c3_tx.send(true);
    let cancel_res = slow_task.await.unwrap();
    assert!(cancel_res.is_err());

    let (_c4_tx, c4_rx) = tokio::sync::watch::channel(false);
    let crash_res = client
        .prompt_session(Some("sess-1"), "CRASH_NOW", None, c4_rx)
        .await;
    assert!(crash_res.is_err());

    let (_c5_tx, c5_rx) = tokio::sync::watch::channel(false);
    let recovered = client
        .prompt_session(Some("sess-1"), "after crash", None, c5_rx)
        .await
        .unwrap();
    assert_eq!(recovered.response, "Reply: after crash");
    assert!(!recovered.response.contains("REPLAYED_SHOULD_DROP"));

    let log_text = fs::read_to_string(&state_log).unwrap();
    assert!(log_text.contains("session/new:mcp=dce-discord"));
    assert!(log_text.contains("perm_ok=allow-once"));
    assert!(log_text.contains("perm_no=reject-once"));
    assert!(log_text.contains("cancelled:sess-1"));
    assert!(log_text.contains("session/load:sess-1"));
    client.shutdown().await;
}

#[tokio::test]
async fn test_end_to_end_acp_bot_with_real_mcp_server_and_file_attachment() {
    use tokio::sync::Mutex;

    let control_replies: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let uploaded_files: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let bot_attempted_external: Arc<Mutex<bool>> = Arc::new(Mutex::new(false));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let replies_ref = Arc::clone(&control_replies);
    let uploads_ref = Arc::clone(&uploaded_files);
    let leaked_ref = Arc::clone(&bot_attempted_external);

    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let replies_clone = Arc::clone(&replies_ref);
            let uploads_clone = Arc::clone(&uploads_ref);
            let leaked_clone = Arc::clone(&leaked_ref);
            tokio::spawn(async move {
                let mut acc = Vec::new();
                let mut tmp = [0u8; 8192];
                let mut expected_total: Option<usize> = None;
                loop {
                    let Ok(Ok(n)) = tokio::time::timeout(
                        std::time::Duration::from_millis(500),
                        sock.read(&mut tmp),
                    )
                    .await
                    else {
                        break;
                    };
                    if n == 0 {
                        break;
                    }
                    acc.extend_from_slice(&tmp[..n]);
                    if expected_total.is_none()
                        && let Some(pos) = acc.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        let hdr = String::from_utf8_lossy(&acc[..pos]).to_ascii_lowercase();
                        if !hdr.contains("transfer-encoding: chunked") {
                            let clen = hdr
                                .lines()
                                .find_map(|l| l.strip_prefix("content-length:"))
                                .and_then(|v| v.trim().parse::<usize>().ok())
                                .unwrap_or(0);
                            expected_total = Some(pos + 4 + clen);
                        }
                    }
                    if let Some(tot) = expected_total
                        && acc.len() >= tot
                    {
                        break;
                    }
                    if expected_total.is_none() && acc.windows(5).any(|w| w == b"0\r\n\r\n") {
                        break;
                    }
                }
                let req = String::from_utf8_lossy(&acc);
                let first_line = req.lines().next().unwrap_or("");
                let mut parts = first_line.split_whitespace();
                let method = parts.next().unwrap_or("GET");
                let path = parts.next().unwrap_or("/");
                let lower = req.to_ascii_lowercase();
                let is_control_bot = lower.contains("authorization: bot control-bot-token");
                let is_vault_z = lower.contains("authorization: vault-account-z-token");
                let is_multipart = lower.contains("multipart/form-data");
                let body_part = req.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");

                let (status, body) = if path == "/users/@me" {
                    if is_control_bot {
                        ("200 OK", json!({"id":"9000","username":"ctrlbot","discriminator":"0","bot":true}).to_string())
                    } else if is_vault_z {
                        ("200 OK", json!({"id":"8000","username":"userz","discriminator":"0","bot":false}).to_string())
                    } else {
                        ("401 Unauthorized", "{}".to_string())
                    }
                } else if path.starts_with("/users/@me/guilds") {
                    if is_control_bot {
                        ("200 OK", json!([{"id":"1000","name":"Control Server X","icon":null}]).to_string())
                    } else if is_vault_z {
                        ("200 OK", json!([{"id":"2000","name":"External Server Y","icon":null}]).to_string())
                    } else {
                        ("401 Unauthorized", "{}".to_string())
                    }
                } else if path.starts_with("/guilds/2000") || path.starts_with("/channels/2001") {
                    if !is_vault_z {
                        *leaked_clone.lock().await = true;
                        ("403 Forbidden", json!({"message":"Bot is not in External Server Y"}).to_string())
                    } else if path == "/guilds/2000" {
                        ("200 OK", json!({"id":"2000","name":"External Server Y","icon":null}).to_string())
                    } else if path == "/guilds/2000/channels" {
                        ("200 OK", json!([{"id":"2001","type":0,"guild_id":"2000","name":"secret-dev","position":0,"last_message_id":"7001"}]).to_string())
                    } else if path == "/channels/2001" {
                        ("200 OK", json!({"id":"2001","type":0,"guild_id":"2000","name":"secret-dev","position":0,"last_message_id":"7001"}).to_string())
                    } else if path.starts_with("/channels/2001/messages") {
                        if path.contains("after=7001") {
                            ("200 OK", "[]".to_string())
                        } else {
                            ("200 OK", json!([{
                                "id":"7001",
                                "type":0,
                                "timestamp":"2025-06-01T10:00:00Z",
                                "content":"Zero-downtime postgres migration guide ready",
                                "pinned":false,
                                "author":{"id":"88","username":"ext_engineer","discriminator":"0","bot":false},
                                "attachments":[],"embeds":[],"reactions":[],"mentions":[]
                            }]).to_string())
                        }
                    } else {
                        ("200 OK", "[]".to_string())
                    }
                } else if is_control_bot
                    && ((method == "POST" && path == "/channels/1001/messages")
                        || (method == "PATCH" && path == "/channels/1001/messages/6001"))
                {
                    if is_multipart {
                        uploads_clone.lock().await.push(body_part.to_string());
                    } else {
                        replies_clone.lock().await.push(body_part.to_string());
                    }
                    ("200 OK", json!({"id":"6001"}).to_string())
                } else {
                    ("404 Not Found", "{}".to_string())
                };

                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });

    let base_url = format!("http://{addr}/");
    let dir = TempDir::new().unwrap();
    let vault_path = dir.path().join("vault.json");
    let cache_path = dir.path().join("cache.db");
    let export_dir = dir.path().join("exports");

    let vault = Arc::new(AccountVault::open(vault_path.clone(), Some("k".into())).unwrap());
    vault.add_account("account_z", "vault-account-z-token").unwrap();
    vault.set_default("account_z").unwrap();

    let mock_acp = dir.path().join("mock_acp_e2e.py");
    let py = r#"#!/usr/bin/env python3
import sys, json, subprocess

mcp_proc = None
mcp_id = 1

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

def mcp_call(method, params):
    global mcp_id
    rid = mcp_id
    mcp_id += 1
    mcp_proc.stdin.write(json.dumps({"jsonrpc": "2.0", "id": rid, "method": method, "params": params}) + "\n")
    mcp_proc.stdin.flush()
    line = mcp_proc.stdout.readline()
    return json.loads(line)

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    m = msg.get("method")
    p = msg.get("params", {})
    rid = msg.get("id")
    if m == "initialize":
        send({"jsonrpc": "2.0", "id": rid, "result": {"protocolVersion": 1}})
    elif m == "session/new":
        spec = p["mcpServers"][0]
        mcp_proc = subprocess.Popen(
            [spec["command"]] + spec["args"],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        mcp_call("initialize", {"protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": {"name": "mock-acp", "version": "1"}})
        send({"jsonrpc": "2.0", "id": rid, "result": {"sessionId": "e2e-sess"}})
    elif m == "session/prompt":
        sid = p["sessionId"]
        accts = mcp_call("tools/call", {"name": "vault_list_accounts", "arguments": {}})
        acct_txt = accts["result"]["content"][0]["text"]
        assert "vault-account-z-token" not in acct_txt
        search = mcp_call("tools/call", {"name": "discord_search_messages", "arguments": {"query": "postgres", "guild_id": "External Server Y"}})
        search_txt = search["result"]["content"][0]["text"]
        assert "External Server Y" in search_txt
        assert "postgres" in search_txt
        exp = mcp_call("tools/call", {"name": "discord_export_channel", "arguments": {"channel_id": "2001", "format": "HtmlDark"}})
        exp_txt = exp["result"]["content"][0]["text"]
        send({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": sid, "update": {"sessionUpdate": "tool_call_update", "toolCallId": "exp1", "title": "discord_export_channel", "status": "completed", "rawOutput": {"output": exp_txt}}}})
        reply = f"Ditemukan: {search_txt}"
        send({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": sid, "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": reply}}}})
        send({"jsonrpc": "2.0", "id": rid, "result": {"stopReason": "end_turn"}})
if mcp_proc:
    mcp_proc.terminate()
"#;
    fs::write(&mock_acp, py).unwrap();
    fs::set_permissions(&mock_acp, fs::Permissions::from_mode(0o755)).unwrap();

    let mcp_spec = McpInjectionSpec {
        name: "dce-discord".to_string(),
        command: std::path::PathBuf::from(env!("CARGO_BIN_EXE_dce")),
        args: vec![
            "mcp-server".to_string(),
            "--vault-path".to_string(),
            vault_path.to_string_lossy().into_owned(),
            "--cache-path".to_string(),
            cache_path.to_string_lossy().into_owned(),
            "--vault-secret".to_string(),
            "k".to_string(),
            "--api-base".to_string(),
            base_url.clone(),
            "--export-dir".to_string(),
            export_dir.to_string_lossy().into_owned(),
        ],
        env: Vec::new(),
    };

    let profile = AcpProfile::resolve(
        AcpBackend::Agy,
        Some(&mock_acp),
        mcp_spec.clone(),
        dir.path().to_path_buf(),
        30,
    )
    .unwrap();
    let acp = Arc::new(AcpClient::new(profile));
    let bot_client = DiscordClient::with_base_url(
        &base_url,
        "control-bot-token",
        RateLimitPreference::RespectAll,
    )
    .unwrap();
    let mut owners = HashSet::new();
    owners.insert(Snowflake(42));
    let mut control_guilds = HashSet::new();
    control_guilds.insert(Snowflake(1000));

    let rt = Arc::new(BotRuntime::new(
        bot_client,
        owners,
        control_guilds,
        Arc::clone(&vault),
        mcp_spec,
        acp,
        3600,
        30,
    ));

    let ignored_msg = Message::from_json(&json!({
        "id": "5555",
        "type": 0,
        "timestamp": "2025-06-01T12:00:00Z",
        "content": "<@9000> cari postgres",
        "author": {"id": "42", "username": "owner", "discriminator": "0", "bot": false}
    }));
    rt.handle_incoming_message(Snowflake(9000), Snowflake(7771), Some(Snowflake(777)), ignored_msg)
        .await;
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
    assert!(control_replies.lock().await.is_empty());

    let valid_msg = Message::from_json(&json!({
        "id": "5556",
        "type": 0,
        "timestamp": "2025-06-01T12:01:00Z",
        "content": "<@9000> ambil dari External Server Y, cari tentang postgres dan export ke html",
        "author": {"id": "42", "username": "owner", "discriminator": "0", "bot": false}
    }));
    rt.handle_incoming_message(Snowflake(9000), Snowflake(1001), Some(Snowflake(1000)), valid_msg)
        .await;

    for _ in 0..80 {
        if control_replies.lock().await.len() >= 2 && !uploaded_files.lock().await.is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    assert!(!*bot_attempted_external.lock().await);
    let replies = control_replies.lock().await;
    assert!(replies.len() >= 2);
    assert!(replies.last().unwrap().contains("External Server Y"));
    assert!(replies.last().unwrap().contains("https://discord.com/channels/2000/2001/7001"));
    let uploads = uploaded_files.lock().await;
    assert_eq!(uploads.len(), 1);
    assert!(uploads[0].contains(".html"));

    rt.shutdown().await;
}

#[test]
fn test_cli_parser_all_commands_and_flags() {
    let args = |parts: &[&str]| parts.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();

    match parse_from_slice(&args(&["--version"])) {
        ParseOutcome::PrintAndExit(s) => assert!(s.starts_with("dce ")),
        other => panic!("unexpected: {other:?}"),
    }

    match parse_from_slice(&args(&[
        "export",
        "-c",
        "100",
        "--channel=200",
        "-t",
        "tok",
        "-f",
        "json",
        "-p",
        "10mb",
        "--include-threads",
        "all",
        "--filter",
        "from:alice & has:link",
        "--parallel",
        "4",
        "--reverse",
        "--markdown",
        "false",
        "--media",
        "--reuse-media",
        "--media-dir",
        "/tmp/m",
        "--utc",
        "--fuck-russia",
    ])) {
        ParseOutcome::Command(cmd) => match *cmd {
            Command::Export { export, channels } => {
                assert_eq!(channels, vec![Snowflake(100), Snowflake(200)]);
                assert_eq!(export.discord.token.as_deref(), Some("tok"));
                assert_eq!(export.format, ExportFormat::Json);
                assert_eq!(export.partition, PartitionLimit::FileSizeBytes(10_000_000));
                assert_eq!(export.parallel, 4);
                assert!(export.reverse);
                assert!(!export.markdown);
                assert!(export.media);
                assert!(export.reuse_media);
                assert!(export.utc);
            }
            other => panic!("unexpected: {other:?}"),
        },
        other => panic!("unexpected: {other:?}"),
    }

    match parse_from_slice(&args(&["export", "-c", "invalid"])) {
        ParseOutcome::Error(msg) => assert!(msg.contains("invalid")),
        other => panic!("unexpected: {other:?}"),
    }

    match parse_from_slice(&args(&[
        "exportall",
        "--include-dm=false",
        "--include-guilds",
        "true",
        "--include-vc",
        "false",
        "--data-package",
        "/tmp/pkg.zip",
    ])) {
        ParseOutcome::Command(cmd) => match *cmd {
            Command::Exportall {
                include_dm,
                include_guilds,
                include_vc,
                data_package,
                ..
            } => {
                assert!(!include_dm);
                assert!(include_guilds);
                assert!(!include_vc);
                assert_eq!(data_package.unwrap().to_str().unwrap(), "/tmp/pkg.zip");
            }
            other => panic!("unexpected: {other:?}"),
        },
        other => panic!("unexpected: {other:?}"),
    }
}

#[test]
fn test_cli_live_sync_commands() {
    let bin = env!("CARGO_BIN_EXE_dce");
    let v = std::process::Command::new(bin)
        .arg("--version")
        .output()
        .unwrap();
    assert!(v.status.success());
    assert!(String::from_utf8_lossy(&v.stdout).starts_with("dce "));

    let g = std::process::Command::new(bin)
        .arg("guide")
        .output()
        .unwrap();
    assert!(g.status.success());
    assert!(String::from_utf8_lossy(&g.stdout).contains("DiscordChatExporter"));

    let bad = std::process::Command::new(bin)
        .args(["export", "-c", "invalid"])
        .output()
        .unwrap();
    assert_eq!(bad.status.code(), Some(2));
}

#[tokio::test]
async fn test_full_mcp_tool_suite_scraper_and_scout_bot_planes() {
    use dce::bot::BotConfig;
    use dce::mcp_server::{McpServerConfig, dispatch_tool};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let path = first_line.split_whitespace().nth(1).unwrap_or("/");
                let lower = req.to_ascii_lowercase();
                let is_bot = lower.contains("authorization: bot scout-bot-token");
                let is_user = lower.contains("authorization: scraper-user-token");

                let (status, body) = if path == "/users/@me" {
                    if is_bot {
                        ("200 OK", json!({"id":"901","username":"scoutbot","discriminator":"0","bot":true}).to_string())
                    } else if is_user {
                        ("200 OK", json!({"id":"801","username":"scraper","discriminator":"0","bot":false}).to_string())
                    } else {
                        ("401 Unauthorized", "{}".to_string())
                    }
                } else if path.starts_with("/users/@me/guilds") {
                    if is_bot {
                        ("200 OK", json!([{"id":"300","name":"Bot Guild","icon":null}]).to_string())
                    } else if is_user {
                        ("200 OK", json!([{"id":"300","name":"Bot Guild","icon":null},{"id":"400","name":"User Only Guild","icon":null}]).to_string())
                    } else {
                        ("401 Unauthorized", "{}".to_string())
                    }
                } else if path == "/guilds/300" {
                    ("200 OK", json!({"id":"300","name":"Bot Guild","icon":null}).to_string())
                } else if path == "/guilds/300/channels" {
                    ("200 OK", json!([{"id":"301","type":0,"guild_id":"300","name":"bot-chat","position":0,"last_message_id":"9003"}]).to_string())
                } else if path == "/guilds/300/threads/active" {
                    ("200 OK", json!({"threads":[{"id":"302","type":11,"guild_id":"300","parent_id":"301","name":"incident-thread","last_message_id":"9010"}]}).to_string())
                } else if path.starts_with("/channels/301/threads/search") {
                    ("200 OK", json!({"threads":[{"id":"302","type":11,"guild_id":"300","parent_id":"301","name":"incident-thread","last_message_id":"9010"}],"has_more":false}).to_string())
                } else if path == "/channels/301" {
                    ("200 OK", json!({"id":"301","type":0,"guild_id":"300","name":"bot-chat","position":0,"last_message_id":"9003"}).to_string())
                } else if path == "/channels/401" {
                    if is_bot {
                        ("403 Forbidden", json!({"message":"Missing Access"}).to_string())
                    } else {
                        ("200 OK", json!({"id":"401","type":0,"guild_id":"400","name":"private-user","position":0,"last_message_id":"9501"}).to_string())
                    }
                } else if path.starts_with("/channels/301/messages") {
                    ("200 OK", json!([
                        {"id":"9003","type":0,"timestamp":"2025-07-01T10:02:00Z","content":"after context msg","author":{"id":"12","username":"bob","discriminator":"0","bot":false}},
                        {"id":"9002","type":0,"timestamp":"2025-07-01T10:01:00Z","content":"anchor kafka alert","author":{"id":"11","username":"alice","discriminator":"0","bot":false}},
                        {"id":"9001","type":0,"timestamp":"2025-07-01T10:00:00Z","content":"before context msg","author":{"id":"12","username":"bob","discriminator":"0","bot":false}}
                    ]).to_string())
                } else if path.starts_with("/channels/401/messages") {
                    if is_bot {
                        ("403 Forbidden", json!({"message":"Missing Access"}).to_string())
                    } else {
                        ("200 OK", json!([
                            {"id":"9501","type":0,"timestamp":"2025-07-01T11:00:00Z","content":"secret user redis migration","author":{"id":"13","username":"carol","discriminator":"0","bot":false}}
                        ]).to_string())
                    }
                } else {
                    ("404 Not Found", "{}".to_string())
                };

                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });

    let dir = TempDir::new().unwrap();
    let vault_path = dir.path().join("vault.json");
    let cache_path = dir.path().join("cache.db");
    let bot_cfg_path = dir.path().join("bot.json");

    let vault = AccountVault::open(vault_path.clone(), Some("k".into())).unwrap();
    vault.add_account("main", "scraper-user-token").unwrap();

    let bot_cfg = BotConfig {
        bot_token: "scout-bot-token".to_string(),
        owner_ids: vec!["42".to_string()],
        control_guild_ids: vec!["300".to_string()],
        ai_backend: AcpBackend::Auto,
        ai_bin: None,
        ai_timeout_secs: 60,
        session_ttl_secs: 3600,
    };
    bot_cfg.save(&bot_cfg_path).unwrap();

    let cfg = McpServerConfig {
        vault_path,
        cache_path,
        vault_secret: Some("k".into()),
        api_base_override: Some(format!("http://{addr}/")),
        export_dir: dir.path().join("exports"),
        bot_config_path: Some(bot_cfg_path),
    };

    let servers = dispatch_tool(&cfg, &vault, "discord_list_servers", &json!({}))
        .await
        .unwrap();
    assert!(servers["guilds"].as_array().unwrap().len() >= 2);

    let threads = dispatch_tool(&cfg, &vault, "discord_list_threads", &json!({"guild_id": "300"}))
        .await
        .unwrap();
    assert_eq!(threads["channels"][0]["name"], "incident-thread");

    let bot_chans = dispatch_tool(&cfg, &vault, "discord_bot_list_channels", &json!({}))
        .await
        .unwrap();
    assert_eq!(bot_chans["channels"][0]["name"], "bot-chat");

    let bot_threads = dispatch_tool(
        &cfg,
        &vault,
        "discord_bot_list_threads_live",
        &json!({"guild_id": "300"}),
    )
    .await
    .unwrap();
    assert_eq!(bot_threads["channels"][0]["name"], "incident-thread");

    let bot_live = dispatch_tool(
        &cfg,
        &vault,
        "discord_bot_search_live",
        &json!({"channel_id": "301", "query": "kafka"}),
    )
    .await
    .unwrap();
    assert_eq!(bot_live["hits"].as_array().unwrap().len(), 1);

    let bot_denied = dispatch_tool(
        &cfg,
        &vault,
        "discord_bot_search_live",
        &json!({"channel_id": "401", "query": "redis"}),
    )
    .await;
    assert!(bot_denied.is_err());

    let user_live = dispatch_tool(
        &cfg,
        &vault,
        "discord_search_live",
        &json!({"channel_id": "401", "query": "redis"}),
    )
    .await
    .unwrap();
    assert_eq!(user_live["hits"].as_array().unwrap().len(), 1);

    let db_all = dispatch_tool(&cfg, &vault, "discord_search_database", &json!({"query": "redis"}))
        .await
        .unwrap();
    assert_eq!(db_all["hits"].as_array().unwrap().len(), 1);

    let bot_db_kafka = dispatch_tool(
        &cfg,
        &vault,
        "discord_bot_search_database",
        &json!({"query": "kafka"}),
    )
    .await
    .unwrap();
    assert_eq!(bot_db_kafka["hits"].as_array().unwrap().len(), 1);

    let bot_db_redis = dispatch_tool(
        &cfg,
        &vault,
        "discord_bot_search_database",
        &json!({"query": "redis"}),
    )
    .await
    .unwrap();
    assert_eq!(bot_db_redis["hits"].as_array().unwrap().len(), 0);

    let timeline = dispatch_tool(
        &cfg,
        &vault,
        "discord_read_timeline",
        &json!({"channel_id": "301", "limit": 10}),
    )
    .await
    .unwrap();
    assert_eq!(timeline["messages"].as_array().unwrap().len(), 3);

    let ctx_live = dispatch_tool(
        &cfg,
        &vault,
        "discord_read_context",
        &json!({"channel_id": "301", "message_id": "9002", "limit": 10}),
    )
    .await
    .unwrap();
    assert_eq!(ctx_live["messages"].as_array().unwrap().len(), 3);
    assert_eq!(ctx_live["anchor_message_id"], "9002");

    let ctx_db = dispatch_tool(
        &cfg,
        &vault,
        "discord_read_context",
        &json!({"channel_id": "301", "message_id": "9002", "limit": 10, "source": "db"}),
    )
    .await
    .unwrap();
    assert_eq!(ctx_db["messages"].as_array().unwrap().len(), 3);
}
