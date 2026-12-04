"""A doorbell: hears, through Pub/Sub, when a Slack conversation changes, so
that its sources can poll at once. See ``docs/design.md``."""

import asyncio
import logging
from . import _pubsub
from .slack import _doorbells
from .slack import _ts
from collections.abc import Callable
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

EXPIRE_AFTER = timedelta(days=1)
"""The shortest Pub/Sub allows: a caller that stops for good leaves nothing
behind for long."""

RETENTION = timedelta(minutes=10)
"""The shortest Pub/Sub allows, since a run's opening poll covers anything
older."""

_MAX_BACKOFF = timedelta(minutes=1)

_ACK_TIMEOUT = timedelta(seconds=5)
"""How long closing waits for acknowledgements still in flight."""

_logger = logging.getLogger(__name__)

type Report = Callable[[str], None]
"""Reports why the doorbell went down."""


@dataclass
class _Heard:
    ts: _ts.SlackTs
    ack_id: str
    heard_at: float
    """The event loop's clock when it arrived."""


@dataclass(eq=False)
class Listener:
    """One Slack source's doorbell: the rings it has heard and not yet
    settled."""

    _doorbell: 'PubSubDoorbell'

    _heard: list[_Heard] = field(default_factory=list)

    _changed: asyncio.Event = field(default_factory=asyncio.Event)

    newest_heard: _ts.SlackTs = _ts.EPOCH
    """The newest ``ts`` any ring has announced."""

    @property
    def is_up(self) -> bool:
        return self._doorbell.is_up

    @property
    def up_since(self) -> datetime | None:
        return self._doorbell.up_since

    @property
    def poll_interval(self) -> timedelta:
        """The safety net while the doorbell is up."""
        return self._doorbell.poll_interval

    def hear(self, heard: _Heard) -> None:
        self._heard.append(heard)
        self.newest_heard = max(self.newest_heard, heard.ts)
        self._changed.set()

    def notify(self) -> None:
        self._changed.set()

    def announced(self, after: _ts.SlackTs) -> list[_ts.SlackTs]:
        """The ``ts`` of each message rung and not yet reached by ``after``,
        oldest first."""
        return sorted({heard.ts for heard in self._heard if heard.ts > after})

    def settle(self, after: _ts.SlackTs, *, heard_before: float | None = None) -> None:
        """Acknowledges the rings ``after`` has reached, and those heard
        before ``heard_before``, which a poll that began then has had its
        chance to answer."""
        settled = [
            heard
            for heard in self._heard
            if heard.ts <= after
            or (heard_before is not None and heard.heard_at < heard_before)
        ]
        self._heard = [heard for heard in self._heard if heard not in settled]
        self._doorbell.acknowledge([heard.ack_id for heard in settled])

    async def wait(self, timeout: float) -> None:
        """Waits up to ``timeout`` seconds for a ring, or for the doorbell to
        go up or down."""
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

    _listeners: dict[tuple[str, _ts.SlackTs | None], Listener] = field(
        default_factory=dict,
        init=False,
    )

    _report: Report = field(default=lambda _error: None, init=False)

    _runner: asyncio.Task[None] | None = field(default=None, init=False)

    _acks: set[asyncio.Task[None]] = field(default_factory=set, init=False)

    def listen(self, conversation: str, thread_ts: _ts.SlackTs | None) -> Listener:
        """The listener for a conversation's top level, or one thread."""
        return self._listeners.setdefault((conversation, thread_ts), Listener(self))

    async def _open(self) -> None:
        """Finds the subscription, or creates it."""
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
            raise _pubsub.PubSubError(
                f'{self.subscription} is attached to {subscription.topic},'
                f' not {self.topic}',
            )

    def _set_up(self, is_up: bool) -> None:
        self.is_up = is_up
        self.up_since = datetime.now(timezone.utc) if is_up else None
        for listener in self._listeners.values():
            listener.notify()

    def _go_down(self, error: BaseException) -> None:
        _logger.warning('doorbell %s is down: %r', self.subscription, error)
        self._set_up(False)
        self._report(repr(error))

    async def start(self, report: Report) -> None:
        """Opens the subscription, within :data:`START_TIMEOUT`, and starts
        hearing rings. A doorbell that can't open is down, and keeps trying."""
        self._report = report
        try:
            async with asyncio.timeout(START_TIMEOUT.total_seconds()):
                await self._open()
        except (TimeoutError, _pubsub.PubSubError) as error:
            self._go_down(error)
        else:
            self._set_up(True)
        self._runner = asyncio.create_task(self._run())

    def _dispatch(self, messages: Sequence[_pubsub.ReceivedMessage]) -> None:
        heard_at = asyncio.get_running_loop().time()
        unwanted: list[str] = []
        for message in messages:
            ring = _doorbells.parse_doorbell(message.attributes)
            listener = (
                self._listeners.get((ring.conversation, ring.thread_ts))
                if ring is not None
                else None
            )
            if ring is None or listener is None:
                unwanted.append(message.ack_id)
            else:
                listener.hear(
                    _Heard(ts=ring.ts, ack_id=message.ack_id, heard_at=heard_at),
                )
        self.acknowledge(unwanted)

    async def _reopen(self, backoff: float) -> None:
        await asyncio.sleep(backoff)
        async with asyncio.timeout(START_TIMEOUT.total_seconds()):
            await self._open()
        self._set_up(True)

    async def _run(self) -> None:
        loop = asyncio.get_running_loop()
        backoff = 1.0
        last_success = loop.time()
        while True:
            try:
                if not self.is_up:
                    await self._reopen(backoff)
                    backoff = 1.0
                    last_success = loop.time()
                messages = await self.client.pull(self.subscription)
            except (TimeoutError, _pubsub.PubSubError) as error:
                if not self.is_up:
                    backoff = min(backoff * 2, _MAX_BACKOFF.total_seconds())
                elif loop.time() - last_success > DOWN_AFTER.total_seconds():
                    self._go_down(error)
                else:
                    await asyncio.sleep(1.0)
            else:
                last_success = loop.time()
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
            _logger.warning('doorbell %s: %r', self.subscription, error)

    async def aclose(self) -> None:
        """Stops hearing rings, and waits briefly for acknowledgements in
        flight."""
        if self._runner is not None:
            self._runner.cancel()
            await asyncio.gather(self._runner, return_exceptions=True)
        if self._acks:
            await asyncio.wait(self._acks, timeout=_ACK_TIMEOUT.total_seconds())
