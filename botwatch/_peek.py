"""A peek: one bounded look at a watch set, writing what a run would report,
and changing nothing. See the Peek section of ``docs/design.md``."""

import asyncio
import contextlib
import logging
import pydantic
import turbopipes
import uuid
from . import _config
from . import _quiet
from . import _run
from . import _select
from . import _source
from . import _state
from . import _utils
from . import pubsub
from collections.abc import AsyncGenerator
from collections.abc import Sequence
from dataclasses import dataclass
from datetime import datetime
from datetime import timedelta
from datetime import timezone
from typing import Annotated
from typing import Literal
from typing import TextIO

_logger = logging.getLogger(__name__)

TIMEOUT = timedelta(seconds=10)
"""How long a peek looks by default: long enough for a credentials token, a
subscription's lookup and a pull, which can take several seconds."""

type UncheckedReason = Literal[
    'dead_letter_policy',
    'missing_subscription',
    'cut_off',
    'timeout',
]
"""Why a peek didn't fully look at a source: its subscription has a
dead-letter policy, under which a hand-back counts as a delivery attempt, so
it isn't pulled; its subscription doesn't exist, and a peek never creates
one; a pull was in flight when the timeout passed; or it hadn't finished its
look by then."""


class SourceUnchecked(_source.Event):
    """A peek didn't fully look at a source, so it may hold something a run
    would report."""

    type: Literal['botwatch.source_unchecked'] = 'botwatch.source_unchecked'

    reason: UncheckedReason


type PeekEvent = Annotated[
    _config.SourceEvent
    | _quiet.SourceQuiet
    | _run.SourceFailed
    | _run.SourceDown
    | SourceUnchecked,
    pydantic.Field(discriminator='type'),
]
"""Every event a peek can write."""

type _Report = _run.SourceFailed | _run.SourceDown | SourceUnchecked
"""What a peek writes when a look falls short."""


class PeekRecord(pydantic.BaseModel):
    """One line of a peek's output: a run's record, with a ``seq`` only on a
    replay, since a peek issues none."""

    model_config = pydantic.ConfigDict(frozen=True)

    seq: int | None = pydantic.Field(
        default=None,
        exclude_if=lambda seq: seq is None,
    )
    """A replay's ``seq``, as a run prints it. Left out of anything else."""

    replay: bool

    wake: bool
    """Whether a run would wake the caller with it."""

    source: _config.SourceKey

    event: PeekEvent


type Outcome = Literal['woken', 'nothing', 'incomplete', 'stopped']
"""How a peek ended: it wrote a record that would wake the caller; every
source finished its look and found nothing; a source failed, or wasn't fully
looked at; or it was asked to stop, as by a newer run."""


def _create_unchecked(reason: UncheckedReason) -> SourceUnchecked:
    return SourceUnchecked(
        id=uuid.uuid4().hex,
        time=datetime.now(timezone.utc),
        reason=reason,
    )


@dataclass(eq=False)
class _Look:
    """What a peek has written so far."""

    writer: _utils.lines.LineWriter

    is_woken: bool = False
    """Whether it has written a record that would wake the caller."""

    is_incomplete: bool = False
    """Whether a source failed, or wasn't fully looked at."""

    @property
    def outcome(self) -> Outcome:
        return (
            'woken'
            if self.is_woken
            else 'incomplete' if self.is_incomplete else 'nothing'
        )

    def write(self, record: PeekRecord) -> None:
        self.writer.write(record.model_dump_json() + '\n')
        self.is_woken = self.is_woken or record.wake

    def replay(self, buffer: Sequence[_state.Buffered]) -> None:
        """Writes ``buffer`` as a run replays it, marking nothing."""
        for entry in buffer:
            self.write(
                PeekRecord(
                    seq=entry.seq,
                    replay=True,
                    wake=not entry.replayed and _run.wakes(entry.event),
                    source=entry.source,
                    event=entry.event,
                ),
            )

    def deliver(
        self,
        key: _config.SourceKey,
        update: _source.Update[_config.SourceState, _config.SourceEvent],
    ) -> None:
        """Writes an update's events, each of which would wake the caller."""
        for event in update.events:
            self.write(PeekRecord(replay=False, wake=True, source=key, event=event))

    def report(self, key: _config.SourceKey, event: _Report) -> None:
        """Writes that a source's look fell short."""
        self.write(PeekRecord(replay=False, wake=False, source=key, event=event))
        self.is_incomplete = True

    def report_down(self, subscription: str, error: str) -> None:
        """Writes that a source's subscription went down, as a run does."""
        self.report(
            _config.get_pubsub_key(subscription),
            _run.create_source_down(error),
        )

    def report_command_down(self, name: str, error: str) -> None:
        """Writes that a command source went down, as a run does."""
        self.report(_config.get_command_key(name), _run.create_source_down(error))


