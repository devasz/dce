use std::borrow::Cow;
use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};
use std::path::{Path, PathBuf};
use std::str::FromStr;

#[derive(Default)]
struct SnowflakeHasher(u64);

impl Hasher for SnowflakeHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = self.0.wrapping_mul(0x517c_c1b7_2722_0a95).wrapping_add(b as u64);
        }
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.0 = i.wrapping_mul(0x517c_c1b7_2722_0a95);
    }
}

type SnowflakeMap<V> = HashMap<Snowflake, V, BuildHasherDefault<SnowflakeHasher>>;

use crate::assets::{ExportAssetDownloader, encode_file_path_for_html, escape_file_name};
use crate::discord::DiscordClient;
use crate::error::{DceError, Result};
use crate::fast_writer::{FastWriter, write_csv_escaped_bytes, write_json_escaped_bytes};
use crate::filter::MessageFilter;
use crate::markdown::{self, MentionResolver};
use crate::models::{Channel, Guild, Member, Message, Role, image_cdn};
use crate::partition::{PartitionLimit, partition_file_path};
use crate::snowflake::Snowflake;
use crate::time::Timestamp;

const PLAIN_BORDER: &str = "==============================================================";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ExportFormat {
    PlainText,
    #[default]
    HtmlDark,
    HtmlLight,
    Csv,
    Json,
}

impl ExportFormat {
    pub fn file_extension(self) -> &'static str {
        match self {
            Self::PlainText => "txt",
            Self::HtmlDark | Self::HtmlLight => "html",
            Self::Csv => "csv",
            Self::Json => "json",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::PlainText => "TXT",
            Self::HtmlDark => "HTML (Dark)",
            Self::HtmlLight => "HTML (Light)",
            Self::Csv => "CSV",
            Self::Json => "JSON",
        }
    }
}

impl FromStr for ExportFormat {
    type Err = DceError;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "plaintext" | "txt" | "plain" => Ok(Self::PlainText),
            "htmldark" | "html" | "dark" => Ok(Self::HtmlDark),
            "htmllight" | "light" => Ok(Self::HtmlLight),
            "csv" => Ok(Self::Csv),
            "json" => Ok(Self::Json),
            _ => Err(DceError::InvalidInput(format!("Unknown export format '{s}'"))),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ExportRequest {
    pub guild: Guild,
    pub channel: Channel,
    pub output_file_path: PathBuf,
    pub output_dir_path: PathBuf,
    pub assets_dir_path: PathBuf,
    pub format: ExportFormat,
    pub after: Option<Snowflake>,
    pub before: Option<Snowflake>,
    pub partition_limit: PartitionLimit,
    pub message_filter: MessageFilter,
    pub is_reverse_message_order: bool,
    pub should_format_markdown: bool,
    pub should_download_assets: bool,
    pub should_reuse_assets: bool,
    pub locale: Option<String>,
    pub is_utc_normalization_enabled: bool,
}

impl ExportRequest {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        guild: Guild,
        channel: Channel,
        output_path: &str,
        assets_dir_path: Option<&str>,
        format: ExportFormat,
        after: Option<Snowflake>,
        before: Option<Snowflake>,
        partition_limit: PartitionLimit,
        message_filter: MessageFilter,
        is_reverse_message_order: bool,
        should_format_markdown: bool,
        should_download_assets: bool,
        should_reuse_assets: bool,
        locale: Option<String>,
        is_utc_normalization_enabled: bool,
    ) -> Self {
        let output_file_path =
            resolve_output_base_path(&guild, &channel, output_path, format, after, before);
        let output_dir_path = output_file_path
            .parent()
            .map(Path::to_path_buf)
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| PathBuf::from("."));
        let resolved_assets = match assets_dir_path.filter(|s| !s.trim().is_empty()) {
            Some(p) => PathBuf::from(format_path_template(p, &guild, &channel, after, before)),
            None => PathBuf::from(format!("{}_Files", output_file_path.display())),
        };
        Self {
            guild,
            channel,
            output_file_path,
            output_dir_path,
            assets_dir_path: resolved_assets,
            format,
            after,
            before,
            partition_limit,
            message_filter,
            is_reverse_message_order,
            should_format_markdown,
            should_download_assets,
            should_reuse_assets,
            locale,
            is_utc_normalization_enabled,
        }
    }
}

pub fn default_output_file_name(
    guild: &Guild,
    channel: &Channel,
    format: ExportFormat,
    after: Option<Snowflake>,
    before: Option<Snowflake>,
) -> String {
    let mut name = String::new();
    name.push_str(&guild.name);
    if let Some(ref p) = channel.parent {
        name.push_str(" - ");
        name.push_str(&p.name);
    }
    name.push_str(" - ");
    name.push_str(&channel.name);
    name.push_str(" [");
    name.push_str(&channel.id.to_string());
    name.push(']');
    if after.is_some() || before.is_some() {
        name.push_str(" (");
        match (after, before) {
            (Some(a), Some(b)) => {
                name.push_str(&a.to_timestamp().format_date_ymd(true));
                name.push_str(" to ");
                name.push_str(&b.to_timestamp().format_date_ymd(true));
            }
            (Some(a), None) => {
                name.push_str("after ");
                name.push_str(&a.to_timestamp().format_date_ymd(true));
            }
            (None, Some(b)) => {
                name.push_str("before ");
                name.push_str(&b.to_timestamp().format_date_ymd(true));
            }
            (None, None) => {}
        }
        name.push(')');
    }
    name.push('.');
    name.push_str(format.file_extension());
    escape_file_name(&name)
}

