"""The ``botwatch`` command with command sources: RFC 0025."""

import json
import os
import pytest
import yaml
from ._cli_helpers import add
from ._cli_helpers import fail
from ._cli_helpers import invoke
from botwatch import _cli
from botwatch import _config
from botwatch import _state
from botwatch import command
from pathlib import Path
from pytest_mock import MockerFixture

_ARGV = ['gh', 'api', 'repos/o/r/collaborators/u/permission', '--jq', '.permission']


def test_main__add__adds_a_command(
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.chdir(tmp_path)
    config = tmp_path / 'watch.yaml'

    out, _ = add(
        capsys,
        config,
        'command',
        'repo-permission',
        '--poll-interval',
        '5m',
        '--timeout',
        '10s',
        '--env',
        'GH_HOST=github.example.com',
        '--env',
        'JQ=a=b',
        '--start-after',
        'read',
        '--',
        *_ARGV,
    )

    assert out == 'added command:repo-permission\n'
    assert yaml.safe_load(config.read_text()) == {
        'sources': [
            {
                'type': 'command',
                'name': 'repo-permission',
                'argv': _ARGV,
                'cwd': str(tmp_path),
                'env': {'GH_HOST': 'github.example.com', 'JQ': 'a=b'},
                'poll_interval': '5m',
                'timeout': '10s',
                'start_after': 'read',
            },
        ],
    }


def test_main__add__adds_a_json_poll_and_a_stream(
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
) -> None:
    config = tmp_path / 'watch.yaml'

    add(
        capsys,
        config,
        'command',
        'ci',
        '--format',
        'json',
        '--id-field',
        'run.id',
        '--include',
        'status=completed',
        '--field',
        'run.id',
        '--max-output',
        '1024',
        '--cwd',
        'repo',
        '--start-after',
        '[1, b]',
        '--',
        'gh',
        'run',
        'list',
    )
    add(
        capsys,
        config,
        'command',
        'app-log',
        '--mode',
        'stream',
        '--max-line',
        '4096',
        '--delay',
        '5s',
        '--start-after',
        's=1',
        '--cwd',
        '/srv/app',
        '--',
        'journalctl',
        '-f',
    )

    listed, stream = yaml.safe_load(config.read_text())['sources']
    assert listed == {
        'type': 'command',
        'name': 'ci',
        'format': 'json',
        'argv': ['gh', 'run', 'list'],
        'id_field': 'run.id',
        'include': [{'status': 'completed'}],
        'fields': ['run.id'],
        'cwd': os.path.abspath('repo'),
        'max_output': 1024,
        'start_after': ['1', 'b'],
    }
    assert stream == {
        'type': 'command',
        'name': 'app-log',
        'mode': 'stream',
        'argv': ['journalctl', '-f'],
        'cwd': '/srv/app',
        'max_line': 4096,
        'delay': '5s',
        'start_after': 's=1',
    }


def test_main__add__updates_a_command_keeping_the_rest(
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
) -> None:
    config = tmp_path / 'watch.yaml'
    add(capsys, config, 'command', 'perm', '--cwd', '/srv', '--', *_ARGV)

    updated, _ = add(capsys, config, 'command', 'perm', '--poll-interval', '2m')
    unchanged, _ = add(capsys, config, 'command', 'perm', '--poll-interval', '2m')
    replaced, _ = add(capsys, config, 'command', 'perm', '--', 'true')

    assert (updated, unchanged, replaced) == (
        'updated command:perm\n',
        'unchanged command:perm\n',
        'updated command:perm\n',
    )
    [source] = yaml.safe_load(config.read_text())['sources']
    assert source == {
        'type': 'command',
        'name': 'perm',
        'argv': ['true'],
        'cwd': os.getcwd(),
        'poll_interval': '2m',
    }


def test_main__add__reads_start_after_by_the_kept_format(
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
) -> None:
    config = tmp_path / 'watch.yaml'
    add(capsys, config, 'command', 'ci', '--format', 'json', '--', 'true')

    add(capsys, config, 'command', 'ci', '--start-after', '[a]')

    [source] = yaml.safe_load(config.read_text())['sources']
    assert source['start_after'] == ['a']


@pytest.mark.parametrize(
    'arguments',
    [
        ['command', 'perm'],
        ['command', 'perm', '--env', 'NO_VALUE', '--', 'true'],
        ['command', 'perm', '--env', 'A-B=c', '--', 'true'],
        ['command', 'perm', '--max-line', '10', '--', 'true'],
        ['command', 'perm', '--include', 'a=b', '--', 'true'],
        ['command', 'perm', '--mode', 'stream', '--timeout', '5s', '--', 'true'],
        ['command', 'perm', '--format', 'json', '--start-after', 'x', '--', 'true'],
        ['command', 'a b', '--', 'true'],
        ['slack', 'C1', '--', 'true'],
        ['slack', 'C1', '--cwd', '/srv'],
        ['slack', 'C1', '--timeout', '5s'],
    ],
    ids=[
        'no_argv',
        'env_not_split',
        'env_name',
        'max_line_for_poll',
        'include_for_text',
        'timeout_for_stream',
        'start_after_not_a_list',
        'name',
        'argv_for_slack',
        'cwd_for_slack',
        'timeout_for_slack',
    ],
)
def test_main__add__fails_on_a_bad_command(
    arguments: list[str],
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
) -> None:
    config = tmp_path / 'watch.yaml'

    err = fail(capsys, 'add', '--config', config, *arguments)

    assert 'bad source' in err or 'only for command sources' in err
    assert not config.exists()


def test_main__defaults__sets_commands_settings(
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
) -> None:
    config = tmp_path / 'watch.yaml'
    settings = ['--poll-interval', '5m', '--timeout', '1m', '--delay', '5s']

    out, _ = invoke(capsys, 'defaults', '--config', config, 'command', *settings)
    err = fail(capsys, 'defaults', '--config', config, 'command', '--max-message', '1')

    assert out == 'updated defaults for command\n'
    assert yaml.safe_load(config.read_text()) == {
        'defaults': {
            'command': {'poll_interval': '5m', 'timeout': '1m', 'delay': '5s'},
        },
    }
    assert 'bad defaults' in err


def test_main__show__shows_command_sources(
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
) -> None:
    config = tmp_path / 'watch.yaml'
    add(capsys, config, 'command', 'perm', '--', *_ARGV)
    add(capsys, config, 'command', 'log', '--mode', 'stream', '--', 'journalctl')
    state = tmp_path / 'state.yaml'
    _state.StateFile(
        sources={
            _config.SourceKey('command:log'): command.CommandState(
                command='0123456789abcdef',
                cursor='s=2',
            ),
        },
    ).save(state)

    out, _ = invoke(capsys, 'show', '--config', config, '--state', state)
    shown, _ = invoke(capsys, 'show', '--config', config, '--state', state, '--json')

    assert out.splitlines()[1:3] == [
        '  command:perm  every 1m  starts from now on its next run',
        '  command:log   streamed  after s=2',
    ]
    first, second = json.loads(shown)['sources']
    assert first['config']['timeout'] == '30s'
    assert second['config']['mode'] == 'stream'
    assert second['state'] == {
        'type': 'command',
        'command': '0123456789abcdef',
        'cursor': 's=2',
        'changes': 0,
    }


def _write_config(path: Path, *sources: str) -> None:
    path.write_text(
        'quiet_timeout: 5s\nlinger: 0s\nsources:\n'
        + ''.join(f'  - {source}\n' for source in sources),
    )


def test_main__run__runs_commands_in_the_configs_directory(
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
) -> None:
    config = tmp_path / 'watch.yaml'
    (tmp_path / 'status').write_text('ready\n')
    _write_config(
        config,
        "{type: command, name: status, argv: [cat, status], start_after: ''}",
    )
    state = tmp_path / 'state.yaml'

    out, _ = invoke(capsys, '--config', config, '--state', state)

    [record] = [json.loads(line) for line in out.splitlines()]
    assert record['source'] == 'command:status'
    assert record['event']['type'] == 'command.changed'
    assert (record['event']['id'], record['event']['output']) == ('changed:1', 'ready')
    saved = _state.StateFile.load(state).sources[_config.SourceKey('command:status')]
    assert isinstance(saved, command.CommandState)
    assert saved.output == command.compute_output_digest('ready')
    assert saved.changes == 1


def test_main__run__passes_no_directory_without_command_sources(
    tmp_path: Path,
    mocker: MockerFixture,
) -> None:
    config = tmp_path / 'watch.yaml'
    _write_config(config, '{type: file, path: /log.jsonl}')
    watch = mocker.patch.object(_cli, '_watch', return_value=None)

    _cli.main(['--config', str(config)])

    assert watch.call_args.kwargs['commands_cwd'] is None


def test_main__peek__reports_a_failed_poll(
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
) -> None:
    config = tmp_path / 'watch.yaml'
    _write_config(
        config,
        "{type: command, name: broken, argv: [sh, -c, 'echo no >&2; exit 3']}",
    )
    state = tmp_path / 'state.yaml'
    _state.StateFile().save(state)

    with pytest.raises(SystemExit) as exited:
        _cli.main(['peek', '--config', str(config), '--state', str(state)])

    assert exited.value.code == 4
    [record] = [json.loads(line) for line in capsys.readouterr().out.splitlines()]
    assert record['source'] == 'command:broken'
    assert record['event']['type'] == 'botwatch.source_failed'
    assert 'exit status 3: no' in record['event']['error']
