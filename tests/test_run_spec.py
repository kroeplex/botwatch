"""The design spec "Where a run ends never changes what is emitted", in
``docs/design.md``."""

# pylint: disable=protected-access

import asyncio
import contextlib
import dataclasses
import io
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
from ._iam_helpers import check_iam_events
from ._iam_helpers import create_fake_iam
from ._iam_helpers import grant_over_time
from ._iam_helpers import list_iam_triples
from ._iam_helpers import list_starting_bindings
from ._pubsub_helpers import SOURCE as PUBSUB_SOURCE
from ._pubsub_helpers import create_fake
from ._pubsub_helpers import encode
from ._run_helpers import PARENT
from ._run_helpers import PULL_REQUEST
from ._run_helpers import THREAD
from ._run_helpers import TOP
from ._run_helpers import create_clients
from ._run_helpers import create_ring_config
from ._run_helpers import create_ts
from ._run_helpers import read_records
from botwatch import _config
from botwatch import _defaults
from botwatch import _run
from botwatch import _state
from botwatch import file
from botwatch import gcp_iam
from botwatch import git
from botwatch import github
from botwatch import pubsub
from botwatch import slack
from botwatch.file import _watch as _file_watch
from collections.abc import Callable
from collections.abc import Coroutine
from datetime import datetime
from datetime import timedelta
from pathlib import Path
from typing import Any
from typing import Literal


def _read_texts(out: io.StringIO) -> list[tuple[str, str, str]]:
    """Each Slack record's source, event id and text."""
    records = [json.loads(line) for line in out.getvalue().splitlines()]
    return [
        (record['source'], record['event']['id'], record['event']['text'])
        for record in records
        if record['event']['type'].startswith('slack.')
    ]


def _thread_of(number: int) -> str | None:
    """Where message ``number`` is posted: odd ones in the thread, even ones at
    the top level."""
    return PARENT if number % 2 else None


def _create_edited_ts(step: int) -> str:
    """The ``ts`` of the edits made at a step of :func:`_post_over_time`."""
    return f'{1785600000 + step}.000500'


def _list_edit_steps(number: int, count: int) -> list[int]:
    """The steps of :func:`_post_over_time` that edit message ``number``."""
    return [step for step in [number + 1, number + 2] if step <= count]


_RINGS = 'projects/me/subscriptions/botwatch-rings'
"""The doorbell's subscription."""

_SAFETY_NET = timedelta(seconds=0.005)
"""The doorbell's safety net, as short as the Slack sources' own poll
interval, so that a ring changes only when they poll."""


async def _post_over_time(
    fake: _fake_slack.FakeSlack,
    count: int,
    fake_pubsub: _fake_pubsub.FakePubSub,
) -> list[str]:
    """Posts ``count`` messages 20ms apart, alternating between the thread and
    the top level, and edits each at each of the next two steps, ringing the
    doorbell for each, as a publisher would. Returns the ring's message
    IDs."""
    rings: list[str] = []

    def ring(number: int, edited_ts: str | None = None) -> None:
        thread_ts = _thread_of(number)
        message = {
            'ts': create_ts(number),
            **({'thread_ts': thread_ts} if thread_ts is not None else {}),
            **({'edited': {'ts': edited_ts}} if edited_ts is not None else {}),
        }
        event = (
            {'subtype': 'message_changed', 'message': message}
            if edited_ts is not None
            else message
        )
        rings.extend(
            fake_pubsub.publish_message(attributes=attributes, subscription=_RINGS)
            for attributes in slack.doorbells(
                {'type': 'message', 'channel': _fake_slack.CONVERSATION, **event},
            )
        )

    for number in range(1, count + 1):
        await asyncio.sleep(0.02)
        fake.post(create_ts(number), thread_ts=_thread_of(number))
        ring(number)
        for edited in [number - 2, number - 1]:
            if edited >= 1:
                fake.edit(
                    create_ts(edited),
                    edited_ts=_create_edited_ts(number),
                    thread_ts=_thread_of(edited),
                )
                ring(edited, _create_edited_ts(number))
    return rings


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


