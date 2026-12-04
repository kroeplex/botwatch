# pylint: disable=protected-access

import asyncio
import botwatch
import contextlib
import httpx
import itertools
import pytest
import time
from . import _fake_slack
from botwatch import slack
from botwatch.slack import _api
from botwatch.slack import _ts
from botwatch.slack import _watch
from datetime import datetime
from datetime import timedelta
from datetime import timezone

_CONVERSATION = _fake_slack.CONVERSATION

_NO_WAIT = timedelta(0)


_POSTED_AT = datetime(2026, 8, 1, 16, 0, tzinfo=timezone.utc)
"""When ``ts`` 1785600000 was posted."""


def _apply(
    state: slack.SlackState,
    messages: list[_api.Message],
    *,
    edit_window: timedelta = slack.DEFAULT_EDIT_WINDOW,
    fetched_at: datetime = _POSTED_AT + timedelta(minutes=1),
) -> botwatch.Update[slack.SlackState, slack.SlackEvent]:
    return _watch._apply_poll(
        state,
        messages,
        conversation=_CONVERSATION,
        edit_window=edit_window,
        fetched_at=fetched_at,
    )


def _edited(ts: str, edited_ts: str, text: str = 'fixed') -> _api.Message:
    return _api.Message(ts=ts, text=text, edited=_api.Edited(ts=edited_ts))


