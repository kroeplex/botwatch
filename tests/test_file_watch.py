"""The file source, against real files: RFC 0021."""

# pylint: disable=protected-access

import asyncio
import contextlib
import logging
import os
import pytest
import yaml
from ._file_helpers import append
from ._file_helpers import create_include
from ._file_helpers import list_records
from ._file_helpers import summarize
from ._file_helpers import wait_for_nothing
from ._file_helpers import watch
from botwatch import _config
from botwatch import file
from botwatch.file import _watch
from datetime import datetime
from datetime import timezone
from pathlib import Path
from pytest_mock import MockerFixture


@pytest.fixture(name='path')
def _create_path(tmp_path: Path) -> Path:
    return tmp_path / 'log.jsonl'


async def test_watch__reports_records_in_order_filtered_and_cut(path: Path) -> None:
    source_config = _config.FileSourceConfig.model_validate(
        yaml.safe_load(
            f"""
            type: file
            path: {path}
            include:
              - {{type: assistant, message.stop_reason: end_turn, isSidechain: false}}
              - {{type: user, turn: 3}}
            fields: [uuid, message.role]
            """,
        ),
    )
    path.touch()
    source = watch(
        path,
        None,
        include=source_config.include,
        fields=source_config.fields,
    )

    async with contextlib.aclosing(source):
        await anext(source)
        offsets = append(
            path,
            {'uuid': 'u1', 'type': 'user', 'turn': 3, 'message': {'role': 'user'}},
            {'uuid': 'u2', 'type': 'user', 'turn': 4},
            {
                'uuid': 'a1',
                'type': 'assistant',
                'isSidechain': True,
                'message': {'role': 'assistant', 'stop_reason': 'end_turn'},
            },
            {
                'uuid': 'a2',
                'type': 'assistant',
                'isSidechain': False,
                'message': {'role': 'assistant', 'stop_reason': 'end_turn'},
            },
        )
        update = await anext(source)

    assert summarize(update.events) == [f'0:{offsets[0]}', f'0:{offsets[3]}']
    assert list_records(update.events) == [
        {'uuid': 'u1', 'message': {'role': 'user'}},
        {'uuid': 'a2', 'message': {'role': 'assistant'}},
    ]
    assert [
        event.offset
        for event in update.events
        if isinstance(event, file.RecordAppended)
    ] == [offsets[0], offsets[3]]
    assert update.state.offset == path.stat().st_size


async def test_watch__starts_at_the_end_of_the_file(path: Path) -> None:
    append(path, {'n': 1}, '{"n": ')  # a line being written as it starts
    source = watch(path, None)

    async with contextlib.aclosing(source):
        checkpoint = await anext(source)
        offsets = append(path, '2}\n', {'n': 3})
        update = await anext(source)

    assert checkpoint.state.offset == offsets[0]
    # A start inside a line moves to the next line.
    assert list_records(update.events) == [{'n': 3}]
    assert summarize(update.events) == [f'0:{offsets[1]}']


@pytest.mark.parametrize(
    ('start_after', 'reported'),
    [(0, [1, 2, 3]), (9, [2, 3]), (10, [3]), (27, [])],
)
async def test_watch__starts_after_an_offset_at_the_next_line(
    start_after: int,
    reported: list[int],
    path: Path,
) -> None:
    append(path, {'n': 1}, {'n': 2}, {'n': 3})  # 9 bytes each
    start_state = _config.FileSourceConfig(
        type='file',
        path=str(path),
        start_after=start_after,
    ).start_state
    source = watch(path, start_state)

    async with contextlib.aclosing(source):
        await anext(source)
        append(path, {'n': 4})
        update = await anext(source)

    assert list_records(update.events) == [{'n': n} for n in [*reported, 4]]


async def test_watch__reads_a_line_only_once_it_ends(path: Path) -> None:
    path.touch()
    source = watch(path, None)

    async with contextlib.aclosing(source):
        await anext(source)
        append(path, '{"n": 1}\n{"n": ')
        first = await anext(source)
        pulling = await wait_for_nothing(source)
        append(path, '2}\n')
        second = await pulling

    assert list_records(first.events) == [{'n': 1}]
    assert first.state.offset == 9
    assert list_records(second.events) == [{'n': 2}]
    assert summarize(second.events) == ['0:9']


async def test_watch__skips_lines_it_cant_read_with_a_warning(
    path: Path,
    caplog: pytest.LogCaptureFixture,
) -> None:
    path.touch()
    source = watch(path, None, max_line=20)

    async with contextlib.aclosing(source):
        await anext(source)
        offsets = append(
            path,
            {'long': 'x' * 20},
            '[1, 2]\n',
            'not JSON\n',
            '\n',
            {'n': 1},
        )
        update = await anext(source)

    assert summarize(update.events) == [f'0:{offsets[4]}']
    warnings = [
        record.getMessage()
        for record in caplog.records
        if record.levelno == logging.WARNING
    ]
    assert len(warnings) == 4
    assert f'at byte {offsets[0]}: 32 bytes, more than 20' in warnings[0]
    assert all(str(path) in warning for warning in warnings)


async def test_watch__reads_a_large_backlog_across_polls(
    path: Path,
    mocker: MockerFixture,
) -> None:
    mocker.patch.object(_watch, '_MAX_READ', 40)
    path.touch()
    source = watch(path, None)

    async with contextlib.aclosing(source):
        await anext(source)
        append(path, *({'n': n} for n in range(10, 20)))  # 10 bytes each
        updates = [await anext(source) for _ in range(3)]

    assert [list_records(update.events) for update in updates] == [
        [{'n': n} for n in range(10, 14)],
        [{'n': n} for n in range(14, 18)],
        [{'n': n} for n in range(18, 20)],
    ]


