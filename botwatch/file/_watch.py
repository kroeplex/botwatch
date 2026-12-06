"""The file source: the records appended to a JSON-lines file."""

import asyncio
import hashlib
import json
import logging
import os
import pydantic
import re
import time
from .. import _delay
from .. import _source
from . import _include
from collections.abc import Mapping
from collections.abc import Sequence
from dataclasses import dataclass
from dataclasses import field
from datetime import datetime
from datetime import timedelta
from typing import BinaryIO
from typing import Literal

_logger = logging.getLogger(__name__)

DEFAULT_POLL_INTERVAL = timedelta(seconds=1)

DEFAULT_MAX_LINE = 1 << 20
"""The longest line read, in bytes, without its newline: 1 MiB."""

_MAX_READ = 8 << 20
"""The most one poll reads, in bytes, so a large backlog takes several."""

_HASHED = 64
"""How many bytes each of a state's two hashes covers, at most."""

_CHECKPOINT_INTERVAL = timedelta(minutes=1)
"""How often, at most, the source saves progress past records that don't
match."""

type RewindReason = Literal['replaced', 'truncated']


class PendingRewind(pydantic.BaseModel):
    """A rewind found and not yet reported."""

    model_config = pydantic.ConfigDict(extra='forbid', frozen=True)

    reason: RewindReason

    time: _delay.Time
    """When the source found it."""


class FileState(pydantic.BaseModel):
    """How far a file source has got: an offset in one file, and enough of
    that file to tell whether it has since been replaced or truncated."""

    model_config = pydantic.ConfigDict(extra='forbid', frozen=True)

    type: Literal['file'] = 'file'

    offset: int = pydantic.Field(default=0, ge=0)
    """The byte after the last line reported or skipped. One inside a line,
    such as a ``start_after``, moves to the next line."""

    device: int | None = pydantic.Field(
        default=None,
        exclude_if=lambda device: device is None,
    )
    """The file's device, or ``None`` until the source has seen it."""

    inode: int | None = pydantic.Field(
        default=None,
        exclude_if=lambda inode: inode is None,
    )
    """The file's inode, or ``None`` until the source has seen it."""

    start_hash: str | None = pydantic.Field(
        default=None,
        exclude_if=lambda start_hash: start_hash is None,
    )
    """A hash of up to 64 bytes at the file's start, up to ``offset``."""

    end_hash: str | None = pydantic.Field(
        default=None,
        exclude_if=lambda end_hash: end_hash is None,
    )
    """A hash of up to 64 bytes just before ``offset``."""

    rewinds: int = pydantic.Field(default=0, ge=0)
    """How many rewinds the source has found, which numbers each record's
    ``id``, so that no ``id`` repeats across them."""

    pending_rewind: PendingRewind | None = pydantic.Field(
        default=None,
        exclude_if=lambda pending_rewind: pending_rewind is None,
    )
    """The last rewind found, until it's reported, just before the next
    record."""

    held_since: _delay.Time | None = pydantic.Field(
        default=None,
        exclude_if=lambda held_since: held_since is None,
    )
    """When the source first found the records it's holding back, under its
    ``delay``; ``None`` while it holds none."""

    def describe(self) -> str:
        """Where the source is up to, for people."""
        noun = 'rewind' if self.rewinds == 1 else 'rewinds'
        rewinds = f', {self.rewinds} {noun}' if self.rewinds else ''
        held = (
            f', holding since {self.held_since:%Y-%m-%d %H:%M:%S} UTC'
            if self.held_since is not None
            else ''
        )
        return f'at byte {self.offset}{rewinds}{held}'


class RecordAppended(_source.Event):
    """A record was appended to the file. Its ``id`` is ``<rewinds>:<offset>``,
    and its ``time`` is when the source read it."""

    type: Literal['file.record_appended'] = 'file.record_appended'

    offset: int
    """The byte where its line starts."""

    record: dict[str, pydantic.JsonValue]
    """The parsed object, cut to the source's ``fields``, if it has any."""


