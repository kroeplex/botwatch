import httpx
import json
import pytest
from . import _fake_pubsub
from botwatch import _gcp
from botwatch import _pubsub
from datetime import datetime
from datetime import timedelta
from datetime import timezone

_SUBSCRIPTION = _fake_pubsub.SUBSCRIPTION


async def test_PubSubClient__get_subscription() -> None:
    fake = _fake_pubsub.FakePubSub(subscriptions={_SUBSCRIPTION: _fake_pubsub.TOPIC})

    async with fake.create_client() as client:
        found = await client.get_subscription(_SUBSCRIPTION)
        missing = await client.get_subscription('projects/me/subscriptions/other')

    assert found is not None
    assert (found.name, found.topic) == (_SUBSCRIPTION, _fake_pubsub.TOPIC)
    assert found.date is not None
    assert abs(found.date - fake.now()) < timedelta(seconds=2)  # whole seconds
    assert missing is None
    assert fake.requests[0].headers['Authorization'] == 'Bearer ya29.test'


async def test_PubSubClient__calls_the_base_url_given() -> None:
    fake = _fake_pubsub.FakePubSub(subscriptions={_SUBSCRIPTION: _fake_pubsub.TOPIC})

    async with fake.create_client(base_url='http://127.0.0.1:8004/v1') as client:
        found = await client.get_subscription(_SUBSCRIPTION)

    assert found is not None
    assert [str(request.url) for request in fake.requests] == [
        f'http://127.0.0.1:8004/v1/{_SUBSCRIPTION}',
    ]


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


async def test_PubSubClient__pull__reads_each_message() -> None:
    fake = _fake_pubsub.FakePubSub()
    published = datetime(2026, 8, 1, 16, 0, 0, 123456, tzinfo=timezone.utc)
    message_id = fake.publish_message(
        b'{"state": "open"}',
        {'type': 'alert'},
        publish_time=published,
    )
    fake.publish_message(b'second')

    async with fake.create_client() as client:
        [message] = await client.pull(_SUBSCRIPTION, max_messages=1)

    assert json.loads(fake.requests[0].content) == {'maxMessages': 1}
    assert (
        message.message_id,
        message.publish_time,
        message.data,
        message.attributes,
    ) == (message_id, published, b'{"state": "open"}', {'type': 'alert'})


async def test_PubSubClient__modify_ack_deadline() -> None:
    fake = _fake_pubsub.FakePubSub()
    message_id = fake.publish_message(b'x')

    async with fake.create_client() as client:
        [message] = await client.pull(_SUBSCRIPTION)
        await client.modify_ack_deadline(
            _SUBSCRIPTION,
            [message.ack_id],
            timedelta(seconds=60),
        )
        leased = fake.is_leased(message_id)
        await client.modify_ack_deadline(_SUBSCRIPTION, [message.ack_id], timedelta(0))
        await client.modify_ack_deadline(_SUBSCRIPTION, [], timedelta(0))
        [again] = await client.pull(_SUBSCRIPTION)

    assert leased
    assert fake.deadlines == [([message.ack_id], 60), ([message.ack_id], 0)]
    assert again.message_id == message_id
    assert again.ack_id != message.ack_id


async def test_PubSubClient__refreshes_rejected_credentials() -> None:
    fake = _fake_pubsub.FakePubSub(fail_next=1, fail_status=401)

    async with fake.create_client() as client:
        with pytest.raises(_pubsub.PubSubError) as raised:
            await client.pull(_SUBSCRIPTION)
        await client.pull(_SUBSCRIPTION)
        await client.pull(_SUBSCRIPTION)

    assert raised.value.status == 401
    assert fake.refreshes == 1  # only the call after the 401


async def test_PubSubClient__raises_errors() -> None:
    fake = _fake_pubsub.FakePubSub(failing=True)

    async with fake.create_client() as client:
        with pytest.raises(_pubsub.PubSubError, match='HTTP 503: down') as raised:
            await client.pull(_SUBSCRIPTION)

    assert raised.value.status == 503


async def test_PubSubClient__raises_network_errors() -> None:
    def handle(_request: httpx.Request) -> httpx.Response:
        raise httpx.ConnectError('refused')

    async def get_headers(  # pylint: disable=unused-argument
        *,
        refresh: bool = False,
    ) -> dict[str, str]:
        return {'Authorization': 'Bearer ya29.test'}

    transport = httpx.MockTransport(handle)
    async with _pubsub.PubSubClient(get_headers, transport=transport) as client:
        with pytest.raises(_pubsub.PubSubError, match='refused') as raised:
            await client.pull(_SUBSCRIPTION)

    assert raised.value.status is None


async def test_PubSubClient__raises_a_failed_refresh_as_transient() -> None:
    async def get_headers(*, refresh: bool = False) -> dict[str, str]:
        raise _gcp.CredentialsError('credentials: refresh failed')

    async with _pubsub.PubSubClient(get_headers) as client:
        with pytest.raises(_pubsub.PubSubError, match='refresh failed') as raised:
            await client.pull(_SUBSCRIPTION)

    assert raised.value.status is None
    assert not isinstance(raised.value, _pubsub.MissingCredentialsError)


async def test_PubSubClient__raises_on_an_error_page() -> None:
    def handle(_request: httpx.Request) -> httpx.Response:
        return httpx.Response(502, text='<html>Bad Gateway</html>')

    async def get_headers(  # pylint: disable=unused-argument
        *,
        refresh: bool = False,
    ) -> dict[str, str]:
        return {}

    transport = httpx.MockTransport(handle)
    async with _pubsub.PubSubClient(get_headers, transport=transport) as client:
        with pytest.raises(_pubsub.PubSubError, match='HTTP 502: Bad Gateway'):
            await client.pull(_SUBSCRIPTION)
