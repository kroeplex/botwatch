"""Running ``botwatch`` as a process of its own in tests."""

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
