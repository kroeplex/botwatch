"""A peek, in process: Enhancement 0023."""

import asyncio
import contextlib
import dataclasses
import io
import pytest
import sys
import time
from . import _fake_github
from . import _fake_iam
from . import _fake_pubsub
from . import _fake_slack
from . import _pubsub_helpers
from ._file_helpers import append
from ._git_repo import MAIN
from ._git_repo import GitRepo
from ._peek_helpers import create_hanging_slack
from ._peek_helpers import peek
from ._peek_helpers import summarize
from ._pubsub_helpers import KEY as PUBSUB_KEY
from ._pubsub_helpers import SOURCE as PUBSUB
from ._pubsub_helpers import create_fake
from ._pubsub_helpers import encode
from ._pubsub_helpers import list_reported
from ._pubsub_helpers import quicken
from ._run_helpers import create_clients
from ._run_helpers import create_posted
from ._run_helpers import create_ts
from ._run_helpers import read_records
from ._run_helpers import run
from botwatch import _config
from botwatch import _peek
from botwatch import _state
from botwatch import file
from botwatch import gcp_iam
from botwatch import git
from botwatch import github
from botwatch import pubsub
from botwatch import slack
from botwatch.pubsub import _engine
from collections.abc import AsyncIterator
from datetime import datetime
from datetime import timedelta
from datetime import timezone
from pathlib import Path
from pytest_mock import MockerFixture

_HOUR = timedelta(hours=1)

_TOP = _config.SlackSourceConfig(
    type='slack',
    conversation=_fake_slack.CONVERSATION,
    poll_interval=_HOUR,
    active_poll_interval=_HOUR,
)

_THREAD = _TOP.model_copy(update={'thread_ts': create_ts(0)})

_PULL_REQUEST = _config.GitHubSourceConfig(
    type='github',
    repo=_fake_github.REPO,
    pull=_fake_github.PULL,
    poll_interval=_HOUR,
)


@pytest.fixture(autouse=True)
def _quick(mocker: MockerFixture) -> None:
    quicken(mocker)


def _config_of(*sources: _config.SourceConfig) -> _config.Config:
    """A config whose run would wait an hour for its first event."""
    return _config.Config(
        quiet_timeout=_HOUR,
        linger=timedelta(0),
        sources=sources,
    )


def _at(
    position: str,
    *others: tuple[_config.SourceKey, _config.SourceState],
) -> _state.StateFile:
    """A state whose top level is after ``position``, with ``others``."""
    return _state.StateFile(
        sources={_TOP.key: slack.SlackState(after=position), **dict(others)},
        next_seq=100,
    )


def _pubsub_started(seconds_ago: float = 60) -> pubsub.PubSubState:
    return pubsub.PubSubState(
        started=datetime.now(timezone.utc) - timedelta(seconds=seconds_ago),
    )


async def test_peek_once__finds_a_new_message() -> None:
    fake = _fake_slack.FakeSlack()
    fake.post(create_ts(0))
    fake.post(create_ts(1))
    config = _config_of(_TOP)
    state = _at(create_ts(0))

    outcome, records = await peek(config, state, fake_slack=fake)
    async with fake.create_client() as client:
        _, out = await run(
            config.model_copy(update={'quiet_timeout': timedelta(seconds=0.2)}),
            state,
            client,
        )

    assert outcome == 'woken'
    assert summarize(records) == [
        (None, False, True, _TOP.key, 'slack.message_posted'),
    ]
    assert 'seq' not in records[0]
    assert records[0]['event']['id'] == create_ts(1)
    assert read_records(out) == [
        (_TOP.key, 'slack.message_posted', create_ts(1)),
    ]


