import json
import pytest
from ._cli_helpers import add
from ._cli_helpers import fail
from ._cli_helpers import invoke
from ._cli_helpers import save_state
from ._run_helpers import create_posted
from botwatch import _config
from botwatch import _quiet
from botwatch import _state
from botwatch import slack
from datetime import datetime
from datetime import timezone
from pathlib import Path

_CONFIG = 'sources:\n  - type: slack\n    conversation: C0123456789\n'


class Test_main__show:
    def test__lists_the_sources(
        self,
        tmp_path: Path,
        capsys: pytest.CaptureFixture[str],
    ) -> None:
        path = tmp_path / 'watch.yaml'
        add(capsys, path, 'slack', 'C1')
        add(
            capsys,
            path,
            'slack',
            'C1',
            '--thread',
            '1785600000.000200',
        )
        add(capsys, path, 'slack', 'C2', '--edit-window', '0s')

        out, _ = invoke(capsys, 'show', '--config', path)

        assert out == (
            'quiet_timeout 20m, linger 5s, ack explicit\n'
            '  slack:C1                    every 30s, 10s while active, edits within 15m\n'
            '  slack:C1/1785600000.000200  every 30s, 10s while active, edits within 15m\n'
            '  slack:C2                    every 30s, 10s while active\n'
        )

    def test__shows_each_position(
        self,
        tmp_path: Path,
        capsys: pytest.CaptureFixture[str],
    ) -> None:
        config_path = tmp_path / 'watch.yaml'
        add(capsys, config_path, 'slack', 'C1')
        add(capsys, config_path, 'slack', 'C2')
        add(capsys, config_path, 'slack', 'C3')
        add(
            capsys,
            config_path,
            'slack',
            'C4',
            '--start-after',
            '1785600000.000300',
        )
        state_path = tmp_path / 'state.yaml'
        save_state(
            state_path,
            **{
                'slack:C1': '1785600000.000200',
                'slack:C2': '0000000000.000000',
                'slack:C0OLD': '1785600000.000100',
            },
        )

        out, _ = invoke(
            capsys,
            'show',
            '--config',
            config_path,
            '--state',
            state_path,
        )

        assert out == (
            'quiet_timeout 20m, linger 5s, ack explicit\n'
            '  slack:C1  every 30s, 10s while active, edits within 15m'
            '  after 2026-08-01 16:00:00 UTC\n'
            '  slack:C2  every 30s, 10s while active, edits within 15m'
            '  from the beginning\n'
            '  slack:C3  every 30s, 10s while active, edits within 15m'
            '  starts from now on its next run\n'
            '  slack:C4  every 30s, 10s while active, edits within 15m'
            '  starts after 2026-08-01 16:00:00 UTC on its next run\n'
            'no events awaiting acknowledgement\n'
            f'In {state_path} but no longer configured, dropped on the next run:\n'
            '  slack:C0OLD\n'
        )

    def test__shows_thread_discovery(
        self,
        tmp_path: Path,
        capsys: pytest.CaptureFixture[str],
    ) -> None:
        config_path = tmp_path / 'watch.yaml'
        add(capsys, config_path, 'slack', 'C1', '--discover-threads')
        add(capsys, config_path, 'slack', 'C2', '--discover-threads')
        add(capsys, config_path, 'slack', 'C3', '--discover-threads')
        state_path = tmp_path / 'state.yaml'
        _state.StateFile(
            sources={
                _config.SourceKey('slack:C1'): slack.SlackState(
                    after='1785600000.000200',
                    threads={
                        '1785600000.000100': '1785600000.000300',
                        '1785600000.000200': '1785600000.000200',
                    },
                ),
                _config.SourceKey('slack:C2'): slack.SlackState(
                    after='1785600000.000200',
                ),
            },
        ).save(state_path)

        out, _ = invoke(
            capsys,
            'show',
            '--config',
            config_path,
            '--state',
            state_path,
        )

        settings = 'every 30s, 10s while active, edits within 15m, discovers threads'
        assert out == (
            'quiet_timeout 20m, linger 5s, ack explicit\n'
            f'  slack:C1  {settings}  after 2026-08-01 16:00:00 UTC,'
            ' 2 threads recorded\n'
            f'  slack:C2  {settings}  after 2026-08-01 16:00:00 UTC,'
            ' 0 threads recorded\n'
            f'  slack:C3  {settings}  starts from now on its next run\n'
            'no events awaiting acknowledgement\n'
        )

    def test__shows_each_quiet_time(
        self,
        tmp_path: Path,
        capsys: pytest.CaptureFixture[str],
    ) -> None:
        config_path = tmp_path / 'watch.yaml'
        add(capsys, config_path, 'github', 'o/r#1', '--quiet-after', '3d')
        add(capsys, config_path, 'github', 'o/r#2')
        add(capsys, config_path, 'github', 'o/r#3')
        state_path = tmp_path / 'state.yaml'
        at = datetime(2026, 8, 1, 16, tzinfo=timezone.utc)
        _state.StateFile(
            active={
                _config.SourceKey('github:o/r#1'): _quiet.Activity(
                    at=at,
                    reported=at.replace(day=4),
                ),
                _config.SourceKey('github:o/r#2'): _quiet.Activity(at=at),
            },
        ).save(state_path)

        out, _ = invoke(
            capsys,
            'show',
            '--config',
            config_path,
            '--state',
            state_path,
        )
        shown, _ = invoke(
            capsys,
            'show',
            '--config',
            config_path,
            '--state',
            state_path,
            '--json',
        )

        start = 'starts from now on its next run'
        assert out.splitlines()[1:4] == [
            f'  github:o/r#1  every 1m, reported quiet after 72h  {start},'
            ' quiet since 2026-08-01 16:00:00 UTC,'
            ' last reported 2026-08-04 16:00:00 UTC',
            f'  github:o/r#2  every 1m  {start},'
            ' quiet since 2026-08-01 16:00:00 UTC',
            f'  github:o/r#3  every 1m  {start}',
        ]
        assert [source['active'] for source in json.loads(shown)['sources']] == [
            {'at': '2026-08-01T16:00:00.000Z', 'reported': '2026-08-04T16:00:00.000Z'},
            {'at': '2026-08-01T16:00:00.000Z'},
            None,
        ]

    def test__an_empty_config(
        self,
        tmp_path: Path,
        capsys: pytest.CaptureFixture[str],
    ) -> None:
        path = tmp_path / 'watch.yaml'
        path.write_text('{}')

        out, _ = invoke(capsys, 'show', '--config', path)

        assert out == 'quiet_timeout 20m, linger 5s, ack explicit\n  no sources\n'

    def test__json(
        self,
        tmp_path: Path,
        capsys: pytest.CaptureFixture[str],
    ) -> None:
        config_path = tmp_path / 'watch.yaml'
        add(capsys, config_path, 'slack', 'C1')
        add(
            capsys,
            config_path,
            'slack',
            'C2',
            '--exclude',
            '{user: U0BOT}',
        )
        state_path = tmp_path / 'state.yaml'
        save_state(
            state_path,
            **{'slack:C1': '1785600000.000200', 'slack:C0OLD': '0000000000.000000'},
        )

        out, _ = invoke(
            capsys,
            'show',
            '--config',
            config_path,
            '--state',
            state_path,
            '--json',
        )

        assert json.loads(out) == {
            'quiet_timeout': '20m',
            'linger': '5s',
            'ack': 'explicit',
            'defaults': {
                'slack': {
                    'poll_interval': None,
                    'exclude': [],
                    'quiet_after': None,
                    'active_poll_interval': None,
                    'active_window': None,
                    'edit_window': None,
                    'discover_threads': None,
                },
                'github': {'poll_interval': None, 'exclude': [], 'quiet_after': None},
                'file': {'poll_interval': None, 'delay': None, 'quiet_after': None},
                'git': {'poll_interval': None, 'delay': None, 'quiet_after': None},
                'pubsub': {'delay': None, 'max_message': None, 'quiet_after': None},
                'gcp_iam': {'poll_interval': None, 'quiet_after': None},
                'command': {
                    'poll_interval': None,
                    'timeout': None,
                    'delay': None,
                    'quiet_after': None,
                },
            },
            'doorbell': None,
            'ring': None,
            'sources': [
                {
                    'key': 'slack:C1',
                    'config': {
                        'type': 'slack',
                        'conversation': 'C1',
                        'thread_ts': None,
                        'poll_interval': '30s',
                        'active_poll_interval': '10s',
                        'active_window': '10m',
                        'edit_window': '15m',
                        'exclude': [],
                        'start_after': None,
                        'discover_threads': False,
                        'quiet_after': None,
                    },
                    'state': {'type': 'slack', 'after': '1785600000.000200'},
                    'active': None,
                },
                {
                    'key': 'slack:C2',
                    'config': {
                        'type': 'slack',
                        'conversation': 'C2',
                        'thread_ts': None,
                        'poll_interval': '30s',
                        'active_poll_interval': '10s',
                        'active_window': '10m',
                        'edit_window': '15m',
                        'exclude': [
                            {
                                'user': 'U0BOT',
                                'bot_id': None,
                                'username': None,
                                'text': None,
                            },
                        ],
                        'start_after': None,
                        'discover_threads': False,
                        'quiet_after': None,
                    },
                    'state': None,
                    'active': None,
                },
            ],
            'unconfigured_state': ['slack:C0OLD'],
            'buffered': 0,
            'oldest_buffered': None,
        }

    def test__shows_the_buffer(
        self,
        tmp_path: Path,
        capsys: pytest.CaptureFixture[str],
    ) -> None:
        config_path = tmp_path / 'watch.yaml'
        config_path.write_text('ack: exit\n' + _CONFIG)
        state_path = tmp_path / 'state.yaml'
        events = [
            create_posted(ts) for ts in ['1785600123.000100', '1785600124.000100']
        ]
        _state.StateFile(
            buffer=tuple(
                _state.Buffered(
                    seq=1785600200041 + index,
                    source=_config.SourceKey('slack:C0123456789'),
                    event=event,
                )
                for index, event in enumerate(events)
            ),
            next_seq=1785600200043,
        ).save(state_path)

        out, _ = invoke(
            capsys,
            'show',
            '--config',
            config_path,
            '--state',
            state_path,
        )
        shown, _ = invoke(
            capsys,
            'show',
            '--config',
            config_path,
            '--state',
            state_path,
            '--json',
        )

        assert out.splitlines()[0] == 'quiet_timeout 20m, linger 5s, ack exit'
        assert out.splitlines()[-1] == (
            '2 events awaiting acknowledgement, the oldest seq 1785600200041:'
            ' slack.message_posted from slack:C0123456789 at 2026-08-01 16:02:03 UTC'
        )
        oldest = json.loads(shown)['oldest_buffered']
        assert json.loads(shown)['buffered'] == 2
        assert (oldest['seq'], oldest['source'], oldest['event']['id']) == (
            1785600200041,
            'slack:C0123456789',
            '1785600123.000100',
        )

    def test__notes_a_missing_state_file(
        self,
        tmp_path: Path,
        capsys: pytest.CaptureFixture[str],
    ) -> None:
        config_path = tmp_path / 'watch.yaml'
        config_path.write_text(_CONFIG)
        state_path = tmp_path / 'state.yaml'

        out, err = invoke(
            capsys,
            'show',
            '--config',
            config_path,
            '--state',
            state_path,
        )

        assert err == f'botwatch: no state file at {state_path} yet\n'
        assert 'starts from now on its next run' in out

    def test__fails_on_a_bad_state_file(
        self,
        tmp_path: Path,
        capsys: pytest.CaptureFixture[str],
    ) -> None:
        config_path = tmp_path / 'watch.yaml'
        config_path.write_text(_CONFIG)
        state_path = tmp_path / 'state.yaml'
        state_path.write_text('sources: [')

        err = fail(capsys, 'show', '--config', config_path, '--state', state_path)

        assert 'bad state file' in err
