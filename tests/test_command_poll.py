"""A command source in poll mode: RFC 0025."""

# pylint: disable=protected-access

import asyncio
import contextlib
import json
import pytest
from ._command_helpers import PYTHON
from ._command_helpers import Downs
from ._command_helpers import create_spec
from ._command_helpers import open_started
from ._command_helpers import open_supervisor
from ._command_helpers import pull_until_down
from ._command_helpers import summarize
from ._command_helpers import take_events
from botwatch import _config
from botwatch import _include
from botwatch import command
from botwatch.command import _supervisor
from datetime import datetime
from datetime import timedelta
from datetime import timezone
from pathlib import Path
from pytest_mock import MockerFixture

_CAT = ['cat', 'output']
"""Prints the file ``output``, in the supervisor's directory."""


def _create_include(*rules: dict[str, str]) -> tuple[_include.IncludeRule, ...]:
    return _config.CommandSourceConfig.model_validate(
        {
            'type': 'command',
            'name': 'test',
            'format': 'json',
            'argv': ['true'],
            'include': rules,
        },
    ).include


@pytest.fixture(autouse=True)
def _short_grace(mocker: MockerFixture) -> None:
    mocker.patch.object(_supervisor, 'GRACE', timedelta(seconds=0.1))


class Test_watch__text:
    async def test__baselines_silently_then_reports_a_change(
        self,
        tmp_path: Path,
    ) -> None:
        output = tmp_path / 'output'
        output.write_text('read\n')
        async with open_supervisor(tmp_path) as supervisor:
            source = command.watch(supervisor, create_spec(_CAT), state=None)
            async with contextlib.aclosing(source):
                opening = await anext(source)
                baseline = await anext(source)
                output.write_text('write\n\n')
                update = await take_events(source)

        assert not opening.events and opening.state.output is None
        assert not baseline.events
        assert baseline.state.output == command.compute_output_digest('read')
        assert summarize(update.events) == [('changed:1', 'write')]
        assert update.state.output == command.compute_output_digest('write')
        assert update.state.changes == 1

    async def test__reports_the_first_poll_after_an_empty_start(
        self,
        tmp_path: Path,
    ) -> None:
        (tmp_path / 'output').write_text('read')
        start = _config.CommandSourceConfig(
            type='command',
            name='test',
            argv=('true',),
            start_after='',
        ).start_state
        async with open_supervisor(tmp_path) as supervisor:
            source = command.watch(supervisor, create_spec(_CAT), state=start)
            async with contextlib.aclosing(source):
                update = await take_events(source)

        assert summarize(update.events) == [('changed:1', 'read')]

    async def test__reports_nothing_for_the_output_it_started_after(
        self,
        tmp_path: Path,
    ) -> None:
        output = tmp_path / 'output'
        output.write_text('read\n')
        start = command.CommandState(output=command.compute_output_digest('read'))
        async with open_started(tmp_path, create_spec(_CAT), state=start) as source:
            output.write_text('write')
            update = await take_events(source)

        assert summarize(update.events) == [('changed:1', 'write')]

    async def test__starts_afresh_keeping_changes_when_the_command_changes(
        self,
        tmp_path: Path,
    ) -> None:
        (tmp_path / 'output').write_text('write')
        saved = command.CommandState(
            command='0' * 16,
            output=command.compute_output_digest('read'),
            changes=4,
        )
        async with open_supervisor(tmp_path) as supervisor:
            source = command.watch(supervisor, create_spec(_CAT), state=saved)
            async with contextlib.aclosing(source):
                opening = await anext(source)
                baseline = await anext(source)

        assert opening.state == command.CommandState(
            command=create_spec(_CAT).compute_digest(str(tmp_path)),
            changes=4,
        )
        assert not baseline.events
        assert baseline.state.changes == 4

    async def test__resumes_a_state_its_command_saved(self, tmp_path: Path) -> None:
        (tmp_path / 'output').write_text('write')
        saved = command.CommandState(
            command=create_spec(_CAT).compute_digest(str(tmp_path)),
            output=command.compute_output_digest('read'),
            changes=4,
        )
        async with open_supervisor(tmp_path) as supervisor:
            source = command.watch(supervisor, create_spec(_CAT), state=saved)
            async with contextlib.aclosing(source):
                assert (await anext(source)).state == saved
                update = await take_events(source)

        assert summarize(update.events) == [('changed:5', 'write')]

    async def test__decodes_with_replacement(self, tmp_path: Path) -> None:
        (tmp_path / 'output').write_bytes(b'caf\xc3\xa9 \xff\n')
        start = command.CommandState(output=command.compute_output_digest(''))
        async with open_supervisor(tmp_path) as supervisor:
            source = command.watch(supervisor, create_spec(_CAT), state=start)
            async with contextlib.aclosing(source):
                update = await take_events(source)

        assert summarize(update.events) == [('changed:1', 'café �')]

    async def test__holds_a_change_until_its_delay(self, tmp_path: Path) -> None:
        output = tmp_path / 'output'
        output.write_text('read')
        delay = timedelta(seconds=0.2)
        spec = create_spec(_CAT, delay=delay)
        start = command.CommandState(output=command.compute_output_digest(''))
        async with open_started(tmp_path, spec, state=start) as source:
            holding = await anext(source)
            output.write_text('write')
            update = await anext(source)

        assert not holding.events
        assert holding.state.held_since is not None
        assert holding.state.output == start.output
        # The poll due when the hold ends is the one reported.
        assert summarize(update.events) == [('changed:1', 'write')]
        assert update.state.held_since is None
        assert datetime.now(timezone.utc) >= holding.state.held_since + delay

    async def test__drops_a_hold_whose_change_was_undone(
        self,
        tmp_path: Path,
    ) -> None:
        output = tmp_path / 'output'
        output.write_text('read')
        start = command.CommandState(output=command.compute_output_digest('read'))
        spec = create_spec(_CAT, delay=timedelta(seconds=0.2))
        async with open_started(tmp_path, spec, state=start) as source:
            output.write_text('write')
            holding = await anext(source)
            output.write_text('read')
            update = await anext(source)

        assert holding.state.held_since is not None
        assert not update.events
        assert update.state == start.model_copy(
            update={'command': update.state.command},
        )


