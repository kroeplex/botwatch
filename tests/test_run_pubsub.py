"""Runs with a Pub/Sub source: what's acknowledged in Pub/Sub, and when."""

import asyncio
import json
import pytest
import time
from . import _fake_pubsub
from . import _fake_slack
from . import _run_helpers
from ._pubsub_helpers import KEY
from ._pubsub_helpers import SOURCE
from ._pubsub_helpers import SUBSCRIPTION
from ._pubsub_helpers import create_config
from ._pubsub_helpers import create_fake
from ._pubsub_helpers import list_reported
from ._pubsub_helpers import quicken
from ._pubsub_helpers import run
from ._run_helpers import TOP
from ._run_helpers import Saves
from ._run_helpers import create_ring_config
from ._run_helpers import create_ts
from ._run_helpers import read_records
from botwatch import _config
from botwatch import _state
from botwatch import pubsub
from botwatch import slack
from botwatch.pubsub import _engine
from datetime import datetime
from datetime import timedelta
from datetime import timezone
from pytest_mock import MockerFixture
from typing import Any


@pytest.fixture(autouse=True)
def _quick(mocker: MockerFixture) -> None:
    quicken(mocker)


def _started(seconds_ago: float = 60) -> _state.StateFile:
    """A state whose Pub/Sub source started ``seconds_ago``."""
    return _state.StateFile(
        sources={
            KEY: pubsub.PubSubState(
                started=datetime.now(timezone.utc) - timedelta(seconds=seconds_ago),
            ),
        },
    )


def _get_state(state: _state.StateFile) -> pubsub.PubSubState:
    stored = state.sources[KEY]
    assert isinstance(stored, pubsub.PubSubState)
    return stored


async def test_run_once__acknowledges_a_message_only_once_saved() -> None:
    fake = create_fake()
    message_id = fake.publish_message(b'x')
    acked_at_save: list[list[str]] = []
    saves = Saves(
        on_save=lambda _state: acked_at_save.append(list(fake.acked_messages))
    )

    state, records = await run(create_config(), _started(), fake, save=saves)

    assert list_reported(records) == [message_id]
    saved = next(index for index, saved in enumerate(saves.states) if saved.buffer)
    assert message_id not in acked_at_save[saved]
    assert fake.acked_messages == [message_id]
    assert message_id in _get_state(state).seen


@pytest.mark.parametrize('ending', ['killed', 'crashed'])
async def test_run_once__delivers_again_after_a_run_ended_before_saving(
    ending: str,
    mocker: MockerFixture,
) -> None:
    fake = create_fake()
    message_id = fake.publish_message(b'x')
    blocked = asyncio.Event()

    async def save(state: _state.StateFile) -> None:
        if state.buffer:
            blocked.set()
            await asyncio.Event().wait()  # killed before this save lands

    # A crash hands nothing back as it ends.
    patched = (
        mocker.patch.object(_engine.Feed, '_hand_back', return_value=None)
        if ending == 'crashed'
        else None
    )
    running = asyncio.create_task(run(create_config(), _started(), fake, save=save))
    await asyncio.wait_for(blocked.wait(), 2)
    running.cancel()
    with pytest.raises(asyncio.CancelledError):
        await running
    acked_by_then = list(fake.acked_messages)
    if patched is not None:
        mocker.stop(patched)
        assert fake.is_leased(message_id)
        fake.expire_leases()  # as a minute would
    started = time.monotonic()
    _state_after, records = await run(create_config(), _started(), fake)

    assert not acked_by_then
    assert list_reported(records) == [message_id]
    assert fake.acked_messages == [message_id]
    assert time.monotonic() - started < 1  # delivered again at once


async def test_run_once__acknowledges_even_with_no_linger() -> None:
    fake = create_fake()
    message_id = fake.publish_message(b'x')

    _state_after, records = await run(
        create_config(linger=timedelta(0), quiet_timeout=timedelta(seconds=2)),
        _started(),
        fake,
    )

    assert list_reported(records) == [message_id]
    assert fake.acked_messages == [message_id]