async def test_watch__reads_a_long_line_across_polls_scanning_it_once(
    path: Path,
    mocker: MockerFixture,
) -> None:
    mocker.patch.object(_watch, '_MAX_READ', 16)
    path.touch()
    source = watch(path, None)

    async with contextlib.aclosing(source):
        await anext(source)
        # Read 16 bytes at a time, it ends only on the fifth poll.
        offsets = append(path, {'long': 'x' * 60}, {'n': 1})
        update = await anext(source)

    assert summarize(update.events) == [f'0:{offsets[0]}']
    assert list_records(update.events) == [{'long': 'x' * 60}]


async def test_watch__waits_for_a_missing_file(path: Path) -> None:
    source = watch(path, None)

    async with contextlib.aclosing(source):
        checkpoint = await anext(source)
        pulling = await wait_for_nothing(source)
        append(path, {'n': 1})
        update = await pulling

    assert checkpoint.state == file.FileState()
    # A fresh source reads a file that appears from its beginning, as no
    # rewind.
    assert summarize(update.events) == ['0:0']


async def test_watch__follows_a_symlink(path: Path, tmp_path: Path) -> None:
    target = tmp_path / 'target.jsonl'
    target.touch()
    path.symlink_to(target)
    source = watch(path, None)

    async with contextlib.aclosing(source):
        await anext(source)
        append(target, {'n': 1})
        update = await anext(source)

    assert list_records(update.events) == [{'n': 1}]


async def test_watch__keeps_progress_past_unmatched_records_in_memory(
    path: Path,
) -> None:
    path.touch()
    source = watch(path, None, include=create_include({'n': 1}))

    async with contextlib.aclosing(source):
        await anext(source)
        append(path, *({'n': 2} for _ in range(5)))
        pulling = await wait_for_nothing(source)
        offsets = append(path, {'n': 1})
        update = await pulling

    assert summarize(update.events) == [f'0:{offsets[0]}']


_DEEP = '{"a": ' * 300 + '1' + '}' * 300 + '\n'
"""A record nested more deeply than a record can be validated."""


@pytest.mark.parametrize(
    ('line', 'problem'),
    [
        ('{"a": "\\ud83d"}\n', 'surrogate'),
        (_DEEP, 'recursion'),
    ],
    ids=['lone_surrogate', 'deeply_nested'],
)
async def test_watch__skips_a_record_it_cant_report_with_a_warning(
    line: str,
    problem: str,
    path: Path,
    caplog: pytest.LogCaptureFixture,
) -> None:
    path.touch()
    source = watch(path, None)

    async with contextlib.aclosing(source):
        await anext(source)
        offsets = append(path, line, {'n': 1})
        update = await anext(source)

    assert summarize(update.events) == [f'0:{offsets[1]}']
    assert update.state.offset == path.stat().st_size
    [warning] = [
        record.getMessage()
        for record in caplog.records
        if record.levelno == logging.WARNING
    ]
    assert f'skipped the line at byte {offsets[0]}' in warning
    assert problem in warning.lower()


async def test_watch__skips_a_long_line_across_polls_keeping_none_of_it(
    path: Path,
    mocker: MockerFixture,
    caplog: pytest.LogCaptureFixture,
) -> None:
    mocker.patch.object(_watch, '_MAX_READ', 16)
    long_line = '{"long": "' + 'x' * 60 + '"}\n'
    offsets = append(path, long_line, {'n': 1})
    settings = _watch._Settings(
        path=str(path),
        include=(),
        fields=None,
        max_line=20,
    )
    now = datetime.now(timezone.utc)
    polled = _watch._Polled(state=file.FileState(), scan=None)
    scans: list[_watch._Scan] = []
    records: list[file.RecordAppended] = []
    while not records:
        polled = _watch._poll(settings, polled.state, polled.scan, now)
        assert polled.scan is not None
        scans.append(polled.scan)
        records += polled.records

    over_long = [
        scan for scan in scans if scan.offset == offsets[0] and scan.length > 20
    ]
    assert len(over_long) >= 3
    assert all(scan.data is None for scan in over_long)
    assert summarize(records) == [f'0:{offsets[1]}']
    warnings = [r for r in caplog.records if r.levelno == logging.WARNING]
    assert len(warnings) == 1


def test_poll__keeps_none_of_a_line_it_skips_from_inside(path: Path) -> None:
    append(path, {'n': 1}, '{"n": 2')
    settings = _watch._Settings(path=str(path), include=(), fields=None, max_line=100)

    polled = _watch._poll(
        settings,
        file.FileState(offset=12),
        None,
        datetime.now(timezone.utc),
    )

    assert polled.scan is not None
    assert polled.scan.is_skipped
    assert polled.scan.data is None
    assert polled.state.offset == 12


@pytest.mark.parametrize(
    'state',
    [None, file.FileState()],
    ids=['starting', 'polling'],
)
async def test_watch__fails_on_a_fifo_at_once(
    state: file.FileState | None,
    path: Path,
) -> None:
    os.mkfifo(path)
    source = watch(path, state)

    async with contextlib.aclosing(source):
        with pytest.raises(file.NotRegularFileError, match='not a regular file'):
            async with asyncio.timeout(2):
                while True:
                    await anext(source)
