"""Each source type's one-pass mode, which a peek uses: Enhancement 0023.

Every source here polls once an hour, so one that went on after its first
poll would outlast the test's timeout."""

import asyncio
import botwatch
import json
import pytest
from . import _fake_github
from . import _fake_iam
from . import _fake_pubsub
from . import _fake_slack
from ._file_helpers import append
from ._file_helpers import create_include
from ._git_repo import MAIN
from ._git_repo import GitRepo
from ._pubsub_helpers import SUBSCRIPTION
from ._pubsub_helpers import TOPIC
from ._pubsub_helpers import create_fake
from ._pubsub_helpers import encode
from ._pubsub_helpers import quicken
from ._pubsub_helpers import started_engine
from ._run_helpers import create_ts
from botwatch import file
from botwatch import gcp_iam
from botwatch import git
from botwatch import github
from botwatch import pubsub
from botwatch import slack
from datetime import datetime
from datetime import timedelta
from datetime import timezone
from pathlib import Path
from pytest_mock import MockerFixture
from typing import Any

_HOUR = timedelta(hours=1)


async def _collect[StateT, EventT: botwatch.Event](
    source: botwatch.Source[StateT, EventT],
) -> list[botwatch.Update[StateT, EventT]]:
    """Every update ``source`` yields until it returns."""
    async with asyncio.timeout(2):
        return [update async for update in source]


def _ids(updates: list[botwatch.Update[Any, Any]]) -> list[list[str]]:
    return [[event.id for event in update.events] for update in updates]


@pytest.mark.parametrize('thread_ts', [None, create_ts(0)], ids=['top', 'thread'])
async def test_slack_watch__once__polls_once(thread_ts: str | None) -> None:
    fake = _fake_slack.FakeSlack()
    fake.post(create_ts(0))
    fake.post(create_ts(1), thread_ts=thread_ts)

    async with fake.create_client() as client:
        updates = await _collect(
            slack.watch(
                client,
                _fake_slack.CONVERSATION,
                state=slack.SlackState(after=create_ts(0)),
                thread_ts=thread_ts,
                poll_interval=_HOUR,
                active_poll_interval=_HOUR,
                once=True,
            ),
        )

    assert _ids(updates) == [[], [create_ts(1)]]


async def test_slack_watch__once__finds_nothing() -> None:
    fake = _fake_slack.FakeSlack()
    fake.post(create_ts(1))

    async with fake.create_client() as client:
        updates = await _collect(
            slack.watch(
                client,
                _fake_slack.CONVERSATION,
                state=slack.SlackState(after=create_ts(1)),
                poll_interval=_HOUR,
                active_poll_interval=_HOUR,
                once=True,
            ),
        )

    assert _ids(updates) == [[]]
    assert len(fake.requests) == 1  # one conversations.history call


async def test_github_watch__once__polls_once() -> None:
    fake = _fake_github.FakeGitHub(now=_fake_github.at(10))
    comment = fake.comment(5)

    async with fake.create_client() as client:
        updates = await _collect(
            github.watch(
                client,
                _fake_github.REPO,
                _fake_github.PULL,
                state=github.GitHubState(after=_fake_github.at(1)),
                poll_interval=_HOUR,
                once=True,
            ),
        )

    assert _ids(updates) == [[], [f'comment-{comment.id}']]


async def test_github_watch__once__finds_nothing() -> None:
    fake = _fake_github.FakeGitHub(now=_fake_github.at(10))

    async with fake.create_client() as client:
        updates = await _collect(
            github.watch(
                client,
                _fake_github.REPO,
                _fake_github.PULL,
                state=github.GitHubState(after=_fake_github.at(1)),
                poll_interval=_HOUR,
                once=True,
            ),
        )

    assert _ids(updates) == [[]]


