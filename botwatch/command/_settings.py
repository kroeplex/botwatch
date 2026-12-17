"""A command source's settings, as a config holds them."""

import pydantic
from .. import _duration
from .. import _include
from .. import _utils
from . import _spec
from . import _state
from datetime import timedelta
from typing import Literal
from typing import Self

_POLL_SETTINGS = ('format', 'poll_interval', 'timeout', 'max_output')
"""The settings only a command source in poll mode takes."""

_STREAM_SETTINGS = ('max_line',)
"""The settings only a command source in stream mode takes."""

_JSON_SETTINGS = ('id_field', 'include', 'fields')
"""The settings a command source takes only in stream mode or with ``format:
json``."""


class CommandSettings(pydantic.BaseModel):
    """A command source's settings, as a config holds them: a command run
    every ``poll_interval`` and reported when its output changes, or run as a
    long-running process printing JSON records."""

    model_config = pydantic.ConfigDict(extra='forbid', frozen=True)

    type: Literal['command']

    name: _spec.Name
    """What its key, ``command:<name>``, is made from, so that editing the
    command keeps its key."""

    mode: _state.Mode = 'poll'

    format: _state.Format = 'text'
    """A poll's: ``text`` reports the whole output when it changes, and
    ``json`` each record new since the last poll. A stream reads JSON
    lines."""

    argv: tuple[_spec.Argument, ...] = pydantic.Field(min_length=1)
    """The command and its arguments, run without a shell; ``[sh, -c, '…']``
    opts into one."""

    id_field: _include.FieldPath = _spec.DEFAULT_ID_FIELD
    """The field path of a record's id, for ``json`` or a stream."""

    include: tuple[_include.IncludeRule, ...] = ()
    """The records to report, for ``json`` or a stream, as for a file
    source."""

    fields: tuple[_include.FieldPath, ...] | None = None
    """The field paths to keep in each record reported, for ``json`` or a
    stream, as for a file source; ``None`` keeps the whole record."""

    cwd: _utils.files.LocalPath | None = None
    """Where the command runs; ``None`` runs it in the config file's
    directory."""

    env: dict[_spec.VariableName, _spec.Argument] = pydantic.Field(
        default_factory=dict,
    )
    """Variables merged over botwatch's own environment."""

    poll_interval: _duration.Duration = pydantic.Field(
        default=_spec.DEFAULT_POLL_INTERVAL,
        gt=timedelta(0),
    )

    timeout: _duration.Duration = pydantic.Field(
        default=_spec.DEFAULT_TIMEOUT,
        gt=timedelta(0),
    )
    """How long a poll's command may run before it's stopped, failing the
    poll."""

    delay: _duration.Duration = pydantic.Field(default=timedelta(0), ge=timedelta(0))
    """How long after it finds something it reports, with whatever it finds
    meanwhile; ``0s`` reports at once."""

    max_output: int = pydantic.Field(default=_spec.DEFAULT_MAX_OUTPUT, gt=0)
    """The most a poll's command may print, in bytes; more fails the poll."""

    max_line: int = pydantic.Field(default=_spec.DEFAULT_MAX_LINE, gt=0)
    """The longest line of a stream read, in bytes; longer ones are skipped
    with a warning."""

    quiet_after: _duration.Duration | None = pydantic.Field(
        default=None,
        gt=timedelta(0),
        le=_duration.MAX_QUIET_AFTER,
    )
    """How long it can go without events before it's reported as
    ``botwatch.source_quiet``, and again after each further ``quiet_after``
    since its last report; ``None`` never reports it."""

    start_after: _spec.Text | tuple[_spec.Id, ...] | None = None
    """Where the source starts while it has no saved state: for a text poll,
    the output the caller knows of; for a ``json`` poll, the ids it knows of;
    and for a stream, the first cursor. A poll then reports what differs, so
    ``''`` or ``[]`` reports what the first poll finds. Without it, a poll's
    first poll is a silent baseline, and a stream starts wherever its command
    does."""

    @pydantic.model_validator(mode='after')
    def _check_mode(self) -> Self:
        """Each setting given is one its mode and format take, and
        ``start_after`` is a list for a ``json`` poll, and text otherwise."""
        given = self.model_fields_set
        misplaced = (
            [name for name in _POLL_SETTINGS if name in given]
            if self.mode == 'stream'
            else [
                *(name for name in _STREAM_SETTINGS if name in given),
                *(
                    name
                    for name in _JSON_SETTINGS
                    if name in given and self.format == 'text'
                ),
            ]
        )
        if misplaced:
            kind = 'stream' if self.mode == 'stream' else f'{self.format} poll'
            names = ', '.join(misplaced)
            raise ValueError(f'not for a {kind}: {names}')
        is_listed = self.mode == 'poll' and self.format == 'json'
        if self.start_after is not None and (
            isinstance(self.start_after, tuple) != is_listed
        ):
            raise ValueError(
                'start_after is a list of ids for a json poll, and text otherwise',
            )
        if self.mode == 'stream' and self.start_after == '':
            raise ValueError("a stream's start_after is a cursor, not empty")
        return self

    @property
    def start_state(self) -> _state.CommandState | None:
        """The state it starts from while it has no saved state, if not now:
        its ``start_after`` as a poll's output or ids, or a stream's
        cursor."""
        start_after = self.start_after
        state: _state.CommandState | None
        if start_after is None:
            state = None
        elif isinstance(start_after, tuple):
            state = _state.CommandState(ids=tuple(sorted(start_after)))
        elif self.mode == 'stream':
            state = _state.CommandState(cursor=start_after)
        else:
            state = _state.CommandState(
                output=_state.compute_output_digest(start_after),
            )
        return state

    def to_spec(self) -> _spec.CommandSpec:
        """What it runs, and how it reads it."""
        return _spec.CommandSpec(
            name=self.name,
            argv=self.argv,
            mode=self.mode,
            format=self.format,
            id_field=self.id_field,
            include=self.include,
            fields=self.fields,
            cwd=self.cwd,
            env=self.env,
            poll_interval=self.poll_interval,
            timeout=self.timeout,
            max_output=self.max_output,
            max_line=self.max_line,
            delay=self.delay,
        )
