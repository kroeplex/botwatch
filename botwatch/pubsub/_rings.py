"""The ring source: a Pub/Sub subscription whose messages ring Slack sources,
as doorbells, rather than being reported, so that they poll at once. See
``docs/design.md``."""

import asyncio
import logging
from .. import _pubsub
from .. import slack
from . import _engine
from collections.abc import Callable
from collections.abc import Collection
from collections.abc import Mapping
from collections.abc import Sequence
from dataclasses import dataclass
from dataclasses import field
from datetime import datetime
from datetime import timedelta
from datetime import timezone

_logger = logging.getLogger(__name__)

type Report = Callable[[str], None]
"""Reports why the ring source went down."""


@dataclass
class _Heard:
    ring: slack.Ring
    ack_id: str
    heard_at: float
    """The event loop's clock when it arrived."""


@dataclass(eq=False)
class Listener:
    """One Slack source's doorbell: the rings it has heard and not yet
    acknowledged. Satisfies :class:`botwatch.slack.Doorbell`.

    It keeps an edit's ring apart from a new message's, by its message's
    ``ts`` and its edit's: ``after`` reaching its message never answers it.
    A top-level listener that discovers threads keeps the rings it hears for
    unwatched threads apart from its own.
    """

    _doorbell: 'RingSource'

    _heard: list[_Heard] = field(default_factory=list)

    _thread_heard: list[_Heard] = field(default_factory=list)
    """Rings for threads no source watches, which nothing else here sees."""

    _changed: asyncio.Event = field(default_factory=asyncio.Event)

    newest_heard: slack.SlackTs | None = None
    """The newest ``ts`` any ring has announced, if one has."""

    @property
    def is_up(self) -> bool:
        return self._doorbell.is_up

    @property
    def up_since(self) -> datetime | None:
        return self._doorbell.up_since

    @property
    def up_at(self) -> float | None:
        return self._doorbell.up_at

    @property
    def poll_interval(self) -> timedelta:
        return self._doorbell.poll_interval

    def hear(self, heard: _Heard) -> None:
        self._heard.append(heard)
        self.newest_heard = (
            max(self.newest_heard, heard.ring.ts)
            if self.newest_heard is not None
            else heard.ring.ts
        )
        self._changed.set()

    def hear_thread(self, heard: _Heard) -> None:
        self._thread_heard.append(heard)
        self._changed.set()

    def notify(self) -> None:
        self._changed.set()

    def announced(
        self,
        after: slack.SlackTs,
        *,
        heard_before: float | None = None,
    ) -> list[slack.SlackTs]:
        return sorted(
            {
                heard.ring.ts
                for heard in self._heard
                if heard.ring.ts > after
                and (heard_before is None or heard.heard_at < heard_before)
            },
        )

    def rung_edits(
        self,
        after: slack.SlackTs,
        reported: Mapping[slack.SlackTs, slack.SlackTs | None],
        *,
        heard_before: float | None = None,
    ) -> list[slack.SlackTs]:
        return sorted(
            {
                heard.ring.ts
                for heard in self._heard
                if heard.ring.edited is not None
                and heard.ring.ts <= after
                and not heard.ring.is_answered(after, reported)
                and (heard_before is None or heard.heard_at < heard_before)
            },
        )

    def acknowledge(
        self,
        after: slack.SlackTs,
        reported: Mapping[slack.SlackTs, slack.SlackTs | None],
        *,
        heard_before: float | None = None,
    ) -> None:
        answered = [
            heard
            for heard in self._heard
            if heard.ring.is_answered(after, reported)
            or (heard_before is not None and heard.heard_at < heard_before)
        ]
        self._heard = [heard for heard in self._heard if heard not in answered]
        self._doorbell.acknowledge([heard.ack_id for heard in answered])

    def rung_threads(self, *, heard_before: float | None = None) -> list[slack.Ring]:
        return sorted(
            (
                heard.ring
                for heard in self._thread_heard
                if heard_before is None or heard.heard_at < heard_before
            ),
            key=lambda ring: ring.ts,
        )

    def acknowledge_threads(self, rings: Collection[slack.Ring]) -> None:
        answered = [heard for heard in self._thread_heard if heard.ring in rings]
        self._thread_heard = [
            heard for heard in self._thread_heard if heard not in answered
        ]
        self._doorbell.acknowledge([heard.ack_id for heard in answered])

    async def wait(self, timeout: float) -> None:
        try:
            async with asyncio.timeout(max(0.0, timeout)):
                await self._changed.wait()
        except TimeoutError:
            pass
        self._changed.clear()


