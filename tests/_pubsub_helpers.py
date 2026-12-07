"""Running Pub/Sub sources in tests."""

import asyncio
import contextlib
import dataclasses
import io
import json
from . import _fake_pubsub
from . import _fake_slack
from ._run_helpers import create_clients
from botwatch import _config
from botwatch import _run
from botwatch import _state
from botwatch import pubsub
from botwatch.pubsub import _engine
from collections.abc import AsyncIterator
from collections.abc import Callable
from datetime import timedelta
from pytest_mock import MockerFixture
from typing import Any

SUBSCRIPTION = _fake_pubsub.SUBSCRIPTION

TOPIC = 'projects/app/topics/alerts'

SOURCE = _config.PubSubSourceConfig(
    type='pubsub',
    subscription=SUBSCRIPTION,
    topic=TOPIC,
)

KEY = SOURCE.key


def quicken(mocker: MockerFixture) -> None:
    """Shortens the engine's pauses, so that retries and backoff take
    milliseconds."""
    mocker.patch.object(_engine, '_RETRY_PAUSE', timedelta(seconds=0.01))
    mocker.patch.object(_engine, '_FIRST_BACKOFF', timedelta(seconds=0.01))
    mocker.patch.object(_engine, '_MAX_BACKOFF', timedelta(seconds=0.05))


def create_fake(**settings: object) -> _fake_pubsub.FakePubSub:
    """A fake whose subscription exists, on :data:`TOPIC`."""
    return _fake_pubsub.FakePubSub(
        subscriptions={SUBSCRIPTION: TOPIC},
        **settings,  # type: ignore[arg-type]
    )


@contextlib.asynccontextmanager
async def started_engine(
    fake: _fake_pubsub.FakePubSub,
    downs: list[tuple[str, str]] | None = None,
) -> AsyncIterator[pubsub.PubSubEngine]:
    """An engine on ``fake``, started, reporting each subscription that goes
    down to ``downs``, and closed on the way out."""
    async with fake.create_client() as client:
        engine = pubsub.PubSubEngine(client)
        engine.start(
            (
                (lambda subscription, error: downs.append((subscription, error)))
                if downs is not None
                else (lambda _subscription, _error: None)
            ),
        )
        try:
            yield engine
        finally:
            await engine.aclose()


async def until(condition: Callable[[], object], *, timeout: float = 2) -> None:
    async with asyncio.timeout(timeout):
        while not condition():
            await asyncio.sleep(0.005)


def encode(value: object) -> bytes:
    return json.dumps(value).encode()


def create_config(
    source: _config.PubSubSourceConfig = SOURCE,
    *,
    quiet_timeout: timedelta = timedelta(seconds=0.3),
    linger: timedelta = timedelta(seconds=0.05),
) -> _config.Config:
    return _config.Config(quiet_timeout=quiet_timeout, linger=linger, sources=(source,))


async def run(
    config: _config.Config,
    state: _state.StateFile,
    fake: _fake_pubsub.FakePubSub,
    *,
    save: _run.Save | None = None,
) -> tuple[_state.StateFile, list[dict[str, Any]]]:
    """One run on ``fake``, returning its final state and its records."""
    out = io.StringIO()
    async with fake.create_client() as client:
        state = await _run.run_once(
            config,
            state,
            clients=dataclasses.replace(
                create_clients(_fake_slack.FakeSlack().create_client()),
                pubsub=pubsub.PubSubEngine(client),
            ),
            out=out,
            save=save,
        )
    return state, [json.loads(line) for line in out.getvalue().splitlines()]


def list_reported(records: list[dict[str, Any]]) -> list[str]:
    """The ID of each message reported."""
    return [
        record['event']['id']
        for record in records
        if record['event']['type'] == 'pubsub.message_received'
    ]
