import asyncio
import botwatch
import contextlib
import pytest
import re
import time
from . import _fake_pubsub
from ._pubsub_helpers import SUBSCRIPTION
from ._pubsub_helpers import TOPIC
from ._pubsub_helpers import create_fake
from ._pubsub_helpers import encode
from ._pubsub_helpers import quicken
from ._pubsub_helpers import started_engine
from ._pubsub_helpers import until
from botwatch import _include
from botwatch import pubsub
from botwatch.pubsub import _engine
from botwatch.pubsub import _watch
from collections.abc import AsyncIterator
from datetime import datetime
from datetime import timedelta
from datetime import timezone
from pytest_mock import MockerFixture
from typing import Any

type _Source = botwatch.Source[pubsub.PubSubState, pubsub.PubSubEvent]


@pytest.fixture(autouse=True)
def _quick(mocker: MockerFixture) -> None:
    quicken(mocker)


@contextlib.asynccontextmanager
async def _watching(
    fake: _fake_pubsub.FakePubSub,
    state: pubsub.PubSubState | None = None,
    **settings: Any,
) -> AsyncIterator[tuple[_Source, pubsub.PubSubState]]:
    """A source on ``fake``'s subscription, and its starting checkpoint."""
    async with started_engine(fake) as engine:
        source = pubsub.watch(
            engine, SUBSCRIPTION, state=state, topic=TOPIC, **settings
        )
        async with contextlib.aclosing(source):
            first = await _next(source)
            assert not first.events
            yield source, first.state


async def _next(
    source: _Source,
    timeout: float = 2,
) -> botwatch.Update[pubsub.PubSubState, pubsub.PubSubEvent]:
    async with asyncio.timeout(timeout):
        return await anext(source)


def _ago(seconds: float) -> datetime:
    return datetime.now(timezone.utc) - timedelta(seconds=seconds)


async def test_watch__starts_from_now_by_pubsubs_clock() -> None:
    fake = create_fake(skew=timedelta(hours=1))
    before = fake.publish_message(
        b'before',
        publish_time=fake.now() - timedelta(minutes=1),
    )

    async with _watching(fake) as (source, state):
        after = fake.publish_message(b'after')
        update = await _next(source)

    assert abs(state.started - fake.now()) < timedelta(seconds=2)
    assert [event.id for event in update.events] == [after]
    assert update.state.started == state.started
    # The one published before it started was dropped, and acknowledged.
    assert fake.acked_messages == [before]


async def test_watch__reports_attributes_and_decoded_data() -> None:
    fake = create_fake()
    payloads = [
        (encode({'state': 'open'}), {'state': 'open'}),
        (b'123', 123),
        (b'true', True),
        (b'null', None),
        (b'not json', 'not json'),
        (b'', ''),
        ('café'.encode(), 'café'),
    ]

    async with _watching(fake, pubsub.PubSubState(started=_ago(60))) as (source, _):
        published = [
            fake.publish_message(data, {'type': 'alert'}) for data, _value in payloads
        ]
        published_at = fake.messages[published[0]].publish_time
        events: list[pubsub.MessageReceived] = []
        while len(events) < len(payloads):
            events.extend((await _next(source)).events)

    assert [
        (event.id, event.attributes, event.data, event.error) for event in events
    ] == [
        (message_id, {'type': 'alert'}, value, None)
        for message_id, (_data, value) in zip(published, payloads)
    ]
    assert events[0].time == published_at
    assert 'error' not in events[0].model_dump(mode='json')


async def test_watch__filters_and_cuts_messages() -> None:
    fake = create_fake()
    include = _include_rules(
        {'attributes.type': 'alert', 'data.state': 'open|firing'},
        {'data.severity': '[0-9]+'},
    )

    async with _watching(
        fake,
        pubsub.PubSubState(started=_ago(60)),
        include=include,
        fields=('attributes.type', 'data.summary', 'data.severity'),
    ) as (source, _):
        dropped = [
            fake.publish_message(encode({'state': 'closed'}), {'type': 'alert'}),
            fake.publish_message(encode({'state': 'open'}), {'type': 'log'}),
            fake.publish_message(encode({'severity': 'high'})),
            fake.publish_message(b'open', {'type': 'alert'}),
        ]
        kept = [
            fake.publish_message(
                encode({'state': 'open', 'summary': 'disk', 'extra': 1}),
                {'type': 'alert', 'other': 'x'},
            ),
            fake.publish_message(encode({'severity': 3})),
        ]
        update = await _next(source)
        await until(lambda: set(dropped) <= set(fake.acked_messages))

    assert [(event.id, event.attributes, event.data) for event in update.events] == [
        (kept[0], {'type': 'alert'}, {'summary': 'disk'}),
        (kept[1], {}, {'severity': 3}),
    ]
    # Filtering consumes: the dropped ones were acknowledged before any save.
    assert not set(kept) & set(fake.acked_messages)