class Rewound(_source.Event):
    """The file was replaced or truncated, and the source read it again from
    its beginning. It goes out just before the next record reported. Its
    ``id`` is ``rewound:<rewinds>``, and its ``time`` is when the source found
    it."""

    type: Literal['file.rewound'] = 'file.rewound'

    reason: RewindReason
    """``replaced``: another file, or one that reappeared; ``truncated``: the
    same file, shrunk or rewritten before the source's offset."""


type FileEvent = RecordAppended | Rewound


@dataclass(frozen=True)
class _Settings:
    path: str

    include: Sequence[Mapping[str, re.Pattern[str]]]

    fields: Sequence[str] | None

    max_line: int


@dataclass(frozen=True)
class _Scan:
    """A line read in part, which has no newline yet, kept in memory so that
    the next poll reads on from where this one stopped."""

    offset: int
    """Where the line starts."""

    length: int = 0
    """How much of it has been read."""

    data: bytes | None = b''
    """What has been read of it, or ``None`` once it's longer than the
    longest line read, or it's being skipped."""

    is_skipped: bool = False
    """Whether it's skipped without a warning, since it started before the
    source's offset."""


@dataclass(frozen=True)
class _Polled:
    state: FileState
    """How far the source has read, without ``held_since``."""

    scan: _Scan | None

    records: list[RecordAppended] = field(default_factory=list)
    """The records found, after any rewind found."""

    is_rewound: bool = False
    """Whether it found a rewind, which loses the records held from before
    it."""


def _hash(data: bytes) -> str:
    return hashlib.blake2b(data, digest_size=8).hexdigest()


def _hash_ends(file: BinaryIO, offset: int) -> tuple[str, str]:
    """The hashes of up to 64 bytes at the file's start, and before
    ``offset``, both up to ``offset``."""
    descriptor = file.fileno()
    start = os.pread(descriptor, min(_HASHED, offset), 0)
    end_start = max(0, offset - _HASHED)
    end = os.pread(descriptor, offset - end_start, end_start)
    return _hash(start), _hash(end)


def _find_rewind(
    file: BinaryIO,
    status: os.stat_result,
    state: FileState,
) -> RewindReason | None:
    """Whether the file was replaced or truncated since ``state`` was read
    from it. One not yet seen counts as truncated only if it's shorter than
    the offset."""
    reason: RewindReason | None
    if state.device is not None and (status.st_dev, status.st_ino) != (
        state.device,
        state.inode,
    ):
        reason = 'replaced'
    elif status.st_size < state.offset:
        reason = 'truncated'
    elif state.start_hash is not None and _hash_ends(file, state.offset) != (
        state.start_hash,
        state.end_hash,
    ):
        reason = 'truncated'
    else:
        reason = None
    return reason


def _start_scan(file: BinaryIO, offset: int) -> _Scan:
    """A scan from ``offset``, which skips the rest of a line that ``offset``
    is inside."""
    before = os.pread(file.fileno(), 1, offset - 1) if offset else b'\n'
    return _Scan(offset=offset, is_skipped=before != b'\n')


def _parse(
    settings: _Settings,
    offset: int,
    line: bytes,
) -> dict[str, pydantic.JsonValue] | None:
    """The object a line holds, or ``None``, with a warning, if it holds
    something else."""
    try:
        value = json.loads(line)
    except ValueError as error:
        value = error
    if not isinstance(value, dict):
        problem = value if isinstance(value, ValueError) else 'not a JSON object'
        _logger.warning(
            '%s: skipped the line at byte %d: %s',
            settings.path,
            offset,
            problem,
        )
    return value if isinstance(value, dict) else None


def _to_event(
    settings: _Settings,
    state: FileState,
    offset: int,
    line: bytes,
    now: datetime,
) -> RecordAppended | None:
    """The event for a complete line, if it holds a record that's included."""
    record = _parse(settings, offset, line)
    return (
        RecordAppended(
            id=f'{state.rewinds}:{offset}',
            time=now,
            offset=offset,
            record=_include.keep_fields(record, settings.fields),
        )
        if record is not None and _include.is_included(record, settings.include)
        else None
    )