@dataclass(eq=False)
class RingSource:
    """A subscription of the caller's own whose messages are Slack doorbells,
    each ringing the Slack sources it names, on the Pub/Sub engine.

    :meth:`start` it once the engine has started, and before starting any
    source, so that a message posted after a source's opening poll rings. The
    engine closes it.
    """

    engine: _engine.PubSubEngine

    subscription: str

    topic: str | None = field(kw_only=True)
    """The topic to create the subscription on, if it's missing, and that it
    must be attached to; ``None`` to take it as it is."""

    poll_interval: timedelta = field(kw_only=True)
    """The safety net: how often a rung source polls while it's up."""

    is_up: bool = field(default=False, init=False)

    up_since: datetime | None = field(default=None, init=False)
    """When it last came up, by the local clock."""

    up_at: float | None = field(default=None, init=False)
    """When it last came up, by the event loop's clock."""

    _is_down: bool = field(default=False, init=False)
    """Whether it has gone down since it last came up, or since it
    started."""

    _feed: _engine.Feed = field(init=False)

    _listeners: dict[tuple[str, slack.SlackTs | None], Listener] = field(
        default_factory=dict,
        init=False,
    )

    _discovering: set[str] = field(default_factory=set, init=False)
    """The conversations whose top-level listener hears unwatched threads."""

    _report: Report = field(default=lambda _error: None, init=False)

    _settled: asyncio.Event = field(default_factory=asyncio.Event, init=False)
    """Set once it has come up or gone down for the first time."""

    def __post_init__(self) -> None:
        self._feed = self.engine.feed(
            self.subscription,
            topic=self.topic,
            mode='ring',
            report_down=self._go_down,
            on_up=lambda: self._set_up(True),
        )

    def listen(
        self,
        conversation: str,
        thread_ts: slack.SlackTs | None,
        *,
        discovers_threads: bool = False,
    ) -> Listener:
        """The listener for a conversation's top level, or one thread. A
        top-level listener that ``discovers_threads`` also hears new replies'
        rings for the conversation's threads that have no listener of their
        own."""
        if discovers_threads and thread_ts is None:
            self._discovering.add(conversation)
        return self._listeners.setdefault((conversation, thread_ts), Listener(self))

    def _set_up(self, is_up: bool) -> None:
        self.is_up = is_up
        self._is_down = not is_up
        self.up_since = datetime.now(timezone.utc) if is_up else None
        self.up_at = asyncio.get_running_loop().time() if is_up else None
        self._settled.set()
        for listener in self._listeners.values():
            listener.notify()

    def _go_down(self, error: str) -> None:
        """Reports it down, unless it already is."""
        if not self._is_down:
            self._set_up(False)
            self._report(error)

    async def start(self, report: Report) -> None:
        """Opens the subscription, within the engine's open timeout, and
        starts hearing rings. One that can't open is down, and keeps trying,
        unless trying again won't help."""
        self._report = report
        runner = self.engine.run(self._run())
        runner.add_done_callback(self._on_runner_done)
        await self._settled.wait()

    def _on_runner_done(self, runner: asyncio.Task[None]) -> None:
        """Takes it down for the rest of the run if its runner fails, on an
        error that trying again won't change, or on a bug, rather than leaving
        it up and deaf. Giving up is reported even if it's already down."""
        error = runner.exception() if not runner.cancelled() else None
        if error is not None:
            _logger.warning('ring source %s failed: %r', self.subscription, error)
            self._set_up(False)
            self._report(repr(error))
        self._settled.set()

    def _find_discoverer(self, ring: slack.Ring) -> Listener | None:
        """The top-level listener that hears ``ring``, a ring for a thread with
        no listener of its own, if its conversation's top level discovers
        threads and ``ring`` is a new reply's."""
        return (
            self._listeners.get((ring.conversation, None))
            if ring.thread_ts is not None
            and ring.edited is None
            and ring.conversation in self._discovering
            else None
        )

    def _dispatch(self, messages: Sequence[_pubsub.ReceivedMessage]) -> None:
        heard_at = asyncio.get_running_loop().time()
        unwanted: list[str] = []
        for message in messages:
            ring = slack.parse_doorbell(message.attributes)
            listener = (
                self._listeners.get((ring.conversation, ring.thread_ts))
                if ring is not None
                else None
            )
            discoverer = (
                self._find_discoverer(ring)
                if ring is not None and listener is None
                else None
            )
            if ring is not None and listener is not None:
                listener.hear(
                    _Heard(ring=ring, ack_id=message.ack_id, heard_at=heard_at),
                )
            elif ring is not None and discoverer is not None:
                discoverer.hear_thread(
                    _Heard(ring=ring, ack_id=message.ack_id, heard_at=heard_at),
                )
            else:
                unwanted.append(message.ack_id)
        self.acknowledge(unwanted)

    async def _run(self) -> None:
        """Opens the subscription, and then pulls continuously, the feed
        taking it down and back up as pulls fail and recover."""
        await self._feed.open()
        if not self.is_up:
            self._set_up(True)
        while True:
            messages = await self._feed.pull()
            self._dispatch(messages)

    def acknowledge(self, ack_ids: Sequence[str]) -> None:
        """Acknowledges in the background; a failure only means that Pub/Sub
        delivers the rings again."""
        self._feed.acknowledge(ack_ids)