def _include_rules(*rules: dict[str, str]) -> tuple[_include.IncludeRule, ...]:
    return tuple(
        {path: re.compile(pattern) for path, pattern in rule.items()} for rule in rules
    )


@pytest.mark.parametrize(
    ('data', 'max_message', 'error'),
    [
        (b'x' * 11, 10, '11 bytes, more than 10'),
        (b'"\xff"', 10, 'cannot be reported'),
        (b'"\\ud800"', 10, 'cannot be reported'),
        (b'[' * 5000 + b']' * 5000, 10_000, 'cannot be reported'),
        (b'NaN', 10, 'cannot be reported'),
    ],
    ids=['oversized', 'not_utf8', 'lone_surrogate', 'too_deep', 'nan'],
)
async def test_watch__reports_a_payload_it_cannot_whatever_include_says(
    data: bytes,
    max_message: int,
    error: str,
) -> None:
    fake = create_fake()

    async with _watching(
        fake,
        pubsub.PubSubState(started=_ago(60)),
        include=_include_rules({'attributes.type': 'never'}),
        fields=('attributes.type',),
        max_message=max_message,
    ) as (source, _):
        message_id = fake.publish_message(data, {'type': 'alert', 'other': 'x'})
        update = await _next(source)

    [event] = update.events
    assert (event.id, event.attributes, event.data) == (
        message_id,
        {'type': 'alert'},
        None,
    )
    assert event.error is not None and error in event.error
    assert event.model_dump(mode='json')['error'] == event.error
    event.model_dump_json()  # it can be written


async def test_watch__acknowledges_only_once_resumed() -> None:
    fake = create_fake()

    async with _watching(fake, pubsub.PubSubState(started=_ago(60))) as (source, _):
        message_id = fake.publish_message(b'x')
        update = await _next(source)
        await asyncio.sleep(0.05)

        assert not fake.acked_messages  # not yet saved, as far as it knows
        assert fake.is_leased(message_id)

        resumed = asyncio.create_task(anext(source))
        await until(lambda: fake.acked_messages)
        resumed.cancel()
        with contextlib.suppress(asyncio.CancelledError):
            await resumed

    assert fake.acked_messages == [message_id]
    assert list(update.state.seen) == [message_id]


async def test_watch__hands_back_a_report_closed_at_its_yield() -> None:
    fake = create_fake()

    async with _watching(fake, pubsub.PubSubState(started=_ago(60))) as (source, _):
        message_id = fake.publish_message(b'x')
        await _next(source)
        await source.aclose()  # closed at its yield, so the update is unsaved
        await until(lambda: not fake.is_leased(message_id))

    assert not fake.acked_messages
    assert list(fake.messages) == [message_id]


async def test_watch__drops_a_message_it_has_seen() -> None:
    fake = create_fake()
    state = pubsub.PubSubState(started=_ago(60), seen={'1001': _ago(5)})

    async with _watching(fake, state) as (source, _):
        seen = fake.publish_message(b'seen')
        new = fake.publish_message(b'new')
        update = await _next(source)

    assert seen == '1001'
    assert [event.id for event in update.events] == [new]
    assert seen in fake.acked_messages
    assert set(update.state.seen) == {seen, new}


async def test_watch__holds_with_its_leases_renewed(mocker: MockerFixture) -> None:
    mocker.patch.object(_engine, 'RENEW_EVERY', timedelta(seconds=0.02))
    fake = create_fake()
    delay = timedelta(seconds=0.2)

    async with _watching(
        fake,
        pubsub.PubSubState(started=_ago(60)),
        delay=delay,
    ) as (source, _):
        first = fake.publish_message(b'first')
        holding = await _next(source)
        second = fake.publish_message(b'second')
        report = await _next(source)

    assert not holding.events
    assert holding.state.held_since is not None
    assert [event.id for event in report.events] == [first, second]
    assert report.state.held_since is None
    assert datetime.now(timezone.utc) >= holding.state.held_since + delay
    renewals = [ack_ids for ack_ids, seconds in fake.deadlines if seconds == 60]
    assert len(renewals) > 3  # the two leases, and renewals while held


async def test_watch__reports_a_hold_that_fills_the_cap(mocker: MockerFixture) -> None:
    mocker.patch.object(_engine, 'MAX_OUTSTANDING', 3)
    fake = create_fake()

    async with _watching(
        fake,
        pubsub.PubSubState(started=_ago(60)),
        delay=timedelta(hours=1),
    ) as (source, _):
        published = [fake.publish_message(str(n).encode()) for n in range(3)]
        update = await _next(source)
        while not update.events:
            update = await _next(source)

    assert [event.id for event in update.events] == published
    assert update.state.held_since is None


