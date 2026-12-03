"""The Slack source: a conversation's top level, or one thread."""

import asyncio
import pydantic
from .. import _source
from . import _api
from . import _ts
from collections.abc import Sequence
from datetime import datetime
from datetime import timedelta
from datetime import timezone
from typing import Annotated
from typing import Literal

DEFAULT_POLL_INTERVAL = timedelta(seconds=30)

DEFAULT_ACTIVE_POLL_INTERVAL = timedelta(seconds=10)

DEFAULT_ACTIVE_WINDOW = timedelta(minutes=10)

type ConversationId = Annotated[
    str,
    pydantic.StringConstraints(pattern=r'^[A-Z0-9]+$'),
]
"""A conversation's ID, such as ``C0123456789``: a channel, private channel, DM
or group DM."""


class SlackState(pydantic.BaseModel):
    """How far a Slack source has got."""

    model_config = pydantic.ConfigDict(extra='forbid', frozen=True)

    type: Literal['slack'] = 'slack'

    after: _ts.SlackTs
    """The source reports only messages after this ``ts``."""

    def describe(self) -> str:
        """Where the source is up to, for people."""
        return (
            'from the beginning'
            if self.after == _ts.EPOCH
            else f'after {_ts.ts_to_datetime(self.after):%Y-%m-%d %H:%M:%S} UTC'
        )


class MessagePosted(_source.Event):
    """A message was posted to a conversation's top level, or to a thread."""

    type: Literal['slack.message_posted'] = 'slack.message_posted'

    conversation: ConversationId

    ts: _ts.SlackTs
    """The message's ``ts``, its ID within the conversation."""

    thread_ts: _ts.SlackTs | None
    """The thread's parent ``ts``, on a reply or on a parent with replies."""

    user: str | None
    """The author's user ID. An app's bot user has one too."""

    bot_id: str | None
    """The app integration that posted it, if an app did."""

    username: str | None
    """The display name an app set when posting with ``chat:write.customize``."""

    subtype: str | None
    """Slack's message subtype, such as ``thread_broadcast``. ``None`` on
    ordinary messages."""

    text: str


def _message_to_event(
    message: _api.Message,
    conversation: str,
) -> MessagePosted:
    return MessagePosted(
        id=message.ts,
        time=_ts.ts_to_datetime(message.ts),
        conversation=conversation,
        ts=message.ts,
        thread_ts=message.thread_ts,
        user=message.user,
        bot_id=message.bot_id,
        username=message.username,
        subtype=message.subtype,
        text=message.text,
    )


def _apply_poll(
    state: SlackState,
    messages: Sequence[_api.Message],
    *,
    conversation: str,
) -> _source.Update[SlackState, MessagePosted]:
    """Folds one poll's messages into the state: an event for each message after
    ``state.after``, oldest first, and the state after them."""
    new_messages = sorted(
        (message for message in messages if message.ts > state.after),
        key=lambda message: message.ts,
    )
    after = new_messages[-1].ts if new_messages else state.after
    return _source.Update(
        events=tuple(
            _message_to_event(message, conversation) for message in new_messages
        ),
        state=SlackState(after=after),
    )


def _find_latest_ts(
    recent: _api.RecentHistory,
    thread_ts: _ts.SlackTs | None,
) -> _ts.SlackTs | None:
    """The newest ``ts`` at the top level, or in a thread whose parent is in
    ``recent``, or ``None`` when ``recent`` can't tell.

    An empty conversation starts at the beginning. Slack can return an empty
    page while more remain, which tells nothing.
    """
    latest: _ts.SlackTs | None
    if thread_ts is not None:
        parent = recent.find(thread_ts)
        latest = parent.latest_ts if parent is not None else None
    elif recent.messages:
        latest = recent.messages[-1].ts
    elif recent.is_complete:
        latest = _ts.EPOCH
    else:
        latest = None
    return latest


async def _fetch_start_state(
    client: _api.SlackClient,
    conversation: str,
    *,
    thread_ts: _ts.SlackTs | None,
    max_age: timedelta,
) -> SlackState:
    """The state of a source that starts now: just after the newest message
    already there.

    Taking the position from Slack rather than from the local clock means clock
    skew can neither skip a message posted just after the start nor report one
    posted just before it.
    """
    recent = await client.fetch_recent_history(conversation, max_age=max_age)
    latest = _find_latest_ts(recent, thread_ts)
    if latest is None:
        latest = await (
            client.fetch_latest_ts(conversation)
            if thread_ts is None
            else client.fetch_latest_reply_ts(conversation, thread_ts)
        )
    return SlackState(after=latest)