class Test_apply_poll:
    def test__reports_new_messages_oldest_first(self) -> None:
        state = slack.SlackState(after='1785600001.000000')
        messages = [
            _api.Message(ts='1785600003.000000', user='U1', text='third'),
            _api.Message(ts='1785600001.000000', text='already reported'),
            _api.Message(ts='1785600002.000000', bot_id='B1', username='Bot'),
        ]

        update = _apply(state, messages)

        assert update.events == (
            slack.MessagePosted(
                id='1785600002.000000',
                time=_ts.ts_to_datetime('1785600002.000000'),
                conversation=_CONVERSATION,
                ts='1785600002.000000',
                thread_ts=None,
                user=None,
                bot_id='B1',
                username='Bot',
                subtype=None,
                text='',
            ),
            slack.MessagePosted(
                id='1785600003.000000',
                time=_ts.ts_to_datetime('1785600003.000000'),
                conversation=_CONVERSATION,
                ts='1785600003.000000',
                thread_ts=None,
                user='U1',
                bot_id=None,
                username=None,
                subtype=None,
                text='third',
            ),
        )
        assert update.state == slack.SlackState(
            after='1785600003.000000',
            reported={'1785600002.000000': None, '1785600003.000000': None},
        )

    def test__without_new_messages_keeps_the_state(self) -> None:
        state = slack.SlackState(after='1785600001.000000')

        update = _apply(state, [])

        assert not update.events
        assert update.state == state

    def test__reports_edits_after_posts_oldest_edit_first(self) -> None:
        state = slack.SlackState(
            after='1785600002.000000',
            reported={'1785600001.000000': None, '1785600002.000000': None},
        )
        messages = [
            _edited('1785600001.000000', '1785600009.000000', text='first, fixed'),
            _edited('1785600002.000000', '1785600005.000000', text='second, fixed'),
            _api.Message(ts='1785600003.000000', text='new'),
        ]

        update = _apply(state, messages)

        assert update.events == (
            slack.MessagePosted(
                id='1785600003.000000',
                time=_ts.ts_to_datetime('1785600003.000000'),
                conversation=_CONVERSATION,
                ts='1785600003.000000',
                thread_ts=None,
                user=None,
                bot_id=None,
                username=None,
                subtype=None,
                text='new',
            ),
            slack.MessageEdited(
                id='1785600002.000000@1785600005.000000',
                time=_ts.ts_to_datetime('1785600005.000000'),
                conversation=_CONVERSATION,
                ts='1785600002.000000',
                thread_ts=None,
                user=None,
                bot_id=None,
                username=None,
                subtype=None,
                text='second, fixed',
                edited_ts='1785600005.000000',
            ),
            slack.MessageEdited(
                id='1785600001.000000@1785600009.000000',
                time=_ts.ts_to_datetime('1785600009.000000'),
                conversation=_CONVERSATION,
                ts='1785600001.000000',
                thread_ts=None,
                user=None,
                bot_id=None,
                username=None,
                subtype=None,
                text='first, fixed',
                edited_ts='1785600009.000000',
            ),
        )
        assert update.state.reported == {
            '1785600001.000000': '1785600009.000000',
            '1785600002.000000': '1785600005.000000',
            '1785600003.000000': None,
        }

    def test__reports_an_edit_once(self) -> None:
        state = slack.SlackState(
            after='1785600001.000000',
            reported={'1785600001.000000': None},
        )
        message = _edited('1785600001.000000', '1785600002.000000')

        first = _apply(state, [message])
        second = _apply(first.state, [message])

        assert [event.id for event in first.events] == [
            '1785600001.000000@1785600002.000000',
        ]
        assert not second.events
        assert second.state == first.state

    def test__an_edit_before_its_post_is_in_the_post(self) -> None:
        state = slack.SlackState(after='1785600001.000000')
        message = _edited('1785600002.000000', '1785600003.000000')

        update = _apply(state, [message])

        assert [(event.type, event.text) for event in update.events] == [
            ('slack.message_posted', 'fixed'),
        ]
        assert update.state.reported == {'1785600002.000000': '1785600003.000000'}

    def test__folds_a_message_read_twice_into_its_newest_edit(self) -> None:
        state = slack.SlackState(
            after='1785600001.000000',
            reported={'1785600001.000000': None},
        )
        messages = [
            _edited('1785600001.000000', '1785600003.000000', text='newer'),
            _edited('1785600001.000000', '1785600002.000000', text='older'),
        ]

        update = _apply(state, messages)

        assert [event.text for event in update.events] == ['newer']

    @pytest.mark.parametrize(
        'message',
        [
            pytest.param(
                _api.Message(ts='1785600001.000000', text='with an unfurl'),
                id='unfurl',
            ),
            pytest.param(
                _edited('1785600001.000000', '1785600001.000500'),
                id='stale-read',
            ),
        ],
    )
    def test__reports_no_edit_where_edited_hasnt_moved_on(
        self,
        message: _api.Message,
    ) -> None:
        state = slack.SlackState(
            after='1785600001.000000',
            reported={'1785600001.000000': '1785600001.000500'},
        )

        update = _apply(state, [message])

        assert not update.events
        assert update.state == state

    def test__records_but_doesnt_report_an_edit_outside_its_window(self) -> None:
        state = slack.SlackState(
            after='1785600001.000000',
            reported={'1785600001.000000': None},
        )
        late = _ts.ts_to_datetime('1785600001.000000') + timedelta(
            minutes=15, seconds=1
        )
        message = _edited('1785600001.000000', f'{late.timestamp():.6f}')

        update = _apply(state, [message], fetched_at=late)

        assert not update.events
        assert update.state.reported == {'1785600001.000000': message.edited_ts}

    def test__ignores_messages_it_hasnt_reported(self) -> None:
        state = slack.SlackState(after='1785600002.000000')

        update = _apply(state, [_edited('1785600001.000000', '1785600003.000000')])

        assert not update.events
        assert update.state == state

    @pytest.mark.parametrize(
        ('edit_window', 'since_window', 'kept'),
        [
            pytest.param(timedelta(minutes=15), timedelta(minutes=1), True, id='kept'),
            pytest.param(
                timedelta(minutes=15),
                timedelta(minutes=1, seconds=1),
                False,
                id='dropped',
            ),
            pytest.param(timedelta(0), -timedelta(minutes=1), False, id='off'),
        ],
    )
    def test__keeps_a_message_a_minute_past_its_window(
        self,
        edit_window: timedelta,
        since_window: timedelta,
        kept: bool,
    ) -> None:
        state = slack.SlackState(after='1785600000.000000')
        fetched_at = _POSTED_AT + timedelta(seconds=1) + edit_window + since_window

        update = _apply(
            state,
            [_api.Message(ts='1785600001.000000')],
            edit_window=edit_window,
            fetched_at=fetched_at,
        )

        assert [event.ts for event in update.events] == ['1785600001.000000']
        assert bool(update.state.reported) is kept


