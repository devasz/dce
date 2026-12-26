use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message as WsMessage;

use crate::error::{DceError, Result};
use crate::models::{Channel, Guild, Message, parse_snowflake};
use crate::snowflake::Snowflake;
use crate::{log_info, log_warn};

pub const GATEWAY_INTENTS: u64 = (1 << 0) | (1 << 9) | (1 << 12) | (1 << 15);

#[derive(Debug, Clone)]
pub enum GatewayEvent {
    Ready {
        bot_user_id: Snowflake,
        bot_username: String,
    },
    GuildCreate {
        guild: Guild,
        channels: Vec<Channel>,
    },
    MessageCreate {
        channel_id: Snowflake,
        guild_id: Option<Snowflake>,
        message: Box<Message>,
    },
}

pub async fn run_gateway_loop(
    gateway_url: String,
    bot_token: String,
    tx: mpsc::Sender<GatewayEvent>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<()> {
    let mut session_id: Option<String> = None;
    let mut resume_url: Option<String> = None;
    let mut last_seq: Option<u64> = None;

    loop {
        if *shutdown.borrow() {
            return Ok(());
        }
        let target_url = resume_url.clone().unwrap_or_else(|| gateway_url.clone());
        match connect_once(
            &target_url,
            &bot_token,
            &tx,
            &mut session_id,
            &mut resume_url,
            &mut last_seq,
            &mut shutdown,
        )
        .await
        {
            Ok(()) => {
                if *shutdown.borrow() {
                    return Ok(());
                }
                log_warn!("Gateway disconnected; reconnecting in 4s");
            }
            Err(e) => {
                log_warn!("Gateway session error: {e}; reconnecting in 4s");
            }
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(4)) => {}
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    return Ok(());
                }
            }
        }
    }
}

async fn connect_once(
    url: &str,
    bot_token: &str,
    tx: &mpsc::Sender<GatewayEvent>,
    session_id: &mut Option<String>,
    resume_url: &mut Option<String>,
    last_seq: &mut Option<u64>,
    shutdown: &mut watch::Receiver<bool>,
) -> Result<()> {
    let (ws_stream, _) = connect_async(url)
        .await
        .map_err(|e| DceError::Gateway(format!("WebSocket connect failed: {e}")))?;
    let (mut write, mut read) = ws_stream.split();

    let hello_msg = tokio::time::timeout(Duration::from_secs(15), read.next())
        .await
        .map_err(|_| DceError::Gateway("Timed out waiting for Hello".into()))?
        .ok_or_else(|| DceError::Gateway("Stream ended before Hello".into()))?
        .map_err(|e| DceError::Gateway(format!("WS read error: {e}")))?;

    let hello_json: Value = serde_json::from_str(&hello_msg.to_string())?;
    let interval_ms = hello_json
        .get("d")
        .and_then(|d| d.get("heartbeat_interval"))
        .and_then(Value::as_u64)
        .unwrap_or(41_250);

    let init_payload = if let (Some(sid), Some(seq)) = (session_id.as_ref(), *last_seq) {
        json!({
            "op": 6,
            "d": {
                "token": bot_token,
                "session_id": sid,
                "seq": seq
            }
        })
    } else {
        json!({
            "op": 2,
            "d": {
                "token": bot_token,
                "intents": GATEWAY_INTENTS,
                "properties": {
                    "os": "linux",
                    "browser": "dce",
                    "device": "dce"
                }
            }
        })
    };

    write
        .send(WsMessage::Text(init_payload.to_string().into()))
        .await
        .map_err(|e| DceError::Gateway(format!("Failed to send Identify/Resume: {e}")))?;

    let mut heartbeat = tokio::time::interval(Duration::from_millis(interval_ms));
    heartbeat.tick().await;

    loop {
        tokio::select! {
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    let _ = write.send(WsMessage::Close(None)).await;
                    return Ok(());
                }
            }
            _ = heartbeat.tick() => {
                let hb = json!({ "op": 1, "d": *last_seq });
                write
                    .send(WsMessage::Text(hb.to_string().into()))
                    .await
                    .map_err(|e| DceError::Gateway(format!("Heartbeat failed: {e}")))?;
            }
            frame = read.next() => {
                let Some(item) = frame else {
                    return Ok(());
                };
                let msg = item.map_err(|e| DceError::Gateway(format!("WS frame error: {e}")))?;
                match msg {
                    WsMessage::Text(txt) => {
                        let payload: Value = match serde_json::from_str(&txt) {
                            Ok(v) => v,
                            Err(_) => continue,
                        };
                        if let Some(s) = payload.get("s").and_then(Value::as_u64) {
                            *last_seq = Some(s);
                        }
                        let op = payload.get("op").and_then(Value::as_u64).unwrap_or(0);
                        match op {
                            0 => {
                                let event_name = payload.get("t").and_then(Value::as_str).unwrap_or("");
                                if let Some(d) = payload.get("d") {
                                    match event_name {
                                        "READY" => {
                                            *session_id = d.get("session_id").and_then(Value::as_str).map(ToString::to_string);
                                            *resume_url = d.get("resume_gateway_url").and_then(Value::as_str).map(|u| format!("{u}/?v=10&encoding=json"));
                                            let bot_id = d.get("user").and_then(|u| parse_snowflake(u.get("id"))).unwrap_or(Snowflake::ZERO);
                                            let bot_name = d.get("user").and_then(|u| u.get("username")).and_then(Value::as_str).unwrap_or("dce-bot").to_string();
                                            log_info!("Discord Gateway READY bot_user_id={bot_id} bot_username={bot_name}");
                                            let _ = tx.send(GatewayEvent::Ready { bot_user_id: bot_id, bot_username: bot_name }).await;
                                        }
                                        "GUILD_CREATE" => {
                                            let guild = Guild::from_json(d);
                                            let mut channels = Vec::new();
                                            if let Some(arr) = d.get("channels").and_then(Value::as_array) {
                                                for item in arr {
                                                    let mut ch = Channel::from_json(item, None, None);
                                                    if ch.guild_id == Snowflake::ZERO {
                                                        ch.guild_id = guild.id;
                                                    }
                                                    channels.push(ch);
                                                }
                                            }
                                            if let Some(arr) = d.get("threads").and_then(Value::as_array) {
                                                for item in arr {
                                                    let mut ch = Channel::from_json(item, None, None);
                                                    if ch.guild_id == Snowflake::ZERO {
                                                        ch.guild_id = guild.id;
                                                    }
                                                    channels.push(ch);
                                                }
                                            }
                                            let _ = tx.send(GatewayEvent::GuildCreate { guild, channels }).await;
                                        }
                                        "MESSAGE_CREATE" => {
                                            let channel_id = parse_snowflake(d.get("channel_id")).unwrap_or(Snowflake::ZERO);
                                            let guild_id = parse_snowflake(d.get("guild_id"));
                                            let message = Box::new(Message::from_json(d));
                                            let _ = tx.send(GatewayEvent::MessageCreate { channel_id, guild_id, message }).await;
                                        }
                                        _ => {}
                                    }
                                }
                            }
                            1 => {
                                let hb = json!({ "op": 1, "d": *last_seq });
                                let _ = write.send(WsMessage::Text(hb.to_string().into())).await;
                            }
                            7 => {
                                return Ok(());
                            }
                            9 => {
                                *session_id = None;
                                *resume_url = None;
                                *last_seq = None;
                                return Ok(());
                            }
                            _ => {}
                        }
                    }
                    WsMessage::Close(_) => return Ok(()),
                    _ => {}
                }
            }
        }
    }
}