@dataclasses.dataclass(frozen=True)
class _Local:
    """A JSON-lines file, a git repository and a Pub/Sub subscription, each
    with some history before the sources start, and the sources that watch
    them, each holding what it finds for a moment."""

    path: Path

    repo: GitRepo

    base: str
    """The commit ``main`` is at as the sources start."""

    steps: tuple[str, ...]
    """The commit ``main`` moves to at each step of :func:`_commit_over_time`,
    made in advance."""

    parents: dict[str, list[str]]
    """Each commit that lands after ``base``, by SHA, with its parents."""

    file_source: _config.FileSourceConfig

    git_source: _config.GitSourceConfig

    fake_pubsub: _fake_pubsub.FakePubSub

    started: datetime
    """When the Pub/Sub source starts, by Pub/Sub's clock: after a backlog
    that it never reports."""

    pubsub_source: _config.PubSubSourceConfig

    fake_iam: _fake_iam.FakeIam

    iam_source: _config.GcpIamSourceConfig
    """Watches one member's bindings in a bucket's policy, which another
    member's are written to as well."""

    def is_caught_up(self, state: _state.StateFile) -> bool:
        """Whether the file, git, Pub/Sub and IAM sources in ``state`` have
        reported everything, holding nothing back, and the source's
        subscription has had every message acknowledged."""
        file_state = state.sources.get(self.file_source.key)
        git_state = state.sources.get(self.git_source.key)
        pubsub_state = state.sources.get(self.pubsub_source.key)
        iam_state = state.sources.get(self.iam_source.key)
        return (
            isinstance(iam_state, gcp_iam.IamState)
            and {binding.triple for binding in iam_state.bindings}
            == list_iam_triples(self.fake_iam)
        ) and (
            isinstance(file_state, file.FileState)
            and file_state.held_since is None
            and file_state.offset == self.path.stat().st_size
            and isinstance(git_state, git.GitState)
            and git_state.held_since is None
            and git_state.cursor == self.steps[-1]
            and isinstance(pubsub_state, pubsub.PubSubState)
            and pubsub_state.held_since is None
            and not self.fake_pubsub.count_unacknowledged()
        )

    @classmethod
    def create(cls, directory: Path) -> '_Local':
        path = directory / 'log.jsonl'
        append(path, {'n': 0}, {'skip': 0})
        repo = GitRepo.create(directory / 'repo')
        repo.commit('before')
        base = repo.commit('base')
        parents: dict[str, list[str]] = {}
        steps: list[str] = []
        for number in range(1, 13):
            main = steps[-1] if steps else base
            if number == 5:  # a merge
                side = repo.commit('side', parents=[main], ref=None)
                beside = repo.commit('beside', parents=[main], ref=None)
                parents |= {side: [main], beside: [main]}
                merged = [beside, side]
            else:
                merged = [main]
            steps.append(repo.commit(f'step {number}', parents=merged, ref=None))
            parents[steps[-1]] = merged
        delay = timedelta(seconds=0.03)
        fake_pubsub = create_fake(skew=timedelta(minutes=5))
        started = fake_pubsub.now()
        fake_pubsub.publish_message(
            encode({'n': 0}),
            publish_time=started - timedelta(seconds=1),
        )
        return cls(
            path=path,
            repo=repo,
            base=base,
            steps=tuple(steps),
            parents=parents,
            file_source=_config.FileSourceConfig(
                type='file',
                path=str(path),
                include=create_include({'n': r'\d+'}),
                fields=('n',),
                poll_interval=timedelta(seconds=0.02),
                delay=delay,
            ),
            git_source=_config.GitSourceConfig(
                type='git',
                repo=str(repo.path),
                ref=MAIN,
                poll_interval=timedelta(seconds=0.05),
                delay=delay,
            ),
            fake_pubsub=fake_pubsub,
            started=started,
            pubsub_source=PUBSUB_SOURCE.model_copy(
                update={
                    'include': create_include({'data.n': r'\d+'}),
                    'fields': ('data.n',),
                    'delay': delay,
                },
            ),
            fake_iam=create_fake_iam(),
            iam_source=_config.GcpIamSourceConfig(
                type='gcp_iam',
                resource=_fake_iam.BUCKET,
                member=_fake_iam.MEMBER,
                poll_interval=timedelta(seconds=0.01),
            ),
        )


