"""The Slack source's thread discovery: RFC 0020, on the shared page."""

import asyncio
import botwatch
import contextlib
import httpx
import pytest
from . import _fake_slack
from botwatch import slack
from botwatch.slack import _api
from botwatch.slack import _threads
from botwatch.slack import _ts
from collections.abc import Mapping
from datetime import timedelta

_CONVERSATION = _fake_slack.CONVERSATION

_A = '1785600001.000000'

_B = '1785600002.000000'

_C = '1785600003.000000'

_POLL = timedelta(seconds=0.02)

type _Source = botwatch.Source[slack.SlackState, slack.SlackEvent]


def _reply(number: int) -> str:
    return f'{1785600100 + number}.000000'


def _message(
    ts: str,
    *,
    latest_reply: str | None = None,
    thread_ts: str | None = None,
) -> _api.Message:
    return _api.Message(
        ts=ts,
        thread_ts=thread_ts or (ts if latest_reply is not None else None),
        latest_reply=latest_reply,
        user='U0456ABC',
        text=f'at {ts}',
    )


def _discover(
    threads: Mapping[str, str],
    *messages: _api.Message,
    is_complete: bool = True,
    after: str = _C,
    new_messages: tuple[_api.Message, ...] = (),
    watched: frozenset[str] = frozenset(),
    checked: Mapping[str, _threads.Checked] | None = None,
) -> tuple[list[slack.ThreadActive], dict[str, str]]:
    return _threads.discover(
        threads,
        _api.RecentHistory(messages=messages, is_complete=is_complete),
        conversation=_CONVERSATION,
        after=after,
        new_messages=new_messages,
        watched=watched,
        checked=checked or {},
    )


def _announced(
    announcements: list[slack.ThreadActive],
) -> list[tuple[str, str, str]]:
    """Each announcement's thread, ``since`` and ``latest_reply``."""
    return [
        (announcement.thread_ts, announcement.since, announcement.latest_reply)
        for announcement in announcements
    ]


