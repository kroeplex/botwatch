"""One run: select over the configured sources, save each update with its
events in the buffer, and write them, then report the sources that have gone
quiet.

Held to the design spec "where a run ends never changes what is emitted"; see
the Design specs section of ``docs/design.md``.
"""

import asyncio
import contextlib
import logging
import pydantic
import turbopipes
import uuid
from . import _config
from . import _quiet
from . import _select
from . import _source
from . import _state
from . import _utils
from . import slack
from collections.abc import AsyncGenerator
from collections.abc import Awaitable
from collections.abc import Callable
from collections.abc import Collection
from collections.abc import Sequence
from dataclasses import dataclass
from dataclasses import field
from datetime import datetime
from datetime import timezone
from typing import Annotated
from typing import Literal
from typing import TextIO

_logger = logging.getLogger(__name__)


class SourceFailed(_source.Event):
    """A source raised. It stays down for the rest of the run."""

    type: Literal['botwatch.source_failed'] = 'botwatch.source_failed'

    error: str
    """What the source raised."""


class DoorbellFailed(_source.Event):
    """The doorbell went down. Slack sources pace themselves without it until it
    comes back up."""

    type: Literal['botwatch.doorbell_failed'] = 'botwatch.doorbell_failed'

    error: str
    """Why it went down."""


class SourceDown(_source.Event):
    """A source went down: its Pub/Sub subscription, which reopens with
    backoff, or its command, which failed three runs in a row and is tried
    again. It recovers within the run."""

    type: Literal['botwatch.source_down'] = 'botwatch.source_down'

    error: str
    """Why it went down."""


DOORBELL_KEY = _config.SourceKey('botwatch:doorbell')
"""The key a :class:`DoorbellFailed` is written under, reserved for it."""


type OutputEvent = Annotated[
    _config.SourceEvent
    | _quiet.SourceQuiet
    | SourceFailed
    | DoorbellFailed
    | SourceDown,
    pydantic.Field(discriminator='type'),
]
"""Every event a run can write."""

type _Failure = SourceFailed | DoorbellFailed | SourceDown
"""What a run writes as it happens, and never buffers."""

_FAILURES = (SourceFailed, DoorbellFailed, SourceDown)


class Record(pydantic.BaseModel):
    """One line of output."""

    model_config = pydantic.ConfigDict(frozen=True)

    seq: int
    """What the caller acknowledges, with ``--ack``, to say it has handled
    this record and every one before it."""

    replay: bool
    """Whether it repeats a buffered event, printed by an earlier run and not
    yet acknowledged."""

    wake: bool
    """Whether it can end the wait: true for a new event, and for a replay
    that hasn't woken the caller before; false for a replay riding along, for
    a failure, and for a report that a source has gone quiet."""

    source: _config.SourceKey

    event: OutputEvent


type Save = Callable[[_state.StateFile], Awaitable[None]]
"""Saves the state file, as :meth:`botwatch._state.StateStore.save` does."""


class OutputError(Exception):
    """Writing to the output failed, such as because its reader has gone."""


def wakes(event: OutputEvent) -> bool:
    """Whether ``event``, new or replayed for the first time, wakes the
    caller: all but failures and reports that a source has gone quiet."""
    return not isinstance(event, (*_FAILURES, _quiet.SourceQuiet))


def create_source_down(error: str) -> SourceDown:
    return SourceDown(id=uuid.uuid4().hex, time=datetime.now(timezone.utc), error=error)


def create_failure(error: BaseException) -> SourceFailed:
    return SourceFailed(
        id=uuid.uuid4().hex,
        time=datetime.now(timezone.utc),
        error=repr(error),
    )


def _find_seeding(
    config: _config.Config,
    loaded: _state.StateFile,
    started: Collection[_config.SourceKey],
) -> dict[_config.SourceKey, _config.SourceState]:
    """The states in ``loaded`` of the thread sources no longer configured
    whose conversation's top level discovers threads and hasn't yet delivered
    its starting checkpoint, which is seeded from them."""
    discovering = {
        resolved.conversation
        for source in config.watched
        if isinstance(resolved := config.resolve(source), _config.SlackSourceConfig)
        and resolved.discover_threads
        and resolved.key not in started
    }
    return {
        key: stored
        for key, stored in loaded.sources.items()
        if config.find(key) is None
        and (parsed := _config.parse_thread_key(key)) is not None
        and parsed[0] in discovering
    }


