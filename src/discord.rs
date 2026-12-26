use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use futures_util::stream::{self, StreamExt};
use reqwest::multipart::{Form, Part};
use reqwest::{Client, Method, Response, StatusCode};
use serde_json::{Value, json};
use tokio::sync::{Mutex, mpsc};
use crate::url_util::join_base_url;

use crate::error::{DceError, Result};
use crate::models::{
    Channel, ChannelKind, Emoji, Guild, Member, Message, MessageKind, RateLimitPreference, Role,
    TokenKind, User, parse_snowflake,
};
use crate::rate_limit::{RouteRateLimiter, parse_retry_after};
use crate::snowflake::Snowflake;

pub const DEFAULT_API_BASE: &str = "https://discord.com/api/v10/";

#[derive(Clone)]
pub struct DiscordClient {
    http: Client,
    base_url: String,
    token: String,
    rate_limit_preference: RateLimitPreference,
    resolved_token_kind: Arc<Mutex<Option<TokenKind>>>,
    limiter: Arc<RouteRateLimiter>,
}

impl DiscordClient {
    pub fn new(token: impl Into<String>, rate_limit_preference: RateLimitPreference) -> Result<Self> {
        Self::with_base_url(DEFAULT_API_BASE, token, rate_limit_preference)
    }

    pub fn with_base_url(
        base_url: &str,
        token: impl Into<String>,
        rate_limit_preference: RateLimitPreference,
    ) -> Result<Self> {
        let mut normalized = base_url.to_string();
        if !normalized.ends_with('/') {
            normalized.push('/');
        }
        let http = Client::builder()
            .pool_idle_timeout(Duration::from_secs(90))
            .timeout(Duration::from_secs(60))
            .build()?;
        Ok(Self {
            http,
            base_url: normalized,
            token: token.into(),
            rate_limit_preference,
            resolved_token_kind: Arc::new(Mutex::new(None)),
            limiter: Arc::new(RouteRateLimiter::new()),
        })
    }

    pub fn http_client(&self) -> Client {
        self.http.clone()
    }

    pub async fn resolve_token_kind(&self) -> Result<TokenKind> {
        if let Some(kind) = *self.resolved_token_kind.lock().await {
            return Ok(kind);
        }
        let user_resp = self.send_raw(Method::GET, "users/@me", TokenKind::User, None).await?;
        if user_resp.status() != StatusCode::UNAUTHORIZED {
            *self.resolved_token_kind.lock().await = Some(TokenKind::User);
            return Ok(TokenKind::User);
        }
        let bot_resp = self.send_raw(Method::GET, "users/@me", TokenKind::Bot, None).await?;
        if bot_resp.status() != StatusCode::UNAUTHORIZED {
            *self.resolved_token_kind.lock().await = Some(TokenKind::Bot);
            return Ok(TokenKind::Bot);
        }
        Err(DceError::fatal("Authentication token is invalid."))
    }

    async fn send_raw(
        &self,
        method: Method,
        relative_path: &str,
        token_kind: TokenKind,
        body: Option<Value>,
    ) -> Result<Response> {
        let route = RouteRateLimiter::route_key(relative_path);
        let full_url = join_base_url(&self.base_url, relative_path);
        let auth_val = match token_kind {
            TokenKind::Bot => format!("Bot {}", self.token),
            TokenKind::User => self.token.clone(),
        };

        for attempt in 0..8u32 {
            if self.rate_limit_preference.is_respected_for(token_kind) {
                self.limiter.wait_before_request(&route).await;
            }

            let mut req = self
                .http
                .request(method.clone(), full_url.clone())
                .header("Authorization", &auth_val);
            if let Some(ref payload) = body {
                let raw_json = serde_json::to_vec(payload)?;
                req = req
                    .header("Content-Type", "application/json")
                    .body(raw_json);
            }

            match req.send().await {
                Ok(resp) => {
                    if self.rate_limit_preference.is_respected_for(token_kind) {
                        self.limiter.record_headers(&route, resp.headers()).await;
                    }
                    let status = resp.status();
                    if (status == StatusCode::TOO_MANY_REQUESTS
                        || status == StatusCode::REQUEST_TIMEOUT
                        || status.is_server_error())
                        && attempt < 7 {
                            let delay = parse_retry_after(resp.headers()).unwrap_or_else(|| {
                                Duration::from_secs((1u64 << attempt.min(5)) + 1)
                            });
                            tokio::time::sleep(delay).await;
                            continue;
                        }
                    return Ok(resp);
                }
                Err(err) => {
                    if attempt < 7 && (err.is_timeout() || err.is_connect() || err.is_request()) {
                        let delay = Duration::from_secs((1u64 << attempt.min(5)) + 1);
                        tokio::time::sleep(delay).await;
                        continue;
                    }
                    return Err(DceError::Http(err));
                }
            }
        }
        Err(DceError::fatal(format!(
            "Request to '{relative_path}' exhausted all retries."
        )))
    }

