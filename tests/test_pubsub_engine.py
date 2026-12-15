import asyncio
import json
import logging
import pytest
from . import _fake_pubsub
from ._pubsub_helpers import SUBSCRIPTION
from ._pubsub_helpers import TOPIC
from ._pubsub_helpers import create_fake
from ._pubsub_helpers import quicken
from ._pubsub_helpers import started_engine
from ._pubsub_helpers import until
from botwatch import _gcp
from botwatch import pubsub
from botwatch.pubsub import _engine
from datetime import timedelta
from pytest_mock import MockerFixture


@pytest.fixture(autouse=True)
def _quick(mocker: MockerFixture) -> None:
    quicken(mocker)


async def test_Feed__open__returns_pubsubs_clock() -> None:
    fake = create_fake(skew=timedelta(hours=1))

    async with started_engine(fake) as engine:
        opened = await engine.feed(SUBSCRIPTION, topic=TOPIC).open()

    # The Date header is in whole seconds.
    assert abs(opened - fake.now()) < timedelta(seconds=2)
    assert not any(request.method == 'PUT' for request in fake.requests)


async def test_Feed__open__creates_a_missing_subscription() -> None:
    fake = _fake_pubsub.FakePubSub()

    async with started_engine(fake) as engine:
        await engine.feed(SUBSCRIPTION, topic=TOPIC).open()

    created = next(request for request in fake.requests if request.method == 'PUT')
    assert json.loads(created.content) == {
        'topic': TOPIC,
        'ackDeadlineSeconds': 60,
        'messageRetentionDuration': '604800s',  # 7 days
        'expirationPolicy': {'ttl': '2678400s'},  # 31 days
    }
    assert fake.subscriptions == {SUBSCRIPTION: TOPIC}


@pytest.mark.parametrize(
    ('fake', 'topic', 'error', 'message'),
    [
        (
            _fake_pubsub.FakePubSub(),
            None,
            pubsub.MissingSubscriptionError,
            'does not exist',
        ),
        (
            _fake_pubsub.FakePubSub(
                subscriptions={SUBSCRIPTION: 'projects/a/topics/b'}
            ),
            TOPIC,
            pubsub.WrongTopicError,
            'attached to projects/a/topics/b',
        ),
        (create_fake(failing=True, fail_status=403), TOPIC, pubsub.PubSubError, '403'),
        (create_fake(failing=True, fail_status=404), TOPIC, pubsub.PubSubError, '404'),
        (create_fake(failing=True, fail_status=400), TOPIC, pubsub.PubSubError, '400'),
        (
            _fake_pubsub.FakePubSub(
                fail_verbs={'create'}, failing=True, fail_status=403
            ),
            TOPIC,
            pubsub.PubSubError,
            '403',
        ),
    ],
    ids=['missing', 'another_topic', '403', '404', '400', 'create_forbidden'],
)
async def test_Feed__open__fails_on_lasting_errors(
    fake: _fake_pubsub.FakePubSub,
    topic: str | None,
    error: type[Exception],
    message: str,
) -> None:
    downs: list[tuple[str, str]] = []

    async with started_engine(fake, downs) as engine:
        with pytest.raises(error, match=message):
            await engine.feed(SUBSCRIPTION, topic=topic).open()

    assert not downs


async def test_Feed__open__retries_a_create_another_caller_won() -> None:
    fake = _fake_pubsub.FakePubSub()
    downs: list[tuple[str, str]] = []

    def create_meanwhile(verb: str) -> None:
        if verb == 'get':  # another caller creates it once this one has looked
            fake.subscriptions.setdefault(SUBSCRIPTION, TOPIC)

    fake.after_request = create_meanwhile

    async with started_engine(fake, downs) as engine:
        await engine.feed(SUBSCRIPTION, topic=TOPIC).open()

    # The create conflicted, since it existed by then, and the retry found it.
    assert [request.method for request in fake.requests] == ['GET', 'PUT', 'GET']
    assert not downs


async def test_Feed__open__goes_down_and_keeps_trying(mocker: MockerFixture) -> None:
    mocker.patch.object(_engine, 'OPEN_TIMEOUT', timedelta(seconds=0.1))
    fake = create_fake(failing=True)
    downs: list[tuple[str, str]] = []

    async with started_engine(fake, downs) as engine:
        opening = asyncio.create_task(engine.feed(SUBSCRIPTION, topic=TOPIC).open())
        await until(lambda: downs)
        assert not opening.done()
        fake.failing = False
        await opening

    assert len(downs) == 1
    subscription, error = downs[0]
    assert subscription == SUBSCRIPTION
    assert 'not open within' in error and 'HTTP 503' in error