async def _poll_for(
    sources: dict[str, botwatch.Source[slack.SlackState, slack.SlackEvent]],
    seconds: float,
) -> list[slack.SlackEvent]:
    """Runs ``sources`` together for ``seconds`` and returns their events."""
    events: list[slack.SlackEvent] = []
    updates = botwatch.select(
        sources,
        quiet_timeout=timedelta(seconds=seconds),
        linger=timedelta(seconds=seconds),
    )
    async with contextlib.aclosing(updates):
        async for _key, task in updates:
            events.extend((await task).events)
    return events


def _count_calls(fake: _fake_slack.FakeSlack, method: str) -> int:
    return sum(request.url.path.endswith(method) for request in fake.requests)


def _ts_ago(seconds: float) -> str:
    """The ``ts`` of a message posted ``seconds`` ago."""
    return f'{time.time() - seconds:017.6f}'


_FAST = timedelta(seconds=0.05)
"""An active poll interval the tests can see many polls of."""

_FAST_POLLS = range(2, 10)
"""How many polls the tests see at :data:`_FAST`, in :data:`_POLL_TIME`; a
quiet source makes only its first."""

_POLL_TIME = 0.3


def _watch_adaptively(
    client: _api.SlackClient,
    *,
    after: str,
    thread_ts: str | None = None,
) -> botwatch.Source[slack.SlackState, slack.SlackEvent]:
    """A source that polls every :data:`_FAST` while active, and too rarely
    to poll twice in a test while quiet."""
    return slack.watch(
        client,
        _CONVERSATION,
        state=slack.SlackState(after=after),
        thread_ts=thread_ts,
        poll_interval=timedelta(minutes=1),
        active_poll_interval=_FAST,
        active_window=timedelta(minutes=10),
    )


_NOW = datetime(2026, 8, 1, 16, 0, tzinfo=timezone.utc)
"""When ``ts`` 1785600000 was posted."""


@pytest.mark.parametrize(
    ('newest', 'poll_interval', 'active_window', 'interval'),
    [
        pytest.param('1785599995.000000', 30, timedelta(minutes=10), 10, id='active'),
        pytest.param('1785599000.000000', 30, timedelta(minutes=10), 30, id='quiet'),
        pytest.param('1785600003.000000', 30, timedelta(minutes=10), 10, id='ahead'),
        pytest.param('1785600003.000000', 30, timedelta(0), 30, id='off'),
        pytest.param(
            '1785599995.000000', 5, timedelta(minutes=10), 5, id='never-slower'
        ),
    ],
)
def test_choose_poll_interval(
    newest: str,
    poll_interval: int,
    active_window: timedelta,
    interval: int,
) -> None:
    assert _watch._choose_poll_interval(
        newest,
        now=_NOW,
        poll_interval=timedelta(seconds=poll_interval),
        active_poll_interval=timedelta(seconds=10),
        active_window=active_window,
    ) == timedelta(seconds=interval)


_RECENT = _api.RecentHistory(
    messages=(
        _api.Message(ts='1785600001.000000', latest_reply='1785600009.000000'),
        _api.Message(ts='1785600002.000000'),
    ),
    is_complete=False,
)


@pytest.mark.parametrize(
    ('recent', 'thread_ts', 'is_in_view'),
    [
        pytest.param(_RECENT, None, True, id='top-level'),
        pytest.param(_RECENT, '1785600001.000000', True, id='thread-in-the-page'),
        pytest.param(_RECENT, '1785600000.000000', False, id='thread-older'),
        pytest.param(_watch._OUT_OF_VIEW, '1785600000.000000', True, id='empty-page'),
    ],
)
def test_is_in_view(
    recent: _api.RecentHistory,
    thread_ts: str | None,
    is_in_view: bool,
) -> None:
    assert _watch._is_in_view(recent, thread_ts) is is_in_view


