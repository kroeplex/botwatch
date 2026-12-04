"""One run: select over the configured sources, save each update with its
events in the buffer, and write them.

Held to the design spec "where a run ends never changes what is emitted"; see
the Design specs section of ``docs/design.md``.
"""

import asyncio
import contextlib
import logging
import pydantic
import uuid
from . import _config
from . import _select
from . import _source
from . import _state
from . import _utils
from . import slack
from collections.abc import Awaitable
from collections.abc import Callable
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


DOORBELL_KEY = _config.SourceKey('botwatch:doorbell')
"""The key a :class:`DoorbellFailed` is written under, reserved for it."""


type OutputEvent = Annotated[
    _config.SourceEvent | SourceFailed | DoorbellFailed,
    pydantic.Field(discriminator='type'),
]
"""Every event a run can write."""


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
    that hasn't woken the caller before; false for a replay riding along, and
    for a failure."""

    source: _config.SourceKey

    event: OutputEvent


type Save = Callable[[_state.StateFile], Awaitable[None]]
"""Saves the state file, as :meth:`botwatch._state.StateStore.save` does."""


class OutputError(Exception):
    """Writing to the output failed, such as because its reader has gone."""


def _create_failure(error: BaseException) -> SourceFailed:
    return SourceFailed(
        id=uuid.uuid4().hex,
        time=datetime.now(timezone.utc),
        error=repr(error),
    )


@dataclass(eq=False)
class _Ledger:
    """The run's state file as it goes, and its output.

    It saves each update, with its events in the buffer, before writing them,
    so whatever has been written is in the saved buffer until acknowledged.
    """

    config: _config.Config

    state: _state.StateFile
    """The state as last saved, or as loaded."""

    save: Save | None

    writer: _utils.lines.LineWriter

    replayed: frozenset[int] = frozenset()
    """The ``seq`` of each buffered event this run replays."""

    started: set[_config.SourceKey] = field(default_factory=set)
    """The configured sources that have delivered their starting checkpoint."""

    _lock: asyncio.Lock = field(default_factory=asyncio.Lock)
    """Held from issuing a ``seq`` to queueing its record, so that records are
    written in ``seq`` order."""

    _reports: set[asyncio.Task[None]] = field(default_factory=set)

    def write(self, record: Record) -> None:
        self.writer.write(record.model_dump_json() + '\n')

    def replay(self) -> None:
        """Writes the buffer, in order, noting what it replayed."""
        self.replayed = frozenset(entry.seq for entry in self.state.buffer)
        for entry in self.state.buffer:
            self.write(
                Record(
                    seq=entry.seq,
                    replay=True,
                    wake=not entry.replayed,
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
    ) -> dict[_config.SourceKey, _config.SourceState]:
        """The source states to save: each configured source's ``latest``, and
        until every configured source has delivered its starting checkpoint,
        the states of those no longer configured, which can still seed one."""
        configured = {source.key for source in self.config.sources}
        return (
            dict(latest)
            if configured <= self.started
            else {**self.state.sources, **latest}
        )

    async def _commit(
        self,
        sources: dict[_config.SourceKey, _config.SourceState],
        events: Sequence[_config.SourceEvent | SourceFailed | DoorbellFailed],
        *,
        key: _config.SourceKey,
    ) -> None:
        """Issues a ``seq`` to each of ``events``, saves them, the source
        events in the buffer, with ``sources``, and then queues their
        records."""
        first = self._get_next_seq()
        records = [
            Record(
                seq=first + index,
                replay=False,
                wake=not isinstance(event, SourceFailed | DoorbellFailed),
                source=key,
                event=event,
            )
            for index, event in enumerate(events)
        ]
        state = _state.StateFile(
            sources=self._keep_sources(sources),
            buffer=(
                *self.state.buffer,
                *(
                    _state.Buffered(seq=record.seq, source=key, event=record.event)
                    for record in records
                    if not isinstance(record.event, SourceFailed | DoorbellFailed)
                ),
            ),
            next_seq=first + len(records),
        )
        if self.save is not None:
            await self.save(state)
        self.state = state
        for record in records:
            self.write(record)

    async def deliver(
        self,
        key: _config.SourceKey,
        update: _source.Update[_config.SourceState, _config.SourceEvent],
        latest: dict[_config.SourceKey, _config.SourceState],
    ) -> None:
        """Saves ``update``, ``key``'s, with its events in the buffer, and then
        writes them. ``latest`` holds each configured source's latest state,
        ``update``'s included."""
        async with self._lock:
            self.started.add(key)
            await self._commit(latest, update.events, key=key)

    async def report(
        self,
        key: _config.SourceKey,
        failure: SourceFailed | DoorbellFailed,
        latest: dict[_config.SourceKey, _config.SourceState],
    ) -> None:
        """Saves the ``seq`` ``failure`` takes, and then writes it. A failure
        is never buffered."""
        async with self._lock:
            await self._commit(latest, (failure,), key=key)

    def report_soon(
        self,
        key: _config.SourceKey,
        failure: SourceFailed | DoorbellFailed,
        latest: dict[_config.SourceKey, _config.SourceState],
    ) -> None:
        """Reports ``failure`` from a task of its own, for a caller that can't
        wait."""
        task = asyncio.create_task(self.report(key, failure, latest))
        self._reports.add(task)
        task.add_done_callback(self._reports.discard)

    async def finish(
        self, latest: dict[_config.SourceKey, _config.SourceState]
    ) -> None:
        """Ends the run normally, once every report is saved and every record
        written: under ``ack: exit``, acknowledging everything written, and
        otherwise marking each event it replayed as replayed, so it no longer
        wakes the caller. Raises :class:`OutputError`, saving nothing more, if
        writing failed."""
        await asyncio.gather(*self._reports)
        try:
            await self.writer.drain()
        except (OSError, ValueError) as error:
            raise OutputError(f'cannot write the output: {error}') from error
        async with self._lock:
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
            state = _state.StateFile(
                sources=self._keep_sources(latest),
                buffer=buffer,
                next_seq=self._get_next_seq(),
            )
            if self.save is not None:
                await self.save(state)
            self.state = state

    def cancel_reports(self) -> None:
        for task in self._reports:
            task.cancel()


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
    buffer, before they're written, and so is each failure's ``seq``. If the
    buffer holds an event that still wakes the caller, the run departs
    ``linger`` after its select starts, and otherwise as
    :func:`botwatch.select` does.

    Ending normally, once everything is written, it saves and returns the
    final state: each configured source's state from its last update, the
    buffer, and ``next_seq``. Under ``ack: exit`` the buffer is then empty;
    otherwise the events it replayed are marked replayed. A source that failed
    keeps the state of its last update before the failure. Raises
    :class:`OutputError` if writing to ``out`` failed, without that final
    save.

    A doorbell in ``clients`` is started before any source, and each time it
    goes down a :class:`DoorbellFailed` is written.
    """
    writer = _utils.lines.LineWriter(out)
    ledger = _Ledger(config=config, state=state, save=save, writer=writer)
    latest = {
        source.key: state.sources[source.key]
        for source in config.sources
        if source.key in state.sources
    }

    def report_doorbell_failure(error: str) -> None:
        ledger.report_soon(
            DOORBELL_KEY,
            DoorbellFailed(
                id=uuid.uuid4().hex,
                time=datetime.now(timezone.utc),
                error=error,
            ),
            latest,
        )

    try:
        ledger.replay()
        async with contextlib.AsyncExitStack() as stack:
            if clients.doorbell is not None:
                await clients.doorbell.start(report_doorbell_failure)
                stack.push_async_callback(clients.doorbell.aclose)
            await _select_sources(config, state, ledger, latest, clients=clients)
        await ledger.finish(latest)
    finally:
        ledger.cancel_reports()
        writer.close()
    return ledger.state


def _find_seeds(
    config: _config.Config,
    state: _state.StateFile,
    conversation: str,
) -> dict[slack.SlackTs, slack.SlackTs]:
    """The ``after`` of each thread source on ``conversation`` that ``state``
    still holds but ``config`` no longer watches, by ``thread_ts``. Its state
    is kept until every configured source has saved its starting checkpoint,
    the seeded source's included."""
    return {
        parsed[1]: stored.after
        for key, stored in state.sources.items()
        if (parsed := _config.parse_thread_key(key)) is not None
        and parsed[0] == conversation
        and config.find(key) is None
        and isinstance(stored, slack.SlackState)
    }


