"""``botwatch peek``, in process: Enhancement 0023."""

import json
import os
import pytest
import socket
import threading
import time
from . import _fake_pubsub
from . import _fake_slack
from ._peek_helpers import summarize
from ._pubsub_helpers import KEY as PUBSUB_KEY
from ._pubsub_helpers import SUBSCRIPTION
from ._pubsub_helpers import TOPIC
from ._pubsub_helpers import create_fake
from ._pubsub_helpers import encode
from ._pubsub_helpers import quicken
from ._run_helpers import create_posted
from ._run_helpers import create_ts
from botwatch import _cli
from botwatch import _config
from botwatch import _peek as peek_module
from botwatch import _pubsub
from botwatch import _state
from botwatch import pubsub
from botwatch import slack
from datetime import datetime
from datetime import timedelta
from datetime import timezone
from pathlib import Path
from pytest_mock import MockerFixture
from typing import Any
from typing import Literal

_KEY = _config.SourceKey(f'slack:{_fake_slack.CONVERSATION}')

_SLACK_SOURCE = f'{{type: slack, conversation: {_fake_slack.CONVERSATION}}}'

_PUBSUB_SOURCE = f'{{type: pubsub, subscription: {SUBSCRIPTION}, topic: {TOPIC}}}'

_INVOCATIONS = 3
"""The most commands a test runs, each with clients of its own."""


@pytest.fixture(autouse=True)
def _quick(mocker: MockerFixture, monkeypatch: pytest.MonkeyPatch) -> None:
    quicken(mocker)
    mocker.patch.object(_state, 'HOLDER_WAIT', timedelta(seconds=0.2))
    monkeypatch.setenv('SLACK_TOKEN', 'xoxb-test')


@pytest.fixture(name='fake_slack')
def _fake_slack_conversation(mocker: MockerFixture) -> _fake_slack.FakeSlack:
    """A conversation at :func:`create_ts` ``0``, which each command's Slack
    client reads."""
    fake = _fake_slack.FakeSlack()
    fake.post(create_ts(0))
    clients = [fake.create_client() for _ in range(_INVOCATIONS)]
    mocker.patch.object(slack, 'SlackClient', side_effect=clients)
    return fake


@pytest.fixture(name='fake_pubsub')
def _fake_pubsub_subscription(mocker: MockerFixture) -> _fake_pubsub.FakePubSub:
    """A subscription, which each command's Pub/Sub client reads."""
    fake = create_fake()
    clients = [fake.create_client() for _ in range(_INVOCATIONS)]
    mocker.patch.object(_pubsub, 'PubSubClient', side_effect=clients)
    return fake


def _write(tmp_path: Path, *sources: str, doorbell: str = '') -> Path:
    """A config of ``sources``, whose run waits 300ms for its first event."""
    path = tmp_path / 'watch.yaml'
    listed = ', '.join(sources)
    path.write_text(
        f'quiet_timeout: 300ms\nlinger: 0s\n{doorbell}sources: [{listed}]\n',
    )
    return path


def _save(path: Path, *buffered: _state.Buffered) -> Path:
    _state.StateFile(
        sources={
            _KEY: slack.SlackState(after=create_ts(0)),
            PUBSUB_KEY: pubsub.PubSubState(
                started=datetime.now(timezone.utc) - timedelta(minutes=1),
            ),
        },
        buffer=buffered,
        next_seq=100,
    ).save(path)
    return path


def _peek(
    capsys: pytest.CaptureFixture[str],
    *arguments: str | Path,
) -> tuple[int | str | None, list[dict[str, Any]], str]:
    """Runs ``botwatch peek``, returning its exit status, records and
    stderr."""
    with pytest.raises(SystemExit) as exited:
        _cli.main(['peek', *(str(argument) for argument in arguments)])
    captured = capsys.readouterr()
    return (
        exited.value.code,
        [json.loads(line) for line in captured.out.splitlines()],
        captured.err,
    )


def _run(capsys: pytest.CaptureFixture[str], config: Path, state: Path) -> list[Any]:
    _cli.main(['run', '--config', str(config), '--state', str(state)])
    return [json.loads(line) for line in capsys.readouterr().out.splitlines()]


def _fingerprint(path: Path) -> tuple[bytes, int]:
    return path.read_bytes(), path.stat().st_mtime_ns


