"""The ``BOTWATCH_*_API_URL`` test settings, which point a client at a fake."""

import json
import pytest
from . import _fake_github
from . import _fake_iam
from . import _fake_slack
from ._cli_helpers import invoke
from ._fake_iam import BUCKET
from ._fake_iam import MEMBER
from ._fake_iam import VIEWER
from ._pubsub_helpers import SUBSCRIPTION
from ._pubsub_helpers import TOPIC
from ._pubsub_helpers import create_fake
from ._pubsub_helpers import encode
from botwatch import _cli
from botwatch import _pubsub
from botwatch import gcp_iam
from botwatch import github
from botwatch import slack
from pathlib import Path
from pytest_mock import MockerFixture


def _set_api_url(
    monkeypatch: pytest.MonkeyPatch,
    variable: str,
    api_url: str | None,
) -> None:
    if api_url is None:
        monkeypatch.delenv(variable, raising=False)
    else:
        monkeypatch.setenv(variable, api_url)


@pytest.mark.parametrize('api_url', [None, '', 'http://127.0.0.1:8000/slack'])
def test_main__calls_slack_at_botwatch_slack_api_url(
    api_url: str | None,
    tmp_path: Path,
    mocker: MockerFixture,
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
) -> None:
    fake = _fake_slack.FakeSlack()
    fake.post('1785600000.000200')
    mocker.patch.object(slack, 'SlackClient', side_effect=fake.create_client)
    path = tmp_path / 'watch.yaml'
    path.write_text(
        'quiet_timeout: 3s\n'
        'linger: 0s\n'
        'sources:\n'
        f'  - {{type: slack, conversation: {_fake_slack.CONVERSATION},'
        " start_after: '1785600000.000100'}\n",
    )
    monkeypatch.setenv('SLACK_TOKEN', 'xoxb-test')
    _set_api_url(monkeypatch, 'BOTWATCH_SLACK_API_URL', api_url)

    _cli.main(['--config', str(path)])

    [record] = [json.loads(line) for line in capsys.readouterr().out.splitlines()]
    assert record['event']['type'] == 'slack.message_posted'
    assert {str(request.url.copy_with(query=None)) for request in fake.requests} == {
        f'{api_url or 'https://slack.com/api'}/conversations.history',
    }


@pytest.mark.parametrize('api_url', [None, '', 'http://127.0.0.1:8001'])
def test_main__calls_github_at_botwatch_github_api_url(
    api_url: str | None,
    tmp_path: Path,
    mocker: MockerFixture,
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
) -> None:
    fake = _fake_github.FakeGitHub(now=_fake_github.at(20))
    fake.comment(3)
    mocker.patch.object(github, 'GitHubClient', side_effect=fake.create_client)
    path = tmp_path / 'watch.yaml'
    path.write_text(
        'quiet_timeout: 3s\n'
        'linger: 0s\n'
        'sources:\n'
        f'  - {{type: github, repo: {_fake_github.REPO}, pull: {_fake_github.PULL},'
        f" start_after: '{_fake_github.at(2).isoformat()}'}}\n",
    )
    monkeypatch.setenv('GITHUB_TOKEN', 'ghp-test')
    _set_api_url(monkeypatch, 'BOTWATCH_GITHUB_API_URL', api_url)

    _cli.main(['--config', str(path)])

    [record] = [json.loads(line) for line in capsys.readouterr().out.splitlines()]
    assert record['event']['type'] == 'github.comment_posted'
    assert fake.requests
    assert {
        str(request.url.copy_with(path='/', query=None)) for request in fake.requests
    } == {f'{api_url or 'https://api.github.com'}/'}


@pytest.mark.parametrize('api_url', [None, '', 'http://127.0.0.1:8004/v1'])
def test_main__calls_pubsub_at_botwatch_pubsub_api_url(
    api_url: str | None,
    tmp_path: Path,
    mocker: MockerFixture,
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
) -> None:
    fake = create_fake()
    fake.publish_message(encode({'state': 'open'}), {'type': 'alert'})
    create_client = mocker.patch.object(
        _pubsub,
        'PubSubClient',
        return_value=fake.create_client(),
    )
    config = tmp_path / 'watch.yaml'
    config.write_text(
        'quiet_timeout: 3s\n'
        'linger: 0s\n'
        f'sources: [{{type: pubsub, subscription: {SUBSCRIPTION}, topic: {TOPIC},'
        ' start_after: "2026-08-01T16:00:00Z"}]\n',
    )
    _set_api_url(monkeypatch, 'BOTWATCH_PUBSUB_API_URL', api_url)

    out, _ = invoke(capsys, '--config', config, '--state', tmp_path / 'state.yaml')

    [record] = [json.loads(line) for line in out.splitlines()]
    assert record['event']['type'] == 'pubsub.message_received'
    create_client.assert_called_once_with(mocker.ANY, base_url=api_url or None)


@pytest.mark.parametrize(
    'api_urls',
    [
        (None, None),
        ('', ''),
        ('http://127.0.0.1:8002/v3', 'http://127.0.0.1:8003/storage/v1'),
    ],
)
def test_main__calls_gcp_iam_at_botwatch_resource_manager_and_storage_api_urls(
    api_urls: tuple[str | None, str | None],
    tmp_path: Path,
    mocker: MockerFixture,
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
) -> None:
    resource_manager_url, storage_url = api_urls
    fake = _fake_iam.FakeIam()
    fake.grant(BUCKET, VIEWER)
    create_client = mocker.patch.object(
        gcp_iam,
        'IamClient',
        return_value=fake.create_client(),
    )
    config = tmp_path / 'watch.yaml'
    config.write_text(
        'quiet_timeout: 3s\n'
        'linger: 0s\n'
        f'sources: [{{type: gcp_iam, resource: {BUCKET}, member: "{MEMBER}",'
        ' start_after: []}]\n',
    )
    _set_api_url(
        monkeypatch,
        'BOTWATCH_RESOURCE_MANAGER_API_URL',
        resource_manager_url,
    )
    _set_api_url(monkeypatch, 'BOTWATCH_STORAGE_API_URL', storage_url)

    out, _ = invoke(capsys, '--config', config)

    [record] = [json.loads(line) for line in out.splitlines()]
    assert record['event']['type'] == 'gcp_iam.binding_added'
    create_client.assert_called_once_with(
        mocker.ANY,
        resource_manager_url=resource_manager_url or None,
        storage_url=storage_url or None,
    )
