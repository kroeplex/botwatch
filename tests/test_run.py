import asyncio
import contextlib
import dataclasses
import httpx
import io
import json
import pytest
import re
import time
from . import _fake_github
from . import _fake_pubsub
from . import _fake_slack
from ._run_helpers import create_clients
from botwatch import _config
from botwatch import _doorbell
from botwatch import _run
from botwatch import _state
from botwatch import github
from botwatch import slack
from datetime import timedelta

_PARENT = '1785600000.000000'

_POLL = timedelta(seconds=0.005)

_TOP = _config.SlackSourceConfig(
    type='slack',
    conversation=_fake_slack.CONVERSATION,
    poll_interval=_POLL,
)

_THREAD = _config.SlackSourceConfig(
    type='slack',
    conversation=_fake_slack.CONVERSATION,
    thread_ts=_PARENT,
    poll_interval=_POLL,
)


_FAILING_KEY = _config.SourceKey('slack:C0NO')

_FAILING_STATE = slack.SlackState(after=_PARENT)
"""The saved state of a source that fails, which it must keep."""


def _create_ts(number: int) -> str:
    return f'{1785600000 + number}.000000'


def _read_records(out: io.StringIO) -> list[tuple[str, str, str]]:
    """Each record's source, event type and event id."""
    records = [json.loads(line) for line in out.getvalue().splitlines()]
    return [
        (record['source'], record['event']['type'], record['event']['id'])
        for record in records
    ]


def _read_texts(out: io.StringIO) -> list[tuple[str, str, str]]:
    """Each Slack record's source, event id and text."""
    records = [json.loads(line) for line in out.getvalue().splitlines()]
    return [
        (record['source'], record['event']['id'], record['event']['text'])
        for record in records
        if record['event']['type'].startswith('slack.')
    ]


async def test_run_once() -> None:
    fake = _fake_slack.FakeSlack()
    fake.post(_create_ts(1), text='before the run')
    config = _config.Config(
        quiet_timeout=timedelta(seconds=2),
        linger=timedelta(seconds=0.1),
        sources=(_TOP, _config.SlackSourceConfig(type='slack', conversation='C0NO')),
    )
    out = io.StringIO()

    async def post_later() -> None:
        await asyncio.sleep(0.1)
        fake.post(_create_ts(2), text='during the run')

    async with fake.create_client() as client:
        poster = asyncio.create_task(post_later())
        state = await _run.run_once(
            config,
            _state.StateFile(sources={_FAILING_KEY: _FAILING_STATE}),
            clients=create_clients(client),
            out=out,
        )
        await poster

    assert [record[:2] for record in _read_records(out)] == [
        ('slack:C0NO', 'botwatch.source_failed'),
        ('slack:C0123456789', 'slack.message_posted'),
    ]
    record = json.loads(out.getvalue().splitlines()[1])['event']
    assert record == {
        'type': 'slack.message_posted',
        'id': _create_ts(2),
        'time': '2026-08-01T16:00:02.000Z',
        'conversation': _fake_slack.CONVERSATION,
        'ts': _create_ts(2),
        'thread_ts': None,
        'user': 'U0456ABC',
        'bot_id': None,
        'username': None,
        'subtype': None,
        'text': 'during the run',
    }
    assert state == _state.StateFile(
        sources={
            _FAILING_KEY: _FAILING_STATE,
            _TOP.key: slack.SlackState(after=_create_ts(2)),
        },
    )


