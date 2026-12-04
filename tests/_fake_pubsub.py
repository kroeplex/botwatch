"""An in-memory Pub/Sub subscription, served through :class:`httpx.MockTransport`."""

import asyncio
import httpx
import json
from botwatch import _pubsub
from dataclasses import dataclass
from dataclasses import field

TOPIC = 'projects/app/topics/slack-doorbells'

SUBSCRIPTION = 'projects/me/subscriptions/botwatch-me'


@dataclass
class FakePubSub:
    """Subscriptions by name, each attached to a topic, and the messages waiting
    on :data:`SUBSCRIPTION`."""

    subscriptions: dict[str, str] = field(default_factory=dict)
    """Each subscription's topic, by name."""

    waiting: list[tuple[str, dict[str, str]]] = field(default_factory=list)
    """Messages not yet pulled: their ack IDs and attributes."""

    acked: list[str] = field(default_factory=list)

    requests: list[httpx.Request] = field(default_factory=list)

    failing: bool = False
    """Whether every call fails, as in an outage."""

    fail_next: int = 0
    """How many of the next calls fail, as with a blip."""

    hold: float = 0.05
    """Seconds an empty pull is held open, as Pub/Sub holds one until a message
    arrives."""

    hanging: bool = False
    """Whether a pull hangs for :attr:`hold` and then times out."""

    _published: asyncio.Event = field(default_factory=asyncio.Event)

    _next_id: int = 0

    def publish(self, attributes: dict[str, str]) -> str:
        """Adds a message for the next pull, and returns its ack ID."""
        self._next_id += 1
        ack_id = f'ack-{self._next_id}'
        self.waiting.append((ack_id, attributes))
        self._published.set()
        return ack_id

    async def _pull(self, request: httpx.Request) -> httpx.Response:
        if self.hanging:
            await asyncio.sleep(self.hold)
            raise httpx.ReadTimeout('timed out', request=request)
        if not self.waiting:
            try:
                async with asyncio.timeout(self.hold):
                    await self._published.wait()
            except TimeoutError:
                pass
        self._published.clear()
        pulled, self.waiting = self.waiting, []
        return httpx.Response(
            200,
            json=(
                {
                    'receivedMessages': [
                        {'ackId': ack_id, 'message': {'attributes': attributes}}
                        for ack_id, attributes in pulled
                    ],
                }
                if pulled
                else {}
            ),
        )

    async def _handle(self, request: httpx.Request) -> httpx.Response:
        self.requests.append(request)
        path = request.url.path.removeprefix('/v1/')
        name, _, verb = path.partition(':')
        if self.failing or self.fail_next:
            self.fail_next = max(0, self.fail_next - 1)
            response = httpx.Response(503, json={'error': {'message': 'down'}})
        elif request.method == 'GET':
            topic = self.subscriptions.get(name)
            response = (
                httpx.Response(200, json={'name': name, 'topic': topic})
                if topic is not None
                else httpx.Response(404, json={'error': {'message': 'not found'}})
            )
        elif request.method == 'PUT':
            self.subscriptions[name] = json.loads(request.content)['topic']
            response = httpx.Response(
                200,
                json={'name': name, 'topic': self.subscriptions[name]},
            )
        elif verb == 'pull':
            response = await self._pull(request)
        else:
            self.acked.extend(json.loads(request.content)['ackIds'])
            response = httpx.Response(200, json={})
        return response

    def create_client(self) -> _pubsub.PubSubClient:
        async def get_headers() -> dict[str, str]:
            return {'Authorization': 'Bearer ya29.test'}

        return _pubsub.PubSubClient(
            get_headers,
            transport=httpx.MockTransport(self._handle),
        )