async def test_Feed__open__retries_a_blip_without_going_down() -> None:
    fake = create_fake(fail_next=2)
    downs: list[tuple[str, str]] = []

    async with started_engine(fake, downs) as engine:
        await engine.feed(SUBSCRIPTION, topic=TOPIC).open()

    assert not downs
    assert len(fake.requests) == 3


async def test_Feed__pull__leases_what_it_pulls(mocker: MockerFixture) -> None:
    mocker.patch.object(_engine, 'RENEW_EVERY', timedelta(seconds=0.05))
    fake = create_fake()
    message_id = fake.publish_message(b'x')

    async with started_engine(fake) as engine:
        feed = engine.feed(SUBSCRIPTION, topic=TOPIC)
        await feed.open()
        [message] = await feed.pull()
        # Set at once, whatever the subscription's own deadline, then renewed.
        await until(lambda: len(fake.deadlines) >= 3)

        assert all(
            deadline == ([message.ack_id], 60) for deadline in fake.deadlines[:3]
        )
        assert fake.is_leased(message_id)

        feed.acknowledge([message.ack_id])
        await until(lambda: message_id in fake.acked_messages)
        renewals = len(fake.deadlines)
        await asyncio.sleep(0.15)

        assert len(fake.deadlines) == renewals  # nothing left to renew


async def test_Feed__close__hands_back_after_a_renewal_in_flight(
    mocker: MockerFixture,
) -> None:
    mocker.patch.object(_engine, 'RENEW_EVERY', timedelta(seconds=0.02))
    fake = create_fake()
    fake.publish_message(b'x')

    async with started_engine(fake) as engine:
        feed = engine.feed(SUBSCRIPTION, topic=TOPIC)
        await feed.open()
        [message] = await feed.pull()
        await until(lambda: fake.deadlines)  # the lease has landed
        fake.lease_gate = asyncio.Event()
        landed = len(fake.deadlines)
        requested = len(fake.requests)
        await until(lambda: len(fake.requests) > requested)  # a renewal is in flight
        feed.close()
        await asyncio.sleep(0.05)
        fake.lease_gate.set()
        # The renewal, and the hand-back, whichever lands first.
        await until(lambda: len(fake.deadlines) >= landed + 2)

    assert fake.deadlines[landed:] == [
        ([message.ack_id], 60),
        ([message.ack_id], 0),
    ]


async def test_Feed__close__hands_back_what_it_leased() -> None:
    fake = create_fake()
    kept = fake.publish_message(b'kept')
    handed_back = fake.publish_message(b'handed back')

    async with started_engine(fake) as engine:
        feed = engine.feed(SUBSCRIPTION, topic=TOPIC)
        await feed.open()
        messages = await feed.pull()
        feed.acknowledge([message.ack_id for message in messages[:1]])
        feed.close()

    assert fake.acked_messages == [kept]
    assert fake.deadlines[-1] == ([messages[1].ack_id], 0)
    assert not fake.is_leased(handed_back)
    assert list(fake.messages) == [handed_back]


async def test_Feed__pull__caps_what_it_holds(mocker: MockerFixture) -> None:
    mocker.patch.object(_engine, 'MAX_OUTSTANDING', 3)
    fake = create_fake()
    for number in range(5):
        fake.publish_message(str(number).encode())

    async with started_engine(fake) as engine:
        feed = engine.feed(SUBSCRIPTION, topic=TOPIC)
        await feed.open()
        assert not feed.is_full
        first = await feed.pull()
        assert feed.is_full
        feed.acknowledge([first[0].ack_id])
        second = await feed.pull()

    assert [len(first), len(second)] == [3, 1]
    assert [
        json.loads(request.content)['maxMessages']
        for request in fake.requests
        if request.url.path.endswith(':pull')
    ] == [3, 1]


async def test_Feed__pull__waits_no_longer_than_asked() -> None:
    fake = create_fake(hold=0.3)

    async with started_engine(fake) as engine:
        feed = engine.feed(SUBSCRIPTION, topic=TOPIC)
        await feed.open()
        empty = await feed.pull(0.05)
        # The pull carries on, and its message comes with the next call.
        message_id = fake.publish_message(b'later')
        [message] = await feed.pull()

    assert not empty
    assert message.message_id == message_id
    assert sum(request.url.path.endswith(':pull') for request in fake.requests) == 1


