"""Running command sources in tests, on small scripts of their own."""

import asyncio
import botwatch
import contextlib
import dataclasses
import json
import sys
from ._file_helpers import create_include
from botwatch import _config
from botwatch import _state
from botwatch import command
from collections.abc import AsyncIterator
from collections.abc import Iterable
from collections.abc import Sequence
from datetime import timedelta
from pathlib import Path
from typing import Any

POLL = timedelta(seconds=0.01)

PYTHON = sys.executable

STREAM_SCRIPT = '''
import json, os, sys, time
records = [json.loads(line) for line in open(sys.argv[1]) if line.strip()]
cursor = os.environ.get('BOTWATCH_CURSOR')
with open(sys.argv[2], 'a') as starts:
    starts.write(json.dumps([cursor, os.environ.get('BOTWATCH_ONCE')]) + '\\n')
ids = [str(record.get('id')) for record in records]
start = ids.index(cursor) if cursor in ids else 0
for record in records[start:]:
    print(json.dumps(record), flush=True)
if not os.environ.get('BOTWATCH_ONCE') and len(sys.argv) > 3:
    sys.exit(int(sys.argv[3]))
while not os.environ.get('BOTWATCH_ONCE'):
    time.sleep(60)
'''
"""Prints the records in the file ``argv[1]`` from the one at
``BOTWATCH_CURSOR``, inclusively, as ``journalctl --after-cursor`` doesn't,
noting each start's cursor and ``BOTWATCH_ONCE`` in the file ``argv[2]``.
Then it exits with the status ``argv[3]``, if given, or waits forever unless
``BOTWATCH_ONCE`` is set."""

IGNORE_SIGTERM = '''
import os, signal, sys, time
signal.signal(signal.SIGTERM, signal.SIG_IGN)
open(sys.argv[1], 'w').write(str(os.getpid()))
while True:
    time.sleep(60)
'''
"""Ignores SIGTERM, writing its pid to the file ``argv[1]`` once it does."""


@dataclasses.dataclass(eq=False)
class Downs:
    """What a supervisor reported down, by source name."""

    reported: list[tuple[str, str]] = dataclasses.field(default_factory=list)

    changed: asyncio.Event = dataclasses.field(default_factory=asyncio.Event)

    def report(self, name: str, error: str) -> None:
        self.reported.append((name, error))
        self.changed.set()

    async def wait_for(self, count: int) -> None:
        while len(self.reported) < count:
            self.changed.clear()
            await self.changed.wait()


@contextlib.asynccontextmanager
async def open_supervisor(
    cwd: Path,
    downs: Downs | None = None,
) -> AsyncIterator[command.Supervisor]:
    """A started supervisor, closed on exit."""
    supervisor = command.Supervisor(cwd=str(cwd))
    supervisor.start(downs.report if downs is not None else lambda _n, _e: None)
    try:
        yield supervisor
    finally:
        await supervisor.aclose()


@contextlib.asynccontextmanager
async def open_started(
    cwd: Path,
    spec: command.CommandSpec,
    *,
    state: command.CommandState | None = None,
    once: bool = False,
    downs: Downs | None = None,
) -> AsyncIterator[botwatch.Source[command.CommandState, command.CommandEvent]]:
    """``spec``'s source on a supervisor in ``cwd``, past its opening
    checkpoint, closed on exit, and then the supervisor."""
    async with open_supervisor(cwd, downs) as supervisor:
        source = command.watch(supervisor, spec, state=state, once=once)
        async with contextlib.aclosing(source):
            await anext(source)
            yield source


async def pull_until_down(
    source: botwatch.Source[command.CommandState, command.CommandEvent],
    downs: Downs,
    count: int,
) -> None:
    """Pulls on ``source`` until ``downs`` holds ``count`` reports."""
    pulling = asyncio.ensure_future(anext(source))
    await downs.wait_for(count)
    pulling.cancel()
    with contextlib.suppress(asyncio.CancelledError):
        await pulling


def create_spec(argv: Sequence[str], **settings: Any) -> command.CommandSpec:
    return command.CommandSpec(
        name=settings.pop('name', 'test'),
        argv=tuple(argv),
        **{'poll_interval': POLL, **settings},
    )


def write_lines(path: Path, *records: Any) -> None:
    """Replaces the file at ``path`` with ``records``, each a JSON line, or a
    ``str`` as it is."""
    path.write_text(
        ''.join(
            record if isinstance(record, str) else json.dumps(record) + '\n'
            for record in records
        ),
    )


def read_starts(path: Path) -> list[tuple[str | None, str | None]]:
    """Each start of :data:`STREAM_SCRIPT`'s cursor and ``BOTWATCH_ONCE``."""
    return (
        [tuple(json.loads(line)) for line in path.read_text().splitlines()]
        if path.exists()
        else []
    )