    async fn get_json(&self, path: &str) -> Result<Value> {
        let kind = self.resolve_token_kind().await?;
        let resp = self.send_raw(Method::GET, path, kind, None).await?;
        let status = resp.status();
        if !status.is_success() {
            return match status {
                StatusCode::UNAUTHORIZED => {
                    Err(DceError::fatal("Authentication token is invalid."))
                }
                StatusCode::FORBIDDEN => Err(DceError::non_fatal(format!(
                    "Request to '{path}' failed: forbidden."
                ))),
                StatusCode::NOT_FOUND => Err(DceError::non_fatal(format!(
                    "Request to '{path}' failed: not found."
                ))),
                _ => {
                    let body = resp.text().await.unwrap_or_default();
                    Err(DceError::fatal(format!(
                        "Request to '{path}' failed ({status}): {body}"
                    )))
                }
            };
        }
        let bytes = resp.bytes().await?;
        Ok(serde_json::from_slice::<Value>(&bytes)?)
    }

    async fn try_get_json(&self, path: &str) -> Result<Option<Value>> {
        let kind = self.resolve_token_kind().await?;
        let resp = self.send_raw(Method::GET, path, kind, None).await?;
        if resp.status().is_success() {
            let bytes = resp.bytes().await?;
            Ok(Some(serde_json::from_slice::<Value>(&bytes)?))
        } else if resp.status() == StatusCode::UNAUTHORIZED {
            Err(DceError::fatal("Authentication token is invalid."))
        } else {
            Ok(None)
        }
    }

    pub async fn get_current_user(&self) -> Result<User> {
        let json = self.get_json("users/@me").await?;
        Ok(User::from_json(&json))
    }

    pub async fn ensure_message_content_intent(&self) -> Result<()> {
        if self.resolve_token_kind().await? != TokenKind::Bot {
            return Ok(());
        }
        let app = self.get_json("applications/@me").await?;
        let flags = app.get("flags").and_then(Value::as_u64).unwrap_or(0);
        let has_intent = (flags & (1 << 18)) != 0 || (flags & (1 << 19)) != 0;
        if !has_intent {
            return Err(DceError::fatal(
                "Provided bot account is missing the MESSAGE_CONTENT privileged intent.",
            ));
        }
        Ok(())
    }

    pub async fn get_user_guilds(&self) -> Result<Vec<Guild>> {
        let mut guilds = vec![Guild::direct_messages()];
        let mut after = Snowflake::ZERO;
        loop {
            let path = format!("users/@me/guilds?limit=100&after={after}");
            let json = self.get_json(&path).await?;
            let arr = json.as_array().map(Vec::as_slice).unwrap_or(&[]);
            if arr.is_empty() {
                break;
            }
            for item in arr {
                let g = Guild::from_json(item);
                after = g.id;
                guilds.push(g);
            }
            if arr.len() < 100 {
                break;
            }
        }
        Ok(guilds)
    }

    pub async fn get_guild(&self, guild_id: Snowflake) -> Result<Guild> {
        if guild_id == Snowflake::ZERO {
            return Ok(Guild::direct_messages());
        }
        let json = self.get_json(&format!("guilds/{guild_id}")).await?;
        Ok(Guild::from_json(&json))
    }

