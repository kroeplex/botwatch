"""A run's thread discovery: RFC 0020, across sources and runs."""

import asyncio
import httpx
import io
import json
import pytest
from . import _fake_pubsub
from . import _fake_slack
from ._run_helpers import run
from botwatch import _config
from botwatch import _defaults
from botwatch import _pubsub_config
from botwatch import _state
from botwatch import slack
from botwatch.slack import _ts
from datetime import timedelta

_PARENT = '1785600001.000000'

_NEWEST = '1785600005.000000'

_TOP = _config.SlackSourceConfig(
    type='slack',
    conversation=_fake_slack.CONVERSATION,
    poll_interval=timedelta(seconds=0.02),
    discover_threads=True,
)

_THREAD = _config.SlackSourceConfig(
    type='slack',
    conversation=_fake_slack.CONVERSATION,
    thread_ts=_PARENT,
    poll_interval=timedelta(seconds=0.02),
)


def _reply(number: int) -> str:
    return f'{1785600100 + number}.000000'


def _conversation(page_size: int) -> _fake_slack.FakeSlack:
    """Thread :data:`_PARENT`, with one reply, and the top-level messages after
    it up to :data:`_NEWEST`, which push it off a page of 2."""
    fake = _fake_slack.FakeSlack(page_size=page_size)
    fake.post(_PARENT, user='U0ME')
    fake.post(_reply(1), thread_ts=_PARENT)
    for ts in ['1785600002.000000', '1785600003.000000', '1785600004.000000', _NEWEST]:
        fake.post(ts)
    return fake


def _read_events(out: io.StringIO) -> list[tuple[str, dict[str, object]]]:
    """Each record's source and event."""
    records = [json.loads(line) for line in out.getvalue().splitlines()]
    return [(record['source'], record['event']) for record in records]


def _announced(out: io.StringIO) -> list[tuple[str, object, object, object]]:
    """Each announcement's source, thread, ``since`` and ``latest_reply``."""
    return [
        (source, event['thread_ts'], event['since'], event['latest_reply'])
        for source, event in _read_events(out)
        if event['type'] == 'slack.thread_active'
    ]


def _calls(fake: _fake_slack.FakeSlack, method: str) -> int:
    return sum(request.url.path.endswith(method) for request in fake.requests)


@pytest.mark.parametrize(
    'page_size',
    [50, 2],
    ids=['on-the-page', 'off-the-page'],
)
async def test_run_once__announces_a_reply_to_a_removed_thread_from_its_after(
    page_size: int,
) -> None:
    fake = _conversation(page_size)
    config = _config.Config(
        quiet_timeout=timedelta(seconds=2),
        linger=timedelta(0),
        sources=(_TOP,),  # the thread source has just been removed
    )
    previous = _state.StateFile(
        sources={
            _TOP.key: slack.SlackState(after=_NEWEST),
            _THREAD.key: slack.SlackState(after=_reply(1)),
        },
    )
    # Posted after the last run that watched the thread, and older than the
    # doorbell's retention by the time a run starts.
    fake.post(_reply(2), thread_ts=_PARENT)

    async with fake.create_client() as client:
        state, out = await run(config, previous, client)
        replies_calls = _calls(fake, 'conversations.replies')
        _, again = await run(
            config.model_copy(update={'quiet_timeout': timedelta(seconds=0.2)}),
            state,
            client,
        )

    assert _announced(out) == [(_TOP.key, _PARENT, _reply(1), _reply(2))]
    assert set(state.sources) == {_TOP.key}
    assert replies_calls == (1 if page_size == 2 else 0)
    # The next run only replays the unacknowledged announcement.
    assert [
        (json.loads(line)['replay'], json.loads(line)['event']['type'])
        for line in again.getvalue().splitlines()
    ] == [(True, 'slack.thread_active')]
    assert _calls(fake, 'conversations.replies') == replies_calls


