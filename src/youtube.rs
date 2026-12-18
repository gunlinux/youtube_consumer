use std::collections::VecDeque;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use regex::Regex;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tracing::{debug, warn};
use uuid::Uuid;

use crate::publisher::ChatMessage;

pub const DEFAULT_UA: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 \
(KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36";
const LIVE_CHAT_API: &str = "https://www.youtube.com/youtubei/v1/live_chat/get_live_chat";
const CONTINUATION_KEYS: [&str; 4] = [
    "invalidationContinuationData",
    "timedContinuationData",
    "reloadContinuationData",
    "liveChatReplayContinuationData",
];
const IDLE_BACKOFF_MIN_S: f64 = 1.0;
const IDLE_BACKOFF_MAX_S: f64 = 60.0;

static YT_CFG_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"ytcfg\.set\s*\(\s*(\{.+?\})\s*\)\s*;").unwrap());
static YT_INITIAL_DATA_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?:window\s*\[\s*["']ytInitialData["']\s*\]|ytInitialData)\s*=\s*(\{.+?\})\s*;\s*(?:var\s+(?:meta|head)|</script|\n)"#,
    )
    .unwrap()
});
static YT_VIDEO_ID_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[?&]v=([A-Za-z0-9_-]{11})").unwrap());
static YT_CANONICAL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"<link[^>]+rel=["']canonical["'][^>]+href=["']([^"']+)["']"#).unwrap()
});
static YT_OG_URL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"<meta[^>]+property=["']og:url["'][^>]+content=["']([^"']+)["']"#).unwrap()
});
static YT_VIDEO_ID_JSON_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#""videoId"\s*:\s*"([A-Za-z0-9_-]{11})""#).unwrap());

#[derive(Debug, Clone)]
pub enum YouTubeError {
    Bootstrap(String),
    HttpStatus(u16),
    Transport(String),
    Other(String),
}

impl YouTubeError {
    pub fn is_offline(&self) -> bool {
        matches!(
            self,
            YouTubeError::Bootstrap(_) | YouTubeError::HttpStatus(400)
        )
    }
}

impl std::fmt::Display for YouTubeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            YouTubeError::Bootstrap(msg) => write!(f, "{msg}"),
            YouTubeError::HttpStatus(400) => {
                write!(f, "no active stream (channel may be offline)")
            }
            YouTubeError::HttpStatus(status) => write!(f, "HTTP {status}"),
            YouTubeError::Transport(msg) => write!(f, "{msg}"),
            YouTubeError::Other(msg) => write!(f, "{msg}"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub status: u16,
    pub final_url: String,
    pub text: String,
    pub json: Option<Value>,
}

#[async_trait]
pub trait HttpClient: Send + Sync {
    async fn get(&self, url: &str) -> Result<HttpResponse, String>;
    async fn post_json(&self, url: &str, body: &Value) -> Result<HttpResponse, String>;
}

#[async_trait]
pub trait Sleeper: Send + Sync {
    async fn sleep(&self, seconds: f64);
}

pub struct TokioSleeper;

#[async_trait]
impl Sleeper for TokioSleeper {
    async fn sleep(&self, seconds: f64) {
        if seconds > 0.0 {
            tokio::time::sleep(Duration::from_secs_f64(seconds)).await;
        }
    }
}

#[derive(Clone)]
pub struct ReqwestHttp {
    client: reqwest::Client,
}

impl ReqwestHttp {
    pub fn new() -> Result<Self, String> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .redirect(reqwest::redirect::Policy::limited(10))
            .user_agent(DEFAULT_UA)
            .default_headers({
                let mut headers = reqwest::header::HeaderMap::new();
                headers.insert(
                    reqwest::header::ACCEPT_LANGUAGE,
                    "en-US,en;q=0.9".parse().unwrap(),
                );
                headers.insert(
                    reqwest::header::COOKIE,
                    "CONSENT=YES+cb; SOCS=CAI".parse().unwrap(),
                );
                headers
            })
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Self { client })
    }
}

#[async_trait]
impl HttpClient for ReqwestHttp {
    async fn get(&self, url: &str) -> Result<HttpResponse, String> {
        let response = self
            .client
            .get(url)
            .send()
            .await
            .map_err(|e| e.to_string())?;
        let status = response.status().as_u16();
        let final_url = response.url().to_string();
        let text = response.text().await.map_err(|e| e.to_string())?;
        Ok(HttpResponse {
            status,
            final_url,
            text,
            json: None,
        })
    }

