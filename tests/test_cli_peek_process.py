"""``botwatch peek`` and ``botwatch run`` as processes of their own, for what
only real signals and real locks show: Enhancement 0023."""

import contextlib
import pytest
import signal
import subprocess
import sys
import time
from ._process_helpers import QUIET_DRIVER
from ._process_helpers import ROOT
from ._process_helpers import TIMEOUT
from ._process_helpers import is_untouched
from ._process_helpers import save_full_buffer
from botwatch import _config
from botwatch import _state
from botwatch import slack
from collections.abc import Iterator
from pathlib import Path

_LOOK = '''
import os
import sys
from pathlib import Path
from unittest import mock
from tests import _peek_helpers
from botwatch import _cli
from botwatch import slack

client = _peek_helpers.create_hanging_slack(Path(os.environ['LOOKING']))
with mock.patch.object(slack, 'SlackClient', return_value=client):
    _cli.main([*sys.argv[1:], '--timeout', '1m'])
'''
"""Runs ``botwatch`` with its arguments on a Slack conversation that never
answers, creating the file ``$LOOKING`` names once it's asked, and a peek's
timeout of a minute, so that a peek is still looking whenever the test
acts."""


def _start(
    driver: str,
    *arguments: str | Path,
    looking: Path | None = None,
) -> subprocess.Popen[str]:
    return subprocess.Popen(
        [sys.executable, '-c', driver, *(str(argument) for argument in arguments)],
        cwd=ROOT,
        env={
            'SLACK_TOKEN': 'xoxb-test',
            'PATH': '',
            **({'LOOKING': str(looking)} if looking is not None else {}),
        },
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )


@contextlib.contextmanager
def _started(
    driver: str,
    *arguments: str | Path,
    looking: Path | None = None,
) -> Iterator[subprocess.Popen[str]]:
    """A process, killed on the way out if it's still going."""
    with _start(driver, *arguments, looking=looking) as process:
        try:
            yield process
        finally:
            if process.poll() is None:
                process.kill()


def _write_config(tmp_path: Path, quiet_timeout: str) -> Path:
    path = tmp_path / f'watch-{quiet_timeout}.yaml'
    path.write_text(
        f'quiet_timeout: {quiet_timeout}\n'
        'sources: [{type: slack, conversation: C0123456789}]\n',
    )
    return path


def _save_state(tmp_path: Path) -> Path:
    path = tmp_path / 'state.yaml'
    _state.StateFile(
        sources={
            _config.SourceKey('slack:C0123456789'): slack.SlackState(
                after='1785600000.000000',
            ),
        },
    ).save(path)
    return path


def _wait_for(path: Path) -> None:
    deadline = time.monotonic() + TIMEOUT
    while time.monotonic() < deadline and not path.exists():
        time.sleep(0.05)
    assert path.exists()


def _wait_for_holder(sidecar: Path, pid: int, *, is_peek: bool) -> None:
    """Waits until the sidecar names the process ``pid``, as a peek or a
    run."""
    deadline = time.monotonic() + TIMEOUT
    expected = [str(pid), 'peek'] if is_peek else [str(pid)]
    while time.monotonic() < deadline and (
        not sidecar.exists() or sidecar.read_text().split()[1:] != expected
    ):
        time.sleep(0.05)
    assert sidecar.read_text().split()[1:] == expected


@pytest.mark.timeout(TIMEOUT * 2)
def test_peek__exits_3_without_disturbing_a_run(tmp_path: Path) -> None:
    state = _save_state(tmp_path)
    sidecar = tmp_path / 'state.yaml.lock'
    with _started(
        QUIET_DRIVER,
        '--config',
        _write_config(tmp_path, '1h'),
        '--state',
        state,
    ) as running:
        _wait_for_holder(sidecar, running.pid, is_peek=False)
        with _started(
            _LOOK,
            'peek',
            '--config',
            _write_config(tmp_path, '1s'),
            '--state',
            state,
            looking=tmp_path / 'looking',
        ) as peeking:
            peek_out, peek_errors = peeking.communicate(timeout=TIMEOUT)
        is_running = running.poll() is None
        held = sidecar.read_text()
        running.send_signal(signal.SIGTERM)
        _, run_errors = running.communicate(timeout=TIMEOUT)

    assert peeking.returncode == 3, peek_errors
    assert peek_out == ''
    assert not (tmp_path / 'looking').exists()
    assert is_running
    assert held.split()[1:] == [str(running.pid)]
    assert running.returncode == 128 + signal.SIGTERM, run_errors