async def _append_over_time(path: Path, count: int) -> list[str]:
    """Appends ``count`` records that a file source includes 20ms apart, each
    with one it doesn't, returning the ``id`` each included one takes."""
    ids: list[str] = []
    for number in range(1, count + 1):
        await asyncio.sleep(0.02)
        offset = append(path, {'n': number}, {'skip': number})[0]
        ids.append(f'0:{offset}')
    return ids


async def _publish_over_time(fake: _fake_pubsub.FakePubSub, count: int) -> list[str]:
    """Publishes ``count`` messages that a Pub/Sub source includes 20ms apart,
    each with one it doesn't, and has Pub/Sub deliver again whatever is
    leased twice along the way, returning the ID of each included one."""
    ids: list[str] = []
    for number in range(1, count + 1):
        await asyncio.sleep(0.02)
        ids.append(fake.publish_message(encode({'n': number})))
        fake.publish_message(encode({'skip': number}))
        if number in (4, 9):
            fake.expire_leases()
    return ids


async def _commit_over_time(local: _Local) -> dict[str, list[str]]:
    """Moves ``main`` along :attr:`_Local.steps` 20ms apart, as commits and a
    merge land on it, returning each commit's parents, by SHA."""
    for sha in local.steps:
        await asyncio.sleep(0.02)
        local.repo.write_ref(MAIN, sha)
    return local.parents


_WATCHING_EDITS = {'edit_window': timedelta(days=36500)}
"""An edit window that reaches back to the long-past ``ts`` the tests post at."""

_DISCOVERING = {'discover_threads': True, **_WATCHING_EDITS}

type _Start = Callable[[_Local], tuple[_config.Config, _state.StateFile]]


def _start_from_saved_state(local: _Local) -> tuple[_config.Config, _state.StateFile]:
    sources = (
        TOP.model_copy(update=_DISCOVERING),
        THREAD.model_copy(update=_WATCHING_EDITS),
        PULL_REQUEST,
        local.file_source,
        local.git_source,
        local.pubsub_source,
        local.iam_source,
    )
    doorbell = _config.DoorbellConfig(
        poll_interval=_SAFETY_NET,
        pubsub=_config.PubSubDoorbellConfig(
            topic=_fake_pubsub.TOPIC, subscription=_RINGS
        ),
    )
    return _config.Config(doorbell=doorbell, sources=sources), _state.StateFile(
        sources={
            TOP.key: slack.SlackState(after=PARENT),
            THREAD.key: slack.SlackState(after=PARENT),
            PULL_REQUEST.key: github.GitHubState(
                after=_fake_github.at(0),
                head=_fake_github.HEAD,
            ),
            local.file_source.key: _file_watch._start(str(local.path)),
            local.git_source.key: git.GitState(cursor=local.base),
            local.pubsub_source.key: pubsub.PubSubState(started=local.started),
            local.iam_source.key: gcp_iam.IamState(
                bindings=list_starting_bindings([_fake_iam.MEMBER]),
            ),
        },
    )


def _start_from_start_after(local: _Local) -> tuple[_config.Config, _state.StateFile]:
    return (
        _config.Config(
            sources=(
                TOP.model_copy(update={'start_after': PARENT, **_DISCOVERING}),
                THREAD.model_copy(
                    update={'start_after': PARENT, **_WATCHING_EDITS},
                ),
                PULL_REQUEST.model_copy(update={'start_after': _fake_github.at(0)}),
                local.file_source.model_copy(
                    update={'start_after': local.path.stat().st_size},
                ),
                local.git_source.model_copy(update={'start_after': local.base}),
                local.pubsub_source.model_copy(
                    update={'start_after': local.started},
                ),
                # Another member's entry is ignored.
                local.iam_source.model_copy(
                    update={
                        'start_after': list_starting_bindings(
                            [_fake_iam.MEMBER, _fake_iam.OTHER],
                        ),
                    },
                ),
                create_ring_config(_SAFETY_NET, subscription=_RINGS),
            ),
        ),
        _state.StateFile(),
    )


