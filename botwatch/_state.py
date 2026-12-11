"""The state file: how far each source has got, when each was last active, and
the events printed but not yet acknowledged, kept between runs; and the lock
on it that one run holds."""

import asyncio
import contextlib
import fcntl
import os
import pydantic
import secrets
import signal
import socket
import time
import yaml
from . import _config
from . import _quiet
from . import _utils
from collections.abc import Iterator
from dataclasses import dataclass
from datetime import timedelta
from pathlib import Path
from typing import Annotated
from typing import Self

LOCK_WAIT = timedelta(seconds=10)
"""How long a run waits for the run it has signalled to release the lock,
which covers a closing run's acknowledgements."""

_LOCK_POLL = timedelta(milliseconds=20)
"""How often a waiting run tries the lock again."""

HOLDER_WAIT = timedelta(seconds=1)
"""How long a peek that finds the lock held with an empty sidecar reads it
again, since the holder may not have written it yet."""

PEEK_MARK = 'peek'
"""The sidecar's second line while a peek holds the lock."""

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


class LockError(Exception):
    """Another run held on to the state file's lock."""


class LockHeldError(Exception):
    """A peek found the state file's lock held, by a run or by another
    peek."""

    def __init__(self, message: str, *, is_peek: bool) -> None:
        super().__init__(message)
        self.is_peek = is_peek
        """Whether the holder is a peek."""


def get_lock_path(path: Path) -> Path:
    """The lock sidecar beside the state file at ``path``."""
    return path.with_name(f'{path.name}.lock')


def _try_lock(descriptor: int) -> bool:
    """Whether it took the lock, without waiting."""
    try:
        fcntl.flock(descriptor, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        is_locked = False
    else:
        is_locked = True
    return is_locked


def _describe_holder() -> str:
    """What a run writes in the sidecar once it holds the lock: its host and
    its PID, such as ``laptop 4242``."""
    return f'{socket.gethostname()} {os.getpid()}'


def _read_sidecar(descriptor: int) -> str:
    return os.pread(descriptor, 512, 0).decode('utf-8', errors='replace')


def _is_peek(sidecar: str) -> bool:
    """Whether the sidecar's text marks its holder as a peek."""
    return sidecar.splitlines()[1:2] == [PEEK_MARK]


def _read_holder(descriptor: int) -> int | None:
    """The PID the lock's holder wrote on the sidecar's first line, unless
    it's empty, unparsable, from another host, or this process's own."""
    return _parse_holder(_read_sidecar(descriptor))


def _parse_holder(sidecar: str) -> int | None:
    """The PID on the sidecar's first line, as :func:`_read_holder` reads
    it."""
    first, _, _rest = sidecar.partition('\n')
    host, _, pid_text = first.strip().rpartition(' ')
    pid = int(pid_text) if pid_text.isdigit() else None
    return (
        pid
        if pid is not None
        and pid > 0
        and pid != os.getpid()
        and host == socket.gethostname()
        else None
    )


def _stop_holder(descriptor: int, signalled: int | None) -> int | None:
    """Asks the lock's holder, by the PID it wrote, to end: the first one the
    sidecar names, and after that only a new one that's a peek, so a newer
    run that took the lock keeps it. Returns the PID last asked, starting
    from ``signalled``."""
    sidecar = _read_sidecar(descriptor)
    pid = _parse_holder(sidecar)
    asked = (
        pid if signalled is None or (pid != signalled and _is_peek(sidecar)) else None
    )
    if asked is not None:
        with contextlib.suppress(ProcessLookupError, PermissionError, OverflowError):
            os.kill(asked, signal.SIGTERM)
    return asked if asked is not None else signalled


def _wait_for_lock(descriptor: int, wait: timedelta) -> bool:
    """Whether it took the lock within ``wait``, having asked its holder to
    end. Each try reads the sidecar again, since a holder may not have written
    its PID yet, and asks a new PID it names when that holder is a peek, which
    can take the lock just as the old holder releases it."""
    deadline = time.monotonic() + wait.total_seconds()
    signalled = _stop_holder(descriptor, None)
    is_locked = _try_lock(descriptor)
    while not is_locked and time.monotonic() < deadline:
        time.sleep(_LOCK_POLL.total_seconds())
        signalled = _stop_holder(descriptor, signalled)
        is_locked = _try_lock(descriptor)
    return is_locked


@contextlib.contextmanager
def lock(path: Path) -> Iterator[None]:
    """Holds the lock on the state file at ``path``, an ``flock`` on its
    sidecar, which is never removed. The newest run wins: if another holds
    it, this one sends the PID that run wrote in the sidecar SIGTERM, and
    waits up to :data:`LOCK_WAIT` for it. Once it holds the lock, it writes
    its host and PID there, and clears them as it releases it.

    Raises :class:`LockError` if the lock isn't free in time, and
    :class:`OSError` if the sidecar can't be opened."""
    # Not inherited, so a child process can't keep the lock past this run.
    descriptor = os.open(
        get_lock_path(path),
        os.O_RDWR | os.O_CREAT | os.O_CLOEXEC,
        0o644,
    )
    try:
        if not _try_lock(descriptor) and not _wait_for_lock(descriptor, LOCK_WAIT):
            raise LockError(
                f'another run still holds {get_lock_path(path)} after'
                f' {LOCK_WAIT.total_seconds():g}s',
            )
        os.ftruncate(descriptor, 0)
        os.pwrite(descriptor, f'{_describe_holder()}\n'.encode(), 0)
        try:
            yield
        finally:
            os.ftruncate(descriptor, 0)
    finally:
        os.close(descriptor)


def _wait_for_holder(descriptor: int, wait: timedelta) -> str | None:
    """What the lock's holder wrote in the sidecar, or ``None`` once this
    process has taken the lock instead. A sidecar still empty after ``wait``
    reads as empty."""
    deadline = time.monotonic() + wait.total_seconds()
    is_locked = _try_lock(descriptor)
    text = '' if is_locked else _read_sidecar(descriptor)
    while not is_locked and not text.strip() and time.monotonic() < deadline:
        time.sleep(_LOCK_POLL.total_seconds())
        is_locked = _try_lock(descriptor)
        text = '' if is_locked else _read_sidecar(descriptor)
    return None if is_locked else text


@contextlib.contextmanager
def lock_for_peek(path: Path) -> Iterator[None]:
    """Holds the lock on the state file at ``path`` for a peek, which never
    signals a holder: it writes its host and PID on the sidecar's first line,
    as a run does, so that a newer run signals it, and :data:`PEEK_MARK` on
    the second, and clears them as it releases it.

    Raises :class:`LockHeldError` if the lock is held, saying whether by
    another peek: one that marked the sidecar. A sidecar that stays empty for
    :data:`HOLDER_WAIT` counts as a run's. Raises :class:`OSError` if the
    sidecar can't be opened."""
    descriptor = os.open(
        get_lock_path(path),
        os.O_RDWR | os.O_CREAT | os.O_CLOEXEC,
        0o644,
    )
    try:
        holder = _wait_for_holder(descriptor, HOLDER_WAIT)
        if holder is not None:
            is_peek = _is_peek(holder)
            kind = 'a peek' if is_peek else 'a run'
            raise LockHeldError(
                f'{kind} holds {get_lock_path(path)}',
                is_peek=is_peek,
            )
        os.ftruncate(descriptor, 0)
        os.pwrite(descriptor, f'{_describe_holder()}\n{PEEK_MARK}\n'.encode(), 0)
        try:
            yield
        finally:
            os.ftruncate(descriptor, 0)
    finally:
        os.close(descriptor)
