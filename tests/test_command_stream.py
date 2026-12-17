"""A command source in stream mode: RFC 0025."""

# pylint: disable=protected-access

import asyncio
import contextlib
import pytest
from ._command_helpers import PYTHON
from ._command_helpers import STREAM_SCRIPT
from ._command_helpers import Downs
from ._command_helpers import create_spec
from ._command_helpers import open_started
from ._command_helpers import open_supervisor
from ._command_helpers import pull_until_down
from ._command_helpers import read_starts
from ._command_helpers import summarize
from ._command_helpers import take_events
from ._command_helpers import write_lines
from botwatch import _config
from botwatch import command
from botwatch.command import _stream
from botwatch.command import _supervisor
from datetime import datetime
from datetime import timedelta
from datetime import timezone
from pathlib import Path
from pytest_mock import MockerFixture


@pytest.fixture(autouse=True)
def _short_waits(mocker: MockerFixture) -> None:
    mocker.patch.object(_supervisor, 'GRACE', timedelta(seconds=0.1))
    mocker.patch.object(_stream, 'FIRST_BACKOFF', timedelta(seconds=0.01))


def _stream_spec(tmp_path: Path, *argv: str, **settings: object) -> command.CommandSpec:
    """A stream of :data:`STREAM_SCRIPT` printing ``records.jsonl`` and noting
    its starts in ``starts.jsonl``, then exiting with ``argv``'s status, if
    given."""
    return create_spec(
        [
            PYTHON,
            '-c',
            STREAM_SCRIPT,
            str(tmp_path / 'records.jsonl'),
            str(tmp_path / 'starts.jsonl'),
            *argv,
        ],
        mode='stream',
        **settings,
    )


def _create_include(*rules: dict[str, str]) -> object:
    return _config.CommandSourceConfig.model_validate(
        {
            'type': 'command',
            'name': 'test',
            'mode': 'stream',
            'argv': ['true'],
            'include': rules,
        },
    ).include


class Test_watch__stream:
    async def test__starts_where_its_command_does_without_a_cursor(
        self,
        tmp_path: Path,
    ) -> None:
        write_lines(tmp_path / 'records.jsonl', {'id': 1}, {'id': 2})
        async with open_supervisor(tmp_path) as supervisor:
            source = command.watch(supervisor, _stream_spec(tmp_path), state=None)
            async with contextlib.aclosing(source):
                opening = await anext(source)
                events = [*(await take_events(source)).events]
                while len(events) < 2:
                    events += (await take_events(source)).events

        assert opening.state.cursor is None
        assert summarize(events) == [('1', {'id': 1}), ('2', {'id': 2})]
        assert read_starts(tmp_path / 'starts.jsonl') == [(None, None)]

    async def test__drops_a_first_line_at_its_cursor(self, tmp_path: Path) -> None:
        write_lines(tmp_path / 'records.jsonl', {'id': 1}, {'id': 2})
        start = command.CommandState(cursor='1')
        async with open_supervisor(tmp_path) as supervisor:
            source = command.watch(supervisor, _stream_spec(tmp_path), state=start)
            async with contextlib.aclosing(source):
                update = await take_events(source)

        assert summarize(update.events) == [('2', {'id': 2})]
        assert update.state.cursor == '2'
        assert read_starts(tmp_path / 'starts.jsonl') == [('1', None)]

    async def test__reports_lines_read_together_in_one_update(
        self,
        tmp_path: Path,
    ) -> None:
        script = 'printf \'{"id": 1}\\n{"id": 2}\\n\'; exec sleep 60'
        spec = create_spec(['sh', '-c', script], mode='stream')
        async with open_supervisor(tmp_path) as supervisor:
            source = command.watch(supervisor, spec, state=None)
            async with contextlib.aclosing(source):
                update = await take_events(source)

        assert [event.id for event in update.events] == ['1', '2']

    async def test__restarts_from_its_cursor_with_backoff(
        self,
        tmp_path: Path,
    ) -> None:
        records = tmp_path / 'records.jsonl'
        write_lines(records, {'id': 'a'})
        async with open_supervisor(tmp_path) as supervisor:
            source = command.watch(
                supervisor,
                _stream_spec(tmp_path, '0'),
                state=None,
            )
            async with contextlib.aclosing(source):
                first = await take_events(source)
                write_lines(records, {'id': 'a'}, {'id': 'b'})
                second = await take_events(source)

        assert summarize(first.events) == [('a', {'id': 'a'})]
        assert summarize(second.events) == [('b', {'id': 'b'})]
        starts = read_starts(tmp_path / 'starts.jsonl')
        assert starts[0] == (None, None)
        assert set(starts[1:]) == {('a', None)}

    async def test__moves_past_records_it_doesnt_report(
        self,
        tmp_path: Path,
        mocker: MockerFixture,
    ) -> None:
        mocker.patch.object(_stream, 'CHECKPOINT_INTERVAL', timedelta(0))
        write_lines(
            tmp_path / 'records.jsonl',
            {'id': 1, 'level': 'info'},
            {'id': 2, 'level': 'info'},
        )
        spec = _stream_spec(tmp_path, include=_create_include({'level': 'error'}))
        async with open_started(tmp_path, spec) as source:
            update = await anext(source)
            while update.state.cursor != '2':
                update = await anext(source)

        assert not update.events

    async def test__never_saves_past_a_held_record(
        self,
        tmp_path: Path,
    ) -> None:
        write_lines(tmp_path / 'records.jsonl', {'id': 1}, {'id': 2})
        spec = _stream_spec(tmp_path, delay=timedelta(seconds=0.1))
        start = command.CommandState(cursor='0')
        async with open_started(tmp_path, spec, state=start) as source:
            holding = await anext(source)
            update = await take_events(source)
            while update.state.cursor != '2':
                update = await take_events(source)

        assert holding.state.cursor == '0'
        assert holding.state.held_since is not None
        assert update.state.held_since is None

    async def test__reports_a_resumed_hold_past_due_once_its_records_are_read(
        self,
        tmp_path: Path,
    ) -> None:
        write_lines(tmp_path / 'records.jsonl', {'id': 1}, {'id': 2})
        spec = _stream_spec(tmp_path, delay=timedelta(hours=1))
        start = command.CommandState(
            cursor='1',
            held_since=datetime.now(timezone.utc) - timedelta(hours=2),
        )
        async with open_started(tmp_path, spec, state=start) as source:
            update = await anext(source)

        assert summarize(update.events) == [('2', {'id': 2})]
        assert update.state.cursor == '2'
        assert update.state.held_since is None

    async def test__reports_a_resumed_hold_at_its_saved_deadline(
        self,
        tmp_path: Path,
    ) -> None:
        write_lines(tmp_path / 'records.jsonl', {'id': 1}, {'id': 2})
        delay = timedelta(seconds=0.3)
        held_since = datetime.now(timezone.utc) - timedelta(seconds=0.1)
        spec = _stream_spec(tmp_path, delay=delay)
        start = command.CommandState(cursor='1', held_since=held_since)
        async with open_started(tmp_path, spec, state=start) as source:
            update = await anext(source)

        assert summarize(update.events) == [('2', {'id': 2})]
        assert update.state.held_since is None
        assert datetime.now(timezone.utc) >= held_since + delay

    async def test__skips_lines_it_cant_read(
        self,
        tmp_path: Path,
        caplog: pytest.LogCaptureFixture,
    ) -> None:
        write_lines(
            tmp_path / 'records.jsonl',
            '{"id": 1, "padding": "' + 'x' * 100 + '"}\n',
            '{"no_id": 2}\n',
            {'id': 3},
        )
        spec = _stream_spec(tmp_path, max_line=50)
        async with open_supervisor(tmp_path) as supervisor:
            source = command.watch(supervisor, spec, state=None)
            async with contextlib.aclosing(source):
                update = await take_events(source)

        assert summarize(update.events) == [('3', {'id': 3})]
        assert 'bytes, more than 50' in caplog.text
        assert 'skipped a line: no id at id' in caplog.text

    async def test__raises_for_a_missing_command(self, tmp_path: Path) -> None:
        spec = create_spec([str(tmp_path / 'missing')], mode='stream')
        async with open_started(tmp_path, spec) as source:
            with pytest.raises(FileNotFoundError):
                await anext(source)


