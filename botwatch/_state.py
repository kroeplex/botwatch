"""The state file: how far each source has got, when each was last active, and
the events printed but not yet acknowledged, kept between runs."""

import asyncio
import pydantic
import secrets
import time
import yaml
from . import _config
from . import _quiet
from . import _utils
from dataclasses import dataclass
from pathlib import Path
from typing import Annotated
from typing import Self

type BufferedEvent = Annotated[
    _config.SourceEvent | _quiet.SourceQuiet,
    pydantic.Field(discriminator='type'),
]
"""Every event the buffer holds: a source's, or a report that one has gone
quiet."""


class Buffered(pydantic.BaseModel):
    """An event printed and not yet acknowledged."""

    model_config = pydantic.ConfigDict(extra='forbid', frozen=True)

    seq: int
    """Its place in print order, unique within its state file."""

    source: _config.SourceKey

    replayed: bool = pydantic.Field(
        default=False,
        exclude_if=lambda replayed: not replayed,
    )
    """Whether a run that replayed it has ended normally, after which its
    replays no longer wake the caller. Left out while false."""

    event: BufferedEvent


def get_clock_seq() -> int:
    """The first ``seq`` of a new state file: the clock, in milliseconds, so
    that no ``seq`` of a deleted one comes round again."""
    return time.time_ns() // 1_000_000


class StateFile(pydantic.BaseModel):
    """What a run hands the next: each configured source's latest state, when
    each was last active, and every event printed and not yet acknowledged."""

    model_config = pydantic.ConfigDict(extra='forbid', frozen=True)

    sources: dict[_config.SourceKey, _config.SourceState] = pydantic.Field(
        default_factory=dict,
    )

    active: dict[_config.SourceKey, _quiet.Activity] = pydantic.Field(
        default_factory=dict,
        exclude_if=lambda active: not active,
    )
    """When each source was last active, and last reported quiet, kept and
    dropped with its state. Left out while empty."""

    buffer: tuple[Buffered, ...] = pydantic.Field(
        default=(),
        exclude_if=lambda buffer: not buffer,
    )
    """Every event printed and not yet acknowledged, in print order. Left out
    while empty."""

    next_seq: int | None = pydantic.Field(
        default=None,
        exclude_if=lambda next_seq: next_seq is None,
    )
    """The ``seq`` the next event printed takes; ``None`` until a run saves
    the file."""

    generation: str | None = pydantic.Field(
        default=None,
        exclude_if=lambda generation: generation is None,
    )
    """Random, and fresh with each save, so that a run can tell whether
    another has saved the file since it last read or wrote it."""

    def is_issued(self, seq: int) -> bool:
        """Whether ``seq`` has been given to an event printed from this
        file."""
        return self.next_seq is not None and seq < self.next_seq

    def acknowledge(self, seq: int) -> Self:
        """This state without the buffered events up to and including
        ``seq``."""
        return self.model_copy(
            update={'buffer': tuple(entry for entry in self.buffer if entry.seq > seq)},
        )

    @classmethod
    def from_yaml(cls, text: str) -> Self:
        return cls.model_validate(yaml.safe_load(text) or {})

    def to_yaml(self) -> str:
        return yaml.safe_dump(self.model_dump(mode='json'), sort_keys=False)

    @classmethod
    def load(cls, path: Path) -> Self:
        """Reads a state file. A missing one is an empty state."""
        try:
            text = path.read_text(encoding='utf-8')
        except FileNotFoundError:
            text = ''
        return cls.from_yaml(text)

    def save(self, path: Path) -> None:
        _utils.files.write_atomically(path, self.to_yaml())


class SaveError(Exception):
    """The state file couldn't be saved."""


class ConflictError(SaveError):
    """Another run has saved the state file since this one last read or wrote
    it."""


def _read_generation(path: Path) -> str | None:
    """The generation the state file at ``path`` holds, if any. Raises
    :class:`ConflictError` for a file that isn't a state file."""
    try:
        document = yaml.safe_load(path.read_text(encoding='utf-8'))
    except FileNotFoundError:
        document = None
    except (OSError, ValueError, yaml.YAMLError) as error:
        raise ConflictError(f'{path} is no longer readable: {error}') from error
    generation = document.get('generation') if isinstance(document, dict) else None
    return generation if isinstance(generation, str) else None


@dataclass
class StateStore:
    """A state file that one run saves as it goes, refusing to save over
    another run's save."""

    path: Path

    generation: str | None
    """What the file held when this run last read or wrote it."""

    @classmethod
    def open(cls, path: Path) -> tuple[Self, StateFile]:
        """The store for ``path``, and the state it holds."""
        state = StateFile.load(path)
        return cls(path, state.generation), state

    async def save(self, state: StateFile) -> None:
        """Saves ``state`` atomically, with a fresh generation, off the event
        loop. Raises :class:`ConflictError` if the file no longer holds the
        generation this run last read or wrote, and :class:`SaveError` if it
        can't be written."""
        await asyncio.to_thread(self._save, state)

    def _save(self, state: StateFile) -> None:
        if _read_generation(self.path) != self.generation:
            raise ConflictError(
                f'another run has saved {self.path} since this one last read or'
                ' wrote it: only one run may use a state file at a time',
            )
        generation = secrets.token_hex(8)
        try:
            state.model_copy(update={'generation': generation}).save(self.path)
        except OSError as error:
            raise SaveError(
                f'cannot save the state file {self.path}: {error}'
            ) from error
        self.generation = generation