@dataclass(eq=False)
class _Ledger:
    """The run's state file as it goes, and its output. It's the run's only
    saver, and saves one thing at a time.

    It saves each update, with its events in the buffer, before writing them,
    so whatever has been written is in the saved buffer until acknowledged.
    Each source's activity is saved with the update that shows it, and each
    report that a source has gone quiet with the time it was made.
    """

    config: _config.Config

    loaded: _state.StateFile
    """The state the run started from."""

    save: Save | None

    writer: _utils.lines.LineWriter

    state: _state.StateFile = field(init=False)
    """The state as last saved, or as loaded."""

    latest: dict[_config.SourceKey, _config.SourceState] = field(init=False)
    """Each configured source's latest state."""

    active: dict[_config.SourceKey, _quiet.Activity] = field(init=False)
    """Each configured source's activity: as loaded, or else from the run's
    start."""

    replayed: frozenset[int] = frozenset()
    """The ``seq`` of each buffered event this run replays."""

    started: frozenset[_config.SourceKey] = frozenset()
    """The configured sources that have delivered their starting checkpoint."""

    is_woken: bool = False
    """Whether it has written a record that wakes the caller."""

    def __post_init__(self) -> None:
        self.state = self.loaded
        self.latest = {
            source.key: self.loaded.sources[source.key]
            for source in self.config.watched
            if source.key in self.loaded.sources
        }
        now = _quiet.get_now()
        self.active = {
            source.key: (
                self.loaded.active[source.key]
                if source.key in self.loaded.active
                else _quiet.Activity(at=now)
            )
            for source in self.config.watched
        }

    def write(self, record: Record) -> None:
        self.writer.write(record.model_dump_json() + '\n')
        self.is_woken = self.is_woken or record.wake

    def replay(self) -> None:
        """Writes the buffer, in order, noting what it replayed."""
        self.replayed = frozenset(entry.seq for entry in self.state.buffer)
        for entry in self.state.buffer:
            self.write(
                Record(
                    seq=entry.seq,
                    replay=True,
                    wake=not entry.replayed and wakes(entry.event),
                    source=entry.source,
                    event=entry.event,
                ),
            )

    def _get_next_seq(self) -> int:
        """The ``seq`` the next event takes: from the clock in a state file
        that has issued none."""
        return (
            self.state.next_seq
            if self.state.next_seq is not None
            else _state.get_clock_seq()
        )

    def _keep_sources(
        self,
        latest: dict[_config.SourceKey, _config.SourceState],
        started: frozenset[_config.SourceKey],
    ) -> dict[_config.SourceKey, _config.SourceState]:
        """The source states to save: each configured source's ``latest``, and
        each removed thread's, until the discovering top level it seeds has
        delivered its starting checkpoint."""
        return {**_find_seeding(self.config, self.loaded, started), **latest}

    def _keep_active(
        self,
        active: dict[_config.SourceKey, _quiet.Activity],
        sources: Collection[_config.SourceKey],
    ) -> dict[_config.SourceKey, _quiet.Activity]:
        """The activity to save: each configured source's ``active``, and each
        removed source's for as long as its state is among the kept
        ``sources``, so a source removed and added again starts afresh."""
        return {
            **{
                key: self.loaded.active[key]
                for key in sources
                if key in self.loaded.active
            },
            **active,
        }

    async def _commit(
        self,
        events: Sequence[tuple[_config.SourceKey, OutputEvent]],
        *,
        latest: dict[_config.SourceKey, _config.SourceState],
        active: dict[_config.SourceKey, _quiet.Activity],
        started: frozenset[_config.SourceKey],
    ) -> None:
        """Issues a ``seq`` to each of ``events``, by source key, saves them,
        all but failures in the buffer, with ``latest`` and ``active``, and
        then queues their records."""
        first = self._get_next_seq()
        records = [
            Record(
                seq=first + index,
                replay=False,
                wake=wakes(event),
                source=key,
                event=event,
            )
            for index, (key, event) in enumerate(events)
        ]
        sources = self._keep_sources(latest, started)
        state = _state.StateFile(
            sources=sources,
            active=self._keep_active(active, sources),
            buffer=(
                *self.state.buffer,
                *(
                    _state.Buffered(
                        seq=record.seq,
                        source=record.source,
                        event=record.event,
                    )
                    for record in records
                    if not isinstance(record.event, _FAILURES)
                ),
            ),
            next_seq=first + len(records),
        )
        if self.save is not None:
            await self.save(state)
        self.state = state
        self.latest = latest
        self.active = active
        self.started = started
        for record in records:
            self.write(record)

    async def deliver(
        self,
        key: _config.SourceKey,
        update: _source.Update[_config.SourceState, _config.SourceEvent],
    ) -> None:
        """Saves ``update``, ``key``'s, with its events in the buffer, and then
        writes them. Nothing else moves a source's state. An update with
        events is activity, which restarts the source's quiet time."""
        await self._commit(
            [(key, event) for event in update.events],
            latest={**self.latest, key: update.state},
            active=(
                {
                    **self.active,
                    key: self.active[key].model_copy(
                        update={'at': _quiet.get_now()},
                    ),
                }
                if update.events
                else self.active
            ),
            started=self.started | {key},
        )

    async def report(self, key: _config.SourceKey, failure: _Failure) -> None:
        """Saves the ``seq`` ``failure`` takes, and then writes it. A failure
        is never buffered."""
        await self._commit(
            [(key, failure)],
            latest=self.latest,
            active=self.active,
            started=self.started,
        )

    async def report_quiet(self) -> None:
        """Once the run has written a record that wakes the caller, saves a
        report for each source with one due, with when it was made, and then
        writes them. A run that doesn't wake reports nothing, so that no
        report is acknowledged unread."""
        now = _quiet.get_now()
        reports = (
            [
                (source.key, report)
                for source in self.config.watched
                if (quiet_after := self.config.resolve(source).quiet_after) is not None
                and (report := self.active[source.key].report(quiet_after, now))
                is not None
            ]
            if self.is_woken
            else []
        )
        if reports:
            await self._commit(
                reports,
                latest=self.latest,
                active={
                    **self.active,
                    **{
                        key: self.active[key].model_copy(update={'reported': now})
                        for key, _report in reports
                    },
                },
                started=self.started,
            )

    async def finish(self) -> None:
        """Ends the run normally, once every record is written: under ``ack:
        exit``, acknowledging everything written, and otherwise marking each
        event it replayed as replayed, so it no longer wakes the caller.
        Raises :class:`OutputError`, saving nothing more, if writing
        failed."""
        try:
            await self.writer.drain()
        except Exception as error:
            raise OutputError(f'cannot write the output: {error}') from error
        buffer = (
            ()
            if self.config.ack == 'exit'
            else tuple(
                (
                    entry.model_copy(update={'replayed': True})
                    if entry.seq in self.replayed
                    else entry
                )
                for entry in self.state.buffer
            )
        )
        sources = self._keep_sources(self.latest, self.started)
        state = _state.StateFile(
            sources=sources,
            active=self._keep_active(self.active, sources),
            buffer=buffer,
            next_seq=self._get_next_seq(),
        )
        if self.save is not None:
            await self.save(state)
        self.state = state


