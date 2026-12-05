"""A doorbell: hears, through Pub/Sub, when a Slack conversation changes, so
that its sources can poll at once. See ``docs/design.md``."""

import asyncio
import contextlib
import logging
from . import _pubsub
from . import slack
from collections.abc import Callable
from collections.abc import Collection
from collections.abc import Mapping
from collections.abc import Sequence
from dataclasses import dataclass
from dataclasses import field
from datetime import datetime
from datetime import timedelta
from datetime import timezone

START_TIMEOUT = timedelta(seconds=10)
"""How long a doorbell may take to find or create its subscription."""

DOWN_AFTER = timedelta(seconds=30)
"""How long pulls may keep failing before the doorbell counts as down."""

ACK_DEADLINE = timedelta(seconds=60)
"""Enough for a ring's poll and its retries; a ring delivered again after a
slower one is skipped."""

EXPIRE_AFTER = timedelta(days=4)
"""At least :data:`RETENTION`, as Pub/Sub requires, and a day more, so that a
caller away a whole weekend keeps its subscription, and one that stops for good
leaves nothing behind for long."""

RETENTION = timedelta(days=3)
"""How long a ring waits for a run to hear it. A run's opening poll covers most
of what happened while none was listening, but not a reply in a thread found
only through its ring, so it spans a weekend with the caller's machine
asleep."""

_RETRY_PAUSE = timedelta(seconds=1)
"""How long to wait before trying a failed call again, while the doorbell is
up or still opening."""

_FIRST_BACKOFF = timedelta(seconds=1)
"""How long a doorbell that's down waits before reopening; it doubles each
time it fails, up to :data:`_MAX_BACKOFF`, until a pull succeeds."""

_MAX_BACKOFF = timedelta(minutes=1)

_ACK_TIMEOUT = timedelta(seconds=5)
"""How long closing waits for acknowledgements still in flight."""

_logger = logging.getLogger(__name__)

type Report = Callable[[str], None]
"""Reports why the doorbell went down."""