async def test_watch__keeps_a_due_hold_until_a_message_arrives() -> None:
    fake = create_fake()
    held_since = _ago(60)
    state = pubsub.PubSubState(started=_ago(120), held_since=held_since)

    async with _watching(fake, state, delay=timedelta(seconds=1)) as (source, first):
        pending = asyncio.create_task(anext(source))
        await asyncio.sleep(0.2)
        assert not pending.done()  # nothing held, so nothing to report
        message_id = fake.publish_message(b'x')
        update = await asyncio.wait_for(pending, 2)

    assert first.held_since == held_since
    assert [event.id for event in update.events] == [message_id]
    assert update.state.held_since is None


async def test_watch__reports_at_the_original_deadline() -> None:
    fake = create_fake()
    delay = timedelta(seconds=0.4)
    held_since = datetime.now(timezone.utc) - timedelta(seconds=0.1)
    state = pubsub.PubSubState(started=_ago(120), held_since=held_since)

    async with _watching(fake, state, delay=delay) as (source, _):
        fake.publish_message(b'x')
        update = await _next(source)
        reported_at = datetime.now(timezone.utc)

    assert update.events
    assert held_since + delay <= reported_at < held_since + delay + timedelta(seconds=1)


async def test_watch__keeps_each_delivery_of_a_held_message() -> None:
    fake = create_fake()

    async with _watching(
        fake,
        pubsub.PubSubState(started=_ago(60)),
        delay=timedelta(seconds=0.3),
    ) as (source, _):
        message_id = fake.publish_message(b'x')
        holding = await _next(source)
        reporting = asyncio.create_task(_next(source))
        fake.expire_leases()  # Pub/Sub delivers it again while it's held
        await until(lambda: len(fake.messages[message_id].ack_ids) == 2)
        report = await reporting
        ack_ids = list(fake.messages[message_id].ack_ids)
        resumed = asyncio.create_task(anext(source))
        await until(lambda: message_id in fake.acked_messages)
        resumed.cancel()
        with contextlib.suppress(asyncio.CancelledError):
            await resumed

    assert not holding.events
    assert [event.id for event in report.events] == [message_id]
    assert set(ack_ids) <= set(fake.acked)


@pytest.mark.parametrize(
    'reported',
    [timedelta(minutes=9, seconds=59), timedelta(minutes=10, seconds=1)],
    ids=['within', 'past'],
)
def test_prune_seen__keeps_ten_minutes(reported: timedelta) -> None:
    now = datetime(2026, 8, 1, 16, 0, tzinfo=timezone.utc)

    pruned = _watch.prune_seen(
        {'old': now - reported, 'new': now},
        now,
        now - timedelta(hours=1),
    )

    assert list(pruned) == (
        ['old', 'new'] if reported < timedelta(minutes=10) else ['new']
    )


def test_prune_seen__keeps_the_newest(mocker: MockerFixture) -> None:
    mocker.patch.object(_watch, 'MAX_SEEN', 2)
    now = datetime(2026, 8, 1, 16, 0, tzinfo=timezone.utc)
    seen = {f'{n}': now - timedelta(seconds=n) for n in [3, 1, 2, 0]}

    assert _watch.prune_seen(seen, now, now) == {'1': seen['1'], '0': seen['0']}


def test_prune_seen__keeps_ten_minutes_from_opening() -> None:
    now = datetime(2026, 8, 1, 16, 0, tzinfo=timezone.utc)
    seen = {'old': now - timedelta(hours=1)}

    kept = _watch.prune_seen(seen, now, now - timedelta(minutes=9))
    pruned = _watch.prune_seen(seen, now, now - timedelta(minutes=11))

    assert (kept, pruned) == (seen, {})


async def test_watch__drops_a_redelivery_reported_in_an_earlier_run() -> None:
    fake = create_fake()
    state = pubsub.PubSubState(started=_ago(7200), seen={'1001': _ago(3600)})

    async with _watching(fake, state) as (source, _):
        old = fake.publish_message(b'reported an hour ago')
        fake.messages[old].leased_until = time.monotonic() + 60  # not yet back
        new = fake.publish_message(b'new')
        update = await _next(source)
        resumed = asyncio.create_task(anext(source))
        fake.expire_leases()  # and now the old one is delivered again
        await until(lambda: old in fake.acked_messages)
        await asyncio.sleep(0.1)
        is_reported = resumed.done()
        resumed.cancel()
        with contextlib.suppress(asyncio.CancelledError):
            await resumed

    assert old == '1001'
    assert [event.id for event in update.events] == [new]
    assert old in update.state.seen  # its window started as the run opened
    assert not is_reported
