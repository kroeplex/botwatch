import httpx
import json
import pytest
from . import _fake_pubsub
from botwatch import _pubsub
from datetime import timedelta

_SUBSCRIPTION = _fake_pubsub.SUBSCRIPTION


async def test_PubSubClient__get_subscription() -> None:
    fake = _fake_pubsub.FakePubSub(subscriptions={_SUBSCRIPTION: _fake_pubsub.TOPIC})

    async with fake.create_client() as client:
        found = await client.get_subscription(_SUBSCRIPTION)
        missing = await client.get_subscription('projects/me/subscriptions/other')

    assert found == _pubsub.Subscription(name=_SUBSCRIPTION, topic=_fake_pubsub.TOPIC)
    assert missing is None
    assert fake.requests[0].headers['Authorization'] == 'Bearer ya29.test'


async def test_PubSubClient__create_subscription() -> None:
    fake = _fake_pubsub.FakePubSub()

    async with fake.create_client() as client:
        await client.create_subscription(
            _SUBSCRIPTION,
            topic=_fake_pubsub.TOPIC,
            ack_deadline=timedelta(seconds=60),
            message_retention=timedelta(minutes=10),
            expire_after=timedelta(days=1),
        )

    assert json.loads(fake.requests[0].content) == {
        'topic': _fake_pubsub.TOPIC,
        'ackDeadlineSeconds': 60,
        'messageRetentionDuration': '600s',
        'expirationPolicy': {'ttl': '86400s'},
    }


async def test_PubSubClient__pull_and_acknowledge() -> None:
    fake = _fake_pubsub.FakePubSub()
    ack_id = fake.publish({'ts': '1785600001.000000'})

    async with fake.create_client() as client:
        messages = await client.pull(_SUBSCRIPTION)
        empty = await client.pull(_SUBSCRIPTION)
        await client.acknowledge(
            _SUBSCRIPTION, [message.ack_id for message in messages]
        )
        await client.acknowledge(_SUBSCRIPTION, [])

    assert [(message.ack_id, message.attributes) for message in messages] == [
        (ack_id, {'ts': '1785600001.000000'}),
    ]
    assert not empty
    assert fake.acked == [ack_id]
    assert len(fake.requests) == 3  # nothing to acknowledge sends nothing


async def test_PubSubClient__raises_errors() -> None:
    fake = _fake_pubsub.FakePubSub(failing=True)

    async with fake.create_client() as client:
        with pytest.raises(_pubsub.PubSubError, match='HTTP 503: down'):
            await client.pull(_SUBSCRIPTION)


async def test_PubSubClient__raises_network_errors() -> None:
    def handle(_request: httpx.Request) -> httpx.Response:
        raise httpx.ConnectError('refused')

    async def get_headers() -> dict[str, str]:
        return {'Authorization': 'Bearer ya29.test'}

    transport = httpx.MockTransport(handle)
    async with _pubsub.PubSubClient(get_headers, transport=transport) as client:
        with pytest.raises(_pubsub.PubSubError, match='refused'):
            await client.pull(_SUBSCRIPTION)


async def test_PubSubClient__raises_on_an_error_page() -> None:
    def handle(_request: httpx.Request) -> httpx.Response:
        return httpx.Response(502, text='<html>Bad Gateway</html>')

    async def get_headers() -> dict[str, str]:
        return {}

    transport = httpx.MockTransport(handle)
    async with _pubsub.PubSubClient(get_headers, transport=transport) as client:
        with pytest.raises(_pubsub.PubSubError, match='HTTP 502: Bad Gateway'):
            await client.pull(_SUBSCRIPTION)