async def test_Feed__pull__goes_down_and_comes_back(mocker: MockerFixture) -> None:
    mocker.patch.object(_engine, 'DOWN_AFTER', timedelta(seconds=0.1))
    fake = create_fake()
    downs: list[tuple[str, str]] = []

    async with started_engine(fake, downs) as engine:
        feed = engine.feed(SUBSCRIPTION, topic=TOPIC)
        await feed.open()
        fake.failing = True
        pulling = asyncio.create_task(feed.pull())
        await until(lambda: downs)
        message_id = fake.publish_message(b'after the outage')
        fake.failing = False
        [message] = await pulling

    assert message.message_id == message_id
    assert len(downs) == 1
    subscription, error = downs[0]
    assert subscription == SUBSCRIPTION
    assert 'HTTP 503' in error


async def test_Feed__pull__stays_up_through_a_blip(mocker: MockerFixture) -> None:
    mocker.patch.object(_engine, 'DOWN_AFTER', timedelta(seconds=0.2))
    fake = create_fake(hold=0.3)  # held longer than DOWN_AFTER
    downs: list[tuple[str, str]] = []

    async with started_engine(fake, downs) as engine:
        feed = engine.feed(SUBSCRIPTION, topic=TOPIC)
        await feed.open()
        pulling = asyncio.create_task(feed.pull())
        await asyncio.sleep(0.4)
        fake.fail_next = 1
        await asyncio.sleep(0.4)
        fake.publish_message(b'x')
        await pulling

    assert not downs


async def test_Feed__pull__fails_on_a_lasting_error() -> None:
    fake = create_fake()
    downs: list[tuple[str, str]] = []

    async with started_engine(fake, downs) as engine:
        feed = engine.feed(SUBSCRIPTION, topic=TOPIC)
        await feed.open()
        fake.failing = True
        fake.fail_status = 403
        with pytest.raises(pubsub.PubSubError, match='403'):
            await feed.pull()

    assert not downs


async def test_Feed__pull__fails_only_after_a_few_401s_in_a_row() -> None:
    fake = create_fake(fail_status=401)

    async with started_engine(fake) as engine:
        feed = engine.feed(SUBSCRIPTION, topic=TOPIC)
        await feed.open()
        fake.fail_next = _gcp.MAX_AUTH_FAILURES - 1
        message_id = fake.publish_message(b'x')
        [message] = await feed.pull()
        refreshes = fake.refreshes
        fake.failing = True
        with pytest.raises(pubsub.PubSubError, match='401'):
            await feed.pull()
        failed_after = fake.refreshes - refreshes

    assert message.message_id == message_id
    # Each 401 refreshes the credentials for the next call.
    assert refreshes == _gcp.MAX_AUTH_FAILURES - 1
    assert failed_after == _gcp.MAX_AUTH_FAILURES - 1


@pytest.mark.parametrize(
    ('missing', 'is_open'),
    [(_gcp.MAX_AUTH_FAILURES - 1, True), (_gcp.MAX_AUTH_FAILURES, False)],
    ids=['found_again', 'missing'],
)
async def test_Feed__open__fails_only_after_missing_credentials_a_few_times(
    missing: int,
    is_open: bool,
) -> None:
    fake = create_fake(missing_credentials=missing)

    async with started_engine(fake) as engine:
        feed = engine.feed(SUBSCRIPTION, topic=TOPIC)
        if is_open:
            await feed.open()
        else:
            with pytest.raises(pubsub.MissingCredentialsError):
                await feed.open()

    assert fake.missing_credentials == 0
    assert len(fake.requests) == int(is_open)


async def test_Feed__acknowledge__logs_a_failure(
    caplog: pytest.LogCaptureFixture,
) -> None:
    fake = create_fake(failing=True, fail_verbs={'acknowledge'}, fail_status=400)
    fake.publish_message(b'x')

    with caplog.at_level(logging.WARNING):
        async with started_engine(fake) as engine:
            feed = engine.feed(SUBSCRIPTION, topic=TOPIC)
            await feed.open()
            [message] = await feed.pull()
            feed.acknowledge([message.ack_id])

    assert 'cannot acknowledge' in caplog.text
    assert 'HTTP 400' in caplog.text
    assert not fake.acked_messages


async def test_PubSubEngine__aclose__drains_acknowledgements() -> None:
    fake = create_fake(hold=0.3)
    message_id = fake.publish_message(b'x')

    async with started_engine(fake) as engine:
        feed = engine.feed(SUBSCRIPTION, topic=TOPIC)
        await feed.open()
        [message] = await feed.pull()
        feed.acknowledge([message.ack_id])  # and close at once

    assert fake.acked_messages == [message_id]
