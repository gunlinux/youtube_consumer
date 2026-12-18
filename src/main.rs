mod publisher;
mod youtube;

use std::env;
use std::time::Duration;

use anyhow::{Context, Result};
use async_nats::jetstream;
use tokio::sync::mpsc;
use tracing::{error, info, warn};

use crate::publisher::{PublisherConfig, ensure_stream, nats_connect_options, publish_message};
use crate::youtube::YouTubeProvider;

#[derive(Clone, Debug)]
struct Config {
    youtube_channel: String,
    nats_url: String,
    nats_stream: String,
    nats_subject: String,
    sentry_dsn: String,
}

fn env_get(name: &str) -> Option<String> {
    if let Ok(value) = env::var(name) {
        return Some(value);
    }
    env::vars()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value)
}

fn env_or(name: &str, default: &str) -> String {
    env_get(name)
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| default.to_string())
}

impl Config {
    fn from_env() -> Self {
        Self {
            youtube_channel: env_get("YOUTUBE_CHANNEL").unwrap_or_default(),
            nats_url: env_or("NATS_URL", "nats://app:password@localhost:4222"),
            nats_stream: env_or("NATS_STREAM", "CHAT_MESSAGES"),
            nats_subject: env_or("NATS_SUBJECT", "chat.messages.youtube"),
            sentry_dsn: env_get("SENTRY_DSN").unwrap_or_default(),
        }
    }
}

fn parse_channel_arg() -> Result<Option<String>, String> {
    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--channel" {
            let value = args
                .next()
                .ok_or_else(|| "--channel requires a value".to_string())?;
            return Ok(Some(value));
        }
        if let Some(value) = arg.strip_prefix("--channel=") {
            return Ok(Some(value.to_string()));
        }
    }
    Ok(None)
}

fn log_system_message(text: &str) {
    if text.contains("no active stream") || text.contains("Unable to parse initial video data") {
        info!("{text}");
    } else {
        warn!("{text}");
    }
}

fn init_sentry(config: &Config) -> Option<sentry::ClientInitGuard> {
    if config.sentry_dsn.trim().is_empty() {
        return None;
    }
    let options = sentry::ClientOptions {
        release: sentry::release_name!(),
        environment: Some("production".into()),
        ..Default::default()
    };
    Some(sentry::init((config.sentry_dsn.clone(), options)))
}

async fn run(config: Config) -> Result<()> {
    let (options, addr) = nats_connect_options(&config.nats_url)?;
    let client = options.connect(addr).await.context("connect to nats")?;
    let jetstream = jetstream::new(client.clone());
    ensure_stream(&jetstream, &config.nats_stream).await?;

    let provider = YouTubeProvider::new(&config.youtube_channel).map_err(anyhow::Error::msg)?;
    let (tx, mut rx) = mpsc::channel(1000);
    let provider_handle = tokio::spawn(provider.run(tx));

    let publisher_config = PublisherConfig {
        nats_subject: config.nats_subject.clone(),
        youtube_channel: config.youtube_channel.clone(),
    };

    loop {
        tokio::select! {
            _ = shutdown_signal() => {
                info!("shutting down");
                provider_handle.abort();
                let _ = client.flush().await;
                return Ok(());
            }
            msg = rx.recv() => {
                let Some(msg) = msg else {
                    provider_handle.abort();
                    anyhow::bail!("provider stopped unexpectedly");
                };
                if msg.platform == "system" {
                    log_system_message(&msg.text);
                    continue;
                }
                publish_message(&client, &msg, &publisher_config).await?;
            }
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    dotenvy::dotenv().ok();
    let filter = env::var("RUST_LOG")
        .or_else(|_| env::var("LOG_LEVEL"))
        .unwrap_or_else(|_| "info".to_string());
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_new(&filter)
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .try_init()
        .ok();

    let mut config = Config::from_env();
    let channel_arg = parse_channel_arg().map_err(anyhow::Error::msg)?;
    let channel = channel_arg
        .unwrap_or_else(|| config.youtube_channel.clone())
        .trim_start_matches('@')
        .to_string();
    if channel.is_empty() {
        eprintln!("--channel is required (or set YOUTUBE_CHANNEL in .env)");
        std::process::exit(2);
    }
    config.youtube_channel = channel;

    let _sentry = init_sentry(&config);
    info!(
        channel = %config.youtube_channel,
        stream = %config.nats_stream,
        subject = %config.nats_subject,
        "starting youtube_consumer"
    );

    let result = run(config).await;
    if let Err(err) = &result {
        error!("youtube_consumer failed: {err:#}");
        sentry::integrations::anyhow::capture_anyhow(err);
    }
    result
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(err) => {
                warn!(error = %err, "cannot listen for SIGTERM");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}

// Keep Duration referenced for future tuning/backoff helpers.
#[allow(dead_code)]
const _DEFAULT_TIMEOUT: Duration = Duration::from_secs(15);
