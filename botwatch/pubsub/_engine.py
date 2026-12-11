"""The Pub/Sub engine: one per run, serving every Pub/Sub source in it, and
the ring source, if there is one. It opens or creates each subscription,
pulls, keeps what it pulled leased until it's acknowledged, hands back what
wasn't as the run departs, and notices when a subscription is down. See
``docs/design.md``."""

import asyncio
import logging
from .. import _pubsub
from .. import _quiet
from collections.abc import Awaitable
from collections.abc import Callable
from collections.abc import Coroutine
from collections.abc import Sequence
from dataclasses import dataclass
from dataclasses import field
from datetime import datetime
from datetime import timedelta
from typing import Literal

OPEN_TIMEOUT = timedelta(seconds=10)
"""How long a feed may take to open its subscription before it's down."""

DOWN_AFTER = timedelta(seconds=30)
"""How long pulls may keep failing before a feed is down."""

LEASE = timedelta(seconds=60)
"""The acknowledgement deadline set on each message pulled, renewed at half
that while it's held, so that a killed run's leases lapse within a minute."""

RENEW_EVERY = LEASE / 2
"""How often a feed renews the leases it holds."""

MAX_OUTSTANDING = 100
"""The most messages a source's feed holds leased at once, and the most the
ring source's feed pulls at a time."""

ACK_DEADLINE = timedelta(seconds=60)
"""The acknowledgement deadline of a subscription botwatch creates."""

RETENTION = timedelta(days=7)
"""How long a subscription botwatch creates keeps a message, so a feed that's
quiet for a week loses nothing."""

EXPIRE_AFTER = timedelta(days=31)
"""How long a subscription botwatch creates lasts without use."""

RING_RETENTION = timedelta(days=3)
"""How long a ring source's subscription that botwatch creates keeps a ring.
A run's opening poll covers most of what happened while none was listening,
but not a reply in a thread found only through its ring, so it spans a
weekend with the caller's machine asleep."""

RING_EXPIRE_AFTER = timedelta(days=4)
"""How long a ring source's subscription that botwatch creates lasts without
use: at least :data:`RING_RETENTION`, as Pub/Sub requires, and a day more, so
that a caller away a whole weekend keeps it, and one that stops for good
leaves nothing behind for long."""

UNAUTHORIZED_LIMIT = 3
"""How many 401s, each refreshing the credentials, or failures to find
credentials, in a row, fail a feed."""

_LASTING_STATUSES = frozenset({400, 403, 404})
"""HTTP statuses that trying again won't change."""

_RETRY_PAUSE = timedelta(seconds=1)
"""How long to wait before trying a failed call again, while a feed is up or
still opening."""

_FIRST_BACKOFF = timedelta(seconds=1)
"""How long a feed that's down first waits before reopening."""

_MAX_BACKOFF = timedelta(minutes=1)

_DRAIN_TIMEOUT = timedelta(seconds=5)
"""How long closing waits for acknowledgements and hand-backs in flight."""

_logger = logging.getLogger(__name__)

type ReportDown = Callable[[str, str], None]
"""Reports that a subscription, by name, has gone down, and why."""

type Mode = Literal['report', 'ring']
"""How a feed pulls. A source's, ``report``, pulls on demand, holds at most
:data:`MAX_OUTSTANDING` leased, and renews each lease while it holds it. A
ring source's, ``ring``, pulls continuously, and sets each batch's lease
once, as long as a ring takes to answer."""


class MissingSubscriptionError(_pubsub.PubSubError):
    """The subscription doesn't exist, and no topic is given to create it
    on."""


class WrongTopicError(_pubsub.PubSubError):
    """The subscription is attached to another topic than the one given."""


class DeadLetterPolicyError(_pubsub.PubSubError):
    """The subscription has a dead-letter policy, under which a message
    handed back counts as a delivery attempt, so a one-pass look doesn't pull
    it."""


