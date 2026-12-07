import asyncio
import contextlib
import json
import pytest
from . import _fake_pubsub
from botwatch import pubsub
from botwatch import slack
from botwatch.pubsub import _engine
from collections.abc import AsyncIterator
from collections.abc import Callable
from datetime import timedelta
from pytest_mock import MockerFixture

_CONVERSATION = 'C0123456789'

_THREAD = '1785600001.000000'


def _ring(ts: str, *, conversation: str = _CONVERSATION) -> dict[str, str]:
    """A doorbell for a reply in :data:`_THREAD`."""
    return slack.doorbells(
        {'type': 'message', 'channel': conversation, 'ts': ts, 'thread_ts': _THREAD},
    )[0]


def _edit_ring(ts: str, edited: str) -> dict[str, str]:
    """A doorbell for an edit, at ``edited``, to a reply in :data:`_THREAD`."""
    return slack.doorbells(
        {
            'type': 'message',
            'subtype': 'message_changed',
            'channel': _CONVERSATION,
            'message': {'ts': ts, 'thread_ts': _THREAD, 'edited': {'ts': edited}},
        },
    )[0]


@contextlib.asynccontextmanager
async def _started(
    fake: _fake_pubsub.FakePubSub,
    reports: list[str],
    *,
    topic: str | None = _fake_pubsub.TOPIC,
) -> AsyncIterator[pubsub.RingSource]:
    async with fake.create_client() as client:
        engine = pubsub.PubSubEngine(client)
        engine.start(lambda _subscription, _error: None)
        doorbell = pubsub.RingSource(
            engine,
            _fake_pubsub.SUBSCRIPTION,
            topic=topic,
            poll_interval=timedelta(minutes=5),
        )
        listener = doorbell.listen(_CONVERSATION, _THREAD)
        assert listener.is_up is False
        try:
            await doorbell.start(reports.append)
            yield doorbell
        finally:
            await engine.aclose()


async def _until(condition: Callable[[], object]) -> None:
    async with asyncio.timeout(2):
        while not condition():
            await asyncio.sleep(0.01)


async def test_RingSource__opens_its_subscription() -> None:
    fake = _fake_pubsub.FakePubSub(
        subscriptions={_fake_pubsub.SUBSCRIPTION: _fake_pubsub.TOPIC},
    )
    reports: list[str] = []

    async with _started(fake, reports) as doorbell:
        assert doorbell.is_up
        assert doorbell.up_since is not None

    assert not any(request.method == 'PUT' for request in fake.requests)
    assert not reports


async def test_RingSource__creates_a_missing_subscription() -> None:
    fake = _fake_pubsub.FakePubSub()

    async with _started(fake, []) as doorbell:
        assert doorbell.is_up

    created = next(request for request in fake.requests if request.method == 'PUT')
    assert json.loads(created.content) == {
        'topic': _fake_pubsub.TOPIC,
        'ackDeadlineSeconds': 60,
        'messageRetentionDuration': '259200s',
        'expirationPolicy': {'ttl': '345600s'},
    }


async def test_RingSource__is_down_on_another_topic() -> None:
    fake = _fake_pubsub.FakePubSub(
        subscriptions={_fake_pubsub.SUBSCRIPTION: 'projects/app/topics/other'},
    )
    reports: list[str] = []

    async with _started(fake, reports) as doorbell:
        assert not doorbell.is_up

    assert len(reports) == 1
    assert 'projects/app/topics/other' in reports[0]


async def test_RingSource__routes_rings_to_their_listeners() -> None:
    fake = _fake_pubsub.FakePubSub()

    async with _started(fake, []) as doorbell:
        listener = doorbell.listen(_CONVERSATION, _THREAD)
        wanted = fake.publish(_ring('1785600002.000000'))
        unwatched = fake.publish(_ring('1785600003.000000', conversation='C0OTHER'))
        unknown = fake.publish({'botwatch': '9', 'type': 'slack'})
        await _until(lambda: listener.announced('1785600000.000000'))
        await _until(lambda: len(fake.acked) == 2)

        assert listener.announced('1785600000.000000') == ['1785600002.000000']
        assert listener.newest_heard == '1785600002.000000'
        assert sorted(fake.acked) == sorted([unwatched, unknown])

        listener.acknowledge('1785600002.000000', {})
        await _until(lambda: wanted in fake.acked)

        assert not listener.announced('1785600000.000000')


