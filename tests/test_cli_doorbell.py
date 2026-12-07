import botwatch
import pytest
import sys
from botwatch import _cli
from pathlib import Path
from pytest_mock import MockerFixture

_DOORBELL_CONFIG = (
    'doorbell:\n'
    '  poll_interval: 2m\n'
    '  pubsub:\n'
    '    topic: projects/app/topics/slack-doorbells\n'
    '    subscription: projects/me/subscriptions/botwatch-me\n'
    'sources:\n'
    '- {type: slack, conversation: C1}\n'
)


def test_main__show__the_doorbell(
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
) -> None:
    path = tmp_path / 'watch.yaml'
    path.write_text(_DOORBELL_CONFIG)

    _cli.main(['show', '--config', str(path)])
    out = capsys.readouterr().out

    assert (
        'doorbell projects/me/subscriptions/botwatch-me'
        ' on projects/app/topics/slack-doorbells, safety net 2m\n'
    ) in out


def test_main__a_doorbell_needs_the_pubsub_extra(
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
    mocker: MockerFixture,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    path = tmp_path / 'watch.yaml'
    path.write_text(_DOORBELL_CONFIG)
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
