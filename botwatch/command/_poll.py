"""A command source's poll mode: the command run to completion every
``poll_interval``, reporting when its output changes."""

import asyncio
import functools
from .. import _delay
from .. import _duration
from .. import _source
from . import _spec
from . import _state
from . import _supervisor
from collections.abc import Callable
from dataclasses import dataclass
from datetime import datetime
from datetime import timedelta

type _Update = _source.Update[_state.CommandState, _state.CommandEvent]

type _CreateEvents = Callable[[int], tuple[_state.CommandEvent, ...]]
"""The events a poll found, numbered as the ``n``\\ th poll to report a
change."""


class _TooMuchOutputError(Exception):
    """The command printed more than ``max_output``."""


async def _read_output(stdout: asyncio.StreamReader, max_output: int) -> bytes:
    """Everything on ``stdout``, until it closes. Raises
    :class:`_TooMuchOutputError` past ``max_output`` bytes."""
    output = bytearray()
    while data := await stdout.read(max_output + 1 - len(output)):
        output += data
        if len(output) > max_output:
            raise _TooMuchOutputError(f'printed more than {max_output} bytes')
    return bytes(output)


async def _run_command(
    supervisor: _supervisor.Supervisor,
    spec: _spec.CommandSpec,
) -> str:
    """Runs the command to completion, returning its output, decoded as UTF-8
    with replacement. Raises :class:`~botwatch.command.CommandFailedError` for
    a run that exits non-zero, outlasts ``timeout`` or prints more than
    ``max_output``, stopping it if it's still going, and :class:`OSError` for
    a command that can't be started."""
    running = await supervisor.spawn(
        spec.argv,
        label=spec.key,
        cwd=spec.cwd,
        env=_spec.build_environment(spec.env),
    )
    try:
        try:
            async with asyncio.timeout(spec.timeout.total_seconds()):
                output = await _read_output(running.stdout, spec.max_output)
                status = await supervisor.finish(running)
        except TimeoutError:
            await supervisor.stop(running)
            raise _spec.CommandFailedError(
                _spec.describe_failure(
                    f'still running after {_duration.format_duration(spec.timeout)}',
                    running,
                ),
            ) from None
        except _TooMuchOutputError as error:
            await supervisor.stop(running)
            raise _spec.CommandFailedError(
                _spec.describe_failure(str(error), running),
            ) from None
    finally:
        supervisor.release(running)
    if status != 0:
        raise _spec.CommandFailedError(
            _spec.describe_failure(_spec.describe_status(status), running),
        )
    return output.decode('utf-8', 'replace')


def _create_changed(
    output: str,
    time: datetime,
    number: int,
) -> tuple[_state.CommandEvent, ...]:
    return (
        _state.OutputChanged(
            id=f'changed:{number}',
            time=time,
            output=output.rstrip('\n'),
        ),
    )


def _create_records(
    records: list[_spec.Parsed],
    time: datetime,
    number: int,
) -> tuple[_state.CommandEvent, ...]:
    return tuple(
        _state.RecordPrinted(id=f'{number}:{parsed.id}', time=time, record=record)
        for parsed in records
        if (record := parsed.record) is not None
    )


@dataclass(frozen=True)
class _Found:
    """What a poll found, against the state last yielded."""

    state: _state.CommandState
    """That state with what the poll found as its baseline, and nothing
    held."""

    create_events: _CreateEvents
    """The events to report: none if nothing is new, or if the state had no
    baseline to compare with."""


def _find_text(current: _state.CommandState, output: str, time: datetime) -> _Found:
    digest = _state.compute_output_digest(output)
    is_new = current.output is not None and digest != current.output
    return _Found(
        state=current.model_copy(update={'output': digest, 'held_since': None}),
        create_events=(
            functools.partial(_create_changed, output, time)
            if is_new
            else lambda _number: ()
        ),
    )


def _list_included(spec: _spec.CommandSpec, output: str) -> list[_spec.Parsed]:
    """The records in a ``json`` poll's output that ``include`` matches, the
    first of each id. A line that can't be read is skipped with a warning,
    and a blank one silently."""
    included: dict[str, _spec.Parsed] = {}
    for line in output.splitlines():
        parsed = _spec.read_record(spec, line.encode()) if line.strip() else None
        if parsed is not None and parsed.record is not None:
            included.setdefault(parsed.id, parsed)
    return list(included.values())


def _find_json(
    spec: _spec.CommandSpec,
    current: _state.CommandState,
    output: str,
    time: datetime,
) -> _Found:
    included = _list_included(spec, output)
    known = set(current.ids) if current.ids is not None else None
    new = [
        parsed for parsed in included if known is not None and parsed.id not in known
    ]
    return _Found(
        state=current.model_copy(
            update={
                'ids': tuple(sorted(parsed.id for parsed in included)),
                'held_since': None,
            },
        ),
        create_events=functools.partial(_create_records, new, time),
    )


def _report(current: _state.CommandState, found: _Found) -> _Update:
    """The update that reports what a poll found, counting the change, or
    without anything new, a checkpoint of its baseline."""
    number = current.changes + 1
    events = found.create_events(number)
    return _source.Update(
        events=events,
        state=(
            found.state.model_copy(update={'changes': number})
            if events
            else found.state
        ),
    )


def _choose_update(
    current: _state.CommandState,
    found: _Found,
    *,
    now: datetime,
    delay: timedelta,
) -> _Update | None:
    """What a poll yields: once due, or without a delay, the report of what's
    new since the state last yielded, ``current``; the checkpoint that starts
    holding it; a checkpoint of a baseline that moved without anything new,
    such as a record gone, or a first poll's; or nothing."""
    is_new = bool(found.create_events(current.changes + 1))
    update: _Update | None
    if current.held_since is not None:
        update = (
            _report(current, found)
            if _delay.is_due(current.held_since, delay, now)
            else None
        )
    elif is_new and delay:
        update = _source.Update(
            events=(),
            state=current.model_copy(update={'held_since': now}),
        )
    elif is_new:
        update = _report(current, found)
    elif found.state != current:
        update = _source.Update(events=(), state=found.state)
    else:
        update = None
    return update


async def watch_polls(
    supervisor: _supervisor.Supervisor,
    spec: _spec.CommandSpec,
    *,
    state: _state.CommandState,
    once: bool,
) -> _source.Source[_state.CommandState, _state.CommandEvent]:
    """Runs the command at once, and then every ``poll_interval``, and
    reports its output when it changes, or for ``json``, each record new
    since the last poll. Without a baseline in ``state``, the first poll that
    succeeds is one, reporting nothing. See :func:`botwatch.command.watch`."""
    current = state
    yield _source.Update(events=(), state=current)

    failures = _spec.Failures(supervisor, spec)
    wait = 0.0
    is_polling = True
    while is_polling:
        await asyncio.sleep(wait)
        try:
            output = await _run_command(supervisor, spec)
        except _spec.CommandFailedError as error:
            if once:
                raise
            failures.fail(str(error))
        else:
            failures.succeed()
            now = _delay.get_now()
            found = (
                _find_json(spec, current, output, now)
                if spec.format == 'json'
                else _find_text(current, output, now)
            )
            update = _choose_update(current, found, now=now, delay=spec.delay)
            if update is not None:
                yield update
                current = update.state
        is_polling = not once
        wait = _delay.find_wait(
            current.held_since,
            spec.delay,
            spec.poll_interval,
            _delay.get_now(),
        )
