# youtube_consumer

Rust producer: polls YouTube live chat for a channel and publishes each chat message to NATS JetStream
`CHAT_MESSAGES` (subject `chat.messages.youtube`). Downstream: `stream_stats_consumer` → `stream_stats`.

```
YouTube live chat ─► youtube_consumer ─► NATS JetStream CHAT_MESSAGES (chat.messages.youtube)
                                              └─► stream_stats_consumer ─► stream_stats
```

## Configuration

- `YOUTUBE_CHANNEL` — channel handle (without `@`); can be overridden with `--channel <handle>`
- `NATS_URL` — default `nats://app:password@localhost:4222`
- `NATS_STREAM` — default `CHAT_MESSAGES`
- `NATS_SUBJECT` — default `chat.messages.youtube`
- `SENTRY_DSN` — optional, reports to `bugs.gunlinux.ru`

If the stream does not exist on startup, the producer declares it:
subjects `chat.messages.>`, max bytes 1 GiB, max age 7 days, duplicate window 120s, limits retention, file storage.

## Message format

```json
{
  "body": "hello",
  "source": 1,
  "message_id": "yt-msg-id",
  "author_id": "UC...",
  "author": "@viewer",
  "stream_id": "watch-video-id",
  "channel_id": "channel"
}
```

`source` is always `1` (youtube). `author_id` falls back to `author` when empty; duplicate suppression uses
the NATS header `Nats-Msg-Id: YOUTUBE:<message_id>`.

System/status messages from the provider are logged, not published. Provider logs `no active stream` and
`Unable to parse initial video data` at INFO, other failures at WARNING.

## Run

```bash
cargo run -- --channel <channel>
# or
cargo run   # channel from YOUTUBE_CHANNEL / .env
```

## Development

```bash
make build
make test
make lint
make format
```

## Deployment

GitHub Actions (`ci` → `Deploy to Server`) builds `gunlinuxloki/youtube_consumer:<sha7>` and runs
`.github/deploy.sh` on `time.gunlinux.ru` (`youtube_consumer.service`, env file `/home/loki/youtube_consumer/.env`).