async def test_Listener__acknowledge__gives_up_on_rings_heard_before_a_poll() -> None:
    fake = _fake_pubsub.FakePubSub()

    async with _started(fake, []) as doorbell:
        listener = doorbell.listen(_CONVERSATION, _THREAD)
        early = fake.publish(_ring('1785600002.000000'))
        await _until(lambda: listener.announced('1785600000.000000'))
        listener.acknowledge(
            '1785600000.000000',
            {},
            heard_before=asyncio.get_running_loop().time(),
        )
        await _until(lambda: early in fake.acked)

        assert not listener.announced('1785600000.000000')


async def test_Listener__keeps_edit_rings_apart() -> None:
    fake = _fake_pubsub.FakePubSub()
    after = '1785600005.000000'

    async with _started(fake, []) as doorbell:
        listener = doorbell.listen(_CONVERSATION, _THREAD)
        reported = fake.publish(_edit_ring('1785600002.000000', '1785600006.000000'))
        unwatched = fake.publish(_edit_ring('1785600001.000000', '1785600006.000000'))
        ahead = fake.publish(_edit_ring('1785600007.000000', '1785600008.000000'))
        await _until(lambda: listener.announced(after))
        recorded: dict[str, str | None] = {'1785600002.000000': None}
        await _until(
            lambda: listener.rung_edits(after, recorded) == ['1785600002.000000'],
        )

        # `after` reaching a message never answers an edit to it, and an edit
        # to a message the source doesn't watch for edits is answered at once.
        listener.acknowledge(after, recorded)
        await _until(lambda: unwatched in fake.acked)

        assert listener.announced(after) == ['1785600007.000000']
        assert listener.rung_edits(after, recorded) == ['1785600002.000000']
        assert reported not in fake.acked

        listener.acknowledge(
            '1785600007.000000',
            {'1785600002.000000': '1785600006.000000', '1785600007.000000': None},
        )
        await _until(lambda: reported in fake.acked)

        assert listener.rung_edits(
            '1785600007.000000',
            {'1785600007.000000': None},
        ) == ['1785600007.000000']
        assert ahead not in fake.acked


def _top_level_ring(ts: str) -> dict[str, str]:
    return slack.doorbells({'type': 'message', 'channel': _CONVERSATION, 'ts': ts})[0]


def _reply_ring(
    thread_ts: str, ts: str, *, edited: str | None = None
) -> dict[str, str]:
    """A doorbell for a reply in ``thread_ts``, new or with ``edited``."""
    message = {
        'ts': ts,
        'thread_ts': thread_ts,
        **({'edited': {'ts': edited}} if edited is not None else {}),
    }
    return slack.doorbells(
        {
            'type': 'message',
            'channel': _CONVERSATION,
            **(
                {'subtype': 'message_changed', 'message': message}
                if edited is not None
                else message
            ),
        },
    )[0]


async def test_RingSource__routes_unwatched_threads_to_a_discovering_top_level() -> (
    None
):
    fake = _fake_pubsub.FakePubSub()
    unwatched = '1785600002.000000'

    async with _started(fake, []) as doorbell:
        top = doorbell.listen(_CONVERSATION, None, discovers_threads=True)
        thread = doorbell.listen(_CONVERSATION, _THREAD)
        own = fake.publish(_top_level_ring('1785600003.000000'))
        watched = fake.publish(_ring('1785600004.000000'))
        reply = fake.publish(_reply_ring(unwatched, '1785600009.000000'))
        edit = fake.publish(
            _reply_ring(unwatched, '1785600008.000000', edited='1785600009.000000'),
        )
        await _until(lambda: top.rung_threads() and thread.announced(_THREAD))
        await _until(lambda: edit in fake.acked)

        # The unwatched thread's ring is kept apart from the top level's own.
        assert [ring.ts for ring in top.rung_threads()] == ['1785600009.000000']
        assert top.announced(_THREAD) == ['1785600003.000000']
        assert not top.rung_edits(_THREAD, {})
        assert top.newest_heard == '1785600003.000000'
        assert thread.announced(_THREAD) == ['1785600004.000000']

        # Answering the top level's own rings never answers a thread's.
        top.acknowledge('1785600009.000000', {})
        await _until(lambda: own in fake.acked)

        assert reply not in fake.acked
        assert top.rung_threads(heard_before=0.0) == []

        top.acknowledge_threads(top.rung_threads())
        await _until(lambda: reply in fake.acked)

        assert not top.rung_threads()
        assert watched not in fake.acked