@pytest.mark.parametrize(
    ('is_in_view', 'newest'),
    [
        pytest.param(True, '1785600009.000000', id='in-view'),
        pytest.param(False, '1785600005.000000', id='out-of-view'),
    ],
)
def test_find_newest_ts(is_in_view: bool, newest: str) -> None:
    assert (
        _watch._find_newest_ts(
            _RECENT, is_in_view=is_in_view, after='1785600005.000000'
        )
        == newest
    )


class Test_watch:
    async def test__starts_after_the_newest_message(self) -> None:
        fake = _fake_slack.FakeSlack()
        fake.post('1785600001.000000')
        fake.post('1785600002.000000')

        async with fake.create_client() as client:
            source = slack.watch(client, _CONVERSATION, state=None)
            async with contextlib.aclosing(source):
                checkpoint = await anext(source)

        assert not checkpoint.events
        assert checkpoint.state == slack.SlackState(after='1785600002.000000')

    async def test__starts_after_the_newest_reply(self) -> None:
        fake = _fake_slack.FakeSlack()
        fake.post('1785600001.000000')
        fake.post('1785600002.000000', thread_ts='1785600001.000000')
        fake.post('1785600003.000000')

        async with fake.create_client() as client:
            source = slack.watch(
                client,
                _CONVERSATION,
                state=None,
                thread_ts='1785600001.000000',
            )
            async with contextlib.aclosing(source):
                checkpoint = await anext(source)

        assert checkpoint.state == slack.SlackState(after='1785600002.000000')

    async def test__starts_a_thread_without_replies_after_its_parent(self) -> None:
        fake = _fake_slack.FakeSlack()
        fake.post('1785600001.000000')
        fake.post('1785600002.000000')

        async with fake.create_client() as client:
            source = slack.watch(
                client,
                _CONVERSATION,
                state=None,
                thread_ts='1785600001.000000',
            )
            async with contextlib.aclosing(source):
                checkpoint = await anext(source)

        assert checkpoint.state == slack.SlackState(after='1785600001.000000')

    async def test__starts_an_empty_conversation_at_the_beginning(self) -> None:
        fake = _fake_slack.FakeSlack()

        async with fake.create_client() as client:
            source = slack.watch(client, _CONVERSATION, state=None)
            async with contextlib.aclosing(source):
                checkpoint = await anext(source)

        assert checkpoint.state == slack.SlackState(after=_ts.EPOCH)

    async def test__starts_after_the_newest_message_past_an_empty_page(self) -> None:
        def handle(request: httpx.Request) -> httpx.Response:
            is_first_page = 'cursor' not in request.url.params
            return httpx.Response(
                200,
                json={
                    'ok': True,
                    'messages': (
                        [] if is_first_page else [{'ts': '1785600002.000000'}]
                    ),
                    'has_more': is_first_page,
                    'response_metadata': {
                        'next_cursor': 'next' if is_first_page else '',
                    },
                },
            )

        transport = httpx.MockTransport(handle)
        async with slack.SlackClient('xoxb-test', transport=transport) as client:
            source = slack.watch(client, _CONVERSATION, state=None)
            async with contextlib.aclosing(source):
                checkpoint = await anext(source)

        assert checkpoint.state == slack.SlackState(after='1785600002.000000')

    async def test__resumes_from_the_state(self) -> None:
        fake = _fake_slack.FakeSlack()
        for ts in ['1785600001.000000', '1785600002.000000', '1785600003.000000']:
            fake.post(ts)
        state = slack.SlackState(after='1785600001.000000')

        async with fake.create_client() as client:
            source = slack.watch(
                client,
                _CONVERSATION,
                state=state,
                poll_interval=_NO_WAIT,
            )
            async with contextlib.aclosing(source):
                checkpoint = await anext(source)
                update = await anext(source)

        assert checkpoint.state == state
        assert [event.ts for event in update.events] == [
            '1785600002.000000',
            '1785600003.000000',
        ]
        assert update.state.after == '1785600003.000000'

    async def test__yields_only_polls_that_find_messages(self) -> None:
        fake = _fake_slack.FakeSlack()
        state = slack.SlackState(after='1785600001.000000')

        async with fake.create_client() as client:
            source = slack.watch(
                client,
                _CONVERSATION,
                state=state,
                poll_interval=_NO_WAIT,
            )
            async with contextlib.aclosing(source):
                await anext(source)
                pending = asyncio.ensure_future(anext(source))
                while len(fake.requests) < 3:
                    await asyncio.sleep(0)
                fake.post('1785600002.000000', text='late')
                update = await pending

        assert [event.text for event in update.events] == ['late']

    async def test__watches_one_thread_across_pages(self) -> None:
        fake = _fake_slack.FakeSlack()
        fake.post('1785600001.000000', text='parent')
        for second, text in [(2, 'old'), (3, 'new 1'), (4, 'new 2'), (5, 'new 3')]:
            fake.post(
                f'178560000{second}.000000',
                thread_ts='1785600001.000000',
                text=text,
            )
        fake.post('1785600006.000000', text='elsewhere')
        state = slack.SlackState(after='1785600002.000000')

        async with fake.create_client() as client:
            source = slack.watch(
                client,
                _CONVERSATION,
                state=state,
                thread_ts='1785600001.000000',
                poll_interval=_NO_WAIT,
            )
            async with contextlib.aclosing(source):
                await anext(source)
                update = await anext(source)

        assert [(event.text, event.thread_ts) for event in update.events] == [
            ('new 1', '1785600001.000000'),
            ('new 2', '1785600001.000000'),
            ('new 3', '1785600001.000000'),
        ]
        assert sum('cursor' in request.url.params for request in fake.requests) == 1

    async def test__idle_threads_make_no_calls_of_their_own(self) -> None:
        fake = _fake_slack.FakeSlack(page_size=50)
        parents = ['1785600001.000000', '1785600002.000000', '1785600003.000000']
        for number, parent in enumerate(parents):
            fake.post(parent)
            fake.post(f'178560001{number}.000000', thread_ts=parent)

        async with fake.create_client() as client:
            sources = {
                parent: slack.watch(
                    client,
                    _CONVERSATION,
                    state=slack.SlackState(after=f'178560001{number}.000000'),
                    thread_ts=parent,
                    poll_interval=timedelta(seconds=0.05),
                )
                for number, parent in enumerate(parents)
            }
            events = await _poll_for(sources, 0.3)

        assert not events
        assert _count_calls(fake, 'conversations.replies') == 0
        # About one shared call per polling round, not one per source per round.
        assert _count_calls(fake, 'conversations.history') <= 9

    async def test__a_thread_with_a_new_reply_fetches_it(self) -> None:
        fake = _fake_slack.FakeSlack(page_size=50)
        fake.post('1785600001.000000')
        fake.post('1785600002.000000', thread_ts='1785600001.000000', text='new')

        async with fake.create_client() as client:
            source = slack.watch(
                client,
                _CONVERSATION,
                state=slack.SlackState(after='1785600001.000000'),
                thread_ts='1785600001.000000',
                poll_interval=_NO_WAIT,
            )
            async with contextlib.aclosing(source):
                await anext(source)
                update = await anext(source)

        assert [event.text for event in update.events] == ['new']

    async def test__a_stale_page_only_delays_a_reply(self) -> None:
        fake = _fake_slack.FakeSlack(page_size=50)
        fake.post('1785600001.000000')
        poll_interval = timedelta(seconds=0.4)

        async with fake.create_client() as client:
            await client.fetch_recent_history(_CONVERSATION, max_age=_NO_WAIT)
            fake.post('1785600002.000000', thread_ts='1785600001.000000', text='new')
            source = slack.watch(
                client,
                _CONVERSATION,
                state=slack.SlackState(after='1785600001.000000'),
                thread_ts='1785600001.000000',
                poll_interval=poll_interval,
            )
            async with contextlib.aclosing(source):
                await anext(source)
                started = asyncio.get_running_loop().time()
                update = await anext(source)
                waited = asyncio.get_running_loop().time() - started

        # The first poll found nothing in the still-fresh page, without a call.
        assert waited >= poll_interval.total_seconds()
        assert [event.text for event in update.events] == ['new']
        assert _count_calls(fake, 'conversations.replies') == 1

    async def test__a_thread_out_of_view_polls_on_its_own(self) -> None:
        fake = _fake_slack.FakeSlack(page_size=2)
        fake.post('1785600001.000000')  # the parent, older than the page
        fake.post('1785600002.000000', thread_ts='1785600001.000000', text='new')
        for second in [3, 4, 5]:
            fake.post(f'178560000{second}.000000')

        async with fake.create_client() as client:
            source = slack.watch(
                client,
                _CONVERSATION,
                state=slack.SlackState(after='1785600001.000000'),
                thread_ts='1785600001.000000',
                poll_interval=_NO_WAIT,
            )
            async with contextlib.aclosing(source):
                await anext(source)
                update = await anext(source)

        assert [event.text for event in update.events] == ['new']

    async def test__the_top_level_reads_the_shared_history(self) -> None:
        fake = _fake_slack.FakeSlack(page_size=50)
        for second in [1, 2, 3]:
            fake.post(f'178560000{second}.000000')

        async with fake.create_client() as client:
            source = slack.watch(
                client,
                _CONVERSATION,
                state=slack.SlackState(after='1785600001.000000'),
                poll_interval=_NO_WAIT,
            )
            async with contextlib.aclosing(source):
                await anext(source)
                update = await anext(source)

        assert [event.ts for event in update.events] == [
            '1785600002.000000',
            '1785600003.000000',
        ]
        assert not any('oldest' in request.url.params for request in fake.requests)

    async def test__the_top_level_reads_further_back_when_it_must(self) -> None:
        fake = _fake_slack.FakeSlack(page_size=2)
        for second in [1, 2, 3, 4]:
            fake.post(f'178560000{second}.000000')

        async with fake.create_client() as client:
            source = slack.watch(
                client,
                _CONVERSATION,
                state=slack.SlackState(after='1785600001.000000'),
                poll_interval=_NO_WAIT,
            )
            async with contextlib.aclosing(source):
                await anext(source)
                update = await anext(source)

        assert [event.ts for event in update.events] == [
            '1785600002.000000',
            '1785600003.000000',
            '1785600004.000000',
        ]

    @pytest.mark.parametrize(
        ('age', 'polls'),
        [
            pytest.param(5, _FAST_POLLS, id='active'),
            pytest.param(3600, range(1, 2), id='quiet'),
        ],
    )
    async def test__polls_faster_while_the_conversation_is_active(
        self,
        age: float,
        polls: range,
    ) -> None:
        fake = _fake_slack.FakeSlack(page_size=50)
        parent = fake.post(_ts_ago(7200)).ts
        fake.post(_ts_ago(age), thread_ts=parent)  # a reply makes it active too

        async with fake.create_client() as client:
            await _poll_for(
                {'source': _watch_adaptively(client, after=parent)},
                _POLL_TIME,
            )

        assert _count_calls(fake, 'conversations.history') in polls

    async def test__sources_in_view_share_each_history_call_while_active(
        self,
    ) -> None:
        fake = _fake_slack.FakeSlack(page_size=50)
        parent = fake.post(_ts_ago(7200)).ts
        reply = fake.post(_ts_ago(5), thread_ts=parent).ts

        async with fake.create_client() as client:
            sources = {
                'top': _watch_adaptively(client, after=parent),
                'thread': _watch_adaptively(client, after=reply, thread_ts=parent),
            }
            await _poll_for(sources, _POLL_TIME)

        # About one call per round between them, not one per source.
        assert _count_calls(fake, 'conversations.history') in _FAST_POLLS
        assert _count_calls(fake, 'conversations.replies') == 0

    @pytest.mark.parametrize(
        ('age', 'polls'),
        [
            pytest.param(5, _FAST_POLLS, id='active'),
            pytest.param(3600, range(1, 2), id='quiet'),
        ],
    )
    async def test__a_thread_out_of_view_is_active_only_by_its_own_replies(
        self,
        age: float,
        polls: range,
    ) -> None:
        fake = _fake_slack.FakeSlack(page_size=2)
        parent = fake.post(_ts_ago(7200)).ts
        reply = fake.post(_ts_ago(age), thread_ts=parent).ts
        for seconds in [3, 2, 1]:
            fake.post(_ts_ago(seconds))  # an active top level, hiding the parent

        async with fake.create_client() as client:
            await _poll_for(
                {'source': _watch_adaptively(client, after=reply, thread_ts=parent)},
                _POLL_TIME,
            )

        assert _count_calls(fake, 'conversations.replies') in polls
        # Once it has found its parent out of view, it stops reading the page.
        assert _count_calls(fake, 'conversations.history') == 1

    async def test__an_empty_page_leaves_a_thread_in_view(self) -> None:
        fake = _fake_slack.FakeSlack(page_size=50)
        fake.post('1785600001.000000')
        fake.post('1785600002.000000', thread_ts='1785600001.000000')
        empty_pages = [{'ok': True, 'messages': [], 'has_more': True}]

        def handle(request: httpx.Request) -> httpx.Response:
            is_history = request.url.path.endswith('conversations.history')
            return (
                httpx.Response(200, json=empty_pages.pop())
                if is_history and empty_pages
                else fake._handle(request)
            )

        transport = httpx.MockTransport(handle)
        async with slack.SlackClient('xoxb-test', transport=transport) as client:
            source = slack.watch(
                client,
                _CONVERSATION,
                state=slack.SlackState(after='1785600002.000000'),
                thread_ts='1785600001.000000',
                poll_interval=timedelta(seconds=0.05),
            )
            await _poll_for({'source': source}, _POLL_TIME)

        # Only the poll that met the empty page needed a call of its own.
        assert _count_calls(fake, 'conversations.replies') == 1
        assert _count_calls(fake, 'conversations.history') > 1

    async def test__counts_its_poll_interval_from_when_a_poll_finished(self) -> None:
        fake = _fake_slack.FakeSlack(page_size=50)
        fake.post('1785600001.000000')
        answered: list[float] = []

        async def handle(request: httpx.Request) -> httpx.Response:
            await asyncio.sleep(0.15)  # a slow call
            answered.append(asyncio.get_running_loop().time())
            return fake._handle(request)

        transport = httpx.MockTransport(handle)
        async with slack.SlackClient('xoxb-test', transport=transport) as client:
            source = slack.watch(
                client,
                _CONVERSATION,
                state=slack.SlackState(after='1785600001.000000'),
                poll_interval=timedelta(seconds=0.2),
                active_poll_interval=timedelta(seconds=0.2),
            )
            await _poll_for({'source': source}, 1.2)

        gaps = [later - earlier for earlier, later in itertools.pairwise(answered)]
        assert len(gaps) >= 2
        assert min(gaps) >= 0.3  # the call's 0.15s, then the interval's 0.2s


