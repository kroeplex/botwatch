"""The Slack source with a doorbell: RFC 0018's ways to lose a wake."""

# pylint: disable=protected-access

import asyncio
import botwatch
import contextlib
import httpx
import logging
import pytest
import time
from . import _fake_doorbell
from . import _fake_slack
from botwatch import slack
from botwatch.slack import _watch
from collections.abc import Callable
from datetime import datetime
from datetime import timedelta
from datetime import timezone
from pytest_mock import MockerFixture

_CONVERSATION = _fake_slack.CONVERSATION

_FLOOR = timedelta(seconds=0.05)
"""The active poll interval, which spaces polls a doorbell prompts."""

type _Source = botwatch.Source[slack.SlackState, slack.MessagePosted]


@pytest.fixture(autouse=True)
def _fast_retries(mocker: MockerFixture) -> None:
    mocker.patch.object(_watch, '_RETRY_DELAYS', (0.0, 0.05, 0.1, 0.2))


def _ts_ago(seconds: float) -> str:
    return f'{time.time() - seconds:017.6f}'


def _watch_with(
    client: slack.SlackClient,
    doorbell: _fake_doorbell.FakeDoorbell,
    *,
    after: str,
    thread_ts: str | None = None,
    poll_interval: timedelta = timedelta(minutes=1),
    floor: timedelta = _FLOOR,
) -> _Source:
    return slack.watch(
        client,
        _CONVERSATION,
        doorbell=doorbell,
        active_poll_interval=floor,
        poll_interval=poll_interval,
        thread_ts=thread_ts,
        state=slack.SlackState(after=after),
    )


def _calls(fake: _fake_slack.FakeSlack, method: str) -> int:
    return sum(request.url.path.endswith(method) for request in fake.requests)


async def _until(condition: Callable[[], bool]) -> None:
    async with asyncio.timeout(2):
        while not condition():
            await asyncio.sleep(0.01)


async def _cancel(pending: asyncio.Future[list[str]]) -> None:
    """Cancels a pull still waiting, and waits for it to stop, so that the
    source can be closed."""
    pending.cancel()
    with contextlib.suppress(asyncio.CancelledError):
        await pending


async def _next(source: _Source) -> list[str]:
    """The texts of the source's next update."""
    async with asyncio.timeout(2):
        update = await anext(source)
    return [event.text for event in update.events]


def _client(
    fake: _fake_slack.FakeSlack,
    after_history: list[Callable[[], None]],
) -> slack.SlackClient:
    """A client on ``fake`` that, after each history call is answered, calls
    the next of ``after_history``, if any are waiting."""

    def handle(request: httpx.Request) -> httpx.Response:
        response = fake._handle(request)
        if request.url.path.endswith('conversations.history') and after_history:
            after_history.pop(0)()
        return response

    return slack.SlackClient('xoxb-test', transport=httpx.MockTransport(handle))


async def _opened(
    source: _Source, fake: _fake_slack.FakeSlack
) -> asyncio.Future[list[str]]:
    """Starts ``source`` and waits out its opening poll, returning its next
    update to come."""
    await anext(source)
    pending = asyncio.ensure_future(_next(source))
    await _until(lambda: _calls(fake, 'conversations.history') >= 1)
    await asyncio.sleep(_FLOOR.total_seconds() * 2)
    return pending


async def test__polls_as_soon_as_its_doorbell_rings() -> None:
    fake = _fake_slack.FakeSlack(page_size=50)
    fake.post('1785600001.000000')
    doorbell = _fake_doorbell.FakeDoorbell()

    async with fake.create_client() as client:
        source = _watch_with(client, doorbell, after='1785600001.000000')
        async with contextlib.aclosing(source):
            pending = await _opened(source, fake)
            fake.post('1785600002.000000', text='rung')
            doorbell.ring('1785600002.000000')
            texts = await pending

    assert texts == ['rung']
    assert doorbell.settled == ['1785600002.000000']


async def test__a_thread_reads_its_replies_on_its_doorbell() -> None:
    fake = _fake_slack.FakeSlack(page_size=50)
    parent = fake.post('1785600001.000000').ts
    doorbell = _fake_doorbell.FakeDoorbell()

    async with fake.create_client() as client:
        source = _watch_with(client, doorbell, after=parent, thread_ts=parent)
        async with contextlib.aclosing(source):
            pending = await _opened(source, fake)
            history_calls = _calls(fake, 'conversations.history')
            fake.post('1785600002.000000', thread_ts=parent, text='reply')
            doorbell.ring('1785600002.000000')
            texts = await pending

    assert texts == ['reply']
    assert _calls(fake, 'conversations.history') == history_calls
    assert _calls(fake, 'conversations.replies') == 1


async def test__retries_until_an_announced_message_is_readable() -> None:
    fake = _fake_slack.FakeSlack(page_size=50)
    fake.post('1785600001.000000')
    doorbell = _fake_doorbell.FakeDoorbell()

    async with fake.create_client() as client:
        source = _watch_with(client, doorbell, after='1785600001.000000')
        async with contextlib.aclosing(source):
            pending = await _opened(source, fake)
            doorbell.ring('1785600002.000000')  # before Slack can read it
            asyncio.get_running_loop().call_later(
                0.08,
                lambda: fake.post('1785600002.000000', text='late'),
            )
            texts = await pending

    assert texts == ['late']


