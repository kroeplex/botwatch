"""What a command source runs, and what its polls and its stream share: the
command's environment, its records, and the count of its failures."""

import dataclasses
import hashlib
import json
import logging
import os
import pydantic
import re
import signal
from .. import _include
from . import _state
from . import _supervisor
from collections.abc import Mapping
from collections.abc import Sequence
from datetime import timedelta
from typing import Annotated

DEFAULT_POLL_INTERVAL = timedelta(minutes=1)

DEFAULT_TIMEOUT = timedelta(seconds=30)
"""How long a poll's command may run before it's stopped, failing the
poll."""

DEFAULT_MAX_OUTPUT = 64 << 10
"""The most a poll's command may print to stdout, in bytes: 64 KiB."""

DEFAULT_MAX_LINE = 1 << 20
"""The longest line of a stream read, in bytes, without its newline:
1 MiB."""

DEFAULT_ID_FIELD = 'id'

DOWN_AFTER = 3
"""How many failed runs in a row report the source down."""

_OWN_VARIABLES = frozenset({'BOTWATCH_CURSOR', 'BOTWATCH_ONCE'})
"""The variables only botwatch sets in a command's environment."""

_DIGEST_LENGTH = 16
"""The hex digits of a command's digest."""

_logger = logging.getLogger(__name__)


def _check_no_nul(text: str) -> str:
    if '\0' in text:
        raise ValueError(f'contains a NUL character: {text!r}')
    return text


def _int_to_text(value: object) -> object:
    """An integer, but not a boolean, as its JSON text; anything else as it
    is."""
    return (
        str(value) if isinstance(value, int) and not isinstance(value, bool) else value
    )


type Name = Annotated[
    str,
    pydantic.StringConstraints(pattern=r'^[A-Za-z0-9][A-Za-z0-9._-]*$'),
]
"""A command source's name, such as ``app-log``, which its key,
``command:<name>``, is made from."""

type Argument = Annotated[str, pydantic.AfterValidator(_check_no_nul)]
"""An argument, or an environment variable's value: any text but NUL."""

type VariableName = Annotated[
    str,
    pydantic.StringConstraints(pattern=r'^[A-Za-z_][A-Za-z0-9_]*$'),
]
"""An environment variable's name, such as ``SYSTEMD_COLORS``."""

type Text = Annotated[
    str,
    pydantic.BeforeValidator(_int_to_text),
    pydantic.AfterValidator(_check_no_nul),
]
"""Text but NUL, which may be written as an integer, such as a
``start_after`` of ``42``."""

type Id = Annotated[
    str,
    pydantic.BeforeValidator(_int_to_text),
    pydantic.AfterValidator(_check_no_nul),
    pydantic.StringConstraints(min_length=1),
]
"""A record's id, as botwatch keeps it: non-empty, without NUL, which no
environment variable can hold, and an integer one written as its JSON
text."""


@dataclasses.dataclass(frozen=True)
class CommandSpec:
    """A command source's settings: what it runs, and how it reads it."""

    name: str
    """What the source's key, ``command:<name>``, is made from."""

    argv: tuple[str, ...]
    """The command and its arguments, run without a shell."""

    mode: _state.Mode = 'poll'

    format: _state.Format = 'text'
    """A poll's; a stream always reads JSON lines."""

    id_field: str = DEFAULT_ID_FIELD
    """The field path of a record's id, for a ``json`` poll or a stream."""

    include: Sequence[Mapping[str, re.Pattern[str]]] = ()

    fields: Sequence[str] | None = None

    cwd: str | None = None
    """Where the command runs; ``None`` for the supervisor's directory."""

    env: Mapping[str, str] = dataclasses.field(default_factory=dict)
    """Merged over botwatch's own environment."""

    poll_interval: timedelta = DEFAULT_POLL_INTERVAL

    timeout: timedelta = DEFAULT_TIMEOUT

    max_output: int = DEFAULT_MAX_OUTPUT

    max_line: int = DEFAULT_MAX_LINE

    delay: timedelta = timedelta(0)

    @property
    def key(self) -> str:
        """The source's key, which prefixes what the command prints to
        stderr."""
        return f'command:{self.name}'

    @property
    def is_json(self) -> bool:
        """Whether it reads records: a ``json`` poll's, or a stream's."""
        return self.mode == 'stream' or self.format == 'json'

    def compute_digest(self, cwd: str) -> str:
        """The digest of what decides how its records are read, run in
        ``cwd``: the first :data:`_DIGEST_LENGTH` hex digits of the SHA-256 of
        ``[mode, format, argv, cwd, id_field]`` as compact JSON, ``format``
        being ``null`` for a stream and ``id_field`` for a text poll."""
        text = json.dumps(
            [
                self.mode,
                self.format if self.mode == 'poll' else None,
                list(self.argv),
                cwd,
                self.id_field if self.is_json else None,
            ],
            separators=(',', ':'),
        )
        return hashlib.sha256(text.encode()).hexdigest()[:_DIGEST_LENGTH]


