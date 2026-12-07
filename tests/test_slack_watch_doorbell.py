"""The Slack source with a doorbell: RFC 0018's ways to lose a wake, and RFC
0019's edit rings."""

# pylint: disable=protected-access

import asyncio
import botwatch
import contextlib
import httpx
import logging
import pytest
import time
from . import _fake_doorbell
from . import _fake_pubsub
from . import _fake_slack
from botwatch import pubsub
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

type _Source = botwatch.Source[slack.SlackState, slack.SlackEvent]


@pytest.fixture(autouse=True)
def _fast_retries(mocker: MockerFixture) -> None:
    mocker.patch.object(_watch, '_RETRY_DELAYS', (0.0, 0.05, 0.1, 0.2))


def _ts_ago(seconds: float) -> str:
    return f'{time.time() - seconds:017.6f}'


def _watch_with(
    client: slack.SlackClient,
    doorbell: slack.Doorbell,
    *,
    after: str,
    thread_ts: str | None = None,
    poll_interval: timedelta = timedelta(minutes=1),
    floor: timedelta = _FLOOR,
    reported: dict[str, str | None] | None = None,
) -> _Source:
    return slack.watch(
        client,
        _CONVERSATION,
        doorbell=doorbell,
        active_poll_interval=floor,
        poll_interval=poll_interval,
        thread_ts=thread_ts,
        state=slack.SlackState(after=after, reported=reported or {}),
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


async def _texts_until(
    source: _Source,
    last: str,
    first: asyncio.Future[list[str]],
) -> list[str]:
    """The texts of ``first``, the source's update in progress, and of its
    updates after it, up to and including ``last``."""
    texts = await first
    while last not in texts:
        texts.extend(await _next(source))
    return texts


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


def _later(seconds: float, action: Callable[[], object]) -> None:
    asyncio.get_running_loop().call_later(seconds, action)


def _post_in_order(fake: _fake_slack.FakeSlack, ts: str, text: str) -> None:
    """Posts a message that may be older than the newest, as one that Slack
    makes readable late."""
    fake.post(ts, text=text)
    fake.history.sort(key=lambda message: message.ts)


class Test_watch:
    async def test__polls_as_soon_as_its_doorbell_rings(self) -> None:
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
                unsaved = list(doorbell.acknowledged)
                await _fake_doorbell.resume_until(
                    source,
                    lambda: doorbell.acknowledged,
                )

        assert texts == ['rung']
        assert not unsaved  # until resumed, the update may be unsaved
        assert [ring.ts for ring in doorbell.acknowledged] == ['1785600002.000000']

    async def test__hears_a_real_doorbell(self) -> None:
        fake = _fake_slack.FakeSlack(page_size=50)
        fake.post('1785600001.000000')
        fake_pubsub = _fake_pubsub.FakePubSub()

        async with (
            fake.create_client() as client,
            fake_pubsub.create_client() as pubsub_client,
        ):
            engine = pubsub.PubSubEngine(pubsub_client)
            doorbell = pubsub.RingSource(
                engine,
                _fake_pubsub.SUBSCRIPTION,
                topic=_fake_pubsub.TOPIC,
                poll_interval=timedelta(minutes=1),
            )
            listener = doorbell.listen(_CONVERSATION, None)
            await doorbell.start(lambda _error: None)
            source = _watch_with(client, listener, after='1785600001.000000')
            try:
                async with contextlib.aclosing(source):
                    pending = await _opened(source, fake)
                    fake.post('1785600002.000000', text='rung')
                    for attributes in slack.doorbells(
                        {
                            'type': 'message',
                            'channel': _CONVERSATION,
                            'ts': '1785600002.000000',
                        },
                    ):
                        fake_pubsub.publish(attributes)
                    texts = await pending
                    await _fake_doorbell.resume_until(
                        source,
                        lambda: len(fake_pubsub.acked) == 1,
                    )
            finally:
                await engine.aclose()

        assert texts == ['rung']

    async def test__a_thread_reads_its_replies_on_its_doorbell(self) -> None:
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

    @pytest.mark.parametrize('is_thread', [False, True], ids=['top-level', 'thread'])
    async def test__retries_until_an_announced_message_is_readable(
        self,
        is_thread: bool,
    ) -> None:
        fake = _fake_slack.FakeSlack(page_size=50)
        parent = fake.post('1785600001.000000').ts
        thread_ts = parent if is_thread else None
        doorbell = _fake_doorbell.FakeDoorbell()

        async with fake.create_client() as client:
            source = _watch_with(client, doorbell, after=parent, thread_ts=thread_ts)
            async with contextlib.aclosing(source):
                pending = await _opened(source, fake)
                doorbell.ring('1785600002.000000')  # before Slack can read it
                _later(
                    0.08,
                    lambda: fake.post(
                        '1785600002.000000',
                        thread_ts=thread_ts,
                        text='late',
                    ),
                )
                texts = await pending

        assert texts == ['late']

    async def test__never_applies_a_poll_that_skips_an_announced_message(
        self,
    ) -> None:
        fake = _fake_slack.FakeSlack(page_size=50)
        fake.post('1785600001.000000')
        doorbell = _fake_doorbell.FakeDoorbell()

        async with fake.create_client() as client:
            source = _watch_with(client, doorbell, after='1785600001.000000')
            async with contextlib.aclosing(source):
                pending = await _opened(source, fake)
                fake.post('1785600003.000000', text='later')  # readable first
                doorbell.ring('1785600002.000000')
                doorbell.ring('1785600003.000000')
                _later(
                    0.08, lambda: _post_in_order(fake, '1785600002.000000', 'earlier')
                )
                texts = await pending

        assert texts == ['earlier', 'later']

    async def test__checks_rings_heard_during_its_retries(self) -> None:
        fake = _fake_slack.FakeSlack(page_size=50)
        fake.post('1785600001.000000')
        doorbell = _fake_doorbell.FakeDoorbell()

        def ring_two_more() -> None:
            fake.post('1785600004.000000', text='fourth')  # readable at once
            doorbell.ring('1785600003.000000')
            doorbell.ring('1785600004.000000')

        async with fake.create_client() as client:
            source = _watch_with(client, doorbell, after='1785600001.000000')
            async with contextlib.aclosing(source):
                pending = await _opened(source, fake)
                doorbell.ring('1785600002.000000')  # not readable yet
                _later(0.02, ring_two_more)
                _later(0.1, lambda: _post_in_order(fake, '1785600002.000000', 'second'))
                _later(0.25, lambda: _post_in_order(fake, '1785600003.000000', 'third'))
                texts = await _texts_until(source, 'fourth', pending)

        assert texts == ['second', 'third', 'fourth']

    async def test__reaching_one_ring_doesnt_misjudge_the_next(
        self,
        caplog: pytest.LogCaptureFixture,
    ) -> None:
        fake = _fake_slack.FakeSlack(page_size=50)
        fake.post('1785600001.000000')
        doorbell = _fake_doorbell.FakeDoorbell()

        with caplog.at_level(logging.WARNING):
            async with fake.create_client() as client:
                source = _watch_with(client, doorbell, after='1785600001.000000')
                async with contextlib.aclosing(source):
                    pending = await _opened(source, fake)
                    fake.post('1785600002.000000', text='second')
                    doorbell.ring('1785600002.000000')
                    doorbell.ring('1785600003.000000')
                    _later(0.08, lambda: fake.post('1785600003.000000', text='third'))
                    texts = await _texts_until(source, 'third', pending)

        assert texts == ['second', 'third']
        assert 'skips' not in caplog.text

    async def test__a_ring_heard_mid_retry_keeps_its_own_poll(self) -> None:
        fake = _fake_slack.FakeSlack(page_size=50)
        fake.post('1785600001.000000')
        doorbell = _fake_doorbell.FakeDoorbell()

        async with fake.create_client() as client:
            source = _watch_with(client, doorbell, after='1785600001.000000')
            async with contextlib.aclosing(source):
                pending = await _opened(source, fake)
                doorbell.ring('1785600002.000000')  # readable at the second try
                _later(0.02, lambda: doorbell.ring('1785600003.000000'))
                _later(0.03, lambda: fake.post('1785600002.000000', text='second'))
                _later(0.2, lambda: fake.post('1785600003.000000', text='third'))
                texts = await _texts_until(source, 'third', pending)

        assert texts == ['second', 'third']

    async def test__the_last_try_never_skips_a_ring_heard_since_the_first(
        self,
    ) -> None:
        fake = _fake_slack.FakeSlack(page_size=50)
        fake.post('1785600001.000000')
        doorbell = _fake_doorbell.FakeDoorbell()

        def ring_two_more() -> None:
            fake.post('1785600004.000000', text='fourth')  # readable at once
            doorbell.ring('1785600003.000000')
            doorbell.ring('1785600004.000000')

        async with fake.create_client() as client:
            source = _watch_with(client, doorbell, after='1785600001.000000')
            async with contextlib.aclosing(source):
                pending = await _opened(source, fake)
                doorbell.ring('1785600002.000000')  # deleted before it's readable
                _later(0.3, ring_two_more)  # just before the last try, at 0.35s
                _later(0.45, lambda: _post_in_order(fake, '1785600003.000000', 'third'))
                texts = await _texts_until(source, 'fourth', pending)

        assert texts == ['third', 'fourth']

    async def test__applies_what_comes_before_a_message_it_mustnt_skip(
        self,
    ) -> None:
        fake = _fake_slack.FakeSlack(page_size=50)
        fake.post('1785600001.000000')
        doorbell = _fake_doorbell.FakeDoorbell()

        def ring_two_more() -> None:
            doorbell.ring('1785600003.000000')  # deleted before it's readable
            doorbell.ring('1785600004.000000')

        hooks: list[Callable[[], None]] = []
        async with _client(fake, hooks) as client:
            source = _watch_with(client, doorbell, after='1785600001.000000')
            async with contextlib.aclosing(source):
                pending = await _opened(source, fake)
                fake.post('1785600002.000000', text='second')
                fake.post('1785600004.000000', text='fourth')
                hooks.append(ring_two_more)  # while the first read is in flight
                started = time.monotonic()
                doorbell.ring('1785600002.000000')
                first = await pending
                first_took = time.monotonic() - started
                second = await _next(source)

        assert first == ['second']
        assert first_took < 0.3  # in its own first sequence, not a later one
        assert second == ['fourth']

    async def test__a_doorbell_mid_poll_prompts_another_poll(self) -> None:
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

    async def test__a_stale_doorbell_costs_no_poll(self) -> None:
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
        assert [ring.ts for ring in doorbell.acknowledged] == ['1785600001.000000']

    async def test__spaces_polls_a_doorbell_prompts(self) -> None:
        fake = _fake_slack.FakeSlack(page_size=50)
        fake.post('1785600001.000000')
        doorbell = _fake_doorbell.FakeDoorbell()
        floor = timedelta(seconds=0.3)

        async with fake.create_client() as client:
            source = _watch_with(
                client,
                doorbell,
                after='1785600001.000000',
                floor=floor,
            )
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

    async def test__paces_itself_while_its_doorbell_is_down(self) -> None:
        fake = _fake_slack.FakeSlack(page_size=50)
        fake.post('1785600001.000000')
        doorbell = _fake_doorbell.FakeDoorbell()

        async with fake.create_client() as client:
            source = _watch_with(
                client,
                doorbell,
                after='1785600001.000000',
                poll_interval=timedelta(seconds=0.05),  # its pace without one
            )
            async with contextlib.aclosing(source):
                pending = await _opened(source, fake)
                await asyncio.sleep(0.2)
                while_up = _calls(fake, 'conversations.history')
                doorbell.go(up=False)
                await asyncio.sleep(0.2)
                while_down = _calls(fake, 'conversations.history') - while_up
                doorbell.go(up=True)
                await _until(
                    lambda: _calls(fake, 'conversations.history')
                    > while_up + while_down,
                )
                await asyncio.sleep(0.2)
                after_coming_up = (
                    _calls(fake, 'conversations.history') - while_up - while_down
                )
                await _cancel(pending)

        assert while_up == 1  # only the opening poll
        assert while_down >= 3
        assert after_coming_up == 1  # one poll to catch up, then the doorbell

    @pytest.mark.parametrize(
        ('up_for', 'warns'),
        [
            pytest.param(60, True, id='missed'),
            pytest.param(0, False, id='from-before-it-came-up'),
        ],
    )
    async def test__logs_a_message_its_doorbell_missed(
        self,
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


class Test_watch__edit_rings:
    @pytest.mark.parametrize('is_thread', [False, True], ids=['top-level', 'thread'])
    async def test__reports_an_edit_on_its_doorbell(self, is_thread: bool) -> None:
        fake = _fake_slack.FakeSlack(page_size=50)
        parent = fake.post(_ts_ago(60)).ts
        thread_ts = parent if is_thread else None
        message = fake.post(_ts_ago(5), thread_ts=thread_ts).ts
        doorbell = _fake_doorbell.FakeDoorbell()

        async with fake.create_client() as client:
            source = _watch_with(
                client,
                doorbell,
                after=message,
                thread_ts=thread_ts,
                reported={message: None},
            )
            async with contextlib.aclosing(source):
                pending = await _opened(source, fake)
                edited_ts = _ts_ago(0)
                fake.edit(message, edited_ts=edited_ts, thread_ts=thread_ts)
                doorbell.ring(message, edited=edited_ts)
                texts = await pending
                later = asyncio.ensure_future(_next(source))
                await asyncio.sleep(0.2)
                assert not later.done()
                await _cancel(later)

        assert texts == [f'edited at {edited_ts}']
        assert [(ring.ts, ring.edited) for ring in doorbell.acknowledged] == [
            (message, edited_ts),
        ]

    @pytest.mark.parametrize('is_thread', [False, True], ids=['top-level', 'thread'])
    async def test__retries_until_a_rung_edit_is_readable(
        self,
        is_thread: bool,
    ) -> None:
        fake = _fake_slack.FakeSlack(page_size=50)
        parent = fake.post(_ts_ago(60)).ts
        thread_ts = parent if is_thread else None
        message = fake.post(_ts_ago(5), thread_ts=thread_ts).ts
        doorbell = _fake_doorbell.FakeDoorbell()

        async with fake.create_client() as client:
            source = _watch_with(
                client,
                doorbell,
                after=message,
                thread_ts=thread_ts,
                reported={message: None},
            )
            async with contextlib.aclosing(source):
                pending = await _opened(source, fake)
                edited_ts = _ts_ago(0)
                doorbell.ring(message, edited=edited_ts)  # before Slack shows it
                _later(
                    0.08,
                    lambda: fake.edit(
                        message,
                        edited_ts=edited_ts,
                        thread_ts=thread_ts,
                        text='fixed',
                    ),
                )
                texts = await pending

        assert texts == ['fixed']

    async def test__reads_an_edit_rung_for_a_message_scrolled_out_of_the_page(
        self,
    ) -> None:
        fake = _fake_slack.FakeSlack(page_size=2)
        message = fake.post(_ts_ago(9)).ts
        for seconds in [8, 7, 6]:
            fake.post(_ts_ago(seconds))
        doorbell = _fake_doorbell.FakeDoorbell()

        async with fake.create_client() as client:
            source = _watch_with(
                client,
                doorbell,
                after=fake.history[-1].ts,
                reported={message: None},
            )
            async with contextlib.aclosing(source):
                pending = await _opened(source, fake)
                edited_ts = _ts_ago(0)
                fake.edit(message, edited_ts=edited_ts, text='fixed')
                doorbell.ring(message, edited=edited_ts)
                texts = await pending

        assert texts == ['fixed']
        targeted = [
            request.url.params
            for request in fake.requests
            if 'latest' in request.url.params
        ]
        assert [(params['latest'], params['inclusive']) for params in targeted] == [
            (message, 'true'),
        ]

    async def test__catches_a_lost_edit_ring_in_a_thread(self) -> None:
        fake = _fake_slack.FakeSlack(page_size=50)
        parent = fake.post(_ts_ago(60)).ts
        reply = fake.post(_ts_ago(5), thread_ts=parent).ts
        doorbell = _fake_doorbell.FakeDoorbell(poll_interval=timedelta(seconds=0.3))

        async with fake.create_client() as client:
            source = _watch_with(
                client,
                doorbell,
                after=reply,
                thread_ts=parent,
                reported={reply: None},
            )
            async with contextlib.aclosing(source):
                pending = await _opened(source, fake)
                replies_calls = _calls(fake, 'conversations.replies')
                fake.edit(reply, edited_ts=_ts_ago(0), thread_ts=parent, text='fixed')
                texts = await pending  # nothing rang

        assert replies_calls == 1  # the opening poll's
        assert texts == ['fixed']

    async def test__an_edit_ring_for_a_message_after_after_prompts_a_poll(
        self,
    ) -> None:
        fake = _fake_slack.FakeSlack(page_size=50)
        fake.post('1785600001.000000')
        doorbell = _fake_doorbell.FakeDoorbell()

        async with fake.create_client() as client:
            source = _watch_with(client, doorbell, after='1785600001.000000')
            async with contextlib.aclosing(source):
                pending = await _opened(source, fake)
                fake.post('1785600002.000000', text='tpyo')
                fake.edit(
                    '1785600002.000000',
                    edited_ts='1785600003.000000',
                    text='typo',
                )
                # The message's own ring was lost.
                doorbell.ring('1785600002.000000', edited='1785600003.000000')
                texts = await pending
                await _fake_doorbell.resume_until(
                    source,
                    lambda: doorbell.acknowledged,
                )

        assert texts == ['typo']
        assert [ring.ts for ring in doorbell.acknowledged] == ['1785600002.000000']

    async def test__an_edit_ring_for_a_message_it_doesnt_watch_costs_no_poll(
        self,
    ) -> None:
        fake = _fake_slack.FakeSlack(page_size=50)
        fake.post('1785600001.000000')
        doorbell = _fake_doorbell.FakeDoorbell()

        async with fake.create_client() as client:
            source = _watch_with(client, doorbell, after='1785600001.000000')
            async with contextlib.aclosing(source):
                pending = await _opened(source, fake)
                doorbell.ring('1785600001.000000', edited='1785600002.000000')
                await asyncio.sleep(0.2)
                await _cancel(pending)

        assert _calls(fake, 'conversations.history') == 1
        assert [ring.edited for ring in doorbell.acknowledged] == [
            '1785600002.000000',
        ]