class Test_watch__json:
    async def test__reports_each_new_included_id(self, tmp_path: Path) -> None:
        output = tmp_path / 'output'
        output.write_text('{"id": 1, "state": "queued"}\n')
        spec = create_spec(
            _CAT,
            format='json',
            include=_create_include({'state': 'queued|done'}),
            fields=('id',),
        )
        async with open_started(tmp_path, spec) as source:
            baseline = await anext(source)
            output.write_text(
                '\n'.join(
                    [
                        '{"id": 1, "state": "queued"}',
                        '{"id": "2", "state": "running"}',
                        '',
                        '{"id": "3", "state": "done"}',
                        '{"id": "3", "state": "queued"}',
                    ],
                ),
            )
            update = await take_events(source)

        assert baseline.state.ids == ('1',)
        assert summarize(update.events) == [('1:3', {'id': '3'})]
        assert update.state.ids == ('1', '3')

    async def test__reads_a_record_holding_a_unicode_line_separator(
        self,
        tmp_path: Path,
    ) -> None:
        (tmp_path / 'output').write_text(
            json.dumps({'id': 'a', 'title': 'one\u2028two'}, ensure_ascii=False)
            + '\r\n',
            encoding='utf-8',
        )
        spec = create_spec(_CAT, format='json')
        start = command.CommandState(ids=())
        async with open_started(tmp_path, spec, state=start) as source:
            update = await take_events(source)

        assert summarize(update.events) == [
            ('1:a', {'id': 'a', 'title': 'one\u2028two'}),
        ]

    async def test__gives_a_record_that_comes_back_a_new_id(
        self,
        tmp_path: Path,
    ) -> None:
        output = tmp_path / 'output'
        output.write_text('{"id": "a"}\n')
        spec = create_spec(_CAT, format='json')
        start = command.CommandState(ids=())
        async with open_supervisor(tmp_path) as supervisor:
            source = command.watch(supervisor, spec, state=start)
            async with contextlib.aclosing(source):
                first = await take_events(source)
                output.write_text('')
                gone = await anext(source)
                output.write_text('{"id": "a"}\n')
                back = await take_events(source)

        assert summarize(first.events) == [('1:a', {'id': 'a'})]
        assert not gone.events and gone.state.ids == ()
        assert summarize(back.events) == [('2:a', {'id': 'a'})]

    async def test__skips_a_line_it_cant_read(
        self,
        tmp_path: Path,
        caplog: pytest.LogCaptureFixture,
    ) -> None:
        (tmp_path / 'output').write_text(
            '\n'.join(
                [
                    '[1]',
                    'not json',
                    '{"id": true}',
                    '{"id": ""}',
                    '{"run": {"id": "a\\u0000b"}}',
                    '{"run": {"id": 7}}',
                ],
            ),
        )
        spec = create_spec(_CAT, format='json', id_field='run.id')
        async with open_supervisor(tmp_path) as supervisor:
            source = command.watch(
                supervisor,
                spec,
                state=command.CommandState(ids=()),
            )
            async with contextlib.aclosing(source):
                update = await take_events(source)

        assert summarize(update.events) == [('1:7', {'run': {'id': 7}})]
        assert caplog.text.count('command:test: skipped a line') == 5