async def test_peek_once__settles_on_a_waking_replay_before_any_source() -> None:
    fake_slack = _fake_slack.FakeSlack()
    fake_github = _fake_github.FakeGitHub()
    fake_pubsub = create_fake()
    state = _at(create_ts(0)).model_copy(
        update={
            'buffer': (
                _state.Buffered(
                    seq=98,
                    source=_TOP.key,
                    replayed=True,
                    event=create_posted(create_ts(1)),
                ),
                _state.Buffered(
                    seq=99,
                    source=_TOP.key,
                    event=create_posted(create_ts(2)),
                ),
            ),
        },
    )
    config = _config_of(_TOP, _PULL_REQUEST, PUBSUB)

    outcome, records = await peek(
        config,
        state,
        fake_slack=fake_slack,
        fake_github=fake_github,
        fake_pubsub=fake_pubsub,
    )
    async with fake_slack.create_client() as client:
        _, out = await run(
            _config_of(_TOP).model_copy(
                update={'quiet_timeout': timedelta(seconds=0.2)},
            ),
            state,
            client,
        )

    assert outcome == 'woken'
    assert summarize(records) == [
        (98, True, False, _TOP.key, 'slack.message_posted'),
        (99, True, True, _TOP.key, 'slack.message_posted'),
    ]
    assert not fake_slack.requests
    assert not fake_github.requests
    assert not fake_pubsub.requests
    assert '"seq":99,"replay":true,"wake":true' in out.getvalue()


async def test_peek_once__looks_past_replays_that_ride_along() -> None:
    fake = _fake_slack.FakeSlack()
    fake.post(create_ts(0))
    state = _at(create_ts(0)).model_copy(
        update={
            'buffer': (
                _state.Buffered(
                    seq=99,
                    source=_TOP.key,
                    replayed=True,
                    event=create_posted(create_ts(0)),
                ),
            ),
        },
    )

    outcome, records = await peek(_config_of(_TOP), state, fake_slack=fake)

    assert outcome == 'nothing'
    assert summarize(records) == [(99, True, False, _TOP.key, 'slack.message_posted')]
    assert fake.requests  # it looked


async def test_peek_once__finds_nothing_at_once(tmp_path: Path) -> None:
    fake_slack = _fake_slack.FakeSlack()
    fake_slack.post(create_ts(0))
    fake_slack.post(create_ts(1), thread_ts=create_ts(0))
    path = tmp_path / 'log.jsonl'
    offset = append(path, {'n': 1})[0]
    repo = GitRepo.create(tmp_path / 'repo')
    base = repo.commit('base')
    file_source = _config.FileSourceConfig(
        type='file',
        path=str(path),
        poll_interval=_HOUR,
    )
    git_source = _config.GitSourceConfig(
        type='git',
        repo=str(repo.path),
        ref=MAIN,
        poll_interval=_HOUR,
    )
    fake_github = _fake_github.FakeGitHub(now=_fake_github.at(10))
    fake_github.comment(1)  # before the source's position
    state = _at(
        create_ts(0),
        (_THREAD.key, slack.SlackState(after=create_ts(1))),
        (_PULL_REQUEST.key, github.GitHubState(after=_fake_github.at(5))),
        (file_source.key, file.FileState(offset=offset + len('{"n": 1}\n'))),
        (git_source.key, git.GitState(cursor=base)),
        (PUBSUB_KEY, _pubsub_started()),
    )
    started = time.monotonic()

    outcome, records = await peek(
        _config_of(_TOP, _THREAD, _PULL_REQUEST, file_source, git_source, PUBSUB),
        state,
        fake_slack=fake_slack,
        fake_github=fake_github,
        fake_pubsub=create_fake(),
    )

    # Had any source waited for its next poll, or been cut off, the outcome
    # would be "incomplete".
    assert outcome == 'nothing'
    assert not records
    assert time.monotonic() - started < 3


async def test_peek_once__skips_what_a_run_excludes() -> None:
    fake = _fake_slack.FakeSlack()
    fake.post(create_ts(0))
    fake.post(create_ts(1), user='U0123BOT')
    source = _TOP.model_copy(
        update={'exclude': (slack.ExcludeRule(user='U0123BOT'),)},
    )

    outcome, records = await peek(
        _config_of(source), _at(create_ts(0)), fake_slack=fake
    )

    assert outcome == 'nothing'
    assert not records