@pytest.mark.parametrize('item', ['message', 'buffered', 'pubsub'])
def test_main__peek__finds_one_item_and_changes_nothing(
    item: Literal['message', 'buffered', 'pubsub'],
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
    fake_slack: _fake_slack.FakeSlack,
    fake_pubsub: _fake_pubsub.FakePubSub,
) -> None:
    config = _write(tmp_path, _SLACK_SOURCE, _PUBSUB_SOURCE)
    state = _save(
        tmp_path / 'state.yaml',
        *(
            [_state.Buffered(seq=99, source=_KEY, event=create_posted(create_ts(1)))]
            if item == 'buffered'
            else []
        ),
    )
    if item == 'message':
        fake_slack.post(create_ts(1))
    if item == 'pubsub':
        fake_pubsub.publish_message(encode({'n': 1}))
    before = _fingerprint(state)

    status, records, _ = _peek(capsys, '--config', config, '--state', state)
    after = _fingerprint(state)
    sidecar = (tmp_path / 'state.yaml.lock').read_text()
    ran = _run(capsys, config, state)

    expected = {
        'message': (None, False, True, _KEY, 'slack.message_posted'),
        'buffered': (99, True, True, _KEY, 'slack.message_posted'),
        'pubsub': (None, False, True, PUBSUB_KEY, 'pubsub.message_received'),
    }[item]
    assert status == 0
    assert summarize(records) == [expected]
    assert after == before
    assert sidecar == ''
    assert [
        (record['replay'], record['wake'], record['event']['id']) for record in ran
    ] == [(item == 'buffered', True, records[0]['event']['id'])]


def test_main__peek__exits_1_for_nothing(
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
    fake_slack: _fake_slack.FakeSlack,
    fake_pubsub: _fake_pubsub.FakePubSub,
) -> None:
    config = _write(tmp_path, _SLACK_SOURCE, _PUBSUB_SOURCE)
    state = _save(tmp_path / 'state.yaml')
    fake_pubsub.hold = 30.0  # an empty pull is held open, unless told not to

    status, records, _ = _peek(capsys, '--config', config, '--state', state)

    pulls = [
        json.loads(request.content)
        for request in fake_pubsub.requests
        if request.url.path.endswith(':pull')
    ]
    assert status == 1
    assert not records
    assert fake_slack.requests
    assert pulls == [{'maxMessages': 100, 'returnImmediately': True}]


def test_main__peek__exits_2_for_a_crash(
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
    caplog: pytest.LogCaptureFixture,
    fake_slack: _fake_slack.FakeSlack,
    mocker: MockerFixture,
) -> None:
    config = _write(tmp_path, _SLACK_SOURCE)
    state = _save(tmp_path / 'state.yaml')
    mocker.patch.object(peek_module, 'peek_once', side_effect=RuntimeError('a bug'))

    status, records, _ = _peek(capsys, '--config', config, '--state', state)

    assert status == 2
    assert not records
    assert 'peek failed' in caplog.text
    assert 'RuntimeError: a bug' in caplog.text
    assert not fake_slack.requests
    assert (tmp_path / 'state.yaml.lock').read_text() == ''


def test_main__peek__exits_4_for_a_dead_letter_policy(
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
    fake_slack: _fake_slack.FakeSlack,
    fake_pubsub: _fake_pubsub.FakePubSub,
) -> None:
    config = _write(tmp_path, _SLACK_SOURCE, _PUBSUB_SOURCE)
    state = _save(tmp_path / 'state.yaml')
    fake_pubsub.dead_letters.add(SUBSCRIPTION)
    message_id = fake_pubsub.publish_message(encode({'n': 1}))

    status, records, _ = _peek(capsys, '--config', config, '--state', state)

    assert status == 4
    assert [
        (record['source'], record['event']['type'], record['event']['reason'])
        for record in records
    ] == [(PUBSUB_KEY, 'botwatch.source_unchecked', 'dead_letter_policy')]
    assert 'seq' not in records[0]
    assert fake_slack.requests
    assert not fake_pubsub.is_leased(message_id)
    assert not [request for request in fake_pubsub.requests if request.method != 'GET']


