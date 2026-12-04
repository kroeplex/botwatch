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

DEFAULT_EDIT_WINDOW = timedelta(minutes=15)

_EDIT_WINDOW_MARGIN = timedelta(minutes=1)
"""How long, by the local clock, a reported message stays recorded past its
``edit_window``, so that a little clock skew between here and Slack costs no
edit."""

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

    reported: dict[_ts.SlackTs, _ts.SlackTs | None] = pydantic.Field(
        default_factory=dict,
        exclude_if=lambda reported: not reported,
    )
    """Each message the source has reported that's still young enough to be
    edited within its ``edit_window``, by ``ts``, with the ``edited.ts`` it was
    last read at, if it had been edited. Left out when empty."""

    def describe(self) -> str:
        """Where the source is up to, for people."""
        return (
            'from the beginning'
            if self.after == _ts.EPOCH
            else f'after {_ts.ts_to_datetime(self.after):%Y-%m-%d %H:%M:%S} UTC'
        )


class _MessageEvent(_source.Event):
    """An event about one message, carrying the message as it was read."""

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


class MessagePosted(_MessageEvent):
    """A message was posted to a conversation's top level, or to a thread."""

    type: Literal['slack.message_posted'] = 'slack.message_posted'


class MessageEdited(_MessageEvent):
    """A message the source reported was edited within its ``edit_window``.
    It carries the message's text as of that edit."""

    type: Literal['slack.message_edited'] = 'slack.message_edited'

    edited_ts: _ts.SlackTs
    """The edit's own ``ts``, which Slack gives as ``edited.ts``."""


type SlackEvent = MessagePosted | MessageEdited
"""Every event a Slack source reports."""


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


def _edit_to_event(
    message: _api.Message,
    edited_ts: _ts.SlackTs,
    conversation: str,
) -> MessageEdited:
    posted = _message_to_event(message, conversation)
    return MessageEdited(
        **posted.model_dump(exclude={'type', 'id', 'time'}),
        id=f'{message.ts}@{edited_ts}',
        time=_ts.ts_to_datetime(edited_ts),
        edited_ts=edited_ts,
    )


def _is_newer(edited_ts: _ts.SlackTs, than: _ts.SlackTs | None) -> bool:
    return than is None or edited_ts > than


def _is_within(
    edited_ts: _ts.SlackTs,
    ts: _ts.SlackTs,
    window: timedelta,
) -> bool:
    """Whether an edit was made within ``window`` of its message's posting."""
    return _ts.ts_to_datetime(edited_ts) - _ts.ts_to_datetime(ts) <= window