def build_environment(
    env: Mapping[str, str],
    *,
    cursor: str | None = None,
    once: bool = False,
) -> dict[str, str]:
    """A command's environment: botwatch's own, with ``env`` merged over it,
    and with ``BOTWATCH_CURSOR`` set to ``cursor``, if any, and
    ``BOTWATCH_ONCE`` to ``1`` with ``once``, and otherwise unset."""
    merged = {**os.environ, **env}
    return {
        **{name: value for name, value in merged.items() if name not in _OWN_VARIABLES},
        **({'BOTWATCH_CURSOR': cursor} if cursor is not None else {}),
        **({'BOTWATCH_ONCE': '1'} if once else {}),
    }


@dataclasses.dataclass(frozen=True)
class Parsed:
    """A line a command printed, as a record."""

    id: str

    record: dict[str, pydantic.JsonValue] | None
    """The record cut to the source's ``fields``, or ``None`` if ``include``
    doesn't match it."""


def _to_id(value: object, id_field: str) -> str:
    """A record's id from its value at ``id_field``: a non-empty string
    without NUL, or an integer as its JSON text. Raises :class:`ValueError`
    for anything else."""
    id_ = _int_to_text(value)
    if not isinstance(id_, str) or not id_:
        raise ValueError(f'no id at {id_field}')
    return _check_no_nul(id_)


def parse_record(spec: CommandSpec, line: bytes) -> Parsed:
    """A line of JSON, decoded as UTF-8 with replacement, as a record. Raises
    :class:`ValueError` for a line that isn't a JSON object, or has no id at
    ``id_field``, or whose id or record can't be written as UTF-8 JSON, such
    as with a lone surrogate, and :class:`RecursionError` for one nested too
    deeply."""
    value = json.loads(line.decode('utf-8', 'replace'))
    if not isinstance(value, dict):
        raise ValueError('not a JSON object')
    _is_found, found = _include.look_up(value, spec.id_field)
    id_ = _to_id(found, spec.id_field)
    record = (
        _include.keep_fields(value, spec.fields)
        if _include.is_included(value, spec.include)
        else None
    )
    # Each is written out again, on each replay and save, so one that can't
    # be written would fail every later run.
    json.dumps([id_, record], ensure_ascii=False).encode()
    return Parsed(id=id_, record=record)


def read_record(spec: CommandSpec, line: bytes) -> Parsed | None:
    """A line as a record, or ``None``, with a warning, for one that can't
    be: see :func:`parse_record`."""
    try:
        parsed: Parsed | None = parse_record(spec, line)
    except (ValueError, RecursionError) as error:
        _logger.warning('%s: skipped a line: %s', spec.key, error)
        parsed = None
    return parsed


class CommandFailedError(Exception):
    """A run of the command failed: a poll that exited non-zero, outlasted
    its timeout or printed too much, or a stream start that exited
    non-zero."""


def describe_status(status: int) -> str:
    """An exit status as ``exit status 1``, or for a signal, ``signal
    SIGKILL``."""
    if status >= 0:
        described = f'exit status {status}'
    else:
        try:
            name = signal.Signals(-status).name
        except ValueError:
            name = str(-status)
        described = f'signal {name}'
    return described


def describe_failure(reason: str, running: _supervisor.Running) -> str:
    """Why a run failed, with the last line the command printed to stderr, if
    any."""
    error = running.last_error
    return f'{reason}: {error}' if error is not None else reason


@dataclasses.dataclass(eq=False)
class Failures:
    """Counts a source's failed runs in a row. Each is logged, and the
    :data:`DOWN_AFTER`\\ th in a row reports the source down, once, until a
    success ends the run of them."""

    supervisor: _supervisor.Supervisor

    spec: CommandSpec

    _count: int = 0

    def fail(self, error: str) -> None:
        self._count += 1
        _logger.warning('%s: %s', self.spec.key, error)
        if self._count == DOWN_AFTER:
            self.supervisor.report_down(self.spec.name, error)

    def succeed(self) -> None:
        self._count = 0