async def test_peek_once__reports_a_failure_as_a_run_does() -> None:
    other = _TOP.model_copy(update={'conversation': 'C0NOTFOUND'})

    outcome, records = await peek(_config_of(other), _state.StateFile())

    assert outcome == 'incomplete'
    assert summarize(records) == [
        (None, False, False, other.key, 'botwatch.source_failed'),
    ]
    assert 'channel_not_found' in records[0]['event']['error']


async def test_peek_once__reports_a_source_it_could_not_finish() -> None:
    timeout = timedelta(seconds=0.3)
    started = time.monotonic()

    outcome, records = await peek(
        _config_of(_TOP),
        _at(create_ts(0)),
        slack_client=create_hanging_slack(),
        timeout=timeout,
    )

    assert outcome == 'incomplete'
    assert summarize(records) == [
        (None, False, False, _TOP.key, 'botwatch.source_unchecked'),
    ]
    assert records[0]['event']['reason'] == 'timeout'
    assert time.monotonic() - started >= timeout.total_seconds()


async def test_peek_once__reports_a_pull_cut_off() -> None:
    fake = create_fake(hanging=True, hold=30.0)  # a pull that hangs

    outcome, records = await peek(
        _config_of(PUBSUB),
        _state.StateFile(sources={PUBSUB_KEY: _pubsub_started()}),
        fake_pubsub=fake,
        timeout=timedelta(seconds=0.3),
    )

    assert outcome == 'incomplete'
    assert summarize(records) == [
        (None, False, False, PUBSUB_KEY, 'botwatch.source_unchecked'),
    ]
    assert records[0]['event']['reason'] == 'cut_off'


async def test_peek_once__reports_subscriptions_it_cannot_pull() -> None:
    lettered = 'projects/me/subscriptions/lettered'
    missing = 'projects/me/subscriptions/missing'
    fake = _fake_pubsub.FakePubSub(
        subscriptions={lettered: _pubsub_helpers.TOPIC},
        dead_letters={lettered},
    )
    fake.publish_message(encode({'n': 1}), subscription=lettered)
    sources = [
        PUBSUB.model_copy(update={'subscription': subscription})
        for subscription in [lettered, missing]
    ]

    outcome, records = await peek(
        _config_of(*sources),
        _state.StateFile(
            sources={source.key: _pubsub_started() for source in sources},
        ),
        fake_pubsub=fake,
    )

    assert outcome == 'incomplete'
    assert sorted(
        (record['source'], record['event']['reason']) for record in records
    ) == [
        (f'pubsub:{lettered}', 'dead_letter_policy'),
        (f'pubsub:{missing}', 'missing_subscription'),
    ]
    assert not [request for request in fake.requests if request.method != 'GET']
    assert fake.count_unacknowledged(lettered) == 1


async def test_peek_once__finds_at_once_what_a_delay_would_hold(
    tmp_path: Path,
) -> None:
    path = tmp_path / 'log.jsonl'
    offset = append(path, {'n': 1})[0]
    file_source = _config.FileSourceConfig(
        type='file',
        path=str(path),
        poll_interval=_HOUR,
        delay=_HOUR,
    )
    fake = create_fake()
    message_id = fake.publish_message(encode({'n': 2}))
    pubsub_source = PUBSUB.model_copy(update={'delay': _HOUR})
    state = _state.StateFile(
        sources={
            file_source.key: file.FileState(offset=offset),
            PUBSUB_KEY: _pubsub_started(),
        },
    )

    file_outcome, file_records = await peek(_config_of(file_source), state)
    pubsub_outcome, pubsub_records = await peek(
        _config_of(pubsub_source),
        state,
        fake_pubsub=fake,
    )

    assert file_outcome == 'woken'
    assert [record['event']['id'] for record in file_records] == [f'0:{offset}']
    assert pubsub_outcome == 'woken'
    assert list_reported(pubsub_records) == [message_id]