def _watch(
    config: _config.Config,
    source: _config.SourceConfig,
    state: _state.StateFile,
    *,
    clients: _config.Clients,
) -> _source.Source[_config.SourceState, _config.SourceEvent]:
    """``source``'s source, as it runs, from its state in ``state``. A Slack top
    level that discovers threads is told which of its conversation's threads
    have sources of their own, and is seeded with the positions of those that
    have just been removed."""
    resolved = config.resolve(source)
    stored = state.sources.get(source.key)
    return (
        resolved.watch(
            clients,
            state=stored,
            watched_threads=config.list_threads(resolved.conversation),
            seeds=_find_seeds(config, state, resolved.conversation),
        )
        if isinstance(resolved, _config.SlackSourceConfig) and resolved.discover_threads
        else resolved.watch(clients, state=stored)
    )


async def _select_sources(
    config: _config.Config,
    state: _state.StateFile,
    ledger: _Ledger,
    latest: dict[_config.SourceKey, _config.SourceState],
    *,
    clients: _config.Clients,
) -> None:
    """Selects over the configured sources until the run departs, keeping
    each one's latest state in ``latest``, and saving each update, then
    writing its events, before the select resumes its source."""
    sources: dict[
        _config.SourceKey,
        _source.Source[_config.SourceState, _config.SourceEvent],
    ] = {
        source.key: _watch(config, source, state, clients=clients)
        for source in config.sources
    }
    updates = _select.select(
        sources,
        quiet_timeout=config.quiet_timeout,
        linger=config.linger,
        is_woken=any(not entry.replayed for entry in state.buffer),
    )
    async with contextlib.aclosing(updates):
        async for key, task in updates:
            error = _select.get_error(task)
            if error is None:
                update = task.result()
                latest[key] = update.state
                await ledger.deliver(key, update, latest)
            else:
                _logger.error('source %s failed', key, exc_info=error)
                await ledger.report(key, _create_failure(error), latest)