    pub async fn get_guild_channels(&self, guild_id: Snowflake) -> Result<Vec<Channel>> {
        if guild_id == Snowflake::ZERO {
            let json = self.get_json("users/@me/channels").await?;
            let arr = json.as_array().map(Vec::as_slice).unwrap_or(&[]);
            return Ok(arr
                .iter()
                .map(|c| Channel::from_json(c, None, None))
                .collect());
        }
        let json = self.get_json(&format!("guilds/{guild_id}/channels")).await?;
        let mut raw: Vec<&Value> = json
            .as_array()
            .map(|a| a.iter().collect())
            .unwrap_or_default();
        raw.sort_by_key(|v| {
            (
                v.get("position").and_then(Value::as_i64).unwrap_or(0),
                parse_snowflake(v.get("id")).unwrap_or(Snowflake::ZERO),
            )
        });

        let mut parents: HashMap<Snowflake, Channel> = HashMap::new();
        let mut cat_pos = 1i32;
        for v in &raw {
            if v.get("type").and_then(Value::as_u64) == Some(ChannelKind::GuildCategory as u64) {
                let ch = Channel::from_json(v, None, Some(cat_pos));
                parents.insert(ch.id, ch);
                cat_pos += 1;
            }
        }

        let mut out = Vec::with_capacity(raw.len());
        for (pos, v) in raw.into_iter().enumerate() {
            let parent = parse_snowflake(v.get("parent_id"))
                .and_then(|pid| parents.get(&pid).cloned());
            out.push(Channel::from_json(v, parent, Some(pos as i32)));
        }
        Ok(out)
    }

    pub async fn get_guild_roles(&self, guild_id: Snowflake) -> Result<Vec<Role>> {
        if guild_id == Snowflake::ZERO {
            return Ok(Vec::new());
        }
        let json = self.get_json(&format!("guilds/{guild_id}/roles")).await?;
        let arr = json.as_array().map(Vec::as_slice).unwrap_or(&[]);
        Ok(arr.iter().map(Role::from_json).collect())
    }

    pub async fn try_get_guild_member(
        &self,
        guild_id: Snowflake,
        member_id: Snowflake,
    ) -> Result<Option<Member>> {
        if guild_id == Snowflake::ZERO {
            return Ok(None);
        }
        let opt = self
            .try_get_json(&format!("guilds/{guild_id}/members/{member_id}"))
            .await?;
        Ok(opt.map(|v| Member::from_json(&v, guild_id)))
    }

    pub async fn try_get_user(&self, user_id: Snowflake) -> Result<Option<User>> {
        let opt = self.try_get_json(&format!("users/{user_id}")).await?;
        Ok(opt.map(|v| User::from_json(&v)))
    }

    pub async fn get_channel(&self, channel_id: Snowflake) -> Result<Channel> {
        let json = self.get_json(&format!("channels/{channel_id}")).await?;
        let parent = if let Some(pid) = parse_snowflake(json.get("parent_id")) {
            self.try_get_channel_depth(pid, 4).await?
        } else {
            None
        };
        Ok(Channel::from_json(&json, parent, None))
    }

    pub async fn try_get_channel(&self, channel_id: Snowflake) -> Result<Option<Channel>> {
        self.try_get_channel_depth(channel_id, 4).await
    }

    fn try_get_channel_depth<'a>(
        &'a self,
        channel_id: Snowflake,
        depth: u8,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Option<Channel>>> + Send + 'a>>
    {
        Box::pin(async move {
            let Some(json) = self.try_get_json(&format!("channels/{channel_id}")).await? else {
                return Ok(None);
            };
            let parent = if depth > 0 {
                if let Some(pid) = parse_snowflake(json.get("parent_id")) {
                    self.try_get_channel_depth(pid, depth - 1).await?
                } else {
                    None
                }
            } else {
                None
            };
            Ok(Some(Channel::from_json(&json, parent, None)))
        })
    }

    pub async fn get_channel_threads(
        &self,
        channels: &[Channel],
        include_archived: bool,
        before: Option<Snowflake>,
        after: Option<Snowflake>,
    ) -> Result<Vec<Channel>> {
        self.get_channel_threads_bounded(channels, include_archived, before, after, None)
            .await
    }