async def test_run_once__resumes_each_source_from_its_state() -> None:
    fake = _fake_slack.FakeSlack()
    for number in [1, 2, 3]:
        fake.post(_create_ts(number))
    config = _config.Config(
        quiet_timeout=timedelta(seconds=1),
        linger=timedelta(0),
        sources=(_TOP,),
    )
    previous = _state.StateFile(
        sources={
            _TOP.key: slack.SlackState(after=_create_ts(1)),
            _config.SourceKey('slack:C0GONE'): slack.SlackState(after=_create_ts(1)),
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

    assert [record[2] for record in _read_records(out)] == [
        _create_ts(2),
        _create_ts(3),
    ]
    assert state == _state.StateFile(
        sources={_TOP.key: slack.SlackState(after=_create_ts(3))},
    )


def _thread_of(number: int) -> str | None:
    """Where message ``number`` is posted: odd ones in the thread, even ones at
    the top level."""
    return _PARENT if number % 2 else None


def _create_edited_ts(step: int) -> str:
    """The ``ts`` of the edits made at a step of :func:`_post_over_time`."""
    return f'{1785600000 + step}.000500'


def _list_edit_steps(number: int, count: int) -> list[int]:
    """The steps of :func:`_post_over_time` that edit message ``number``."""
    return [step for step in [number + 1, number + 2] if step <= count]


async def _post_over_time(
    fake: _fake_slack.FakeSlack,
    count: int,
) -> None:
    """Posts ``count`` messages 20ms apart, alternating between the thread and
    the top level, and edits each at each of the next two steps."""
    for number in range(1, count + 1):
        await asyncio.sleep(0.02)
        fake.post(_create_ts(number), thread_ts=_thread_of(number))
        for edited in [number - 2, number - 1]:
            if edited >= 1:
                fake.edit(
                    _create_ts(edited),
                    edited_ts=_create_edited_ts(number),
                    thread_ts=_thread_of(edited),
                )


_PULL_REQUEST = _config.GitHubSourceConfig(
    type='github',
    repo=_fake_github.REPO,
    pull=_fake_github.PULL,
    poll_interval=_POLL,
)


_PUSHED_HEAD = 'c' * 40


async def _post_to_github_over_time(
    fake: _fake_github.FakeGitHub,
    count: int,
) -> None:
    """Posts ``count`` comments and reviews 20ms apart, as GitHub's clock moves
    on 20s each time. One step posts two in the same second, one comment is
    revealed after a newer event, one step pushes and one marks the pull
    request ready for review, and a review started before them all is
    submitted last."""
    early = fake.start_review()
    fake.add_review_comment(early, 'started first')
    for number in range(1, count + 1):
        await asyncio.sleep(0.02)
        if number == 7:
            fake.comment(20 * (number - 1) - 5, body='revealed late')
        fake.now = _fake_github.at(20 * number)
        if number % 2:
            fake.comment(20 * number)
        else:
            fake.review(20 * number)
        if number == 4:
            fake.comment(20 * number, body='in the same second')
        if number == 8:
            fake.push(_PUSHED_HEAD)
        if number == 10:
            fake.act(20 * number, 'ready_for_review')
    fake.submit(early, 20 * count, body='submitted last')


def _list_github_ids(fake: _fake_github.FakeGitHub) -> list[str]:
    return [
        f'head-1-{_PUSHED_HEAD}',
        *(f'event-{event.id}' for event in fake.issue_events),
        *(f'comment-{comment.id}' for comment in fake.comments),
        *(
            f'review-{review.id}'
            for review in fake.reviews
            if review.submitted_at is not None
        ),
    ]


_WATCHING_EDITS = {'edit_window': timedelta(days=36500)}
"""An edit window that reaches back to the long-past ``ts`` the tests post at."""

_DISCOVERING = {'discover_threads': True, **_WATCHING_EDITS}


def _start_from_saved_state() -> tuple[_config.Config, _state.StateFile]:
    sources = (
        _TOP.model_copy(update=_DISCOVERING),
        _THREAD.model_copy(update=_WATCHING_EDITS),
        _PULL_REQUEST,
    )
    return _config.Config(sources=sources), _state.StateFile(
        sources={
            _TOP.key: slack.SlackState(after=_PARENT),
            _THREAD.key: slack.SlackState(after=_PARENT),
            _PULL_REQUEST.key: github.GitHubState(
                after=_fake_github.at(0),
                head=_fake_github.HEAD,
            ),
        },
    )


def _start_from_start_after() -> tuple[_config.Config, _state.StateFile]:
    return (
        _config.Config(
            sources=(
                _TOP.model_copy(update={'start_after': _PARENT, **_DISCOVERING}),
                _THREAD.model_copy(
                    update={'start_after': _PARENT, **_WATCHING_EDITS},
                ),
                _PULL_REQUEST.model_copy(update={'start_after': _fake_github.at(0)}),
            ),
        ),
        _state.StateFile(),
    )


_REPORTED = _create_ts(13)
"""A top-level message whose first reply comes a run after it's reported."""


def _read_announcements(out: io.StringIO) -> set[tuple[str, str, str]]:
    """Each announcement's thread, ``since`` and ``latest_reply``."""
    records = [json.loads(line) for line in out.getvalue().splitlines()]
    return {
        (
            record['event']['thread_ts'],
            record['event']['since'],
            record['event']['latest_reply'],
        )
        for record in records
        if record['event']['type'] == 'slack.thread_active'
    }


@dataclasses.dataclass(frozen=True)
class _Watched:
    records: list[tuple[str, str, str]]
    """Every record written: its source, event type and event id."""

    texts: list[tuple[str, str, str]]
    """Every Slack record's source, event id and text."""

    announcements: set[tuple[str, str, str]]

    github_ids: list[str]
    """The IDs of the GitHub events posted."""

    removed_after: str
    """The thread source's ``after`` when it was removed."""


async def _watch_in_runs(
    start: tuple[_config.Config, _state.StateFile],
    linger: timedelta,
    crash_after: timedelta | None,
) -> _Watched:
    """Runs botwatch again and again from ``start``'s sources and state while
    messages, edits, comments and reviews arrive, carrying the state from run
    to run. Then, with a run between each, it posts :data:`_REPORTED`, its
    first reply, and, having removed the thread source, a reply to that
    thread.

    With ``crash_after``, every other run is killed that long after it starts,
    before it can return its state.
    """
    fake = _fake_slack.FakeSlack()
    fake.post(_PARENT)
    fake_github = _fake_github.FakeGitHub()
    sources, state = start
    config = sources.model_copy(
        update={'quiet_timeout': timedelta(seconds=0.1), 'linger': linger},
    )
    out = io.StringIO()
    crashes = crash_after is not None

    async with (
        fake.create_client() as client,
        fake_github.create_client() as github_client,
    ):

        async def run(
            config: _config.Config, state: _state.StateFile
        ) -> _state.StateFile:
            """One run, which returns its state, or crashes on every other
            turn."""
            nonlocal crashes
            running = _run.run_once(
                config,
                state,
                clients=create_clients(client, github_client),
                out=out,
            )
            if crash_after is not None and crashes:
                with contextlib.suppress(TimeoutError):
                    await asyncio.wait_for(running, crash_after.total_seconds())
            else:
                state = await running
            crashes = crash_after is not None and not crashes
            return state

        posters = asyncio.gather(
            _post_over_time(fake, 12),
            _post_to_github_over_time(fake_github, 12),
        )
        while not posters.done():
            state = await run(config, state)
        crashes = False
        state = await run(config, state)
        fake.post(_REPORTED)
        state = await run(config, state)
        fake.post(_create_ts(14), thread_ts=_REPORTED)
        state = await run(config, state)
        removed = state.sources[_THREAD.key]
        assert isinstance(removed, slack.SlackState)
        config = config.without([_THREAD.key])
        fake.post(_create_ts(15), thread_ts=_PARENT)
        state = await run(config, state)
        crashes = False
        await run(config, state)

    return _Watched(
        records=_read_records(out),
        texts=_read_texts(out),
        announcements=_read_announcements(out),
        github_ids=_list_github_ids(fake_github),
        removed_after=removed.after,
    )


@pytest.mark.parametrize(
    'start',
    [_start_from_saved_state(), _start_from_start_after()],
    ids=['saved_state', 'start_after'],
)
@pytest.mark.parametrize(
    ('linger', 'crash_after'),
    [
        (timedelta(0), None),
        (timedelta(seconds=0.03), None),
        (timedelta(seconds=0.3), None),
        (timedelta(seconds=0.03), timedelta(seconds=0.05)),
    ],
)
async def test_run_once__where_a_run_ends_never_changes_what_is_emitted(
    start: tuple[_config.Config, _state.StateFile],
    linger: timedelta,
    crash_after: timedelta | None,
) -> None:
    """The design spec "Where a run ends never changes what is emitted", in
    ``docs/design.md``."""
    watched = await _watch_in_runs(start, linger, crash_after)

    first_seen = list(dict.fromkeys(watched.records))
    posted = 'slack.message_posted'
    assert [
        id_
        for source, type_, id_ in first_seen
        if (source, type_) == (_TOP.key, posted)
    ] == [*(_create_ts(number) for number in range(2, 13, 2)), _REPORTED]
    thread_posts = [
        id_
        for source, type_, id_ in first_seen
        if (source, type_) == (_THREAD.key, posted)
    ]
    assert thread_posts == [_create_ts(number) for number in range(1, 13, 2)]
    # Every reply no thread source reported is covered by an announcement from
    # before it: the reply to the removed thread from the source's `after`,
    # and the first reply to a reported message from that message's `ts`.
    assert watched.announcements == {
        (_PARENT, watched.removed_after, _create_ts(15)),
        (_REPORTED, _REPORTED, _create_ts(14)),
    }
    assert watched.removed_after == thread_posts[-1]
    for number in range(1, 12):
        source = _THREAD.key if _thread_of(number) else _TOP.key
        ts = _create_ts(number)
        edits = [
            f'{ts}@{_create_edited_ts(step)}' for step in _list_edit_steps(number, 12)
        ]
        reported = [
            id_
            for key, type_, id_ in first_seen
            if (key, type_) == (source, 'slack.message_edited')
            and id_.startswith(f'{ts}@')
        ]
        final_text = f'edited at {_create_edited_ts(_list_edit_steps(number, 12)[-1])}'
        post_texts = [
            text for key, id_, text in watched.texts if (key, id_) == (source, ts)
        ]
        # Edits between two polls fold into the later one, so only the newest
        # is sure to be reported, unless the message was first read after it.
        # A crashed run's post may be repeated with a later edit's text.
        assert set(reported) <= set(edits)
        assert reported == sorted(reported)
        assert edits[-1] in reported or (
            final_text in post_texts
            if crash_after is not None
            else post_texts[0] == final_text
        )
    # GitHub can reveal events out of time order, and its whole-second times
    # don't order the events within one second, so only the set is fixed.
    assert sorted(
        id_ for source, _, id_ in first_seen if source == _PULL_REQUEST.key
    ) == sorted(watched.github_ids)
    if crash_after is None:
        assert watched.records == first_seen
    else:
        assert len(watched.records) > len(first_seen)  # the crashed runs did replay


_EXCLUDING_ME = (slack.ExcludeRule(user='U0ME'),)


@pytest.mark.parametrize(
    'config',
    [
        _config.Config(
            quiet_timeout=timedelta(seconds=0.2),
            linger=timedelta(0),
            sources=(_TOP.model_copy(update={'exclude': _EXCLUDING_ME}),),
        ),
        _config.Config(
            quiet_timeout=timedelta(seconds=0.2),
            linger=timedelta(0),
            defaults=_config.Defaults(
                slack=_config.SlackDefaults(exclude=_EXCLUDING_ME),
            ),
            sources=(_TOP,),
        ),
    ],
    ids=['source', 'defaults'],
)
async def test_run_once__skips_excluded_messages_but_moves_past_them(
    config: _config.Config,
) -> None:
    fake = _fake_slack.FakeSlack()
    fake.post(_create_ts(1), user='U0ME', text='mine')
    fake.post(_create_ts(2), user='U0YOU', text='yours')
    fake.post(_create_ts(3), user='U0ME', text='mine again')
    previous = _state.StateFile(sources={_TOP.key: slack.SlackState(after=_PARENT)})
    out = io.StringIO()

    async with fake.create_client() as client:
        state = await _run.run_once(
            config,
            previous,
            clients=create_clients(client),
            out=out,
        )

    assert [record[2] for record in _read_records(out)] == [_create_ts(2)]
    assert state.sources[_TOP.key] == slack.SlackState(after=_create_ts(3))


async def test_run_once__records_an_excluded_edit_without_reporting_it() -> None:
    fake = _fake_slack.FakeSlack()
    drafted = fake.post(f'{time.time() - 10:017.6f}', text='[draft] plan').ts
    edited_away = fake.post(f'{time.time() - 9:017.6f}', text='plan').ts
    config = _config.Config(
        quiet_timeout=timedelta(seconds=0.2),
        linger=timedelta(0),
        sources=(
            _TOP.model_copy(
                update={
                    'exclude': (slack.ExcludeRule(text=re.compile(r'^\[draft\]')),)
                },
            ),
        ),
    )
    previous = _state.StateFile(
        sources={
            _TOP.key: slack.SlackState(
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
    assert _read_records(out) == [
        (_TOP.key, 'slack.message_edited', f'{drafted}@{edited_ts}'),
    ]
    assert state.sources[_TOP.key] == slack.SlackState(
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
        poll_interval=_POLL,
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
        fake.post(_create_ts(number))
    fake_github = _fake_github.FakeGitHub(now=_fake_github.at(20))
    fake_github.comment(1, body='before')
    in_the_second = fake_github.comment(3, body='in the start position\'s second')
    new = fake_github.comment(4, body='new')
    top = _TOP.model_copy(update={'start_after': _create_ts(1)})
    pull_request = _PULL_REQUEST.model_copy(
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

    records = _read_records(out)
    assert [id_ for source, _, id_ in records if source == top.key] == [
        _create_ts(2),
        _create_ts(3),
    ]
    assert [id_ for source, _, id_ in records if source == pull_request.key] == [
        f'comment-{in_the_second.id}',
        f'comment-{new.id}',
    ]


async def test_run_once__resumes_from_saved_state_over_start_after() -> None:
    fake = _fake_slack.FakeSlack()
    for number in [1, 2, 3]:
        fake.post(_create_ts(number))
    top = _TOP.model_copy(update={'start_after': _create_ts(1)})
    config = _config.Config(
        quiet_timeout=timedelta(seconds=5),
        linger=timedelta(seconds=0.05),
        sources=(top,),
    )
    saved = _state.StateFile(
        sources={top.key: slack.SlackState(after=_create_ts(2))},
    )
    out = io.StringIO()

    async with fake.create_client() as client:
        await _run.run_once(config, saved, clients=create_clients(client), out=out)

    assert [id_ for _, _, id_ in _read_records(out)] == [_create_ts(3)]


def _doorbell_config(poll_interval: timedelta) -> _config.DoorbellConfig:
    return _config.DoorbellConfig(
        poll_interval=poll_interval,
        pubsub=_config.PubSubDoorbellConfig(
            topic=_fake_pubsub.TOPIC,
            subscription=_fake_pubsub.SUBSCRIPTION,
        ),
    )


async def test_run_once__wakes_a_source_on_its_doorbell() -> None:
    fake_slack = _fake_slack.FakeSlack()
    fake_slack.post(_create_ts(1))
    fake_pubsub = _fake_pubsub.FakePubSub()
    quiet = timedelta(minutes=1)
    config = _config.Config(
        quiet_timeout=timedelta(seconds=5),
        linger=timedelta(seconds=0.1),
        doorbell=_doorbell_config(quiet),
        sources=(
            _TOP.model_copy(
                update={
                    'poll_interval': quiet,
                    'active_poll_interval': timedelta(seconds=0.05),
                },
            ),
        ),
    )
    out = io.StringIO()
    opened_first: list[bool] = []

    def handle_slack(request: httpx.Request) -> httpx.Response:
        if not opened_first:
            opened_first.append(bool(fake_pubsub.requests))
        return fake_slack._handle(request)  # pylint: disable=protected-access

    async def post_and_ring() -> None:
        await asyncio.sleep(0.2)
        fake_slack.post(_create_ts(2), text='rung')
        for attributes in slack.doorbells(
            {
                'type': 'message',
                'channel': _fake_slack.CONVERSATION,
                'ts': _create_ts(2),
            },
        ):
            fake_pubsub.publish(attributes)

    async with (
        slack.SlackClient(
            'xoxb-test',
            transport=httpx.MockTransport(handle_slack),
        ) as slack_client,
        fake_pubsub.create_client() as pubsub_client,
    ):
        clients = dataclasses.replace(
            create_clients(slack_client),
            doorbell=_doorbell.PubSubDoorbell(
                pubsub_client,
                topic=_fake_pubsub.TOPIC,
                subscription=_fake_pubsub.SUBSCRIPTION,
                poll_interval=quiet,
            ),
        )
        ringer = asyncio.create_task(post_and_ring())
        await _run.run_once(config, _state.StateFile(), clients=clients, out=out)
        await ringer

    assert opened_first == [True]  # the doorbell opened before any source read
    assert [record[:2] for record in _read_records(out)] == [
        (_TOP.key, 'slack.message_posted'),
    ]


async def test_run_once__reports_a_doorbell_that_goes_down() -> None:
    fake_slack = _fake_slack.FakeSlack()
    fake_pubsub = _fake_pubsub.FakePubSub(
        subscriptions={_fake_pubsub.SUBSCRIPTION: 'projects/app/topics/other'},
    )
    config = _config.Config(
        quiet_timeout=timedelta(seconds=0.3),
        linger=timedelta(seconds=0.1),
        doorbell=_doorbell_config(timedelta(minutes=1)),
        sources=(_TOP,),
    )
    out = io.StringIO()

    async with (
        fake_slack.create_client() as slack_client,
        fake_pubsub.create_client() as pubsub_client,
    ):
        clients = dataclasses.replace(
            create_clients(slack_client),
            doorbell=_doorbell.PubSubDoorbell(
                pubsub_client,
                topic=_fake_pubsub.TOPIC,
                subscription=_fake_pubsub.SUBSCRIPTION,
                poll_interval=timedelta(minutes=1),
            ),
        )
        started = asyncio.get_running_loop().time()
        await _run.run_once(config, _state.StateFile(), clients=clients, out=out)
        lasted = asyncio.get_running_loop().time() - started

    assert [record[:2] for record in _read_records(out)] == [
        ('botwatch:doorbell', 'botwatch.doorbell_failed'),
    ]
    assert lasted >= 0.3  # the failure didn't wake the caller
    # Without its doorbell, the source paced itself as usual.
    assert sum(r.url.path.endswith('history') for r in fake_slack.requests) > 2