def _apply_poll(
    state: SlackState,
    messages: Sequence[_api.Message],
    *,
    conversation: str,
    edit_window: timedelta,
    fetched_at: datetime,
) -> _source.Update[SlackState, SlackEvent]:
    """Folds one poll's messages into the state, and returns its events and
    the state after them.

    Each message after ``state.after`` is reported, oldest first, with its
    text as read, and recorded in ``reported`` at its edit, if any. Then each
    message in ``state.reported`` that shows a newer edit is recorded at it,
    and the edit, if made within ``edit_window`` of the posting, is reported,
    oldest edit first. A message read twice counts at its newest edit.
    Recorded messages are dropped once ``fetched_at``, when what the poll
    compared them against was fetched, by the local clock, is more than a
    margin past their ``edit_window``, and none are recorded while it's zero.
    """
    by_ts = {
        message.ts: message
        for message in sorted(messages, key=lambda message: message.edited_ts or '')
    }
    new_messages = sorted(
        (message for message in by_ts.values() if message.ts > state.after),
        key=lambda message: message.ts,
    )
    edits = sorted(
        (
            (message, message.edited_ts)
            for message in by_ts.values()
            if message.ts in state.reported
            and message.edited_ts is not None
            and _is_newer(message.edited_ts, state.reported[message.ts])
        ),
        key=lambda edit: edit[1],
    )
    recorded = {
        **state.reported,
        **{message.ts: message.edited_ts for message in new_messages},
        **{message.ts: edited_ts for message, edited_ts in edits},
    }
    reported = {
        ts: edited_ts
        for ts, edited_ts in sorted(recorded.items())
        if edit_window > timedelta(0)
        and fetched_at - _ts.ts_to_datetime(ts) <= edit_window + _EDIT_WINDOW_MARGIN
    }
    after = new_messages[-1].ts if new_messages else state.after
    return _source.Update(
        events=(
            *(_message_to_event(message, conversation) for message in new_messages),
            *(
                _edit_to_event(message, edited_ts, conversation)
                for message, edited_ts in edits
                if _is_within(edited_ts, message.ts, edit_window)
            ),
        ),
        state=SlackState(after=after, reported=reported),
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

    last_replies: float | None = None
    """When a thread last called ``conversations.replies``, by the event loop's
    clock."""

    replies_fetched_at: datetime | None = None
    """When a thread last called ``conversations.replies``, by the local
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

    edit_window: timedelta

    doorbell: _doorbells.Doorbell | None

    @property
    def key(self) -> str:
        """The source's key, for log messages."""
        thread = f'/{self.thread_ts}' if self.thread_ts is not None else ''
        return f'slack:{self.conversation}{thread}'

    @property
    def is_up(self) -> bool:
        return self.doorbell is not None and self.doorbell.is_up

    @property
    def safety_net(self) -> timedelta:
        """The source's longest gap between polls: the doorbell's safety net
        while it's up, and ``poll_interval`` otherwise."""
        return (
            self.doorbell.poll_interval
            if self.doorbell is not None and self.doorbell.is_up
            else self.poll_interval
        )

    async def read(
        self,
        progress: _Progress,
        *,
        max_age: timedelta,
        fetched_after: float | None = None,
        is_direct: bool = False,
        edits: Sequence[_ts.SlackTs] = (),
    ) -> tuple[list[_api.Message], _api.RecentHistory | None]:
        """One poll's messages, those after ``progress``'s ``after`` and those
        in its ``reported`` that it read, and the shared page it read, if any:
        none for a thread reading its replies directly. The top level also
        reads each of ``edits`` that has scrolled out of the page."""
        recent = (
            await self.client.fetch_recent_history(
                self.conversation,
                max_age=max_age,
                fetched_after=fetched_after,
            )
            if progress.is_in_view and not is_direct
            else _OUT_OF_VIEW
        )
        messages = await (
            self.read_top_level(progress.state, recent, edits)
            if self.thread_ts is None
            else self.read_thread(progress, recent)
        )
        return messages, recent if not is_direct else None

    async def read_top_level(
        self,
        state: SlackState,
        recent: _api.RecentHistory,
        edits: Sequence[_ts.SlackTs],
    ) -> list[_api.Message]:
        """The top level's messages after ``state.after``, read straight from
        ``recent`` when it reaches back far enough; those in ``state.reported``
        that ``recent`` shows; and each of ``edits`` that has scrolled out of
        it, read on its own."""
        new_messages = (
            [message for message in recent.messages if message.ts > state.after]
            if recent.covers(state.after)
            else await self.client.fetch_history(self.conversation, oldest=state.after)
        )
        scrolled_out = [
            await self.client.fetch_message(self.conversation, ts)
            for ts in edits
            if recent.find(ts) is None and not recent.covers(ts)
        ]
        return [
            *new_messages,
            *(message for message in recent.messages if message.ts in state.reported),
            *(message for message in scrolled_out if message is not None),
        ]

    async def read_thread(
        self,
        progress: _Progress,
        recent: _api.RecentHistory,
    ) -> list[_api.Message]:
        """A thread's replies after ``progress``'s ``after``, and those in its
        ``reported``, by one ``conversations.replies`` call from the oldest
        reported, inclusively.

        It calls when ``recent`` doesn't show the thread's first message
        without a reply after ``after``, and, while anything is reported, when
        it hasn't called within the safety net, which catches an edit whose
        ring was lost.
        """
        assert self.thread_ts is not None
        state = progress.state
        now = asyncio.get_running_loop().time()
        parent = recent.find(self.thread_ts)
        has_new = parent is None or parent.latest_ts > state.after
        checks_edits = bool(state.reported) and (
            progress.last_replies is None
            or now - progress.last_replies >= self.safety_net.total_seconds()
        )
        if has_new or checks_edits:
            progress.last_replies = now
            progress.replies_fetched_at = datetime.now(timezone.utc)
        return (
            await self.client.fetch_replies(
                self.conversation,
                self.thread_ts,
                oldest=min(state.reported, default=state.after),
                inclusive=bool(state.reported),
            )
            if has_new or checks_edits
            else []
        )

    def apply(
        self,
        progress: _Progress,
        messages: Sequence[_api.Message],
        recent: _api.RecentHistory | None,
        *,
        started: float,
    ) -> _source.Update[SlackState, SlackEvent] | None:
        """Folds a completed poll, which began fetching at ``started``, into
        ``progress``, and returns its update, unless it changes nothing. One
        that only records or drops messages in ``reported`` is a checkpoint. A
        poll that read no page, such as a thread reading its replies directly,
        takes its pace from its own ``after``.

        Messages too old to edit are dropped as of when what the poll compared
        ``reported`` against was fetched: for the top level, the shared page,
        which can be older than the poll; for a thread, its last replies call,
        which the poll can skip. So no message is dropped before a read from
        after its window has been compared."""
        previous = progress.state
        compared = (
            recent.fetched_at
            if self.thread_ts is None and recent is not None
            else progress.replies_fetched_at
        )
        update = _apply_poll(
            progress.state,
            messages,
            conversation=self.conversation,
            edit_window=self.edit_window,
            fetched_at=(
                compared if compared is not None else datetime.now(timezone.utc)
            ),
        )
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
        return update if update.events or update.state != previous else None

    async def wait_for_poll(self, progress: _Progress) -> bool:
        """Waits until the next poll is due, and returns whether a doorbell
        prompted it. A doorbell prompts one at once, but no sooner than
        ``active_poll_interval`` after the last, whether it rang for a new
        message or for an edit to a reported one. A doorbell that comes up
        after the source's last poll calls for one at once, since nothing rang
        for what came before."""
        loop = asyncio.get_running_loop()
        await asyncio.sleep(0)  # a poll that's due at once still lets others run
        is_prompted: bool | None = None
        while is_prompted is None:
            is_up = self.is_up
            state = progress.state
            if self.doorbell is not None and is_up:
                self.doorbell.acknowledge(state.after, state.reported)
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
                and bool(
                    self.doorbell.announced(state.after)
                    or self.doorbell.rung_edits(state.after, state.reported),
                )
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
    ) -> AsyncGenerator[_source.Update[SlackState, SlackEvent], None]:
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
            self.warn_of_missed_rings(
                [message for message in messages if message.ts > progress.state.after],
            )
        update = self.apply(
            progress,
            messages,
            recent,
            started=started,
        )
        if update is not None:
            yield update

    async def poll_on_doorbell(
        self,
        progress: _Progress,
    ) -> AsyncGenerator[_source.Update[SlackState, SlackEvent], None]:
        """Polls until ``after`` reaches every message announced as it began,
        and ``reported`` shows every edit rung by then, retrying while the Web
        API trails them. Every try checks all the rings pending then, those
        rung meanwhile included, so that it never applies a poll that skips
        one.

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
                edits=self.doorbell.rung_edits(
                    progress.state.after,
                    progress.state.reported,
                ),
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
            self.doorbell.acknowledge(progress.state.after, progress.state.reported)
            if update is not None:
                yield update
            if self.has_answered(progress.state, targets, heard_before=first_started):
                break
        else:
            self.give_up(progress.state, targets, heard_before=first_started)

    def has_answered(
        self,
        state: SlackState,
        targets: Sequence[_ts.SlackTs],
        *,
        heard_before: float,
    ) -> bool:
        """Whether ``state`` reaches every one of ``targets``, and shows every
        edit rung before ``heard_before``."""
        assert self.doorbell is not None
        return all(ts <= state.after for ts in targets) and not (
            self.doorbell.rung_edits(
                state.after,
                state.reported,
                heard_before=heard_before,
            )
        )

    def give_up(
        self,
        state: SlackState,
        targets: Sequence[_ts.SlackTs],
        *,
        heard_before: float,
    ) -> None:
        """Acknowledges the rings heard before ``heard_before``, once a poll's
        retries have run out, logging the first of ``targets`` it didn't
        reach and the first rung edit it didn't show."""
        assert self.doorbell is not None
        unreached = [ts for ts in targets if ts > state.after]
        if unreached:
            _logger.warning(
                '%s: no poll could read the announced %s',
                self.key,
                unreached[0],
            )
        unshown = self.doorbell.rung_edits(
            state.after,
            state.reported,
            heard_before=heard_before,
        )
        if unshown:
            _logger.warning(
                '%s: no poll could read the edit announced to %s',
                self.key,
                unshown[0],
            )
        self.doorbell.acknowledge(
            state.after,
            state.reported,
            heard_before=heard_before,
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
    edit_window: timedelta = DEFAULT_EDIT_WINDOW,
    doorbell: _doorbells.Doorbell | None = None,
) -> _source.Source[SlackState, SlackEvent]:
    """Watches a conversation's top level, or with ``thread_ts`` one thread,
    forever.

    Starts from ``state``, or when it's ``None`` from just after the newest
    message already there, and first yields that starting state as a
    checkpoint. Then it polls, and yields an update for each poll that finds
    new messages, or new edits, made within ``edit_window`` of their posting,
    to messages it has reported, and a checkpoint for each that only drops
    messages too old to edit, or records an edit it doesn't report. The top
    level notices an edit in the conversation's shared history, or through a
    doorbell; a thread, while it has reported messages young enough, reads its
    replies at least once per ``poll_interval``, or per
    ``doorbell.poll_interval`` while the doorbell is up.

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
        edit_window=edit_window,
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
