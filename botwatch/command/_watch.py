"""The command source: a caller's own command, run every ``poll_interval``
and reported when its output changes, or run as a long-running process
printing JSON records, resumed from a cursor."""

from .. import _source
from . import _poll
from . import _spec
from . import _state
from . import _stream
from . import _supervisor


def _stamp(state: _state.CommandState | None, digest: str) -> _state.CommandState:
    """The state a source of the command whose digest is ``digest`` starts
    from: ``state``, if it was saved by that command, or is a start state; or
    else afresh, keeping ``changes``, so that its ids never repeat."""
    stamped: _state.CommandState
    if state is None:
        stamped = _state.CommandState(command=digest)
    elif state.command is None:
        stamped = state.model_copy(update={'command': digest})
    elif state.command != digest:
        stamped = _state.CommandState(command=digest, changes=state.changes)
    else:
        stamped = state
    return stamped


def watch(
    supervisor: _supervisor.Supervisor,
    spec: _spec.CommandSpec,
    *,
    state: _state.CommandState | None,
    once: bool = False,
) -> _source.Source[_state.CommandState, _state.CommandEvent]:
    """Watches a command, through ``supervisor``, which starts and stops it,
    forever, or with ``once``, for one look.

    Starts from ``state``, or when it's ``None``, or was saved by a command
    whose digest differs, from now, keeping ``changes``. It first yields
    that state as a checkpoint.

    In ``poll`` mode, it runs the command at once and then every
    ``poll_interval``, to completion. A run that exits 0 within ``timeout``,
    printing at most ``max_output`` bytes, is a poll. With ``format: text``,
    a poll whose output differs from the last one's is reported as
    :class:`OutputChanged`; with ``json``, each record ``include`` matches
    whose id wasn't the last poll's, as :class:`RecordPrinted`. Without a
    baseline, the first poll is one, reporting nothing.

    In ``stream`` mode, it starts the command with ``BOTWATCH_CURSOR`` set to
    the cursor, if any, and reports each record it prints that ``include``
    matches, dropping the first line if it's at the cursor. The cursor moves
    past records that don't match at most once a minute. A command that
    exits is started again, from the cursor, after a backoff.

    A failed run, a poll that didn't succeed or a start that exited non-zero
    before staying up a minute, is logged, and the third in a row is
    reported to ``supervisor.report_down``. With a ``delay``, it holds what
    it finds and reports it ``delay`` after the first.

    With ``once``, it makes one poll, or starts the stream with
    ``BOTWATCH_ONCE=1`` and reads until it exits, yielding what it finds,
    and returns. Then a failed run raises :class:`CommandFailedError`.

    Raises :class:`OSError` for a command that can't be started, such as a
    missing ``argv[0]``.
    """
    cwd = spec.cwd if spec.cwd is not None else supervisor.cwd
    stamped = _stamp(state, spec.compute_digest(cwd))
    return (
        _stream.watch_stream(supervisor, spec, state=stamped, once=once)
        if spec.mode == 'stream'
        else _poll.watch_polls(supervisor, spec, state=stamped, once=once)
    )
