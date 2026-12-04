"""One run: select over the configured sources and write their events.

Held to the design spec "where a run ends never changes what is emitted"; see
the Design specs section of ``docs/design.md``.
"""

import contextlib
import logging
import pydantic
import uuid
from . import _config
from . import _select
from . import _source
from . import _state
from . import github
from . import slack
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


type SourceEvent = (
    slack.MessagePosted
    | slack.MessageEdited
    | slack.ThreadActive
    | github.CommentPosted
    | github.ReviewSubmitted
    | github.HeadChanged
    | github.StateChanged
    | github.ChecksConcluded
)
"""Every event a source can emit."""

type OutputEvent = Annotated[
    SourceEvent | SourceFailed | DoorbellFailed,
    pydantic.Field(discriminator='type'),
]
"""Every event a run can write."""


class Record(pydantic.BaseModel):
    """One line of output."""

    model_config = pydantic.ConfigDict(frozen=True)

    source: _config.SourceKey

    event: OutputEvent


def _write_record(out: TextIO, record: Record) -> None:
    """Writes one JSON line and flushes it, so a reader on a pipe gets it now."""
    out.write(record.model_dump_json() + '\n')
    out.flush()


def _create_failure(error: BaseException) -> SourceFailed:
    return SourceFailed(
        id=uuid.uuid4().hex,
        time=datetime.now(timezone.utc),
        error=repr(error),
    )


async def run_once(
    config: _config.Config,
    state: _state.StateFile,
    *,
    clients: _config.Clients,
    out: TextIO,
) -> _state.StateFile:
    """Starts every configured source from its state in ``state``, or else from
    its ``start_after``, or else from now, selects over them until the run
    departs, and writes each event to ``out`` as a JSON line.

    Returns the state to save: each configured source's state from its last
    update. A source that failed keeps the state of its last update before the
    failure.

    A doorbell in ``clients`` is started before any source, and each time it
    goes down a :class:`DoorbellFailed` is written.
    """

    def report_doorbell_failure(error: str) -> None:
        _write_record(
            out,
            Record(
                source=DOORBELL_KEY,
                event=DoorbellFailed(
                    id=uuid.uuid4().hex,
                    time=datetime.now(timezone.utc),
                    error=error,
                ),
            ),
        )

    async with contextlib.AsyncExitStack() as stack:
        if clients.doorbell is not None:
            await clients.doorbell.start(report_doorbell_failure)
            stack.push_async_callback(clients.doorbell.aclose)
        latest = await _select_sources(config, state, clients=clients, out=out)
    return _state.StateFile(sources=latest)


def _find_seeds(
    config: _config.Config,
    state: _state.StateFile,
    conversation: str,
) -> dict[slack.SlackTs, slack.SlackTs]:
    """The ``after`` of each thread source on ``conversation`` that ``state``
    still holds but ``config`` no longer watches, by ``thread_ts``: only the
    first run without it loads it, since that run's save drops it."""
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
) -> _source.Source[_config.SourceState, SourceEvent]:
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
    *,
    clients: _config.Clients,
    out: TextIO,
) -> dict[_config.SourceKey, _config.SourceState]:
    """Selects over the configured sources until the run departs, writing their
    events, and returns each one's latest state."""
    sources: dict[
        _config.SourceKey,
        _source.Source[_config.SourceState, SourceEvent],
    ] = {
        source.key: _watch(config, source, state, clients=clients)
        for source in config.sources
    }
    latest = {key: state.sources[key] for key in sources if key in state.sources}
    updates = _select.select(
        sources,
        quiet_timeout=config.quiet_timeout,
        linger=config.linger,
    )
    async with contextlib.aclosing(updates):
        async for key, task in updates:
            error = _select.get_error(task)
            if error is None:
                update = task.result()
                for event in update.events:
                    _write_record(out, Record(source=key, event=event))
                latest[key] = update.state
            else:
                _logger.error('source %s failed', key, exc_info=error)
                _write_record(out, Record(source=key, event=_create_failure(error)))
    return latest
