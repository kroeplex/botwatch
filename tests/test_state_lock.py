"""The state file's lock: RFC 0022."""

import contextlib
import os
import pytest
import signal
import subprocess
import sys
from ._cli_helpers import fail
from botwatch import _cli
from botwatch import _state
from datetime import timedelta
from pathlib import Path
from pytest_mock import MockerFixture


@pytest.fixture(autouse=True)
def _quick(mocker: MockerFixture) -> None:
    mocker.patch.object(_state, 'LOCK_WAIT', timedelta(seconds=0.2))


def test_lock__writes_its_pid_and_leaves_the_sidecar(tmp_path: Path) -> None:
    path = tmp_path / 'state.yaml'
    sidecar = tmp_path / 'state.yaml.lock'

    with _state.lock(path):
        written = sidecar.read_text()

    assert written == f'{os.getpid()}\n'
    assert sidecar.exists()  # never removed
    with _state.lock(path):  # and free again
        pass


@pytest.mark.parametrize('pid', ['', 'junk', '0', '-1', 'own'])
def test_lock__signals_no_one_for_a_pid_it_ignores(
    pid: str,
    tmp_path: Path,
    mocker: MockerFixture,
) -> None:
    path = tmp_path / 'state.yaml'
    kill = mocker.patch.object(os, 'kill')

    with _state.lock(path):
        (tmp_path / 'state.yaml.lock').write_text(
            str(os.getpid()) if pid == 'own' else pid,
        )
        with pytest.raises(_state.LockError, match='still holds'):
            with _state.lock(path):
                pass

    kill.assert_not_called()


def test_lock__signals_the_holder(tmp_path: Path) -> None:
    path = tmp_path / 'state.yaml'
    with subprocess.Popen(
        [sys.executable, '-c', 'import time; time.sleep(30)']
    ) as holder:
        try:
            with _state.lock(path):
                # This process holds the lock, but another wrote its PID.
                (tmp_path / 'state.yaml.lock').write_text(f'{holder.pid}\n')
                with pytest.raises(_state.LockError):
                    with _state.lock(path):
                        pass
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