async def test_RingSource__acknowledges_unwatched_threads_without_discovery() -> None:
    fake = _fake_pubsub.FakePubSub()

    async with _started(fake, []) as doorbell:
        top = doorbell.listen(_CONVERSATION, None)
        reply = fake.publish(_reply_ring('1785600002.000000', '1785600009.000000'))
        await _until(lambda: reply in fake.acked)

        assert not top.rung_threads()


@pytest.fixture(autouse=True)
def _quick_retries(mocker: MockerFixture) -> None:
    mocker.patch.object(_engine, '_RETRY_PAUSE', timedelta(seconds=0.01))
    mocker.patch.object(_engine, '_FIRST_BACKOFF', timedelta(seconds=0.01))


async def test_RingSource__goes_down_and_comes_back(mocker: MockerFixture) -> None:
    mocker.patch.object(_engine, 'DOWN_AFTER', timedelta(seconds=0.1))
    fake = _fake_pubsub.FakePubSub()
    reports: list[str] = []

    async with _started(fake, reports) as doorbell:
        listener = doorbell.listen(_CONVERSATION, _THREAD)
        fake.failing = True
        await _until(lambda: not doorbell.is_up)
        fake.failing = False
        await _until(lambda: doorbell.is_up)
        fake.publish(_ring('1785600002.000000'))
        await _until(lambda: listener.announced('1785600000.000000'))

    assert len(reports) == 1
    assert 'HTTP 503' in reports[0]


@pytest.mark.timeout(5)
async def test_Listener__wait__wakes_on_a_ring() -> None:
    fake = _fake_pubsub.FakePubSub()

    async with _started(fake, []) as doorbell:
        listener = doorbell.listen(_CONVERSATION, _THREAD)
        await listener.wait(0)  # clears the wake from coming up
        waiting = asyncio.create_task(listener.wait(60))
        fake.publish(_ring('1785600002.000000'))
        async with asyncio.timeout(2):
            await waiting


async def test_RingSource__stays_up_through_a_blip(mocker: MockerFixture) -> None:
    mocker.patch.object(_engine, 'DOWN_AFTER', timedelta(seconds=0.2))
    fake = _fake_pubsub.FakePubSub(hold=0.3)  # held longer than DOWN_AFTER
    reports: list[str] = []

    async with _started(fake, reports) as doorbell:
        await asyncio.sleep(0.4)
        fake.fail_next = 1
        await asyncio.sleep(0.4)

        assert doorbell.is_up

    assert not reports


async def test_RingSource__goes_down_if_its_runner_dies(
    mocker: MockerFixture,
) -> None:
    fake = _fake_pubsub.FakePubSub()
    reports: list[str] = []

    async with _started(fake, reports) as doorbell:
        mocker.patch.object(doorbell, '_dispatch', side_effect=RuntimeError('bug'))
        fake.publish(_ring('1785600002.000000'))
        await _until(lambda: not doorbell.is_up)

    assert len(reports) == 1
    assert 'bug' in reports[0]