def _read(
    settings: _Settings,
    file: BinaryIO,
    state: FileState,
    scan: _Scan,
    *,
    size: int,
    now: datetime,
) -> tuple[_Scan, list[RecordAppended]]:
    """Reads on from ``scan``, up to :data:`_MAX_READ`, returning where the
    line after the last complete one starts, and the records found."""
    position = scan.offset + scan.length
    data = os.pread(file.fileno(), min(_MAX_READ, size - position), position)
    records: list[RecordAppended] = []
    start = 0
    while (end := data.find(b'\n', start)) != -1:
        length = scan.length + end - start
        if scan.is_skipped:
            pass
        elif length > settings.max_line:
            _logger.warning(
                '%s: skipped the line at byte %d: %d bytes, more than %d',
                settings.path,
                scan.offset,
                length,
                settings.max_line,
            )
        else:
            assert scan.data is not None
            event = _to_event(
                settings,
                state,
                scan.offset,
                scan.data + data[start:end],
                now,
            )
            if event is not None:
                records.append(event)
        scan = _Scan(offset=position + end + 1)
        start = end + 1
    rest = len(data) - start
    is_kept = scan.data is not None and scan.length + rest <= settings.max_line
    return (
        _Scan(
            offset=scan.offset,
            length=scan.length + rest,
            data=(
                scan.data + data[start:] if is_kept and scan.data is not None else None
            ),
            is_skipped=scan.is_skipped,
        ),
        records,
    )


def _poll_open(
    settings: _Settings,
    file: BinaryIO,
    state: FileState,
    scan: _Scan | None,
    now: datetime,
) -> _Polled:
    status = os.fstat(file.fileno())
    reason = _find_rewind(file, status, state)
    if reason is not None:
        state = FileState(
            rewinds=state.rewinds + 1,
            pending_rewind=PendingRewind(reason=reason, time=now),
        )
    state = state.model_copy(
        update={'device': status.st_dev, 'inode': status.st_ino},
    )
    if (
        scan is None
        or scan.offset != state.offset
        or scan.offset + scan.length > status.st_size
        or reason is not None
    ):
        scan = _start_scan(file, state.offset)
    scan, records = _read(settings, file, state, scan, size=status.st_size, now=now)
    if scan.offset != state.offset or state.start_hash is None:
        start_hash, end_hash = _hash_ends(file, scan.offset)
        state = state.model_copy(
            update={
                'offset': scan.offset,
                'start_hash': start_hash,
                'end_hash': end_hash,
            },
        )
    return _Polled(
        state=state,
        scan=scan,
        records=records,
        is_rewound=reason is not None,
    )


def _poll(
    settings: _Settings,
    state: FileState,
    scan: _Scan | None,
    now: datetime,
) -> _Polled:
    """One poll: checks the file, finds any rewind, and reads on. A file that
    has gone, having been seen, counts as replaced."""
    try:
        file = open(settings.path, 'rb')
    except FileNotFoundError:
        is_gone = state.device is not None
        polled = _Polled(
            state=(
                FileState(
                    rewinds=state.rewinds + 1,
                    pending_rewind=PendingRewind(reason='replaced', time=now),
                )
                if is_gone
                else state
            ),
            scan=None,
            is_rewound=is_gone,
        )
    else:
        with file:
            polled = _poll_open(settings, file, state, scan, now)
    return polled


def _start(path: str) -> FileState:
    """A fresh source's state: at the end of the file, or at its beginning
    once it appears."""
    try:
        file = open(path, 'rb')
    except FileNotFoundError:
        state = FileState()
    else:
        with file:
            status = os.fstat(file.fileno())
            start_hash, end_hash = _hash_ends(file, status.st_size)
            state = FileState(
                offset=status.st_size,
                device=status.st_dev,
                inode=status.st_ino,
                start_hash=start_hash,
                end_hash=end_hash,
            )
    return state