def summarize(
    events: Sequence[command.CommandEvent],
) -> list[tuple[str, object]]:
    """Each event's ``id``, and its output or record."""
    return [
        (
            event.id,
            event.output if isinstance(event, command.OutputChanged) else event.record,
        )
        for event in events
    ]


async def take_events(
    source: botwatch.Source[command.CommandState, command.CommandEvent],
) -> botwatch.Update[command.CommandState, command.CommandEvent]:
    """The source's next update with events, past its checkpoints."""
    update = await anext(source)
    while not update.events:
        update = await anext(source)
    return update


TAIL = ['sh', '-c', 'exec tail -n +"${BOTWATCH_CURSOR:-1}" -f stream.jsonl']
"""A stream of the file ``stream.jsonl``, whose records' ids are their line
numbers, from the line at ``BOTWATCH_CURSOR``, inclusively, or else the
first."""

_JOB_STEPS = 12


def _create_job(number: int) -> dict[str, object]:
    return {'id': f'job-{number}', 'state': 'queued'}


def write_jobs(path: Path, numbers: Sequence[int]) -> None:
    """Replaces the file at ``path``, as a whole, with a queued job for each
    of ``numbers``, each followed by a job a ``json`` poll on ``state:
    queued`` skips."""
    replacement = path.with_name(f'{path.name}.new')
    write_lines(
        replacement,
        *(
            record
            for number in numbers
            for record in [
                _create_job(number),
                {'id': f'skip-{number}', 'state': 'done'},
            ]
        ),
    )
    replacement.replace(path)


def write_status(path: Path, step: int) -> None:
    replacement = path.with_name(f'{path.name}.new')
    replacement.write_text(f'step {step}\n')
    replacement.replace(path)


def list_jobs(step: int) -> list[int]:
    """The jobs queued at ``step`` of :func:`change_over_time`: each from its
    step for three steps, and job 0 from the start, apart from steps 2 to
    9."""
    return [
        *([0] if not 2 <= step <= 9 else []),
        *range(max(1, step - 2), step + 1),
    ]


def count_lines(path: Path) -> int:
    return len(path.read_text().splitlines())


async def change_over_time(directory: Path) -> list[str]:
    """At each of :data:`_JOB_STEPS` steps, 20ms apart, queues and finishes
    jobs, as :func:`list_jobs` has them, writes the step as the status, and
    appends a record to the stream that ``include`` matches, with one it
    doesn't. Returns the id each matching stream record takes."""
    ids: list[str] = []
    stream = directory / 'stream.jsonl'
    for step in range(1, _JOB_STEPS + 1):
        await asyncio.sleep(0.02)
        write_jobs(directory / 'jobs.jsonl', list_jobs(step))
        write_status(directory / 'status', step)
        number = count_lines(stream) + 1
        with stream.open('a') as out:
            out.write(json.dumps({'id': number, 'n': step}) + '\n')
            out.write(json.dumps({'id': number + 1, 'skip': step}) + '\n')
        ids.append(str(number))
    return ids


def create_command_files(directory: Path) -> None:
    """The files :func:`change_over_time` changes, as they start: a stream
    with one record before the sources start, which none reports."""
    write_jobs(directory / 'jobs.jsonl', list_jobs(0))
    write_status(directory / 'status', 0)
    write_lines(directory / 'stream.jsonl', {'id': 1, 'n': 0}, {'id': 2, 'skip': 0})


def check_status_events(events: Sequence[dict[str, Any]]) -> None:
    """A text poll's events, replays included, while :func:`change_over_time`
    ran: each status still in place at a poll, once, in order, under ids
    numbering them from 1, ending with the last."""
    first = list({event['id']: event for event in events}.values())
    assert [event['id'] for event in first] == [
        f'changed:{number}' for number in range(1, len(first) + 1)
    ]
    steps = [int(event['output'].removeprefix('step ')) for event in first]
    assert steps == sorted(set(steps))
    assert steps[-1] == _JOB_STEPS
    assert {event['type'] for event in events} == {'command.changed'}