def _list_holding(state: _state.StateFile) -> set[str]:
    """The types of the file, git and Pub/Sub sources in ``state`` holding
    events back."""
    return {
        stored.type
        for stored in state.sources.values()
        if isinstance(stored, file.FileState | git.GitState | pubsub.PubSubState)
        and stored.held_since is not None
    }


_REPORTED = create_ts(13)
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

    appended: list[str]
    """The IDs of the records appended that the file source includes."""

    landed: dict[str, list[str]]
    """Each commit that landed, by SHA, with its parents."""

    published: list[str]
    """The IDs of the messages published that the Pub/Sub source includes."""

    held: set[str]
    """The types of the sources a run saved holding events back."""

    iam_triples: set[tuple[str, str, str | None]]
    """The watched member's triples in the bucket's policy at the end."""

    rung: list[str]
    """The ID of each doorbell rung for a message posted or edited."""

    acknowledged: list[str]
    """The ID of each message acknowledged in Pub/Sub, rings included."""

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


async def _await_kill(crash_after: timedelta, out: io.StringIO) -> None:
    """Returns ``crash_after`` from now, or later, once ``out`` holds output,
    so that a killed run has always written something, however long a loaded
    machine takes to start one."""
    await asyncio.sleep(crash_after.total_seconds())
    while not out.getvalue():
        await asyncio.sleep(0.001)


async def _run_until_killed(
    running: Coroutine[Any, Any, _state.StateFile],
    crash_after: timedelta,
    out: io.StringIO,
) -> bool:
    """Runs ``running`` and kills it as :func:`_await_kill` says, unless it
    ends first. Returns whether it was killed."""
    run = asyncio.ensure_future(running)
    kill = asyncio.ensure_future(_await_kill(crash_after, out))
    await asyncio.wait({run, kill}, return_when=asyncio.FIRST_COMPLETED)
    is_killed = not run.done()
    kill.cancel()
    run.cancel()
    with contextlib.suppress(asyncio.CancelledError):
        await kill
    if is_killed:
        with contextlib.suppress(asyncio.CancelledError):
            await run
    else:
        await run
    return is_killed


@dataclasses.dataclass
class _Caller:
    """Runs botwatch as a caller does, carrying the state from run to run as
    each saves it, and acknowledging as :attr:`ack` says. With
    :attr:`crash_after`, every other run is killed that long after it starts,
    or later, once it has written something, leaving the state of its last
    save."""

    clients: _config.Clients

    fake_pubsub: _fake_pubsub.FakePubSub

    fake_iam: _fake_iam.FakeIam

    ack: _Ack

    crash_after: timedelta | None

    runs: list[_Run] = dataclasses.field(default_factory=list)

    crashes: bool = False
    """Whether the next run is killed."""

    acked: int = 0
    """The ``--ack`` it passes next."""

    held: set[str] = dataclasses.field(default_factory=set)
    """The types of the sources a run has saved holding events back."""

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
            self.held |= _list_holding(state)
            await asyncio.sleep(0)  # so that a kill can land inside a save

        out = io.StringIO()
        is_killed = False
        async with (
            self.fake_pubsub.create_client() as pubsub_client,
            self.fake_iam.create_client() as iam_client,
        ):
            # An engine serves one run, and so does the doorbell on it.
            engine = pubsub.PubSubEngine(pubsub_client)
            running = _run.run_once(
                config,
                state,
                clients=dataclasses.replace(
                    self.clients,
                    pubsub=engine,
                    gcp_iam=iam_client,
                    doorbell=(
                        config.ring.create(engine) if config.ring is not None else None
                    ),
                ),
                out=out,
                save=save,
            )
            if self.crash_after is not None and self.crashes:
                is_killed = await _run_until_killed(running, self.crash_after, out)
            else:
                await running
        lines = [json.loads(line) for line in out.getvalue().splitlines()]
        self.runs.append(_Run(list(state.buffer), lines, is_killed))
        self.acked = (
            _choose_ack(self.ack, lines, self.acked) if self.ack != 'exit' else 0
        )
        self.crashes = self.crash_after is not None and not self.crashes
        return saved[-1]