async def test_file_watch__once__polls_once(tmp_path: Path) -> None:
    path = tmp_path / 'log.jsonl'
    offsets = append(path, {'n': 1}, {'n': 2})

    updates = await _collect(
        file.watch(
            str(path),
            state=file.FileState(offset=offsets[1]),
            poll_interval=_HOUR,
            once=True,
        ),
    )

    assert _ids(updates) == [[], [f'0:{offsets[1]}']]


async def test_file_watch__once__finds_nothing(tmp_path: Path) -> None:
    path = tmp_path / 'log.jsonl'
    append(path, {'n': 1})

    updates = await _collect(
        file.watch(str(path), state=None, poll_interval=_HOUR, once=True),
    )

    assert _ids(updates) == [[]]


async def test_file_watch__once__reports_what_it_held(tmp_path: Path) -> None:
    path = tmp_path / 'log.jsonl'
    offset = append(path, {'n': 1})[0]
    held_since = datetime.now(timezone.utc) - timedelta(minutes=1)

    updates = await _collect(
        file.watch(
            str(path),
            state=file.FileState(offset=offset, held_since=held_since),
            poll_interval=_HOUR,
            once=True,
        ),
    )

    assert _ids(updates) == [[], [f'0:{offset}']]


async def test_git_watch__once__polls_once(tmp_path: Path) -> None:
    repo = GitRepo.create(tmp_path / 'repo')
    base = repo.commit('base')
    landed = repo.commit('landed')

    updates = await _collect(
        git.watch(
            str(repo.path),
            MAIN,
            state=git.GitState(cursor=base),
            poll_interval=_HOUR,
            once=True,
        ),
    )

    assert _ids(updates) == [[], [landed]]


async def test_git_watch__once__finds_nothing(tmp_path: Path) -> None:
    repo = GitRepo.create(tmp_path / 'repo')
    repo.commit('base')

    updates = await _collect(
        git.watch(str(repo.path), MAIN, state=None, poll_interval=_HOUR, once=True),
    )

    assert _ids(updates) == [[]]


@pytest.mark.parametrize('resource', [_fake_iam.PROJECT, _fake_iam.BUCKET])
async def test_gcp_iam_watch__once__polls_once(resource: str) -> None:
    fake = _fake_iam.FakeIam()
    fake.grant(resource, _fake_iam.VIEWER)

    async with fake.create_client() as client:
        updates = await _collect(
            gcp_iam.watch(
                client,
                resource,
                state=gcp_iam.IamState(),
                poll_interval=_HOUR,
                once=True,
            ),
        )

    digest = gcp_iam.Binding(
        role=_fake_iam.VIEWER,
        member=_fake_iam.MEMBER,
    ).compute_digest()
    assert _ids(updates) == [[], [f'added:1:{digest}']]
    assert len(fake.requests) == 1


async def test_gcp_iam_watch__once__baselines_with_one_call() -> None:
    fake = _fake_iam.FakeIam()
    fake.grant(_fake_iam.BUCKET, _fake_iam.VIEWER)

    async with fake.create_client() as client:
        updates = await _collect(
            gcp_iam.watch(
                client,
                _fake_iam.BUCKET,
                state=None,
                poll_interval=_HOUR,
                once=True,
            ),
        )

    assert _ids(updates) == [[]]
    assert len(fake.requests) == 1


async def test_gcp_iam_watch__once__finds_nothing() -> None:
    fake = _fake_iam.FakeIam()

    async with fake.create_client() as client:
        updates = await _collect(
            gcp_iam.watch(
                client,
                _fake_iam.PROJECT,
                state=gcp_iam.IamState(),
                poll_interval=_HOUR,
                once=True,
            ),
        )

    assert _ids(updates) == [[]]
    assert len(fake.requests) == 1


@pytest.fixture(name='quick')
def _quick(mocker: MockerFixture) -> None:
    quicken(mocker)


def _started(seconds_ago: float) -> pubsub.PubSubState:
    return pubsub.PubSubState(
        started=datetime.now(timezone.utc) - timedelta(seconds=seconds_ago),
    )