@dataclass
class _Backoff:
    """How long a feed that's down waits before each try at reopening: it
    doubles each time, up to :data:`_MAX_BACKOFF`, until a pull succeeds."""

    _next: float | None = None

    async def wait(self) -> None:
        seconds = (
            self._next if self._next is not None else _FIRST_BACKOFF.total_seconds()
        )
        await asyncio.sleep(seconds)
        self._next = min(seconds * 2, _MAX_BACKOFF.total_seconds())

    def reset(self) -> None:
        self._next = None


@dataclass(eq=False)
class Feed:
    """One subscription, a source's or the ring source's: what it has pulled
    and not yet acknowledged, which a source's feed keeps leased until it
    is."""

    _engine: 'PubSubEngine'

    subscription: str

    topic: str | None
    """The topic to create the subscription on, if it's missing, and that
    it must be attached to; ``None`` to take it as it is."""

    report_down: Callable[[str], None]
    """Reports that it has gone down, and why."""

    mode: Mode = 'report'

    may_create: bool = True
    """Whether it may create a missing subscription on :attr:`topic`; a
    one-pass feed never does."""

    on_up: Callable[[], None] = lambda: None
    """Called when it comes back up after going down."""

    _leased: set[str] = field(default_factory=set)
    """The ack IDs pulled and not yet acknowledged or handed back."""

    _pulling: asyncio.Task[list[_pubsub.ReceivedMessage]] | None = None

    _renewer: asyncio.Task[None] | None = None

    _leasing: set[asyncio.Task[None]] = field(default_factory=set)
    """The calls setting leases still in flight, which a hand-back waits
    for."""

    _is_down: bool = False

    _backoff: _Backoff = field(default_factory=_Backoff)

    _unauthorized: int = 0
    """How many 401s, or failures to find credentials, it has had in a
    row."""

    _is_closed: bool = False

    is_cut_off: bool = False
    """Whether closing it abandoned a pull request in flight, whose messages
    lapse with the subscription's own deadline."""

    _is_requesting: bool = False
    """Whether a pull request is in flight, as opposed to waiting to try
    again."""

    @property
    def is_full(self) -> bool:
        """Whether it holds as many messages leased as it may."""
        return len(self._leased) >= MAX_OUTSTANDING

    @property
    def _client(self) -> _pubsub.PubSubClient:
        return self._engine.client

    def _is_lasting(self, error: _pubsub.PubSubError) -> bool:
        """Whether ``error`` fails the feed, rather than being tried again,
        counting 401s and missing credentials in a row: after a 401 the
        client refreshes the credentials, and after missing ones it looks for
        them again, so only a few in a row do."""
        is_unauthorized = error.status == 401 or isinstance(
            error,
            _pubsub.MissingCredentialsError,
        )
        self._unauthorized = self._unauthorized + 1 if is_unauthorized else 0
        return (
            isinstance(error, MissingSubscriptionError | WrongTopicError)
            or error.status in _LASTING_STATUSES
            or self._unauthorized >= UNAUTHORIZED_LIMIT
        )

    def _go_down(self, error: _pubsub.PubSubError | str) -> None:
        _logger.warning('subscription %s is down: %s', self.subscription, error)
        self._is_down = True
        self.report_down(error if isinstance(error, str) else repr(error))

    async def _find(self) -> _pubsub.Subscription:
        """Finds the subscription, or creates it on :attr:`topic` if it may.
        Raises :class:`MissingSubscriptionError` for a missing one it may not
        create, and :class:`WrongTopicError` for one on another topic."""
        found = await self._client.get_subscription(self.subscription)
        if found is None and (self.topic is None or not self.may_create):
            raise MissingSubscriptionError(
                f'{self.subscription} does not exist, and'
                + (
                    ' no topic is given to create it on'
                    if self.may_create
                    else ' a one-pass look never creates it'
                ),
            )
        is_ring = self.mode == 'ring'
        subscription = (
            found
            if found is not None
            else await self._client.create_subscription(
                self.subscription,
                topic=self.topic or '',
                ack_deadline=ACK_DEADLINE,
                message_retention=RING_RETENTION if is_ring else RETENTION,
                expire_after=RING_EXPIRE_AFTER if is_ring else EXPIRE_AFTER,
            )
        )
        if self.topic is not None and subscription.topic != self.topic:
            raise WrongTopicError(
                f'{self.subscription} is attached to {subscription.topic},'
                f' not {self.topic}',
            )
        self._unauthorized = 0
        return subscription

    async def _open_once(self) -> datetime:
        """Finds the subscription, or creates it on :attr:`topic` if it may,
        returning Pub/Sub's clock as it answered, or the local clock without
        one."""
        subscription = await self._find()
        return subscription.date if subscription.date is not None else _quiet.get_now()

    async def open(self) -> datetime:
        """Opens the subscription, creating it if it's missing and a topic is
        given, and returns Pub/Sub's clock as it answered. A feed that can't
        open within :data:`OPEN_TIMEOUT` is down, and keeps reopening, with
        backoff, until it does. Raises :class:`~botwatch._pubsub.PubSubError`
        for a failure that trying again won't change."""
        opened: datetime | None = None
        last_error: _pubsub.PubSubError | None = None
        try:
            async with asyncio.timeout(OPEN_TIMEOUT.total_seconds()):
                while opened is None:
                    try:
                        opened = await self._open_once()
                    except _pubsub.PubSubError as error:
                        if self._is_lasting(error):
                            raise
                        last_error = error
                        await asyncio.sleep(_RETRY_PAUSE.total_seconds())
        except TimeoutError:
            self._go_down(
                f'{self.subscription}: not open within {OPEN_TIMEOUT}: {last_error}',
            )
            opened = await self._reopen()
        return opened

    async def look_up(self) -> _pubsub.Subscription:
        """The subscription, as it is, trying again after a failure that may
        pass, for as long as it takes. Raises
        :class:`MissingSubscriptionError` for a missing one it may not create,
        :class:`WrongTopicError` for one on another topic than :attr:`topic`,
        and :class:`~botwatch._pubsub.PubSubError` for another failure that
        trying again won't change."""
        found: _pubsub.Subscription | None = None
        while found is None:
            try:
                found = await self._find()
            except _pubsub.PubSubError as error:
                if self._is_lasting(error):
                    raise
                await asyncio.sleep(_RETRY_PAUSE.total_seconds())
        return found

    async def _reopen(self) -> datetime:
        """Opens the subscription of a feed that's down, with backoff."""
        opened: datetime | None = None
        while opened is None:
            await self._backoff.wait()
            try:
                opened = await self._open_once()
            except _pubsub.PubSubError as error:
                if self._is_lasting(error):
                    raise
        self._is_down = False
        self.on_up()
        return opened

    async def _pull_some(self, *, until_any: bool) -> list[_pubsub.ReceivedMessage]:
        """Pulls until a pull succeeds, and ``until_any``, until it gets
        messages, and leases them. While up, a pull that fails is tried again,
        and once pulls have failed for :data:`DOWN_AFTER` the feed is down,
        and reopens with backoff."""
        loop = asyncio.get_running_loop()
        outage = _pubsub.Outage()
        messages: tuple[_pubsub.ReceivedMessage, ...] = ()
        is_pulled = False
        while not is_pulled:
            if self._is_down:
                await self._reopen()
                outage.end()
            pull_started = loop.time()
            try:
                messages = await self._request_pull(until_any=until_any)
            except _pubsub.PubSubError as error:
                if self._is_lasting(error):
                    raise
                failing_for = outage.fail(error, pull_started)
                if failing_for <= DOWN_AFTER.total_seconds():
                    await asyncio.sleep(_RETRY_PAUSE.total_seconds())
                else:
                    self._go_down(error)
            else:
                self._unauthorized = 0
                self._backoff.reset()
                outage.end()
                is_pulled = bool(messages) or not until_any
        if messages:
            self._lease([message.ack_id for message in messages])
        return list(messages)

    async def _request_pull(
        self,
        *,
        until_any: bool,
    ) -> tuple[_pubsub.ReceivedMessage, ...]:
        """One pull request, noting while it's in flight. Without
        ``until_any``, Pub/Sub answers at once, rather than holding the pull
        open until a message arrives."""
        self._is_requesting = True
        try:
            messages = await self._client.pull(
                self.subscription,
                max_messages=(
                    MAX_OUTSTANDING
                    if self.mode == 'ring'
                    else max(1, MAX_OUTSTANDING - len(self._leased))
                ),
                return_immediately=not until_any,
            )
        finally:
            self._is_requesting = False
        return messages

    def _set_lease(self, ack_ids: Sequence[str], failure: str) -> asyncio.Task[None]:
        """Sets the lease on ``ack_ids`` in the background, as a call that a
        hand-back waits for, so that none lands after it."""
        leasing = self._engine.spawn(
            self._client.modify_ack_deadline(self.subscription, ack_ids, LEASE),
            f'{self.subscription}: {failure}',
        )
        self._leasing.add(leasing)
        leasing.add_done_callback(self._leasing.discard)
        return leasing

    def _lease(self, ack_ids: Sequence[str]) -> None:
        """Sets the lease on messages just pulled, and for a source's feed,
        keeps renewing it."""
        self._leased.update(ack_ids)
        self._set_lease(ack_ids, 'cannot lease messages')
        if self._renewer is None and self.mode == 'report':
            self._renewer = asyncio.create_task(self._renew())

    async def _renew(self) -> None:
        """Renews every lease held, at half its length, while the feed
        lasts. Cancelling it leaves a renewal in flight to land, and a
        hand-back to wait for it."""
        while True:
            await asyncio.sleep(RENEW_EVERY.total_seconds())
            if self._leased:
                await asyncio.shield(
                    self._set_lease(sorted(self._leased), 'cannot renew leases'),
                )

    async def pull(
        self,
        timeout: float | None = None,
        *,
        until_any: bool = True,
    ) -> list[_pubsub.ReceivedMessage]:
        """The messages pulled next, each leased until it's acknowledged,
        waiting up to ``timeout`` seconds for them, or without one for as long
        as it takes; none if the wait runs out. Without ``until_any``, it
        takes the first pull that succeeds, even an empty one. A pull still in
        flight then carries on, and its messages come with the next call.
        Raises :class:`~botwatch._pubsub.PubSubError` for a failure that
        trying again won't change."""
        pulling = (
            self._pulling
            if self._pulling is not None
            else asyncio.create_task(self._pull_some(until_any=until_any))
        )
        self._pulling = pulling
        done, _pending = await asyncio.wait({pulling}, timeout=timeout)
        if done:
            self._pulling = None
        return pulling.result() if done else []

    def acknowledge(self, ack_ids: Sequence[str]) -> None:
        """Acknowledges messages in the background. It never waits, so a
        source can hand them over as it's resumed, before anything can cancel
        it; closing the engine waits, briefly, for it to finish. A failure is
        logged, and Pub/Sub delivers the messages again."""
        self._leased.difference_update(ack_ids)
        if ack_ids:
            self._engine.spawn(
                self._client.acknowledge(self.subscription, ack_ids),
                f'{self.subscription}: cannot acknowledge messages',
            )

    def close(self) -> None:
        """Stops pulling and renewing, and hands back every message leased and
        not acknowledged, for Pub/Sub to deliver again at once. A pull still
        in flight is abandoned, and its messages lapse with the subscription's
        own deadline."""
        if not self._is_closed:
            self._is_closed = True
            self.is_cut_off = self._is_requesting
            for task in [self._pulling, self._renewer]:
                if task is not None:
                    task.cancel()
                    self._engine.keep(task)
            if self._leased:
                self._engine.spawn(
                    self._hand_back(sorted(self._leased), set(self._leasing)),
                    f'{self.subscription}: cannot hand back messages',
                )
            self._leased.clear()

    async def _hand_back(
        self,
        ack_ids: Sequence[str],
        leasing: set[asyncio.Task[None]],
    ) -> None:
        """Sets the messages' deadline to 0, once the calls leasing them have
        landed, so that none of those lands after it."""
        if leasing:
            await asyncio.wait(leasing)
        await self._client.modify_ack_deadline(self.subscription, ack_ids, timedelta(0))