async def test_run_once__keeps_a_seed_unchecked_past_a_run_that_fails_first() -> None:
    fake = _conversation(2)
    pages = 0

    def handle(request: httpx.Request) -> httpx.Response:
        nonlocal pages
        pages += request.url.path.endswith('conversations.history')
        return (
            httpx.Response(200, json={'ok': False, 'error': 'internal_error'})
            if pages == 1
            else fake._handle(request)  # pylint: disable=protected-access
        )

    config = _config.Config(
        quiet_timeout=timedelta(seconds=0.2),
        linger=timedelta(0),
        sources=(_TOP,),  # the thread source has just been removed
    )
    previous = _state.StateFile(
        sources={
            _TOP.key: slack.SlackState(after=_NEWEST),
            _THREAD.key: slack.SlackState(after=_reply(1)),
        },
    )
    fake.post(_reply(2), thread_ts=_PARENT)

    async with slack.SlackClient(
        'xoxb-test',
        transport=httpx.MockTransport(handle),
    ) as client:
        # The first run's source fails at its first poll, and the run saves.
        failed, failed_out = await run(config, previous, client)
        state, out = await run(
            config.model_copy(update={'quiet_timeout': timedelta(seconds=2)}),
            failed,
            client,
        )

    assert [event['type'] for _, event in _read_events(failed_out)] == [
        'botwatch.source_failed',
    ]
    assert failed.sources == {
        _TOP.key: slack.SlackState(
            after=_NEWEST,
            threads={_PARENT: _reply(1)},
            unchecked=[_PARENT],
        ),
    }
    assert _announced(out) == [(_TOP.key, _PARENT, _reply(1), _reply(2))]
    top = state.sources[_TOP.key]
    assert isinstance(top, slack.SlackState)
    assert not top.unchecked


async def test_run_once__never_announces_a_watched_thread() -> None:
    fake = _conversation(50)
    config = _config.Config(
        quiet_timeout=timedelta(seconds=2),
        linger=timedelta(seconds=0.1),
        sources=(_TOP, _THREAD),
    )
    previous = _state.StateFile(
        sources={
            # A record from before the thread had a source of its own.
            _TOP.key: slack.SlackState(after=_NEWEST, threads={_PARENT: _PARENT}),
            _THREAD.key: slack.SlackState(after=_reply(1)),
        },
    )
    fake.post(_reply(2), thread_ts=_PARENT)

    async with fake.create_client() as client:
        state, out = await run(config, previous, client)

    assert [(source, event['type']) for source, event in _read_events(out)] == [
        (_THREAD.key, 'slack.message_posted'),
    ]
    top = state.sources[_TOP.key]
    assert isinstance(top, slack.SlackState)
    assert _PARENT not in top.threads
    assert top.threads  # the rest of the page is recorded


async def test_run_once__never_excludes_an_announcement() -> None:
    fake = _conversation(50)
    config = _config.Config(
        quiet_timeout=timedelta(seconds=2),
        linger=timedelta(0),
        defaults=_defaults.Defaults(
            slack=_defaults.SlackDefaults(exclude=(slack.ExcludeRule(user='U0ME'),)),
        ),
        sources=(_TOP,),
    )
    previous = _state.StateFile(
        sources={_TOP.key: slack.SlackState(after=_NEWEST, threads={_PARENT: _PARENT})},
    )
    async with fake.create_client() as client:
        _, out = await run(config, previous, client)

    # The caller's own thread, as its first message's author shows.
    assert _announced(out) == [(_TOP.key, _PARENT, _PARENT, _reply(1))]
    assert [event['user'] for _, event in _read_events(out)] == ['U0ME']


async def test_run_once__hears_a_ring_for_an_unwatched_thread_off_the_page() -> None:
    fake = _conversation(2)
    fake_pubsub = _fake_pubsub.FakePubSub()
    # Only a ring can wake it.
    rung = _config.SlackSourceConfig(
        type='slack',
        conversation=_fake_slack.CONVERSATION,
        discover_threads=True,
        poll_interval=timedelta(minutes=1),
        active_poll_interval=timedelta(seconds=0.05),
    )
    config = _config.Config(
        quiet_timeout=timedelta(seconds=5),
        linger=timedelta(0),
        doorbell=_pubsub_config.DoorbellConfig(
            poll_interval=timedelta(minutes=1),
            pubsub=_pubsub_config.PubSubDoorbellConfig(
                topic=_fake_pubsub.TOPIC,
                subscription=_fake_pubsub.SUBSCRIPTION,
            ),
        ),
        sources=(rung,),
    )
    previous = _state.StateFile(sources={rung.key: slack.SlackState(after=_NEWEST)})

    async def post_and_ring() -> None:
        await asyncio.sleep(0.2)
        fake.post(_reply(2), thread_ts=_PARENT)
        for attributes in slack.doorbells(
            {
                'type': 'message',
                'channel': _fake_slack.CONVERSATION,
                'ts': _reply(2),
                'thread_ts': _PARENT,
            },
        ):
            fake_pubsub.publish(attributes)

    async with (
        fake.create_client() as client,
        fake_pubsub.create_client() as pubsub_client,
    ):
        ringer = asyncio.create_task(post_and_ring())
        _, out = await run(config, previous, client, pubsub_client=pubsub_client)
        await ringer

    assert _announced(out) == [
        (_TOP.key, _PARENT, _ts.just_before(_reply(2)), _reply(2)),
    ]
    assert _calls(fake, 'conversations.replies') == 1
    assert len(fake_pubsub.acked) == 1