@pytest.mark.usefixtures('quick')
async def test_pubsub_watch__once__reports_without_acknowledging() -> None:
    fake = create_fake()
    message_id = fake.publish_message(encode({'n': 1}))

    async with started_engine(fake) as engine:
        updates = await _collect(
            pubsub.watch(
                engine,
                SUBSCRIPTION,
                state=_started(60),
                topic=TOPIC,
                once=True,
            ),
        )

    assert _ids(updates) == [[], [message_id]]
    assert not fake.acked_messages
    assert (['ack-1'], 0) in fake.deadlines  # handed back as it closed
    assert not fake.is_leased(message_id)


@pytest.mark.usefixtures('quick')
async def test_pubsub_watch__once__pulls_past_what_it_drops() -> None:
    fake = create_fake()
    old = fake.publish_message(
        encode('old'),
        publish_time=datetime.now(timezone.utc) - timedelta(hours=1),
    )
    dropped = fake.publish_message(encode('dropped'), {'type': 'noise'})
    pulls: list[str] = []

    def publish_after_the_first_pull(verb: str) -> None:
        pulls.extend([verb] if verb == 'pull' else [])
        if pulls == ['pull'] and verb == 'pull':
            fake.publish_message(encode('kept'), {'type': 'alert'})

    fake.after_request = publish_after_the_first_pull

    async with started_engine(fake) as engine:
        updates = await _collect(
            pubsub.watch(
                engine,
                SUBSCRIPTION,
                state=_started(60),
                topic=TOPIC,
                include=create_include({'attributes.type': 'alert'}),
                once=True,
            ),
        )

    assert [[event.data for event in update.events] for update in updates] == [
        [],
        ['kept'],
    ]
    assert len(pulls) == 2
    assert fake.acked_messages == [old, dropped]


@pytest.mark.usefixtures('quick')
async def test_pubsub_watch__once__ends_on_an_empty_pull() -> None:
    fake = create_fake()

    async with started_engine(fake) as engine:
        updates = await _collect(
            pubsub.watch(engine, SUBSCRIPTION, state=None, topic=TOPIC, once=True),
        )

    pulls = [
        json.loads(request.content)
        for request in fake.requests
        if request.url.path.endswith(':pull')
    ]
    assert _ids(updates) == [[]]
    assert pulls == [{'maxMessages': 100, 'returnImmediately': True}]


@pytest.mark.usefixtures('quick')
async def test_pubsub_watch__once__never_creates_a_subscription() -> None:
    fake = _fake_pubsub.FakePubSub()

    async with started_engine(fake) as engine:
        with pytest.raises(pubsub.MissingSubscriptionError):
            await _collect(
                pubsub.watch(engine, SUBSCRIPTION, state=None, topic=TOPIC, once=True),
            )

    assert [request.method for request in fake.requests] == ['GET']
    assert not fake.subscriptions


@pytest.mark.usefixtures('quick')
async def test_pubsub_watch__once__never_pulls_with_a_dead_letter_policy() -> None:
    fake = create_fake(dead_letters={SUBSCRIPTION})
    fake.publish_message(encode({'n': 1}))

    async with started_engine(fake) as engine:
        with pytest.raises(pubsub.DeadLetterPolicyError):
            await _collect(
                pubsub.watch(
                    engine,
                    SUBSCRIPTION,
                    state=_started(60),
                    topic=TOPIC,
                    once=True,
                ),
            )

    assert [request.method for request in fake.requests] == ['GET']


@pytest.mark.usefixtures('quick')
async def test_feed__never_creates_a_subscription_it_may_not() -> None:
    fake = _fake_pubsub.FakePubSub()

    async with started_engine(fake) as engine:
        feed = engine.feed(SUBSCRIPTION, topic=TOPIC, may_create=False)
        with pytest.raises(pubsub.MissingSubscriptionError, match='never creates'):
            await feed.open()

    assert [request.method for request in fake.requests] == ['GET']
    assert not fake.subscriptions