    pub async fn get_channel_threads_bounded(
        &self,
        channels: &[Channel],
        include_archived: bool,
        before: Option<Snowflake>,
        after: Option<Snowflake>,
        max_pages_per_channel: Option<usize>,
    ) -> Result<Vec<Channel>> {
        let filtered: Vec<Channel> = channels
            .iter()
            .filter(|c| {
                matches!(
                    c.kind,
                    ChannelKind::GuildTextChat | ChannelKind::GuildNews | ChannelKind::GuildForum
                ) && (!c.is_empty() || c.is_forum())
            })
            .filter(|c| before.is_none_or(|b| c.may_have_messages_before(b) || c.is_forum()))
            .cloned()
            .collect();

        let mut seen = HashSet::new();
        let mut threads = Vec::new();
        let kind = self.resolve_token_kind().await?;

        if kind == TokenKind::User {
            let mut jobs = Vec::with_capacity(filtered.len() * if include_archived { 2 } else { 1 });
            for ch in filtered {
                jobs.push((ch.clone(), false));
                if include_archived {
                    jobs.push((ch, true));
                }
            }
            let client = self.clone();
            let batches: Vec<Result<Vec<Channel>>> = stream::iter(jobs)
                .map(move |(ch, is_archived)| {
                    let cli = client.clone();
                    async move {
                        let mut found = Vec::new();
                        let mut offset = 0usize;
                        let mut pages = 0usize;
                        loop {
                            if let Some(cap) = max_pages_per_channel
                                && pages >= cap
                            {
                                break;
                            }
                            pages += 1;
                            let path = format!(
                                "channels/{}/threads/search?sort_by=last_message_time&sort_order=desc&archived={is_archived}&offset={offset}",
                                ch.id
                            );
                            let Some(resp) = cli.try_get_json(&path).await? else {
                                break;
                            };
                            let arr = resp
                                .get("threads")
                                .and_then(Value::as_array)
                                .map(Vec::as_slice)
                                .unwrap_or(&[]);
                            let mut early_break = false;
                            for item in arr {
                                let thread = Channel::from_json(item, Some(ch.clone()), None);
                                if let Some(a) = after
                                    && !thread.may_have_messages_after(a)
                                {
                                    early_break = true;
                                    break;
                                }
                                found.push(thread);
                                offset += 1;
                            }
                            if early_break
                                || arr.is_empty()
                                || !resp
                                    .get("has_more")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(false)
                            {
                                break;
                            }
                        }
                        Ok(found)
                    }
                })
                .buffer_unordered(8)
                .collect()
                .await;

            for batch in batches {
                for thread in batch? {
                    if seen.insert(thread.id) {
                        threads.push(thread);
                    }
                }
            }
        } else {
            let mut guild_ids = HashSet::new();
            let mut parents_by_id = HashMap::new();
            for ch in &filtered {
                guild_ids.insert(ch.guild_id);
                parents_by_id.insert(ch.id, ch.clone());
            }
            for gid in guild_ids {
                if gid == Snowflake::ZERO {
                    continue;
                }
                let resp = self.get_json(&format!("guilds/{gid}/threads/active")).await?;
                let arr = resp
                    .get("threads")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                for item in arr {
                    let parent = parse_snowflake(item.get("parent_id"))
                        .and_then(|pid| parents_by_id.get(&pid).cloned());
                    if parent.is_some() {
                        let thread = Channel::from_json(item, parent, None);
                        if seen.insert(thread.id) {
                            threads.push(thread);
                        }
                    }
                }
            }
            if include_archived {
                let mut jobs: Vec<(Channel, bool)> = Vec::with_capacity(filtered.len() * 2);
                for ch in filtered {
                    jobs.push((ch.clone(), false));
                    jobs.push((ch, true));
                }
                let client = self.clone();
                let batches: Vec<Result<Vec<Channel>>> = stream::iter(jobs)
                    .map(move |(ch, is_private)| {
                        let cli = client.clone();
                        let archive_type = if is_private { "private" } else { "public" };
                        async move {
                            let mut found = Vec::new();
                            let mut cur_before = before.map(|b| b.to_timestamp().to_rfc3339_utc());
                            let mut pages = 0usize;
                            loop {
                                if let Some(cap) = max_pages_per_channel
                                    && pages >= cap
                                {
                                    break;
                                }
                                pages += 1;
                                let path = match &cur_before {
                                    Some(b) => format!(
                                        "channels/{}/threads/archived/{archive_type}?before={}",
                                        ch.id,
                                        urlencoding_simple(b)
                                    ),
                                    None => format!("channels/{}/threads/archived/{archive_type}", ch.id),
                                };
                                let Some(resp) = cli.try_get_json(&path).await? else {
                                    break;
                                };
                                let arr = resp
                                    .get("threads")
                                    .and_then(Value::as_array)
                                    .map(Vec::as_slice)
                                    .unwrap_or(&[]);
                                for item in arr {
                                    let thread = Channel::from_json(item, Some(ch.clone()), None);
                                    cur_before = item
                                        .get("thread_metadata")
                                        .and_then(|m| m.get("archive_timestamp"))
                                        .and_then(Value::as_str)
                                        .map(ToString::to_string);
                                    found.push(thread);
                                }
                                if arr.is_empty()
                                    || !resp
                                        .get("has_more")
                                        .and_then(Value::as_bool)
                                        .unwrap_or(false)
                                {
                                    break;
                                }
                            }
                            Ok(found)
                        }
                    })
                    .buffer_unordered(8)
                    .collect()
                    .await;

                for batch in batches {
                    for thread in batch? {
                        if seen.insert(thread.id) {
                            threads.push(thread);
                        }
                    }
                }
            }
        }
        Ok(threads)
    }

