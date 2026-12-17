"""The process supervisor that owns a run's commands: RFC 0025."""

# pylint: disable=protected-access

import asyncio
import os
import pytest
import signal
import sys
import time
from ._command_helpers import IGNORE_SIGTERM
from ._command_helpers import PYTHON
from ._command_helpers import open_supervisor
from botwatch import command
from botwatch.command import _lines
from botwatch.command import _supervisor
from datetime import timedelta
from pathlib import Path
from pytest_mock import MockerFixture

_GRACE = timedelta(seconds=0.2)

_FORK_AND_WAIT = '''
import os, subprocess, sys, time
child = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(600)'])
open(sys.argv[1], 'w').write(str(child.pid))
time.sleep(600)
'''
"""Starts a child in its process group, writing the child's pid to the file
``argv[1]``, and waits."""


_FORK_AND_EXIT = '''
import subprocess, sys
child = subprocess.Popen(
    [sys.executable, '-c', 'import time; time.sleep(600)'],
    stdout=subprocess.DEVNULL,
    stderr=subprocess.DEVNULL,
)
open(sys.argv[1], 'w').write(str(child.pid))
'''
"""Leaves a child in its process group, writing the child's pid to the file
``argv[1]``, and exits."""

_ESCAPE_AND_IGNORE_SIGTERM = '''
import signal, subprocess, sys, time
signal.signal(signal.SIGTERM, signal.SIG_IGN)
child = subprocess.Popen(
    [sys.executable, '-c', 'import time; time.sleep(600)'],
    start_new_session=True,
)
open(sys.argv[1], 'w').write(str(child.pid))
while True:
    time.sleep(60)
'''
"""Starts a child in a session of its own, holding its stderr open, writing
the child's pid to the file ``argv[1]``, and waits, ignoring SIGTERM."""


@pytest.fixture(autouse=True)
def _short_grace(mocker: MockerFixture) -> None:
    mocker.patch.object(_supervisor, 'GRACE', _GRACE)


async def _wait_for_file(path: Path) -> str:
    while not path.exists() or not path.read_text():
        await asyncio.sleep(0.01)
    return path.read_text()


def _is_alive(pid: int) -> bool:
    """Whether the process ``pid`` is running: neither gone nor a zombie."""
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        is_alive = False
    else:
        stat = Path(f'/proc/{pid}/stat')
        try:
            # The state follows the command, in parentheses.
            is_alive = (
                stat.read_text(encoding='ascii').rpartition(')')[2].split()[0] != 'Z'
            )
        except FileNotFoundError, ProcessLookupError:
            # Gone since, or, without /proc, as on macOS, alive.
            is_alive = not Path('/proc').is_dir()
    return is_alive


async def _wait_until_gone(pid: int) -> None:
    """Waits for a process that isn't botwatch's child, so isn't reaped by
    it, to be gone: init reaps it."""
    while _is_alive(pid):
        await asyncio.sleep(0.01)


class Test_LineSplitter:
    def test_feed__holds_a_line_until_its_newline(self) -> None:
        splitter = _lines.LineSplitter(max_line=10)

        assert not splitter.feed(b'ab')
        assert splitter.feed(b'c\nd\n\ne') == [b'abc', b'd', b'']
        assert splitter.finish() == b'e'
        assert splitter.finish() is None

    def test_feed__marks_an_overlong_line(self) -> None:
        splitter = _lines.LineSplitter(max_line=3)

        assert splitter.feed(b'abc\nabcd') == [b'abc']
        assert splitter.feed(b'ef\nok\n') == [_lines.Overlong(6), b'ok']