async def test__never_applies_a_poll_that_skips_an_announced_message() -> None:
    fake = _fake_slack.FakeSlack(page_size=50)
    fake.post('1785600001.000000')
    doorbell = _fake_doorbell.FakeDoorbell()

    def post_the_earlier() -> None:
        fake.post('1785600002.000000', text='earlier')
        fake.history.sort(key=lambda message: message.ts)

    async with fake.create_client() as client:
        source = _watch_with(client, doorbell, after='1785600001.000000')
        async with contextlib.aclosing(source):
            pending = await _opened(source, fake)
            fake.post('1785600003.000000', text='later')  # readable first
            doorbell.ring('1785600002.000000')
            doorbell.ring('1785600003.000000')
            asyncio.get_running_loop().call_later(0.08, post_the_earlier)
            texts = await pending

    assert texts == ['earlier', 'later']


async def test__a_doorbell_mid_poll_prompts_another_poll() -> None:
    fake = _fake_slack.FakeSlack(page_size=50)
    fake.post('1785600001.000000')
    doorbell = _fake_doorbell.FakeDoorbell()

    def ring_mid_poll() -> None:
        fake.post('1785600003.000000', text='second')
        doorbell.ring('1785600003.000000')

    hooks: list[Callable[[], None]] = []
    async with _client(fake, hooks) as client:
        source = _watch_with(client, doorbell, after='1785600001.000000')
        async with contextlib.aclosing(source):
            pending = await _opened(source, fake)
            hooks.append(ring_mid_poll)
            fake.post('1785600002.000000', text='first')
            doorbell.ring('1785600002.000000')
            first = await pending
            second = await _next(source)

    assert [first, second] == [['first'], ['second']]


async def test__a_stale_doorbell_costs_no_poll() -> None:
    fake = _fake_slack.FakeSlack(page_size=50)
    fake.post('1785600001.000000')
    doorbell = _fake_doorbell.FakeDoorbell()

    async with fake.create_client() as client:
        source = _watch_with(client, doorbell, after='1785600001.000000')
        async with contextlib.aclosing(source):
            pending = await _opened(source, fake)
            doorbell.ring('1785600001.000000')  # already reported
            await asyncio.sleep(0.2)
            await _cancel(pending)

    assert _calls(fake, 'conversations.history') == 1
    assert doorbell.settled == ['1785600001.000000']


async def test__spaces_polls_a_doorbell_prompts() -> None:
    fake = _fake_slack.FakeSlack(page_size=50)
    fake.post('1785600001.000000')
    doorbell = _fake_doorbell.FakeDoorbell()
    floor = timedelta(seconds=0.3)

    async with fake.create_client() as client:
        source = _watch_with(client, doorbell, after='1785600001.000000', floor=floor)
        async with contextlib.aclosing(source):
            pending = await _opened(source, fake)
            await asyncio.sleep(floor.total_seconds())
            fake.post('1785600002.000000', text='first')
            doorbell.ring('1785600002.000000')
            await pending
            rung_again = time.monotonic()
            fake.post('1785600003.000000', text='second')
            doorbell.ring('1785600003.000000')
            await _next(source)
            waited = time.monotonic() - rung_again

    assert waited >= floor.total_seconds() * 0.8


async def test__paces_itself_while_its_doorbell_is_down() -> None:
    fake = _fake_slack.FakeSlack(page_size=50)
    fake.post('1785600001.000000')
    doorbell = _fake_doorbell.FakeDoorbell(is_up=False)

    async with fake.create_client() as client:
        source = _watch_with(
            client,
            doorbell,
            after='1785600001.000000',
            poll_interval=timedelta(seconds=0.05),
        )
        async with contextlib.aclosing(source):
            pending = await _opened(source, fake)
            await asyncio.sleep(0.2)
            await _cancel(pending)

    assert _calls(fake, 'conversations.history') >= 3


async def test__waits_for_its_doorbell_while_its_up() -> None:
    fake = _fake_slack.FakeSlack(page_size=50)
    fake.post('1785600001.000000')
    doorbell = _fake_doorbell.FakeDoorbell()

    async with fake.create_client() as client:
        source = _watch_with(
            client,
            doorbell,
            after='1785600001.000000',
            poll_interval=timedelta(seconds=0.05),  # its pace without a doorbell
        )
        async with contextlib.aclosing(source):
            pending = await _opened(source, fake)
            await asyncio.sleep(0.2)
            await _cancel(pending)

    assert _calls(fake, 'conversations.history') == 1


@pytest.mark.parametrize(
    ('up_for', 'warns'),
    [
        pytest.param(60, True, id='missed'),
        pytest.param(0, False, id='from-before-it-came-up'),
    ],
)
async def test__logs_a_message_its_doorbell_missed(
    up_for: float,
    warns: bool,
    caplog: pytest.LogCaptureFixture,
) -> None:
    fake = _fake_slack.FakeSlack(page_size=50)
    fake.post('1785600001.000000')
    fake.post(_ts_ago(40), text='unannounced')
    doorbell = _fake_doorbell.FakeDoorbell(
        up_since=datetime.now(timezone.utc) - timedelta(seconds=up_for),
    )

    with caplog.at_level(logging.WARNING):
        async with fake.create_client() as client:
            source = _watch_with(client, doorbell, after='1785600001.000000')
            async with contextlib.aclosing(source):
                await anext(source)
                texts = await _next(source)

    assert texts == ['unannounced']
    assert ('no doorbell announced' in caplog.text) is warns
