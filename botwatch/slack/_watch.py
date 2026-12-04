"""The Slack source: a conversation's top level, or one thread."""

import asyncio
import contextlib
import logging
import pydantic
from .. import _source
from . import _api
from . import _doorbells
from . import _ts
from collections.abc import AsyncGenerator
from collections.abc import Sequence
from dataclasses import dataclass
from datetime import datetime
from datetime import timedelta
from datetime import timezone
from typing import Annotated
from typing import Literal

DEFAULT_POLL_INTERVAL = timedelta(seconds=30)

DEFAULT_ACTIVE_POLL_INTERVAL = timedelta(seconds=10)

DEFAULT_ACTIVE_WINDOW = timedelta(minutes=10)

_logger = logging.getLogger(__name__)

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


_RETRY_DELAYS = (0.0, 1.0, 2.0, 4.0)
"""Seconds before each try at reading the messages a doorbell announced, since
the Web API can briefly trail the event that rang it."""

_MISSED_AFTER = timedelta(seconds=30)
"""How old an unannounced message must be for a safety-net poll to log the
doorbell as having missed it."""


def _find_skipped(
    messages: Sequence[_api.Message],
    announced: Sequence[_ts.SlackTs],
) -> list[_ts.SlackTs]:
    """Each announced ``ts`` that ``messages`` show a message after without
    showing it, which applying them would put behind ``after`` for good."""
    shown = {message.ts for message in messages}
    return [
        ts
        for ts in announced
        if ts not in shown and any(message.ts > ts for message in messages)
    ]


@dataclass
class _Progress:
    """How far a source has got, and how it paces itself."""

    state: SlackState

    own_interval: timedelta
    """Its pace without a doorbell."""

    is_in_view: bool = True

    last_poll: float | None = None
    """When its last completed poll finished, by the event loop's clock."""

    last_fetch: float | None = None
    """When its last completed poll began fetching, by the event loop's
    clock."""