def _report(
    read: FileState,
    held: Sequence[RecordAppended],
) -> _source.Update[FileState, FileEvent]:
    """The update that reports ``held``, just after any pending rewind, from
    ``read``; or, without any, a checkpoint of ``read``."""
    pending = read.pending_rewind
    rewound = (
        [
            Rewound(
                id=f'rewound:{read.rewinds}',
                time=pending.time,
                reason=pending.reason,
            ),
        ]
        if pending is not None and held
        else []
    )
    return _source.Update(
        events=(*rewound, *held),
        state=read.model_copy(
            update={'pending_rewind': None} if held else {},
        ),
    )


def _choose_update(
    saved: FileState,
    read: FileState,
    held: Sequence[RecordAppended],
    *,
    now: datetime,
    delay: timedelta,
    may_checkpoint: bool,
) -> _source.Update[FileState, FileEvent] | None:
    """What a poll yields, from the state last yielded, ``saved``, how far the
    source has read, and the records it holds: their report, once due or
    without a delay; the checkpoint that starts holding them; a checkpoint of
    progress, when one ``may_checkpoint`` and it isn't holding; or nothing."""
    update: _source.Update[FileState, FileEvent] | None
    if saved.held_since is not None:
        update = (
            _report(read, held) if _delay.is_due(saved.held_since, delay, now) else None
        )
    elif held:
        update = (
            _source.Update(
                events=(),
                state=saved.model_copy(update={'held_since': now}),
            )
            if delay
            else _report(read, held)
        )
    elif read != saved and may_checkpoint:
        update = _source.Update(events=(), state=read)
    else:
        update = None
    return update


async def watch(
    path: str,
    *,
    state: FileState | None,
    include: Sequence[Mapping[str, re.Pattern[str]]] = (),
    fields: Sequence[str] | None = None,
    max_line: int = DEFAULT_MAX_LINE,
    poll_interval: timedelta = DEFAULT_POLL_INTERVAL,
    delay: timedelta = timedelta(0),
) -> _source.Source[FileState, FileEvent]:
    """Watches a JSON-lines file for appended records, forever.

    Starts from ``state``, or when it's ``None`` from the end of the file, or
    from its beginning once a missing one appears. It first yields that state
    as a checkpoint, then polls every ``poll_interval``, following a
    symlinked ``path``, and reports each record that matches any of
    ``include``, or every record without any, cut to ``fields``, if given. A
    line longer than ``max_line`` bytes, or one that isn't a JSON object, is
    skipped with a warning. A file replaced or truncated is read from its
    beginning, and the rewind is reported just before the next record.

    Progress past records that don't match is saved at most once a minute.
    With a ``delay``, it holds the records it finds, and reports them
    ``delay`` after it found the first, including those found meanwhile. The
    checkpoint that starts holding saves ``held_since``, so that the deadline
    outlives the run, and is the only one while it holds.
    """
    settings = _Settings(
        path=path,
        include=include,
        fields=fields,
        max_line=max_line,
    )
    saved = state if state is not None else await asyncio.to_thread(_start, path)
    yield _source.Update(events=(), state=saved)

    polled = _Polled(state=saved.model_copy(update={'held_since': None}), scan=None)
    held: list[RecordAppended] = []
    checkpointed_at = time.monotonic()
    wait = 0.0
    while True:
        await asyncio.sleep(wait)
        now = _delay.get_now()
        polled = await asyncio.to_thread(
            _poll,
            settings,
            polled.state,
            polled.scan,
            now,
        )
        held = [*([] if polled.is_rewound else held), *polled.records]
        update = _choose_update(
            saved,
            polled.state,
            held,
            now=now,
            delay=delay,
            may_checkpoint=(
                time.monotonic() - checkpointed_at
                >= _CHECKPOINT_INTERVAL.total_seconds()
            ),
        )
        if update is not None:
            yield update
            saved = update.state
            checkpointed_at = time.monotonic()
            if saved.held_since is None:
                held = []
        wait = _delay.find_wait(
            saved.held_since,
            delay,
            poll_interval,
            _delay.get_now(),
        )
