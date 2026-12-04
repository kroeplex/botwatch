"""The Slack source's thread discovery: RFC 0020, through the doorbell."""

import asyncio
import botwatch
import contextlib
import logging
import pytest
from . import _fake_doorbell
from . import _fake_slack
from botwatch import slack
from botwatch.slack import _ts
from botwatch.slack import _watch
from collections.abc import Callable
from datetime import timedelta
from pytest_mock import MockerFixture

_CONVERSATION = _fake_slack.CONVERSATION

_FLOOR = timedelta(seconds=0.05)

_A = '1785600001.000000'

_B = '1785600002.000000'

_NEWEST = '1785600005.000000'

type _Source = botwatch.Source[slack.SlackState, slack.SlackEvent]


@pytest.fixture(autouse=True)
def _fast_retries(mocker: MockerFixture) -> None:
    mocker.patch.object(_watch, '_RETRY_DELAYS', (0.0, 0.05, 0.1, 0.2))


def _reply(number: int) -> str:
    return f'{1785600100 + number}.000000'


def _discovering(
    client: slack.SlackClient,
    doorbell: slack.Doorbell,
    state: slack.SlackState,
) -> _Source:
    return slack.watch(
        client,
        _CONVERSATION,
        state=state,
        doorbell=doorbell,
        active_poll_interval=_FLOOR,
        poll_interval=timedelta(minutes=1),
        discovery=slack.ThreadDiscovery(),
    )


def _off_the_page() -> tuple[_fake_slack.FakeSlack, slack.SlackState]:
    """A conversation whose thread :data:`_A`, with one reply, is older than
    every message on its short page, and a state that has recorded the
    page."""
    fake = _fake_slack.FakeSlack(page_size=2)
    fake.post(_A)
    fake.post(_reply(1), thread_ts=_A)
    for ts in [_B, '1785600003.000000', '1785600004.000000', _NEWEST]:
        fake.post(ts)
    return fake, slack.SlackState(
        after=_NEWEST,
        threads={'1785600004.000000': '1785600004.000000', _NEWEST: _NEWEST},
    )


def _calls(fake: _fake_slack.FakeSlack, method: str) -> int:
    return sum(request.url.path.endswith(method) for request in fake.requests)


async def _until(condition: Callable[[], object]) -> None:
    async with asyncio.timeout(2):
        while not condition():
            await asyncio.sleep(0.01)


type _Pending = asyncio.Future[botwatch.Update[slack.SlackState, slack.SlackEvent]]


async def _opened(source: _Source, fake: _fake_slack.FakeSlack) -> _Pending:
    """Starts ``source`` and waits out its opening poll, which finds nothing
    new, and the floor after it, returning its next update to come."""
    await anext(source)
    pending = asyncio.ensure_future(anext(source))
    await _until(lambda: _calls(fake, 'conversations.history') >= 1)
    await asyncio.sleep(_FLOOR.total_seconds() * 2)
    assert not pending.done()
    return pending


async def _announced(pending: _Pending) -> list[tuple[str, str, str]]:
    """The thread, ``since`` and ``latest_reply`` of each announcement in the
    update to come."""
    async with asyncio.timeout(2):
        update = await pending
    return [
        (event.thread_ts, event.since, event.latest_reply)
        for event in update.events
        if isinstance(event, slack.ThreadActive)
    ]


async def _is_quiet(pending: _Pending, seconds: float) -> bool:
    """Whether the update to come doesn't come within ``seconds``; it's
    cancelled either way, so that the source can be closed."""
    await asyncio.sleep(seconds)
    is_quiet = not pending.done()
    pending.cancel()
    with contextlib.suppress(asyncio.CancelledError):
        await pending
    return is_quiet


def _later(seconds: float, action: Callable[[], object]) -> None:
    asyncio.get_running_loop().call_later(seconds, action)


