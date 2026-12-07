import asyncio
import httpx
import io
import json
import pytest
import re
import time
from . import _fake_github
from . import _fake_pubsub
from . import _fake_slack
from . import _run_helpers
from ._run_helpers import PARENT
from ._run_helpers import POLL
from ._run_helpers import PULL_REQUEST
from ._run_helpers import RING_FORMS
from ._run_helpers import TOP
from ._run_helpers import RingForm
from ._run_helpers import create_clients
from ._run_helpers import create_rung_config
from ._run_helpers import create_ts
from ._run_helpers import post_and_ring
from ._run_helpers import read_records
from ._run_helpers import with_doorbell
from botwatch import _config
from botwatch import _defaults
from botwatch import _run
from botwatch import _state
from botwatch import github
from botwatch import slack
from datetime import timedelta

_FAILING_KEY = _config.SourceKey('slack:C0NO')

_FAILING_STATE = slack.SlackState(after=PARENT)
"""The saved state of a source that fails, which it must keep."""


async def test_run_once() -> None:
    fake = _fake_slack.FakeSlack()
    fake.post(create_ts(1), text='before the run')
    config = _config.Config(
        quiet_timeout=timedelta(seconds=2),
        linger=timedelta(seconds=0.1),
        sources=(TOP, _config.SlackSourceConfig(type='slack', conversation='C0NO')),
    )
    out = io.StringIO()

    async def post_later() -> None:
        await asyncio.sleep(0.1)
        fake.post(create_ts(2), text='during the run')

    async with fake.create_client() as client:
        poster = asyncio.create_task(post_later())
        state = await _run.run_once(
            config,
            _state.StateFile(sources={_FAILING_KEY: _FAILING_STATE}),
            clients=create_clients(client),
            out=out,
        )
        await poster

    assert [record[:2] for record in read_records(out)] == [
        ('slack:C0NO', 'botwatch.source_failed'),
        ('slack:C0123456789', 'slack.message_posted'),
    ]
    failure, record = [json.loads(line) for line in out.getvalue().splitlines()]
    assert list(record) == ['seq', 'replay', 'wake', 'source', 'event']
    assert (failure['replay'], failure['wake']) == (False, False)
    assert (record['replay'], record['wake']) == (False, True)
    assert record['seq'] == failure['seq'] + 1
    assert record['event'] == {
        'type': 'slack.message_posted',
        'id': create_ts(2),
        'time': '2026-08-01T16:00:02.000Z',
        'conversation': _fake_slack.CONVERSATION,
        'ts': create_ts(2),
        'thread_ts': None,
        'user': 'U0456ABC',
        'bot_id': None,
        'username': None,
        'subtype': None,
        'text': 'during the run',
    }
    assert state.sources == {
        _FAILING_KEY: _FAILING_STATE,
        TOP.key: slack.SlackState(after=create_ts(2)),
    }
    # The post is kept until acknowledged; the failure never is.
    assert [(entry.seq, entry.event.id) for entry in state.buffer] == [
        (record['seq'], create_ts(2)),
    ]
    assert state.next_seq == record['seq'] + 1


async def test_run_once__resumes_each_source_from_its_state() -> None:
    fake = _fake_slack.FakeSlack()
    for number in [1, 2, 3]:
        fake.post(create_ts(number))
    config = _config.Config(
        quiet_timeout=timedelta(seconds=1),
        linger=timedelta(0),
        sources=(TOP,),
    )
    previous = _state.StateFile(
        sources={
            TOP.key: slack.SlackState(after=create_ts(1)),
            _config.SourceKey('slack:C0GONE'): slack.SlackState(after=create_ts(1)),
        },
    )
    out = io.StringIO()

    async with fake.create_client() as client:
        state = await _run.run_once(
            config,
            previous,
            clients=create_clients(client),
            out=out,
        )

    assert [record[2] for record in read_records(out)] == [
        create_ts(2),
        create_ts(3),
    ]
    assert state.sources == {TOP.key: slack.SlackState(after=create_ts(3))}


_EXCLUDING_ME = (slack.ExcludeRule(user='U0ME'),)


