"""A file source's capped delay: RFC 0021."""

import asyncio
import contextlib
import pytest
from ._file_helpers import append
from ._file_helpers import create_include
from ._file_helpers import list_records
from ._file_helpers import summarize
from ._file_helpers import watch
from botwatch import _source
from botwatch import file
from botwatch.file import _watch
from datetime import datetime
from datetime import timedelta
from datetime import timezone
from pathlib import Path
from pytest_mock import MockerFixture

type _Update = _source.Update[file.FileState, file.FileEvent]


@pytest.mark.timeout(10)
async def test_watch__reports_a_busy_file_once_per_delay(
    tmp_path: Path,
    mocker: MockerFixture,
) -> None:
    # Progress would otherwise be saved on every poll that makes any.
    mocker.patch.object(_watch, '_CHECKPOINT_INTERVAL', timedelta(0))
    delay = timedelta(seconds=0.25)
    path = tmp_path / 'log.jsonl'
    path.touch()
    source = watch(path, None, include=create_include({'n': r'\d+'}), delay=delay)
    received: list[tuple[datetime, _Update]] = []

    async def write() -> None:
        for number in range(100):
            append(path, {'n': number}, {'skip': number})
            await asyncio.sleep(0.01)

    async def collect() -> None:
        while True:
            update = await anext(source)
            received.append((datetime.now(timezone.utc), update))

    async with contextlib.aclosing(source):
        await anext(source)
        collector = asyncio.create_task(collect())
        await write()
        written_at = datetime.now(timezone.utc)
        await asyncio.sleep(delay.total_seconds() * 3)
        collector.cancel()
        with contextlib.suppress(asyncio.CancelledError):
            await collector

    reports = [(at, update) for at, update in received if update.events]
    # Never restarted by new records: reports come while it's still busy.
    assert len([at for at, _ in reports if at < written_at]) >= 2
    assert [
        record for _, update in reports for record in list_records(update.events)
    ] == [{'n': number} for number in range(100)]
    # The only checkpoint while holding is the one that starts holding, and
    # each report comes no sooner than its delay after it.
    for (_, holding), (at, update) in zip(received, received[1:]):
        if holding.state.held_since is not None:
            assert update.events
            assert at >= holding.state.held_since + delay
            assert update.state.held_since is None
    holds = [update for _, update in received if update.state.held_since is not None]
    assert len(holds) == len(reports)


async def test_watch__reports_at_once_a_hold_past_its_deadline(
    tmp_path: Path,
) -> None:
    path = tmp_path / 'log.jsonl'
    append(path, {'n': 1}, {'n': 2})
    held = file.FileState(
        held_since=datetime.now(timezone.utc) - timedelta(minutes=5),
    )
    source = watch(path, held, delay=timedelta(minutes=1))

    async with contextlib.aclosing(source):
        checkpoint = await anext(source)
        update = await asyncio.wait_for(anext(source), 2)

    assert checkpoint.state == held
    # Read again from the reported position.
    assert summarize(update.events) == ['0:0', '0:9']
    assert update.state.held_since is None
    assert update.state.offset == 18


async def test_watch__reports_a_resumed_hold_at_its_deadline(
    tmp_path: Path,
) -> None:
    delay = timedelta(seconds=0.3)
    path = tmp_path / 'log.jsonl'
    path.touch()
    first = watch(path, None, delay=delay)
    async with contextlib.aclosing(first):
        await anext(first)
        append(path, {'n': 1})
        holding = await anext(first)
    held_since = holding.state.held_since
    second = watch(path, holding.state, delay=delay)

    async with contextlib.aclosing(second):
        await anext(second)
        append(path, {'n': 2})
        update = await anext(second)
        reported_at = datetime.now(timezone.utc)

    assert holding.events == ()
    assert holding.state.offset == 0
    assert held_since is not None
    assert reported_at >= held_since + delay
    assert summarize(update.events) == ['0:0', '0:9']


async def test_watch__clears_a_hold_whose_records_are_gone(tmp_path: Path) -> None:
    delay = timedelta(seconds=0.2)
    path = tmp_path / 'log.jsonl'
    append(path, {'n': 0})
    first = watch(path, None, delay=delay)
    async with contextlib.aclosing(first):
        await anext(first)
        append(path, {'n': 1})
        holding = await anext(first)
    with path.open('r+b') as out:
        out.truncate(0)
    second = watch(path, holding.state, delay=delay)

    async with contextlib.aclosing(second):
        await anext(second)
        cleared = await anext(second)

    assert holding.state.held_since is not None
    assert cleared.events == ()
    assert cleared.state.held_since is None
    assert (cleared.state.offset, cleared.state.rewinds) == (0, 1)
    assert cleared.state.pending_rewind is not None
