"""The ``botwatch`` command with ``gcp_iam`` sources: Enhancement 0024."""

import json
import pytest
import yaml
from . import _fake_iam
from ._cli_helpers import add
from ._cli_helpers import fail
from ._cli_helpers import hide_gcp_extra
from ._cli_helpers import invoke
from ._fake_iam import BUCKET
from ._fake_iam import MEMBER
from ._fake_iam import VIEWER
from botwatch import _cli
from botwatch import _config
from botwatch import _state
from botwatch import gcp_iam
from pathlib import Path
from pytest_mock import MockerFixture

_KEY = _config.SourceKey(f'gcp_iam:{BUCKET}#{MEMBER}')


def test_main__add__adds_a_resource(
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
) -> None:
    config = tmp_path / 'watch.yaml'

    out, _ = add(
        capsys,
        config,
        'gcp_iam',
        BUCKET,
        '--member',
        MEMBER,
        '--poll-interval',
        '5m',
        '--quiet-after',
        '7d',
        '--start-after',
        '[]',
    )
    other, _ = add(capsys, config, 'gcp_iam', 'projects/my-project')

    assert out == f'added {_KEY}\n'
    assert other == 'added gcp_iam:projects/my-project\n'
    assert yaml.safe_load(config.read_text()) == {
        'sources': [
            {
                'type': 'gcp_iam',
                'resource': BUCKET,
                'member': MEMBER,
                'poll_interval': '5m',
                'quiet_after': '168h',
                'start_after': [],
            },
            {'type': 'gcp_iam', 'resource': 'projects/my-project'},
        ],
    }


def test_main__add__takes_bindings_to_start_after(
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
) -> None:
    config = tmp_path / 'watch.yaml'

    add(
        capsys,
        config,
        'gcp_iam',
        BUCKET,
        '--start-after',
        f'[{{role: {VIEWER}, member: "{MEMBER}", condition: null}}]',
    )

    [source] = yaml.safe_load(config.read_text())['sources']
    assert source['start_after'] == [
        {'role': VIEWER, 'member': MEMBER, 'condition': None},
    ]


@pytest.mark.parametrize(
    'arguments',
    [
        ['gcp_iam', 'my-bucket'],
        ['gcp_iam', 'folders/123'],
        ['gcp_iam', BUCKET, '--delay', '5s'],
        ['gcp_iam', BUCKET, '--start-after', '2026-08-01T16:00:00Z'],
        ['gcp_iam', BUCKET, '--start-after', '[{role: roles/viewer}]'],
        ['gcp_iam', BUCKET, '--start-after', '[unclosed'],
        ['slack', 'C1', '--member', MEMBER],
    ],
    ids=[
        'no_collection',
        'folder',
        'delay',
        'time',
        'no_member',
        'not_yaml',
        'member_for_slack',
    ],
)
def test_main__add__fails_on_a_bad_resource(
    arguments: list[str],
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
) -> None:
    config = tmp_path / 'watch.yaml'

    err = fail(capsys, 'add', '--config', config, *arguments)

    assert 'bad source' in err or '--member is only for gcp_iam' in err
    assert not config.exists()


def test_main__defaults__sets_gcp_iams_settings(
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
) -> None:
    config = tmp_path / 'watch.yaml'
    settings = ['--poll-interval', '5m', '--quiet-after', '3d']

    out, _ = invoke(capsys, 'defaults', '--config', config, 'gcp_iam', *settings)
    err = fail(capsys, 'defaults', '--config', config, 'gcp_iam', '--delay', '5s')

    assert out == 'updated defaults for gcp_iam\n'
    assert yaml.safe_load(config.read_text()) == {
        'defaults': {'gcp_iam': {'poll_interval': '5m', 'quiet_after': '72h'}},
    }
    assert 'bad defaults' in err


def test_main__show__shows_a_gcp_iam_source(
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
) -> None:
    config = tmp_path / 'watch.yaml'
    add(capsys, config, 'gcp_iam', BUCKET, '--member', MEMBER)
    add(capsys, config, 'gcp_iam', 'projects/my-project', '--start-after', '[]')
    state = tmp_path / 'state.yaml'
    _state.StateFile(
        sources={
            _KEY: gcp_iam.IamState(
                bindings=(gcp_iam.Binding(role=VIEWER, member=MEMBER),),
                changes=2,
            ),
        },
    ).save(state)

    out, _ = invoke(capsys, 'show', '--config', config, '--state', state)
    shown, _ = invoke(capsys, 'show', '--config', config, '--state', state, '--json')

    other = 'gcp_iam:projects/my-project'
    width = len(_KEY)
    assert out.splitlines()[1:3] == [
        f'  {_KEY:<{width}}  every 1m  knowing 1 binding',
        f'  {other:<{width}}  every 1m  starts knowing 0 bindings on its next run',
    ]
    [first, second] = json.loads(shown)['sources']
    assert first['config'] == {
        'type': 'gcp_iam',
        'resource': BUCKET,
        'member': MEMBER,
        'poll_interval': '1m',
        'quiet_after': None,
        'start_after': None,
    }
    assert first['state'] == {
        'type': 'gcp_iam',
        'bindings': [{'role': VIEWER, 'member': MEMBER, 'condition': None}],
        'changes': 2,
    }
    assert second['state'] is None


def _write_config(path: Path) -> None:
    path.write_text(
        'quiet_timeout: 5s\n'
        'linger: 0s\n'
        f'sources: [{{type: gcp_iam, resource: {BUCKET}, member: "{MEMBER}",'
        ' start_after: []}]\n',
    )


def test_main__run__needs_the_gcp_extra(
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
    mocker: MockerFixture,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    config = tmp_path / 'watch.yaml'
    _write_config(config)
    hide_gcp_extra(mocker, monkeypatch)
    watch = mocker.patch.object(_cli, '_watch')

    err = fail(capsys, '--config', config)

    assert "a gcp_iam source needs botwatch's gcp extra" in err
    watch.assert_not_called()


def test_main__run__reports_a_grant(
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
    mocker: MockerFixture,
) -> None:
    config = tmp_path / 'watch.yaml'
    _write_config(config)
    state = tmp_path / 'state.yaml'
    fake = _fake_iam.FakeIam()
    fake.grant(BUCKET, VIEWER)
    mocker.patch.object(gcp_iam, 'IamClient', return_value=fake.create_client())

    out, _ = invoke(capsys, '--config', config, '--state', state)

    [record] = [json.loads(line) for line in out.splitlines()]
    digest = gcp_iam.Binding(role=VIEWER, member=MEMBER).compute_digest()
    assert record['source'] == _KEY
    assert record['event'] == {
        'type': 'gcp_iam.binding_added',
        'id': f'added:1:{digest}',
        'time': '2026-08-01T16:00:00.000Z',
        'resource': BUCKET,
        'role': VIEWER,
        'member': MEMBER,
        'condition': None,
        'etag': fake.etag(BUCKET),
    }
    saved = _state.StateFile.load(state).sources[_KEY]
    assert saved == gcp_iam.IamState(
        bindings=(gcp_iam.Binding(role=VIEWER, member=MEMBER),),
        changes=1,
    )