async def test_peek_once__hands_back_what_it_finds() -> None:
    fake = create_fake(ack_deadline=3600.0)
    message_id = fake.publish_message(encode({'n': 1}))
    state = _state.StateFile(sources={PUBSUB_KEY: _pubsub_started()})

    outcome, records = await peek(_config_of(PUBSUB), state, fake_pubsub=fake)
    is_leased = fake.is_leased(message_id)
    acked = list(fake.acked_messages)
    _, run_records = await _pubsub_helpers.run(
        _pubsub_helpers.create_config(quiet_timeout=timedelta(seconds=1)),
        state,
        fake,
    )

    assert outcome == 'woken'
    assert list_reported(records) == [message_id]
    assert not acked
    assert not is_leased  # handed back, though leases last an hour
    assert list_reported(run_records) == [message_id]
    assert [record['replay'] for record in run_records] == [False]


async def test_peek_once__acknowledges_what_a_run_would_drop() -> None:
    fake = create_fake()
    old = fake.publish_message(
        encode('old'),
        publish_time=datetime.now(timezone.utc) - timedelta(hours=1),
    )

    outcome, records = await peek(
        _config_of(PUBSUB),
        _state.StateFile(sources={PUBSUB_KEY: _pubsub_started()}),
        fake_pubsub=fake,
    )

    assert outcome == 'nothing'
    assert not records
    assert fake.acked_messages == [old]


async def test_peek_once__ends_at_the_first_wake() -> None:
    fake = create_fake()
    message_id = fake.publish_message(encode({'n': 1}))
    started = time.monotonic()

    outcome, records = await peek(
        _config_of(_TOP, PUBSUB),
        _at(create_ts(0), (PUBSUB_KEY, _pubsub_started())),
        slack_client=create_hanging_slack(),
        fake_pubsub=fake,
        timeout=timedelta(seconds=3),
    )

    assert outcome == 'woken'
    assert list_reported(records) == [message_id]
    assert len(records) == 1  # the Slack source isn't reported unchecked
    assert time.monotonic() - started < 2


@contextlib.asynccontextmanager
async def _peeking(
    config: _config.Config,
    state: _state.StateFile,
    fake: _fake_pubsub.FakePubSub,
    stop: asyncio.Event,
    *,
    slack_client: slack.SlackClient | None = None,
) -> AsyncIterator[tuple[asyncio.Task[_peek.Outcome], pubsub.PubSubEngine]]:
    """A peek running in a task of its own, on ``fake``, until ``stop``."""
    async with (
        slack_client or _fake_slack.FakeSlack().create_client() as slack_on,
        _fake_github.FakeGitHub().create_client() as github_client,
        fake.create_client() as pubsub_client,
    ):
        engine = pubsub.PubSubEngine(pubsub_client)
        peeking = asyncio.create_task(
            _peek.peek_once(
                config,
                state,
                clients=dataclasses.replace(
                    create_clients(slack_on, github_client),
                    pubsub=engine,
                ),
                out=io.StringIO(),
                stop=stop,
            ),
        )
        try:
            yield peeking, engine
        finally:
            peeking.cancel()
            with contextlib.suppress(asyncio.CancelledError):
                await peeking


def _has_called(fake: _fake_pubsub.FakePubSub, verb: str) -> bool:
    return any(request.url.path.endswith(f':{verb}') for request in fake.requests)


async def test_peek_once__stops_its_look_at_once() -> None:
    fake = create_fake(hanging=True, hold=30.0)
    stop = asyncio.Event()

    async with _peeking(
        _config_of(_TOP, PUBSUB),
        _at(create_ts(0), (PUBSUB_KEY, _pubsub_started())),
        fake,
        stop,
        slack_client=create_hanging_slack(),
    ) as (peeking, engine):
        await _pubsub_helpers.until(lambda: _has_called(fake, 'pull'))
        started = time.monotonic()
        stop.set()
        outcome = await peeking
        stopped = time.monotonic() - started

    assert outcome == 'stopped'
    assert stopped < 1
    assert engine.is_cut_off(_pubsub_helpers.SUBSCRIPTION)


