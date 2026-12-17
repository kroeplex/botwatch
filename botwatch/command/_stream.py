"""A command source's stream mode: one long-running command printing JSON
records, started after the last one saved, and started again whenever it
exits."""

import asyncio
import logging
import time
from .. import _delay
from .. import _source
from . import _lines
from . import _spec
from . import _state
from . import _supervisor
from dataclasses import dataclass
from dataclasses import field
from datetime import datetime
from datetime import timedelta

UP_FOR = timedelta(minutes=1)
"""How long a start must stay up for its exit not to count as failed, and for
the next start to wait only :data:`FIRST_BACKOFF`."""

FIRST_BACKOFF = timedelta(seconds=1)
"""How long the first start after an exit waits."""

MAX_BACKOFF = timedelta(minutes=1)

CHECKPOINT_INTERVAL = timedelta(minutes=1)
"""How often, at most, the source saves progress past records that don't
match."""

_READ_SIZE = 1 << 20
"""The most read at a time, in bytes."""

_logger = logging.getLogger(__name__)

type _Update = _source.Update[_state.CommandState, _state.CommandEvent]


@dataclass(eq=False)
class _Backoff:
    """How long each start after an exit waits: :data:`FIRST_BACKOFF`,
    doubling with each start up to :data:`MAX_BACKOFF`, and back to the first
    only once a start has stayed up for :data:`UP_FOR`."""

    _next: timedelta | None = None
    """The next wait, after the first."""

    def take(self, uptime: float) -> float:
        """Seconds to wait after a start that stayed up ``uptime`` seconds."""
        wait = (
            self._next
            if self._next is not None and uptime < UP_FOR.total_seconds()
            else FIRST_BACKOFF
        )
        self._next = min(wait * 2, MAX_BACKOFF)
        return wait.total_seconds()


@dataclass(eq=False)
class _Start:
    """One start of the command."""

    running: _supervisor.Running

    cursor: str | None
    """What it was started after, as ``BOTWATCH_CURSOR``."""

    started: float
    """When, by the monotonic clock."""

    splitter: _lines.LineSplitter

    is_first: bool = True
    """Whether its next line is its first."""

    async def read(self) -> list[_lines.Line] | None:
        """The lines that what it prints next completes, or ``None`` once its
        stdout has closed."""
        data = await self.running.stdout.read(_READ_SIZE)
        return self.splitter.feed(data) if data else None