async def run_once(
    config: _config.Config,
    state: _state.StateFile,
    *,
    clients: _config.Clients,
    out: TextIO,
    save: Save | None = None,
) -> _state.StateFile:
    """Writes the buffered events in ``state`` to ``out``, as JSON lines; then
    starts every configured source from its state in ``state``, or else from
    its ``start_after``, or else from now, selects over them until the run
    departs, and writes each event too.

    Each update is passed to ``save``, if given, with its events in the
    buffer, before they're written, and so is each failure's ``seq``, one
    save at a time. If the buffer holds an event that still wakes the caller,
    the run departs ``linger`` after its select starts, and otherwise as
    :func:`botwatch.select` does. Once the select has departed, a run that has
    written a record that wakes the caller reports, likewise, each source with
    a ``quiet_after`` that has a report due, as a
    :class:`botwatch._quiet.SourceQuiet` that never wakes it.

    Ending normally, once everything is written, it saves and returns the
    final state: each configured source's state from its last update, its
    activity, the buffer, and ``next_seq``. Under ``ack: exit`` the buffer is
    then empty; otherwise the events it replayed are marked replayed. A source
    that failed keeps the state of its last update before the failure. A
    source no longer configured keeps its state, and its activity, only while
    it seeds a top level that hasn't yet delivered its starting checkpoint.
    Raises :class:`OutputError` if writing to ``out`` failed, without that
    final save.

    A Pub/Sub engine in ``clients`` is started before any source, and closed
    once they are, and each time a source's subscription goes down a
    :class:`SourceDown` is written under its key. So is the doorbell, the
    ring source on that engine, and each time it goes down a
    :class:`DoorbellFailed` is written. A process supervisor in ``clients`` is
    started likewise, and closed before the engine, stopping whatever
    commands are left, and each time a command source goes down a
    :class:`SourceDown` is written under its key.
    """
    writer = _utils.lines.LineWriter(out)
    ledger = _Ledger(config=config, loaded=state, save=save, writer=writer)
    failures: asyncio.Queue[tuple[_config.SourceKey, _Failure]] = asyncio.Queue()

    def report_doorbell_failure(error: str) -> None:
        failures.put_nowait(
            (
                DOORBELL_KEY,
                DoorbellFailed(
                    id=uuid.uuid4().hex,
                    time=datetime.now(timezone.utc),
                    error=error,
                ),
            ),
        )

    def report_source_down(subscription: str, error: str) -> None:
        failures.put_nowait(
            (_config.get_pubsub_key(subscription), create_source_down(error)),
        )

    def report_command_down(name: str, error: str) -> None:
        failures.put_nowait(
            (_config.get_command_key(name), create_source_down(error)),
        )

    try:
        ledger.replay()
        async with contextlib.AsyncExitStack() as stack:
            if clients.pubsub is not None:
                clients.pubsub.start(report_source_down)
                stack.push_async_callback(clients.pubsub.aclose)
            if clients.commands is not None:
                clients.commands.start(report_command_down)
                stack.push_async_callback(clients.commands.aclose)
            if clients.doorbell is not None:
                await clients.doorbell.start(report_doorbell_failure)
            await _select_sources(
                config,
                state,
                ledger,
                failures,
                clients=clients,
            )
        await ledger.report_quiet()
        await ledger.finish()
    finally:
        writer.close()
    return ledger.state