class Test_watch__edits:
    @pytest.mark.parametrize('is_thread', [False, True], ids=['top-level', 'thread'])
    async def test__reports_an_edit_once(self, is_thread: bool) -> None:
        fake = _fake_slack.FakeSlack(page_size=50)
        parent = fake.post(_ts_ago(60)).ts
        thread_ts = parent if is_thread else None
        message = fake.post(_ts_ago(5), thread_ts=thread_ts, text='tpyo').ts

        async with fake.create_client() as client:
            source = slack.watch(
                client,
                _CONVERSATION,
                state=slack.SlackState(after=parent),
                thread_ts=thread_ts,
                poll_interval=timedelta(seconds=0.02),
            )
            async with contextlib.aclosing(source), asyncio.timeout(2):
                await anext(source)
                posted = await anext(source)
                edited_ts = _ts_ago(0)
                fake.edit(message, edited_ts=edited_ts, thread_ts=thread_ts)
                edited = await anext(source)
                later = await _poll_for({'source': source}, 0.2)

        assert [(event.type, event.text) for event in posted.events] == [
            ('slack.message_posted', 'tpyo'),
        ]
        assert edited.events == (
            slack.MessageEdited(
                id=f'{message}@{edited_ts}',
                time=_ts.ts_to_datetime(edited_ts),
                conversation=_CONVERSATION,
                ts=message,
                thread_ts=thread_ts,
                user='U0456ABC',
                bot_id=None,
                username=None,
                subtype=None,
                text=f'edited at {edited_ts}',
                edited_ts=edited_ts,
            ),
        )
        assert edited.state.reported == {message: edited_ts}
        assert not later

    @pytest.mark.parametrize(
        ('edited', 'edit_window'),
        [
            pytest.param(False, slack.DEFAULT_EDIT_WINDOW, id='unfurl'),
            pytest.param(True, timedelta(seconds=2), id='outside-the-window'),
        ],
    )
    async def test__reports_nothing_for(
        self,
        edited: bool,
        edit_window: timedelta,
    ) -> None:
        fake = _fake_slack.FakeSlack(page_size=50)
        parent = fake.post(_ts_ago(60)).ts
        fake.post(_ts_ago(5))

        async with fake.create_client() as client:
            source = slack.watch(
                client,
                _CONVERSATION,
                state=slack.SlackState(after=parent),
                poll_interval=timedelta(seconds=0.02),
                edit_window=edit_window,
            )
            async with contextlib.aclosing(source), asyncio.timeout(2):
                await anext(source)
                await anext(source)
                fake.history[-1] = fake.history[-1].model_copy(
                    update={
                        'text': 'with an unfurl',
                        'edited': _api.Edited(ts=_ts_ago(0)) if edited else None,
                    },
                )
                later = await _poll_for({'source': source}, 0.2)

        assert not later

    async def test__a_thread_checks_its_reported_replies_once_per_poll_interval(
        self,
    ) -> None:
        fake = _fake_slack.FakeSlack(page_size=50)
        parent = fake.post(_ts_ago(60)).ts
        reply = fake.post(_ts_ago(5), thread_ts=parent).ts

        async with fake.create_client() as client:
            source = slack.watch(
                client,
                _CONVERSATION,
                state=slack.SlackState(after=reply, reported={reply: None}),
                thread_ts=parent,
                poll_interval=timedelta(seconds=0.2),
                active_poll_interval=_FAST,
            )
            await _poll_for({'source': source}, 0.5)

        replies = [
            request
            for request in fake.requests
            if request.url.path.endswith('conversations.replies')
        ]
        # It polls every 0.05s while active, but reads its replies only every
        # 0.2s, from its oldest reported reply on.
        assert _count_calls(fake, 'conversations.history') >= 5
        assert len(replies) in range(2, 5)
        assert replies[0].url.params['oldest'] == reply
        assert replies[0].url.params['inclusive'] == 'true'

    async def test__drops_messages_too_old_to_edit_in_a_checkpoint(self) -> None:
        fake = _fake_slack.FakeSlack(page_size=50)
        message = fake.post(_ts_ago(90)).ts

        async with fake.create_client() as client:
            source = slack.watch(
                client,
                _CONVERSATION,
                state=slack.SlackState(after=message, reported={message: None}),
                poll_interval=_NO_WAIT,
                edit_window=timedelta(seconds=20),  # lapsed, with its minute's margin
            )
            async with contextlib.aclosing(source), asyncio.timeout(2):
                await anext(source)
                checkpoint = await anext(source)

        assert not checkpoint.events
        assert checkpoint.state == slack.SlackState(after=message)