class Test_discover_threads:
    def test__announces_a_reply_once_from_the_threads_record(self) -> None:
        page = [_message(_A, latest_reply=_reply(1)), _message(_B)]

        announcements, records = _discover({_A: _A, _B: _B}, *page)
        again, unchanged = _discover(records, *page)

        assert announcements == [
            slack.ThreadActive(
                id=f'{_A}/{_reply(1)}',
                time=_ts.ts_to_datetime(_reply(1)),
                conversation=_CONVERSATION,
                thread_ts=_A,
                since=_A,
                latest_reply=_reply(1),
                user='U0456ABC',
                bot_id=None,
                username=None,
                text=f'at {_A}',
            ),
        ]
        assert records == {_A: _reply(1), _B: _B}
        assert not again
        assert unchanged == records

    def test__never_announces_or_records_a_watched_thread(self) -> None:
        announcements, records = _discover(
            {_A: _A, _B: _B},
            _message(_A, latest_reply=_reply(1)),
            _message(_B, latest_reply=_reply(2)),
            watched=frozenset({_B}),
        )

        assert _announced(announcements) == [(_A, _A, _reply(1))]
        assert records == {_A: _reply(1)}

    def test__records_a_new_message_at_its_own_ts(self) -> None:
        announcements, records = _discover(
            {},
            _message(_A, latest_reply=_reply(1)),
            _message(_B, latest_reply=_reply(2)),
            _message(_C),
            after=_A,
        )

        # The message that arrived with a reply is announced from its own ts.
        assert _announced(announcements) == [(_B, _B, _reply(2))]
        assert records == {_A: _reply(1), _B: _reply(2), _C: _C}

    def test__records_new_messages_beyond_the_page_at_their_own_ts(self) -> None:
        on_page = _message(_C)
        announcements, records = _discover(
            {_A: _A},
            on_page,
            is_complete=False,
            after=_A,
            new_messages=(_message(_B, latest_reply=_reply(1)), on_page),
        )

        assert _announced(announcements) == [(_B, _B, _reply(1))]
        assert records == {_A: _A, _B: _reply(1), _C: _C}

    def test__records_older_messages_silently_at_their_newest(self) -> None:
        announcements, records = _discover(
            {},
            _message(_A, latest_reply=_reply(1)),
            _message(_B),
            after=_B,
        )

        assert not announcements
        assert records == {_A: _reply(1), _B: _B}

    def test__leaves_out_replies_sent_to_the_channel(self) -> None:
        announcements, records = _discover(
            {_A: _A},
            _message(_A),
            _message(_reply(1), thread_ts=_A),
            after=_A,
        )

        assert not announcements
        assert records == {_A: _A}

    def test__leaves_records_a_short_page_doesnt_show_alone(self) -> None:
        announcements, records = _discover(
            {'1785500000.000000': '1785500001.000000', _B: _B},
            _message(_B, latest_reply=_reply(1)),
            is_complete=False,
        )

        assert _announced(announcements) == [(_B, _B, _reply(1))]
        assert records == {'1785500000.000000': '1785500001.000000', _B: _reply(1)}

    def test__keeps_only_the_newest_records(self) -> None:
        threads = {f'{1785500000 + number}.000000': _A for number in range(200)}

        _, records = _discover(threads, _message(_B), after=_A)

        assert len(records) == 200
        assert min(records) == '1785500001.000000'
        assert records[_B] == _B

    @pytest.mark.parametrize('is_recorded', [False, True])
    def test__announces_a_checked_thread_with_a_reply_after_its_since(
        self,
        is_recorded: bool,
    ) -> None:
        old = '1785500000.000000'
        threads = {old: _reply(1)} if is_recorded else {}
        checked = {
            old: _threads.Checked(
                since=_reply(1),
                thread=_api.ThreadStart(
                    first=_message(old, latest_reply=_reply(3)),
                    replies=(_message(_reply(2)), _message(_reply(3))),
                ),
            ),
        }

        announcements, records = _discover(
            threads,
            _message(_B),
            is_complete=False,
            checked=checked,
        )

        assert _announced(announcements) == [(old, _reply(1), _reply(3))]
        assert announcements[0].text == f'at {old}'
        assert records.get(old) == (_reply(3) if is_recorded else None)

    @pytest.mark.parametrize(
        'thread',
        [
            pytest.param(
                _api.ThreadStart(first=_message('1785500000.000000'), replies=()),
                id='no-reply',
            ),
            pytest.param(None, id='gone'),
        ],
    )
    def test__doesnt_announce_a_checked_thread_without_a_new_reply(
        self,
        thread: _api.ThreadStart | None,
    ) -> None:
        checked = {
            '1785500000.000000': _threads.Checked(since=_reply(1), thread=thread),
        }

        announcements, _ = _discover({}, _message(_B), checked=checked)

        assert not announcements


async def _poll_for(source: _Source, seconds: float) -> list[slack.SlackEvent]:
    """The events ``source`` yields within ``seconds``."""
    events: list[slack.SlackEvent] = []
    with contextlib.suppress(TimeoutError):
        async with asyncio.timeout(seconds):
            while True:
                events.extend((await anext(source)).events)
    return events


def _discovering(
    client: slack.SlackClient,
    state: slack.SlackState | None,
    *,
    watched: frozenset[str] = frozenset(),
    seeds: Mapping[str, str] | None = None,
    thread_ts: str | None = None,
) -> _Source:
    return slack.watch(
        client,
        _CONVERSATION,
        state=state,
        thread_ts=thread_ts,
        poll_interval=_POLL,
        discovery=slack.ThreadDiscovery(watched=watched, seeds=seeds or {}),
    )


def _calls(fake: _fake_slack.FakeSlack, method: str) -> int:
    return sum(request.url.path.endswith(method) for request in fake.requests)