async def test_peek_once__hands_back_in_full_when_stopped() -> None:
    fake = create_fake(lease_gate=asyncio.Event())
    message_id = fake.publish_message(encode({'n': 1}))
    stop = asyncio.Event()

    async with _peeking(
        _config_of(PUBSUB),
        _state.StateFile(sources={PUBSUB_KEY: _pubsub_started()}),
        fake,
        stop,
    ) as (peeking, _):
        # The message's lease is held up, and the hand-back waits for it.
        await _pubsub_helpers.until(lambda: _has_called(fake, 'modifyAckDeadline'))
        stop.set()
        await asyncio.sleep(0.1)
        is_handed_back_early = (['ack-1'], 0) in fake.deadlines
        assert fake.lease_gate is not None
        fake.lease_gate.set()
        outcome = await peeking

    assert outcome == 'stopped'
    assert not is_handed_back_early
    assert fake.deadlines[-1] == (['ack-1'], 0)  # after the lease
    assert not fake.is_leased(message_id)
    assert not fake.acked_messages


async def test_peek_once__finds_nothing_where_pulls_would_be_held_open() -> None:
    fake = create_fake(hold=30.0)  # an empty pull is held open, unless told not to
    started = time.monotonic()

    outcome, records = await peek(
        _config_of(PUBSUB),
        _state.StateFile(sources={PUBSUB_KEY: _pubsub_started()}),
        fake_pubsub=fake,
    )

    assert outcome == 'nothing'
    assert not records
    assert time.monotonic() - started < 2


async def test_peek_once__reports_a_wait_to_pull_again_as_a_timeout(
    mocker: MockerFixture,
) -> None:
    mocker.patch.object(_engine, '_RETRY_PAUSE', timedelta(seconds=30))
    fake = create_fake(failing=True, fail_verbs={'pull'})

    outcome, records = await peek(
        _config_of(PUBSUB),
        _state.StateFile(sources={PUBSUB_KEY: _pubsub_started()}),
        fake_pubsub=fake,
        timeout=timedelta(seconds=0.3),
    )

    assert outcome == 'incomplete'
    assert [record['event']['reason'] for record in records] == ['timeout']
    assert _has_called(fake, 'pull')


async def test_peek_once__wakes_after_a_failure() -> None:
    fake = create_fake()
    message_id = fake.publish_message(encode({'n': 1}))
    other = _TOP.model_copy(update={'conversation': 'C0NOTFOUND'})

    outcome, records = await peek(
        _config_of(other, PUBSUB),
        _state.StateFile(sources={PUBSUB_KEY: _pubsub_started()}),
        fake_pubsub=fake,
    )

    assert outcome == 'woken'
    assert summarize(records) == [
        (None, False, False, other.key, 'botwatch.source_failed'),
        (None, False, True, PUBSUB_KEY, 'pubsub.message_received'),
    ]
    assert records[1]['event']['id'] == message_id


async def test_peek_once__finds_at_once_what_a_default_delay_would_hold(
    tmp_path: Path,
) -> None:
    path = tmp_path / 'log.jsonl'
    offset = append(path, {'n': 1})[0]
    config = _config.Config.model_validate(
        {
            'quiet_timeout': '1h',
            'defaults': {'file': {'delay': '1h'}},
            'sources': [{'type': 'file', 'path': str(path), 'poll_interval': '1h'}],
        },
    )
    [source] = config.watched

    outcome, records = await peek(
        config,
        _state.StateFile(sources={source.key: file.FileState(offset=offset)}),
    )

    assert config.resolve(source).model_dump()['delay'] == _HOUR  # as a run has it
    assert outcome == 'woken'
    assert [record['event']['id'] for record in records] == [f'0:{offset}']


