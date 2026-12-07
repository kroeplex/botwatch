import botwatch
import json
import pytest
import sys
from . import _fake_pubsub
from . import _fake_slack
from ._cli_helpers import fail
from ._cli_helpers import invoke
from botwatch import _cli
from botwatch import _pubsub
from botwatch import slack
from pathlib import Path
from pytest_mock import MockerFixture

_DOORBELL_CONFIG = (
    'doorbell:\n'
    '  poll_interval: 2m\n'
    '  pubsub:\n'
    '    topic: projects/app/topics/slack-doorbells\n'
    '    subscription: projects/me/subscriptions/botwatch-me\n'
    'sources:\n'
    '- {type: slack, conversation: C0123456789}\n'
)

_RINGS_CONFIG = (
    'sources:\n'
    '- {type: slack, conversation: C0123456789}\n'
    '- type: pubsub\n'
    '  subscription: projects/me/subscriptions/botwatch-me\n'
    '  topic: projects/app/topics/slack-doorbells\n'
    '  rings: slack\n'
    '  safety_net: 2m\n'
)

_CONFIGS = pytest.mark.parametrize(
    'config',
    [_DOORBELL_CONFIG, _RINGS_CONFIG],
    ids=['doorbell', 'rings'],
)


@_CONFIGS
def test_main__show__the_doorbell(
    config: str,
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
) -> None:
    path = tmp_path / 'watch.yaml'
    path.write_text(config)

    _cli.main(['show', '--config', str(path)])
    out = capsys.readouterr().out

    assert (
        'doorbell projects/me/subscriptions/botwatch-me'
        ' on projects/app/topics/slack-doorbells, safety net 2m\n'
    ) in out
    assert '  slack:C0123456789 ' in out
    assert 'pubsub:' not in out  # not a source


@_CONFIGS
def test_main__show__json__the_doorbell(
    config: str,
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
) -> None:
    path = tmp_path / 'watch.yaml'
    path.write_text(config)

    _cli.main(['show', '--config', str(path), '--json'])
    shown = json.loads(capsys.readouterr().out)

    assert shown['ring'] == {
        'type': 'pubsub',
        'subscription': 'projects/me/subscriptions/botwatch-me',
        'topic': 'projects/app/topics/slack-doorbells',
        'rings': 'slack',
        'safety_net': '2m',
    }
    assert [source['key'] for source in shown['sources']] == ['slack:C0123456789']


@_CONFIGS
def test_main__a_doorbell_needs_the_pubsub_extra(
    config: str,
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
    mocker: MockerFixture,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    path = tmp_path / 'watch.yaml'
    path.write_text(config)
    monkeypatch.setenv('SLACK_TOKEN', 'xoxb-test')
    mocker.patch.dict(sys.modules, {'botwatch._adc': None})  # as if not installed
    monkeypatch.delattr(botwatch, '_adc', raising=False)
    watch = mocker.patch.object(_cli, '_watch')

    with pytest.raises(SystemExit) as exited:
        _cli.main(['run', '--config', str(path)])
    err = capsys.readouterr().err

    assert exited.value.code == 2
    assert "needs botwatch's pubsub extra" in err
    watch.assert_not_called()


@_CONFIGS
def test_main__run__reports_a_doorbell_that_goes_down(
    config: str,
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
    mocker: MockerFixture,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    path = tmp_path / 'watch.yaml'
    path.write_text(f'quiet_timeout: 300ms\n{config}')
    monkeypatch.setenv('SLACK_TOKEN', 'xoxb-test')
    fake_slack = _fake_slack.FakeSlack()
    mocker.patch.object(slack, 'SlackClient', return_value=fake_slack.create_client())
    fake_pubsub = _fake_pubsub.FakePubSub(
        subscriptions={_fake_pubsub.SUBSCRIPTION: 'projects/app/topics/other'},
    )
    mocker.patch.object(
        _pubsub,
        'PubSubClient',
        return_value=fake_pubsub.create_client(),
    )

    out, _ = invoke(capsys, '--config', path)  # a doorbell needs no --state

    [record] = [json.loads(line) for line in out.splitlines()]
    assert record['source'] == 'botwatch:doorbell'
    assert record['event']['type'] == 'botwatch.doorbell_failed'
    assert 'projects/app/topics/other' in record['event']['error']
    assert record['wake'] is False


@_CONFIGS
def test_main__add__refuses_a_source_on_the_doorbells_subscription(
    config: str,
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
) -> None:
    path = tmp_path / 'watch.yaml'
    path.write_text(config)
    shared = 'projects/me/subscriptions/botwatch-me'

    err = fail(capsys, 'add', '--config', path, 'pubsub', shared)

    assert 'would not load' in err
    assert 'subscription of its own' in err
    assert path.read_text() == config  # unchanged