class Test_watch__stream_failures:
    async def test__reports_down_on_the_third_quick_failure(
        self,
        tmp_path: Path,
    ) -> None:
        write_lines(tmp_path / 'records.jsonl')
        downs = Downs()
        async with open_started(
            tmp_path, _stream_spec(tmp_path, '3'), downs=downs
        ) as source:
            await pull_until_down(source, downs, 1)

        assert downs.reported == [('test', 'exit status 3')]
        assert len(read_starts(tmp_path / 'starts.jsonl')) == 3

    async def test__counts_no_failure_for_a_start_that_stayed_up(
        self,
        tmp_path: Path,
        mocker: MockerFixture,
    ) -> None:
        mocker.patch.object(_stream, 'UP_FOR', timedelta(0))
        write_lines(tmp_path / 'records.jsonl')
        downs = Downs()
        async with open_started(
            tmp_path, _stream_spec(tmp_path, '3'), downs=downs
        ) as source:
            pulling = asyncio.ensure_future(anext(source))
            while len(read_starts(tmp_path / 'starts.jsonl')) < 5:
                await asyncio.sleep(0.01)
            pulling.cancel()
            with contextlib.suppress(asyncio.CancelledError):
                await pulling

        assert not downs.reported


class Test_watch__stream_once:
    async def test__reads_until_its_command_exits(self, tmp_path: Path) -> None:
        write_lines(tmp_path / 'records.jsonl', {'id': 1}, {'id': 2})
        start = command.CommandState(cursor='1')
        async with open_supervisor(tmp_path) as supervisor:
            source = command.watch(
                supervisor,
                _stream_spec(tmp_path),
                state=start,
                once=True,
            )
            updates = [update async for update in source]

        assert [event.id for update in updates for event in update.events] == ['2']
        assert read_starts(tmp_path / 'starts.jsonl') == [('1', '1')]

    async def test__raises_for_a_non_zero_exit(self, tmp_path: Path) -> None:
        spec = create_spec(['sh', '-c', 'echo broke >&2; exit 2'], mode='stream')
        async with open_started(tmp_path, spec, once=True) as source:
            with pytest.raises(
                command.CommandFailedError,
                match='^exit status 2: broke$',
            ):
                await anext(source)


def test_Backoff__doubles_until_a_start_stays_up(mocker: MockerFixture) -> None:
    mocker.patch.object(_stream, 'FIRST_BACKOFF', timedelta(seconds=1))
    backoff = _stream._Backoff()
    up_for = _stream.UP_FOR.total_seconds()

    assert [backoff.take(0) for _ in range(8)] == [1, 2, 4, 8, 16, 32, 60, 60]
    assert backoff.take(up_for) == 1
    assert backoff.take(up_for - 1) == 2