pub fn format_path_template(
    template: &str,
    guild: &Guild,
    channel: &Channel,
    after: Option<Snowflake>,
    before: Option<Snowflake>,
) -> String {
    let mut out = String::with_capacity(template.len() + 32);
    let bytes = template.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 1 < bytes.len() {
            let next = bytes[i + 1];
            let replacement = match next {
                b'g' => Some(guild.id.to_string()),
                b'G' => Some(guild.name.clone()),
                b't' => Some(
                    channel
                        .parent
                        .as_ref()
                        .map(|p| p.id.to_string())
                        .unwrap_or_default(),
                ),
                b'T' => Some(
                    channel
                        .parent
                        .as_ref()
                        .map(|p| p.name.clone())
                        .unwrap_or_default(),
                ),
                b'c' => Some(channel.id.to_string()),
                b'C' => Some(channel.name.clone()),
                b'p' => Some(channel.position.unwrap_or(0).to_string()),
                b'P' => Some(
                    channel
                        .parent
                        .as_ref()
                        .and_then(|p| p.position)
                        .unwrap_or(0)
                        .to_string(),
                ),
                b'a' => Some(
                    after
                        .map(|s| s.to_timestamp().format_date_ymd(true))
                        .unwrap_or_default(),
                ),
                b'b' => Some(
                    before
                        .map(|s| s.to_timestamp().format_date_ymd(true))
                        .unwrap_or_default(),
                ),
                b'd' => Some(Timestamp::now().format_date_ymd(false)),
                b'%' => Some("%".to_string()),
                _ => None,
            };
            if let Some(val) = replacement {
                out.push_str(&escape_file_name(&val));
                i += 2;
                continue;
            }
        }
        let ch = template[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

pub fn resolve_output_base_path(
    guild: &Guild,
    channel: &Channel,
    output_path: &str,
    format: ExportFormat,
    after: Option<Snowflake>,
    before: Option<Snowflake>,
) -> PathBuf {
    let formatted = format_path_template(output_path, guild, channel, after, before);
    let actual = PathBuf::from(&formatted);
    let orig_ext = Path::new(output_path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("");
    if actual.is_dir() || output_path.ends_with('/') || orig_ext.trim().is_empty() {
        let file_name = default_output_file_name(guild, channel, format, after, before);
        actual.join(file_name)
    } else {
        actual
    }
}

pub struct ExportContext {
    pub request: ExportRequest,
    members: SnowflakeMap<Option<Member>>,
    channels: SnowflakeMap<Option<Channel>>,
    roles: SnowflakeMap<Role>,
    resolved_assets: HashMap<String, String>,
    downloader: Option<ExportAssetDownloader>,
}

impl ExportContext {
    pub fn new(request: ExportRequest, downloader: Option<ExportAssetDownloader>) -> Self {
        Self {
            request,
            members: SnowflakeMap::default(),
            channels: SnowflakeMap::default(),
            roles: SnowflakeMap::default(),
            resolved_assets: HashMap::new(),
            downloader,
        }
    }

    pub fn insert_member(&mut self, member: Member) {
        self.members.insert(member.user.id, Some(member));
    }

    pub fn insert_channel(&mut self, channel: Channel) {
        self.channels.insert(channel.id, Some(channel));
    }

    pub fn insert_role(&mut self, role: Role) {
        self.roles.insert(role.id, role);
    }

    pub async fn populate_channels_and_roles(&mut self, discord: &DiscordClient) -> Result<()> {
        if let Ok(chans) = discord.get_guild_channels(self.request.guild.id).await {
            for c in chans {
                self.channels.insert(c.id, Some(c));
            }
        }
        if let Ok(roles) = discord.get_guild_roles(self.request.guild.id).await {
            for r in roles {
                self.roles.insert(r.id, r);
            }
        }
        Ok(())
    }

    pub async fn populate_member(
        &mut self,
        discord: &DiscordClient,
        user: &crate::models::User,
    ) -> Result<()> {
        if self.members.contains_key(&user.id) {
            return Ok(());
        }
        let fetched = discord
            .try_get_guild_member(self.request.guild.id, user.id)
            .await
            .ok()
            .flatten();
        let member = fetched.unwrap_or_else(|| Member::create_fallback(user.clone()));
        self.members.insert(user.id, Some(member));
        Ok(())
    }

    #[inline]
    pub fn get_member(&self, id: Snowflake) -> Option<&Member> {
        self.members.get(&id).and_then(|o| o.as_ref())
    }

    pub fn user_roles(&self, id: Snowflake) -> Vec<&Role> {
        let Some(m) = self.get_member(id) else {
            return Vec::new();
        };
        if m.role_ids.is_empty() {
            return Vec::new();
        }
        let mut list: Vec<&Role> = m
            .role_ids
            .iter()
            .filter_map(|rid| self.roles.get(rid))
            .collect();
        list.sort_by_key(|a| std::cmp::Reverse(a.position));
        list
    }

    #[inline]
    pub fn user_color_u32(&self, id: Snowflake) -> Option<u32> {
        let m = self.get_member(id)?;
        if m.role_ids.is_empty() {
            return None;
        }
        let mut best_pos = i32::MIN;
        let mut best_color = None;
        for rid in &m.role_ids {
            if let Some(r) = self.roles.get(rid)
                && let Some(c) = r.color
                && r.position >= best_pos
            {
                best_pos = r.position;
                best_color = Some(c);
            }
        }
        best_color
    }

    pub async fn preload_asset(&mut self, url: &str) {
        if !self.request.should_download_assets || self.resolved_assets.contains_key(url) {
            return;
        }
        let Some(ref dl) = self.downloader else {
            return;
        };
        if let Ok(downloaded) = dl.download(url).await {
            let chosen = relative_or_absolute(&self.request.output_dir_path, &downloaded);
            let encoded = match self.request.format {
                ExportFormat::HtmlDark | ExportFormat::HtmlLight => {
                    encode_file_path_for_html(&chosen)
                }
                _ => chosen.to_string_lossy().into_owned(),
            };
            self.resolved_assets.insert(url.to_string(), encoded);
        }
    }

    pub async fn preload_message_assets(&mut self, msg: &Message) {
        if !self.request.should_download_assets {
            return;
        }
        let avatar = self
            .get_member(msg.author.id)
            .and_then(|m| m.avatar_url.clone())
            .unwrap_or_else(|| msg.author.avatar_url.clone());
        self.preload_asset(&avatar).await;
        for att in &msg.attachments {
            self.preload_asset(&att.url).await;
        }
        for emb in &msg.embeds {
            if let Some(ref th) = emb.thumbnail
                && let Some(u) = th.proxy_url.as_deref().or(th.url.as_deref())
            {
                self.preload_asset(u).await;
            }
            for img in &emb.images {
                if let Some(u) = img.proxy_url.as_deref().or(img.url.as_deref()) {
                    self.preload_asset(u).await;
                }
            }
        }
        for st in &msg.stickers {
            self.preload_asset(&st.source_url()).await;
        }
        for r in &msg.reactions {
            self.preload_asset(&r.emoji.image_url()).await;
        }
    }
}

impl MentionResolver for ExportContext {
    #[inline]
    fn resolve_user_name(&self, id: Snowflake) -> Option<&str> {
        self.get_member(id).map(|m| m.display_name.as_str())
    }

    #[inline]
    fn resolve_channel_name(&self, id: Snowflake) -> Option<&str> {
        self.channels
            .get(&id)
            .and_then(|o| o.as_ref())
            .map(|c| c.name.as_str())
    }

    #[inline]
    fn resolve_role_name(&self, id: Snowflake) -> Option<&str> {
        self.roles.get(&id).map(|r| r.name.as_str())
    }

    #[inline]
    fn resolve_role_color(&self, id: Snowflake) -> Option<u32> {
        self.roles.get(&id).and_then(|r| r.color)
    }

    #[inline]
    fn resolve_asset_url<'a>(&'a self, url: &'a str) -> Cow<'a, str> {
        if self.resolved_assets.is_empty() {
            return Cow::Borrowed(url);
        }
        match self.resolved_assets.get(url) {
            Some(v) => Cow::Borrowed(v.as_str()),
            None => Cow::Borrowed(url),
        }
    }

    #[inline]
    fn use_utc(&self) -> bool {
        self.request.is_utc_normalization_enabled
    }
}

fn relative_or_absolute(base: &Path, target: &Path) -> PathBuf {
    if let Ok(stripped) = target.strip_prefix(base) {
        stripped.to_path_buf()
    } else {
        target.to_path_buf()
    }
}

struct HtmlGroupState {
    open: bool,
    last_author_id: Snowflake,
    last_author_disc: Option<u16>,
    last_author_name: String,
    last_ts_secs: i64,
    last_was_system: bool,
}

impl Default for HtmlGroupState {
    fn default() -> Self {
        Self {
            open: false,
            last_author_id: Snowflake::ZERO,
            last_author_disc: None,
            last_author_name: String::new(),
            last_ts_secs: 0,
            last_was_system: false,
        }
    }
}

impl HtmlGroupState {
    #[inline]
    fn can_join(&self, msg: &Message) -> bool {
        if !self.open {
            return false;
        }
        if msg.is_reply_like() {
            return false;
        }
        if msg.is_system_notification() {
            return self.last_was_system;
        }
        if self.last_was_system {
            return false;
        }
        let delta = (msg.timestamp.timestamp_secs() - self.last_ts_secs).abs();
        if delta > 420 {
            return false;
        }
        msg.author.id == self.last_author_id
            && msg.author.discriminator == self.last_author_disc
            && msg.author.name == self.last_author_name
    }

    #[inline]
    fn update(&mut self, msg: &Message) {
        self.open = true;
        self.last_author_id = msg.author.id;
        self.last_author_disc = msg.author.discriminator;
        self.last_author_name.clear();
        self.last_author_name.push_str(&msg.author.name);
        self.last_ts_secs = msg.timestamp.timestamp_secs();
        self.last_was_system = msg.is_system_notification();
    }
}

enum ActiveWriter {
    PlainText {
        w: FastWriter,
        count: u64,
    },
    Csv {
        w: FastWriter,
        count: u64,
    },
    Json {
        w: FastWriter,
        count: u64,
        emoji_scratch: Vec<u8>,
    },
    Html {
        w: FastWriter,
        count: u64,
        group: HtmlGroupState,
        scratch: Vec<u8>,
    },
}

impl ActiveWriter {
    fn open(path: &Path, format: ExportFormat, ctx: &ExportContext) -> Result<Self> {
        let mut w = FastWriter::create(path)?;
        let use_utc = ctx.request.is_utc_normalization_enabled;
        match format {
            ExportFormat::PlainText => {
                w.push_line(PLAIN_BORDER);
                w.push_str("Guild: ");
                w.push_line(&ctx.request.guild.name);
                w.push_str("Channel: ");
                w.push_line(&ctx.request.channel.hierarchical_name());
                if let Some(ref topic) = ctx.request.channel.topic {
                    w.push_str("Topic: ");
                    w.push_line(topic);
                }
                if let Some(a) = ctx.request.after {
                    w.push_str("After: ");
                    w.push_short_date(a.to_timestamp(), use_utc);
                    w.push_byte(b'\n');
                }
                if let Some(b) = ctx.request.before {
                    w.push_str("Before: ");
                    w.push_short_date(b.to_timestamp(), use_utc);
                    w.push_byte(b'\n');
                }
                w.push_line(PLAIN_BORDER);
                w.push_byte(b'\n');
                Ok(Self::PlainText { w, count: 0 })
            }
            ExportFormat::Csv => {
                w.push_line("AuthorID,Author,Date,Content,Attachments,Reactions");
                Ok(Self::Csv { w, count: 0 })
            }
            ExportFormat::Json => {
                w.push_str("{\n  \"guild\": {\n    \"id\": \"");
                w.push_u64(ctx.request.guild.id.0);
                w.push_str("\",\n    \"name\": ");
                w.push_json_str(&ctx.request.guild.name);
                w.push_str(",\n    \"iconUrl\": ");
                let icon = ctx.resolve_asset_url(&ctx.request.guild.icon_url);
                w.push_json_str(&icon);
                w.push_str("\n  },\n  \"channel\": {\n    \"id\": \"");
                w.push_u64(ctx.request.channel.id.0);
                w.push_str("\",\n    \"type\": ");
                w.push_json_str(ctx.request.channel.kind.display_name());
                w.push_str(",\n    \"categoryId\": ");
                if let Some(ref p) = ctx.request.channel.parent {
                    w.push_byte(b'"');
                    w.push_u64(p.id.0);
                    w.push_byte(b'"');
                } else {
                    w.push_str("null");
                }
                w.push_str(",\n    \"category\": ");
                if let Some(ref p) = ctx.request.channel.parent {
                    w.push_json_str(&p.name);
                } else {
                    w.push_str("null");
                }
                w.push_str(",\n    \"name\": ");
                w.push_json_str(&ctx.request.channel.name);
                w.push_str(",\n    \"topic\": ");
                if let Some(ref t) = ctx.request.channel.topic {
                    w.push_json_str(t);
                } else {
                    w.push_str("null");
                }
                w.push_str("\n  },\n  \"dateRange\": {\n    \"after\": ");
                if let Some(a) = ctx.request.after {
                    w.push_byte(b'"');
                    w.push_rfc3339(a.to_timestamp(), use_utc);
                    w.push_byte(b'"');
                } else {
                    w.push_str("null");
                }
                w.push_str(",\n    \"before\": ");
                if let Some(b) = ctx.request.before {
                    w.push_byte(b'"');
                    w.push_rfc3339(b.to_timestamp(), use_utc);
                    w.push_byte(b'"');
                } else {
                    w.push_str("null");
                }
                w.push_str("\n  },\n  \"exportedAt\": \"");
                w.push_rfc3339(Timestamp::now(), use_utc);
                w.push_str("\",\n  \"messages\": [");
                Ok(Self::Json {
                    w,
                    count: 0,
                    emoji_scratch: Vec::with_capacity(96),
                })
            }
            ExportFormat::HtmlDark | ExportFormat::HtmlLight => {
                let dark = format == ExportFormat::HtmlDark;
                write_html_preamble(&mut w, ctx, dark);
                Ok(Self::Html {
                    w,
                    count: 0,
                    group: HtmlGroupState::default(),
                    scratch: Vec::with_capacity(96),
                })
            }
        }
    }

    #[inline]
    fn messages_written(&self) -> u64 {
        match self {
            Self::PlainText { count, .. }
            | Self::Csv { count, .. }
            | Self::Json { count, .. }
            | Self::Html { count, .. } => *count,
        }
    }

    #[inline]
    fn bytes_written(&self) -> u64 {
        match self {
            Self::PlainText { w, .. }
            | Self::Csv { w, .. }
            | Self::Json { w, .. }
            | Self::Html { w, .. } => w.bytes_written(),
        }
    }

    #[inline]
    fn write_message(&mut self, msg: &Message, ctx: &ExportContext) -> Result<()> {
        match self {
            Self::PlainText { w, count } => {
                write_plain_message(w, msg, ctx);
                *count += 1;
                w.maybe_flush()
            }
            Self::Csv { w, count } => {
                write_csv_message(w, msg, ctx);
                *count += 1;
                w.maybe_flush()
            }
            Self::Json {
                w,
                count,
                emoji_scratch,
            } => {
                if *count > 0 {
                    w.push_str(",\n");
                } else {
                    w.push_byte(b'\n');
                }
                write_json_message(w, msg, ctx, emoji_scratch);
                *count += 1;
                w.maybe_flush()
            }
            Self::Html {
                w,
                count,
                group,
                scratch,
            } => {
                if !group.can_join(msg) {
                    if group.open {
                        w.push_str("</div></div>\n");
                    }
                    write_html_group_open(w, msg, ctx);
                }
                group.update(msg);
                write_html_message_item(w, msg, ctx, scratch);
                *count += 1;
                w.maybe_flush()
            }
        }
    }

    fn finish(mut self, ctx: &ExportContext) -> Result<()> {
        match &mut self {
            Self::PlainText { w, count } => {
                w.push_line(PLAIN_BORDER);
                w.push_str("Exported ");
                w.push_u64(*count);
                w.push_line(" message(s)");
                w.push_line(PLAIN_BORDER);
                w.flush()
            }
            Self::Csv { w, .. } => w.flush(),
            Self::Json { w, count, .. } => {
                w.push_str("\n  ],\n  \"messageCount\": ");
                w.push_u64(*count);
                w.push_str("\n}\n");
                w.flush()
            }
            Self::Html { w, count, group, .. } => {
                if group.open {
                    w.push_str("</div></div>\n");
                    group.open = false;
                }
                let tz = Timestamp::format_timezone_label(ctx.request.is_utc_normalization_enabled);
                w.push_str(
                    "</div><div class=\"postamble\"><div class=\"postamble__entry\">Exported ",
                );
                w.push_u64(*count);
                w.push_str(" message(s)</div><div class=\"postamble__entry\">Timezone: ");
                w.push_str(&tz);
                w.push_str("</div></div></body></html>\n");
                w.flush()
            }
        }
    }
}

#[inline]
fn write_plain_content(w: &mut FastWriter, text: &str, ctx: &ExportContext) {
    if ctx.request.should_format_markdown {
        markdown::write_plain_text_into(text, ctx, w.buf_mut());
    } else {
        w.push_str(text);
    }
}

#[inline]
fn write_html_content(
    w: &mut FastWriter,
    text: &str,
    ctx: &ExportContext,
    scratch: &mut Vec<u8>,
) {
    if ctx.request.should_format_markdown {
        markdown::write_html_into_with_scratch(text, ctx, scratch, w.buf_mut());
    } else {
        w.push_html_escaped(text);
    }
}

fn write_plain_message(w: &mut FastWriter, msg: &Message, ctx: &ExportContext) {
    w.reserve(256 + msg.content.len());
    let use_utc = ctx.request.is_utc_normalization_enabled;
    w.push_byte(b'[');
    w.push_short_date(msg.timestamp, use_utc);
    w.push_str("] ");
    msg.author.write_full_name_into(w.buf_mut());
    if msg.is_pinned {
        w.push_str(" (pinned)");
    }
    w.push_byte(b'\n');

    if msg.is_system_notification() {
        let fb = msg.fallback_content();
        w.push_str(&fb);
    } else {
        write_plain_content(w, &msg.content, ctx);
    }
    w.push_str("\n\n");

    if let Some(ref fwd) = msg.forwarded_message {
        w.push_line("{Forwarded Message}");
        if !fwd.content.trim().is_empty() {
            write_plain_content(w, &fwd.content, ctx);
            w.push_byte(b'\n');
        }
        w.push_str("Originally sent: ");
        w.push_short_date(fwd.timestamp, use_utc);
        w.push_byte(b'\n');
        write_plain_attachments(w, &fwd.attachments, ctx);
        write_plain_embeds(w, &fwd.embeds, ctx);
        write_plain_stickers(w, &fwd.stickers, ctx);
        w.push_byte(b'\n');
    }

    write_plain_attachments(w, &msg.attachments, ctx);
    write_plain_embeds(w, &msg.embeds, ctx);
    write_plain_stickers(w, &msg.stickers, ctx);

    if !msg.reactions.is_empty() {
        w.push_line("{Reactions}");
        for (idx, r) in msg.reactions.iter().enumerate() {
            if idx > 0 {
                w.push_byte(b' ');
            }
            w.push_str(&r.emoji.name);
            if r.count > 1 {
                w.push_str(" (");
                w.push_u64(r.count);
                w.push_byte(b')');
            }
        }
        w.push_byte(b'\n');
    }
    w.push_byte(b'\n');
}

fn write_plain_attachments(
    w: &mut FastWriter,
    atts: &[crate::models::Attachment],
    ctx: &ExportContext,
) {
    if atts.is_empty() {
        return;
    }
    w.push_line("{Attachments}");
    for a in atts {
        let resolved = ctx.resolve_asset_url(&a.url);
        w.push_line(&resolved);
    }
    w.push_byte(b'\n');
}

fn write_plain_embeds(w: &mut FastWriter, embeds: &[crate::models::Embed], ctx: &ExportContext) {
    for emb in embeds {
        w.push_line("{Embed}");
        if let Some(ref a) = emb.author
            && let Some(ref name) = a.name
        {
            w.push_line(name);
        }
        if let Some(ref u) = emb.url {
            w.push_line(u);
        }
        if let Some(ref t) = emb.title {
            write_plain_content(w, t, ctx);
            w.push_byte(b'\n');
        }
        if let Some(ref d) = emb.description {
            write_plain_content(w, d, ctx);
            w.push_byte(b'\n');
        }
        for f in &emb.fields {
            write_plain_content(w, &f.name, ctx);
            w.push_byte(b'\n');
            write_plain_content(w, &f.value, ctx);
            w.push_byte(b'\n');
        }
        if let Some(ref th) = emb.thumbnail
            && let Some(u) = th.proxy_url.as_deref().or(th.url.as_deref())
        {
            let resolved = ctx.resolve_asset_url(u);
            w.push_line(&resolved);
        }
        for img in &emb.images {
            if let Some(u) = img.proxy_url.as_deref().or(img.url.as_deref()) {
                let resolved = ctx.resolve_asset_url(u);
                w.push_line(&resolved);
            }
        }
        if let Some(ref f) = emb.footer {
            w.push_line(&f.text);
        }
        w.push_byte(b'\n');
    }
}

fn write_plain_stickers(
    w: &mut FastWriter,
    stickers: &[crate::models::Sticker],
    ctx: &ExportContext,
) {
    if stickers.is_empty() {
        return;
    }
    w.push_line("{Stickers}");
    for s in stickers {
        let src = s.source_url();
        let resolved = ctx.resolve_asset_url(&src);
        w.push_line(&resolved);
    }
    w.push_byte(b'\n');
}

fn write_csv_message(w: &mut FastWriter, msg: &Message, ctx: &ExportContext) {
    w.reserve(192 + msg.content.len());
    let use_utc = ctx.request.is_utc_normalization_enabled;
    w.push_byte(b'"');
    w.push_u64(msg.author.id.0);
    w.push_str("\",\"");
    write_csv_escaped_bytes(msg.author.name.as_bytes(), w.buf_mut());
    if let Some(d) = msg.author.discriminator
        && d > 0
    {
        w.push_byte(b'#');
        msg.author.write_discriminator_into(w.buf_mut());
    }
    w.push_str("\",\"");
    w.push_rfc3339(msg.timestamp, use_utc);
    w.push_str("\",\"");
    if msg.is_system_notification() {
        let fb = msg.fallback_content();
        write_csv_escaped_bytes(fb.as_bytes(), w.buf_mut());
    } else if ctx.request.should_format_markdown {
        markdown::write_plain_text_csv_into(&msg.content, ctx, w.buf_mut());
    } else {
        write_csv_escaped_bytes(msg.content.as_bytes(), w.buf_mut());
    }
    w.push_str("\",\"");
    for (idx, a) in msg.attachments.iter().enumerate() {
        if idx > 0 {
            w.push_byte(b',');
        }
        let resolved = ctx.resolve_asset_url(&a.url);
        write_csv_escaped_bytes(resolved.as_bytes(), w.buf_mut());
    }
    w.push_str("\",\"");
    for (idx, r) in msg.reactions.iter().enumerate() {
        if idx > 0 {
            w.push_byte(b',');
        }
        write_csv_escaped_bytes(r.emoji.name.as_bytes(), w.buf_mut());
        w.push_str(" (");
        w.push_u64(r.count);
        w.push_byte(b')');
    }
    w.push_str("\"\n");
}

#[inline]
fn write_json_plain_str(w: &mut FastWriter, text: &str, ctx: &ExportContext) {
    w.push_byte(b'"');
    if ctx.request.should_format_markdown {
        markdown::write_plain_text_json_into(text, ctx, w.buf_mut());
    } else {
        write_json_escaped_bytes(text.as_bytes(), w.buf_mut());
    }
    w.push_byte(b'"');
}

fn write_json_message(
    w: &mut FastWriter,
    msg: &Message,
    ctx: &ExportContext,
    emoji_scratch: &mut Vec<u8>,
) {
    w.reserve(640 + msg.content.len() * 2);
    let use_utc = ctx.request.is_utc_normalization_enabled;
    w.push_str("    {\n      \"id\": \"");
    w.push_u64(msg.id.0);
    w.push_str("\",\n      \"type\": \"");
    w.push_str(msg.kind.display_name());
    w.push_str("\",\n      \"timestamp\": \"");
    w.push_rfc3339(msg.timestamp, use_utc);
    w.push_str("\",\n      \"timestampEdited\": ");
    if let Some(ed) = msg.edited_timestamp {
        w.push_byte(b'"');
        w.push_rfc3339(ed, use_utc);
        w.push_byte(b'"');
    } else {
        w.push_str("null");
    }
    w.push_str(",\n      \"isPinned\": ");
    w.push_str(if msg.is_pinned { "true" } else { "false" });
    w.push_str(",\n      \"content\": ");
    if msg.is_system_notification() {
        let fb = msg.fallback_content();
        w.push_json_str(&fb);
    } else {
        write_json_plain_str(w, &msg.content, ctx);
    }

    let member = ctx.get_member(msg.author.id);
    let author_avatar = member
        .and_then(|m| m.avatar_url.as_deref())
        .unwrap_or(&msg.author.avatar_url);
    let author_nick = member
        .map(|m| m.display_name.as_str())
        .unwrap_or(&msg.author.display_name);

    w.push_str(",\n      \"author\": {\n        \"id\": \"");
    w.push_u64(msg.author.id.0);
    w.push_str("\",\n        \"name\": ");
    w.push_json_str(&msg.author.name);
    w.push_str(",\n        \"discriminator\": \"");
    msg.author.write_discriminator_into(w.buf_mut());
    w.push_str("\",\n        \"nickname\": ");
    w.push_json_str(author_nick);
    w.push_str(",\n        \"color\": ");
    let has_roles = member.is_some_and(|m| !m.role_ids.is_empty());
    if has_roles && let Some(c) = ctx.user_color_u32(msg.author.id) {
        w.push_byte(b'"');
        w.push_hex_color(c);
        w.push_byte(b'"');
    } else {
        w.push_str("null");
    }
    w.push_str(",\n        \"isBot\": ");
    w.push_str(if msg.author.is_bot { "true" } else { "false" });
    w.push_str(",\n        \"roles\": [");
    if has_roles {
        let roles = ctx.user_roles(msg.author.id);
        for (idx, r) in roles.iter().enumerate() {
            if idx > 0 {
                w.push_byte(b',');
            }
            w.push_str("\n          {\"id\": \"");
            w.push_u64(r.id.0);
            w.push_str("\", \"name\": ");
            w.push_json_str(&r.name);
            w.push_str(", \"color\": ");
            if let Some(c) = r.color {
                w.push_byte(b'"');
                w.push_hex_color(c);
                w.push_byte(b'"');
            } else {
                w.push_str("null");
            }
            w.push_str(", \"position\": ");
            w.push_i64(r.position as i64);
            w.push_byte(b'}');
        }
    }
    w.push_str("],\n        \"avatarUrl\": ");
    let resolved_av = ctx.resolve_asset_url(author_avatar);
    w.push_json_str(&resolved_av);
    w.push_str("\n      },\n      \"attachments\": [");

    for (idx, a) in msg.attachments.iter().enumerate() {
        if idx > 0 {
            w.push_byte(b',');
        }
        w.push_str("\n        {\"id\": \"");
        w.push_u64(a.id.0);
        w.push_str("\", \"url\": ");
        let resolved = ctx.resolve_asset_url(&a.url);
        w.push_json_str(&resolved);
        w.push_str(", \"fileName\": ");
        w.push_json_str(&a.file_name);
        w.push_str(", \"fileSizeBytes\": ");
        w.push_u64(a.file_size_bytes);
        w.push_byte(b'}');
    }

    w.push_str("],\n      \"embeds\": [");
    for (idx, e) in msg.embeds.iter().enumerate() {
        if idx > 0 {
            w.push_byte(b',');
        }
        w.push_str("\n        {\"title\": ");
        if let Some(ref t) = e.title {
            write_json_plain_str(w, t, ctx);
        } else {
            w.push_str("\"\"");
        }
        w.push_str(", \"url\": ");
        if let Some(ref u) = e.url {
            w.push_json_str(u);
        } else {
            w.push_str("null");
        }
        w.push_str(", \"timestamp\": ");
        if let Some(ts) = e.timestamp {
            w.push_byte(b'"');
            w.push_rfc3339(ts, use_utc);
            w.push_byte(b'"');
        } else {
            w.push_str("null");
        }
        w.push_str(", \"description\": ");
        if let Some(ref d) = e.description {
            write_json_plain_str(w, d, ctx);
        } else {
            w.push_str("\"\"");
        }
        w.push_str(", \"color\": ");
        if let Some(c) = e.color {
            w.push_byte(b'"');
            w.push_hex_color(c);
            w.push_byte(b'"');
        } else {
            w.push_str("null");
        }
        w.push_str(", \"fields\": [");
        for (fi, f) in e.fields.iter().enumerate() {
            if fi > 0 {
                w.push_byte(b',');
            }
            w.push_str("{\"name\": ");
            write_json_plain_str(w, &f.name, ctx);
            w.push_str(", \"value\": ");
            write_json_plain_str(w, &f.value, ctx);
            w.push_str(", \"isInline\": ");
            w.push_str(if f.is_inline { "true" } else { "false" });
            w.push_byte(b'}');
        }
        w.push_str("]}");
    }

    w.push_str("],\n      \"stickers\": [");
    for (idx, s) in msg.stickers.iter().enumerate() {
        if idx > 0 {
            w.push_byte(b',');
        }
        w.push_str("\n        {\"id\": \"");
        w.push_u64(s.id.0);
        w.push_str("\", \"name\": ");
        w.push_json_str(&s.name);
        w.push_str(", \"format\": ");
        w.push_json_str(&s.format);
        w.push_str(", \"sourceUrl\": ");
        let src = s.source_url();
        let resolved = ctx.resolve_asset_url(&src);
        w.push_json_str(&resolved);
        w.push_byte(b'}');
    }

    w.push_str("],\n      \"reactions\": [");
    for (idx, r) in msg.reactions.iter().enumerate() {
        if idx > 0 {
            w.push_byte(b',');
        }
        w.push_str("\n        {\"emoji\": {\"id\": \"");
        if let Some(eid) = r.emoji.id {
            w.push_u64(eid.0);
        }
        w.push_str("\", \"name\": ");
        w.push_json_str(&r.emoji.name);
        w.push_str(", \"code\": ");
        w.push_json_str(r.emoji.code());
        w.push_str(", \"isAnimated\": ");
        w.push_str(if r.emoji.is_animated { "true" } else { "false" });
        w.push_str(", \"imageUrl\": ");
        emoji_scratch.clear();
        r.emoji.write_image_url_into(emoji_scratch);
        let raw_img = unsafe { std::str::from_utf8_unchecked(emoji_scratch.as_slice()) };
        let resolved = ctx.resolve_asset_url(raw_img);
        w.push_json_str(&resolved);
        w.push_str("}, \"count\": ");
        w.push_u64(r.count);
        w.push_byte(b'}');
    }

    w.push_str("],\n      \"mentions\": [");
    for (idx, u) in msg.mentioned_users.iter().enumerate() {
        if idx > 0 {
            w.push_byte(b',');
        }
        w.push_str("\n        {\"id\": \"");
        w.push_u64(u.id.0);
        w.push_str("\", \"name\": ");
        w.push_json_str(&u.name);
        w.push_str(", \"discriminator\": \"");
        u.write_discriminator_into(w.buf_mut());
        w.push_str("\", \"nickname\": ");
        let nick = ctx
            .get_member(u.id)
            .map(|m| m.display_name.as_str())
            .unwrap_or(&u.display_name);
        w.push_json_str(nick);
        w.push_str(", \"isBot\": ");
        w.push_str(if u.is_bot { "true" } else { "false" });
        w.push_byte(b'}');
    }

    w.push_str("],\n      \"inlineEmojis\": [");
    let mut emoji_idx = 0usize;
    markdown::for_each_inline_emoji(&msg.content, |id, name, is_animated| {
        if emoji_idx > 0 {
            w.push_byte(b',');
        }
        emoji_idx += 1;
        w.push_str("\n        {\"id\": \"");
        if let Some(eid) = id {
            w.push_u64(eid.0);
        }
        w.push_str("\", \"name\": ");
        w.push_json_str(name);
        w.push_str(", \"code\": ");
        w.push_json_str(name);
        w.push_str(", \"isAnimated\": ");
        w.push_str(if is_animated { "true" } else { "false" });
        w.push_str(", \"imageUrl\": ");
        emoji_scratch.clear();
        match id {
            Some(eid) => image_cdn::write_custom_emoji_url_into(eid, is_animated, emoji_scratch),
            None => image_cdn::write_standard_emoji_url_into(name, emoji_scratch),
        }
        let raw_img = unsafe { std::str::from_utf8_unchecked(emoji_scratch.as_slice()) };
        let resolved = ctx.resolve_asset_url(raw_img);
        w.push_json_str(&resolved);
        w.push_byte(b'}');
    });
    w.push_byte(b']');

    if let Some(ref r) = msg.reference {
        w.push_str(",\n      \"reference\": {\"messageId\": ");
        if let Some(mid) = r.message_id {
            w.push_byte(b'"');
            w.push_u64(mid.0);
            w.push_byte(b'"');
        } else {
            w.push_str("null");
        }
        w.push_str(", \"channelId\": ");
        if let Some(cid) = r.channel_id {
            w.push_byte(b'"');
            w.push_u64(cid.0);
            w.push_byte(b'"');
        } else {
            w.push_str("null");
        }
        w.push_str(", \"guildId\": ");
        if let Some(gid) = r.guild_id {
            w.push_byte(b'"');
            w.push_u64(gid.0);
            w.push_byte(b'"');
        } else {
            w.push_str("null");
        }
        w.push_byte(b'}');
    }

    if let Some(ref fwd) = msg.forwarded_message {
        w.push_str(",\n      \"forwardedMessage\": {\"timestamp\": \"");
        w.push_rfc3339(fwd.timestamp, use_utc);
        w.push_str("\", \"content\": ");
        write_json_plain_str(w, &fwd.content, ctx);
        w.push_byte(b'}');
    }

    if let Some(ref poll) = msg.poll {
        w.push_str(",\n      \"poll\": {\"question\": ");
        w.push_json_str(&poll.question);
        w.push_str(", \"isFinalized\": ");
        w.push_str(if poll.is_finalized { "true" } else { "false" });
        w.push_str(", \"answers\": [");
        for (ai, a) in poll.answers.iter().enumerate() {
            if ai > 0 {
                w.push_byte(b',');
            }
            w.push_str("{\"id\": ");
            w.push_u64(a.id);
            w.push_str(", \"text\": ");
            w.push_json_str(&a.text);
            w.push_str(", \"votes\": ");
            w.push_u64(a.votes);
            w.push_byte(b'}');
        }
        w.push_str("]}");
    }

    w.push_str("\n    }");
}

fn write_html_preamble(w: &mut FastWriter, ctx: &ExportContext, dark: bool) {
    let (bg, fg, muted, panel, accent, border) = if dark {
        ("#313338", "#dbdee1", "#949ba4", "#2b2d31", "#00a8fc", "#3f4147")
    } else {
        ("#ffffff", "#313338", "#5c5e66", "#f2f3f5", "#006ce7", "#e3e5e8")
    };
    w.push_str("<!DOCTYPE html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width\"><title>");
    w.push_html_escaped(&ctx.request.guild.name);
    w.push_str(" - ");
    w.push_html_escaped(&ctx.request.channel.name);
    w.push_str("</title><style>");
    w.push_str("body{margin:0;background:");
    w.push_str(bg);
    w.push_str(";color:");
    w.push_str(fg);
    w.push_str(";font-family:system-ui,-apple-system,sans-serif;font-size:16px;line-height:1.4}a{color:");
    w.push_str(accent);
    w.push_str(";text-decoration:none}a:hover{text-decoration:underline}.preamble{display:flex;gap:16px;padding:16px 20px;border-bottom:1px solid ");
    w.push_str(border);
    w.push_str("}.preamble__entry{margin:2px 0}.preamble__entry--large{font-size:1.25em;font-weight:700}.chatlog{padding:12px 20px}.chatlog__message-group{display:flex;gap:14px;padding:8px 0;border-bottom:1px solid ");
    w.push_str(border);
    w.push_str("}.chatlog__avatar{width:40px;height:40px;border-radius:50%;flex-shrink:0}.chatlog__messages{flex:1;min-width:0}.chatlog__author{font-weight:600;margin-right:8px}.chatlog__timestamp{color:");
    w.push_str(muted);
    w.push_str(";font-size:0.78em}.chatlog__content{white-space:pre-wrap;word-wrap:break-word;margin-top:2px}.chatlog__embed{margin:6px 0;padding:10px 12px;background:");
    w.push_str(panel);
    w.push_str(";border-left:4px solid ");
    w.push_str(accent);
    w.push_str(";border-radius:4px;max-width:560px}.chatlog__attachment,.chatlog__forward,.chatlog__poll{margin:6px 0;padding:8px 10px;background:");
    w.push_str(panel);
    w.push_str(";border-radius:4px}.chatlog__reactions{display:flex;flex-wrap:wrap;gap:6px;margin-top:6px}.chatlog__reaction{padding:2px 8px;background:");
    w.push_str(panel);
    w.push_str(";border:1px solid ");
    w.push_str(border);
    w.push_str(";border-radius:6px;font-size:0.85em}.chatlog__markdown-pre{background:");
    w.push_str(panel);
    w.push_str(";padding:2px 5px;border-radius:4px;font-family:monospace;font-size:0.9em}.chatlog__markdown-pre--multiline{display:block;padding:8px;white-space:pre-wrap}.chatlog__markdown-spoiler--hidden{background:");
    w.push_str(muted);
    w.push_str(";color:transparent;border-radius:3px;cursor:pointer}.chatlog__markdown-mention{background:rgba(88,101,242,.25);padding:0 3px;border-radius:3px}.chatlog__markdown-quote{display:flex;margin:4px 0}.chatlog__markdown-quote-border{width:4px;background:");
    w.push_str(muted);
    w.push_str(";border-radius:2px;margin-right:8px}.chatlog__emoji{width:1.3em;height:1.3em;vertical-align:middle}.chatlog__emoji--large{width:2.5em;height:2.5em}.postamble{padding:14px 20px;border-top:1px solid ");
    w.push_str(border);
    w.push_str(";color:");
    w.push_str(muted);
    w.push_str(";font-size:0.85em}</style><script>function showSpoiler(e,el){el.classList.remove('chatlog__markdown-spoiler--hidden');}</script></head><body><div class=\"preamble\"><div><div class=\"preamble__entry preamble__entry--large\">");
    w.push_html_escaped(&ctx.request.guild.name);
    w.push_str("</div><div class=\"preamble__entry\">");
    w.push_html_escaped(&ctx.request.channel.hierarchical_name());
    w.push_str("</div>");
    if let Some(ref t) = ctx.request.channel.topic {
        w.push_str("<div class=\"preamble__entry\">");
        w.push_html_escaped(t);
        w.push_str("</div>");
    }
    w.push_str("</div></div><div class=\"chatlog\">\n");
}

fn write_html_group_open(w: &mut FastWriter, first: &Message, ctx: &ExportContext) {
    let member = ctx.get_member(first.author.id);
    let raw_av = member
        .and_then(|m| m.avatar_url.as_deref())
        .unwrap_or(&first.author.avatar_url);
    let avatar = ctx.resolve_asset_url(raw_av);
    let author_name = member
        .map(|m| m.display_name.as_str())
        .unwrap_or(&first.author.display_name);

    w.push_str("<div class=\"chatlog__message-group\"><img class=\"chatlog__avatar\" loading=\"lazy\" src=\"");
    w.push_html_escaped(&avatar);
    w.push_str("\" alt=\"Avatar\"><div class=\"chatlog__messages\"><span class=\"chatlog__author\"");
    if let Some(c) = ctx.user_color_u32(first.author.id) {
        w.push_str(" style=\"color:");
        w.push_hex_color(c);
        w.push_byte(b'"');
    }
    w.push_byte(b'>');
    w.push_html_escaped(author_name);
    w.push_str("</span><span class=\"chatlog__timestamp\">");
    w.push_short_date(first.timestamp, ctx.request.is_utc_normalization_enabled);
    w.push_str("</span>");
}

fn write_html_message_item(
    w: &mut FastWriter,
    msg: &Message,
    ctx: &ExportContext,
    scratch: &mut Vec<u8>,
) {
    w.reserve(512 + msg.content.len() * 2);
    let use_utc = ctx.request.is_utc_normalization_enabled;
    w.push_str("<div class=\"chatlog__message\" data-message-id=\"");
    w.push_u64(msg.id.0);
    w.push_str("\">");

    if let Some(ref ref_msg) = msg.referenced_message {
        w.push_str("<div class=\"chatlog__reply\">Replying to <strong>");
        w.push_html_escaped(&ref_msg.author.display_name);
        w.push_str("</strong>: ");
        let preview_end = ref_msg
            .content
            .char_indices()
            .nth(120)
            .map(|(i, _)| i)
            .unwrap_or(ref_msg.content.len());
        w.push_html_escaped(&ref_msg.content[..preview_end]);
        w.push_str("</div>");
    }

    w.push_str("<div class=\"chatlog__content\">");
    if msg.is_system_notification() {
        let fb = msg.fallback_content();
        w.push_html_escaped(&fb);
    } else {
        write_html_content(w, &msg.content, ctx, scratch);
    }
    w.push_str("</div>");

    if let Some(ref fwd) = msg.forwarded_message {
        w.push_str("<div class=\"chatlog__forward\"><div><em>Forwarded</em> (");
        w.push_short_date(fwd.timestamp, use_utc);
        w.push_str(")</div><div>");
        write_html_content(w, &fwd.content, ctx, scratch);
        w.push_str("</div></div>");
    }

    for att in &msg.attachments {
        let resolved = ctx.resolve_asset_url(&att.url);
        if att.is_image() {
            w.push_str("<div class=\"chatlog__attachment\"><a href=\"");
            w.push_html_escaped(&resolved);
            w.push_str("\"><img loading=\"lazy\" src=\"");
            w.push_html_escaped(&resolved);
            w.push_str("\" alt=\"");
            w.push_html_escaped(&att.file_name);
            w.push_str("\" style=\"max-width:400px;max-height:300px\"></a></div>");
        } else {
            w.push_str("<div class=\"chatlog__attachment\"><a href=\"");
            w.push_html_escaped(&resolved);
            w.push_str("\">");
            w.push_html_escaped(&att.file_name);
            w.push_str("</a> (");
            w.push_u64(att.file_size_bytes);
            w.push_str(" bytes)</div>");
        }
    }

    for emb in &msg.embeds {
        w.push_str("<div class=\"chatlog__embed\"");
        if let Some(c) = emb.color {
            w.push_str(" style=\"border-left-color:");
            w.push_hex_color(c);
            w.push_byte(b'"');
        }
        w.push_byte(b'>');
        if let Some(ref t) = emb.title {
            if let Some(u) = emb.url.as_deref().filter(|u| markdown::is_http_url(u)) {
                w.push_str("<div><strong><a href=\"");
                w.push_html_escaped(u);
                w.push_str("\" rel=\"noopener noreferrer\" target=\"_blank\">");
                write_html_content(w, t, ctx, scratch);
                w.push_str("</a></strong></div>");
            } else {
                w.push_str("<div><strong>");
                write_html_content(w, t, ctx, scratch);
                w.push_str("</strong></div>");
            }
        }
        if let Some(ref d) = emb.description {
            w.push_str("<div>");
            write_html_content(w, d, ctx, scratch);
            w.push_str("</div>");
        }
        if let Some(yt) = emb.youtube_video_id() {
            w.push_str("<div><a href=\"https://www.youtube.com/watch?v=");
            w.push_str(&yt);
            w.push_str("\" rel=\"noopener noreferrer\" target=\"_blank\">YouTube Video (");
            w.push_str(&yt);
            w.push_str(")</a></div>");
        }
        if let Some(sp) = emb.spotify_track_id() {
            w.push_str("<div><a href=\"https://open.spotify.com/track/");
            w.push_str(&sp);
            w.push_str("\" rel=\"noopener noreferrer\" target=\"_blank\">Spotify Track (");
            w.push_str(&sp);
            w.push_str(")</a></div>");
        }
        if let Some(tw) = emb.twitch_clip_id() {
            w.push_str("<div><a href=\"https://clips.twitch.tv/");
            w.push_str(&tw);
            w.push_str("\" rel=\"noopener noreferrer\" target=\"_blank\">Twitch Clip (");
            w.push_str(&tw);
            w.push_str(")</a></div>");
        }
        for f in &emb.fields {
            w.push_str("<div><strong>");
            write_html_content(w, &f.name, ctx, scratch);
            w.push_str("</strong>: ");
            write_html_content(w, &f.value, ctx, scratch);
            w.push_str("</div>");
        }
        w.push_str("</div>");
    }

    if let Some(ref poll) = msg.poll {
        w.push_str("<div class=\"chatlog__poll\"><strong>Poll: ");
        w.push_html_escaped(&poll.question);
        w.push_str("</strong><ul>");
        for a in &poll.answers {
            w.push_str("<li>");
            w.push_html_escaped(&a.text);
            w.push_str(" (");
            w.push_u64(a.votes);
            w.push_str(" votes)</li>");
        }
        w.push_str("</ul></div>");
    }

    for st in &msg.stickers {
        let src = st.source_url();
        let resolved = ctx.resolve_asset_url(&src);
        w.push_str("<div class=\"chatlog__attachment\"><img loading=\"lazy\" src=\"");
        w.push_html_escaped(&resolved);
        w.push_str("\" alt=\"");
        w.push_html_escaped(&st.name);
        w.push_str("\" title=\"");
        w.push_html_escaped(&st.name);
        w.push_str("\" style=\"max-width:160px\"></div>");
    }

    if !msg.reactions.is_empty() {
        w.push_str("<div class=\"chatlog__reactions\">");
        for r in &msg.reactions {
            w.push_str("<span class=\"chatlog__reaction\">");
            w.push_html_escaped(&r.emoji.name);
            w.push_byte(b' ');
            w.push_u64(r.count);
            w.push_str("</span>");
        }
        w.push_str("</div>");
    }

    w.push_str("</div>");
}

pub struct MessageExporter {
    ctx: ExportContext,
    partition_index: usize,
    writer: Option<ActiveWriter>,
    pub messages_exported: u64,
    pub output_files: Vec<PathBuf>,
}

impl MessageExporter {
    pub fn new(ctx: ExportContext) -> Self {
        Self {
            ctx,
            partition_index: 0,
            writer: None,
            messages_exported: 0,
            output_files: Vec::new(),
        }
    }

    pub fn context_mut(&mut self) -> &mut ExportContext {
        &mut self.ctx
    }

    fn ensure_writer(&mut self) -> Result<()> {
        let should_rotate = self.writer.as_ref().is_some_and(|w| {
            self.ctx
                .request
                .partition_limit
                .is_reached(w.messages_written(), w.bytes_written())
        });
        if should_rotate {
            if let Some(old) = self.writer.take() {
                old.finish(&self.ctx)?;
            }
            self.partition_index += 1;
        }
        if self.writer.is_none() {
            let path = partition_file_path(&self.ctx.request.output_file_path, self.partition_index);
            let w = ActiveWriter::open(&path, self.ctx.request.format, &self.ctx)?;
            self.output_files.push(path);
            self.writer = Some(w);
        }
        Ok(())
    }

    #[inline]
    pub fn export_message(&mut self, msg: &Message) -> Result<()> {
        self.ensure_writer()?;
        if let Some(ref mut w) = self.writer {
            w.write_message(msg, &self.ctx)?;
        }
        self.messages_exported += 1;
        Ok(())
    }

    pub fn finish(mut self) -> Result<Vec<PathBuf>> {
        if self.messages_exported == 0 && self.writer.is_none() {
            self.ensure_writer()?;
        }
        if let Some(w) = self.writer.take() {
            w.finish(&self.ctx)?;
        }
        Ok(self.output_files)
    }
}

pub async fn export_channel(
    discord: &DiscordClient,
    request: ExportRequest,
) -> Result<(u64, Vec<PathBuf>)> {
    if request.channel.is_forum() {
        return Err(DceError::non_fatal(format!(
            "Channel '{}' of guild '{}' is a forum and cannot be exported directly.",
            request.channel.name, request.guild.name
        )));
    }

    let downloader = if request.should_download_assets {
        Some(ExportAssetDownloader::new(
            discord.http_client(),
            request.assets_dir_path.clone(),
            request.should_reuse_assets,
        ))
    } else {
        None
    };

    let mut ctx = ExportContext::new(request.clone(), downloader);
    ctx.populate_channels_and_roles(discord).await?;

    let mut exporter = MessageExporter::new(ctx);

    if request.channel.is_empty() {
        let _ = exporter.finish()?;
        return Err(DceError::ChannelEmpty(format!(
            "Channel '{}' of guild '{}' does not contain any messages; an empty file was created.",
            request.channel.name, request.guild.name
        )));
    }

    let out_of_range = request
        .before
        .is_some_and(|b| !request.channel.may_have_messages_before(b))
        || request
            .after
            .is_some_and(|a| !request.channel.may_have_messages_after(a));
    if out_of_range {
        let _ = exporter.finish()?;
        return Err(DceError::ChannelEmpty(format!(
            "Channel '{}' of guild '{}' does not contain any messages within the specified period; an empty file was created.",
            request.channel.name, request.guild.name
        )));
    }

    let filter = request.message_filter.clone();
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Message>(256);
    let fetcher_client = discord.clone();
    let cid = request.channel.id;
    let after = request.after;
    let before = request.before;
    let reverse = request.is_reverse_message_order;
    let fetch_handle = tokio::spawn(async move {
        fetcher_client
            .fetch_messages_streaming(cid, after, before, reverse, tx)
            .await
    });

    while let Some(msg) = rx.recv().await {
        for u in msg.referenced_users() {
            exporter.context_mut().populate_member(discord, u).await?;
        }
        if filter.is_match(&msg) {
            exporter.context_mut().preload_message_assets(&msg).await;
            exporter.export_message(&msg)?;
        }
    }
    fetch_handle
        .await
        .map_err(|e| DceError::fatal(format!("Fetch task panicked: {e}")))??;

    let count = exporter.messages_exported;
    let files = exporter.finish()?;
    Ok((count, files))
}