@dataclass(frozen=True)
class _Watch:
    """What one Slack source watches, and its settings."""

    client: _api.SlackClient

    conversation: str

    thread_ts: _ts.SlackTs | None

    poll_interval: timedelta

    active_poll_interval: timedelta

    active_window: timedelta

    doorbell: _doorbells.Doorbell | None

    @property
    def key(self) -> str:
        """The source's key, for log messages."""
        thread = f'/{self.thread_ts}' if self.thread_ts is not None else ''
        return f'slack:{self.conversation}{thread}'

    @property
    def is_up(self) -> bool:
        return self.doorbell is not None and self.doorbell.is_up

    async def read(
        self,
        progress: _Progress,
        *,
        max_age: timedelta,
        fetched_after: float | None = None,
        is_direct: bool = False,
    ) -> tuple[list[_api.Message], _api.RecentHistory | None]:
        """One poll's messages after ``progress``, and the shared page it read,
        if any: none for a thread reading its replies directly."""
        recent = (
            await self.client.fetch_recent_history(
                self.conversation,
                max_age=max_age,
                fetched_after=fetched_after,
            )
            if progress.is_in_view and not is_direct
            else _OUT_OF_VIEW
        )
        messages = (
            await self.client.fetch_replies(
                self.conversation,
                self.thread_ts,
                oldest=progress.state.after,
            )
            if is_direct and self.thread_ts is not None
            else await _fetch_new_messages(
                self.client,
                self.conversation,
                recent,
                thread_ts=self.thread_ts,
                after=progress.state.after,
            )
        )
        return (
            [message for message in messages if message.ts > progress.state.after],
            recent if not is_direct else None,
        )

    def apply(
        self,
        progress: _Progress,
        messages: Sequence[_api.Message],
        recent: _api.RecentHistory | None,
        *,
        started: float,
    ) -> _source.Update[SlackState, MessagePosted]:
        """Folds a completed poll, which began fetching at ``started``, into
        ``progress``, and returns its update. A poll that read no page, such as
        a thread reading its replies directly, takes its pace from its own
        ``after``."""
        update = _apply_poll(progress.state, messages, conversation=self.conversation)
        progress.state = update.state
        progress.last_poll = asyncio.get_running_loop().time()
        progress.last_fetch = started
        if recent is not None:
            progress.is_in_view = progress.is_in_view and _is_in_view(
                recent,
                self.thread_ts,
            )
        newest = (
            _find_newest_ts(
                recent,
                is_in_view=progress.is_in_view,
                after=progress.state.after,
            )
            if recent is not None
            else progress.state.after
        )
        progress.own_interval = _choose_poll_interval(
            newest,
            now=datetime.now(timezone.utc),
            poll_interval=self.poll_interval,
            active_poll_interval=self.active_poll_interval,
            active_window=self.active_window,
        )
        return update

    async def wait_for_poll(self, progress: _Progress) -> bool:
        """Waits until the next poll is due, and returns whether a doorbell
        prompted it. A doorbell prompts one at once, but no sooner than
        ``active_poll_interval`` after the last. A doorbell that comes up after
        the source's last poll calls for one at once, since nothing rang for
        what came before."""
        loop = asyncio.get_running_loop()
        await asyncio.sleep(0)  # a poll that's due at once still lets others run
        is_prompted: bool | None = None
        while is_prompted is None:
            is_up = self.is_up
            if self.doorbell is not None and is_up:
                self.doorbell.settle(progress.state.after)
            now = loop.time()
            up_at = self.doorbell.up_at if self.doorbell is not None and is_up else None
            interval = (
                self.doorbell.poll_interval
                if self.doorbell is not None and is_up
                else progress.own_interval
            )
            due = (
                now
                if progress.last_poll is None
                or progress.last_fetch is None
                or (up_at is not None and progress.last_fetch < up_at)
                else progress.last_poll + interval.total_seconds()
            )
            is_rung = (
                self.doorbell is not None
                and is_up
                and bool(self.doorbell.announced(progress.state.after))
            )
            earliest = (
                progress.last_poll + self.active_poll_interval.total_seconds()
                if progress.last_poll is not None
                else now
            )
            if is_rung and now >= earliest:
                is_prompted = True
            elif now >= due:
                is_prompted = False
            elif self.doorbell is not None:
                await self.doorbell.wait((min(due, earliest) if is_rung else due) - now)
            else:
                await asyncio.sleep(due - now)
        return is_prompted

    def warn_of_missed_rings(self, messages: Sequence[_api.Message]) -> None:
        """Logs a message that its doorbell should have announced long since,
        such as when the publisher is down."""
        doorbell = self.doorbell
        up_since = doorbell.up_since if doorbell is not None else None
        now = datetime.now(timezone.utc)
        missed = [
            message
            for message in messages
            if doorbell is not None
            and up_since is not None
            and (doorbell.newest_heard is None or message.ts > doorbell.newest_heard)
            and up_since < _ts.ts_to_datetime(message.ts) < now - _MISSED_AFTER
        ]
        if missed:
            _logger.warning('%s: no doorbell announced %s', self.key, missed[0].ts)

    async def poll_on_schedule(
        self,
        progress: _Progress,
    ) -> AsyncGenerator[_source.Update[SlackState, MessagePosted], None]:
        """Polls once, as the source's pace or safety net has it."""
        is_up = self.is_up
        interval = (
            self.doorbell.poll_interval
            if self.doorbell is not None and is_up
            else progress.own_interval
        )
        started = asyncio.get_running_loop().time()
        # While up, a page from before the doorbell came up won't do: nothing
        # rang for what came before.
        messages, recent = await self.read(
            progress,
            max_age=interval / 2,
            fetched_after=(
                self.doorbell.up_at if self.doorbell is not None and is_up else None
            ),
        )
        if is_up:
            self.warn_of_missed_rings(messages)
        update = self.apply(progress, messages, recent, started=started)
        if update.events:
            yield update

    async def poll_on_doorbell(
        self,
        progress: _Progress,
    ) -> AsyncGenerator[_source.Update[SlackState, MessagePosted], None]:
        """Polls until ``after`` reaches every message announced as it began,
        retrying while the Web API trails it. Every try checks all the rings
        pending then, those rung meanwhile included, so that it never applies
        a poll that skips one.

        Once the retries run out, it gives up on what was rung before the
        first try. Anything rung since stays pending, and prompts a poll of
        its own.
        """
        assert self.doorbell is not None
        loop = asyncio.get_running_loop()
        first_started = loop.time()
        targets = self.doorbell.announced(progress.state.after)
        for attempt, delay in enumerate(_RETRY_DELAYS):
            await asyncio.sleep(delay)
            started = loop.time()
            messages, recent = await self.read(
                progress,
                max_age=self.doorbell.poll_interval / 2,
                fetched_after=started,
                is_direct=self.thread_ts is not None,
            )
            # Read after the fetch, so that a ring heard while it was in
            # flight is checked against what it returned.
            skipped = _find_skipped(
                messages,
                self.doorbell.announced(progress.state.after),
            )
            # Only the last try may skip, and only what's being given up on:
            # a ring heard since the first try gets a poll of its own. Short
            # of that, a try applies just what comes before the first message
            # it mustn't skip, which never puts that message behind `after`.
            given_up = (
                set(
                    self.doorbell.announced(
                        progress.state.after,
                        heard_before=first_started,
                    ),
                )
                if attempt == len(_RETRY_DELAYS) - 1
                else set()
            )
            blocking = [ts for ts in skipped if ts not in given_up]
            if skipped and not blocking:
                _logger.warning(
                    '%s: applying a poll that skips the announced %s',
                    self.key,
                    skipped[0],
                )
            update = self.apply(
                progress,
                [
                    message
                    for message in messages
                    if not blocking or message.ts < blocking[0]
                ],
                recent,
                started=started,
            )
            self.doorbell.settle(progress.state.after)
            if update.events:
                yield update
            if all(ts <= progress.state.after for ts in targets):
                break
        else:
            unreached = [ts for ts in targets if ts > progress.state.after]
            if unreached:
                _logger.warning(
                    '%s: no poll could read the announced %s',
                    self.key,
                    unreached[0],
                )
            self.doorbell.settle(progress.state.after, heard_before=first_started)


