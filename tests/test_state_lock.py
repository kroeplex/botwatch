"""The state file's lock: RFC 0022."""

import contextlib
import os
import pytest
import signal
import socket
import subprocess
import sys
import threading
from ._cli_helpers import fail
from botwatch import _cli
from botwatch import _state
from datetime import timedelta
from pathlib import Path
from pytest_mock import MockerFixture


@pytest.fixture(autouse=True)
def _quick(mocker: MockerFixture) -> None:
    mocker.patch.object(_state, 'LOCK_WAIT', timedelta(seconds=0.2))


def _name(pid: int | str) -> str:
    """What a holder on this host writes in the sidecar."""
    return f'{socket.gethostname()} {pid}\n'


def test_lock__writes_its_pid_and_clears_it(tmp_path: Path) -> None:
    path = tmp_path / 'state.yaml'
    sidecar = tmp_path / 'state.yaml.lock'

    with _state.lock(path):
        written = sidecar.read_text()

    assert written == _name(os.getpid())
    assert sidecar.read_text() == ''  # cleared on release
    assert sidecar.exists()  # and never removed
    with _state.lock(path):  # and free again
        pass


@pytest.mark.parametrize(
    'holder',
    [
        '',
        'junk',
        _name('junk'),
        _name(0),
        _name(-1),
        _name(os.getpid()),
        f'{os.getpid() + 1}',
        f'another-host.example {os.getpid() + 1}',
    ],
    ids=[
        'empty',
        'junk',
        'junk_pid',
        'zero',
        'negative',
        'own',
        'no_host',
        'other_host',
    ],
)
def test_lock__signals_no_one_for_a_pid_it_ignores(
    holder: str,
    tmp_path: Path,
    mocker: MockerFixture,
) -> None:
    path = tmp_path / 'state.yaml'
    kill = mocker.patch.object(os, 'kill')

    with _state.lock(path):
        (tmp_path / 'state.yaml.lock').write_text(holder)
        with pytest.raises(_state.LockError, match='still holds'):
            with _state.lock(path):
                pass
        kept = (tmp_path / 'state.yaml.lock').read_text()

    kill.assert_not_called()
    assert kept == holder  # a run that didn't get the lock leaves it alone


def test_lock_for_peek__writes_its_pid_and_a_mark_and_clears_them(
    tmp_path: Path,
) -> None:
    path = tmp_path / 'state.yaml'
    sidecar = tmp_path / 'state.yaml.lock'

    with _state.lock_for_peek(path):
        written = sidecar.read_text()

    assert written == f'{_name(os.getpid())}peek\n'
    assert sidecar.read_text() == ''
    with _state.lock(path):  # and free again
        pass


@pytest.mark.parametrize('mark', ['', 'peek\n'], ids=['run', 'peek'])
def test_lock__signals_the_holder(mark: str, tmp_path: Path) -> None:
    path = tmp_path / 'state.yaml'
    with subprocess.Popen(
        [sys.executable, '-c', 'import time; time.sleep(30)']
    ) as holder:
        try:
            with _state.lock(path):
                # This process holds the lock, but another wrote its PID.
                (tmp_path / 'state.yaml.lock').write_text(
                    _name(holder.pid) + mark,
                )
                with pytest.raises(_state.LockError):
                    with _state.lock(path):
                        pass
            status = holder.wait(timeout=10)
        finally:
            with contextlib.suppress(ProcessLookupError):
                holder.kill()

    assert status == -signal.SIGTERM


@pytest.mark.parametrize('mark', ['peek\n', ''], ids=['peek', 'run'])
def test_lock__signals_a_peek_that_takes_the_lock_meanwhile(
    mark: str,
    tmp_path: Path,
    mocker: MockerFixture,
) -> None:
    mocker.patch.object(_state, 'LOCK_WAIT', timedelta(seconds=1))
    path = tmp_path / 'state.yaml'
    sidecar = tmp_path / 'state.yaml.lock'
    command = [sys.executable, '-c', 'import time; time.sleep(30)']
    with subprocess.Popen(command) as first, subprocess.Popen(command) as second:
        try:
            with _state.lock(path):
                sidecar.write_text(_name(first.pid))
                # As if a peek, or a newer run, took the lock as the first
                # holder released it.
                taken = threading.Timer(
                    0.2,
                    sidecar.write_text,
                    [f'{_name(second.pid)}{mark}'],
                )
                taken.start()
                with pytest.raises(_state.LockError):
                    with _state.lock(path):
                        pass
                taken.join()
            first_status = first.wait(timeout=10)
            second_status = second.wait(timeout=10) if mark else second.poll()
        finally:
            for holder in [first, second]:
                with contextlib.suppress(ProcessLookupError):
                    holder.kill()

    assert first_status == -signal.SIGTERM
    # A newer run that took the lock keeps it: the newest run wins.
    assert second_status == (-signal.SIGTERM if mark else None)


def test_lock__signals_a_holder_that_writes_its_pid_late(tmp_path: Path) -> None:
    path = tmp_path / 'state.yaml'
    sidecar = tmp_path / 'state.yaml.lock'
    with subprocess.Popen(
        [sys.executable, '-c', 'import time; time.sleep(30)']
    ) as holder:
        try:
            with _state.lock(path):
                sidecar.write_text('')  # as if just locked, and not yet written
                late = threading.Timer(0.05, sidecar.write_text, [_name(holder.pid)])
                late.start()
                with pytest.raises(_state.LockError):
                    with _state.lock(path):
                        pass
                late.join()
            status = holder.wait(timeout=10)
        finally:
            with contextlib.suppress(ProcessLookupError):
                holder.kill()

    assert status == -signal.SIGTERM


def test_main__run__fails_when_the_lock_stays_held(
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
    mocker: MockerFixture,
) -> None:
    config = tmp_path / 'watch.yaml'
    config.write_text('sources: []\n')
    state = tmp_path / 'state.yaml'
    watch = mocker.patch.object(_cli, '_watch')

    with _state.lock(state):
        err = fail(capsys, '--config', config, '--state', state)

    assert 'cannot lock the state file' in err
    watch.assert_not_called()


def test_main__run__takes_no_lock_without_a_state_file(
    tmp_path: Path,
    mocker: MockerFixture,
) -> None:
    config = tmp_path / 'watch.yaml'
    config.write_text('sources: []\n')
    watch = mocker.patch.object(_cli, '_watch', return_value=None)

    _cli.main(['--config', str(config)])

    watch.assert_called_once()
    assert not list(tmp_path.glob('*.lock'))