    pub async fn fetch_recent_messages(
        &self,
        channel_id: Snowflake,
        after: Option<Snowflake>,
        before: Option<Snowflake>,
        limit: usize,
    ) -> Result<Vec<Message>> {
        let cap = limit.clamp(1, 500);
        let mut cursor = before;
        let mut collected = Vec::with_capacity(cap.min(100));
        while collected.len() < cap {
            let page_limit = (cap - collected.len()).min(100);
            let path = match cursor {
                Some(b) => format!("channels/{channel_id}/messages?limit={page_limit}&before={b}"),
                None => format!("channels/{channel_id}/messages?limit={page_limit}"),
            };
            let Some(resp) = self.try_get_json(&path).await? else {
                break;
            };
            let arr = resp.as_array().map(Vec::as_slice).unwrap_or(&[]);
            if arr.is_empty() {
                break;
            }
            let mut reached_after = false;
            let mut oldest_id = None;
            for item in arr {
                let msg = Message::from_json(item);
                oldest_id = Some(msg.id);
                if let Some(a) = after
                    && msg.id <= a
                {
                    reached_after = true;
                    break;
                }
                if before.is_none_or(|b| msg.id < b) {
                    collected.push(msg);
                    if collected.len() >= cap {
                        break;
                    }
                }
            }
            if reached_after || arr.len() < page_limit {
                break;
            }
            let Some(next_cursor) = oldest_id else {
                break;
            };
            if cursor == Some(next_cursor) {
                break;
            }
            cursor = Some(next_cursor);
        }
        collected.reverse();
        Ok(collected)
    }

    pub async fn fetch_messages_around(
        &self,
        channel_id: Snowflake,
        message_id: Snowflake,
        limit: usize,
    ) -> Result<Vec<Message>> {
        let cap = limit.clamp(1, 100);
        let path = format!("channels/{channel_id}/messages?around={message_id}&limit={cap}");
        let resp = self.get_json(&path).await?;
        let arr = resp.as_array().map(Vec::as_slice).unwrap_or(&[]);
        let mut msgs: Vec<Message> = arr.iter().map(Message::from_json).collect();
        msgs.reverse();
        Ok(msgs)
    }

