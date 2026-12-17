"""A command source's state and events."""

import hashlib
import pydantic
from .. import _delay
from .. import _source
from typing import Literal

type Mode = Literal['poll', 'stream']
"""How a command source runs its command: to completion every
``poll_interval``, or as one long-running process."""

type Format = Literal['text', 'json']
"""How a poll reads its command's output: as a whole, or as JSON lines."""

_CURSOR_SHOWN = 40
"""How much of a cursor ``botwatch show`` prints."""


def compute_output_digest(output: str) -> str:
    """The digest a text poll keeps of ``output``: the SHA-256 of its UTF-8,
    with trailing newlines removed, as hex. A lone surrogate, which the
    command can't have printed, is replaced."""
    text = output.rstrip('\n').encode('utf-8', 'replace')
    return hashlib.sha256(text).hexdigest()


class CommandState(pydantic.BaseModel):
    """How far a command source has got: for a text poll, a digest of the
    last output; for a ``json`` poll, its ids; for a stream, its cursor."""

    model_config = pydantic.ConfigDict(extra='forbid', frozen=True)

    type: Literal['command'] = 'command'

    command: str | None = pydantic.Field(
        default=None,
        exclude_if=lambda command: command is None,
    )
    """A digest of the command's ``mode``, ``format``, ``argv``, directory and
    ``id_field``, as it ran when this state was saved. A state whose command
    no longer matches starts afresh. ``None`` in a start state, which takes
    the command it starts with."""

    output: str | None = pydantic.Field(
        default=None,
        exclude_if=lambda output: output is None,
    )
    """A text poll's: the digest of the output last reported or baselined;
    ``None`` until the first poll."""

    ids: tuple[str, ...] | None = pydantic.Field(
        default=None,
        exclude_if=lambda ids: ids is None,
    )
    """A ``json`` poll's: the ids of the records ``include`` matched at the
    poll last reported or baselined, sorted; ``None`` until the first poll."""

    cursor: str | None = pydantic.Field(
        default=None,
        exclude_if=lambda cursor: cursor is None,
    )
    """A stream's: the id of the last record read and saved past, which its
    command is started after; ``None`` to start wherever the command does."""

    changes: int = pydantic.Field(default=0, ge=0)
    """How many of a poll source's polls have reported a change, which
    numbers each one's events, so that no ``id`` repeats. Kept when the
    command changes."""

    held_since: _delay.Time | None = pydantic.Field(
        default=None,
        exclude_if=lambda held_since: held_since is None,
    )
    """When the source first found what it's holding back, under its
    ``delay``; ``None`` while it holds nothing."""

    def describe(self) -> str:
        """Where the source is up to, for people."""
        if self.cursor is not None:
            shown = self.cursor[:_CURSOR_SHOWN]
            ellipsis = '…' if len(self.cursor) > _CURSOR_SHOWN else ''
            position = f'after {shown}{ellipsis}'
        elif self.ids is not None:
            noun = 'id' if len(self.ids) == 1 else 'ids'
            position = f'knowing {len(self.ids)} {noun}'
        elif self.output is not None:
            position = f'knowing its output {self.output[:12]}'
        else:
            position = 'not yet started'
        noun = 'change' if self.changes == 1 else 'changes'
        changes = f', {self.changes} {noun}' if self.changes else ''
        held = (
            f', holding since {self.held_since:%Y-%m-%d %H:%M:%S} UTC'
            if self.held_since is not None
            else ''
        )
        return position + changes + held


class OutputChanged(_source.Event):
    """A text poll's output differed from the last poll's. Its ``id`` is
    ``changed:<n>``, ``n`` numbering the polls that have reported a change,
    and its ``time`` is when the poll finished."""

    type: Literal['command.changed'] = 'command.changed'

    output: str
    """The whole output, decoded as UTF-8 with replacement, with trailing
    newlines removed."""


class RecordPrinted(_source.Event):
    """A command printed a record: a new id at a ``json`` poll, whose ``id``
    is ``<n>:<id>``, ``n`` numbering the polls that have reported a change,
    and whose ``time`` is when the poll finished; or a line of a stream,
    whose ``id`` is the record's own, and whose ``time`` is when it was
    read."""

    type: Literal['command.record'] = 'command.record'

    record: dict[str, pydantic.JsonValue]
    """The parsed object, cut to the source's ``fields``, if it has any."""


type CommandEvent = OutputChanged | RecordPrinted