async def _drain(
    caller: _Caller,
    config: _config.Config,
    state: _state.StateFile,
    local: _Local,
) -> _state.StateFile:
    """Runs until a run finds nothing new, and the file and git sources have
    reported everything, so that every source has read the last activity
    before more pushes it off the page. These runs wait longer, so that a
    loaded machine's slow git calls still finish inside one."""
    draining = config.model_copy(update={'quiet_timeout': timedelta(seconds=0.5)})
    state = await caller.run(draining, state)
    for _ in range(100):
        if local.is_caught_up(state) and not any(
            not line['replay'] for line in caller.runs[-1].lines
        ):
            break
        state = await caller.run(draining, state)
    assert local.is_caught_up(state), state.sources
    return state


async def _watch_in_runs(
    start: _Start,
    directory: Path,
    linger: timedelta,
    crash_after: timedelta | None,
    ack: _Ack,
) -> _Watched:
    """Runs botwatch again and again, as a :class:`_Caller`, from ``start``'s
    sources and state, with the doorbell, set through the ``doorbell`` key or
    as a ring source, while messages, edits, comments, reviews, records,
    commits and Pub/Sub messages arrive, and until a run finds nothing new and
    nothing is held.
    Then, with a run between each, it posts :data:`_REPORTED`, its first
    reply, and, having removed the thread source, a reply to that thread."""
    fake = _fake_slack.FakeSlack()
    fake.post(PARENT)
    fake_github = _fake_github.FakeGitHub()
    local = _Local.create(directory)
    config, state = start(local)
    config = config.model_copy(
        update={
            'quiet_timeout': timedelta(seconds=0.1),
            'linger': linger,
            'ack': 'exit' if ack == 'exit' else 'explicit',
            'defaults': _defaults.Defaults(
                slack=_defaults.SlackDefaults(quiet_after=_QUIET_AFTER),
                github=_defaults.GitHubDefaults(quiet_after=_QUIET_AFTER),
            ),
        },
    )

    async with (
        fake.create_client() as client,
        fake_github.create_client() as github_client,
    ):
        caller = _Caller(
            create_clients(client, github_client),
            local.fake_pubsub,
            local.fake_iam,
            ack,
            crash_after,
            crashes=crash_after is not None,
        )
        posters = asyncio.gather(
            _post_over_time(fake, 12, local.fake_pubsub),
            _post_to_github_over_time(fake_github, 12),
            _append_over_time(local.path, 12),
            _commit_over_time(local),
            _publish_over_time(local.fake_pubsub, 12),
            grant_over_time(local.fake_iam, 12),
        )
        while not posters.done():
            state = await caller.run(config, state)
        caller.crashes = False
        state = await _drain(caller, config, state, local)
        fake.post(_REPORTED)
        state = await caller.run(config, state)
        fake.post(create_ts(14), thread_ts=_REPORTED)
        state = await caller.run(config, state)
        removed = state.sources[THREAD.key]
        assert isinstance(removed, slack.SlackState)
        config = config.without([THREAD.key])
        fake.post(create_ts(15), thread_ts=PARENT)
        state = await caller.run(config, state)
        caller.crashes = False
        await caller.run(config, state)

    return _Watched(
        runs=caller.runs,
        records=read_records(_join(caller.runs)),
        texts=_read_texts(_join(caller.runs)),
        announcements=_read_announcements(_join(caller.runs)),
        github_ids=_list_github_ids(fake_github),
        removed_after=removed.after,
        appended=posters.result()[2],
        landed=posters.result()[3],
        published=posters.result()[4],
        held=caller.held,
        iam_triples=list_iam_triples(local.fake_iam),
        rung=posters.result()[0],
        acknowledged=local.fake_pubsub.acked_messages,
    )


