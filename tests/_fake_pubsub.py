"""In-memory Pub/Sub subscriptions, served through :class:`httpx.MockTransport`.

It delivers at least once, as Pub/Sub does: a pulled message is leased until
its deadline, set by the subscription or by ``modifyAckDeadline``, and is
delivered again, under a new ack ID, once that lapses or is set to 0."""

import asyncio
import base64
import email.utils
import httpx
import json
import time
from botwatch import _pubsub
from collections.abc import Callable
from collections.abc import Collection
from collections.abc import Mapping
from dataclasses import dataclass
from dataclasses import field
from datetime import datetime
from datetime import timedelta
from datetime import timezone

TOPIC = 'projects/app/topics/slack-doorbells'

SUBSCRIPTION = 'projects/me/subscriptions/botwatch-me'


@dataclass
class _Stored:
    """A message published and not yet acknowledged."""

    subscription: str

    number: int

    message_id: str

    publish_time: datetime

    data: bytes

    attributes: dict[str, str]

    ack_ids: list[str] = field(default_factory=list)
    """The ack ID of each delivery so far, the latest last."""

    leased_until: float | None = None
    """When its lease lapses, by :func:`time.monotonic`; ``None`` while it's
    waiting to be delivered."""

    def is_waiting(self, now: float) -> bool:
        return self.leased_until is None or self.leased_until <= now