    pub async fn try_get_message(
        &self,
        channel_id: Snowflake,
        message_id: Snowflake,
    ) -> Result<Option<Message>> {
        let path = format!("channels/{channel_id}/messages?around={message_id}&limit=1");
        let Some(resp) = self.try_get_json(&path).await? else {
            return Ok(None);
        };
        let arr = resp.as_array().map(Vec::as_slice).unwrap_or(&[]);
        Ok(arr
            .iter()
            .map(Message::from_json)
            .find(|m| m.id == message_id))
    }

    async fn try_get_boundary_message(
        &self,
        channel_id: Snowflake,
        after: Option<Snowflake>,
        before: Option<Snowflake>,
        is_reverse: bool,
    ) -> Result<Option<Message>> {
        let path = if !is_reverse {
            match before {
                Some(b) => format!("channels/{channel_id}/messages?limit=1&before={b}"),
                None => format!("channels/{channel_id}/messages?limit=1"),
            }
        } else {
            let a = after.unwrap_or(Snowflake::ZERO);
            format!("channels/{channel_id}/messages?limit=1&after={a}")
        };
        let Some(resp) = self.try_get_json(&path).await? else {
            return Ok(None);
        };
        let arr = resp.as_array().map(Vec::as_slice).unwrap_or(&[]);
        Ok(arr.first().map(Message::from_json))
    }

    pub async fn fetch_messages_streaming(
        &self,
        channel_id: Snowflake,
        after: Option<Snowflake>,
        before: Option<Snowflake>,
        is_reverse: bool,
        tx: mpsc::Sender<Message>,
    ) -> Result<u64> {
        let Some(omega) = self
            .try_get_boundary_message(channel_id, after, before, is_reverse)
            .await?
        else {
            return Ok(0);
        };

        if (!is_reverse && after.is_some_and(|a| omega.timestamp < a.to_timestamp()))
            || (is_reverse && before.is_some_and(|b| omega.timestamp > b.to_timestamp()))
        {
            return Ok(0);
        }

        let mut cursor = if !is_reverse {
            Some(after.unwrap_or(Snowflake::ZERO))
        } else {
            before
        };
        let mut total = 0u64;

        loop {
            let path = match (is_reverse, cursor) {
                (false, Some(c)) => format!("channels/{channel_id}/messages?limit=100&after={c}"),
                (false, None) => format!("channels/{channel_id}/messages?limit=100&after=0"),
                (true, Some(c)) => format!("channels/{channel_id}/messages?limit=100&before={c}"),
                (true, None) => format!("channels/{channel_id}/messages?limit=100"),
            };

            let resp = self.get_json(&path).await?;
            let arr = resp.as_array().map(Vec::as_slice).unwrap_or(&[]);
            if arr.is_empty() {
                break;
            }

            let mut batch: Vec<Message> = arr.iter().map(Message::from_json).collect();
            if !is_reverse {
                batch.reverse();
            }

            if batch.iter().all(|m| m.is_empty()) {
                self.ensure_message_content_intent().await?;
            }

            let last_id = batch.last().map(|m| m.id);
            let mut finished = false;
            for msg in batch {
                if (!is_reverse && msg.id > omega.id) || (is_reverse && msg.id < omega.id) {
                    finished = true;
                    break;
                }
                let actual = if msg.kind == MessageKind::ThreadStarterMessage {
                    if let Some(ref r) = msg.reference {
                        if let (Some(rcid), Some(rmid)) = (r.channel_id, r.message_id) {
                            self.try_get_message(rcid, rmid).await?.unwrap_or(msg)
                        } else {
                            msg
                        }
                    } else {
                        msg
                    }
                } else {
                    msg
                };
                if tx.send(actual).await.is_err() {
                    finished = true;
                    break;
                }
                total += 1;
                if cursor == Some(omega.id) {
                    finished = true;
                    break;
                }
            }

            if finished {
                break;
            }
            if let Some(lid) = last_id {
                if lid == omega.id {
                    break;
                }
                cursor = Some(lid);
            } else {
                break;
            }
        }
        Ok(total)
    }

