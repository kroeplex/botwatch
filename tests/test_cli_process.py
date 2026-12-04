"""``botwatch run`` as a process of its own, for what only a real stdout and
real signals show."""

import pytest
import signal
import subprocess
import sys
from ._run_helpers import create_posted
from botwatch import _config
from botwatch import _state
from botwatch import slack
from pathlib import Path

_DRIVER = '''
import sys
from unittest import mock
from tests import _fake_slack
from botwatch import _cli
from botwatch import slack

client = _fake_slack.FakeSlack().create_client()
with mock.patch.object(slack, 'SlackClient', return_value=client):
    _cli.main(sys.argv[1:])
'''
"""Runs ``botwatch`` with its arguments on a quiet fake Slack conversation."""

_ROOT = Path(__file__).parent.parent

_KEY = _config.SourceKey('slack:C0123456789')

_EVENTS = 600
"""Enough buffered events, at about 2 KiB each, to fill any pipe's buffer."""

_TIMEOUT = 60
"""Seconds a process may take, generously, for a loaded machine."""


def _start(tmp_path: Path, config: str) -> tuple[subprocess.Popen[str], Path]:
    """Starts a run on a state file whose buffer holds :data:`_EVENTS` events,
    none acknowledged, with stdout and stderr on pipes."""
    config_path = tmp_path / 'watch.yaml'
    config_path.write_text(
        config + 'sources: [{type: slack, conversation: C0123456789}]\n',
    )
    state_path = tmp_path / 'state.yaml'
    _state.StateFile(
        sources={_KEY: slack.SlackState(after='1785600000.000000')},
        buffer=tuple(
            _state.Buffered(
                seq=number,
                source=_KEY,
                event=create_posted(f'{1785600000 + number}.000000', text='x' * 2000),
            )
            for number in range(1, _EVENTS + 1)
        ),
        next_seq=_EVENTS + 1,
    ).save(state_path)
    process = subprocess.Popen(  # pylint: disable=consider-using-with
        [
            sys.executable,
            '-c',
            _DRIVER,
            '--config',
            str(config_path),
            '--state',
            str(state_path),
        ],
        cwd=_ROOT,
        env={'SLACK_TOKEN': 'xoxb-test', 'PATH': ''},
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    return process, state_path


def _is_untouched(state_path: Path) -> bool:
    """Whether the buffer still holds every event, none acknowledged or
    marked replayed."""
    buffer = _state.StateFile.load(state_path).buffer
    return [(entry.seq, entry.replayed) for entry in buffer] == [
        (number, False) for number in range(1, _EVENTS + 1)
    ]


@pytest.mark.timeout(_TIMEOUT * 2)
def test_run__exits_on_sigterm_while_stdout_is_full(tmp_path: Path) -> None:
    process, state_path = _start(tmp_path, 'quiet_timeout: 1h\nlinger: 1h\n')
    assert process.stdout is not None and process.stderr is not None
    with process:
        first = process.stdout.readline()  # then nobody reads stdout
        process.send_signal(signal.SIGTERM)
        status = process.wait(timeout=_TIMEOUT)
        errors = process.stderr.read()

    assert first.startswith('{"seq":1,"replay":true,"wake":true,')
    assert status == 128 + signal.SIGTERM, errors
    assert _is_untouched(state_path)


@pytest.mark.timeout(_TIMEOUT * 2)
def test_run__fails_once_its_reader_has_gone(tmp_path: Path) -> None:
    process, state_path = _start(tmp_path, 'ack: exit\nquiet_timeout: 1h\n')
    assert process.stdout is not None and process.stderr is not None
    with process:
        process.stdout.close()  # the reader has gone
        status = process.wait(timeout=_TIMEOUT)
        errors = process.stderr.read()

    assert status == 2, errors
    assert 'cannot write the output' in errors
    assert 'Exception ignored' not in errors
    assert _is_untouched(state_path)  # under ack: exit, still unacknowledged


@pytest.mark.timeout(_TIMEOUT * 2)
def test_run__exits_on_sigint(tmp_path: Path) -> None:
    process, state_path = _start(tmp_path, 'quiet_timeout: 1h\nlinger: 1h\n')
    assert process.stdout is not None
    with process:
        first = process.stdout.readline()
        process.send_signal(signal.SIGINT)
        _, errors = process.communicate(timeout=_TIMEOUT)

    assert first.startswith('{"seq":1,"replay":true,"wake":true,')
    assert process.returncode == 128 + signal.SIGINT, errors
    assert 'Traceback' not in errors
    assert _is_untouched(state_path)
