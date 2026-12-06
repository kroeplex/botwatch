"""The ``botwatch`` command with file and git sources: RFC 0021."""

import json
import os
import pytest
import yaml
from ._cli_helpers import add
from ._cli_helpers import fail
from ._cli_helpers import invoke
from ._git_repo import GitRepo
from botwatch import _cli
from botwatch import _config
from botwatch import _state
from botwatch import file
from botwatch import git
from datetime import datetime
from datetime import timezone
from pathlib import Path
from pytest_mock import MockerFixture


def test_main__add__adds_a_file(
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    config = tmp_path / 'watch.yaml'
    monkeypatch.chdir(tmp_path)

    out, _ = add(
        capsys,
        config,
        'file',
        'logs/../session.jsonl',
        '--include',
        'type=assistant',
        '--include',
        'message.stop_reason=end_turn|stop=1',
        '--field',
        'uuid',
        '--field',
        'message.role',
        '--max-line',
        '4096',
        '--delay',
        '60s',
        '--poll-interval',
        '2s',
        '--start-after',
        '120',
    )

    path = tmp_path / 'session.jsonl'
    assert out == f'added file:{path}\n'
    assert yaml.safe_load(config.read_text()) == {
        'sources': [
            {
                'type': 'file',
                'path': str(path),
                'poll_interval': '2s',
                'delay': '1m',
                'start_after': 120,
                'include': [
                    {
                        'type': 'assistant',
                        'message.stop_reason': 'end_turn|stop=1',
                    },
                ],
                'fields': ['uuid', 'message.role'],
                'max_line': 4096,
            },
        ],
    }


def test_main__add__keeps_a_files_settings_not_given(
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
) -> None:
    config = tmp_path / 'watch.yaml'
    log = tmp_path / 'log.jsonl'
    add(capsys, config, 'file', log, '--include', 'type=user', '--field', 'uuid')

    out, _ = add(capsys, config, 'file', log, '--include', 'type=assistant')

    assert out == f'updated file:{log}\n'
    [source] = _config.Config.load(config).sources
    assert isinstance(source, _config.FileSourceConfig)
    assert [rule['type'].pattern for rule in source.include] == ['assistant']
    assert source.fields == ('uuid',)


@pytest.mark.parametrize(
    ('arguments', 'message'),
    [
        (['--include', 'type'], 'not FIELD=PATTERN'),
        (['--include', 'type=('], 'bad source'),
        (['--include', '.type=x'], 'bad source'),
        (['--max-line', '0'], 'bad source'),
        (['--exclude', '{user: U0BOT}'], 'bad source'),
        (['--thread', '1785600000.000200'], 'only for slack'),
        (['--ref', 'main'], '--ref is for git sources'),
        (['--start-after', 'end'], 'bad source'),
    ],
)
def test_main__add__fails_on_a_bad_file(
    arguments: list[str],
    message: str,
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
) -> None:
    config = tmp_path / 'watch.yaml'

    err = fail(capsys, 'add', '--config', config, 'file', tmp_path / 'log', *arguments)

    assert message in err
    assert not config.exists()


@pytest.mark.parametrize(
    ('ref', 'full_name'),
    [
        ('main', 'refs/heads/main'),
        ('v1', 'refs/tags/v1'),
        ('refs/heads/not-yet', 'refs/heads/not-yet'),
    ],
)
def test_main__add__adds_a_git_ref_by_its_full_name(
    ref: str,
    full_name: str,
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
) -> None:
    config = tmp_path / 'watch.yaml'
    repo = GitRepo.create(tmp_path / 'repo')
    base = repo.commit('base')
    repo.git('tag', 'v1', base)

    out, _ = add(
        capsys,
        config,
        'git',
        f'{repo.path}/.',
        '--ref',
        ref,
        '--start-after',
        base,
        '--delay',
        '5s',
    )

    assert out == f'added git:{repo.path}#{full_name}\n'
    assert yaml.safe_load(config.read_text()) == {
        'sources': [
            {
                'type': 'git',
                'repo': str(repo.path),
                'ref': full_name,
                'delay': '5s',
                'start_after': base,
            },
        ],
    }


@pytest.mark.parametrize(
    ('arguments', 'message'),
    [
        (['--ref', 'nope'], 'bad source: git rev-parse'),
        ([], '--ref is for git sources, and they need it'),
        (['--ref', 'refs/heads/a..b'], 'bad source'),
        (['--ref', 'main', '--start-after', 'abc123'], 'bad source'),
        (['--ref', 'main', '--include', 'a=b'], 'bad source'),
    ],
)
def test_main__add__fails_on_a_bad_git_ref(
    arguments: list[str],
    message: str,
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
) -> None:
    repo = GitRepo.create(tmp_path / 'repo')
    repo.commit('base')

    err = fail(
        capsys,
        'add',
        '--config',
        tmp_path / 'watch.yaml',
        'git',
        repo.path,
        *arguments,
    )

    assert message in err


def test_main__add__fails_outside_a_repository(
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
) -> None:
    err = fail(
        capsys,
        'add',
        '--config',
        tmp_path / 'watch.yaml',
        'git',
        tmp_path,
        '--ref',
        'main',
    )

    assert 'not a git repository' in err


@pytest.mark.parametrize('kind', ['file', 'git'])
def test_main__defaults__sets_a_local_types_settings(
    kind: str,
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
) -> None:
    config = tmp_path / 'watch.yaml'

    out, _ = invoke(
        capsys,
        'defaults',
        '--config',
        config,
        kind,
        '--delay',
        '30s',
        '--poll-interval',
        '10s',
        '--quiet-after',
        '3d',
    )

    assert out == f'updated defaults for {kind}\n'
    assert yaml.safe_load(config.read_text()) == {
        'defaults': {
            kind: {'poll_interval': '10s', 'delay': '30s', 'quiet_after': '72h'},
        },
    }


@pytest.mark.parametrize('kind', ['file', 'git'])
def test_main__defaults__has_no_exclude_rules_for_a_local_type(
    kind: str,
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
) -> None:
    err = fail(
        capsys,
        'defaults',
        '--config',
        tmp_path / 'watch.yaml',
        kind,
        '--exclude',
        '{user: U0BOT}',
    )

    assert 'bad defaults' in err


def test_main__defaults__has_no_delay_for_slack(
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
) -> None:
    err = fail(
        capsys,
        'defaults',
        '--config',
        tmp_path / 'watch.yaml',
        'slack',
        '--delay',
        '30s',
    )

    assert 'bad defaults' in err


def test_main__show__shows_file_and_git_sources(
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
) -> None:
    config = tmp_path / 'watch.yaml'
    log = tmp_path / 'log.jsonl'
    other = tmp_path / 'other.jsonl'
    repo = tmp_path / 'repo'
    sha = 'a' * 40
    held_since = datetime(2026, 8, 1, 16, tzinfo=timezone.utc)
    add(capsys, config, 'file', log, '--delay', '1m')
    add(capsys, config, 'file', other, '--start-after', '40')
    add(capsys, config, 'git', repo, '--ref', 'refs/heads/main')
    add(capsys, config, 'git', repo, '--ref', 'refs/heads/next', '--start-after', sha)
    invoke(capsys, 'defaults', '--config', config, 'git', '--delay', '10s')
    state = tmp_path / 'state.yaml'
    _state.StateFile(
        sources={
            _config.SourceKey(f'file:{log}'): file.FileState(
                offset=1234,
                rewinds=2,
                held_since=held_since,
            ),
            _config.SourceKey(f'git:{repo}#refs/heads/main'): git.GitState(
                cursor=sha,
            ),
        },
    ).save(state)

    out, _ = invoke(capsys, 'show', '--config', config, '--state', state)
    shown, _ = invoke(capsys, 'show', '--config', config, '--state', state, '--json')

    keys = [
        f'file:{log}',
        f'file:{other}',
        f'git:{repo}#refs/heads/main',
        f'git:{repo}#refs/heads/next',
    ]
    width = max(len(key) for key in keys)
    assert out.splitlines()[1:6] == [
        'defaults for git: {"delay": "10s"}',
        f'  {keys[0]:<{width}}  every 1s, delay 1m  at byte 1234, 2 rewinds,'
        ' holding since 2026-08-01 16:00:00 UTC',
        f'  {keys[1]:<{width}}  every 1s  starts at byte 40 on its next run',
        f'  {keys[2]:<{width}}  every 5s, delay 10s  at aaaaaaaaaaaa',
        f'  {keys[3]:<{width}}  every 5s, delay 10s'
        '  starts at aaaaaaaaaaaa on its next run',
    ]
    sources = json.loads(shown)['sources']
    assert sources[0]['config']['delay'] == '1m'
    assert sources[0]['state'] == {
        'type': 'file',
        'offset': 1234,
        'rewinds': 2,
        'held_since': '2026-08-01T16:00:00.000Z',
    }
    assert sources[2]['config']['delay'] == '10s'
    assert 'exclude' not in sources[2]['config']
    assert sources[2]['state'] == {'type': 'git', 'cursor': sha, 'moves': 0}


def test_main__run__needs_no_token_for_file_and_git_sources(
    tmp_path: Path,
    mocker: MockerFixture,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    config = tmp_path / 'watch.yaml'
    log = tmp_path / 'log.jsonl'
    config.write_text(
        'sources:\n'
        f'  - {{type: file, path: {log}}}\n'
        f'  - {{type: git, repo: {tmp_path}, ref: refs/heads/main}}\n',
    )
    for variable in ['SLACK_TOKEN', 'GITHUB_TOKEN']:
        monkeypatch.delenv(variable, raising=False)
    watch = mocker.patch.object(_cli, '_watch', return_value=None)

    _cli.main(['--config', str(config)])

    assert len(watch.call_args.args[0].sources) == 2


def test_main__add__keeps_a_symlinked_path_as_given(
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
) -> None:
    target = tmp_path / 'target.jsonl'
    target.touch()
    link = tmp_path / 'link.jsonl'
    os.symlink(target, link)

    out, _ = add(capsys, tmp_path / 'watch.yaml', 'file', link)

    assert out == f'added file:{link}\n'