@pytest.mark.parametrize(
    'config',
    [
        _config.Config(
            quiet_timeout=timedelta(seconds=0.2),
            linger=timedelta(0),
            sources=(TOP.model_copy(update={'exclude': _EXCLUDING_ME}),),
        ),
        _config.Config(
            quiet_timeout=timedelta(seconds=0.2),
            linger=timedelta(0),
            defaults=_defaults.Defaults(
                slack=_defaults.SlackDefaults(exclude=_EXCLUDING_ME),
            ),
            sources=(TOP,),
        ),
    ],
    ids=['source', 'defaults'],
)
async def test_run_once__skips_excluded_messages_but_moves_past_them(
    config: _config.Config,
) -> None:
    fake = _fake_slack.FakeSlack()
    fake.post(create_ts(1), user='U0ME', text='mine')
    fake.post(create_ts(2), user='U0YOU', text='yours')
    fake.post(create_ts(3), user='U0ME', text='mine again')
    previous = _state.StateFile(sources={TOP.key: slack.SlackState(after=PARENT)})
    out = io.StringIO()

    async with fake.create_client() as client:
        state = await _run.run_once(
            config,
            previous,
            clients=create_clients(client),
            out=out,
        )

    assert [record[2] for record in read_records(out)] == [create_ts(2)]
    assert state.sources[TOP.key] == slack.SlackState(after=create_ts(3))


async def test_run_once__records_an_excluded_edit_without_reporting_it() -> None:
    fake = _fake_slack.FakeSlack()
    drafted = fake.post(f'{time.time() - 10:017.6f}', text='[draft] plan').ts
    edited_away = fake.post(f'{time.time() - 9:017.6f}', text='plan').ts
    config = _config.Config(
        quiet_timeout=timedelta(seconds=0.2),
        linger=timedelta(0),
        sources=(
            TOP.model_copy(
                update={
                    'exclude': (slack.ExcludeRule(text=re.compile(r'^\[draft\]')),)
                },
            ),
        ),
    )
    previous = _state.StateFile(
        sources={
            TOP.key: slack.SlackState(
                after=edited_away,
                reported={drafted: None, edited_away: None},
            ),
        },
    )
    edited_ts = f'{time.time():017.6f}'
    fake.edit(drafted, edited_ts=edited_ts, text='the plan')
    fake.edit(edited_away, edited_ts=edited_ts, text='[draft] the plan')
    out = io.StringIO()

    async with fake.create_client() as client:
        state = await _run.run_once(
            config,
            previous,
            clients=create_clients(client),
            out=out,
        )

    # An edit to an excluded post is reported; an excluded edit is recorded.
    assert read_records(out) == [
        (TOP.key, 'slack.message_edited', f'{drafted}@{edited_ts}'),
    ]
    assert state.sources[TOP.key] == slack.SlackState(
        after=edited_away,
        reported={drafted: edited_ts, edited_away: edited_ts},
    )


async def test_run_once__writes_github_events() -> None:
    fake_github = _fake_github.FakeGitHub(now=_fake_github.at(20))
    fake_github.comment(3, body='please look')
    fake_github.review(4, body='approved')
    source = _config.GitHubSourceConfig(
        type='github',
        repo=_fake_github.REPO,
        pull=_fake_github.PULL,
        poll_interval=POLL,
    )
    config = _config.Config(
        quiet_timeout=timedelta(seconds=5),
        linger=timedelta(seconds=0.05),
        sources=(source,),
    )
    out = io.StringIO()

    async with (
        _fake_slack.FakeSlack().create_client() as slack_client,
        fake_github.create_client() as github_client,
    ):
        state = await _run.run_once(
            config,
            _state.StateFile(
                sources={source.key: github.GitHubState(after=_fake_github.at(2))},
            ),
            clients=create_clients(slack_client, github_client),
            out=out,
        )

    records = [json.loads(line) for line in out.getvalue().splitlines()]
    assert [record['source'] for record in records] == [source.key] * 2
    assert [record['event']['type'] for record in records] == [
        'github.comment_posted',
        'github.review_submitted',
    ]
    assert state.sources[source.key] == github.GitHubState(
        after=_fake_github.at(4),
        seen={records[1]['event']['id']: _fake_github.at(4)},
        head=fake_github.head,
        checks=github.CheckResult(head=fake_github.head, conclusion=None),
    )