def test_main__peek__exits_4_for_a_failed_source(
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
    caplog: pytest.LogCaptureFixture,
    fake_slack: _fake_slack.FakeSlack,
) -> None:
    config = _write(tmp_path, _SLACK_SOURCE, '{type: slack, conversation: C0MISSING}')
    state = _save(tmp_path / 'state.yaml')

    status, records, _ = _peek(capsys, '--config', config, '--state', state)

    assert status == 4
    assert [(record['source'], record['event']['type']) for record in records] == [
        ('slack:C0MISSING', 'botwatch.source_failed'),
    ]
    assert 'seq' not in records[0]
    assert records[0]['wake'] is False
    assert 'channel_not_found' in records[0]['event']['error']
    assert fake_slack.requests
    assert 'source slack:C0MISSING failed' in caplog.text


def test_main__peek__exits_3_within_idle_of_the_last_save(
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
    fake_slack: _fake_slack.FakeSlack,
) -> None:
    config = _write(tmp_path, _SLACK_SOURCE)
    state = _save(tmp_path / 'state.yaml')
    fake_slack.post(create_ts(1))

    recent, recent_records, _ = _peek(
        capsys, '--config', config, '--state', state, '--idle', '1h'
    )
    requests = len(fake_slack.requests)
    hours_ago = time.time() - 2 * 3600
    os.utime(state, (hours_ago, hours_ago))
    idle, idle_records, _ = _peek(
        capsys, '--config', config, '--state', state, '--idle', '1h'
    )

    assert recent == 3
    assert not recent_records
    assert requests == 0
    assert idle == 0
    assert [record['event']['id'] for record in idle_records] == [create_ts(1)]


def test_main__peek__takes_a_missing_state_file_as_idle(
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
    fake_slack: _fake_slack.FakeSlack,
) -> None:
    config = _write(tmp_path, _SLACK_SOURCE)
    state = tmp_path / 'state.yaml'

    status, records, _ = _peek(
        capsys, '--config', config, '--state', state, '--idle', '1h'
    )

    assert status == 1  # a fresh source starts from now
    assert not records
    assert fake_slack.requests
    assert not state.exists()  # never saved


@pytest.mark.parametrize(
    ('arguments', 'timeout'),
    [([], timedelta(seconds=10)), (['--timeout', '1h'], timedelta(hours=1))],
    ids=['default', 'long'],
)
def test_main__peek__looks_for_its_timeout(
    arguments: list[str],
    timeout: timedelta,
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
    mocker: MockerFixture,
) -> None:
    config = _write(tmp_path, _SLACK_SOURCE)
    state = _save(tmp_path / 'state.yaml')
    peek_once = mocker.patch.object(peek_module, 'peek_once', return_value='nothing')

    status, _, _ = _peek(capsys, '--config', config, '--state', state, *arguments)

    assert status == 1
    assert peek_once.call_args.kwargs['timeout'] == timeout


@pytest.mark.parametrize('timeout', ['0s', '0ms', 'soon', '-1s'])
def test_main__peek__fails_on_a_bad_timeout(
    timeout: str,
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
) -> None:
    config = _write(tmp_path, _SLACK_SOURCE)

    with pytest.raises(SystemExit) as exited:
        _cli.main(
            [
                'peek',
                '--config',
                str(config),
                '--state',
                str(tmp_path / 'state.yaml'),
                '--timeout',
                timeout,
            ],
        )

    assert exited.value.code == 2
    assert '--timeout' in capsys.readouterr().err
    assert not (tmp_path / 'state.yaml.lock').exists()  # before any lock


def test_main__peek__exits_3_while_a_run_holds_the_lock(
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
    fake_slack: _fake_slack.FakeSlack,
) -> None:
    config = _write(tmp_path, _SLACK_SOURCE)
    state = _save(tmp_path / 'state.yaml')
    fake_slack.post(create_ts(1))

    with _state.lock(state):
        held = (tmp_path / 'state.yaml.lock').read_text()
        status, records, _ = _peek(capsys, '--config', config, '--state', state)
        kept = (tmp_path / 'state.yaml.lock').read_text()

    assert status == 3
    assert not records
    assert not fake_slack.requests
    assert kept == held == f'{socket.gethostname()} {os.getpid()}\n'


def test_main__peek__exits_2_while_a_peek_holds_the_lock(
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
    fake_slack: _fake_slack.FakeSlack,
) -> None:
    config = _write(tmp_path, _SLACK_SOURCE)
    state = _save(tmp_path / 'state.yaml')

    with _state.lock_for_peek(state):
        status, records, err = _peek(capsys, '--config', config, '--state', state)

    assert status == 2
    assert not records
    assert 'a peek holds' in err
    assert not fake_slack.requests