async def _fetch_new_messages(
    client: _api.SlackClient,
    conversation: str,
    recent: _api.RecentHistory,
    *,
    thread_ts: _ts.SlackTs | None,
    after: _ts.SlackTs,
) -> list[_api.Message]:
    """The messages after ``after``, at the top level or in one thread.

    The conversation's ``recent`` history, shared with every other source on
    it, answers whenever it can. A thread whose parent there shows no reply
    after ``after`` has nothing new, and the top level is read straight from it
    when it reaches back far enough. Anything else takes a call of its own.
    """
    if thread_ts is None:
        if recent.covers(after):
            messages = [message for message in recent.messages if message.ts > after]
        else:
            messages = await client.fetch_history(conversation, oldest=after)
    else:
        parent = recent.find(thread_ts)
        if parent is not None and parent.latest_ts <= after:
            messages = []
        else:
            messages = await client.fetch_replies(conversation, thread_ts, oldest=after)
    return messages


_OUT_OF_VIEW = _api.RecentHistory(messages=(), is_complete=False)
"""What a thread reads in place of the shared history once a page has shown
its first message to be older than the page: nothing, so the thread calls
``conversations.replies`` on every poll. The message only ever scrolls further
out. A short page can still mislead it, which costs a replies call per poll
until the next run."""


def _is_in_view(recent: _api.RecentHistory, thread_ts: _ts.SlackTs | None) -> bool:
    """Whether ``recent`` leaves the top level, or a thread, in view of the
    shared history: unless it shows something, and the thread's first message
    is older than all of it."""
    return thread_ts is None or not recent.messages or recent.covers(thread_ts)


def _find_newest_ts(
    recent: _api.RecentHistory,
    *,
    is_in_view: bool,
    after: _ts.SlackTs,
) -> _ts.SlackTs:
    """The newest message a source can see without a call of its own: any
    message or reply in ``recent`` while it's in view of the shared history,
    and otherwise the source's own newest, ``after``."""
    shared = [message.latest_ts for message in recent.messages] if is_in_view else []
    return max([after, *shared])


def _choose_poll_interval(
    newest: _ts.SlackTs,
    *,
    now: datetime,
    poll_interval: timedelta,
    active_poll_interval: timedelta,
    active_window: timedelta,
) -> timedelta:
    """``active_poll_interval``, when it's the shorter, while ``newest`` is
    within ``active_window`` of ``now``, and ``poll_interval`` otherwise. A
    ``newest`` after ``now``, by clock skew, counts as just posted."""
    age = max(now - _ts.ts_to_datetime(newest), timedelta(0))
    return (
        min(poll_interval, active_poll_interval)
        if age < active_window
        else poll_interval
    )


async def watch(
    client: _api.SlackClient,
    conversation: str,
    *,
    state: SlackState | None,
    thread_ts: _ts.SlackTs | None = None,
    poll_interval: timedelta = DEFAULT_POLL_INTERVAL,
    active_poll_interval: timedelta = DEFAULT_ACTIVE_POLL_INTERVAL,
    active_window: timedelta = DEFAULT_ACTIVE_WINDOW,
) -> _source.Source[SlackState, MessagePosted]:
    """Watches a conversation's top level, or with ``thread_ts`` one thread,
    forever.

    Starts from ``state``, or when it's ``None`` from just after the newest
    message already there, and first yields that starting state as a
    checkpoint. Then it polls, and yields an update for each poll that finds
    new messages.

    It polls every ``active_poll_interval`` while the conversation is active,
    meaning that the newest message it can see without a call of its own was
    posted within ``active_window``, and every ``poll_interval`` otherwise. A
    thread whose first message has scrolled out of the conversation's shared
    history stops reading it, so each of its polls takes one call of its own,
    and it sees only its own replies.

    Example::

        async with slack.SlackClient(token) as client:
            source = slack.watch(client, 'C0123456789', state=None)
            async with contextlib.aclosing(source):
                async for update in source:
                    for event in update.events:
                        print(event.text)
    """
    current = (
        state
        if state is not None
        else await _fetch_start_state(
            client,
            conversation,
            thread_ts=thread_ts,
            max_age=poll_interval / 2,
        )
    )
    yield _source.Update(events=(), state=current)

    interval = poll_interval
    is_in_view = True
    while True:
        # The sources reading this page see the same activity, so they poll
        # in near step, and half an interval is enough for them to share each
        # history call.
        recent = (
            await client.fetch_recent_history(conversation, max_age=interval / 2)
            if is_in_view
            else _OUT_OF_VIEW
        )
        messages = await _fetch_new_messages(
            client,
            conversation,
            recent,
            thread_ts=thread_ts,
            after=current.after,
        )

        update = _apply_poll(current, messages, conversation=conversation)
        if update.events:
            yield update
        current = update.state

        is_in_view = is_in_view and _is_in_view(recent, thread_ts)
        interval = _choose_poll_interval(
            _find_newest_ts(recent, is_in_view=is_in_view, after=current.after),
            now=datetime.now(timezone.utc),
            poll_interval=poll_interval,
            active_poll_interval=active_poll_interval,
            active_window=active_window,
        )
        await asyncio.sleep(interval.total_seconds())