def check_job_events(events: Sequence[dict[str, Any]]) -> None:
    """A ``json`` poll's events, replays included, while
    :func:`change_over_time` ran: each job still queued at a poll, once for
    each time it was queued, those finished at the end at most, and job 0
    at most once, for its return; and only queued jobs, under ids numbering
    the polls that found them."""
    first = list({event['id']: event for event in events}.values())
    numbers = [int(event['id'].partition(':')[0]) for event in first]
    assert numbers == sorted(numbers)
    jobs = [str(event['record']['id']) for event in first]
    assert [event['id'] for event in first] == [
        f'{number}:{job}' for number, job in zip(numbers, jobs)
    ]
    assert len(jobs) == len(set(jobs))
    finished = {f'job-{number}' for number in range(1, _JOB_STEPS + 1)}
    remaining = {f'job-{number}' for number in list_jobs(_JOB_STEPS) if number}
    assert remaining <= set(jobs) <= finished | {'job-0'}
    assert {event['record']['state'] for event in first} == {'queued'}


def check_stream_events(events: Sequence[dict[str, Any]], ids: list[str]) -> None:
    """A stream's events, replays included, while :func:`change_over_time`
    ran: each record ``include`` matches, once, in order."""
    assert list(dict.fromkeys(event['id'] for event in events)) == ids
    assert {event['type'] for event in events} == {'command.record'}


def check_command_events(lines: Iterable[dict[str, Any]], streamed: list[str]) -> None:
    """The events in output ``lines`` of :class:`SpecCommands`' sources, as
    :func:`check_status_events`, :func:`check_job_events` and
    :func:`check_stream_events` have them, given the ids ``streamed``."""
    events: dict[str, list[dict[str, Any]]] = {}
    for line in lines:
        events.setdefault(line['source'], []).append(line['event'])
    check_status_events(events.get('command:status', []))
    check_job_events(events.get('command:jobs', []))
    check_stream_events(events.get('command:stream', []), streamed)


@dataclasses.dataclass(frozen=True)
class SpecCommands:
    """Command sources on the files :func:`change_over_time` changes, in
    ``directory``."""

    directory: Path

    status: _config.CommandSourceConfig
    """Polls the status file's text."""

    jobs: _config.CommandSourceConfig
    """Polls the jobs file, as JSON lines, for those queued."""

    stream: _config.CommandSourceConfig
    """Streams the stream file, from its cursor."""

    @classmethod
    def create(cls, directory: Path, delay: timedelta) -> 'SpecCommands':
        """The sources, polling every 50ms, the status and the stream held
        for ``delay``, on files as they start."""
        create_command_files(directory)
        poll = timedelta(seconds=0.05)
        return cls(
            directory=directory,
            status=_config.CommandSourceConfig(
                type='command',
                name='status',
                argv=('cat', 'status'),
                poll_interval=poll,
                delay=delay,
            ),
            jobs=_config.CommandSourceConfig(
                type='command',
                name='jobs',
                format='json',
                argv=('cat', 'jobs.jsonl'),
                include=create_include({'state': 'queued'}),
                poll_interval=poll,
            ),
            stream=_config.CommandSourceConfig(
                type='command',
                name='stream',
                mode='stream',
                argv=tuple(TAIL),
                include=create_include({'n': r'\d+'}),
                delay=delay,
            ),
        )

    @property
    def sources(self) -> tuple[_config.CommandSourceConfig, ...]:
        return self.status, self.jobs, self.stream

    def list_started(self) -> tuple[_config.CommandSourceConfig, ...]:
        """The sources, each with a ``start_after`` of what the files start
        with."""
        return (
            self.status.model_copy(update={'start_after': 'step 0'}),
            self.jobs.model_copy(
                update={'start_after': tuple(f'job-{n}' for n in list_jobs(0))},
            ),
            self.stream.model_copy(update={'start_after': '2'}),
        )

    def create_states(self) -> dict[_config.SourceKey, command.CommandState]:
        """Each source's state, knowing what the files start with."""
        return {
            self.status.key: command.CommandState(
                output=command.compute_output_digest('step 0'),
            ),
            self.jobs.key: command.CommandState(
                ids=tuple(sorted(f'job-{n}' for n in list_jobs(0))),
            ),
            self.stream.key: command.CommandState(cursor='2'),
        }

    def is_caught_up(self, state: _state.StateFile) -> bool:
        """Whether the sources in ``state`` have reported everything
        :func:`change_over_time` did, holding nothing back."""
        status = state.sources.get(self.status.key)
        jobs = state.sources.get(self.jobs.key)
        stream = state.sources.get(self.stream.key)
        return (
            isinstance(status, command.CommandState)
            and status.held_since is None
            and status.output == command.compute_output_digest(f'step {_JOB_STEPS}')
            and isinstance(jobs, command.CommandState)
            and jobs.ids == tuple(sorted(f'job-{n}' for n in list_jobs(_JOB_STEPS)))
            and isinstance(stream, command.CommandState)
            and stream.held_since is None
            and stream.cursor is not None
            and int(stream.cursor) >= count_lines(self.directory / 'stream.jsonl') - 1
        )