class Test_watch__discover_threads:
    async def test__announces_a_reply_once_and_never_in_a_watched_thread(
        self,
    ) -> None:
        fake = _fake_slack.FakeSlack(page_size=50)
        fake.post(_A)
        fake.post(_B)

        async with fake.create_client() as client:
            source = _discovering(
                client,
                slack.SlackState(after=_B),
                watched=frozenset({_B}),
            )
            async with contextlib.aclosing(source), asyncio.timeout(2):
                await anext(source)
                recorded = await anext(source)
                fake.post(_reply(1), thread_ts=_A)
                fake.post(_reply(2), thread_ts=_B)
                announced = await anext(source)
                later = await _poll_for(source, 0.2)

        assert not recorded.events
        assert recorded.state.threads == {_A: _A}
        assert [(event.type, event.id) for event in announced.events] == [
            ('slack.thread_active', f'{_A}/{_reply(1)}'),
        ]
        assert announced.state.threads == {_A: _reply(1)}
        assert not later

    async def test__announces_a_first_reply_to_a_reported_message_from_its_ts(
        self,
    ) -> None:
        fake = _fake_slack.FakeSlack(page_size=50)
        fake.post(_A)

        async with fake.create_client() as client:
            source = _discovering(client, slack.SlackState(after=_A))
            async with contextlib.aclosing(source), asyncio.timeout(2):
                await anext(source)
                await anext(source)  # records _A
                fake.post(_B)
                posted = await anext(source)
                fake.post(_reply(1), thread_ts=_B)
                announced = await anext(source)

        assert [event.type for event in posted.events] == ['slack.message_posted']
        assert posted.state.threads == {_A: _A, _B: _B}
        assert [
            (event.thread_ts, event.since, event.latest_reply)
            for event in announced.events
            if isinstance(event, slack.ThreadActive)
        ] == [(_B, _B, _reply(1))]

    async def test__announces_a_message_that_arrives_with_replies_from_its_ts(
        self,
    ) -> None:
        fake = _fake_slack.FakeSlack(page_size=50)
        fake.post(_A)

        async with fake.create_client() as client:
            source = _discovering(client, slack.SlackState(after=_A))
            async with contextlib.aclosing(source), asyncio.timeout(2):
                await anext(source)
                await anext(source)  # records _A
                fake.post(_B)
                fake.post(_reply(1), thread_ts=_B)
                update = await anext(source)

        assert [(event.type, event.id) for event in update.events] == [
            ('slack.message_posted', _B),
            ('slack.thread_active', f'{_B}/{_reply(1)}'),
        ]
        assert isinstance(update.events[1], slack.ThreadActive)
        assert update.events[1].since == _B

    @pytest.mark.parametrize(
        'state',
        [None, slack.SlackState(after=_B)],
        ids=['fresh', 'turning-discovery-on'],
    )
    async def test__records_threads_silently_as_it_starts(
        self,
        state: slack.SlackState | None,
    ) -> None:
        fake = _fake_slack.FakeSlack(page_size=50)
        fake.post(_A)
        fake.post(_reply(1), thread_ts=_A)
        fake.post(_B)

        async with fake.create_client() as client:
            source = _discovering(client, state)
            async with contextlib.aclosing(source), asyncio.timeout(2):
                started = await anext(source)
                recorded = await anext(source)
                later = await _poll_for(source, 0.2)

        assert not started.state.threads
        assert not recorded.events  # a checkpoint, so the records are saved
        assert recorded.state == slack.SlackState(
            after=_B,
            threads={_A: _reply(1), _B: _B},
        )
        assert not later

    async def test__starts_from_its_seeds(self) -> None:
        fake = _fake_slack.FakeSlack(page_size=50)
        fake.post(_A)
        fake.post(_reply(1), thread_ts=_A)
        fake.post(_reply(2), thread_ts=_A)

        async with fake.create_client() as client:
            source = _discovering(
                client,
                slack.SlackState(after=_A),
                seeds={_A: _reply(1)},
            )
            async with contextlib.aclosing(source), asyncio.timeout(2):
                started = await anext(source)
                announced = await anext(source)

        assert started.state.threads == {_A: _reply(1)}
        assert started.state.unchecked == [_A]
        assert [
            (event.since, event.latest_reply)
            for event in announced.events
            if isinstance(event, slack.ThreadActive)
        ] == [(_reply(1), _reply(2))]
        assert not announced.state.unchecked
        assert _calls(fake, 'conversations.replies') == 0  # on the page

    async def test__records_new_messages_read_beyond_the_page(self) -> None:
        fake = _fake_slack.FakeSlack(page_size=2)
        fake.post(_A)

        async with fake.create_client() as client:
            source = _discovering(
                client,
                slack.SlackState(after=_A, threads={_A: _A}),
            )
            async with contextlib.aclosing(source), asyncio.timeout(2):
                await anext(source)
                fake.post(_B)
                fake.post(_reply(1), thread_ts=_B)
                for ts in [_C, '1785600004.000000', '1785600005.000000']:
                    fake.post(ts)
                update = await anext(source)

        assert [(event.type, event.id) for event in update.events] == [
            *(
                ('slack.message_posted', ts)
                for ts in [_B, _C, '1785600004.000000', '1785600005.000000']
            ),
            ('slack.thread_active', f'{_B}/{_reply(1)}'),
        ]
        assert update.state.threads[_B] == _reply(1)
        assert update.state.threads[_C] == _C
        # The page held only the newest two, so the rest came from further back.
        assert any(
            request.url.path.endswith('conversations.history')
            and 'oldest' in request.url.params
            for request in fake.requests
        )

    @pytest.mark.parametrize(
        'is_first_page_empty',
        [False, True],
        ids=['first-page', 'past-an-empty-first-page'],
    )
    async def test__checks_a_seed_off_the_page_once(
        self,
        is_first_page_empty: bool,
    ) -> None:
        fake = _fake_slack.FakeSlack(page_size=2)
        fake.post(_A)
        fake.post(_reply(1), thread_ts=_A)
        fake.post(_reply(2), thread_ts=_A)
        for ts in [_B, _C, '1785600004.000000']:
            fake.post(ts)
        pages = 0

        def handle(request: httpx.Request) -> httpx.Response:
            nonlocal pages
            is_page = (
                request.url.path.endswith('conversations.history')
                and 'oldest' not in request.url.params
            )
            pages += is_page
            # Slack can return an empty page while more remain, which shows
            # neither way whether the seed is on the page.
            return (
                httpx.Response(200, json={'ok': True, 'messages': [], 'has_more': True})
                if is_first_page_empty and is_page and pages == 1
                else fake._handle(request)  # pylint: disable=protected-access
            )

        async with slack.SlackClient(
            'xoxb-test',
            transport=httpx.MockTransport(handle),
        ) as client:
            source = _discovering(
                client,
                slack.SlackState(after='1785600004.000000'),
                seeds={_A: _reply(1)},
            )
            async with contextlib.aclosing(source), asyncio.timeout(2):
                await anext(source)
                announced = await anext(source)
                fake.post(_reply(3), thread_ts=_A)
                later = await _poll_for(source, 0.2)

        assert [
            (event.thread_ts, event.since, event.latest_reply)
            for event in announced.events
            if isinstance(event, slack.ThreadActive)
        ] == [(_A, _reply(1), _reply(2))]
        # Without a doorbell, a thread off the page isn't discovered.
        assert not later
        assert _calls(fake, 'conversations.replies') == 1

    async def test__a_source_that_doesnt_discover_drops_its_records(self) -> None:
        fake = _fake_slack.FakeSlack(page_size=50)
        fake.post(_A)
        fake.post(_reply(1), thread_ts=_A)

        async with fake.create_client() as client:
            source = slack.watch(
                client,
                _CONVERSATION,
                state=slack.SlackState(after=_A, threads={_A: _A}),
                poll_interval=_POLL,
            )
            async with contextlib.aclosing(source), asyncio.timeout(2):
                started = await anext(source)
                later = await _poll_for(source, 0.2)

        assert started.state == slack.SlackState(after=_A)
        assert not later

    async def test__is_only_for_a_top_level(self) -> None:
        async with _fake_slack.FakeSlack().create_client() as client:
            source = _discovering(client, None, thread_ts=_A)
            async with contextlib.aclosing(source):
                with pytest.raises(ValueError, match='top-level'):
                    await anext(source)
