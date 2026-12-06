"""A file source on a file that's replaced or truncated: RFC 0021."""

import asyncio
import contextlib
import pytest
from ._file_helpers import append
from ._file_helpers import create_include
from ._file_helpers import replace
from ._file_helpers import summarize
from ._file_helpers import wait_for_nothing
from ._file_helpers import watch
from botwatch import file
from botwatch.file import _watch
from collections.abc import Awaitable
from collections.abc import Callable
from datetime import timedelta
from pathlib import Path
from pytest_mock import MockerFixture
from typing import Any

type _Rewind = Callable[
    [Path, Callable[[], Awaitable[None]]],
    Awaitable[None],
]
"""Rewinds the file at a path, given a way to let the source poll meanwhile."""


async def _truncate(path: Path, _poll: Callable[[], Awaitable[None]]) -> None:
    with path.open('r+b') as out:
        out.truncate(0)
    append(path, {'n': 3})


async def _regrow(path: Path, _poll: Callable[[], Awaitable[None]]) -> None:
    """Truncates the file and writes it past the source's offset again, between
    two looks."""
    with path.open('r+b') as out:
        out.truncate(0)
    append(path, {'n': 3}, {'n': 4}, {'n': 5})


async def _replace(path: Path, _poll: Callable[[], Awaitable[None]]) -> None:
    replace(path, {'n': 3})


async def _recreate(path: Path, poll: Callable[[], Awaitable[None]]) -> None:
    """Deletes the file, and creates it again once the source has looked."""
    path.unlink()
    await poll()
    append(path, {'n': 3})


@pytest.mark.parametrize(
    ('rewind', 'reason', 'reread'),
    [
        (_truncate, 'truncated', ['1:0']),
        (_regrow, 'truncated', ['1:0', '1:9', '1:18']),
        (_replace, 'replaced', ['1:0']),
        (_recreate, 'replaced', ['1:0']),
    ],
    ids=['truncated', 'regrown', 'replaced', 'recreated'],
)
async def test_watch__reads_a_rewound_file_from_its_beginning(
    rewind: _Rewind,
    reason: str,
    reread: list[str],
    tmp_path: Path,
) -> None:
    path = tmp_path / 'log.jsonl'
    append(path, {'n': 1}, {'n': 2})
    source = watch(path, file.FileState())

    async with contextlib.aclosing(source):
        await anext(source)
        before = await anext(source)
        pulling: asyncio.Future[Any] | None = None

        async def poll() -> None:
            nonlocal pulling
            pulling = await wait_for_nothing(source)

        await rewind(path, poll)
        after = await pulling if pulling is not None else await anext(source)

    assert summarize(before.events) == ['0:0', '0:9']
    assert summarize(after.events) == [f'rewound:1 {reason}', *reread]
    assert not {*summarize(before.events)} & {*summarize(after.events)}
    assert after.state.rewinds == 1
    assert after.state.pending_rewind is None


async def test_watch__counts_a_rewind_when_found(
    tmp_path: Path,
    mocker: MockerFixture,
) -> None:
    mocker.patch.object(_watch, '_CHECKPOINT_INTERVAL', timedelta(seconds=0.05))
    path = tmp_path / 'log.jsonl'
    append(path, {'n': 1}, {'n': 1})
    include = create_include({'n': 1})
    source = watch(path, file.FileState(), include=include)

    async with contextlib.aclosing(source):
        await anext(source)
        before = await anext(source)
        with path.open('r+b') as out:
            out.truncate(0)
        append(path, {'n': 2})  # no match, for longer than the interval
        checkpoint = await anext(source)
    # The next run starts from the checkpoint.
    resumed = watch(path, checkpoint.state, include=include)
    async with contextlib.aclosing(resumed):
        await anext(resumed)
        offsets = append(path, {'n': 1})
        after = await anext(resumed)

    assert summarize(before.events) == ['0:0', '0:9']
    assert checkpoint.events == ()
    assert (checkpoint.state.offset, checkpoint.state.rewinds) == (9, 1)
    assert checkpoint.state.pending_rewind is not None
    assert checkpoint.state.pending_rewind.reason == 'truncated'
    # A record at an offset reported before the rewind, with a new id.
    assert offsets == [9]
    assert summarize(after.events) == ['rewound:1 truncated', '1:9']
    assert after.events[0].time == checkpoint.state.pending_rewind.time


async def test_watch__saves_progress_at_most_once_an_interval(
    tmp_path: Path,
    mocker: MockerFixture,
) -> None:
    interval = 0.2
    mocker.patch.object(_watch, '_CHECKPOINT_INTERVAL', timedelta(seconds=interval))
    path = tmp_path / 'log.jsonl'
    path.touch()
    source = watch(path, None, include=create_include({'n': 1}))
    loop = asyncio.get_running_loop()
    checkpoints: list[tuple[float, int]] = []

    async def write() -> None:
        for _ in range(70):
            append(path, {'n': 2})
            await asyncio.sleep(0.01)

    async def collect() -> None:
        while True:
            update = await anext(source)
            assert update.events == ()
            checkpoints.append((loop.time(), update.state.offset))

    async with contextlib.aclosing(source):
        started = loop.time()
        await anext(source)
        collector = asyncio.create_task(collect())
        await write()
        await asyncio.sleep(interval * 2)
        collector.cancel()
        with contextlib.suppress(asyncio.CancelledError):
            await collector

    assert len(checkpoints) >= 2
    times = [started, *(time for time, _ in checkpoints)]
    assert all(later - earlier >= interval for earlier, later in zip(times, times[1:]))
    offsets = [offset for _, offset in checkpoints]
    assert offsets == sorted(set(offsets))
