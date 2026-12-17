"""Running command sources in tests, on small scripts of their own."""

import asyncio
import botwatch
import contextlib
import dataclasses
import json
import sys
from botwatch import command
from collections.abc import AsyncIterator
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
