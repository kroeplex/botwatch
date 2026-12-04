"""The ``botwatch run`` command's delivery: ``--ack``, saving as it goes, and
signals."""

import asyncio
import json
import os
import pytest
import signal
import threading
from . import _fake_slack
from ._cli_helpers import fail
from ._run_helpers import create_posted
from botwatch import _cli
from botwatch import _config
from botwatch import _run
from botwatch import _state
from botwatch import slack
from pathlib import Path
from pytest_mock import MockerFixture
from typing import Any

_CONFIG = 'sources:\n  - type: slack\n    conversation: C0123456789\n'

_KEY = _config.SourceKey('slack:C0123456789')

_BUFFERED = _state.StateFile(
    sources={_KEY: slack.SlackState(after='1785600002.000000')},
    buffer=tuple(
        _state.Buffered(seq=seq, source=_KEY, event=create_posted(ts))
        for seq, ts in [(41, '1785600001.000000'), (43, '1785600002.000000')]
    ),
    next_seq=44,
)


@pytest.fixture(name='paths')
def _paths(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> tuple[Path, Path]:
    """A config, and a state file holding :data:`_BUFFERED`."""
    config_path = tmp_path / 'watch.yaml'
    config_path.write_text(_CONFIG)
    state_path = tmp_path / 'state.yaml'
    _BUFFERED.save(state_path)
    monkeypatch.setenv('SLACK_TOKEN', 'xoxb-test')
    return config_path, state_path


@pytest.mark.parametrize(
    ('seq', 'kept', 'warns'),
    [
        ('0', [41, 43], False),
        ('41', [43], False),
        ('42', [43], False),  # issued to a failure, say: nothing after it goes
        ('43', [], False),
        ('44', [41, 43], True),  # never issued
    ],
)
def test_main__acknowledges(
    seq: str,
    kept: list[int],
    warns: bool,
    *,
    paths: tuple[Path, Path],
    mocker: MockerFixture,
    capsys: pytest.CaptureFixture[str],
) -> None:
    config_path, state_path = paths
    watch = mocker.patch.object(_cli, '_watch', return_value=None)

    _cli.main(
        ['run', '--config', str(config_path), '--state', str(state_path), '--ack', seq],
    )

    state = watch.call_args.args[1]
    assert [entry.seq for entry in state.buffer] == kept
    assert ('was never issued' in capsys.readouterr().err) == warns


def test_main__acknowledges_nothing_on_a_new_state_file(
    tmp_path: Path,
    mocker: MockerFixture,
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
) -> None:
    config_path = tmp_path / 'watch.yaml'
    config_path.write_text(_CONFIG)
    monkeypatch.setenv('SLACK_TOKEN', 'xoxb-test')
    watch = mocker.patch.object(_cli, '_watch', return_value=None)

    _cli.main(
        [
            '--config',
            str(config_path),
            '--state',
            str(tmp_path / 's.yaml'),
            '--ack',
            '5',
        ],
    )

    assert watch.call_args.args[1] == _state.StateFile()
    assert 'was never issued' in capsys.readouterr().err


@pytest.mark.parametrize('seq', ['-1', 'last'])
def test_main__fails_on_a_bad_ack(
    seq: str,
    paths: tuple[Path, Path],
    capsys: pytest.CaptureFixture[str],
) -> None:
    config_path, state_path = paths

    err = fail(
        capsys,
        '--config',
        config_path,
        '--state',
        state_path,
        '--ack',
        seq,
    )

    assert f'not a seq such as 1785600200041: {seq}' in err


def test_main__fails_on_an_ack_without_a_state_file(
    paths: tuple[Path, Path],
    capsys: pytest.CaptureFixture[str],
) -> None:
    config_path, _ = paths

    err = fail(capsys, '--config', config_path, '--ack', '41')

    assert '--ack needs --state' in err


def test_main__refuses_a_state_file_another_run_saved(
    paths: tuple[Path, Path],
    mocker: MockerFixture,
    capsys: pytest.CaptureFixture[str],
) -> None:
    config_path, state_path = paths

    async def watch(*args: Any, save: _run.Save, **_kwargs: Any) -> None:
        other, state = _state.StateStore.open(state_path)
        await other.save(state.acknowledge(43))
        await save(args[1])

    mocker.patch.object(_cli, '_watch', side_effect=watch)

    err = fail(capsys, '--config', config_path, '--state', state_path)

    assert 'another run has saved' in err
    assert not _state.StateFile.load(state_path).buffer  # the other run's save


def test_main__fails_when_its_output_fails(
    paths: tuple[Path, Path],
    mocker: MockerFixture,
    capsys: pytest.CaptureFixture[str],
) -> None:
    config_path, state_path = paths
    mocker.patch.object(
        _cli,
        '_watch',
        side_effect=_run.OutputError('cannot write the output: gone'),
    )

    err = fail(capsys, '--config', config_path, '--state', state_path)

    assert 'cannot write the output' in err


def test_main__closes_the_run_on_sigterm(
    paths: tuple[Path, Path],
    mocker: MockerFixture,
) -> None:
    config_path, state_path = paths
    closed: list[bool] = []

    async def run_once(*_args: Any, **_kwargs: Any) -> None:
        try:
            await asyncio.sleep(5)
        finally:
            closed.append(True)

    mocker.patch.object(_run, 'run_once', side_effect=run_once)
    timer = threading.Timer(0.3, os.kill, [os.getpid(), signal.SIGTERM])
    timer.start()

    with pytest.raises(SystemExit) as exited:
        _cli.main(['--config', str(config_path), '--state', str(state_path)])
    timer.join()

    assert exited.value.code == 128 + signal.SIGTERM
    assert closed == [True]
    assert signal.getsignal(signal.SIGTERM) == signal.SIG_DFL


def test_main__replays_until_acknowledged(
    tmp_path: Path,
    mocker: MockerFixture,
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
) -> None:
    fake = _fake_slack.FakeSlack()
    fake.post('1785600001.000000')
    fake.post('1785600002.000000', text='news')
    clients = [fake.create_client() for _ in range(4)]
    mocker.patch.object(slack, 'SlackClient', side_effect=clients)
    config_path = tmp_path / 'watch.yaml'
    config_path.write_text(
        'quiet_timeout: 300ms\n'
        'linger: 0s\n'
        'sources: [{type: slack, conversation: C0123456789,'
        ' start_after: "1785600001.000000"}]\n',
    )
    state_path = tmp_path / 'state.yaml'
    monkeypatch.setenv('SLACK_TOKEN', 'xoxb-test')

    def run(*ack: str) -> list[tuple[int, bool, bool, str]]:
        _cli.main(
            ['--config', str(config_path), '--state', str(state_path), *ack],
        )
        return [
            (record['seq'], record['replay'], record['wake'], record['event']['id'])
            for record in map(json.loads, capsys.readouterr().out.splitlines())
        ]

    [(seq, *first)] = run()
    replayed = run()
    rode_along = run()
    acknowledged = run('--ack', str(seq))

    assert first == [False, True, '1785600002.000000']
    assert replayed == [(seq, True, True, '1785600002.000000')]
    assert rode_along == [(seq, True, False, '1785600002.000000')]
    assert not acknowledged
    assert _state.StateFile.load(state_path).buffer == ()