    pub async fn get_message_reactions(
        &self,
        channel_id: Snowflake,
        message_id: Snowflake,
        emoji: &Emoji,
    ) -> Result<Vec<User>> {
        let reaction_name = match emoji.id {
            Some(id) => format!("{}:{id}", emoji.name),
            None => emoji.name.clone(),
        };
        let encoded = urlencoding_simple(&reaction_name);
        let mut users = Vec::new();
        let mut after = Snowflake::ZERO;
        loop {
            let path = format!(
                "channels/{channel_id}/messages/{message_id}/reactions/{encoded}?limit=100&after={after}"
            );
            let Some(resp) = self.try_get_json(&path).await? else {
                break;
            };
            let arr = resp.as_array().map(Vec::as_slice).unwrap_or(&[]);
            if arr.is_empty() {
                break;
            }
            for item in arr {
                let u = User::from_json(item);
                after = u.id;
                users.push(u);
            }
            if arr.len() < 100 {
                break;
            }
        }
        Ok(users)
    }

    pub async fn send_bot_message(
        &self,
        channel_id: Snowflake,
        content: &str,
        reply_to: Option<Snowflake>,
    ) -> Result<Snowflake> {
        let mut payload = json!({ "content": content });
        if let Some(mid) = reply_to {
            payload["message_reference"] = json!({ "message_id": mid.to_string() });
        }
        let resp = self
            .send_raw(
                Method::POST,
                &format!("channels/{channel_id}/messages"),
                TokenKind::Bot,
                Some(payload),
            )
            .await?;
        let status = resp.status();
        let bytes = resp.bytes().await?;
        let val: Value = serde_json::from_slice(&bytes)?;
        if !status.is_success() {
            return Err(DceError::non_fatal(format!(
                "Failed to send message ({status}): {val}"
            )));
        }
        Ok(parse_snowflake(val.get("id")).unwrap_or(Snowflake::ZERO))
    }

    pub async fn edit_bot_message(
        &self,
        channel_id: Snowflake,
        message_id: Snowflake,
        content: &str,
    ) -> Result<()> {
        let payload = json!({ "content": content });
        let resp = self
            .send_raw(
                Method::PATCH,
                &format!("channels/{channel_id}/messages/{message_id}"),
                TokenKind::Bot,
                Some(payload),
            )
            .await?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(DceError::non_fatal(format!(
                "Failed to edit message ({status}): {body}"
            )));
        }
        Ok(())
    }

    pub async fn delete_bot_message(
        &self,
        channel_id: Snowflake,
        message_id: Snowflake,
    ) -> Result<()> {
        let _ = self
            .send_raw(
                Method::DELETE,
                &format!("channels/{channel_id}/messages/{message_id}"),
                TokenKind::Bot,
                None,
            )
            .await;
        Ok(())
    }

    pub async fn send_bot_file(
        &self,
        channel_id: Snowflake,
        content: &str,
        file_path: &Path,
    ) -> Result<()> {
        let bytes = tokio::fs::read(file_path).await?;
        let file_name = file_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("export.bin")
            .to_string();
        let form = Form::new()
            .text("payload_json", json!({ "content": content }).to_string())
            .part("files[0]", Part::bytes(bytes).file_name(file_name));
        let full_url = join_base_url(&self.base_url, &format!("channels/{channel_id}/messages"));
        let resp = self
            .http
            .post(full_url)
            .header("Authorization", format!("Bot {}", self.token))
            .multipart(form)
            .send()
            .await?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(DceError::non_fatal(format!(
                "Failed to upload file ({status}): {body}"
            )));
        }
        Ok(())
    }

    pub async fn get_gateway_url(&self) -> Result<String> {
        let resp = self
            .send_raw(Method::GET, "gateway/bot", TokenKind::Bot, None)
            .await?;
        let status = resp.status();
        let bytes = resp.bytes().await?;
        let val: Value = serde_json::from_slice(&bytes)?;
        if !status.is_success() {
            return Err(DceError::Gateway(format!(
                "Failed to fetch gateway URL ({status}): {val}"
            )));
        }
        let base = val
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or("wss://gateway.discord.gg");
        Ok(format!("{base}/?v=10&encoding=json"))
    }
}

fn urlencoding_simple(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(*b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}