async def watch(
    client: _api.SlackClient,
    conversation: str,
    *,
    state: SlackState | None,
    thread_ts: _ts.SlackTs | None = None,
    poll_interval: timedelta = DEFAULT_POLL_INTERVAL,
    active_poll_interval: timedelta = DEFAULT_ACTIVE_POLL_INTERVAL,
    active_window: timedelta = DEFAULT_ACTIVE_WINDOW,
    doorbell: _doorbells.Doorbell | None = None,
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

    With a ``doorbell`` that's up, it polls instead when the doorbell rings,
    and otherwise every ``doorbell.poll_interval``, a safety net. While the
    doorbell is down, it paces itself as without one.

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

    # The sources reading one page see the same activity, so they poll in
    # near step, and half an interval is enough for them to share each
    # history call.
    watched = _Watch(
        client=client,
        conversation=conversation,
        thread_ts=thread_ts,
        poll_interval=poll_interval,
        active_poll_interval=active_poll_interval,
        active_window=active_window,
        doorbell=doorbell,
    )
    progress = _Progress(state=current, own_interval=poll_interval)
    while True:
        polls = (
            watched.poll_on_doorbell(progress)
            if await watched.wait_for_poll(progress)
            else watched.poll_on_schedule(progress)
        )
        async with contextlib.aclosing(polls):
            async for update in polls:
                yield update