@pytest.mark.timeout(TIMEOUT * 2)
def test_peek__exits_3_when_a_run_takes_over(tmp_path: Path) -> None:
    state = _save_state(tmp_path)
    sidecar = tmp_path / 'state.yaml.lock'
    before = state.read_bytes()
    looking = tmp_path / 'looking'
    with _started(
        _LOOK,
        'peek',
        '--config',
        _write_config(tmp_path, '1s'),
        '--state',
        state,
        looking=looking,
    ) as peeking:
        _wait_for(looking)
        _wait_for_holder(sidecar, peeking.pid, is_peek=True)
        peeked = state.read_bytes()
        with _started(
            QUIET_DRIVER,
            '--config',
            _write_config(tmp_path, '300ms'),
            '--state',
            state,
        ) as running:
            peek_out, peek_errors = peeking.communicate(timeout=TIMEOUT)
            run_out, run_errors = running.communicate(timeout=TIMEOUT)

    assert peeking.returncode == 3, peek_errors
    assert peek_out == ''
    assert peeked == before  # the peek never saved it
    assert running.returncode == 0, run_errors
    assert run_out == ''
    assert sidecar.read_text() == ''


@pytest.mark.timeout(TIMEOUT * 2)
def test_peek__exits_2_while_another_peek_looks(tmp_path: Path) -> None:
    state = _save_state(tmp_path)
    sidecar = tmp_path / 'state.yaml.lock'
    config = _write_config(tmp_path, '1s')
    looking = tmp_path / 'looking'
    with _started(
        _LOOK,
        'peek',
        '--config',
        config,
        '--state',
        state,
        looking=looking,
    ) as first:
        _wait_for(looking)
        _wait_for_holder(sidecar, first.pid, is_peek=True)
        with _started(
            _LOOK,
            'peek',
            '--config',
            config,
            '--state',
            state,
            looking=tmp_path / 'second-looking',
        ) as second:
            second_out, second_errors = second.communicate(timeout=TIMEOUT)
        is_looking = first.poll() is None
        first.send_signal(signal.SIGTERM)
        first_out, first_errors = first.communicate(timeout=TIMEOUT)

    assert second.returncode == 2, second_errors
    assert 'a peek holds' in second_errors
    assert not (tmp_path / 'second-looking').exists()
    assert second_out == ''
    assert is_looking
    assert first.returncode == 3, first_errors
    assert first_out == ''
    assert sidecar.read_text() == ''


@pytest.mark.timeout(TIMEOUT * 2)
def test_peek__exits_130_on_sigint(tmp_path: Path) -> None:
    state = _save_state(tmp_path)
    sidecar = tmp_path / 'state.yaml.lock'
    looking = tmp_path / 'looking'
    with _started(
        _LOOK,
        'peek',
        '--config',
        _write_config(tmp_path, '1s'),
        '--state',
        state,
        looking=looking,
    ) as peeking:
        _wait_for(looking)
        peeking.send_signal(signal.SIGINT)
        out, errors = peeking.communicate(timeout=TIMEOUT)

    assert peeking.returncode == 128 + signal.SIGINT, errors
    assert out == ''
    assert 'Traceback' not in errors
    assert sidecar.read_text() == ''


@pytest.mark.timeout(TIMEOUT * 2)
def test_peek__exits_3_on_sigterm_while_stdout_is_full(tmp_path: Path) -> None:
    state = tmp_path / 'state.yaml'
    save_full_buffer(state)
    sidecar = tmp_path / 'state.yaml.lock'
    with _started(
        QUIET_DRIVER,
        'peek',
        '--config',
        _write_config(tmp_path, '1s'),
        '--state',
        state,
    ) as peeking:
        assert peeking.stdout is not None
        first = peeking.stdout.readline()  # then nobody reads stdout
        peeking.send_signal(signal.SIGTERM)
        status = peeking.wait(timeout=TIMEOUT)
        assert peeking.stderr is not None
        errors = peeking.stderr.read()

    assert first.startswith('{"seq":1,"replay":true,"wake":true,')
    assert status == 3, errors
    assert sidecar.read_text() == ''
    assert is_untouched(state)