class Test_Supervisor:
    async def test_spawn__runs_in_its_own_process_group(self, tmp_path: Path) -> None:
        async with open_supervisor(tmp_path) as supervisor:
            running = await supervisor.spawn(
                [PYTHON, '-c', 'import os; print(os.getpgid(0), os.getcwd())'],
                label='command:test',
                cwd=None,
                env=dict(os.environ),
            )
            output = await running.stdout.read()
            assert await supervisor.finish(running) == 0

        group, cwd = output.decode().split()
        assert int(group) == running.process.pid
        assert os.path.realpath(cwd) == os.path.realpath(tmp_path)
        assert int(group) != os.getpgid(0)

    async def test_spawn__reads_stdin_from_dev_null(self, tmp_path: Path) -> None:
        async with open_supervisor(tmp_path) as supervisor:
            running = await supervisor.spawn(
                [PYTHON, '-c', 'import sys; print(repr(sys.stdin.read()))'],
                label='command:test',
                cwd=None,
                env=dict(os.environ),
            )
            output = await running.stdout.read()
            await supervisor.finish(running)

        assert output == b"''\n"

    async def test_spawn__forwards_stderr_with_the_label(
        self,
        tmp_path: Path,
        capsys: pytest.CaptureFixture[str],
    ) -> None:
        script = 'import sys; sys.stderr.write("first\\n\\nlast")'
        async with open_supervisor(tmp_path) as supervisor:
            running = await supervisor.spawn(
                [PYTHON, '-c', script],
                label='command:test',
                cwd=None,
                env=dict(os.environ),
            )
            assert await supervisor.finish(running) == 0

        assert capsys.readouterr().err.splitlines() == [
            'command:test: first',
            'command:test: ',
            'command:test: last',
        ]
        assert running.last_error == 'last'

    async def test_spawn__raises_for_a_missing_command(self, tmp_path: Path) -> None:
        async with open_supervisor(tmp_path) as supervisor:
            with pytest.raises(FileNotFoundError):
                await supervisor.spawn(
                    [str(tmp_path / 'missing')],
                    label='command:test',
                    cwd=None,
                    env=dict(os.environ),
                )

    async def test_spawn__refuses_once_closing(self, tmp_path: Path) -> None:
        async with open_supervisor(tmp_path) as supervisor:
            pass

        with pytest.raises(command.SupervisorClosedError):
            await supervisor.spawn(
                ['true'],
                label='command:test',
                cwd=None,
                env=dict(os.environ),
            )

    async def test_stop__kills_a_group_that_ignores_sigterm(
        self,
        tmp_path: Path,
    ) -> None:
        ready = tmp_path / 'ready'
        async with open_supervisor(tmp_path) as supervisor:
            running = await supervisor.spawn(
                [PYTHON, '-c', IGNORE_SIGTERM, str(ready)],
                label='command:test',
                cwd=None,
                env=dict(os.environ),
            )
            await _wait_for_file(ready)
            started = time.monotonic()

            await supervisor.stop(running)

            assert time.monotonic() - started >= _GRACE.total_seconds()
            assert running.process.returncode == -signal.SIGKILL
            assert not supervisor._running

    async def test_aclose__stops_every_group_and_what_each_started(
        self,
        tmp_path: Path,
        mocker: MockerFixture,
    ) -> None:
        grace = timedelta(minutes=1)
        mocker.patch.object(_supervisor, 'GRACE', grace)
        children: list[int] = []
        runnings: list[_supervisor.Running] = []
        async with open_supervisor(tmp_path) as supervisor:
            for number in range(3):
                ready = tmp_path / f'child-{number}'
                runnings.append(
                    await supervisor.spawn(
                        [PYTHON, '-c', _FORK_AND_WAIT, str(ready)],
                        label='command:test',
                        cwd=None,
                        env=dict(os.environ),
                    ),
                )
                children.append(int(await _wait_for_file(ready)))
            started = time.monotonic()

        # Every group was sent SIGTERM at once, so none waited out a grace.
        assert time.monotonic() - started < grace.total_seconds()
        assert [running.process.returncode for running in runnings] == [
            -signal.SIGTERM,
        ] * 3
        for child in children:
            await _wait_until_gone(child)

    @pytest.mark.timeout(10)
    async def test_aclose__kills_after_one_grace(
        self,
        tmp_path: Path,
        mocker: MockerFixture,
    ) -> None:
        grace = timedelta(seconds=1)
        mocker.patch.object(_supervisor, 'GRACE', grace)
        runnings: list[_supervisor.Running] = []
        async with open_supervisor(tmp_path) as supervisor:
            for number in range(3):
                ready = tmp_path / f'ready-{number}'
                runnings.append(
                    await supervisor.spawn(
                        [PYTHON, '-c', IGNORE_SIGTERM, str(ready)],
                        label='command:test',
                        cwd=None,
                        env=dict(os.environ),
                    ),
                )
                await _wait_for_file(ready)
            started = time.monotonic()

        # One grace for all three, not one each.
        elapsed = time.monotonic() - started
        assert grace.total_seconds() <= elapsed < grace.total_seconds() * 3
        assert [running.process.returncode for running in runnings] == [
            -signal.SIGKILL,
        ] * 3

    async def test_release__sends_sigterm_without_waiting(
        self,
        tmp_path: Path,
    ) -> None:
        async with open_supervisor(tmp_path) as supervisor:
            running = await supervisor.spawn(
                ['sleep', '60'],
                label='command:test',
                cwd=None,
                env=dict(os.environ),
            )

            supervisor.release(running)

            assert await running.process.wait() == -signal.SIGTERM

    async def test_finish__kills_what_a_command_left_in_its_group(
        self,
        tmp_path: Path,
    ) -> None:
        ready = tmp_path / 'ready'
        async with open_supervisor(tmp_path) as supervisor:
            running = await supervisor.spawn(
                [PYTHON, '-c', _FORK_AND_EXIT, str(ready)],
                label='command:test',
                cwd=None,
                env=dict(os.environ),
            )
            assert await supervisor.finish(running) == 0
            child = int(ready.read_text())

            await _wait_until_gone(child)

    @pytest.mark.timeout(10)
    async def test_aclose__waits_for_stderr_only_within_its_grace(
        self,
        tmp_path: Path,
        mocker: MockerFixture,
    ) -> None:
        grace = timedelta(seconds=1)
        mocker.patch.object(_supervisor, 'GRACE', grace)
        ready = tmp_path / 'ready'
        async with open_supervisor(tmp_path) as supervisor:
            await supervisor.spawn(
                [PYTHON, '-c', _ESCAPE_AND_IGNORE_SIGTERM, str(ready)],
                label='command:test',
                cwd=None,
                env=dict(os.environ),
            )
            escaped = int(await _wait_for_file(ready))
            started = time.monotonic()
        elapsed = time.monotonic() - started
        os.kill(escaped, signal.SIGKILL)

        assert grace.total_seconds() <= elapsed < grace.total_seconds() * 1.5

    @pytest.mark.skipif(sys.platform != 'linux', reason='a Linux parent-death signal')
    async def test_spawn__ends_a_command_when_botwatch_dies(
        self,
        tmp_path: Path,
    ) -> None:
        """A botwatch killed with SIGKILL can't stop its commands, so each gets
        SIGTERM from the kernel as botwatch goes."""
        ready = tmp_path / 'ready'
        script = f'''
import asyncio, os, sys
from botwatch import command

async def main():
    supervisor = command.Supervisor(cwd=os.getcwd())
    running = await supervisor.spawn(
        ['sleep', '600'], label='command:test', cwd=None, env=dict(os.environ),
    )
    open({str(ready)!r}, 'w').write(str(running.process.pid))
    await asyncio.sleep(600)

asyncio.run(main())
'''
        botwatch_process = await asyncio.create_subprocess_exec(PYTHON, '-c', script)
        pid = int(await _wait_for_file(ready))

        botwatch_process.kill()
        await botwatch_process.wait()

        await _wait_until_gone(pid)