@dataclass
class FakePubSub:
    """Subscriptions by name, each attached to a topic, and the messages on
    each."""

    subscriptions: dict[str, str] = field(default_factory=dict)
    """Each subscription's topic, by name."""

    dead_letters: set[str] = field(default_factory=set)
    """The subscriptions with a dead-letter policy."""

    ack_deadline: float = 60.0
    """Seconds a delivery is leased for, until ``modifyAckDeadline`` sets
    otherwise."""

    messages: dict[str, _Stored] = field(default_factory=dict)
    """The messages not yet acknowledged, on every subscription, by ID, in
    publish order."""

    acked: list[str] = field(default_factory=list)
    """Each ack ID acknowledged, in order."""

    acked_messages: list[str] = field(default_factory=list)
    """Each message acknowledged, by ID, in order."""

    deadlines: list[tuple[list[str], int]] = field(default_factory=list)
    """Each ``modifyAckDeadline``: its ack IDs, and its deadline in seconds."""

    requests: list[httpx.Request] = field(default_factory=list)

    refreshes: int = 0
    """How many calls asked for fresh credentials."""

    missing_credentials: int = 0
    """How many of the next calls find no credentials."""

    failing: bool = False
    """Whether every call fails, as in an outage."""

    fail_next: int = 0
    """How many of the next calls fail, as with a blip."""

    fail_status: int = 503
    """The status a failing call answers with."""

    fail_verbs: Collection[str] | None = None
    """The calls that fail, when failing: ``get``, ``create``, ``pull``,
    ``acknowledge`` or ``modifyAckDeadline``; ``None`` for all of them."""

    hold: float = 0.05
    """Seconds an empty pull is held open, as Pub/Sub holds one until a message
    arrives, unless it's told to return immediately."""

    hanging: bool = False
    """Whether a pull hangs for :attr:`hold` and then times out."""

    lease_gate: asyncio.Event | None = None
    """Holds back each ``modifyAckDeadline`` that sets a lease, rather than
    handing messages back, until it's set, as a slow network would."""

    after_request: Callable[[str], None] = lambda _verb: None
    """Called with each call's verb once it's answered, such as to have
    another caller act meanwhile."""

    skew: timedelta = timedelta(0)
    """How far Pub/Sub's clock, in its ``Date`` headers and publish times, is
    ahead of the local one."""

    _changed: asyncio.Event = field(default_factory=asyncio.Event)

    _next_number: int = 0

    def now(self) -> datetime:
        """Pub/Sub's clock."""
        return datetime.now(timezone.utc) + self.skew

    def publish_message(
        self,
        data: bytes = b'',
        attributes: Mapping[str, str] | None = None,
        *,
        publish_time: datetime | None = None,
        subscription: str = SUBSCRIPTION,
    ) -> str:
        """Adds a message for the next pull on ``subscription``, and returns
        its ID."""
        self._next_number += 1
        message_id = str(1000 + self._next_number)
        self.messages[message_id] = _Stored(
            subscription=subscription,
            number=self._next_number,
            message_id=message_id,
            publish_time=publish_time if publish_time is not None else self.now(),
            data=data,
            attributes=dict(attributes or {}),
        )
        self._changed.set()
        return message_id

    def publish(
        self,
        attributes: dict[str, str],
        *,
        subscription: str = SUBSCRIPTION,
    ) -> str:
        """Adds a message with only attributes, and returns the ack ID of its
        first delivery."""
        message_id = self.publish_message(
            attributes=attributes,
            subscription=subscription,
        )
        return f'ack-{self.messages[message_id].number}'

    def expire_leases(self) -> None:
        """Lapses every lease, as time would after a run that's killed."""
        for stored in self.messages.values():
            stored.leased_until = None
        self._changed.set()

    def is_leased(self, message_id: str) -> bool:
        stored = self.messages.get(message_id)
        return stored is not None and not stored.is_waiting(time.monotonic())

    def count_unacknowledged(self, subscription: str = SUBSCRIPTION) -> int:
        """How many messages on ``subscription`` are not yet acknowledged."""
        return sum(
            stored.subscription == subscription for stored in self.messages.values()
        )

    def _deliver(self, name: str, max_messages: int) -> list[dict[str, object]]:
        now = time.monotonic()
        delivered: list[dict[str, object]] = []
        for stored in self.messages.values():
            if (
                stored.subscription == name
                and len(delivered) < max_messages
                and stored.is_waiting(now)
            ):
                count = len(stored.ack_ids)
                stored.ack_ids.append(
                    f'ack-{stored.number}' + (f'.{count}' if count else ''),
                )
                stored.leased_until = now + self.ack_deadline
                delivered.append(
                    {
                        'ackId': stored.ack_ids[-1],
                        'message': {
                            'messageId': stored.message_id,
                            'publishTime': stored.publish_time.isoformat(),
                            'data': base64.b64encode(stored.data).decode(),
                            'attributes': stored.attributes,
                        },
                    },
                )
        return delivered

    async def _pull(self, name: str, request: httpx.Request) -> httpx.Response:
        if self.hanging:
            await asyncio.sleep(self.hold)
            raise httpx.ReadTimeout('timed out', request=request)
        body = json.loads(request.content)
        max_messages = body['maxMessages']
        deadline = time.monotonic() + (
            0.0 if body.get('returnImmediately') else self.hold
        )
        delivered = self._deliver(name, max_messages)
        while not delivered and time.monotonic() < deadline:
            self._changed.clear()
            try:
                async with asyncio.timeout(min(0.01, deadline - time.monotonic())):
                    await self._changed.wait()
            except TimeoutError:
                pass
            delivered = self._deliver(name, max_messages)
        return httpx.Response(
            200,
            json={'receivedMessages': delivered} if delivered else {},
        )

    def _acknowledge(self, ack_ids: list[str]) -> None:
        self.acked.extend(ack_ids)
        for stored in list(self.messages.values()):
            if set(stored.ack_ids) & set(ack_ids):
                del self.messages[stored.message_id]
                self.acked_messages.append(stored.message_id)

    def _modify_ack_deadline(self, ack_ids: list[str], seconds: int) -> None:
        self.deadlines.append((ack_ids, seconds))
        for stored in self.messages.values():
            if stored.ack_ids and stored.ack_ids[-1] in ack_ids:
                stored.leased_until = time.monotonic() + seconds if seconds else None
        self._changed.set()

    async def _land_deadline(self, ack_ids: list[str], seconds: int) -> None:
        """Sets a deadline, a lease once :attr:`lease_gate` lets it through."""
        if seconds and self.lease_gate is not None:
            await self.lease_gate.wait()
        self._modify_ack_deadline(ack_ids, seconds)

    def _is_failing(self, verb: str) -> bool:
        is_failing = (self.failing or self.fail_next > 0) and (
            self.fail_verbs is None or verb in self.fail_verbs
        )
        if is_failing:
            self.fail_next = max(0, self.fail_next - 1)
        return is_failing

    async def _handle(self, request: httpx.Request) -> httpx.Response:
        self.requests.append(request)
        path = request.url.path.removeprefix('/v1/')
        name, _, verb = path.partition(':')
        verb = verb or {'GET': 'get', 'PUT': 'create'}.get(request.method, '')
        if self._is_failing(verb):
            response = httpx.Response(
                self.fail_status,
                json={'error': {'message': 'down'}},
            )
        elif verb == 'get':
            topic = self.subscriptions.get(name)
            policy = (
                {
                    'deadLetterPolicy': {
                        'deadLetterTopic': f'{topic}-dead',
                        'maxDeliveryAttempts': 5,
                    },
                }
                if name in self.dead_letters
                else {}
            )
            response = (
                httpx.Response(200, json={'name': name, 'topic': topic, **policy})
                if topic is not None
                else httpx.Response(404, json={'error': {'message': 'not found'}})
            )
        elif verb == 'create' and name in self.subscriptions:
            response = httpx.Response(
                409,
                json={'error': {'message': 'Resource already exists'}},
            )
        elif verb == 'create':
            self.subscriptions[name] = json.loads(request.content)['topic']
            response = httpx.Response(
                200,
                json={'name': name, 'topic': self.subscriptions[name]},
            )
        elif verb == 'pull':
            response = await self._pull(name, request)
        elif verb == 'acknowledge':
            self._acknowledge(json.loads(request.content)['ackIds'])
            response = httpx.Response(200, json={})
        else:
            body = json.loads(request.content)
            # Shielded: once a call has reached Pub/Sub, a client that gives
            # up on it doesn't stop it landing.
            await asyncio.shield(
                self._land_deadline(body['ackIds'], body['ackDeadlineSeconds']),
            )
            response = httpx.Response(200, json={})
        self.after_request(verb)
        response.headers['Date'] = email.utils.format_datetime(
            self.now(),
            usegmt=True,
        )
        return response

    def create_client(self) -> _pubsub.PubSubClient:
        async def get_headers(*, refresh: bool = False) -> dict[str, str]:
            self.refreshes += refresh
            if self.missing_credentials:
                self.missing_credentials -= 1
                raise _pubsub.MissingCredentialsError('credentials: none found')
            return {'Authorization': 'Bearer ya29.test'}

        return _pubsub.PubSubClient(
            get_headers,
            transport=httpx.MockTransport(self._handle),
        )
