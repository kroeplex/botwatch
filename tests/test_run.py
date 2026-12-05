import asyncio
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
from . import _run_helpers
from ._run_helpers import create_clients
from ._run_helpers import create_doorbell_config
from ._run_helpers import create_rung_config
from ._run_helpers import post_and_ring
from botwatch import _config
from botwatch import _run
from botwatch import _state
from botwatch import github
from botwatch import slack
from datetime import datetime
from datetime import timedelta
from typing import Any
from typing import Literal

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
    failure, record = [json.loads(line) for line in out.getvalue().splitlines()]
    assert list(record) == ['seq', 'replay', 'wake', 'source', 'event']
    assert (failure['replay'], failure['wake']) == (False, False)
    assert (record['replay'], record['wake']) == (False, True)
    assert record['seq'] == failure['seq'] + 1
    assert record['event'] == {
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
    assert state.sources == {
        _FAILING_KEY: _FAILING_STATE,
        _TOP.key: slack.SlackState(after=_create_ts(2)),
    }
    # The post is kept until acknowledged; the failure never is.
    assert [(entry.seq, entry.event.id) for entry in state.buffer] == [
        (record['seq'], _create_ts(2)),
    ]
    assert state.next_seq == record['seq'] + 1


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
    assert state.sources == {_TOP.key: slack.SlackState(after=_create_ts(3))}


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

_QUIET_AFTER = timedelta(seconds=0.05)
"""How long the thread and the pull request can go without events before
they're reported quiet."""

_QUIET = 'botwatch.source_quiet'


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
class _Run:
    """One run's output, as the caller read it."""

    replays: list[_state.Buffered]
    """The buffer the run started with, which it replays first."""

    lines: list[dict[str, Any]]
    """Each record written, as JSON."""

    is_killed: bool


type _Ack = Literal['exit', 'none', 'all', 'prefix']
"""How a simulated caller acknowledges: by the run's normal end, under ``ack:
exit``; or with ``--ack``, nothing, everything it read, or the first half of
it."""


@dataclasses.dataclass(frozen=True)
class _Watched:
    runs: list[_Run]

    records: list[tuple[str, str, str]]
    """Every record written: its source, event type and event id."""

    texts: list[tuple[str, str, str]]
    """Every Slack record's source, event id and text."""

    announcements: set[tuple[str, str, str]]

    github_ids: list[str]
    """The IDs of the GitHub events posted."""

    removed_after: str
    """The thread source's ``after`` when it was removed."""

    @property
    def first_seen(self) -> list[tuple[str, str, str]]:
        """Each record's first appearance."""
        return list(dict.fromkeys(self.records))


def _choose_ack(ack: _Ack, lines: list[dict[str, Any]], previous: int) -> int:
    """The ``--ack`` a caller passes after reading ``lines``: the last
    ``seq`` it handled, or ``previous`` again if it handled none."""
    handled = (
        lines
        if ack == 'all'
        else lines[: (len(lines) + 1) // 2] if ack == 'prefix' else []
    )
    return handled[-1]['seq'] if handled else previous


@dataclasses.dataclass
class _Caller:
    """Runs botwatch as a caller does, carrying the state from run to run as
    each saves it, and acknowledging as :attr:`ack` says. With
    :attr:`crash_after`, every other run is killed that long after it starts,
    leaving the state of its last save."""

    clients: _config.Clients

    ack: _Ack

    crash_after: timedelta | None

    runs: list[_Run] = dataclasses.field(default_factory=list)

    crashes: bool = False
    """Whether the next run is killed."""

    acked: int = 0
    """The ``--ack`` it passes next."""

    async def run(
        self,
        config: _config.Config,
        state: _state.StateFile,
    ) -> _state.StateFile:
        """One run, from ``state`` with the last ``--ack`` applied, which
        returns its last save."""
        state = state.acknowledge(self.acked)
        saved = [state]

        async def save(state: _state.StateFile) -> None:
            saved.append(state)
            await asyncio.sleep(0)  # so that a kill can land inside a save

        out = io.StringIO()
        running = _run.run_once(
            config,
            state,
            clients=self.clients,
            out=out,
            save=save,
        )
        is_killed = False
        if self.crash_after is not None and self.crashes:
            try:
                await asyncio.wait_for(running, self.crash_after.total_seconds())
            except TimeoutError:
                is_killed = True
        else:
            await running
        lines = [json.loads(line) for line in out.getvalue().splitlines()]
        self.runs.append(_Run(list(state.buffer), lines, is_killed))
        self.acked = (
            _choose_ack(self.ack, lines, self.acked) if self.ack != 'exit' else 0
        )
        self.crashes = self.crash_after is not None and not self.crashes
        return saved[-1]


async def _watch_in_runs(
    start: tuple[_config.Config, _state.StateFile],
    linger: timedelta,
    crash_after: timedelta | None,
    ack: _Ack,
) -> _Watched:
    """Runs botwatch again and again, as a :class:`_Caller`, from ``start``'s
    sources and state while messages, edits, comments and reviews arrive, and
    until a run finds nothing new. Then, with a run between each, it posts
    :data:`_REPORTED`, its first reply, and, having removed the thread source,
    a reply to that thread."""
    fake = _fake_slack.FakeSlack()
    fake.post(_PARENT)
    fake_github = _fake_github.FakeGitHub()
    sources, state = start
    config = sources.model_copy(
        update={
            'quiet_timeout': timedelta(seconds=0.1),
            'linger': linger,
            'ack': 'exit' if ack == 'exit' else 'explicit',
            'defaults': _config.Defaults(
                slack=_config.SlackDefaults(quiet_after=_QUIET_AFTER),
                github=_config.GitHubDefaults(quiet_after=_QUIET_AFTER),
            ),
        },
    )

    async with (
        fake.create_client() as client,
        fake_github.create_client() as github_client,
    ):
        caller = _Caller(
            create_clients(client, github_client),
            ack,
            crash_after,
            crashes=crash_after is not None,
        )
        posters = asyncio.gather(
            _post_over_time(fake, 12),
            _post_to_github_over_time(fake_github, 12),
        )
        while not posters.done():
            state = await caller.run(config, state)
        caller.crashes = False
        # Until a run finds nothing new, so that every source has read the
        # last activity before more pushes it off the page.
        state = await caller.run(config, state)
        while any(not line['replay'] for line in caller.runs[-1].lines):
            state = await caller.run(config, state)
        fake.post(_REPORTED)
        state = await caller.run(config, state)
        fake.post(_create_ts(14), thread_ts=_REPORTED)
        state = await caller.run(config, state)
        removed = state.sources[_THREAD.key]
        assert isinstance(removed, slack.SlackState)
        config = config.without([_THREAD.key])
        fake.post(_create_ts(15), thread_ts=_PARENT)
        state = await caller.run(config, state)
        caller.crashes = False
        await caller.run(config, state)

    out = io.StringIO(
        ''.join(json.dumps(line) + '\n' for run in caller.runs for line in run.lines),
    )
    return _Watched(
        runs=caller.runs,
        records=_read_records(out),
        texts=_read_texts(out),
        announcements=_read_announcements(out),
        github_ids=_list_github_ids(fake_github),
        removed_after=removed.after,
    )


def _check_delivery(runs: list[_Run], ack: _Ack) -> None:
    """Each run writes the buffer it started with first, in order, as
    replays, and then only events never written before, under ``seq``s never
    issued before. Only an unacknowledged event is written again, and once a
    run that replayed it has ended normally, it no longer wakes the caller.
    Reports of quiet sources never wake it, and come last, in a run that has
    written a record that does."""
    written: dict[int, dict[str, Any]] = {}
    calmed: set[int] = set()
    for run in runs:
        # A killed run's output is read as it stood when it was killed.
        replays = run.lines[: len(run.replays)]
        assert [(line['seq'], line['replay']) for line in replays] == [
            (entry.seq, True) for entry in run.replays[: len(replays)]
        ]
        for line in replays:
            assert line['wake'] == (
                line['seq'] not in calmed and line['event']['type'] != _QUIET
            )
            # One saved but never read, as by a run killed before it wrote
            # it, first appears as a replay.
            first = written.setdefault(line['seq'], line)
            assert {**first, 'replay': True, 'wake': line['wake']} == line
        new = run.lines[len(run.replays) :]
        assert all(
            not line['replay'] and line['wake'] == (line['event']['type'] != _QUIET)
            for line in new
        )
        reports = [line['event']['type'] == _QUIET for line in new]
        assert reports == sorted(reports)  # after everything else new
        assert not any(reports) or any(line['wake'] for line in run.lines)
        assert all(line['seq'] > max(written, default=0) for line in new[:1])
        assert [line['seq'] for line in new] == sorted({line['seq'] for line in new})
        assert not {(line['source'], line['event']['id']) for line in new} & {
            (line['source'], line['event']['id']) for line in written.values()
        }
        written.update((line['seq'], line) for line in new)
        if not run.is_killed and ack != 'exit':
            calmed.update(entry.seq for entry in run.replays)
    replayed = sum(len(run.replays) for run in runs)
    if ack in ('none', 'prefix'):
        assert replayed > len(runs)  # the unacknowledged were written again
    if ack in ('all', 'exit') and not any(run.is_killed for run in runs):
        assert not replayed


def _check_edits(watched: _Watched) -> None:
    """Each message's newest edit is reported, unless the message was first
    read after it, and only edits that were made are."""
    for number in range(1, 12):
        source = _THREAD.key if _thread_of(number) else _TOP.key
        ts = _create_ts(number)
        edits = [
            f'{ts}@{_create_edited_ts(step)}' for step in _list_edit_steps(number, 12)
        ]
        reported = [
            id_
            for key, type_, id_ in watched.first_seen
            if (key, type_) == (source, 'slack.message_edited')
            and id_.startswith(f'{ts}@')
        ]
        final_text = f'edited at {_create_edited_ts(_list_edit_steps(number, 12)[-1])}'
        post_texts = [
            text for key, id_, text in watched.texts if (key, id_) == (source, ts)
        ]
        # Edits between two polls fold into the later one, so only the newest
        # is sure to be reported, unless the message was first read after it.
        # A replay repeats the text as first written.
        assert set(reported) <= set(edits)
        assert reported == sorted(reported)
        assert set(post_texts) == {post_texts[0]}
        assert edits[-1] in reported or post_texts[0] == final_text


@pytest.mark.parametrize(
    'start',
    [_start_from_saved_state(), _start_from_start_after()],
    ids=['saved_state', 'start_after'],
)
@pytest.mark.parametrize(
    ('linger', 'crash_after', 'ack'),
    [
        (timedelta(0), None, 'all'),
        (timedelta(seconds=0.03), None, 'exit'),
        (timedelta(seconds=0.3), None, 'prefix'),
        (timedelta(seconds=0.03), None, 'none'),
        (timedelta(seconds=0.03), timedelta(seconds=0.05), 'all'),
        (timedelta(seconds=0.03), timedelta(seconds=0.05), 'exit'),
        (timedelta(seconds=0.03), timedelta(seconds=0.05), 'prefix'),
        (timedelta(seconds=0.03), timedelta(seconds=0.05), 'none'),
    ],
)
async def test_run_once__where_a_run_ends_never_changes_what_is_emitted(
    start: tuple[_config.Config, _state.StateFile],
    linger: timedelta,
    crash_after: timedelta | None,
    ack: _Ack,
) -> None:
    """The design spec "Where a run ends never changes what is emitted", in
    ``docs/design.md``."""
    watched = await _watch_in_runs(start, linger, crash_after, ack)

    _check_delivery(watched.runs, ack)
    if crash_after is not None:
        assert any(run.is_killed and run.lines for run in watched.runs)
    first_seen = watched.first_seen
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
    _check_edits(watched)
    # GitHub can reveal events out of time order, and its whole-second times
    # don't order the events within one second, so only the set is fixed.
    assert sorted(
        id_
        for source, type_, id_ in first_seen
        if source == _PULL_REQUEST.key and type_.startswith('github.')
    ) == sorted(watched.github_ids)
    _check_quiet_reports(watched.runs)


def _check_quiet_reports(runs: list[_Run]) -> None:
    """Only the sources with a ``quiet_after`` are reported quiet, each report
    due ``quiet_after`` after its source went quiet or after its last report,
    and none twice."""
    reports: dict[tuple[str, str], dict[str, Any]] = {
        (line['source'], line['event']['id']): line['event']
        for run in runs
        for line in run.lines
        if line['event']['type'] == _QUIET
    }
    assert {source for source, _ in reports} == {_THREAD.key, _PULL_REQUEST.key}
    for source in [_THREAD.key, _PULL_REQUEST.key]:
        events = sorted(
            (event for (key, _), event in reports.items() if key == source),
            key=lambda event: event['due'],
        )
        for previous, event in zip([None, *events], events):
            due = datetime.fromisoformat(event['due'])
            assert event['id'] == event['time'] == event['due']
            assert due - datetime.fromisoformat(event['quiet_since']) >= _QUIET_AFTER
            if previous is not None and previous['quiet_since'] == event['quiet_since']:
                assert due - datetime.fromisoformat(previous['due']) >= _QUIET_AFTER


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


async def test_run_once__wakes_a_source_on_its_doorbell() -> None:
    fake_slack = _fake_slack.FakeSlack()
    fake_slack.post(_create_ts(1))
    fake_pubsub = _fake_pubsub.FakePubSub()
    config = create_rung_config(
        _TOP,
        quiet_timeout=timedelta(seconds=5),
        linger=timedelta(seconds=0.1),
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
            post_and_ring(fake_slack, fake_pubsub, _create_ts(2), delay=0.2),
        )
        _, out = await _run_helpers.run(
            config,
            _state.StateFile(),
            slack_client,
            pubsub_client=pubsub_client,
        )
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
        doorbell=create_doorbell_config(timedelta(minutes=1)),
        sources=(_TOP,),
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

    assert [record[:2] for record in _read_records(out)] == [
        ('botwatch:doorbell', 'botwatch.doorbell_failed'),
    ]
    [record] = [json.loads(line) for line in out.getvalue().splitlines()]
    assert (record['seq'], record['replay'], record['wake']) == (7, False, False)
    assert not state.buffer  # never replayed
    assert state.next_seq == 8
    assert lasted >= 0.3  # the failure didn't wake the caller
    # Without its doorbell, the source paced itself as usual.
    assert sum(r.url.path.endswith('history') for r in fake_slack.requests) > 2