async def test_run_once__drops_a_redelivered_message() -> None:
    fake = create_fake(failing=True, fail_verbs={'acknowledge'}, fail_status=400)
    message_id = fake.publish_message(b'x')
    config = create_config()

    first_state, first = await run(config, _started(), fake)
    fake.failing = False
    fake.expire_leases()  # its acknowledgement failed, so its lease lapses
    second_state, second = await run(config, first_state, fake)

    assert list_reported(first) == [message_id]
    # Dropped, so only the replay of its first report woke the caller.
    assert [record['replay'] for record in second] == [True]
    assert fake.acked_messages == [message_id]
    assert message_id in _get_state(second_state).seen


@pytest.mark.timeout(20)
async def test_run_once__holds_across_a_run_that_departs_first(
    mocker: MockerFixture,
) -> None:
    mocker.patch.object(_engine, 'RENEW_EVERY', timedelta(seconds=0.05))
    fake = create_fake()
    delay = timedelta(seconds=3)
    config = create_config(
        SOURCE.model_copy(update={'delay': delay}),
        quiet_timeout=timedelta(seconds=1.5),
    )
    message_id = fake.publish_message(b'x')

    first_state, first = await run(config, _started(), fake)
    held_since = _get_state(first_state).held_since
    renewals = [ack_ids for ack_ids, seconds in fake.deadlines if seconds == 60]
    handed_back = not fake.is_leased(message_id)
    reported_at: list[datetime] = []
    saves = Saves(
        on_save=lambda saved: (
            reported_at.append(datetime.now(timezone.utc)) if saved.buffer else None
        ),
    )
    second_state, second = await run(
        config.model_copy(update={'quiet_timeout': timedelta(seconds=5)}),
        first_state,
        fake,
        save=saves,
    )

    assert not first
    assert held_since is not None
    assert len(renewals) > 2  # leased, then renewed while held
    assert handed_back
    assert list_reported(second) == [message_id]
    # At the original deadline, not a whole delay into the second run, which
    # started about 1.5s after it.
    assert held_since + delay <= reported_at[0]
    assert reported_at[0] < held_since + delay + timedelta(seconds=1)
    assert _get_state(second_state).held_since is None


async def test_run_once__drops_messages_from_before_it_started() -> None:
    fake = create_fake(failing=True, fail_verbs={'pull'})
    backlog = [
        fake.publish_message(
            str(number).encode(),
            publish_time=fake.now() - timedelta(hours=1),
        )
        for number in range(3)
    ]
    config = create_config()

    # The first run starts the source, but gets through none of the backlog.
    first_state, first = await run(config, _state.StateFile(), fake)
    acked_by_then = list(fake.acked_messages)
    fake.failing = False
    new = fake.publish_message(b'new')
    _second_state, second = await run(config, first_state, fake)

    assert not first
    assert not acked_by_then
    assert _get_state(first_state).started > fake.now() - timedelta(minutes=1)
    assert list_reported(second) == [new]
    assert sorted(fake.acked_messages) == sorted([*backlog, new])


async def test_run_once__reports_from_start_after() -> None:
    fake = create_fake()
    start_after = fake.now() - timedelta(minutes=30)
    old = fake.publish_message(
        b'old',
        publish_time=start_after - timedelta(hours=1),
    )
    recent = fake.publish_message(b'recent', publish_time=start_after)
    config = create_config(SOURCE.model_copy(update={'start_after': start_after}))

    state, records = await run(config, _state.StateFile(), fake)

    assert list_reported(records) == [recent]
    assert _get_state(state).started == start_after
    assert old in fake.acked_messages


def _list_failures(records: list[dict[str, Any]]) -> list[tuple[str, str, bool]]:
    return [
        (record['source'], record['event']['type'], record['wake'])
        for record in records
        if record['event']['type'].startswith('botwatch.')
    ]