class _WrongTopic(_pubsub.PubSubError):
    """The subscription is attached to another topic, which trying again won't
    change."""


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

    _doorbell: 'PubSubDoorbell'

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
class PubSubDoorbell:
    """A doorbell on a Pub/Sub subscription of the caller's own.

    :meth:`start` it before starting any source, so that a message posted after
    a source's opening poll rings, and close it with :meth:`aclose`.
    """

    client: _pubsub.PubSubClient

    topic: str

    subscription: str

    poll_interval: timedelta

    is_up: bool = field(default=False, init=False)

    up_since: datetime | None = field(default=None, init=False)
    """When it last came up, by the local clock."""

    up_at: float | None = field(default=None, init=False)
    """When it last came up, by the event loop's clock."""

    _listeners: dict[tuple[str, slack.SlackTs | None], Listener] = field(
        default_factory=dict,
        init=False,
    )

    _discovering: set[str] = field(default_factory=set, init=False)
    """The conversations whose top-level listener hears unwatched threads."""

    _report: Report = field(default=lambda _error: None, init=False)

    _runner: asyncio.Task[None] | None = field(default=None, init=False)

    _acks: set[asyncio.Task[None]] = field(default_factory=set, init=False)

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

    async def _open_once(self) -> None:
        found = await self.client.get_subscription(self.subscription)
        subscription = (
            found
            if found is not None
            else await self.client.create_subscription(
                self.subscription,
                topic=self.topic,
                ack_deadline=ACK_DEADLINE,
                message_retention=RETENTION,
                expire_after=EXPIRE_AFTER,
            )
        )
        if subscription.topic != self.topic:
            raise _WrongTopic(
                f'{self.subscription} is attached to {subscription.topic},'
                f' not {self.topic}',
            )

    async def _open(self) -> None:
        """Finds the subscription, or creates it, trying a failed call again
        until :data:`START_TIMEOUT` runs out, and then raising its error."""
        last_error: _pubsub.PubSubError | None = None
        try:
            async with asyncio.timeout(START_TIMEOUT.total_seconds()):
                is_open = False
                while not is_open:
                    try:
                        await self._open_once()
                    except _WrongTopic:
                        raise
                    except _pubsub.PubSubError as error:
                        last_error = error
                        await asyncio.sleep(_RETRY_PAUSE.total_seconds())
                    else:
                        is_open = True
        except TimeoutError as error:
            raise _pubsub.PubSubError(
                f'{self.subscription}: not open within {START_TIMEOUT}:'
                f' {last_error}',
            ) from error

    def _set_up(self, is_up: bool) -> None:
        self.is_up = is_up
        self.up_since = datetime.now(timezone.utc) if is_up else None
        self.up_at = asyncio.get_running_loop().time() if is_up else None
        for listener in self._listeners.values():
            listener.notify()

    def _go_down(self, error: BaseException | str) -> None:
        _logger.warning('doorbell %s is down: %s', self.subscription, error)
        self._set_up(False)
        self._report(error if isinstance(error, str) else repr(error))

    async def start(self, report: Report) -> None:
        """Opens the subscription, within :data:`START_TIMEOUT`, and starts
        hearing rings. A doorbell that can't open is down, and keeps trying."""
        self._report = report
        try:
            await self._open()
        except _pubsub.PubSubError as error:
            self._go_down(error)
        else:
            self._set_up(True)
        self._runner = asyncio.create_task(self._run())
        self._runner.add_done_callback(self._on_runner_done)

    def _on_runner_done(self, runner: asyncio.Task[None]) -> None:
        """Takes the doorbell down if its runner dies, which only a bug in it
        would cause, rather than leaving it up and deaf."""
        error = runner.exception() if not runner.cancelled() else None
        if error is not None:
            self._go_down(error)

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
        """Pulls while up; while down, reopens with backoff. Up turns down once
        pulls have kept failing for :data:`DOWN_AFTER`."""
        loop = asyncio.get_running_loop()
        backoff = _FIRST_BACKOFF.total_seconds()
        failing_since: float | None = None
        while True:
            if not self.is_up:
                await asyncio.sleep(backoff)
                backoff = min(backoff * 2, _MAX_BACKOFF.total_seconds())
                with contextlib.suppress(_pubsub.PubSubError):
                    await self._open()
                    self._set_up(True)
                    failing_since = None
            else:
                pull_started = loop.time()
                try:
                    messages = await self.client.pull(self.subscription)
                except _pubsub.PubSubError as error:
                    if failing_since is None:
                        # A pull that hung was failing from when it began.
                        failing_since = (
                            pull_started
                            if isinstance(error, _pubsub.PubSubTimeout)
                            else loop.time()
                        )
                    if loop.time() - failing_since > DOWN_AFTER.total_seconds():
                        self._go_down(error)
                    else:
                        await asyncio.sleep(_RETRY_PAUSE.total_seconds())
                else:
                    failing_since = None
                    backoff = _FIRST_BACKOFF.total_seconds()
                    self._dispatch(messages)

    def acknowledge(self, ack_ids: Sequence[str]) -> None:
        """Acknowledges in the background; a failure only means that Pub/Sub
        delivers the rings again."""
        if ack_ids:
            task = asyncio.create_task(self._acknowledge(list(ack_ids)))
            self._acks.add(task)
            task.add_done_callback(self._acks.discard)

    async def _acknowledge(self, ack_ids: list[str]) -> None:
        try:
            await self.client.acknowledge(self.subscription, ack_ids)
        except _pubsub.PubSubError as error:
            _logger.warning('doorbell %s: %s', self.subscription, error)

    async def aclose(self) -> None:
        """Stops hearing rings, and waits briefly for acknowledgements in
        flight, cancelling any that outlast the wait."""
        if self._runner is not None:
            self._runner.remove_done_callback(self._on_runner_done)
            self._runner.cancel()
            await asyncio.gather(self._runner, return_exceptions=True)
        if self._acks:
            _done, pending = await asyncio.wait(
                self._acks,
                timeout=_ACK_TIMEOUT.total_seconds(),
            )
            for task in pending:
                task.cancel()
            await asyncio.gather(*pending, return_exceptions=True)