def _start_now(source: _config.SourceConfig) -> _config.SourceConfig:
    """``source`` with no delay, since a peek saves nothing for one to
    protect."""
    return (
        source.model_copy(update={'delay': timedelta(0)})
        if isinstance(source, _config.DELAYED_SOURCE_CONFIGS)
        else source
    )


async def _track[ItemT](
    key: _config.SourceKey,
    items: AsyncGenerator[ItemT, None],
    finished: set[_config.SourceKey],
) -> AsyncGenerator[ItemT, None]:
    """Passes ``items`` through, adding ``key`` to ``finished`` once they
    end."""
    async with contextlib.aclosing(items):
        async for item in items:
            yield item
    finished.add(key)


def _handle(
    look: _Look,
    key: _config.SourceKey,
    task: asyncio.Task[_source.Update[_config.SourceState, _config.SourceEvent]],
) -> None:
    """Writes a source's update, or why its look fell short."""
    error = _select.get_error(task)
    if error is None:
        look.deliver(key, task.result())
    elif isinstance(error, pubsub.MissingSubscriptionError):
        look.report(key, _create_unchecked('missing_subscription'))
    elif isinstance(error, pubsub.DeadLetterPolicyError):
        look.report(key, _create_unchecked('dead_letter_policy'))
    else:
        _logger.error('source %s failed', key, exc_info=error)
        look.report(key, _run.create_failure(error))


async def _look_at_sources(
    config: _config.Config,
    state: _state.StateFile,
    look: _Look,
    *,
    clients: _config.Clients,
    timeout: timedelta,
) -> None:
    """Looks once at every configured source, all at once, until one would
    wake the caller, every one has finished, or ``timeout`` passes. A source
    that has yielded events is never resumed. At the timeout, each source
    still looking is reported unchecked: ``cut_off`` for a Pub/Sub source
    whose pull was in flight, and ``timeout`` for any other."""
    finished: set[_config.SourceKey] = set()
    sources = {
        source.key: _track(
            source.key,
            _run.create_source(
                config,
                _start_now(source),
                state,
                clients=clients,
                once=True,
            ),
            finished,
        )
        for source in config.watched
    }
    items = turbopipes.aselect(sources)
    try:
        async with contextlib.aclosing(items):
            async with asyncio.timeout(timeout.total_seconds()):
                async for key, task in items:
                    _handle(look, key, task)
                    if _select.get_error(task) is not None:
                        finished.add(key)
                    if look.is_woken:
                        break
    except TimeoutError:
        for source in config.watched:
            if source.key not in finished:
                is_cut_off = (
                    isinstance(source, _config.PubSubSourceConfig)
                    and clients.pubsub is not None
                    and clients.pubsub.is_cut_off(source.subscription)
                )
                look.report(
                    source.key,
                    _create_unchecked('cut_off' if is_cut_off else 'timeout'),
                )


