from datetime import UTC, datetime

import pytest
from nats.js.errors import NotFoundError

from src.config import Settings
from src.domain.message import Message
from src.models import Source
from src.publisher import ensure_exchange, publish_message, to_message_create


def make_message(**overrides) -> Message:
    base = {
        "id": "yt-1",
        "author": "@viewer",
        "author_id": "UCabc",
        "text": "hello",
        "timestamp": datetime.now(UTC),
        "platform": "youtube",
        "stream_id": "VID1",
    }
    base.update(overrides)
    return Message(**base)


class FakeStreamContext:
    def __init__(self, broker: "FakeBroker") -> None:
        self._broker = broker
        self.exists = False

    async def stream_info(self, name: str):
        if not self.exists:
            raise NotFoundError(description="not found")
        return {"config": {"name": name}}

    async def add_stream(self, config, subjects=None) -> None:
        self._broker.declared_streams.append((config, subjects))


class FakeConfig:
    def __init__(self, broker: "FakeBroker") -> None:
        self.connection_state = type(
            "_State", (), {"stream": FakeStreamContext(broker)}
        )()


class FakeBroker:
    """Duck-typed NatsBroker stand-in recording stream declare/publish calls."""

    def __init__(self) -> None:
        self.published: list[tuple] = []
        self.declared_streams: list[tuple] = []
        self.config = FakeConfig(self)

    async def connect(self) -> None:
        return None

    async def publish(self, message, subject="", **kwargs) -> None:
        self.published.append((message, subject, kwargs))


def test_to_message_create_maps_fields():
    create = to_message_create(make_message(), "@channel")

    assert create.body == "hello"
    assert create.source == Source.YOUTUBE
    assert create.message_id == "yt-1"
    assert create.author_id == "UCabc"
    assert create.author == "@viewer"
    assert create.stream_id == "VID1"
    assert create.channel_id == "channel"


def test_to_message_create_author_id_falls_back_to_author():
    create = to_message_create(make_message(author_id=""), "channel")
    assert create.author_id == "@viewer"


@pytest.mark.asyncio
async def test_ensure_exchange_declares_stream():
    broker = FakeBroker()
    settings = Settings()

    await ensure_exchange(broker, settings)

    assert len(broker.declared_streams) == 1
    config, subjects = broker.declared_streams[0]
    assert config.name == "CHAT_MESSAGES"
    assert "chat.messages.>" in (subjects or config.subjects)
    assert config.max_bytes == 1_073_741_824
    assert config.max_age == 7 * 24 * 3600
    assert config.duplicate_window == 120


@pytest.mark.asyncio
async def test_ensure_exchange_skips_existing_stream():
    broker = FakeBroker()
    broker.config.connection_state.stream.exists = True

    await ensure_exchange(broker, Settings())

    assert broker.declared_streams == []


@pytest.mark.asyncio
async def test_ensure_exchange_honors_configured_name():
    broker = FakeBroker()
    settings = Settings(nats_stream="S1")

    await ensure_exchange(broker, settings)

    assert broker.declared_streams[0][0].name == "S1"


@pytest.mark.asyncio
async def test_publish_message_publishes_to_subject():
    broker = FakeBroker()
    settings = Settings(youtube_channel="channel")

    await publish_message(broker, make_message(), settings)

    assert len(broker.published) == 1
    _payload, subject, kwargs = broker.published[0]
    assert subject == "chat.messages.youtube"
    assert kwargs["stream"] == "CHAT_MESSAGES"
    assert kwargs["headers"]["Nats-Msg-Id"] == "YOUTUBE:yt-1"


@pytest.mark.asyncio
async def test_publish_message_payload_is_unchanged():
    broker = FakeBroker()
    settings = Settings(youtube_channel="channel")

    await publish_message(broker, make_message(), settings)

    payload, *_ = broker.published[0]
    assert payload == {
        "body": "hello",
        "source": 1,
        "message_id": "yt-1",
        "author_id": "UCabc",
        "author": "@viewer",
        "stream_id": "VID1",
        "channel_id": "channel",
    }