_IAM = _config.GcpIamSourceConfig(
    type='gcp_iam',
    resource=_fake_iam.BUCKET,
    member=_fake_iam.MEMBER,
    poll_interval=_HOUR,
)


@pytest.mark.parametrize(
    ('state', 'outcome', 'types'),
    [
        pytest.param(
            gcp_iam.IamState(),
            'woken',
            ['gcp_iam.binding_added'],
            id='saved',
        ),
        pytest.param(None, 'nothing', [], id='baseline'),
    ],
)
async def test_peek_once__looks_at_an_iam_policy(
    state: gcp_iam.IamState | None,
    outcome: _peek.Outcome,
    types: list[str],
) -> None:
    fake = _fake_iam.FakeIam()
    fake.grant(_fake_iam.BUCKET, _fake_iam.VIEWER)
    sources: dict[_config.SourceKey, _config.SourceState] = (
        {_IAM.key: state} if state is not None else {}
    )

    peeked, records = await peek(
        _config.Config(quiet_timeout=_HOUR, linger=timedelta(0), sources=(_IAM,)),
        _state.StateFile(sources=sources),
        fake_iam=fake,
    )

    assert peeked == outcome
    assert [record['event']['type'] for record in records] == types
    assert len(fake.requests) == 1


async def test_peek_once__reports_a_denied_iam_policy_as_failed() -> None:
    fake = _fake_iam.FakeIam()
    fake.failures = [403]

    outcome, records = await peek(_config_of(_IAM), _state.StateFile(), fake_iam=fake)

    assert outcome == 'incomplete'
    assert summarize(records) == [
        (None, False, False, _IAM.key, 'botwatch.source_failed'),
    ]


async def test_peek_once__runs_a_poll_once(tmp_path: Path) -> None:
    (tmp_path / 'status').write_text('write\n')
    source = _config.CommandSourceConfig(
        type='command',
        name='status',
        argv=('cat', 'status'),
        poll_interval=_HOUR,
        start_after='read',
    )

    outcome, records = await peek(
        _config_of(source),
        _state.StateFile(),
        commands_cwd=tmp_path,
    )

    assert outcome == 'woken'
    assert [record['event'] for record in records] == [
        {
            'type': 'command.changed',
            'id': 'changed:1',
            'time': records[0]['event']['time'],
            'output': 'write',
        },
    ]


_STREAM_ONCE = '''
import json, os, sys
if os.environ.get('BOTWATCH_ONCE') != '1':
    sys.exit('not a peek')
print(json.dumps({'id': os.environ['BOTWATCH_CURSOR']}))
print(json.dumps({'id': 'next'}))
'''


async def test_peek_once__starts_a_stream_once(tmp_path: Path) -> None:
    source = _config.CommandSourceConfig(
        type='command',
        name='log',
        mode='stream',
        argv=(sys.executable, '-c', _STREAM_ONCE),
        delay=_HOUR,
        start_after='first',
    )

    outcome, records = await peek(
        _config_of(source),
        _state.StateFile(),
        commands_cwd=tmp_path,
    )

    assert outcome == 'woken'
    assert [record['event']['id'] for record in records] == ['next']


async def test_peek_once__reports_a_stream_still_running_unchecked(
    tmp_path: Path,
) -> None:
    source = _config.CommandSourceConfig(
        type='command',
        name='log',
        mode='stream',
        argv=('sleep', '60'),
    )

    outcome, records = await peek(
        _config_of(source),
        _state.StateFile(),
        commands_cwd=tmp_path,
        timeout=timedelta(seconds=0.1),
    )

    assert outcome == 'incomplete'
    assert summarize(records) == [
        (None, False, False, source.key, 'botwatch.source_unchecked'),
    ]
    assert records[0]['event']['reason'] == 'timeout'
