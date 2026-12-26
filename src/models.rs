use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::fast_writer::write_u64_into;
use crate::snowflake::Snowflake;
use crate::time::Timestamp;
use crate::url_util;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenKind {
    User,
    Bot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RateLimitPreference {
    IgnoreAll,
    RespectForUserTokens,
    RespectForBotTokens,
    RespectAll,
}

impl RateLimitPreference {
    pub fn is_respected_for(self, kind: TokenKind) -> bool {
        match (self, kind) {
            (Self::IgnoreAll, _) => false,
            (Self::RespectAll, _) => true,
            (Self::RespectForUserTokens, TokenKind::User) => true,
            (Self::RespectForBotTokens, TokenKind::Bot) => true,
            _ => false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ThreadInclusionMode {
    #[default]
    None,
    Active,
    All,
}

impl ThreadInclusionMode {
    pub fn parse_loose(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim().to_ascii_lowercase();
        match trimmed.as_str() {
            "" | "active" | "true" => Ok(Self::Active),
            "none" | "false" => Ok(Self::None),
            "all" => Ok(Self::All),
            _ => Err(format!("Invalid thread inclusion mode '{raw}'")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Guild {
    pub id: Snowflake,
    pub name: String,
    pub icon_url: String,
}

impl Guild {
    pub fn direct_messages() -> Self {
        Self {
            id: Snowflake::ZERO,
            name: "Direct Messages".to_string(),
            icon_url: image_cdn::fallback_user_avatar_url(0),
        }
    }

    pub fn from_json(v: &Value) -> Self {
        let id = parse_snowflake(v.get("id")).unwrap_or(Snowflake::ZERO);
        let name = v
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("Unknown Guild")
            .to_string();
        let icon_url = v
            .get("icon")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(|h| image_cdn::guild_icon_url(id, h, 512))
            .unwrap_or_else(|| image_cdn::fallback_user_avatar_url(0));
        Self { id, name, icon_url }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChannelKind {
    GuildTextChat = 0,
    DirectTextChat = 1,
    GuildVoiceChat = 2,
    DirectGroupTextChat = 3,
    GuildCategory = 4,
    GuildNews = 5,
    GuildNewsThread = 10,
    GuildPublicThread = 11,
    GuildPrivateThread = 12,
    GuildStageVoice = 13,
    GuildDirectory = 14,
    GuildForum = 15,
    Unknown = 255,
}

impl ChannelKind {
    pub fn from_u64(v: u64) -> Self {
        match v {
            0 => Self::GuildTextChat,
            1 => Self::DirectTextChat,
            2 => Self::GuildVoiceChat,
            3 => Self::DirectGroupTextChat,
            4 => Self::GuildCategory,
            5 => Self::GuildNews,
            10 => Self::GuildNewsThread,
            11 => Self::GuildPublicThread,
            12 => Self::GuildPrivateThread,
            13 => Self::GuildStageVoice,
            14 => Self::GuildDirectory,
            15 => Self::GuildForum,
            _ => Self::Unknown,
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::GuildTextChat => "GuildTextChat",
            Self::DirectTextChat => "DirectTextChat",
            Self::GuildVoiceChat => "GuildVoiceChat",
            Self::DirectGroupTextChat => "DirectGroupTextChat",
            Self::GuildCategory => "GuildCategory",
            Self::GuildNews => "GuildNews",
            Self::GuildNewsThread => "GuildNewsThread",
            Self::GuildPublicThread => "GuildPublicThread",
            Self::GuildPrivateThread => "GuildPrivateThread",
            Self::GuildStageVoice => "GuildStageVoice",
            Self::GuildDirectory => "GuildDirectory",
            Self::GuildForum => "GuildForum",
            Self::Unknown => "Unknown",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Channel {
    pub id: Snowflake,
    pub kind: ChannelKind,
    pub guild_id: Snowflake,
    pub parent: Option<Box<Channel>>,
    pub name: String,
    pub position: Option<i32>,
    pub icon_url: Option<String>,
    pub topic: Option<String>,
    pub is_archived: bool,
    pub last_message_id: Option<Snowflake>,
}

impl Channel {
    pub fn is_direct(&self) -> bool {
        matches!(
            self.kind,
            ChannelKind::DirectTextChat | ChannelKind::DirectGroupTextChat
        )
    }

    pub fn is_guild(&self) -> bool {
        !self.is_direct()
    }

    pub fn is_category(&self) -> bool {
        self.kind == ChannelKind::GuildCategory
    }

    pub fn is_voice(&self) -> bool {
        matches!(
            self.kind,
            ChannelKind::GuildVoiceChat | ChannelKind::GuildStageVoice
        )
    }

    pub fn is_thread(&self) -> bool {
        matches!(
            self.kind,
            ChannelKind::GuildNewsThread
                | ChannelKind::GuildPublicThread
                | ChannelKind::GuildPrivateThread
        )
    }

    pub fn is_forum(&self) -> bool {
        self.kind == ChannelKind::GuildForum
    }

    pub fn is_empty(&self) -> bool {
        self.last_message_id.is_none()
    }

    pub fn may_have_messages_before(&self, before: Snowflake) -> bool {
        !self.is_empty() && self.id < before
    }

    pub fn may_have_messages_after(&self, after: Snowflake) -> bool {
        self.last_message_id.is_some_and(|last| last > after)
    }

    pub fn hierarchical_name(&self) -> String {
        let mut parts = Vec::new();
        let mut cursor = Some(self);
        while let Some(c) = cursor {
            parts.push(c.name.as_str());
            cursor = c.parent.as_deref();
        }
        parts.reverse();
        parts.join(" / ")
    }

    pub fn from_json(v: &Value, parent: Option<Channel>, position_override: Option<i32>) -> Self {
        let id = parse_snowflake(v.get("id")).unwrap_or(Snowflake::ZERO);
        let kind = ChannelKind::from_u64(v.get("type").and_then(Value::as_u64).unwrap_or(0));
        let guild_id = parse_snowflake(v.get("guild_id")).unwrap_or(Snowflake::ZERO);
        let name = v
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .or_else(|| {
                v.get("recipients").and_then(Value::as_array).map(|arr| {
                    arr.iter()
                        .filter_map(|u| {
                            u.get("global_name")
                                .and_then(Value::as_str)
                                .or_else(|| u.get("username").and_then(Value::as_str))
                        })
                        .collect::<Vec<_>>()
                        .join(", ")
                })
            })
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| id.to_string());
        let position = position_override
            .or_else(|| v.get("position").and_then(Value::as_i64).map(|p| p as i32));
        let icon_url = v
            .get("icon")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(|h| image_cdn::channel_icon_url(id, h, 512));
        let topic = v
            .get("topic")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let is_archived = v
            .get("thread_metadata")
            .and_then(|m| m.get("archived"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let last_message_id = parse_snowflake(v.get("last_message_id"));
        Self {
            id,
            kind,
            guild_id,
            parent: parent.map(Box::new),
            name,
            position,
            icon_url,
            topic,
            is_archived,
            last_message_id,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct User {
    pub id: Snowflake,
    pub is_bot: bool,
    pub discriminator: Option<u16>,
    pub name: String,
    pub display_name: String,
    pub avatar_url: String,
}

impl User {
    #[inline]
    pub fn write_discriminator_into(&self, out: &mut Vec<u8>) {
        let d = self.discriminator.unwrap_or(0);
        let buf = [
            b'0' + ((d / 1000) % 10) as u8,
            b'0' + ((d / 100) % 10) as u8,
            b'0' + ((d / 10) % 10) as u8,
            b'0' + (d % 10) as u8,
        ];
        out.extend_from_slice(&buf);
    }

    #[inline]
    pub fn write_full_name_into(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(self.name.as_bytes());
        if let Some(d) = self.discriminator
            && d > 0
        {
            out.push(b'#');
            let buf = [
                b'0' + ((d / 1000) % 10) as u8,
                b'0' + ((d / 100) % 10) as u8,
                b'0' + ((d / 10) % 10) as u8,
                b'0' + (d % 10) as u8,
            ];
            out.extend_from_slice(&buf);
        }
    }

    pub fn discriminator_formatted(&self) -> String {
        let mut out = Vec::with_capacity(4);
        self.write_discriminator_into(&mut out);
        unsafe { String::from_utf8_unchecked(out) }
    }

    pub fn full_name(&self) -> String {
        let mut out = Vec::with_capacity(self.name.len() + 5);
        self.write_full_name_into(&mut out);
        unsafe { String::from_utf8_unchecked(out) }
    }

    #[inline]
    pub fn matches_target(&self, target: &str, target_id: Option<u64>) -> bool {
        if let Some(tid) = target_id
            && self.id.0 == tid
        {
            return true;
        }
        if self.name.eq_ignore_ascii_case(target)
            || self.display_name.eq_ignore_ascii_case(target)
        {
            return true;
        }
        if let Some(d) = self.discriminator
            && d > 0
            && target.len() == self.name.len() + 5
        {
            let tb = target.as_bytes();
            let nl = self.name.len();
            if tb[nl] == b'#'
                && tb[..nl].eq_ignore_ascii_case(self.name.as_bytes())
                && target[nl + 1..].parse::<u16>().ok() == Some(d)
            {
                return true;
            }
        }
        false
    }

    pub fn from_json(v: &Value) -> Self {
        let id = parse_snowflake(v.get("id")).unwrap_or(Snowflake::ZERO);
        let is_bot = v.get("bot").and_then(Value::as_bool).unwrap_or(false);
        let discriminator = v
            .get("discriminator")
            .and_then(Value::as_str)
            .and_then(|d| d.parse::<u16>().ok())
            .filter(|&d| d > 0);
        let name = v
            .get("username")
            .and_then(Value::as_str)
            .unwrap_or("Unknown")
            .to_string();
        let display_name = v
            .get("global_name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(&name)
            .to_string();
        let avatar_url = v
            .get("avatar")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(|h| image_cdn::user_avatar_url(id, h, 512))
            .unwrap_or_else(|| {
                let idx = match discriminator {
                    Some(d) => (d % 5) as usize,
                    None => ((id.0 >> 22) % 6) as usize,
                };
                image_cdn::fallback_user_avatar_url(idx)
            });
        Self {
            id,
            is_bot,
            discriminator,
            name,
            display_name,
            avatar_url,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Member {
    pub user: User,
    pub display_name: String,
    pub role_ids: Vec<Snowflake>,
    pub avatar_url: Option<String>,
}

impl Member {
    pub fn create_fallback(user: User) -> Self {
        let display_name = user.display_name.clone();
        Self {
            user,
            display_name,
            role_ids: Vec::new(),
            avatar_url: None,
        }
    }

    pub fn from_json(v: &Value, guild_id: Snowflake) -> Self {
        let user = v
            .get("user")
            .map(User::from_json)
            .unwrap_or_else(|| User::from_json(v));
        let display_name = v
            .get("nick")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .unwrap_or_else(|| user.display_name.clone());
        let role_ids = v
            .get("roles")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(|x| parse_snowflake(Some(x))).collect())
            .unwrap_or_default();
        let avatar_url = v
            .get("avatar")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(|h| image_cdn::member_avatar_url(guild_id, user.id, h, 512));
        Self {
            user,
            display_name,
            role_ids,
            avatar_url,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Role {
    pub id: Snowflake,
    pub name: String,
    pub position: i32,
    pub color: Option<u32>,
}

impl Role {
    pub fn hex_color(&self) -> Option<String> {
        self.color.map(|c| format!("#{c:06X}"))
    }

    pub fn from_json(v: &Value) -> Self {
        let id = parse_snowflake(v.get("id")).unwrap_or(Snowflake::ZERO);
        let name = v
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("Unknown Role")
            .to_string();
        let position = v.get("position").and_then(Value::as_i64).unwrap_or(0) as i32;
        let color = v
            .get("color")
            .and_then(Value::as_u64)
            .filter(|&c| c > 0)
            .map(|c| c as u32);
        Self {
            id,
            name,
            position,
            color,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Emoji {
    pub id: Option<Snowflake>,
    pub name: String,
    pub is_animated: bool,
}

impl Emoji {
    pub fn code(&self) -> &str {
        &self.name
    }

    pub fn image_url(&self) -> String {
        match self.id {
            Some(id) => image_cdn::custom_emoji_url(id, self.is_animated),
            None => image_cdn::standard_emoji_url(&self.name),
        }
    }

    pub fn write_image_url_into(&self, out: &mut Vec<u8>) {
        match self.id {
            Some(id) => image_cdn::write_custom_emoji_url_into(id, self.is_animated, out),
            None => image_cdn::write_standard_emoji_url_into(&self.name, out),
        }
    }

    pub fn from_json(v: &Value) -> Self {
        let id = parse_snowflake(v.get("id"));
        let name = v
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let is_animated = v.get("animated").and_then(Value::as_bool).unwrap_or(false);
        Self {
            id,
            name,
            is_animated,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reaction {
    pub emoji: Emoji,
    pub count: u64,
}

impl Reaction {
    pub fn from_json(v: &Value) -> Self {
        let emoji = v.get("emoji").map(Emoji::from_json).unwrap_or(Emoji {
            id: None,
            name: String::new(),
            is_animated: false,
        });
        let count = v.get("count").and_then(Value::as_u64).unwrap_or(0);
        Self { emoji, count }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attachment {
    pub id: Snowflake,
    pub url: String,
    pub file_name: String,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub file_size_bytes: u64,
}

impl Attachment {
    #[inline]
    fn ext_bytes(&self) -> &[u8] {
        let b = self.file_name.as_bytes();
        match b.iter().rposition(|&c| c == b'.') {
            Some(pos) if pos + 1 < b.len() => &b[pos + 1..],
            _ => b"",
        }
    }

    #[inline]
    pub fn is_image(&self) -> bool {
        let ext = self.ext_bytes();
        ext.eq_ignore_ascii_case(b"png")
            || ext.eq_ignore_ascii_case(b"jpg")
            || ext.eq_ignore_ascii_case(b"jpeg")
            || ext.eq_ignore_ascii_case(b"gif")
            || ext.eq_ignore_ascii_case(b"webp")
            || ext.eq_ignore_ascii_case(b"bmp")
    }

    #[inline]
    pub fn is_video(&self) -> bool {
        let ext = self.ext_bytes();
        ext.eq_ignore_ascii_case(b"mp4")
            || ext.eq_ignore_ascii_case(b"webm")
            || ext.eq_ignore_ascii_case(b"mov")
            || ext.eq_ignore_ascii_case(b"gifv")
    }

    #[inline]
    pub fn is_audio(&self) -> bool {
        let ext = self.ext_bytes();
        ext.eq_ignore_ascii_case(b"mp3")
            || ext.eq_ignore_ascii_case(b"wav")
            || ext.eq_ignore_ascii_case(b"ogg")
            || ext.eq_ignore_ascii_case(b"flac")
            || ext.eq_ignore_ascii_case(b"m4a")
    }

    pub fn from_json(v: &Value) -> Self {
        Self {
            id: parse_snowflake(v.get("id")).unwrap_or(Snowflake::ZERO),
            url: v
                .get("url")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            file_name: v
                .get("filename")
                .and_then(Value::as_str)
                .unwrap_or("attachment")
                .to_string(),
            width: v.get("width").and_then(Value::as_u64).map(|x| x as u32),
            height: v.get("height").and_then(Value::as_u64).map(|x| x as u32),
            file_size_bytes: v.get("size").and_then(Value::as_u64).unwrap_or(0),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmbedAuthor {
    pub name: Option<String>,
    pub url: Option<String>,
    pub icon_url: Option<String>,
    pub icon_proxy_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmbedFooter {
    pub text: String,
    pub icon_url: Option<String>,
    pub icon_proxy_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmbedMedia {
    pub url: Option<String>,
    pub proxy_url: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmbedField {
    pub name: String,
    pub value: String,
    pub is_inline: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Embed {
    pub title: Option<String>,
    pub kind: String,
    pub url: Option<String>,
    pub timestamp: Option<Timestamp>,
    pub color: Option<u32>,
    pub author: Option<EmbedAuthor>,
    pub description: Option<String>,
    pub thumbnail: Option<EmbedMedia>,
    pub images: Vec<EmbedMedia>,
    pub video: Option<EmbedMedia>,
    pub footer: Option<EmbedFooter>,
    pub fields: Vec<EmbedField>,
}

impl Embed {
    pub fn hex_color(&self) -> Option<String> {
        self.color.map(|c| format!("#{c:06X}"))
    }

    pub fn youtube_video_id(&self) -> Option<String> {
        if self.kind != "video" {
            return None;
        }
        extract_youtube_video_id(self.url.as_deref()?)
    }

    pub fn spotify_track_id(&self) -> Option<String> {
        url_util::extract_spotify_track_id(self.url.as_deref()?)
    }

    pub fn twitch_clip_id(&self) -> Option<String> {
        url_util::extract_twitch_clip_id(self.url.as_deref()?)
    }

    pub fn from_json(v: &Value) -> Self {
        let title = v.get("title").and_then(Value::as_str).map(ToString::to_string);
        let kind = v
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("rich")
            .to_string();
        let url = v.get("url").and_then(Value::as_str).map(ToString::to_string);
        let timestamp = v
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(Timestamp::parse_rfc3339);
        let color = v
            .get("color")
            .and_then(Value::as_u64)
            .filter(|&c| c > 0)
            .map(|c| c as u32);
        let author = v.get("author").map(|a| EmbedAuthor {
            name: a.get("name").and_then(Value::as_str).map(ToString::to_string),
            url: a.get("url").and_then(Value::as_str).map(ToString::to_string),
            icon_url: a
                .get("icon_url")
                .and_then(Value::as_str)
                .map(ToString::to_string),
            icon_proxy_url: a
                .get("proxy_icon_url")
                .and_then(Value::as_str)
                .map(ToString::to_string),
        });
        let description = v
            .get("description")
            .and_then(Value::as_str)
            .map(ToString::to_string);
        let parse_media = |m: &Value| EmbedMedia {
            url: m.get("url").and_then(Value::as_str).map(ToString::to_string),
            proxy_url: m
                .get("proxy_url")
                .and_then(Value::as_str)
                .map(ToString::to_string),
            width: m.get("width").and_then(Value::as_u64).map(|x| x as u32),
            height: m.get("height").and_then(Value::as_u64).map(|x| x as u32),
        };
        let thumbnail = v.get("thumbnail").map(parse_media);
        let mut images = Vec::new();
        if let Some(img) = v.get("image") {
            images.push(parse_media(img));
        }
        let video = v.get("video").map(parse_media);
        let footer = v.get("footer").map(|f| EmbedFooter {
            text: f
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            icon_url: f
                .get("icon_url")
                .and_then(Value::as_str)
                .map(ToString::to_string),
            icon_proxy_url: f
                .get("proxy_icon_url")
                .and_then(Value::as_str)
                .map(ToString::to_string),
        });
        let fields = v
            .get("fields")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .map(|f| EmbedField {
                        name: f
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        value: f
                            .get("value")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        is_inline: f.get("inline").and_then(Value::as_bool).unwrap_or(false),
                    })
                    .collect()
            })
            .unwrap_or_default();
        Self {
            title,
            kind,
            url,
            timestamp,
            color,
            author,
            description,
            thumbnail,
            images,
            video,
            footer,
            fields,
        }
    }
}

pub fn extract_youtube_video_id(raw_url: &str) -> Option<String> {
    url_util::extract_youtube_video_id(raw_url)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sticker {
    pub id: Snowflake,
    pub name: String,
    pub format: String,
}

impl Sticker {
    pub fn source_url(&self) -> String {
        let ext = match self.format.as_str() {
            "Lottie" => "json",
            "Gif" => "gif",
            _ => "png",
        };
        image_cdn::sticker_url(self.id, ext)
    }

    pub fn from_json(v: &Value) -> Self {
        let id = parse_snowflake(v.get("id")).unwrap_or(Snowflake::ZERO);
        let name = v
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("Sticker")
            .to_string();
        let format = match v.get("format_type").and_then(Value::as_u64).unwrap_or(1) {
            2 => "Apng",
            3 => "Lottie",
            4 => "Gif",
            _ => "Png",
        }
        .to_string();
        Self { id, name, format }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PollAnswer {
    pub id: u64,
    pub text: String,
    pub emoji: Option<Emoji>,
    pub votes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Poll {
    pub question: String,
    pub answers: Vec<PollAnswer>,
    pub is_finalized: bool,
}

impl Poll {
    pub fn from_json(v: &Value) -> Self {
        let question = v
            .get("question")
            .and_then(|q| q.get("text"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let counts: Vec<(u64, u64)> = v
            .get("results")
            .and_then(|r| r.get("answer_counts"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|x| {
                        Some((
                            x.get("id")?.as_u64()?,
                            x.get("count")?.as_u64().unwrap_or(0),
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let is_finalized = v
            .get("results")
            .and_then(|r| r.get("is_finalized"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let answers = v
            .get("answers")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .map(|a| {
                        let aid = a.get("answer_id").and_then(Value::as_u64).unwrap_or(0);
                        let media = a.get("poll_media");
                        let text = media
                            .and_then(|m| m.get("text"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        let emoji = media.and_then(|m| m.get("emoji")).map(Emoji::from_json);
                        let votes = counts
                            .iter()
                            .find(|(id, _)| *id == aid)
                            .map(|(_, c)| *c)
                            .unwrap_or(0);
                        PollAnswer {
                            id: aid,
                            text,
                            emoji,
                            votes,
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        Self {
            question,
            answers,
            is_finalized,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageReference {
    pub kind: u64,
    pub message_id: Option<Snowflake>,
    pub channel_id: Option<Snowflake>,
    pub guild_id: Option<Snowflake>,
}

impl MessageReference {
    pub fn from_json(v: &Value) -> Self {
        Self {
            kind: v.get("type").and_then(Value::as_u64).unwrap_or(0),
            message_id: parse_snowflake(v.get("message_id")),
            channel_id: parse_snowflake(v.get("channel_id")),
            guild_id: parse_snowflake(v.get("guild_id")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageSnapshot {
    pub timestamp: Timestamp,
    pub edited_timestamp: Option<Timestamp>,
    pub content: String,
    pub attachments: Vec<Attachment>,
    pub embeds: Vec<Embed>,
    pub stickers: Vec<Sticker>,
}

impl MessageSnapshot {
    pub fn from_json(v: &Value) -> Self {
        let msg = v.get("message").unwrap_or(v);
        let timestamp = msg
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(Timestamp::parse_rfc3339)
            .unwrap_or_else(Timestamp::now);
        let edited_timestamp = msg
            .get("edited_timestamp")
            .and_then(Value::as_str)
            .and_then(Timestamp::parse_rfc3339);
        let content = msg
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let attachments = msg
            .get("attachments")
            .and_then(Value::as_array)
            .map(|a| a.iter().map(Attachment::from_json).collect())
            .unwrap_or_default();
        let embeds = msg
            .get("embeds")
            .and_then(Value::as_array)
            .map(|a| a.iter().map(Embed::from_json).collect())
            .unwrap_or_default();
        let stickers = msg
            .get("sticker_items")
            .and_then(Value::as_array)
            .map(|a| a.iter().map(Sticker::from_json).collect())
            .unwrap_or_default();
        Self {
            timestamp,
            edited_timestamp,
            content,
            attachments,
            embeds,
            stickers,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MessageKind {
    Default = 0,
    RecipientAdd = 1,
    RecipientRemove = 2,
    Call = 3,
    ChannelNameChange = 4,
    ChannelIconChange = 5,
    ChannelPinnedMessage = 6,
    GuildMemberJoin = 7,
    ThreadCreated = 18,
    Reply = 19,
    ChatInputCommand = 20,
    ThreadStarterMessage = 21,
    ContextMenuCommand = 23,
    Other = 255,
}

impl MessageKind {
    pub fn from_u64(v: u64) -> Self {
        match v {
            0 => Self::Default,
            1 => Self::RecipientAdd,
            2 => Self::RecipientRemove,
            3 => Self::Call,
            4 => Self::ChannelNameChange,
            5 => Self::ChannelIconChange,
            6 => Self::ChannelPinnedMessage,
            7 => Self::GuildMemberJoin,
            18 => Self::ThreadCreated,
            19 => Self::Reply,
            20 => Self::ChatInputCommand,
            21 => Self::ThreadStarterMessage,
            23 => Self::ContextMenuCommand,
            _ => Self::Other,
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Default => "Default",
            Self::RecipientAdd => "RecipientAdd",
            Self::RecipientRemove => "RecipientRemove",
            Self::Call => "Call",
            Self::ChannelNameChange => "ChannelNameChange",
            Self::ChannelIconChange => "ChannelIconChange",
            Self::ChannelPinnedMessage => "ChannelPinnedMessage",
            Self::GuildMemberJoin => "GuildMemberJoin",
            Self::ThreadCreated => "ThreadCreated",
            Self::Reply => "Reply",
            Self::ChatInputCommand => "ChatInputCommand",
            Self::ThreadStarterMessage => "ThreadStarterMessage",
            Self::ContextMenuCommand => "ContextMenuCommand",
            Self::Other => "Default",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    pub id: Snowflake,
    pub kind: MessageKind,
    pub author: User,
    pub timestamp: Timestamp,
    pub edited_timestamp: Option<Timestamp>,
    pub is_pinned: bool,
    pub content: String,
    pub attachments: Vec<Attachment>,
    pub embeds: Vec<Embed>,
    pub stickers: Vec<Sticker>,
    pub reactions: Vec<Reaction>,
    pub mentioned_users: Vec<User>,
    pub reference: Option<MessageReference>,
    pub referenced_message: Option<Box<Message>>,
    pub forwarded_message: Option<MessageSnapshot>,
    pub poll: Option<Poll>,
}

impl Message {
    #[inline]
    pub fn is_system_notification(&self) -> bool {
        matches!(
            self.kind,
            MessageKind::RecipientAdd
                | MessageKind::RecipientRemove
                | MessageKind::Call
                | MessageKind::ChannelNameChange
                | MessageKind::ChannelIconChange
                | MessageKind::ChannelPinnedMessage
                | MessageKind::GuildMemberJoin
                | MessageKind::ThreadCreated
        )
    }

    #[inline]
    pub fn is_reply_like(&self) -> bool {
        matches!(
            self.kind,
            MessageKind::Reply
                | MessageKind::ChatInputCommand
                | MessageKind::ContextMenuCommand
        )
    }

    pub fn is_empty(&self) -> bool {
        self.content.is_empty()
            && self.attachments.is_empty()
            && self.embeds.is_empty()
            && self.stickers.is_empty()
            && self.poll.is_none()
            && self.forwarded_message.is_none()
    }

    pub fn fallback_content(&self) -> String {
        match self.kind {
            MessageKind::RecipientAdd => {
                if let Some(u) = self.mentioned_users.first() {
                    format!("Added {} to the group.", u.display_name)
                } else {
                    "Added a recipient.".to_string()
                }
            }
            MessageKind::RecipientRemove => {
                if let Some(u) = self.mentioned_users.first() {
                    format!("Removed {} from the group.", u.display_name)
                } else {
                    "Left the group.".to_string()
                }
            }
            MessageKind::Call => "Started a call.".to_string(),
            MessageKind::ChannelNameChange => {
                format!("Changed the channel name: {}", self.content)
            }
            MessageKind::ChannelIconChange => "Changed the channel icon.".to_string(),
            MessageKind::ChannelPinnedMessage => "Pinned a message.".to_string(),
            MessageKind::GuildMemberJoin => "Joined the server.".to_string(),
            MessageKind::ThreadCreated => format!("Started a thread: {}", self.content),
            _ => self.content.clone(),
        }
    }

    pub fn referenced_users(&self) -> Vec<&User> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        if seen.insert(self.author.id) {
            out.push(&self.author);
        }
        for u in &self.mentioned_users {
            if seen.insert(u.id) {
                out.push(u);
            }
        }
        if let Some(ref_msg) = &self.referenced_message
            && seen.insert(ref_msg.author.id)
        {
            out.push(&ref_msg.author);
        }
        out
    }

    pub fn from_json(v: &Value) -> Self {
        let id = parse_snowflake(v.get("id")).unwrap_or(Snowflake::ZERO);
        let kind = MessageKind::from_u64(v.get("type").and_then(Value::as_u64).unwrap_or(0));
        let author = v.get("author").map(User::from_json).unwrap_or_else(|| User {
            id: Snowflake::ZERO,
            is_bot: false,
            discriminator: None,
            name: "Unknown".to_string(),
            display_name: "Unknown".to_string(),
            avatar_url: image_cdn::fallback_user_avatar_url(0),
        });
        let timestamp = v
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(Timestamp::parse_rfc3339)
            .unwrap_or_else(|| id.to_timestamp());
        let edited_timestamp = v
            .get("edited_timestamp")
            .and_then(Value::as_str)
            .and_then(Timestamp::parse_rfc3339);
        let is_pinned = v.get("pinned").and_then(Value::as_bool).unwrap_or(false);
        let content = v
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let attachments = v
            .get("attachments")
            .and_then(Value::as_array)
            .map(|a| a.iter().map(Attachment::from_json).collect())
            .unwrap_or_default();
        let embeds = v
            .get("embeds")
            .and_then(Value::as_array)
            .map(|a| a.iter().map(Embed::from_json).collect())
            .unwrap_or_default();
        let stickers = v
            .get("sticker_items")
            .and_then(Value::as_array)
            .map(|a| a.iter().map(Sticker::from_json).collect())
            .unwrap_or_default();
        let reactions = v
            .get("reactions")
            .and_then(Value::as_array)
            .map(|a| a.iter().map(Reaction::from_json).collect())
            .unwrap_or_default();
        let mentioned_users = v
            .get("mentions")
            .and_then(Value::as_array)
            .map(|a| a.iter().map(User::from_json).collect())
            .unwrap_or_default();
        let reference = v.get("message_reference").map(MessageReference::from_json);
        let referenced_message = v
            .get("referenced_message")
            .filter(|rm| rm.is_object())
            .map(|rm| Box::new(Message::from_json(rm)));
        let forwarded_message = v
            .get("message_snapshots")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .map(MessageSnapshot::from_json);
        let poll = v.get("poll").filter(|p| p.is_object()).map(Poll::from_json);
        Self {
            id,
            kind,
            author,
            timestamp,
            edited_timestamp,
            is_pinned,
            content,
            attachments,
            embeds,
            stickers,
            reactions,
            mentioned_users,
            reference,
            referenced_message,
            forwarded_message,
            poll,
        }
    }
}

pub fn try_extract_invite_code(raw_url: &str) -> Option<&str> {
    url_util::try_extract_invite_code(raw_url)
}

pub fn parse_snowflake(v: Option<&Value>) -> Option<Snowflake> {
    match v? {
        Value::String(s) => s.parse::<u64>().ok().map(Snowflake),
        Value::Number(n) => n.as_u64().map(Snowflake),
        _ => None,
    }
}

pub mod image_cdn {
    use super::write_u64_into;
    use crate::snowflake::Snowflake;

    pub fn write_standard_emoji_url_into(emoji_name: &str, out: &mut Vec<u8>) {
        out.extend_from_slice(b"https://cdn.jsdelivr.net/gh/jdecked/twemoji@15.1.0/assets/svg/");
        let has_zwj = emoji_name.contains('\u{200d}');
        let mut first = true;
        const HEX: &[u8; 16] = b"0123456789abcdef";
        for ch in emoji_name.chars() {
            let cp = ch as u32;
            if !has_zwj && cp == 0xfe0f {
                continue;
            }
            if !first {
                out.push(b'-');
            }
            first = false;
            let mut tmp = [0u8; 8];
            let mut n = cp;
            let mut idx = 8usize;
            if n == 0 {
                idx = 7;
                tmp[7] = b'0';
            } else {
                while n > 0 {
                    idx -= 1;
                    tmp[idx] = HEX[(n & 0xf) as usize];
                    n >>= 4;
                }
            }
            out.extend_from_slice(&tmp[idx..]);
        }
        out.extend_from_slice(b".svg");
    }

    pub fn standard_emoji_url(emoji_name: &str) -> String {
        let mut out = Vec::with_capacity(80);
        write_standard_emoji_url_into(emoji_name, &mut out);
        unsafe { String::from_utf8_unchecked(out) }
    }

    pub fn write_custom_emoji_url_into(emoji_id: Snowflake, is_animated: bool, out: &mut Vec<u8>) {
        out.extend_from_slice(b"https://cdn.discordapp.com/emojis/");
        write_u64_into(emoji_id.0, out);
        out.extend_from_slice(if is_animated { b".gif" } else { b".png" });
    }

    pub fn custom_emoji_url(emoji_id: Snowflake, is_animated: bool) -> String {
        let mut out = Vec::with_capacity(64);
        write_custom_emoji_url_into(emoji_id, is_animated, &mut out);
        unsafe { String::from_utf8_unchecked(out) }
    }

    pub fn guild_icon_url(guild_id: Snowflake, icon_hash: &str, size: u32) -> String {
        let ext = if icon_hash.starts_with("a_") { "gif" } else { "png" };
        format!("https://cdn.discordapp.com/icons/{guild_id}/{icon_hash}.{ext}?size={size}")
    }

    pub fn channel_icon_url(channel_id: Snowflake, icon_hash: &str, size: u32) -> String {
        let ext = if icon_hash.starts_with("a_") { "gif" } else { "png" };
        format!(
            "https://cdn.discordapp.com/channel-icons/{channel_id}/{icon_hash}.{ext}?size={size}"
        )
    }

    pub fn user_avatar_url(user_id: Snowflake, avatar_hash: &str, size: u32) -> String {
        let ext = if avatar_hash.starts_with("a_") { "gif" } else { "png" };
        format!("https://cdn.discordapp.com/avatars/{user_id}/{avatar_hash}.{ext}?size={size}")
    }

    pub fn fallback_user_avatar_url(index: usize) -> String {
        format!("https://cdn.discordapp.com/embed/avatars/{index}.png")
    }

    pub fn member_avatar_url(
        guild_id: Snowflake,
        user_id: Snowflake,
        avatar_hash: &str,
        size: u32,
    ) -> String {
        let ext = if avatar_hash.starts_with("a_") { "gif" } else { "png" };
        format!(
            "https://cdn.discordapp.com/guilds/{guild_id}/users/{user_id}/avatars/{avatar_hash}.{ext}?size={size}"
        )
    }

    pub fn sticker_url(sticker_id: Snowflake, ext: &str) -> String {
        format!("https://cdn.discordapp.com/stickers/{sticker_id}.{ext}")
    }
}