@dataclass(eq=False)
class _Stream:
    """A stream source as it runs: how far it has read, apart from the state
    it last yielded, the records it holds, and its command, if it's
    running."""

    supervisor: _supervisor.Supervisor

    spec: _spec.CommandSpec

    saved: _state.CommandState
    """The state last yielded."""

    once: bool

    read: _state.CommandState = field(init=False)
    """How far it has read, without ``held_since``."""

    held: list[_state.RecordPrinted] = field(default_factory=list, init=False)
    """The records read and not yet reported."""

    checkpointed_at: float = field(default_factory=time.monotonic, init=False)

    failures: _spec.Failures = field(init=False)

    backoff: _Backoff = field(default_factory=_Backoff, init=False)

    start: _Start | None = field(default=None, init=False)
    """The command, while it runs."""

    restart_at: float = field(default=0.0, init=False)
    """When to start it next, by the monotonic clock, while it isn't
    running."""

    is_done: bool = field(default=False, init=False)
    """Whether a one-pass stream's command has exited."""

    def __post_init__(self) -> None:
        self.read = self.saved.model_copy(update={'held_since': None})
        self.failures = _spec.Failures(self.supervisor, self.spec)

    async def _begin(self) -> _Start:
        cursor = self.read.cursor
        running = await self.supervisor.spawn(
            self.spec.argv,
            label=self.spec.key,
            cwd=self.spec.cwd,
            env=_spec.build_environment(self.spec.env, cursor=cursor, once=self.once),
        )
        return _Start(
            running=running,
            cursor=cursor,
            started=time.monotonic(),
            splitter=_lines.LineSplitter(max_line=self.spec.max_line),
        )

    async def _end(self, start: _Start) -> None:
        """Reaps a start whose stdout has closed, counts it as failed if it
        exited non-zero before staying up :data:`UP_FOR`, and schedules the
        next. A one-pass stream is done, and raises
        :class:`~botwatch.command.CommandFailedError` for any non-zero
        exit."""
        if start.splitter.finish() is not None:
            _logger.warning('%s: skipped a last line with no newline', self.spec.key)
        status = await self.supervisor.finish(start.running)
        self.start = None
        uptime = time.monotonic() - start.started
        failure = _spec.describe_failure(_spec.describe_status(status), start.running)
        if self.once and status != 0:
            raise _spec.CommandFailedError(failure)
        if status != 0 and uptime < UP_FOR.total_seconds():
            self.failures.fail(failure)
        else:
            self.failures.succeed()
        self.is_done = self.once
        self.restart_at = time.monotonic() + self.backoff.take(uptime)

    def _take(self, start: _Start, line: _lines.Line, now: datetime) -> None:
        """Reads a line: past a record, holding it if ``include`` matches it,
        unless it's the start's first line and at the cursor it was started
        after."""
        is_first = start.is_first
        start.is_first = False
        if isinstance(line, _lines.Overlong):
            _logger.warning(
                '%s: skipped a line of %d bytes, more than %d',
                self.spec.key,
                line.length,
                self.spec.max_line,
            )
        elif (parsed := _spec.read_record(self.spec, line)) is not None and not (
            is_first and parsed.id == start.cursor
        ):
            self.read = self.read.model_copy(update={'cursor': parsed.id})
            if parsed.record is not None:
                self.held.append(
                    _state.RecordPrinted(id=parsed.id, time=now, record=parsed.record),
                )

    def _find_due(self, now: datetime) -> float | None:
        """Seconds until what it holds falls due, or while it holds nothing,
        until it may save progress it hasn't; ``None`` if neither, or while
        a resumed hold waits for its records to be read again."""
        due: float | None
        if self.saved.held_since is not None:
            due = (
                (self.saved.held_since + self.spec.delay - now).total_seconds()
                if self.held
                else None
            )
        elif self.read != self.saved:
            due = (
                self.checkpointed_at
                + CHECKPOINT_INTERVAL.total_seconds()
                - time.monotonic()
            )
        else:
            due = None
        return due

    def _find_wait(self, now: datetime) -> float | None:
        """Seconds until something is due: what it holds, its progress, or
        its command's next start; ``None`` while there's nothing to do but
        read."""
        restart = self.restart_at - time.monotonic() if self.start is None else None
        waits = [wait for wait in (self._find_due(now), restart) if wait is not None]
        return max(0.0, min(waits)) if waits else None

    async def read_on(self) -> None:
        """Starts the command if it's due, and reads what it prints next, or
        waits until something else is due."""
        if self.start is None and time.monotonic() >= self.restart_at:
            self.start = await self._begin()
        wait = self._find_wait(_delay.get_now())
        start = self.start
        if start is None:
            assert wait is not None  # a start is due
            await asyncio.sleep(wait)
        else:
            try:
                async with asyncio.timeout(wait):
                    lines = await start.read()
            except TimeoutError:
                lines = []
            if lines is None:
                await self._end(start)
            else:
                now = _delay.get_now()
                for line in lines:
                    self._take(start, line, now)

    def _report(self) -> _Update:
        return _source.Update(events=tuple(self.held), state=self.read)

    def choose_update(self, now: datetime) -> _Update | None:
        """What it yields: the report of what it holds, once due or without a
        delay; the checkpoint that starts holding; a checkpoint of progress
        past records that don't match, at most every
        :data:`CHECKPOINT_INTERVAL`, when it isn't holding; or nothing.

        A hold saved by an earlier run holds nothing yet, as its command
        prints the held records again after the saved cursor, so it reports
        once they're read, at once if it's due by then."""
        may_checkpoint = (
            time.monotonic() - self.checkpointed_at
            >= CHECKPOINT_INTERVAL.total_seconds()
        )
        update: _Update | None
        if self.saved.held_since is not None:
            update = (
                self._report()
                if self.held
                and _delay.is_due(self.saved.held_since, self.spec.delay, now)
                else None
            )
        elif self.held:
            update = (
                _source.Update(
                    events=(),
                    state=self.saved.model_copy(update={'held_since': now}),
                )
                if self.spec.delay
                else self._report()
            )
        elif self.read != self.saved and may_checkpoint:
            update = _source.Update(events=(), state=self.read)
        else:
            update = None
        return update

    def keep(self, update: _Update) -> None:
        """Notes that ``update`` was saved."""
        self.saved = update.state
        self.checkpointed_at = time.monotonic()
        if self.saved.held_since is None:
            self.held = []

    def close(self) -> None:
        if self.start is not None:
            self.supervisor.release(self.start.running)


async def watch_stream(
    supervisor: _supervisor.Supervisor,
    spec: _spec.CommandSpec,
    *,
    state: _state.CommandState,
    once: bool,
) -> _source.Source[_state.CommandState, _state.CommandEvent]:
    """Starts the command after ``state``'s cursor, and reports each record it
    prints, starting it again whenever it exits. See
    :func:`botwatch.command.watch`."""
    stream = _Stream(supervisor, spec, state, once)
    yield _source.Update(events=(), state=state)

    try:
        while not stream.is_done:
            await stream.read_on()
            update = stream.choose_update(_delay.get_now())
            if update is not None:
                yield update
                stream.keep(update)
    finally:
        stream.close()
