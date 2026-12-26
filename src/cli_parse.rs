use std::env;
use std::path::PathBuf;

use crate::acp::AcpBackend;
use crate::export::ExportFormat;
use crate::filter::MessageFilter;
use crate::models::ThreadInclusionMode;
use crate::partition::PartitionLimit;
use crate::snowflake::Snowflake;

#[derive(Debug, Clone)]
pub struct DiscordArgs {
    pub token: Option<String>,
    pub account: Option<String>,
    pub is_bot_token: bool,
    pub respect_rate_limits: bool,
}

impl Default for DiscordArgs {
    fn default() -> Self {
        Self {
            token: env::var("DISCORD_TOKEN").ok().filter(|s| !s.is_empty()),
            account: None,
            is_bot_token: env_bool("DISCORD_TOKEN_BOT"),
            respect_rate_limits: true,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ExportArgs {
    pub discord: DiscordArgs,
    pub output: String,
    pub format: ExportFormat,
    pub after: Option<Snowflake>,
    pub before: Option<Snowflake>,
    pub partition: PartitionLimit,
    pub include_threads: ThreadInclusionMode,
    pub filter: MessageFilter,
    pub parallel: usize,
    pub reverse: bool,
    pub markdown: bool,
    pub media: bool,
    pub reuse_media: bool,
    pub media_dir: Option<String>,
    pub dateformat: String,
    pub locale: Option<String>,
    pub utc: bool,
    pub suppress_banner: bool,
}

impl Default for ExportArgs {
    fn default() -> Self {
        Self {
            discord: DiscordArgs::default(),
            output: ".".to_string(),
            format: ExportFormat::HtmlDark,
            after: None,
            before: None,
            partition: PartitionLimit::Null,
            include_threads: ThreadInclusionMode::None,
            filter: MessageFilter::Null,
            parallel: 1,
            reverse: false,
            markdown: true,
            media: false,
            reuse_media: false,
            media_dir: None,
            dateformat: "MM/dd/yyyy h:mm tt".to_string(),
            locale: None,
            utc: false,
            suppress_banner: env_bool("FUCK_RUSSIA"),
        }
    }
}

#[derive(Debug)]
pub enum Command {
    Export {
        export: ExportArgs,
        channels: Vec<Snowflake>,
    },
    Exportguild {
        export: ExportArgs,
        guild: Snowflake,
        include_vc: bool,
    },
    Exportdm {
        export: ExportArgs,
    },
    Exportall {
        export: ExportArgs,
        include_dm: bool,
        include_guilds: bool,
        include_vc: bool,
        data_package: Option<PathBuf>,
    },
    Channels {
        discord: DiscordArgs,
        guild: Snowflake,
        include_vc: bool,
        include_threads: ThreadInclusionMode,
    },
    Dm {
        discord: DiscordArgs,
    },
    Guilds {
        discord: DiscordArgs,
    },
    Guide,
    Account {
        action: AccountCommand,
    },
    Bot {
        action: BotCommand,
    },
    McpServer {
        vault_path: Option<PathBuf>,
        cache_path: Option<PathBuf>,
        vault_secret: Option<String>,
        api_base: Option<String>,
        export_dir: Option<PathBuf>,
        bot_config: Option<PathBuf>,
    },
    Bench {
        count: usize,
    },
}

#[derive(Debug)]
pub enum AccountCommand {
    Add { alias: String, token: String },
    List,
    SetDefault { alias: String },
    Remove { alias: String },
    Test { alias: String },
}

#[derive(Debug)]
pub enum BotCommand {
    Init {
        bot_token: String,
        owners: Vec<String>,
        control_guilds: Vec<String>,
        ai: AcpBackend,
        ai_bin: Option<PathBuf>,
    },
    Start {
        config: Option<PathBuf>,
        bot_token: Option<String>,
        owners: Option<Vec<String>>,
        control_guilds: Option<Vec<String>>,
        ai: Option<AcpBackend>,
        ai_bin: Option<PathBuf>,
    },
    InstallSystemd {
        ai: AcpBackend,
        ai_bin: Option<PathBuf>,
    },
}

#[derive(Debug)]
pub enum ParseOutcome {
    Command(Box<Command>),
    PrintAndExit(String),
    Error(String),
}

fn env_bool(name: &str) -> bool {
    env::var(name)
        .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
        .unwrap_or(false)
}

fn env_csv(name: &str) -> Option<Vec<String>> {
    let raw = env::var(name).ok()?;
    let items: Vec<String> = raw
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if items.is_empty() {
        None
    } else {
        Some(items)
    }
}

fn parse_bool_strict(flag: &str, val: &str) -> Result<bool, String> {
    match val.trim().to_ascii_lowercase().as_str() {
        "true" | "1" => Ok(true),
        "false" | "0" => Ok(false),
        _ => Err(format!(
            "error: invalid value '{val}' for '{flag}': expected true or false"
        )),
    }
}

fn split_flag(arg: &str) -> (&str, Option<&str>) {
    if arg.starts_with("--")
        && let Some((k, v)) = arg.split_once('=')
    {
        return (k, Some(v));
    }
    (arg, None)
}

fn next_value(args: &[String], idx: &mut usize, inline: Option<&str>, flag: &str) -> Result<String, String> {
    if let Some(v) = inline {
        return Ok(v.to_string());
    }
    *idx += 1;
    args.get(*idx)
        .cloned()
        .ok_or_else(|| format!("error: a value is required for '{flag}' but none was supplied"))
}

fn try_consume_discord_flag(
    flag: &str,
    inline: Option<&str>,
    args: &[String],
    idx: &mut usize,
    d: &mut DiscordArgs,
) -> Result<bool, String> {
    match flag {
        "-t" | "--token" => {
            d.token = Some(next_value(args, idx, inline, flag)?);
            Ok(true)
        }
        "--account" => {
            d.account = Some(next_value(args, idx, inline, flag)?);
            Ok(true)
        }
        "-b" | "--bot" => {
            d.is_bot_token = match inline {
                Some(v) => parse_bool_strict(flag, v)?,
                None => true,
            };
            Ok(true)
        }
        "--respect-rate-limits" => {
            let v = next_value(args, idx, inline, flag)?;
            d.respect_rate_limits = parse_bool_strict(flag, &v)?;
            Ok(true)
        }
        _ => Ok(false),
    }
}

fn try_consume_export_flag(
    flag: &str,
    inline: Option<&str>,
    args: &[String],
    idx: &mut usize,
    e: &mut ExportArgs,
) -> Result<bool, String> {
    if try_consume_discord_flag(flag, inline, args, idx, &mut e.discord)? {
        return Ok(true);
    }
    match flag {
        "-o" | "--output" => {
            e.output = next_value(args, idx, inline, flag)?;
            Ok(true)
        }
        "-f" | "--format" => {
            let v = next_value(args, idx, inline, flag)?;
            e.format = v
                .parse::<ExportFormat>()
                .map_err(|err| format!("error: invalid value '{v}' for '{flag}': {err}"))?;
            Ok(true)
        }
        "--after" => {
            let v = next_value(args, idx, inline, flag)?;
            e.after = Some(
                v.parse::<Snowflake>()
                    .map_err(|err| format!("error: invalid value '{v}' for '{flag}': {err}"))?,
            );
            Ok(true)
        }
        "--before" => {
            let v = next_value(args, idx, inline, flag)?;
            e.before = Some(
                v.parse::<Snowflake>()
                    .map_err(|err| format!("error: invalid value '{v}' for '{flag}': {err}"))?,
            );
            Ok(true)
        }
        "-p" | "--partition" => {
            let v = next_value(args, idx, inline, flag)?;
            e.partition = v
                .parse::<PartitionLimit>()
                .map_err(|err| format!("error: invalid value '{v}' for '{flag}': {err}"))?;
            Ok(true)
        }
        "--include-threads" => {
            let v = next_value(args, idx, inline, flag)?;
            e.include_threads = ThreadInclusionMode::parse_loose(&v)
                .map_err(|err| format!("error: invalid value '{v}' for '{flag}': {err}"))?;
            Ok(true)
        }
        "--filter" => {
            let v = next_value(args, idx, inline, flag)?;
            e.filter = MessageFilter::parse(&v)
                .map_err(|err| format!("error: invalid value '{v}' for '{flag}': {err}"))?;
            Ok(true)
        }
        "--parallel" => {
            let v = next_value(args, idx, inline, flag)?;
            e.parallel = v
                .parse::<usize>()
                .map_err(|err| format!("error: invalid value '{v}' for '{flag}': {err}"))?;
            Ok(true)
        }
        "--reverse" => {
            e.reverse = match inline {
                Some(v) => parse_bool_strict(flag, v)?,
                None => true,
            };
            Ok(true)
        }
        "--markdown" => {
            let v = next_value(args, idx, inline, flag)?;
            e.markdown = parse_bool_strict(flag, &v)?;
            Ok(true)
        }
        "--media" => {
            e.media = match inline {
                Some(v) => parse_bool_strict(flag, v)?,
                None => true,
            };
            Ok(true)
        }
        "--reuse-media" => {
            e.reuse_media = match inline {
                Some(v) => parse_bool_strict(flag, v)?,
                None => true,
            };
            Ok(true)
        }
        "--media-dir" => {
            e.media_dir = Some(next_value(args, idx, inline, flag)?);
            Ok(true)
        }
        "--dateformat" => {
            e.dateformat = next_value(args, idx, inline, flag)?;
            Ok(true)
        }
        "--locale" => {
            e.locale = Some(next_value(args, idx, inline, flag)?);
            Ok(true)
        }
        "--utc" => {
            e.utc = match inline {
                Some(v) => parse_bool_strict(flag, v)?,
                None => true,
            };
            Ok(true)
        }
        "--fuck-russia" => {
            e.suppress_banner = match inline {
                Some(v) => parse_bool_strict(flag, v)?,
                None => true,
            };
            Ok(true)
        }
        _ => Ok(false),
    }
}

pub fn parse_from_slice(args: &[String]) -> ParseOutcome {
    if args.is_empty() {
        return ParseOutcome::Error(root_help());
    }
    match args[0].as_str() {
        "-V" | "--version" => {
            return ParseOutcome::PrintAndExit(format!("dce {}", env!("CARGO_PKG_VERSION")));
        }
        "-h" | "--help" => return ParseOutcome::PrintAndExit(root_help()),
        "help" => {
            let topic = args.get(1).map(String::as_str).unwrap_or("");
            return ParseOutcome::PrintAndExit(subcommand_help(topic));
        }
        _ => {}
    }

    let sub = args[0].as_str();
    let rest = &args[1..];
    if rest.iter().any(|a| a == "-h" || a == "--help") {
        return ParseOutcome::PrintAndExit(subcommand_help(sub));
    }

    match parse_subcommand(sub, rest) {
        Ok(cmd) => ParseOutcome::Command(Box::new(cmd)),
        Err(msg) => ParseOutcome::Error(msg),
    }
}

pub fn parse_env_args() -> ParseOutcome {
    let args: Vec<String> = env::args().skip(1).collect();
    parse_from_slice(&args)
}

fn parse_subcommand(sub: &str, args: &[String]) -> Result<Command, String> {
    match sub {
        "guide" => Ok(Command::Guide),
        "guilds" => {
            let mut d = DiscordArgs::default();
            let mut i = 0;
            while i < args.len() {
                let (flag, inline) = split_flag(&args[i]);
                if !try_consume_discord_flag(flag, inline, args, &mut i, &mut d)? {
                    return Err(format!("error: unexpected argument '{}' found", args[i]));
                }
                i += 1;
            }
            Ok(Command::Guilds { discord: d })
        }
        "dm" => {
            let mut d = DiscordArgs::default();
            let mut i = 0;
            while i < args.len() {
                let (flag, inline) = split_flag(&args[i]);
                if !try_consume_discord_flag(flag, inline, args, &mut i, &mut d)? {
                    return Err(format!("error: unexpected argument '{}' found", args[i]));
                }
                i += 1;
            }
            Ok(Command::Dm { discord: d })
        }
        "channels" => {
            let mut d = DiscordArgs::default();
            let mut guild: Option<Snowflake> = None;
            let mut include_vc = true;
            let mut include_threads = ThreadInclusionMode::None;
            let mut i = 0;
            while i < args.len() {
                let (flag, inline) = split_flag(&args[i]);
                if try_consume_discord_flag(flag, inline, args, &mut i, &mut d)? {
                    i += 1;
                    continue;
                }
                match flag {
                    "-g" | "--guild" => {
                        let v = next_value(args, &mut i, inline, flag)?;
                        guild = Some(v.parse::<Snowflake>().map_err(|e| {
                            format!("error: invalid value '{v}' for '--guild <GUILD>': {e}")
                        })?);
                    }
                    "--include-vc" => {
                        let v = next_value(args, &mut i, inline, flag)?;
                        include_vc = parse_bool_strict(flag, &v)?;
                    }
                    "--include-threads" => {
                        let v = next_value(args, &mut i, inline, flag)?;
                        include_threads = ThreadInclusionMode::parse_loose(&v)
                            .map_err(|e| format!("error: invalid value '{v}' for '{flag}': {e}"))?;
                    }
                    _ => return Err(format!("error: unexpected argument '{}' found", args[i])),
                }
                i += 1;
            }
            let guild = guild.ok_or_else(|| {
                "error: the following required arguments were not provided:\n  --guild <GUILD>"
                    .to_string()
            })?;
            Ok(Command::Channels {
                discord: d,
                guild,
                include_vc,
                include_threads,
            })
        }
        "export" => {
            let mut export = ExportArgs::default();
            let mut channels = Vec::new();
            let mut i = 0;
            while i < args.len() {
                let (flag, inline) = split_flag(&args[i]);
                if try_consume_export_flag(flag, inline, args, &mut i, &mut export)? {
                    i += 1;
                    continue;
                }
                match flag {
                    "-c" | "--channel" => {
                        let v = next_value(args, &mut i, inline, flag)?;
                        let sf = v.parse::<Snowflake>().map_err(|e| {
                            format!("error: invalid value '{v}' for '--channel <CHANNELS>': {e}")
                        })?;
                        channels.push(sf);
                    }
                    _ => return Err(format!("error: unexpected argument '{}' found", args[i])),
                }
                i += 1;
            }
            if channels.is_empty() {
                return Err(
                    "error: the following required arguments were not provided:\n  --channel <CHANNELS>"
                        .to_string(),
                );
            }
            Ok(Command::Export { export, channels })
        }
        "exportguild" => {
            let mut export = ExportArgs::default();
            let mut guild: Option<Snowflake> = None;
            let mut include_vc = true;
            let mut i = 0;
            while i < args.len() {
                let (flag, inline) = split_flag(&args[i]);
                if try_consume_export_flag(flag, inline, args, &mut i, &mut export)? {
                    i += 1;
                    continue;
                }
                match flag {
                    "-g" | "--guild" => {
                        let v = next_value(args, &mut i, inline, flag)?;
                        guild = Some(v.parse::<Snowflake>().map_err(|e| {
                            format!("error: invalid value '{v}' for '--guild <GUILD>': {e}")
                        })?);
                    }
                    "--include-vc" => {
                        let v = next_value(args, &mut i, inline, flag)?;
                        include_vc = parse_bool_strict(flag, &v)?;
                    }
                    _ => return Err(format!("error: unexpected argument '{}' found", args[i])),
                }
                i += 1;
            }
            let guild = guild.ok_or_else(|| {
                "error: the following required arguments were not provided:\n  --guild <GUILD>"
                    .to_string()
            })?;
            Ok(Command::Exportguild {
                export,
                guild,
                include_vc,
            })
        }
        "exportdm" => {
            let mut export = ExportArgs::default();
            let mut i = 0;
            while i < args.len() {
                let (flag, inline) = split_flag(&args[i]);
                if !try_consume_export_flag(flag, inline, args, &mut i, &mut export)? {
                    return Err(format!("error: unexpected argument '{}' found", args[i]));
                }
                i += 1;
            }
            Ok(Command::Exportdm { export })
        }
        "exportall" => {
            let mut export = ExportArgs::default();
            let mut include_dm = true;
            let mut include_guilds = true;
            let mut include_vc = true;
            let mut data_package = None;
            let mut i = 0;
            while i < args.len() {
                let (flag, inline) = split_flag(&args[i]);
                if try_consume_export_flag(flag, inline, args, &mut i, &mut export)? {
                    i += 1;
                    continue;
                }
                match flag {
                    "--include-dm" => {
                        let v = next_value(args, &mut i, inline, flag)?;
                        include_dm = parse_bool_strict(flag, &v)?;
                    }
                    "--include-guilds" => {
                        let v = next_value(args, &mut i, inline, flag)?;
                        include_guilds = parse_bool_strict(flag, &v)?;
                    }
                    "--include-vc" => {
                        let v = next_value(args, &mut i, inline, flag)?;
                        include_vc = parse_bool_strict(flag, &v)?;
                    }
                    "--data-package" => {
                        data_package = Some(PathBuf::from(next_value(args, &mut i, inline, flag)?));
                    }
                    _ => return Err(format!("error: unexpected argument '{}' found", args[i])),
                }
                i += 1;
            }
            Ok(Command::Exportall {
                export,
                include_dm,
                include_guilds,
                include_vc,
                data_package,
            })
        }
        "account" => parse_account(args),
        "bot" => parse_bot(args),
        "mcp-server" => {
            let mut vault_path = None;
            let mut cache_path = None;
            let mut vault_secret = None;
            let mut api_base = None;
            let mut export_dir = None;
            let mut bot_config = None;
            let mut i = 0;
            while i < args.len() {
                let (flag, inline) = split_flag(&args[i]);
                match flag {
                    "--vault-path" => {
                        vault_path = Some(PathBuf::from(next_value(args, &mut i, inline, flag)?));
                    }
                    "--cache-path" => {
                        cache_path = Some(PathBuf::from(next_value(args, &mut i, inline, flag)?));
                    }
                    "--vault-secret" => {
                        vault_secret = Some(next_value(args, &mut i, inline, flag)?);
                    }
                    "--api-base" => {
                        api_base = Some(next_value(args, &mut i, inline, flag)?);
                    }
                    "--export-dir" => {
                        export_dir = Some(PathBuf::from(next_value(args, &mut i, inline, flag)?));
                    }
                    "--bot-config" => {
                        bot_config = Some(PathBuf::from(next_value(args, &mut i, inline, flag)?));
                    }
                    _ => return Err(format!("error: unexpected argument '{}' found", args[i])),
                }
                i += 1;
            }
            Ok(Command::McpServer {
                vault_path,
                cache_path,
                vault_secret,
                api_base,
                export_dir,
                bot_config,
            })
        }
        "bench" => {
            let mut count = 10_000usize;
            let mut i = 0;
            while i < args.len() {
                let (flag, inline) = split_flag(&args[i]);
                match flag {
                    "--count" => {
                        let v = next_value(args, &mut i, inline, flag)?;
                        count = v
                            .parse::<usize>()
                            .map_err(|e| format!("error: invalid value '{v}' for '--count': {e}"))?;
                    }
                    _ => return Err(format!("error: unexpected argument '{}' found", args[i])),
                }
                i += 1;
            }
            Ok(Command::Bench { count })
        }
        other => Err(format!(
            "error: unrecognized subcommand '{other}'\n\nFor more information, try '--help'."
        )),
    }
}

fn parse_account(args: &[String]) -> Result<Command, String> {
    let Some(sub) = args.first().map(String::as_str) else {
        return Err(subcommand_help("account"));
    };
    let rest = &args[1..];
    let action = match sub {
        "add" => {
            let mut alias: Option<String> = None;
            let mut token = env::var("DISCORD_TOKEN").ok().filter(|s| !s.is_empty());
            let mut i = 0;
            while i < rest.len() {
                let (flag, inline) = split_flag(&rest[i]);
                match flag {
                    "-t" | "--token" => token = Some(next_value(rest, &mut i, inline, flag)?),
                    other if !other.starts_with('-') && alias.is_none() => {
                        alias = Some(other.to_string());
                    }
                    _ => return Err(format!("error: unexpected argument '{}' found", rest[i])),
                }
                i += 1;
            }
            let alias = alias.ok_or_else(|| "error: missing <ALIAS> for 'account add'".to_string())?;
            let token = token.ok_or_else(|| {
                "error: missing --token <TOKEN> (or DISCORD_TOKEN) for 'account add'".to_string()
            })?;
            AccountCommand::Add { alias, token }
        }
        "list" => AccountCommand::List,
        "set-default" => {
            let alias = rest
                .first()
                .cloned()
                .ok_or_else(|| "error: missing <ALIAS> for 'account set-default'".to_string())?;
            AccountCommand::SetDefault { alias }
        }
        "remove" => {
            let alias = rest
                .first()
                .cloned()
                .ok_or_else(|| "error: missing <ALIAS> for 'account remove'".to_string())?;
            AccountCommand::Remove { alias }
        }
        "test" => {
            let alias = rest
                .first()
                .cloned()
                .ok_or_else(|| "error: missing <ALIAS> for 'account test'".to_string())?;
            AccountCommand::Test { alias }
        }
        other => return Err(format!("error: unrecognized account subcommand '{other}'")),
    };
    Ok(Command::Account { action })
}

fn parse_bot(args: &[String]) -> Result<Command, String> {
    let Some(sub) = args.first().map(String::as_str) else {
        return Err(subcommand_help("bot"));
    };
    let rest = &args[1..];
    let action = match sub {
        "init" => {
            let mut bot_token = env::var("BOT_TOKEN").ok().filter(|s| !s.is_empty());
            let mut owners = env_csv("BOT_OWNER_IDS").unwrap_or_default();
            let mut control_guilds = env_csv("CONTROL_GUILD_IDS").unwrap_or_default();
            let mut ai = env::var("AI_CLI_BACKEND")
                .ok()
                .and_then(|s| s.parse::<AcpBackend>().ok())
                .unwrap_or(AcpBackend::Auto);
            let mut ai_bin = env::var("AI_CLI_BIN")
                .ok()
                .filter(|s| !s.is_empty())
                .map(PathBuf::from);
            let mut i = 0;
            while i < rest.len() {
                let (flag, inline) = split_flag(&rest[i]);
                match flag {
                    "--bot-token" => bot_token = Some(next_value(rest, &mut i, inline, flag)?),
                    "--owners" => {
                        let v = next_value(rest, &mut i, inline, flag)?;
                        owners = v
                            .split(',')
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty())
                            .collect();
                    }
                    "--control-guilds" => {
                        let v = next_value(rest, &mut i, inline, flag)?;
                        control_guilds = v
                            .split(',')
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty())
                            .collect();
                    }
                    "--ai" => {
                        let v = next_value(rest, &mut i, inline, flag)?;
                        ai = v
                            .parse::<AcpBackend>()
                            .map_err(|e| format!("error: invalid value '{v}' for '--ai': {e}"))?;
                    }
                    "--ai-bin" => {
                        ai_bin = Some(PathBuf::from(next_value(rest, &mut i, inline, flag)?));
                    }
                    _ => return Err(format!("error: unexpected argument '{}' found", rest[i])),
                }
                i += 1;
            }
            let bot_token = bot_token.ok_or_else(|| {
                "error: missing --bot-token <BOT_TOKEN> (or BOT_TOKEN) for 'bot init'".to_string()
            })?;
            BotCommand::Init {
                bot_token,
                owners,
                control_guilds,
                ai,
                ai_bin,
            }
        }
        "start" => {
            let mut config = None;
            let mut bot_token = env::var("BOT_TOKEN").ok().filter(|s| !s.is_empty());
            let mut owners = env_csv("BOT_OWNER_IDS");
            let mut control_guilds = env_csv("CONTROL_GUILD_IDS");
            let mut ai = env::var("AI_CLI_BACKEND")
                .ok()
                .and_then(|s| s.parse::<AcpBackend>().ok());
            let mut ai_bin = env::var("AI_CLI_BIN")
                .ok()
                .filter(|s| !s.is_empty())
                .map(PathBuf::from);
            let mut i = 0;
            while i < rest.len() {
                let (flag, inline) = split_flag(&rest[i]);
                match flag {
                    "--config" => {
                        config = Some(PathBuf::from(next_value(rest, &mut i, inline, flag)?));
                    }
                    "--bot-token" => bot_token = Some(next_value(rest, &mut i, inline, flag)?),
                    "--owners" => {
                        let v = next_value(rest, &mut i, inline, flag)?;
                        owners = Some(
                            v.split(',')
                                .map(|s| s.trim().to_string())
                                .filter(|s| !s.is_empty())
                                .collect(),
                        );
                    }
                    "--control-guilds" => {
                        let v = next_value(rest, &mut i, inline, flag)?;
                        control_guilds = Some(
                            v.split(',')
                                .map(|s| s.trim().to_string())
                                .filter(|s| !s.is_empty())
                                .collect(),
                        );
                    }
                    "--ai" => {
                        let v = next_value(rest, &mut i, inline, flag)?;
                        ai = Some(
                            v.parse::<AcpBackend>()
                                .map_err(|e| format!("error: invalid value '{v}' for '--ai': {e}"))?,
                        );
                    }
                    "--ai-bin" => {
                        ai_bin = Some(PathBuf::from(next_value(rest, &mut i, inline, flag)?));
                    }
                    _ => return Err(format!("error: unexpected argument '{}' found", rest[i])),
                }
                i += 1;
            }
            BotCommand::Start {
                config,
                bot_token,
                owners,
                control_guilds,
                ai,
                ai_bin,
            }
        }
        "install-systemd" => {
            let mut ai = env::var("AI_CLI_BACKEND")
                .ok()
                .and_then(|s| s.parse::<AcpBackend>().ok())
                .unwrap_or(AcpBackend::Auto);
            let mut ai_bin = env::var("AI_CLI_BIN")
                .ok()
                .filter(|s| !s.is_empty())
                .map(PathBuf::from);
            let mut i = 0;
            while i < rest.len() {
                let (flag, inline) = split_flag(&rest[i]);
                match flag {
                    "--ai" => {
                        let v = next_value(rest, &mut i, inline, flag)?;
                        ai = v
                            .parse::<AcpBackend>()
                            .map_err(|e| format!("error: invalid value '{v}' for '--ai': {e}"))?;
                    }
                    "--ai-bin" => {
                        ai_bin = Some(PathBuf::from(next_value(rest, &mut i, inline, flag)?));
                    }
                    _ => return Err(format!("error: unexpected argument '{}' found", rest[i])),
                }
                i += 1;
            }
            BotCommand::InstallSystemd { ai, ai_bin }
        }
        other => return Err(format!("error: unrecognized bot subcommand '{other}'")),
    };
    Ok(Command::Bot { action })
}

fn root_help() -> String {
    "Hyper-optimized Linux DiscordChatExporter CLI + AI Bot\n\nUsage: dce <COMMAND>\n\nCommands:\n  export\n  exportguild\n  exportdm\n  exportall\n  channels\n  dm\n  guilds\n  guide\n  account\n  bot\n  mcp-server\n  bench\n  help\n\nOptions:\n  -h, --help     Print help\n  -V, --version  Print version"
        .to_string()
}

fn subcommand_help(sub: &str) -> String {
    match sub {
        "export" => "Usage: dce export [OPTIONS] --channel <CHANNELS>\n\nOptions:\n  -t, --token <TOKEN>          [env: DISCORD_TOKEN]\n      --account <ACCOUNT>\n  -b, --bot                    [env: DISCORD_TOKEN_BOT]\n      --respect-rate-limits <true|false> [default: true]\n  -o, --output <OUTPUT>        [default: .]\n  -f, --format <FORMAT>        [default: HtmlDark]\n      --after <AFTER>\n      --before <BEFORE>\n  -p, --partition <PARTITION>\n      --include-threads <none|active|all> [default: none]\n      --filter <FILTER>\n      --parallel <PARALLEL>    [default: 1]\n      --reverse\n      --markdown <true|false>  [default: true]\n      --media\n      --reuse-media\n      --media-dir <MEDIA_DIR>\n      --dateformat <DATEFORMAT>\n      --locale <LOCALE>\n      --utc\n      --fuck-russia            [env: FUCK_RUSSIA]\n  -c, --channel <CHANNELS>\n  -h, --help".to_string(),
        "exportguild" => "Usage: dce exportguild [OPTIONS] --guild <GUILD>\n\nOptions:\n  -g, --guild <GUILD>\n      --include-vc <true|false> [default: true]\n  (plus all export options)".to_string(),
        "exportdm" => "Usage: dce exportdm [OPTIONS]\n  (accepts all export options)".to_string(),
        "exportall" => "Usage: dce exportall [OPTIONS]\n\nOptions:\n      --include-dm <true|false>     [default: true]\n      --include-guilds <true|false> [default: true]\n      --include-vc <true|false>     [default: true]\n      --data-package <ZIP>\n  (plus all export options)".to_string(),
        "channels" => "Usage: dce channels [OPTIONS] --guild <GUILD>\n\nOptions:\n  -g, --guild <GUILD>\n      --include-vc <true|false> [default: true]\n      --include-threads <none|active|all> [default: none]".to_string(),
        "account" => "Usage: dce account <COMMAND>\n\nCommands:\n  add <ALIAS> -t <TOKEN>\n  list\n  set-default <ALIAS>\n  remove <ALIAS>\n  test <ALIAS>".to_string(),
        "bot" => "Usage: dce bot <COMMAND>\n\nCommands:\n  init --bot-token <TOKEN> --owners <IDS> [--control-guilds <IDS>] [--ai auto|agy|claude] [--ai-bin <PATH>]\n  start [--config <PATH>] [--bot-token <TOKEN>] [--owners <IDS>] [--control-guilds <IDS>] [--ai auto|agy|claude] [--ai-bin <PATH>]\n  install-systemd [--ai auto|agy|claude] [--ai-bin <PATH>]".to_string(),
        "mcp-server" => "Usage: dce mcp-server [OPTIONS]\n\nOptions:\n      --vault-path <PATH>\n      --cache-path <PATH>\n      --vault-secret <SECRET>\n      --api-base <URL>\n      --export-dir <PATH>".to_string(),
        "bench" => "Usage: dce bench [--count <N>]".to_string(),
        _ => root_help(),
    }
}
