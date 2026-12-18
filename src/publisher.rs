use std::time::Duration;

use anyhow::{Context, Result};
use async_nats::HeaderMap;
use async_nats::jetstream::stream::{
    Config as StreamConfig, DiscardPolicy, RetentionPolicy, StorageType,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tracing::info;

pub const STREAM_SUBJECTS: &[&str] = &["chat.messages.>"];
pub const STREAM_MAX_BYTES: i64 = 1_073_741_824;
pub const STREAM_MAX_AGE_SECS: u64 = 7 * 24 * 3600;
pub const STREAM_DUPLICATE_WINDOW_SECS: u64 = 120;

#[derive(Clone, Debug)]
pub struct PublisherConfig {
    pub nats_subject: String,
    pub youtube_channel: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MessageCreate {
    pub body: String,
    pub source: i32,
    pub message_id: String,
    pub author_id: String,
    pub author: String,
    pub stream_id: String,
    pub channel_id: String,
}

#[derive(Debug, Clone)]
pub struct ChatMessage {
    pub id: String,
    pub author: String,
    pub author_id: String,
    pub text: String,
    pub timestamp: DateTime<Utc>,
    pub platform: String,
    pub stream_id: String,
}

impl ChatMessage {
    pub fn system(text: String) -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            author: "system".into(),
            author_id: String::new(),
            text,
            timestamp: Utc::now(),
            platform: "system".into(),
            stream_id: String::new(),
        }
    }
}

pub fn to_message_create(message: &ChatMessage, channel: &str) -> MessageCreate {
    MessageCreate {
        body: message.text.clone(),
        source: 1,
        message_id: message.id.clone(),
        author_id: if message.author_id.is_empty() {
            message.author.clone()
        } else {
            message.author_id.clone()
        },
        author: message.author.clone(),
        stream_id: message.stream_id.clone(),
        channel_id: channel.trim_start_matches('@').to_string(),
    }
}

pub fn nats_connect_options(
    dsn: &str,
) -> Result<(async_nats::ConnectOptions, async_nats::ServerAddr)> {
    let addr: async_nats::ServerAddr = dsn
        .parse()
        .map_err(|e| anyhow::anyhow!("parse nats url: {e}"))?;
    let options = match (addr.username(), addr.password()) {
        (Some(user), Some(pass)) => {
            async_nats::ConnectOptions::with_user_and_password(user.to_string(), pass.to_string())
        }
        (Some(user), None) => {
            async_nats::ConnectOptions::with_user_and_password(user.to_string(), String::new())
        }
        _ => async_nats::ConnectOptions::default(),
    };
    Ok((options, addr))
}

pub async fn ensure_stream(
    jetstream: &async_nats::jetstream::Context,
    stream_name: &str,
) -> Result<()> {
    if jetstream.get_stream(stream_name).await.is_ok() {
        return Ok(());
    }
    let config = StreamConfig {
        name: stream_name.to_string(),
        subjects: STREAM_SUBJECTS.iter().map(|s| s.to_string()).collect(),
        max_bytes: STREAM_MAX_BYTES,
        max_age: Duration::from_secs(STREAM_MAX_AGE_SECS),
        duplicate_window: Duration::from_secs(STREAM_DUPLICATE_WINDOW_SECS),
        retention: RetentionPolicy::Limits,
        discard: DiscardPolicy::Old,
        storage: StorageType::File,
        ..Default::default()
    };
    jetstream
        .create_stream(config)
        .await
        .with_context(|| format!("create {stream_name} stream"))?;
    Ok(())
}

pub async fn publish_message(
    client: &async_nats::Client,
    message: &ChatMessage,
    config: &PublisherConfig,
) -> Result<()> {
    let payload = to_message_create(message, &config.youtube_channel);
    let bytes = serde_json::to_vec(&payload).context("serialize message")?;
    let mut headers = HeaderMap::new();
    headers.insert("Nats-Msg-Id", format!("YOUTUBE:{}", payload.message_id));
    client
        .publish_with_headers(config.nats_subject.clone(), headers, bytes.into())
        .await
        .context("publish to nats")?;
    client.flush().await.context("flush nats")?;
    info!(
        message_id = %payload.message_id,
        author_id = %payload.author_id,
        "Published message"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_message() -> ChatMessage {
        ChatMessage {
            id: "yt-1".into(),
            author: "@viewer".into(),
            author_id: "UCabc".into(),
            text: "hello".into(),
            timestamp: Utc::now(),
            platform: "youtube".into(),
            stream_id: "VID1".into(),
        }
    }

    #[test]
    fn maps_fields_to_message_create() {
        let create = to_message_create(&make_message(), "@channel");
        assert_eq!(create.body, "hello");
        assert_eq!(create.source, 1);
        assert_eq!(create.message_id, "yt-1");
        assert_eq!(create.author_id, "UCabc");
        assert_eq!(create.author, "@viewer");
        assert_eq!(create.stream_id, "VID1");
        assert_eq!(create.channel_id, "channel");
        let mut with_empty = make_message();
        with_empty.author_id.clear();
        assert_eq!(
            to_message_create(&with_empty, "channel").author_id,
            "@viewer"
        );
    }

    #[test]
    fn extracts_nats_credentials() {
        let (_, addr) = nats_connect_options("nats://app:secret@localhost:4222").unwrap();
        assert_eq!(addr.username(), Some("app"));
        assert_eq!(addr.password(), Some("secret"));
    }
}