class Test_watch__failures:
    async def test__reports_down_on_the_third_failure_and_recovers(
        self,
        tmp_path: Path,
    ) -> None:
        status = tmp_path / 'status'
        status.write_text('1')
        script = (
            'import sys; status = int(open("status").read());'
            ' print("ok"); sys.stderr.write(f"failed {status}\\n"); sys.exit(status)'
        )
        downs = Downs()
        async with open_started(
            tmp_path, create_spec([PYTHON, '-c', script]), downs=downs
        ) as source:
            pulling = asyncio.ensure_future(anext(source))
            await downs.wait_for(1)
            status.write_text('0')
            baseline = await pulling
            status.write_text('1')
            await pull_until_down(source, downs, 2)

        assert downs.reported == [
            ('test', 'exit status 1: failed 1'),
            ('test', 'exit status 1: failed 1'),
        ]
        assert not baseline.events

    async def test__stops_a_command_past_its_timeout(
        self,
        tmp_path: Path,
    ) -> None:
        downs = Downs()
        spec = create_spec(['sleep', '60'], timeout=timedelta(seconds=0.05))
        async with open_started(tmp_path, spec, downs=downs) as source:
            await pull_until_down(source, downs, 1)

        assert downs.reported == [('test', 'still running after 50ms')]

    async def test__fails_a_poll_that_prints_too_much(self, tmp_path: Path) -> None:
        (tmp_path / 'output').write_text('x' * 11)
        spec = create_spec(_CAT, max_output=10)
        async with open_started(tmp_path, spec, once=True) as source:
            with pytest.raises(
                command.CommandFailedError,
                match='printed more than 10 bytes',
            ):
                await anext(source)

    async def test__raises_for_a_missing_command(self, tmp_path: Path) -> None:
        spec = create_spec([str(tmp_path / 'missing')])
        async with open_started(tmp_path, spec) as source:
            with pytest.raises(FileNotFoundError):
                await anext(source)


class Test_watch__once:
    async def test__polls_once(self, tmp_path: Path) -> None:
        (tmp_path / 'output').write_text('write')
        start = command.CommandState(output=command.compute_output_digest('read'))
        async with open_supervisor(tmp_path) as supervisor:
            source = command.watch(
                supervisor, create_spec(_CAT), state=start, once=True
            )
            updates = [update async for update in source]

        assert [summarize(update.events) for update in updates] == [
            [],
            [('changed:1', 'write')],
        ]

    async def test__raises_for_a_failed_poll(self, tmp_path: Path) -> None:
        async with open_started(tmp_path, create_spec(['false']), once=True) as source:
            with pytest.raises(command.CommandFailedError, match='exit status 1'):
                await anext(source)


def test_CommandSpec__compute_digest__covers_what_reads_records() -> None:
    spec = create_spec(['gh', 'api'])
    digest = spec.compute_digest('/srv')

    assert len(digest) == 16
    assert digest == create_spec(['gh', 'api'], id_field='key').compute_digest('/srv')
    assert digest == create_spec(['gh', 'api'], env={'A': 'b'}).compute_digest('/srv')
    assert digest != spec.compute_digest('/srv/app')
    assert digest != create_spec(['gh', 'api', '-x']).compute_digest('/srv')
    assert digest != create_spec(['gh', 'api'], format='json').compute_digest('/srv')
    assert digest != create_spec(['gh', 'api'], mode='stream').compute_digest('/srv')


def test_build_environment__sets_only_botwatchs_own_variables(
    mocker: MockerFixture,
) -> None:
    mocker.patch.dict(
        'os.environ',
        {'HOME': '/home/caller', 'BOTWATCH_CURSOR': 'stale', 'BOTWATCH_ONCE': '1'},
        clear=True,
    )
    build = command._spec.build_environment

    assert build({'HOME': '/srv', 'BOTWATCH_ONCE': '1'}) == {'HOME': '/srv'}
    assert build({}, cursor='c1', once=True) == {
        'HOME': '/home/caller',
        'BOTWATCH_CURSOR': 'c1',
        'BOTWATCH_ONCE': '1',
    }


def test_CommandState__describe() -> None:
    assert command.CommandState().describe() == 'not yet started'
    assert (
        command.CommandState(output='0123456789abcdef', changes=1).describe()
        == 'knowing its output 0123456789ab, 1 change'
    )
    assert command.CommandState(ids=('a',)).describe() == 'knowing 1 id'
    assert command.CommandState(cursor='c' * 41).describe() == 'after ' + 'c' * 40 + '…'