class Test_watch__thread_rings:
    async def test__announces_a_thread_off_the_page_after_one_call(self) -> None:
        fake, state = _off_the_page()
        doorbell = _fake_doorbell.FakeDoorbell()

        async with fake.create_client() as client:
            source = _discovering(client, doorbell, state)
            async with contextlib.aclosing(source):
                pending = await _opened(source, fake)
                fake.post(_reply(2), thread_ts=_A)
                fake.post(_reply(3), thread_ts=_A)
                doorbell.ring_thread(_A, _reply(3))  # rings can arrive out of order
                doorbell.ring_thread(_A, _reply(2))
                announced = await _announced(pending)
                unsaved = list(doorbell.acknowledged)
                await _fake_doorbell.resume_until(
                    source,
                    lambda: len(doorbell.acknowledged) == 2,
                )

        assert not unsaved  # until resumed, the announcement may be unsaved
        assert announced == [(_A, _ts.just_before(_reply(2)), _reply(3))]
        assert _calls(fake, 'conversations.replies') == 1
        assert sorted(ring.ts for ring in doorbell.acknowledged) == [
            _reply(2),
            _reply(3),
        ]
        assert not doorbell.thread_heard

    async def test__retries_a_thread_off_the_page_until_its_reply_reads(
        self,
    ) -> None:
        fake, state = _off_the_page()
        doorbell = _fake_doorbell.FakeDoorbell()

        async with fake.create_client() as client:
            source = _discovering(client, doorbell, state)
            async with contextlib.aclosing(source):
                pending = await _opened(source, fake)
                doorbell.ring_thread(_A, _reply(2))  # before Slack can read it
                _later(0.08, lambda: fake.post(_reply(2), thread_ts=_A))
                announced = await _announced(pending)

        assert announced == [(_A, _ts.just_before(_reply(2)), _reply(2))]
        assert _calls(fake, 'conversations.replies') > 1

    async def test__gives_up_on_a_thread_off_the_page_whose_reply_never_reads(
        self,
        caplog: pytest.LogCaptureFixture,
    ) -> None:
        fake, state = _off_the_page()
        doorbell = _fake_doorbell.FakeDoorbell()

        with caplog.at_level(logging.WARNING):
            async with fake.create_client() as client:
                source = _discovering(client, doorbell, state)
                async with contextlib.aclosing(source):
                    pending = await _opened(source, fake)
                    doorbell.ring_thread(_A, _reply(2))  # deleted at once
                    await _until(lambda: not doorbell.thread_heard)
                    is_quiet = await _is_quiet(pending, 0.2)

        assert is_quiet
        assert _calls(fake, 'conversations.replies') == 4  # a try and 3 retries
        assert [ring.ts for ring in doorbell.acknowledged] == [_reply(2)]
        assert 'no poll could read the reply announced in thread' in caplog.text

    async def test__answers_a_ring_on_the_page_by_the_record(self) -> None:
        fake = _fake_slack.FakeSlack(page_size=50)
        fake.post(_A)
        doorbell = _fake_doorbell.FakeDoorbell()

        async with fake.create_client() as client:
            source = _discovering(
                client,
                doorbell,
                slack.SlackState(after=_A, threads={_A: _A}),
            )
            async with contextlib.aclosing(source):
                pending = await _opened(source, fake)
                fake.post(_reply(1), thread_ts=_A)
                doorbell.ring_thread(_A, _reply(1))
                announced = await _announced(pending)
                history_calls = _calls(fake, 'conversations.history')
                doorbell.ring_thread(_A, _reply(1))  # delivered again
                is_quiet = await _is_quiet(asyncio.ensure_future(anext(source)), 0.2)

        assert announced == [(_A, _A, _reply(1))]
        assert _calls(fake, 'conversations.replies') == 0
        # The record already reaches the ring delivered again: no poll.
        assert is_quiet
        assert _calls(fake, 'conversations.history') == history_calls
        assert [ring.ts for ring in doorbell.acknowledged] == [_reply(1)] * 2

    async def test__retries_a_ring_for_a_message_not_yet_on_the_page(self) -> None:
        fake = _fake_slack.FakeSlack(page_size=50)
        fake.post(_A)
        doorbell = _fake_doorbell.FakeDoorbell()

        def post_both() -> None:
            fake.post(_B)
            fake.post(_reply(1), thread_ts=_B)

        async with fake.create_client() as client:
            source = _discovering(
                client,
                doorbell,
                slack.SlackState(after=_A, threads={_A: _A}),
            )
            async with contextlib.aclosing(source):
                pending = await _opened(source, fake)
                # A new message and its first reply ring before either reads.
                doorbell.ring_thread(_B, _reply(1))
                _later(0.08, post_both)
                async with asyncio.timeout(2):
                    update = await pending
                await _fake_doorbell.resume_until(
                    source,
                    lambda: doorbell.acknowledged,
                )

        posted, announced = update.events
        assert isinstance(posted, slack.MessagePosted) and posted.ts == _B
        assert isinstance(announced, slack.ThreadActive)
        assert (announced.since, announced.latest_reply) == (_B, _reply(1))
        assert _calls(fake, 'conversations.replies') == 0
        assert [ring.ts for ring in doorbell.acknowledged] == [_reply(1)]

    async def test__gives_up_on_a_ring_on_the_page_the_page_never_reaches(
        self,
    ) -> None:
        fake = _fake_slack.FakeSlack(page_size=50)
        fake.post(_A)
        doorbell = _fake_doorbell.FakeDoorbell()

        async with fake.create_client() as client:
            source = _discovering(
                client,
                doorbell,
                slack.SlackState(after=_A, threads={_A: _A}),
            )
            async with contextlib.aclosing(source):
                pending = await _opened(source, fake)
                doorbell.ring_thread(_A, _reply(1))  # deleted at once
                await _until(lambda: not doorbell.thread_heard)
                is_quiet = await _is_quiet(pending, 0.2)

        assert is_quiet
        assert _calls(fake, 'conversations.history') == 5  # opening, then 4 tries
        assert [ring.ts for ring in doorbell.acknowledged] == [_reply(1)]