async def test_RingSource__counts_a_hung_pull_from_when_it_began(
    mocker: MockerFixture,
) -> None:
    mocker.patch.object(_engine, 'DOWN_AFTER', timedelta(seconds=0.2))
    fake = _fake_pubsub.FakePubSub(hold=0.3)
    reports: list[str] = []

    async with _started(fake, reports) as doorbell:
        fake.hanging = True
        hung_at = asyncio.get_running_loop().time()
        await _until(lambda: not doorbell.is_up)
        took = asyncio.get_running_loop().time() - hung_at

    assert took < 1.5 * fake.hold  # its first timed-out pull, not a second
    assert len(reports) == 1
    assert 'ReadTimeout' in reports[0]


async def test_RingSource__leases_each_batch_once() -> None:
    fake = _fake_pubsub.FakePubSub()

    async with _started(fake, []) as doorbell:
        listener = doorbell.listen(_CONVERSATION, _THREAD)
        rung = fake.publish(_ring('1785600002.000000'))
        await _until(lambda: fake.deadlines)
        await asyncio.sleep(0.1)

        assert listener.announced('1785600000.000000') == ['1785600002.000000']
        # Leased for 60s, whatever the subscription's own deadline, and not
        # renewed, so a ring held longer is delivered again.
        assert fake.deadlines == [([rung], 60)]


async def test_RingSource__hands_back_unacknowledged_rings_as_it_closes() -> None:
    fake = _fake_pubsub.FakePubSub()

    async with _started(fake, []) as doorbell:
        listener = doorbell.listen(_CONVERSATION, _THREAD)
        answered = fake.publish(_ring('1785600002.000000'))
        held = fake.publish(_ring('1785600003.000000'))
        await _until(lambda: len(listener.announced('1785600000.000000')) == 2)
        listener.acknowledge('1785600002.000000', {})
        await _until(lambda: answered in fake.acked)

    assert fake.deadlines[-1] == ([held], 0)
    assert [stored.ack_ids for stored in fake.messages.values()] == [[held]]
    assert not any(map(fake.is_leased, fake.messages))  # delivered again at once


async def test_RingSource__stays_down_on_a_lasting_error(
    mocker: MockerFixture,
) -> None:
    mocker.patch.object(_engine, '_MAX_BACKOFF', timedelta(seconds=0.01))
    fake = _fake_pubsub.FakePubSub(fail_status=403, fail_verbs={'pull'})
    reports: list[str] = []

    async with _started(fake, reports) as doorbell:
        fake.failing = True
        await _until(lambda: not doorbell.is_up)
        fake.failing = False
        await asyncio.sleep(0.2)
        pulls = sum(request.url.path.endswith(':pull') for request in fake.requests)
        await asyncio.sleep(0.2)

        # Trying again won't help, so it doesn't, until the next run.
        assert not doorbell.is_up
        assert (
            sum(request.url.path.endswith(':pull') for request in fake.requests)
            == pulls
        )

    assert len(reports) == 1
    assert 'HTTP 403' in reports[0]


async def test_RingSource__is_down_on_a_missing_subscription_without_a_topic() -> None:
    fake = _fake_pubsub.FakePubSub()
    reports: list[str] = []

    async with _started(fake, reports, topic=None) as doorbell:
        assert not doorbell.is_up

    assert not any(request.method == 'PUT' for request in fake.requests)
    assert len(reports) == 1
    assert 'does not exist' in reports[0]


async def test_RingSource__reports_going_down_once_and_then_giving_up(
    mocker: MockerFixture,
) -> None:
    mocker.patch.object(_engine, 'DOWN_AFTER', timedelta(seconds=0.05))
    fake = _fake_pubsub.FakePubSub(fail_verbs={'get', 'pull'})
    reports: list[str] = []

    async with _started(fake, reports) as doorbell:
        fake.failing = True
        await _until(lambda: not doorbell.is_up)
        await asyncio.sleep(0.1)  # reopening, and failing, meanwhile

        assert len(reports) == 1  # reopening isn't reported again

        fake.fail_status = 403  # failing for good
        await _until(lambda: len(reports) == 2)
        fake.failing = False
        await asyncio.sleep(0.1)

        assert not doorbell.is_up

    assert len(reports) == 2
    assert 'HTTP 503' in reports[0]
    assert 'HTTP 403' in reports[1]  # giving up, though already down