def _join(runs: list[_Run]) -> io.StringIO:
    """Every run's output, one after another."""
    return io.StringIO(
        ''.join(json.dumps(line) + '\n' for run in runs for line in run.lines),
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
        source = THREAD.key if _thread_of(number) else TOP.key
        ts = create_ts(number)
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
    [_start_from_saved_state, _start_from_start_after],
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
@pytest.mark.timeout(30)  # runs botwatch dozens of times, with git
async def test_run_once__where_a_run_ends_never_changes_what_is_emitted(
    start: _Start,
    linger: timedelta,
    crash_after: timedelta | None,
    ack: _Ack,
    tmp_path: Path,
) -> None:
    """The design spec "Where a run ends never changes what is emitted", in
    ``docs/design.md``."""
    watched = await _watch_in_runs(start, tmp_path, linger, crash_after, ack)

    _check_delivery(watched.runs, ack)
    if crash_after is not None:
        assert any(run.is_killed and run.lines for run in watched.runs)
    first_seen = watched.first_seen
    posted = 'slack.message_posted'
    assert [
        id_ for source, type_, id_ in first_seen if (source, type_) == (TOP.key, posted)
    ] == [*(create_ts(number) for number in range(2, 13, 2)), _REPORTED]
    thread_posts = [
        id_
        for source, type_, id_ in first_seen
        if (source, type_) == (THREAD.key, posted)
    ]
    assert thread_posts == [create_ts(number) for number in range(1, 13, 2)]
    # Every reply no thread source reported is covered by an announcement from
    # before it: the reply to the removed thread from the source's `after`,
    # and the first reply to a reported message from that message's `ts`.
    assert watched.announcements == {
        (PARENT, watched.removed_after, create_ts(15)),
        (_REPORTED, _REPORTED, create_ts(14)),
    }
    assert watched.removed_after == thread_posts[-1]
    _check_edits(watched)
    # GitHub can reveal events out of time order, and its whole-second times
    # don't order the events within one second, so only the set is fixed.
    assert sorted(
        id_
        for source, type_, id_ in first_seen
        if source == PULL_REQUEST.key and type_.startswith('github.')
    ) == sorted(watched.github_ids)
    _check_local(watched)
    _check_pubsub(watched)
    _check_iam(watched)
    _check_quiet_reports(watched.runs)
    # The doorbell, on the engine the Pub/Sub source uses, never went down,
    # which `_check_delivery` would have caught, and every ring was answered.
    assert set(watched.rung) <= set(watched.acknowledged)


def _check_local(watched: _Watched) -> None:
    """The file source's records, as one sequence, and the git source's
    commits, as one set with each commit after its parents."""
    assert {'file', 'git'} <= watched.held
    first_seen = watched.first_seen
    appended = [
        id_
        for source, type_, id_ in first_seen
        if source.startswith('file:') and type_ == 'file.record_appended'
    ]
    assert len(watched.appended) == 12
    assert appended == watched.appended
    landed = [
        id_
        for source, type_, id_ in first_seen
        if source.startswith('git:') and type_ == 'git.commit_landed'
    ]
    assert len(watched.landed) == 14
    assert sorted(landed) == sorted(watched.landed)
    for sha, parents in watched.landed.items():
        assert all(
            landed.index(parent) < landed.index(sha)
            for parent in parents
            if parent in watched.landed
        )
    # Nothing was rewound, forced or skipped.
    assert {
        type_ for source, type_, _ in first_seen if source.startswith(('file:', 'git:'))
    } == {
        'file.record_appended',
        'git.commit_landed',
    }


def _check_pubsub(watched: _Watched) -> None:
    """The Pub/Sub source's messages, as one set: each one published after it
    started that it includes, and nothing else, each reported new only once,
    however often Pub/Sub delivered it."""
    assert 'pubsub' in watched.held
    reported = [
        (line['event']['id'], line['replay'])
        for run in watched.runs
        for line in run.lines
        if line['source'].startswith('pubsub:')
    ]
    # One saved by a run killed before it wrote it first appears as a replay.
    new = [id_ for id_, is_replay in reported if not is_replay]
    assert len(watched.published) == 12
    assert {id_ for id_, _is_replay in reported} == set(watched.published)
    assert len(new) == len(set(new))
    assert new
    assert {
        type_ for source, type_, _ in watched.records if source.startswith('pubsub:')
    } == {'pubsub.message_received'}


def _check_iam(watched: _Watched) -> None:
    check_iam_events(
        [
            line['event']
            for run in watched.runs
            for line in run.lines
            if line['source'].startswith('gcp_iam:')
        ],
        watched.iam_triples,
    )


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
    assert {source for source, _ in reports} == {THREAD.key, PULL_REQUEST.key}
    for source in [THREAD.key, PULL_REQUEST.key]:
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
