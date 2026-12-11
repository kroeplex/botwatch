"""Running ``botwatch`` as a process of its own in tests."""

from ._run_helpers import create_posted
from botwatch import _config
from botwatch import _state
from botwatch import slack
from pathlib import Path

QUIET_DRIVER = '''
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

ROOT = Path(__file__).parent.parent
"""Where a driver runs, so that it imports ``tests``."""

TIMEOUT = 60
"""Seconds a process may take, generously, for a loaded machine."""

KEY = _config.SourceKey('slack:C0123456789')
"""The quiet conversation's top level."""

EVENTS = 600
"""Enough buffered events, at about 2 KiB each, to fill any pipe's buffer."""


def save_full_buffer(path: Path) -> None:
    """Saves a state file on :data:`KEY` whose buffer holds :data:`EVENTS`
    events, none acknowledged or replayed."""
    _state.StateFile(
        sources={KEY: slack.SlackState(after='1785600000.000000')},
        buffer=tuple(
            _state.Buffered(
                seq=number,
                source=KEY,
                event=create_posted(f'{1785600000 + number}.000000', text='x' * 2000),
            )
            for number in range(1, EVENTS + 1)
        ),
        next_seq=EVENTS + 1,
    ).save(path)


def is_untouched(path: Path) -> bool:
    """Whether the state file's buffer still holds every event, none
    acknowledged or marked replayed."""
    buffer = _state.StateFile.load(path).buffer
    return [(entry.seq, entry.replayed) for entry in buffer] == [
        (number, False) for number in range(1, EVENTS + 1)
    ]