@pytest.mark.parametrize('late', ['peek', 'run', None])
def test_main__peek__reads_an_empty_sidecar_again(
    late: str | None,
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
    fake_slack: _fake_slack.FakeSlack,
    mocker: MockerFixture,
) -> None:
    mocker.patch.object(_state, 'HOLDER_WAIT', timedelta(seconds=2))
    config = _write(tmp_path, _SLACK_SOURCE)
    state = _save(tmp_path / 'state.yaml')
    sidecar = tmp_path / 'state.yaml.lock'
    holder = f'{socket.gethostname()} {os.getpid() + 1}\n'
    written = {'peek': f'{holder}peek\n', 'run': holder, None: ''}[late]

    with _state.lock(state):
        sidecar.write_text('')  # as if just locked, and not yet written
        writing = threading.Timer(0.05, sidecar.write_text, [written])
        writing.start()
        status, records, _ = _peek(capsys, '--config', config, '--state', state)
        writing.join()

    # An empty sidecar counts as a run's once it has stayed empty.
    assert status == (2 if late == 'peek' else 3)
    assert not records
    assert not fake_slack.requests


def test_main__peek__holds_the_lock_until_its_hand_back_lands(
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
    fake_pubsub: _fake_pubsub.FakePubSub,
) -> None:
    config = _write(tmp_path, _PUBSUB_SOURCE)
    state = _save(tmp_path / 'state.yaml')
    sidecar = tmp_path / 'state.yaml.lock'
    fake_pubsub.publish_message(encode({'n': 1}))
    during: dict[str, str] = {}

    def note_the_sidecar(verb: str) -> None:
        if verb == 'pull':
            during['look'] = sidecar.read_text()
        if verb == 'modifyAckDeadline' and fake_pubsub.deadlines[-1][1] == 0:
            during['hand_back'] = sidecar.read_text()

    fake_pubsub.after_request = note_the_sidecar

    status, _, _ = _peek(capsys, '--config', config, '--state', state)

    holder = f'{socket.gethostname()} {os.getpid()}\npeek\n'
    assert status == 0
    assert during == {'look': holder, 'hand_back': holder}
    assert sidecar.read_text() == ''


def test_main__peek__never_starts_the_doorbell(
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
    fake_slack: _fake_slack.FakeSlack,
    mocker: MockerFixture,
) -> None:
    config = _write(
        tmp_path,
        _SLACK_SOURCE,
        doorbell=(
            f'doorbell: {{pubsub: {{topic: {_fake_pubsub.TOPIC},'
            f' subscription: {_fake_pubsub.SUBSCRIPTION}}}}}\n'
        ),
    )
    state = _save(tmp_path / 'state.yaml')
    fake_slack.post(create_ts(1))
    headers = mocker.patch.object(_cli, '_get_pubsub_headers_getter')

    status, records, _ = _peek(capsys, '--config', config, '--state', state)

    assert status == 0
    assert [record['event']['id'] for record in records] == [create_ts(1)]
    headers.assert_not_called()


@pytest.mark.usefixtures('fake_slack')
def test_main__peek__never_starts_the_doorbell_beside_a_pubsub_source(
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
    fake_pubsub: _fake_pubsub.FakePubSub,
) -> None:
    doorbell = 'projects/me/subscriptions/doorbell'
    fake_pubsub.subscriptions[doorbell] = _fake_pubsub.TOPIC
    fake_pubsub.publish({'botwatch': '1'}, subscription=doorbell)
    config = _write(
        tmp_path,
        _SLACK_SOURCE,
        _PUBSUB_SOURCE,
        doorbell=(
            f'doorbell: {{pubsub: {{topic: {_fake_pubsub.TOPIC},'
            f' subscription: {doorbell}}}}}\n'
        ),
    )
    state = _save(tmp_path / 'state.yaml')

    status, records, _ = _peek(capsys, '--config', config, '--state', state)

    assert status == 1
    assert not records
    assert any(SUBSCRIPTION in request.url.path for request in fake_pubsub.requests)
    assert not [
        request for request in fake_pubsub.requests if doorbell in request.url.path
    ]
    assert fake_pubsub.count_unacknowledged(doorbell) == 1


def test_main__peek__needs_a_state_file(
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
) -> None:
    config = _write(tmp_path, _SLACK_SOURCE)

    with pytest.raises(SystemExit) as exited:
        _cli.main(['peek', '--config', str(config)])

    assert exited.value.code == 2
    assert '--state' in capsys.readouterr().err
