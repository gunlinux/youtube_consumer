from pydantic_settings import BaseSettings, SettingsConfigDict


class Settings(BaseSettings):
    youtube_channel: str = ""
    nats_url: str = "nats://app:password@localhost:4222"
    nats_stream: str = "CHAT_MESSAGES"
    nats_subject: str = "chat.messages.youtube"
    sentry_dsn: str = ""

    model_config = SettingsConfigDict(
        env_prefix="", env_file=".env", env_file_encoding="utf-8"
    )
