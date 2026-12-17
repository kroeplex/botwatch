import pydantic
import pytest
import yaml
from botwatch import _config
from botwatch import _defaults
from botwatch import command
from botwatch import github
from botwatch import slack
from datetime import timedelta
from pathlib import Path


def test_Config__reads_command_sources(tmp_path: Path) -> None:
    path = tmp_path / 'watch.yaml'
    path.write_text(
        'sources:\n'
        '  - type: command\n'
        '    name: repo-permission\n'
        '    argv: [gh, api, repos/o/r/collaborators/u/permission]\n'
        '    start_after: read\n'
        '  - type: command\n'
        '    name: ci\n'
        '    format: json\n'
        '    argv: [gh, run, list]\n'
        '    id_field: run.id\n'
        '    include: [{status: completed}]\n'
        '    fields: [run.id]\n'
        '    start_after: [1, b]\n'
        '  - type: command\n'
        '    name: app-log\n'
        '    mode: stream\n'
        '    argv: [journalctl, -o, json]\n'
        '    cwd: /srv/app\n'
        '    env: {SYSTEMD_COLORS: "0"}\n'
        '    max_line: 4096\n'
        '    start_after: s=1\n',
    )

    config = _config.Config.load(path)

    text, listed, stream = config.sources
    assert isinstance(text, _config.CommandSourceConfig)
    assert isinstance(listed, _config.CommandSourceConfig)
    assert isinstance(stream, _config.CommandSourceConfig)
    assert [text.key, listed.key, stream.key] == [
        'command:repo-permission',
        'command:ci',
        'command:app-log',
    ]
    assert text.start_state == command.CommandState(
        output=command.compute_output_digest('read'),
    )
    assert (text.poll_interval, text.timeout, text.max_output, text.cwd) == (
        command.DEFAULT_POLL_INTERVAL,
        command.DEFAULT_TIMEOUT,
        command.DEFAULT_MAX_OUTPUT,
        None,
    )
    assert listed.start_state == command.CommandState(ids=('1', 'b'))
    assert stream.start_state == command.CommandState(cursor='s=1')
    assert stream.env == {'SYSTEMD_COLORS': '0'}
    assert _config.Config.load(path) == _config.Config.model_validate(
        yaml.safe_load(config.to_text()),
    )


def test_Config__reads_a_command_start_after_of_nothing() -> None:
    config = _config.Config.model_validate(
        {
            'sources': [
                {'type': 'command', 'name': 'a', 'argv': ['x'], 'start_after': ''},
                {
                    'type': 'command',
                    'name': 'b',
                    'format': 'json',
                    'argv': ['x'],
                    'start_after': [],
                },
            ],
        },
    )

    assert [source.start_state for source in config.watched] == [
        command.CommandState(output=command.compute_output_digest('')),
        command.CommandState(ids=()),
    ]


@pytest.mark.parametrize(
    'source',
    [
        {'type': 'command', 'name': 'a'},
        {'type': 'command', 'name': 'a', 'argv': []},
        {'type': 'command', 'name': '-a', 'argv': ['x']},
        {'type': 'command', 'name': 'a b', 'argv': ['x']},
        {'type': 'command', 'name': 'a', 'argv': ['x\0']},
        {'type': 'command', 'name': 'a', 'argv': ['x'], 'env': {'A=B': 'c'}},
        {'type': 'command', 'name': 'a', 'argv': ['x'], 'cwd': 'relative'},
        {'type': 'command', 'name': 'a', 'argv': ['x'], 'timeout': '0s'},
        {'type': 'command', 'name': 'a', 'argv': ['x'], 'max_line': 10},
        {'type': 'command', 'name': 'a', 'argv': ['x'], 'id_field': 'id'},
        {'type': 'command', 'name': 'a', 'argv': ['x'], 'include': [{'a': 'b'}]},
        {'type': 'command', 'name': 'a', 'argv': ['x'], 'start_after': []},
        {
            'type': 'command',
            'name': 'a',
            'format': 'json',
            'argv': ['x'],
            'start_after': 'id',
        },
        {
            'type': 'command',
            'name': 'a',
            'format': 'json',
            'argv': ['x'],
            'start_after': [''],
        },
        {
            'type': 'command',
            'name': 'a',
            'mode': 'stream',
            'argv': ['x'],
            'format': 'json',
        },
        {
            'type': 'command',
            'name': 'a',
            'mode': 'stream',
            'argv': ['x'],
            'timeout': '5s',
        },
        {
            'type': 'command',
            'name': 'a',
            'mode': 'stream',
            'argv': ['x'],
            'start_after': '',
        },
        {
            'type': 'command',
            'name': 'a',
            'mode': 'stream',
            'argv': ['x'],
            'poll_interval': '5s',
        },
    ],
)
def test_Config__rejects_an_invalid_command_source(source: dict[str, object]) -> None:
    with pytest.raises(pydantic.ValidationError):
        _config.Config.model_validate({'sources': [source]})


def test_Config__resolve__applies_command_defaults() -> None:
    poll = _config.CommandSourceConfig(
        type='command',
        name='poll',
        argv=('true',),
        timeout=timedelta(seconds=5),
    )
    stream = _config.CommandSourceConfig(
        type='command',
        name='stream',
        mode='stream',
        argv=('true',),
    )
    config = _config.Config(
        defaults=_defaults.Defaults(
            command=_defaults.CommandDefaults(
                poll_interval=timedelta(minutes=5),
                timeout=timedelta(minutes=1),
                delay=timedelta(seconds=10),
                quiet_after=timedelta(days=1),
            ),
        ),
        sources=(poll, stream),
    )

    resolved_poll = config.resolve(poll)
    resolved_stream = config.resolve(stream)

    assert isinstance(resolved_poll, _config.CommandSourceConfig)
    assert isinstance(resolved_stream, _config.CommandSourceConfig)
    assert (
        resolved_poll.poll_interval,
        resolved_poll.timeout,
        resolved_poll.delay,
        resolved_poll.quiet_after,
    ) == (
        timedelta(minutes=5),
        timedelta(seconds=5),
        timedelta(seconds=10),
        timedelta(days=1),
    )
    assert resolved_stream.model_fields_set == {
        'type',
        'name',
        'mode',
        'argv',
        'delay',
        'quiet_after',
    }


def test_CommandSourceConfig__watch__needs_a_supervisor() -> None:
    source = _config.CommandSourceConfig(type='command', name='a', argv=('true',))
    clients = _config.Clients(
        slack=slack.SlackClient('xoxb-test'),
        github=github.GitHubClient('ghp-test'),
    )

    with pytest.raises(ValueError, match='needs a process supervisor'):
        source.watch(clients, state=None)