async def _look_until_stopped(
    config: _config.Config,
    state: _state.StateFile,
    look: _Look,
    *,
    clients: _config.Clients,
    timeout: timedelta,
    stop: asyncio.Event,
) -> None:
    """Looks at the sources, as :func:`_look_at_sources` does, in a task of
    its own, cancelling it once ``stop`` is set."""
    looking = asyncio.create_task(
        _look_at_sources(config, state, look, clients=clients, timeout=timeout),
    )
    stopping = asyncio.create_task(stop.wait())
    try:
        await asyncio.wait({looking, stopping}, return_when=asyncio.FIRST_COMPLETED)
    finally:
        for task in [looking, stopping]:
            task.cancel()
        await asyncio.gather(stopping, return_exceptions=True)
        with contextlib.suppress(asyncio.CancelledError):
            await looking


async def _drain(writer: _utils.lines.LineWriter, stop: asyncio.Event) -> None:
    """Waits until ``writer`` has written everything, unless ``stop`` is set
    first, as by a newer run, which leaves the rest to the writer's thread,
    so that a reader that has stopped reading never holds the peek. Raises
    :class:`botwatch._run.OutputError` if writing failed."""
    draining = asyncio.ensure_future(writer.drain())
    stopping = asyncio.create_task(stop.wait())
    try:
        await asyncio.wait({draining, stopping}, return_when=asyncio.FIRST_COMPLETED)
    finally:
        stopping.cancel()
        await asyncio.gather(stopping, return_exceptions=True)
    if draining.done():
        try:
            draining.result()
        except Exception as error:
            raise _run.OutputError(f'cannot write the output: {error}') from error
    else:
        draining.cancel()
        await asyncio.gather(draining, return_exceptions=True)


async def peek_once(
    config: _config.Config,
    state: _state.StateFile,
    *,
    clients: _config.Clients,
    out: TextIO,
    timeout: timedelta = TIMEOUT,
    stop: asyncio.Event | None = None,
) -> Outcome:
    """Writes to ``out``, as JSON lines of :class:`PeekRecord`, what a run
    would report from ``state``, and returns how the peek ended. It changes
    nothing a run relies on.

    It replays the buffer as a run does, marking nothing replayed, and ends
    there if a replay would wake the caller. Otherwise it looks once at every
    configured source, from its state in ``state``, with no delay, and ends
    at the first update with events, once every source has finished, or once
    ``timeout`` passes, reporting each source whose look fell short. It
    never resumes a source after an update with events.

    Setting ``stop``, as a newer run's signal does, cancels the look, and
    only the look: the Pub/Sub engine still closes in full, handing back what
    it leased. Then the peek stops waiting for ``out``'s reader. A peek asked
    to stop at any point ends ``stopped``.

    A Pub/Sub engine in ``clients`` is started before any source and closed
    once they are, which hands back every message pulled and not dropped. A
    doorbell in ``clients`` is never started. A process supervisor in
    ``clients`` is started likewise, and closed before the engine, stopping
    whatever commands are left. Raises
    :class:`botwatch._run.OutputError` if writing to ``out`` failed.
    """
    stop = stop if stop is not None else asyncio.Event()
    writer = _utils.lines.LineWriter(out)
    look = _Look(writer)
    try:
        look.replay(state.buffer)
        if not look.is_woken:
            async with contextlib.AsyncExitStack() as stack:
                if clients.pubsub is not None:
                    clients.pubsub.start(look.report_down)
                    stack.push_async_callback(clients.pubsub.aclose)
                if clients.commands is not None:
                    clients.commands.start(look.report_command_down)
                    stack.push_async_callback(clients.commands.aclose)
                await _look_until_stopped(
                    config,
                    state,
                    look,
                    clients=clients,
                    timeout=timeout,
                    stop=stop,
                )
        await _drain(writer, stop)
    finally:
        writer.close()
    return 'stopped' if stop.is_set() else look.outcome