async def test_run_once__starts_a_new_source_at_its_start_position() -> None:
    fake = _fake_slack.FakeSlack()
    for number in [1, 2, 3]:
        fake.post(create_ts(number))
    fake_github = _fake_github.FakeGitHub(now=_fake_github.at(20))
    fake_github.comment(1, body='before')
    in_the_second = fake_github.comment(3, body='in the start position\'s second')
    new = fake_github.comment(4, body='new')
    top = TOP.model_copy(update={'start_after': create_ts(1)})
    pull_request = PULL_REQUEST.model_copy(
        update={'start_after': _fake_github.at(3) + timedelta(milliseconds=500)},
    )
    config = _config.Config(
        quiet_timeout=timedelta(seconds=5),
        linger=timedelta(seconds=0.05),
        sources=(top, pull_request),
    )
    out = io.StringIO()

    async with (
        fake.create_client() as client,
        fake_github.create_client() as github_client,
    ):
        await _run.run_once(
            config,
            _state.StateFile(),
            clients=create_clients(client, github_client),
            out=out,
        )

    records = read_records(out)
    assert [id_ for source, _, id_ in records if source == top.key] == [
        create_ts(2),
        create_ts(3),
    ]
    assert [id_ for source, _, id_ in records if source == pull_request.key] == [
        f'comment-{in_the_second.id}',
        f'comment-{new.id}',
    ]


async def test_run_once__resumes_from_saved_state_over_start_after() -> None:
    fake = _fake_slack.FakeSlack()
    for number in [1, 2, 3]:
        fake.post(create_ts(number))
    top = TOP.model_copy(update={'start_after': create_ts(1)})
    config = _config.Config(
        quiet_timeout=timedelta(seconds=5),
        linger=timedelta(seconds=0.05),
        sources=(top,),
    )
    saved = _state.StateFile(
        sources={top.key: slack.SlackState(after=create_ts(2))},
    )
    out = io.StringIO()

    async with fake.create_client() as client:
        await _run.run_once(config, saved, clients=create_clients(client), out=out)

    assert [id_ for _, _, id_ in read_records(out)] == [create_ts(3)]


@pytest.mark.parametrize('form', RING_FORMS)
async def test_run_once__wakes_a_source_on_its_doorbell(form: RingForm) -> None:
    fake_slack = _fake_slack.FakeSlack()
    fake_slack.post(create_ts(1))
    fake_pubsub = _fake_pubsub.FakePubSub()
    config = create_rung_config(
        TOP,
        quiet_timeout=timedelta(seconds=5),
        linger=timedelta(seconds=0.1),
        form=form,
    )
    opened_first: list[bool] = []

    def handle_slack(request: httpx.Request) -> httpx.Response:
        if not opened_first:
            opened_first.append(bool(fake_pubsub.requests))
        return fake_slack._handle(request)  # pylint: disable=protected-access

    async with (
        slack.SlackClient(
            'xoxb-test',
            transport=httpx.MockTransport(handle_slack),
        ) as slack_client,
        fake_pubsub.create_client() as pubsub_client,
    ):
        ringer = asyncio.create_task(
            post_and_ring(fake_slack, fake_pubsub, create_ts(2), delay=0.2),
        )
        _, out = await _run_helpers.run(
            config,
            _state.StateFile(),
            slack_client,
            pubsub_client=pubsub_client,
        )
        await ringer

    assert opened_first == [True]  # the doorbell opened before any source read
    assert [record[:2] for record in read_records(out)] == [
        (TOP.key, 'slack.message_posted'),
    ]
    assert fake_pubsub.acked == ['ack-1']  # once the source had polled


@pytest.mark.parametrize('form', RING_FORMS)
async def test_run_once__reports_a_doorbell_that_goes_down(form: RingForm) -> None:
    fake_slack = _fake_slack.FakeSlack()
    fake_pubsub = _fake_pubsub.FakePubSub(
        subscriptions={_fake_pubsub.SUBSCRIPTION: 'projects/app/topics/other'},
    )
    config = with_doorbell(
        _config.Config(
            quiet_timeout=timedelta(seconds=0.3),
            linger=timedelta(seconds=0.1),
            sources=(TOP,),
        ),
        timedelta(minutes=1),
        form,
    )

    async with (
        fake_slack.create_client() as slack_client,
        fake_pubsub.create_client() as pubsub_client,
    ):
        started = asyncio.get_running_loop().time()
        state, out = await _run_helpers.run(
            config,
            _state.StateFile(next_seq=7),
            slack_client,
            pubsub_client=pubsub_client,
        )
        lasted = asyncio.get_running_loop().time() - started

    assert [record[:2] for record in read_records(out)] == [
        ('botwatch:doorbell', 'botwatch.doorbell_failed'),
    ]
    [record] = [json.loads(line) for line in out.getvalue().splitlines()]
    assert (record['seq'], record['replay'], record['wake']) == (7, False, False)
    assert not state.buffer  # never replayed
    assert state.next_seq == 8
    assert lasted >= 0.3  # the failure didn't wake the caller
    # Without its doorbell, the source paced itself as usual.
    assert sum(r.url.path.endswith('history') for r in fake_slack.requests) > 2
