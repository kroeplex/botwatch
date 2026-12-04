"""The Slack source's edits: RFC 0019, by polling."""

import asyncio
import contextlib
import pytest
from . import _fake_slack
from .test_slack_watch import _count_calls
from .test_slack_watch import _poll_for
from .test_slack_watch import _ts_ago
from botwatch import slack
from botwatch.slack import _api
from botwatch.slack import _ts
from datetime import timedelta

_CONVERSATION = _fake_slack.CONVERSATION

_NO_WAIT = timedelta(0)

_FAST = timedelta(seconds=0.05)
"""An active poll interval the tests can see many polls of."""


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

    async def test__keeps_a_message_until_a_page_from_after_its_window(self) -> None:
        fake = _fake_slack.FakeSlack(page_size=50)
        message = fake.post(_ts_ago(60.8)).ts  # its window and margin end in 0.2s
        edited_ts = f'{_ts.ts_to_datetime(message).timestamp() + 0.5:017.6f}'

        async with fake.create_client() as client:
            await client.fetch_recent_history(_CONVERSATION, max_age=_NO_WAIT)
            fake.edit(message, edited_ts=edited_ts)
            await asyncio.sleep(0.5)
            source = slack.watch(
                client,
                _CONVERSATION,
                state=slack.SlackState(after=message, reported={message: None}),
                poll_interval=timedelta(seconds=1.6),  # reuses a page 0.8s old
                edit_window=timedelta(seconds=1),
            )
            async with contextlib.aclosing(source), asyncio.timeout(4):
                await anext(source)
                # The first poll reuses the page from before the edit, and the
                # next reads a fresh one.
                update = await anext(source)

        assert [event.id for event in update.events] == [f'{message}@{edited_ts}']
        assert not update.state.reported

    async def test__a_thread_keeps_a_message_until_it_reads_its_replies(
        self,
    ) -> None:
        fake = _fake_slack.FakeSlack(page_size=50)
        parent = fake.post(_ts_ago(120)).ts
        reply = fake.post(_ts_ago(60.6), thread_ts=parent).ts  # lapses in 0.4s
        edited_ts = f'{_ts.ts_to_datetime(reply).timestamp() + 0.5:017.6f}'

        async with fake.create_client() as client:
            source = slack.watch(
                client,
                _CONVERSATION,
                state=slack.SlackState(after=reply, reported={reply: None}),
                thread_ts=parent,
                poll_interval=timedelta(seconds=1),
                active_poll_interval=timedelta(seconds=0.1),
                edit_window=timedelta(seconds=1),
            )
            async with contextlib.aclosing(source), asyncio.timeout(4):
                await anext(source)
                pending = asyncio.ensure_future(anext(source))
                while _count_calls(fake, 'conversations.replies') < 1:
                    await asyncio.sleep(0.01)
                fake.edit(reply, edited_ts=edited_ts, thread_ts=parent)
                # Polls skip their replies call until the safety net is due.
                update = await pending

        assert [event.id for event in update.events] == [f'{reply}@{edited_ts}']
        assert _count_calls(fake, 'conversations.replies') == 2