@pytest.mark.parametrize(
    ('fake', 'topic', 'error'),
    [
        (_fake_pubsub.FakePubSub(), None, 'does not exist'),
        (
            _fake_pubsub.FakePubSub(
                subscriptions={SUBSCRIPTION: 'projects/a/topics/b'}
            ),
            SOURCE.topic,
            'attached to projects/a/topics/b',
        ),
        (
            create_fake(failing=True, fail_status=403),
            SOURCE.topic,
            'HTTP 403',
        ),
    ],
    ids=['missing', 'another_topic', 'forbidden'],
)
async def test_run_once__fails_the_source_on_a_lasting_error(
    fake: _fake_pubsub.FakePubSub,
    topic: str | None,
    error: str,
) -> None:
    config = create_config(SOURCE.model_copy(update={'topic': topic}))

    _state_after, records = await run(config, _started(), fake)

    assert _list_failures(records) == [(KEY, 'botwatch.source_failed', False)]
    assert error in records[0]['event']['error']


async def test_run_once__creates_a_missing_subscription_on_its_topic() -> None:
    fake = _fake_pubsub.FakePubSub()
    config = create_config()

    state, records = await run(config, _state.StateFile(), fake)

    assert not records
    assert fake.subscriptions == {SUBSCRIPTION: SOURCE.topic}
    assert KEY in state.sources


async def test_run_once__reports_an_outage_and_recovers(mocker: MockerFixture) -> None:
    mocker.patch.object(_engine, 'DOWN_AFTER', timedelta(seconds=0.1))
    fake = create_fake(failing=True, fail_verbs={'pull'})
    saves = Saves()

    async def recover() -> str:
        await asyncio.sleep(0.4)
        fake.failing = False
        return fake.publish_message(b'after the outage')

    recovering = asyncio.create_task(recover())
    state, records = await run(
        create_config(quiet_timeout=timedelta(seconds=3)),
        _started(),
        fake,
        save=saves,
    )
    message_id = await recovering

    failures = _list_failures(records)
    assert failures
    assert set(failures) == {(KEY, 'botwatch.source_down', False)}
    assert 'HTTP 503' in records[0]['event']['error']
    assert list_reported(records) == [message_id]
    # Written as it happened, and never buffered.
    assert [entry.event.type for entry in state.buffer] == ['pubsub.message_received']


_RINGS = 'projects/me/subscriptions/botwatch-rings'


async def test_run_once__shares_one_engine_between_a_ring_and_a_source() -> None:
    fake_slack = _fake_slack.FakeSlack()
    fake_slack.post(create_ts(1))
    fake = create_fake()
    config = _config.Config(
        quiet_timeout=timedelta(seconds=5),
        linger=timedelta(seconds=0.1),
        sources=(
            TOP.model_copy(
                update={
                    'poll_interval': timedelta(minutes=1),
                    'active_poll_interval': timedelta(seconds=0.05),
                },
            ),
            create_ring_config(timedelta(minutes=1), subscription=_RINGS),
            SOURCE,
        ),
    )

    async def post_and_ring() -> str:
        await asyncio.sleep(0.2)
        fake_slack.post(create_ts(2), text='rung')
        for attributes in slack.doorbells(
            {
                'type': 'message',
                'channel': _fake_slack.CONVERSATION,
                'ts': create_ts(2),
            },
        ):
            fake.publish(attributes, subscription=_RINGS)
        return fake.publish_message(b'"alert"')

    async with (
        fake_slack.create_client() as slack_client,
        fake.create_client() as pubsub_client,
    ):
        ringer = asyncio.create_task(post_and_ring())
        _, out = await _run_helpers.run(
            config,
            _started(),
            slack_client,
            pubsub_client=pubsub_client,
        )
        reported = await ringer

    assert sorted(record[:2] for record in read_records(out)) == [
        (KEY, 'pubsub.message_received'),
        (TOP.key, 'slack.message_posted'),
    ]
    # The ring was answered once the source polled, and the message once
    # saved, each on its own subscription, through the one client.
    assert not fake.messages
    assert reported in fake.acked_messages
    created = [request for request in fake.requests if request.method == 'PUT']
    assert [request.url.path for request in created] == [f'/v1/{_RINGS}']
    assert json.loads(created[0].content)['messageRetentionDuration'] == '259200s'