@dataclass(eq=False)
class PubSubEngine:
    """Serves every Pub/Sub source in a run. :meth:`start` it before the
    sources start, and :meth:`aclose` it once they're closed."""

    client: _pubsub.PubSubClient

    report_down: ReportDown = field(default=lambda _subscription, _error: None)

    _feeds: list[Feed] = field(default_factory=list, init=False)

    _runners: list[asyncio.Task[None]] = field(default_factory=list, init=False)
    """Tasks that run until it closes, such as a ring source's pulling."""

    _calls: set[asyncio.Task[None]] = field(default_factory=set, init=False)
    """Acknowledgements and lease changes in flight."""

    _closing: list[asyncio.Task[object]] = field(default_factory=list, init=False)
    """Pulls and renewers cancelled, still to be awaited."""

    def start(self, report_down: ReportDown) -> None:
        self.report_down = report_down

    def feed(
        self,
        subscription: str,
        *,
        topic: str | None,
        mode: Mode = 'report',
        may_create: bool = True,
        report_down: Callable[[str], None] | None = None,
        on_up: Callable[[], None] = lambda: None,
    ) -> Feed:
        """A new feed on ``subscription``, for one source, or with ``mode``
        ``ring``, for the ring source. It opens it with :meth:`Feed.open`, or
        without ``may_create``, never creating it. It
        reports going down to ``report_down``, or else as the engine was
        started to, and coming back up to ``on_up``."""
        feed = Feed(
            self,
            subscription,
            topic,
            report_down=(
                report_down
                if report_down is not None
                else lambda error: self.report_down(subscription, error)
            ),
            mode=mode,
            may_create=may_create,
            on_up=on_up,
        )
        self._feeds.append(feed)
        return feed

    def is_cut_off(self, subscription: str) -> bool:
        """Whether closing a feed on ``subscription`` abandoned a pull request
        in flight."""
        return any(
            feed.is_cut_off for feed in self._feeds if feed.subscription == subscription
        )

    def run(self, coroutine: Coroutine[object, object, None]) -> asyncio.Task[None]:
        """Runs ``coroutine`` in the background until :meth:`aclose` cancels
        it, ahead of closing the feeds."""
        runner = asyncio.create_task(coroutine)
        self._runners.append(runner)
        return runner

    async def call_logged(self, call: Awaitable[None], failure: str) -> None:
        """Awaits ``call``, logging, as ``failure``, any error it raises."""
        try:
            await call
        except _pubsub.PubSubError as error:
            _logger.warning('%s: %s', failure, error)

    def spawn(self, call: Awaitable[None], failure: str) -> asyncio.Task[None]:
        """Runs ``call`` in the background, logging any error, until
        :meth:`aclose`."""
        task = asyncio.create_task(self.call_logged(call, failure))
        self._calls.add(task)
        task.add_done_callback(self._calls.discard)
        return task

    def keep(self, task: asyncio.Task[object]) -> None:
        """Holds on to a cancelled task until :meth:`aclose` awaits it."""
        self._closing.append(task)

    async def aclose(self) -> None:
        """Stops what it runs, closes every feed, and waits up to
        :data:`_DRAIN_TIMEOUT` for the acknowledgements and hand-backs in
        flight, cancelling any that outlast it."""
        for runner in self._runners:
            runner.cancel()
        await asyncio.gather(*self._runners, return_exceptions=True)
        for feed in self._feeds:
            feed.close()
        await asyncio.gather(*self._closing, return_exceptions=True)
        if self._calls:
            _done, pending = await asyncio.wait(
                self._calls,
                timeout=_DRAIN_TIMEOUT.total_seconds(),
            )
            for task in pending:
                task.cancel()
            await asyncio.gather(*pending, return_exceptions=True)