    async fn post_json(&self, url: &str, body: &Value) -> Result<HttpResponse, String> {
        let response = self
            .client
            .post(url)
            .json(body)
            .send()
            .await
            .map_err(|e| e.to_string())?;
        let status = response.status().as_u16();
        let final_url = response.url().to_string();
        let text = response.text().await.map_err(|e| e.to_string())?;
        let json = serde_json::from_str(&text).ok();
        Ok(HttpResponse {
            status,
            final_url,
            text,
            json,
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ChatEntry {
    pub message_id: Option<String>,
    pub author: String,
    pub author_id: String,
    pub message: String,
    pub timestamp: Option<i64>,
}

#[derive(Debug)]
pub struct Bootstrap {
    pub api_key: String,
    pub context: Value,
    pub continuation: String,
}

fn walk<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    match value {
        Value::Object(map) => {
            if let Some(found) = map.get(key) {
                return Some(found);
            }
            for child in map.values() {
                if let Some(found) = walk(child, key) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(items) => {
            for child in items {
                if let Some(found) = walk(child, key) {
                    return Some(found);
                }
            }
            None
        }
        _ => None,
    }
}

fn value_to_string(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

pub fn extract_continuation(continuations: Option<&Value>) -> (Option<String>, f64) {
    let Some(Value::Array(items)) = continuations else {
        return (None, 0.0);
    };
    let Some(Value::Object(cont)) = items.first() else {
        return (None, 0.0);
    };
    for key in CONTINUATION_KEYS {
        if let Some(Value::Object(data)) = cont.get(key) {
            let continuation = value_to_string(data.get("continuation"));
            if continuation.is_empty() {
                continue;
            }
            let timeout_ms = data.get("timeoutMs");
            let truthy = match timeout_ms {
                Some(Value::Null) | None => false,
                Some(Value::Number(n)) => n.as_f64().map(|v| v != 0.0).unwrap_or(false),
                Some(Value::String(s)) => !s.is_empty(),
                Some(Value::Bool(b)) => *b,
                _ => false,
            };
            let sleep_s = if truthy {
                let ms = match timeout_ms {
                    Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
                    Some(Value::String(s)) => s.parse::<f64>().unwrap_or(0.0),
                    _ => 0.0,
                };
                (ms / 1000.0).clamp(1.0, 10.0)
            } else {
                2.0
            };
            return (Some(continuation), sleep_s);
        }
    }
    (None, 0.0)
}

pub fn extract_bootstrap(html: &str) -> Result<Bootstrap, YouTubeError> {
    let bootstrap_error = || YouTubeError::Bootstrap("Unable to parse initial video data".into());
    let cfg_capture = YT_CFG_RE.captures(html).ok_or_else(bootstrap_error)?;
    let ytcfg: Value = serde_json::from_str(&cfg_capture[1]).map_err(|_| bootstrap_error())?;
    let api_key = ytcfg
        .get("INNERTUBE_API_KEY")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(bootstrap_error)?
        .to_string();
    let context = ytcfg
        .get("INNERTUBE_CONTEXT")
        .filter(|v| v.is_object())
        .cloned()
        .ok_or_else(bootstrap_error)?;
    let data_capture = YT_INITIAL_DATA_RE
        .captures(html)
        .ok_or_else(bootstrap_error)?;
    let initial: Value = serde_json::from_str(&data_capture[1]).map_err(|_| bootstrap_error())?;
    let lcr = walk(&initial, "liveChatRenderer")
        .filter(|v| v.is_object())
        .ok_or_else(bootstrap_error)?;
    let (continuation, _) = extract_continuation(lcr.get("continuations"));
    let continuation = continuation.ok_or_else(bootstrap_error)?;
    Ok(Bootstrap {
        api_key,
        context,
        continuation,
    })
}

fn author_name(renderer: &serde_json::Map<String, Value>) -> String {
    match renderer.get("authorName") {
        Some(Value::Object(map)) => {
            let simple = value_to_string(map.get("simpleText"));
            if simple.is_empty() {
                "unknown".into()
            } else {
                simple
            }
        }
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        Some(Value::String(_)) | None | Some(Value::Null) => "unknown".into(),
        Some(other) => value_to_string(Some(other)),
    }
}

fn parse_ts(renderer: &serde_json::Map<String, Value>) -> Option<i64> {
    match renderer.get("timestampUsec") {
        Some(Value::Number(n)) => n.as_i64(),
        Some(Value::String(s)) => s.parse::<i64>().ok(),
        _ => None,
    }
}

pub fn runs_to_text(runs: &[Value]) -> String {
    let mut out = String::new();
    for run in runs {
        if let Some(text) = run.get("text") {
            out.push_str(&value_to_string(Some(text)));
        } else if let Some(emoji) = run.get("emoji") {
            let shortcuts = emoji.get("shortcuts").and_then(Value::as_array);
            let name = shortcuts
                .and_then(|s| s.first())
                .map(|v| value_to_string(Some(v)))
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    let id = value_to_string(emoji.get("emojiId"));
                    if id.is_empty() { None } else { Some(id) }
                });
            if let Some(name) = name {
                out.push_str(&name);
            }
        }
    }
    out
}

fn runs_of(renderer: &serde_json::Map<String, Value>) -> Vec<Value> {
    renderer
        .get("message")
        .and_then(|m| m.get("runs"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

pub fn renderer_to_entry(item: &Value) -> Option<ChatEntry> {
    if let Some(Value::Object(text_msg)) = item.get("liveChatTextMessageRenderer") {
        let text = runs_to_text(&runs_of(text_msg));
        if text.is_empty() {
            return None;
        }
        return Some(ChatEntry {
            message_id: text_msg
                .get("id")
                .map(|v| value_to_string(Some(v)))
                .filter(|s| !s.is_empty()),
            author: author_name(text_msg),
            author_id: value_to_string(text_msg.get("authorExternalChannelId")),
            message: text,
            timestamp: parse_ts(text_msg),
        });
    }
    if let Some(Value::Object(paid_msg)) = item.get("liveChatPaidMessageRenderer") {
        let text = runs_to_text(&runs_of(paid_msg));
        let amount = paid_msg
            .get("purchaseAmountText")
            .and_then(|v| v.get("simpleText"))
            .map(|v| value_to_string(Some(v)))
            .unwrap_or_default();
        let prefix = if amount.is_empty() {
            "[SC] ".to_string()
        } else {
            format!("[SC {amount}] ")
        };
        return Some(ChatEntry {
            message_id: paid_msg
                .get("id")
                .map(|v| value_to_string(Some(v)))
                .filter(|s| !s.is_empty()),
            author: author_name(paid_msg),
            author_id: value_to_string(paid_msg.get("authorExternalChannelId")),
            message: format!("{prefix}{text}"),
            timestamp: parse_ts(paid_msg),
        });
    }
    None
}

pub fn collect_action_entries(action: &Value, out: &mut VecDeque<ChatEntry>) {
    if let Some(item) = action.get("addChatItemAction").and_then(|v| v.get("item"))
        && item.is_object()
    {
        if let Some(entry) = renderer_to_entry(item) {
            out.push_back(entry);
        }
        return;
    }
    if let Some(actions) = action
        .get("replayChatItemAction")
        .and_then(|v| v.get("actions"))
        .and_then(Value::as_array)
    {
        for inner in actions {
            collect_action_entries(inner, out);
        }
    }
}

pub fn map_entry(entry: &ChatEntry, stream_id: &str) -> Option<ChatMessage> {
    if entry.message.is_empty() {
        return None;
    }
    let author = if entry.author.is_empty() {
        "unknown".to_string()
    } else {
        entry.author.clone()
    };
    let timestamp = entry
        .timestamp
        .filter(|&t| t != 0)
        .and_then(DateTime::<Utc>::from_timestamp_micros)
        .unwrap_or_else(Utc::now);
    Some(ChatMessage {
        id: entry
            .message_id
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| Uuid::new_v4().to_string()),
        author,
        author_id: entry.author_id.clone(),
        text: entry.message.clone(),
        timestamp,
        platform: "youtube".into(),
        stream_id: stream_id.to_string(),
    })
}

pub fn extract_video_id(url: &str) -> String {
    YT_VIDEO_ID_RE
        .captures(url)
        .map(|c| c[1].to_string())
        .unwrap_or_default()
}

pub struct YouTubeLiveChatPoller {
    http: Arc<dyn HttpClient>,
    sleeper: Arc<dyn Sleeper>,
    api_url: String,
    context: Value,
    continuation: Option<String>,
    pending: VecDeque<ChatEntry>,
    pending_sleep: Option<f64>,
    finished: bool,
}

impl YouTubeLiveChatPoller {
    pub async fn open(
        http: Arc<dyn HttpClient>,
        watch_url: &str,
        sleeper: Arc<dyn Sleeper>,
    ) -> Result<Self, YouTubeError> {
        let response = http.get(watch_url).await.map_err(YouTubeError::Transport)?;
        if response.status >= 400 {
            return Err(YouTubeError::HttpStatus(response.status));
        }
        let bootstrap = extract_bootstrap(&response.text)?;
        let api_url = format!(
            "{LIVE_CHAT_API}?key={}&prettyPrint=false",
            bootstrap.api_key
        );
        Ok(Self {
            http,
            sleeper,
            api_url,
            context: bootstrap.context,
            continuation: Some(bootstrap.continuation),
            pending: VecDeque::new(),
            pending_sleep: None,
            finished: false,
        })
    }

    async fn post_chat(&mut self, body: &Value) -> Result<Value, YouTubeError> {
        const MAX_RETRIES: usize = 3;
        let mut backoff = 1.0_f64;
        let mut last_transport_error: Option<String> = None;
        for attempt in 0..=MAX_RETRIES {
            match self.http.post_json(&self.api_url, body).await {
                Ok(response) => {
                    let status = response.status;
                    if (status == 429 || status >= 500) && attempt < MAX_RETRIES {
                        self.sleeper.sleep(backoff).await;
                        backoff *= 2.0;
                        continue;
                    }
                    if status >= 400 {
                        return Err(YouTubeError::HttpStatus(status));
                    }
                    let Some(json) = response.json else {
                        return Err(YouTubeError::Other("invalid json response".into()));
                    };
                    return Ok(json);
                }
                Err(err) => {
                    if attempt < MAX_RETRIES {
                        self.sleeper.sleep(backoff).await;
                        backoff *= 2.0;
                        last_transport_error = Some(err);
                        continue;
                    }
                    last_transport_error = Some(err);
                }
            }
        }
        match last_transport_error {
            Some(err) => Err(YouTubeError::Transport(err)),
            None => Err(YouTubeError::Other("retries exhausted".into())),
        }
    }

    pub async fn next_entry(&mut self) -> Result<Option<ChatEntry>, YouTubeError> {
        loop {
            if let Some(entry) = self.pending.pop_front() {
                return Ok(Some(entry));
            }
            if self.finished {
                return Ok(None);
            }
            let Some(continuation) = self.continuation.clone() else {
                self.finished = true;
                return Ok(None);
            };
            if let Some(sleep_s) = self.pending_sleep.take()
                && sleep_s > 0.0
            {
                self.sleeper.sleep(sleep_s).await;
            }
            let body = json!({
                "context": self.context,
                "continuation": continuation,
            });
            let payload = self.post_chat(&body).await?;
            let Some(lcc) = payload
                .get("continuationContents")
                .and_then(|v| v.get("liveChatContinuation"))
                .filter(|v| v.is_object())
            else {
                self.finished = true;
                return Ok(None);
            };
            let empty = Vec::new();
            let actions = lcc
                .get("actions")
                .and_then(Value::as_array)
                .unwrap_or(&empty);
            for action in actions {
                collect_action_entries(action, &mut self.pending);
            }
            let (next, sleep_s) = extract_continuation(lcc.get("continuations"));
            self.continuation = next;
            self.pending_sleep = Some(sleep_s);
            if self.continuation.is_none() {
                self.finished = true;
            }
        }
    }
}

pub struct YouTubeProvider {
    channel: String,
    http: Arc<dyn HttpClient>,
    sleeper: Arc<dyn Sleeper>,
}

impl YouTubeProvider {
    pub fn new(channel: &str) -> Result<Self, String> {
        let http = ReqwestHttp::new()?;
        Ok(Self {
            channel: channel.trim_start_matches('@').to_string(),
            http: Arc::new(http),
            sleeper: Arc::new(TokioSleeper),
        })
    }

    pub fn live_url(&self) -> String {
        format!("https://www.youtube.com/@{}/live", self.channel)
    }

    async fn resolve_video_url(&self) -> Option<String> {
        let live_url = self.live_url();
        let response = match self.http.get(&live_url).await {
            Ok(resp) => resp,
            Err(err) => {
                debug!("video URL resolution failed for {live_url}: {err}");
                return None;
            }
        };
        if response.status >= 400 {
            return None;
        }
        if let Some(caps) = YT_VIDEO_ID_RE.captures(&response.final_url) {
            return Some(format!("https://www.youtube.com/watch?v={}", &caps[1]));
        }
        let html = &response.text;
        if let Some(caps) = YT_CANONICAL_RE.captures(html) {
            let url = &caps[1];
            if url.contains("watch?v=")
                && let Some(vid) = YT_VIDEO_ID_RE.captures(url)
            {
                return Some(format!("https://www.youtube.com/watch?v={}", &vid[1]));
            }
        }
        if let Some(caps) = YT_OG_URL_RE.captures(html) {
            let url = &caps[1];
            if url.contains("watch?v=")
                && let Some(vid) = YT_VIDEO_ID_RE.captures(url)
            {
                return Some(format!("https://www.youtube.com/watch?v={}", &vid[1]));
            }
        }
        if let Some(caps) = YT_VIDEO_ID_JSON_RE.captures(html) {
            return Some(format!("https://www.youtube.com/watch?v={}", &caps[1]));
        }
        None
    }

    async fn open_chat(&self) -> Result<(String, YouTubeLiveChatPoller), YouTubeError> {
        let url = match self.resolve_video_url().await {
            Some(url) => url,
            None => {
                let fallback = self.live_url();
                warn!("could not resolve live video URL, trying {fallback}");
                fallback
            }
        };
        let poller =
            YouTubeLiveChatPoller::open(self.http.clone(), &url, self.sleeper.clone()).await?;
        Ok((url, poller))
    }

    pub async fn run(self, tx: mpsc::Sender<ChatMessage>) {
        let startup_time = Utc::now();
        let mut idle_gap = IDLE_BACKOFF_MIN_S;
        loop {
            let open_result = self.open_chat().await;
            match open_result {
                Err(err) => {
                    if !err.is_offline() {
                        let _ = tx
                            .send(ChatMessage::system(format!(
                                "[youtube] failed to open chat: {err}"
                            )))
                            .await;
                        return;
                    }
                    let text =
                        format!("[youtube] failed to open chat: {err}, retrying in {idle_gap:.0}s");
                    if tx.send(ChatMessage::system(text)).await.is_err() {
                        return;
                    }
                }
                Ok((url, mut poller)) => {
                    let stream_id = extract_video_id(&url);
                    let mut chat_live = false;
                    loop {
                        match poller.next_entry().await {
                            Err(err) => {
                                if !err.is_offline() {
                                    let _ = tx
                                        .send(ChatMessage::system(format!("[youtube] {err}")))
                                        .await;
                                    return;
                                }
                                let text = format!("[youtube] {err}, retrying in {idle_gap:.0}s");
                                if tx.send(ChatMessage::system(text)).await.is_err() {
                                    return;
                                }
                                break;
                            }
                            Ok(entry) => {
                                if !chat_live {
                                    idle_gap = IDLE_BACKOFF_MIN_S;
                                    chat_live = true;
                                }
                                let Some(entry) = entry else {
                                    let text = format!(
                                        "[youtube] live chat ended, retrying in {idle_gap:.0}s"
                                    );
                                    if tx.send(ChatMessage::system(text)).await.is_err() {
                                        return;
                                    }
                                    break;
                                };
                                if let Some(msg) = map_entry(&entry, &stream_id)
                                    && msg.timestamp >= startup_time
                                    && tx.send(msg).await.is_err()
                                {
                                    return;
                                }
                            }
                        }
                    }
                }
            }
            self.sleeper.sleep(idle_gap).await;
            idle_gap = (idle_gap * 2.0).min(IDLE_BACKOFF_MAX_S);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Mutex;

    struct RecordingSleeper {
        sleeps: Mutex<Vec<f64>>,
    }

    impl RecordingSleeper {
        fn new() -> Self {
            Self {
                sleeps: Mutex::new(Vec::new()),
            }
        }
        fn sleeps(&self) -> Vec<f64> {
            self.sleeps.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl Sleeper for RecordingSleeper {
        async fn sleep(&self, seconds: f64) {
            self.sleeps.lock().unwrap().push(seconds);
        }
    }

    struct FakeHttp {
        watch_html: String,
        post_responses: Mutex<VecDeque<HttpResponse>>,
        post_calls: Mutex<Vec<(String, Value)>>,
    }

    #[async_trait]
    impl HttpClient for FakeHttp {
        async fn get(&self, url: &str) -> Result<HttpResponse, String> {
            Ok(HttpResponse {
                status: 200,
                final_url: url.to_string(),
                text: self.watch_html.clone(),
                json: None,
            })
        }

        async fn post_json(&self, url: &str, body: &Value) -> Result<HttpResponse, String> {
            self.post_calls
                .lock()
                .unwrap()
                .push((url.to_string(), body.clone()));
            Ok(self
                .post_responses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(HttpResponse {
                    status: 200,
                    final_url: url.to_string(),
                    text: "{}".into(),
                    json: Some(json!({})),
                }))
        }
    }

    fn bootstrap_html(api_key: &str, continuation: &str) -> String {
        let ytcfg = json!({
            "INNERTUBE_API_KEY": api_key,
            "INNERTUBE_CONTEXT": {"client": {"clientName": "WEB", "clientVersion": "2.0"}}
        });
        let yt_initial = json!({
            "contents": {"twoColumnWatchNextResults": {"conversationBar": {
                "liveChatRenderer": {"continuations": [{"invalidationContinuationData": {
                    "continuation": continuation, "timeoutMs": 5000
                }}]}
            }}}
        });
        format!(
            "<html><script>ytcfg.set({});var ytInitialData = {};</script></html>",
            ytcfg, yt_initial
        )
    }

    fn action_response(continuation: Option<&str>, messages: &[(&str, &str)]) -> HttpResponse {
        let actions: Vec<Value> = messages
            .iter()
            .enumerate()
            .map(|(i, (author, text))| {
                json!({
                    "addChatItemAction": {"item": {"liveChatTextMessageRenderer": {
                        "id": format!("m{i}"),
                        "authorName": {"simpleText": author},
                        "authorExternalChannelId": format!("UC{i}"),
                        "timestampUsec": "1700000000000000",
                        "message": {"runs": [{"text": text}]}
                    }}}
                })
            })
            .collect();
        let continuations = match continuation {
            Some(c) => json!([{"invalidationContinuationData": {
                "continuation": c, "timeoutMs": 1000
            }}]),
            None => json!([]),
        };
        let payload = json!({
            "continuationContents": {"liveChatContinuation": {
                "actions": actions,
                "continuations": continuations
            }}
        });
        HttpResponse {
            status: 200,
            final_url: "https://www.youtube.com/youtubei/v1/live_chat/get_live_chat".into(),
            text: payload.to_string(),
            json: Some(payload),
        }
    }

    fn status_response(status: u16) -> HttpResponse {
        HttpResponse {
            status,
            final_url: String::new(),
            text: String::new(),
            json: None,
        }
    }

    #[test]
    fn maps_entry_fields() {
        let entry = ChatEntry {
            message_id: Some("abc".into()),
            author: "viewer1".into(),
            author_id: "UC123".into(),
            message: "Nice stream!".into(),
            timestamp: Some(1_700_000_000_000_000),
        };
        let msg = map_entry(&entry, "VIDEO1").unwrap();
        assert_eq!(msg.id, "abc");
        assert_eq!(msg.author, "viewer1");
        assert_eq!(msg.author_id, "UC123");
        assert_eq!(msg.text, "Nice stream!");
        assert_eq!(msg.platform, "youtube");
        assert_eq!(msg.stream_id, "VIDEO1");

        let empty = ChatEntry {
            message: String::new(),
            ..entry.clone()
        };
        assert!(map_entry(&empty, "").is_none());

        let no_id = ChatEntry {
            message_id: None,
            author: String::new(),
            ..entry
        };
        let generated = map_entry(&no_id, "").unwrap();
        assert!(!generated.id.is_empty());
        assert_eq!(generated.author, "unknown");
    }

    #[test]
    fn renderer_to_entry_variants() {
        let item = json!({
            "liveChatTextMessageRenderer": {
                "id": "Cg1",
                "message": {"runs": [{"text": "hi "}, {"text": "there"}]},
                "authorName": {"simpleText": "@viewer"},
                "authorExternalChannelId": "UCabc",
                "timestampUsec": "1700000000000000"
            }
        });
        let entry = renderer_to_entry(&item).unwrap();
        assert_eq!(entry.message_id.as_deref(), Some("Cg1"));
        assert_eq!(entry.author, "@viewer");
        assert_eq!(entry.author_id, "UCabc");
        assert_eq!(entry.message, "hi there");
        assert_eq!(entry.timestamp, Some(1_700_000_000_000_000));

        let paid = json!({
            "liveChatPaidMessageRenderer": {
                "id": "P1",
                "message": {"runs": [{"text": "thanks!"}]},
                "authorName": {"simpleText": "@fan"},
                "authorExternalChannelId": "UCfan",
                "purchaseAmountText": {"simpleText": "CHF 2.00"},
                "timestampUsec": "1700000000000000"
            }
        });
        let entry = renderer_to_entry(&paid).unwrap();
        assert_eq!(entry.message, "[SC CHF 2.00] thanks!");
        assert_eq!(entry.author_id, "UCfan");

        assert!(
            renderer_to_entry(&json!({"liveChatTextMessageRenderer": {"message": {"runs": []}}}))
                .is_none()
        );
        assert!(renderer_to_entry(&json!({"markChatItemAsDeletedAction": {}})).is_none());
    }

    #[test]
    fn runs_flatten_text_and_emoji() {
        let runs = vec![
            json!({"text": "hi "}),
            json!({"emoji": {"shortcuts": [":smile:"], "emojiId": "U+1F600"}}),
            json!({"text": "!"}),
        ];
        assert_eq!(runs_to_text(&runs), "hi :smile:!");
        let fallback = vec![json!({"emoji": {"emojiId": "UCabc"}})];
        assert_eq!(runs_to_text(&fallback), "UCabc");
    }

    #[test]
    fn collects_actions_and_unwraps_replay() {
        let mut out = VecDeque::new();
        let action = json!({
            "replayChatItemAction": {"actions": [{
                "addChatItemAction": {"item": {"liveChatTextMessageRenderer": {
                    "id": "m1",
                    "authorName": {"simpleText": "a"},
                    "message": {"runs": [{"text": "replayed"}]}
                }}}
            }]}
        });
        collect_action_entries(&action, &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].message, "replayed");

        let mut none = VecDeque::new();
        collect_action_entries(&json!({"markChatItemAsDeletedAction": {}}), &mut none);
        assert!(none.is_empty());
    }

    #[test]
    fn bootstrap_and_continuation_parsing() {
        let html = bootstrap_html("THE_KEY", "TOKEN0");
        let boot = extract_bootstrap(&html).unwrap();
        assert_eq!(boot.api_key, "THE_KEY");
        assert_eq!(boot.context["client"]["clientName"], "WEB");
        assert_eq!(boot.continuation, "TOKEN0");

        let ytcfg = json!({"INNERTUBE_API_KEY": "K", "INNERTUBE_CONTEXT": {"client": {}}});
        let initial = json!({"liveChatRenderer": {"continuations": [
            {"reloadContinuationData": {"continuation": "RC1"}}
        ]}});
        let html = format!(
            "<script>ytcfg.set({});ytInitialData = {};</script>",
            ytcfg, initial
        );
        assert_eq!(extract_bootstrap(&html).unwrap().continuation, "RC1");

        assert!(matches!(
            extract_bootstrap("<html>no ytcfg here</html>"),
            Err(YouTubeError::Bootstrap(_))
        ));
        let ytcfg = json!({"INNERTUBE_CONTEXT": {"client": {}}});
        let html = format!("<script>ytcfg.set({});</script>", ytcfg);
        assert!(extract_bootstrap(&html).is_err());

        let ytcfg = json!({"INNERTUBE_API_KEY": "K", "INNERTUBE_CONTEXT": {"client": {}}});
        let html = format!(
            "<script>ytcfg.set({});ytInitialData = {};</script>",
            ytcfg,
            json!({"contents": {"foo": "bar"}})
        );
        assert!(extract_bootstrap(&html).is_err());
    }

    #[test]
    fn continuation_variants_and_clamping() {
        let (token, sleep_s) = extract_continuation(Some(&json!([
            {"invalidationContinuationData": {"continuation": "T1", "timeoutMs": 3000}}
        ])));
        assert_eq!(token.as_deref(), Some("T1"));
        assert_eq!(sleep_s, 3.0);

        let (_, sleep_s) = extract_continuation(Some(&json!([
            {"timedContinuationData": {"continuation": "T", "timeoutMs": 60000}}
        ])));
        assert_eq!(sleep_s, 10.0);

        let (token, sleep_s) = extract_continuation(Some(&json!([
            {"reloadContinuationData": {"continuation": "T"}}
        ])));
        assert_eq!(token.as_deref(), Some("T"));
        assert_eq!(sleep_s, 2.0);

        assert_eq!(extract_continuation(Some(&json!([]))), (None, 0.0));
        assert_eq!(extract_continuation(None), (None, 0.0));
    }

    #[test]
    fn video_id_and_error_formatting() {
        assert_eq!(
            extract_video_id("https://www.youtube.com/watch?v=AbCdEfGh123"),
            "AbCdEfGh123"
        );
        assert_eq!(
            extract_video_id("https://www.youtube.com/@channel/live"),
            ""
        );
        assert_eq!(
            YouTubeError::HttpStatus(400).to_string(),
            "no active stream (channel may be offline)"
        );
        assert_eq!(YouTubeError::HttpStatus(500).to_string(), "HTTP 500");
    }

    #[tokio::test]
    async fn poller_yields_messages_and_advances_continuation() {
        let http = Arc::new(FakeHttp {
            watch_html: bootstrap_html("K1", "C0"),
            post_responses: Mutex::new(VecDeque::from(vec![
                action_response(Some("C1"), &[("alice", "hi")]),
                action_response(Some("C2"), &[("bob", "yo"), ("carol", "hey")]),
                action_response(None, &[]),
            ])),
            post_calls: Mutex::new(Vec::new()),
        });
        let sleeper = Arc::new(RecordingSleeper::new());
        let mut poller = YouTubeLiveChatPoller::open(
            http.clone(),
            "https://www.youtube.com/watch?v=test",
            sleeper.clone(),
        )
        .await
        .unwrap();
        let mut entries = Vec::new();
        while let Some(entry) = poller.next_entry().await.unwrap() {
            entries.push(entry);
        }
        assert_eq!(
            entries
                .iter()
                .map(|e| e.message.as_str())
                .collect::<Vec<_>>(),
            vec!["hi", "yo", "hey"]
        );
        let calls = http.post_calls.lock().unwrap();
        let continuations: Vec<&str> = calls
            .iter()
            .map(|(_, body)| body["continuation"].as_str().unwrap())
            .collect();
        assert_eq!(continuations, vec!["C0", "C1", "C2"]);
        assert!(calls[0].0.contains("key=K1"));
        assert!(calls[0].0.contains("prettyPrint=false"));
        assert_eq!(sleeper.sleeps(), vec![1.0, 1.0]);
    }

    #[tokio::test]
    async fn poller_retries_on_429_then_succeeds() {
        let http = Arc::new(FakeHttp {
            watch_html: bootstrap_html("K", "C0"),
            post_responses: Mutex::new(VecDeque::from(vec![
                status_response(429),
                action_response(None, &[("a", "ok")]),
            ])),
            post_calls: Mutex::new(Vec::new()),
        });
        let sleeper = Arc::new(RecordingSleeper::new());
        let mut poller = YouTubeLiveChatPoller::open(
            http.clone(),
            "https://www.youtube.com/watch?v=test",
            sleeper.clone(),
        )
        .await
        .unwrap();
        let entry = poller.next_entry().await.unwrap().unwrap();
        assert_eq!(entry.message, "ok");
        assert_eq!(http.post_calls.lock().unwrap().len(), 2);
        assert_eq!(sleeper.sleeps(), vec![1.0]);
    }

    #[tokio::test]
    async fn poller_raises_after_max_retries() {
        let responses: Vec<HttpResponse> = (0..10).map(|_| status_response(429)).collect();
        let http = Arc::new(FakeHttp {
            watch_html: bootstrap_html("K", "C0"),
            post_responses: Mutex::new(VecDeque::from(responses)),
            post_calls: Mutex::new(Vec::new()),
        });
        let sleeper = Arc::new(RecordingSleeper::new());
        let mut poller = YouTubeLiveChatPoller::open(
            http.clone(),
            "https://www.youtube.com/watch?v=test",
            sleeper.clone(),
        )
        .await
        .unwrap();
        let err = poller.next_entry().await.unwrap_err();
        assert!(matches!(err, YouTubeError::HttpStatus(429)));
        assert_eq!(http.post_calls.lock().unwrap().len(), 4);
    }

    #[tokio::test]
    async fn poller_bootstrap_error_on_broken_page() {
        let http = Arc::new(FakeHttp {
            watch_html: "<html>nothing useful here</html>".into(),
            post_responses: Mutex::new(VecDeque::new()),
            post_calls: Mutex::new(Vec::new()),
        });
        let sleeper = Arc::new(RecordingSleeper::new());
        let result =
            YouTubeLiveChatPoller::open(http, "https://www.youtube.com/watch?v=test", sleeper)
                .await;
        let err = match result {
            Err(err) => err,
            Ok(_) => panic!("expected bootstrap error"),
        };
        assert!(matches!(err, YouTubeError::Bootstrap(_)));
    }
}
