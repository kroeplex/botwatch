"""``botwatch run`` with command sources, as a process of its own, ended by a
newer run: RFC 0025."""

import json
import os
import pytest
import signal
import subprocess
import sys
import time
from ._command_helpers import IGNORE_SIGTERM
from ._fake_pubsub import SUBSCRIPTION
from ._process_helpers import ROOT
from ._process_helpers import TIMEOUT
from botwatch import _state
from pathlib import Path

_DRIVER = '''
import sys
from unittest import mock
from tests import _fake_slack
from tests import _pubsub_helpers
from botwatch import _cli
from botwatch import _pubsub
from botwatch import slack

fake = _pubsub_helpers.create_fake()
fake.publish({'type': 'alert'})
slack_client = _fake_slack.FakeSlack().create_client()
with (
    mock.patch.object(slack, 'SlackClient', return_value=slack_client),
    mock.patch.object(_pubsub, 'PubSubClient', return_value=fake.create_client()),
):
    _cli.main(sys.argv[1:])
'''
"""Runs ``botwatch`` with its arguments on a quiet fake Slack conversation
and a fake Pub/Sub subscription holding a message."""

_STREAMS = 3


def _start(config: Path, state: Path) -> subprocess.Popen[str]:
    return subprocess.Popen(
        [sys.executable, '-c', _DRIVER, '--config', str(config), '--state', str(state)],
        cwd=ROOT,
        env={'SLACK_TOKEN': 'xoxb-test', 'PATH': ''},
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )


def _is_running(pid: int) -> bool:
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        is_running = False
    else:
        is_running = True
    return is_running


@pytest.mark.timeout(TIMEOUT * 2)
def test_run__a_newer_run_takes_over_from_one_running_commands(
    tmp_path: Path,
) -> None:
    pids = [tmp_path / f'stream-{number}.pid' for number in range(_STREAMS)]
    streams = ''.join(
        f'  - {{type: command, name: stream-{number}, mode: stream,'
        f' argv: {json.dumps([sys.executable, '-c', IGNORE_SIGTERM, str(pid)])}}}\n'
        for number, pid in enumerate(pids)
    )
    first_config = tmp_path / 'first.yaml'
    first_config.write_text(
        'quiet_timeout: 1h\n'
        'sources:\n'
        f'{streams}'
        f'  - {{type: pubsub, subscription: {SUBSCRIPTION}, delay: 1h}}\n',
    )
    second_config = tmp_path / 'second.yaml'
    second_config.write_text(
        'quiet_timeout: 300ms\nsources: [{type: slack, conversation: C0123456789}]\n',
    )
    state = tmp_path / 'state.yaml'

    with _start(first_config, state) as first:
        deadline = time.monotonic() + TIMEOUT
        while (
            not all(pid.exists() and pid.read_text() for pid in pids)
            or not state.exists()
        ) and time.monotonic() < deadline:
            time.sleep(0.05)  # the first run is under way
        with _start(second_config, state) as second:
            _, second_errors = second.communicate(timeout=TIMEOUT)
        first_out, first_errors = first.communicate(timeout=TIMEOUT)

    # The newer run got the lock within its wait, so the older run stopped its
    # commands, which outlast SIGTERM, and drained its Pub/Sub engine, in
    # time.
    assert first.returncode == 128 + signal.SIGTERM, first_errors
    assert second.returncode == 0, second_errors
    assert not first_out  # nothing failed, and the alert is still held
    for pid in pids:
        assert not _is_running(int(pid.read_text()))
    assert _state.StateFile.load(state).sources