def _find_seeds(
    config: _config.Config,
    state: _state.StateFile,
    conversation: str,
) -> dict[slack.SlackTs, slack.SlackTs]:
    """The ``after`` of each thread source on ``conversation`` that ``state``
    still holds but ``config`` no longer watches, by ``thread_ts``. Its state
    is kept until the seeded source has saved its starting checkpoint."""
    return {
        parsed[1]: stored.after
        for key, stored in state.sources.items()
        if (parsed := _config.parse_thread_key(key)) is not None
        and parsed[0] == conversation
        and config.find(key) is None
        and isinstance(stored, slack.SlackState)
    }


def create_source(
    config: _config.Config,
    source: _config.SourceConfig,
    state: _state.StateFile,
    *,
    clients: _config.Clients,
    once: bool = False,
) -> _source.Source[_config.SourceState, _config.SourceEvent]:
    """``source``'s source, as it runs, from its state in ``state``, or with
    ``once``, for one look. A Slack top level that discovers threads is told
    which of its conversation's threads have sources of their own, and is
    seeded with the positions of those that have just been removed."""
    resolved = config.resolve(source)
    stored = state.sources.get(source.key)
    return (
        resolved.watch(
            clients,
            state=stored,
            watched_threads=config.list_threads(resolved.conversation),
            seeds=_find_seeds(config, state, resolved.conversation),
            once=once,
        )
        if isinstance(resolved, _config.SlackSourceConfig) and resolved.discover_threads
        else resolved.watch(clients, state=stored, once=once)
    )


async def _end_with_none[ItemT](
    items: AsyncGenerator[ItemT, None],
) -> AsyncGenerator[ItemT | None, None]:
    """Passes ``items`` through, and then ``None``, to mark their end."""
    async with contextlib.aclosing(items):
        async for item in items:
            yield item
    yield None


type _Reported = tuple[_config.SourceKey, _Failure]


async def _drain(
    queue: asyncio.Queue[_Reported],
) -> AsyncGenerator[_Reported, None]:
    """``queue``'s doorbell failures and sources gone down, as they arrive,
    forever."""
    while True:
        yield await queue.get()


type _Selected = tuple[
    _config.SourceKey,
    asyncio.Task[_source.Update[_config.SourceState, _config.SourceEvent]],
]


async def _select_sources(
    config: _config.Config,
    state: _state.StateFile,
    ledger: _Ledger,
    failures: asyncio.Queue[_Reported],
    *,
    clients: _config.Clients,
) -> None:
    """Selects over the configured sources until the run departs, saving
    each update, then writing its events, before the select resumes its
    source, and reporting each doorbell failure and source gone down as it
    comes. Everything the ledger saves goes through here, one at a time."""
    sources: dict[
        _config.SourceKey,
        _source.Source[_config.SourceState, _config.SourceEvent],
    ] = {
        source.key: create_source(config, source, state, clients=clients)
        for source in config.watched
    }
    updates = _select.select(
        sources,
        quiet_timeout=config.quiet_timeout,
        linger=config.linger,
        is_woken=ledger.is_woken,
    )
    # amerge resumes each of its sources only once this loop comes back for
    # more, so the select still resumes a source only after its update is
    # handled.
    merged: list[AsyncGenerator[_Selected | _Reported | None, None]] = [
        _end_with_none(updates),
        _drain(failures),
    ]
    items = turbopipes.amerge(merged)
    async with contextlib.aclosing(items):
        async for item in items:
            if item is None:  # the select has departed
                break
            key, reported = item
            if isinstance(reported, asyncio.Task):
                await _handle(ledger, key, reported)
            else:
                await ledger.report(key, reported)


async def _handle(
    ledger: _Ledger,
    key: _config.SourceKey,
    task: asyncio.Task[_source.Update[_config.SourceState, _config.SourceEvent]],
) -> None:
    """Delivers a source's update, or reports its failure."""
    error = _select.get_error(task)
    if error is None:
        await ledger.deliver(key, task.result())
    else:
        _logger.error('source %s failed', key, exc_info=error)
        await ledger.report(key, create_failure(error))
