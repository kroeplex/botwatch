"""Running the ``botwatch`` command in tests."""

import pytest
from botwatch import _cli
from botwatch import _config
from botwatch import _state
from botwatch import slack
from pathlib import Path


def invoke(
    capsys: pytest.CaptureFixture[str],
    *arguments: str | Path,
) -> tuple[str, str]:
    _cli.main([str(argument) for argument in arguments])
    captured = capsys.readouterr()
    return captured.out, captured.err


def add(
    capsys: pytest.CaptureFixture[str],
    config: Path,
    *arguments: str | Path,
) -> tuple[str, str]:
    """Runs ``botwatch add`` on ``config``."""
    return invoke(capsys, 'add', '--config', config, *arguments)


def fail(
    capsys: pytest.CaptureFixture[str],
    *arguments: str | Path,
) -> str:
    with pytest.raises(SystemExit) as exited:
        _cli.main([str(argument) for argument in arguments])
    assert exited.value.code == 2
    return capsys.readouterr().err


def save_state(path: Path, **positions: str) -> None:
    _state.StateFile(
        sources={
            _config.SourceKey(key): slack.SlackState(after=after)
            for key, after in positions.items()
        },
    ).save(path)
