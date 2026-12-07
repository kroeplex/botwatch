"""The ``botwatch`` command with Pub/Sub sources: RFC 0022."""

import botwatch
import json
import pytest
import sys
import yaml
from ._cli_helpers import add
from ._cli_helpers import fail
from ._cli_helpers import invoke
from ._pubsub_helpers import KEY
from ._pubsub_helpers import SUBSCRIPTION
from ._pubsub_helpers import TOPIC
from ._pubsub_helpers import create_fake
from ._pubsub_helpers import encode
from botwatch import _cli
from botwatch import _pubsub
from botwatch import _state
from botwatch import pubsub
from datetime import datetime
from datetime import timezone
from pathlib import Path
from pytest_mock import MockerFixture


def test_main__add__adds_a_subscription(
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
) -> None:
    config = tmp_path / 'watch.yaml'

    out, _ = add(
        capsys,
        config,
        'pubsub',
        SUBSCRIPTION,
        '--topic',
        TOPIC,
        '--include',
        'attributes.type=alert',
        '--include',
        'data.incident.state=open',
        '--field',
        'data.incident.summary',
        '--max-message',
        '4096',
        '--delay',
        '30s',
        '--quiet-after',
        '7d',
        '--start-after',
        '2026-08-01T16:00:00Z',
    )

    assert out == f'added {KEY}\n'
    assert yaml.safe_load(config.read_text()) == {
        'sources': [
            {
                'type': 'pubsub',
                'subscription': SUBSCRIPTION,
                'topic': TOPIC,
                'include': [
                    {'attributes.type': 'alert', 'data.incident.state': 'open'},
                ],
                'fields': ['data.incident.summary'],
                'max_message': 4096,
                'delay': '30s',
                'quiet_after': '168h',
                'start_after': '2026-08-01T16:00:00.000Z',
            },
        ],
    }


@pytest.mark.parametrize(
    'arguments',
    [
        ['pubsub', 'alerts'],
        ['pubsub', SUBSCRIPTION, '--topic', 'alerts'],
        ['pubsub', SUBSCRIPTION, '--poll-interval', '5s'],
        ['pubsub', SUBSCRIPTION, '--start-after', '1785600000'],
        ['pubsub', SUBSCRIPTION, '--max-message', '0'],
        ['slack', 'C1', '--topic', TOPIC],
        ['file', '/tmp/log.jsonl', '--max-message', '10'],
    ],
    ids=[
        'short_name',
        'short_topic',
        'poll_interval',
        'numeric_time',
        'no_max_message',
        'topic_for_slack',
        'max_message_for_file',
    ],
)
def test_main__add__fails_on_a_bad_subscription(
    arguments: list[str],
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
) -> None:
    config = tmp_path / 'watch.yaml'

    err = fail(capsys, 'add', '--config', config, *arguments)

    assert 'bad source' in err or '--topic is only for pubsub' in err
    assert not config.exists()


def test_main__defaults__sets_pubsubs_settings(
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
) -> None:
    config = tmp_path / 'watch.yaml'
    settings = ['--delay', '10s', '--max-message', '65536', '--quiet-after', '3d']

    out, _ = invoke(capsys, 'defaults', '--config', config, 'pubsub', *settings)
    err = fail(
        capsys, 'defaults', '--config', config, 'pubsub', '--poll-interval', '5s'
    )

    assert out == 'updated defaults for pubsub\n'
    assert yaml.safe_load(config.read_text()) == {
        'defaults': {
            'pubsub': {'delay': '10s', 'max_message': 65536, 'quiet_after': '72h'},
        },
    }
    assert 'bad defaults' in err


def test_main__show__shows_a_pubsub_source(
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
) -> None:
    config = tmp_path / 'watch.yaml'
    other = 'projects/me/subscriptions/other'
    add(capsys, config, 'pubsub', SUBSCRIPTION, '--topic', TOPIC, '--delay', '1m')
    add(capsys, config, 'pubsub', other, '--start-after', '2026-08-01T15:00:00Z')
    started = datetime(2026, 8, 1, 16, tzinfo=timezone.utc)
    state = tmp_path / 'state.yaml'
    _state.StateFile(
        sources={
            KEY: pubsub.PubSubState(
                started=started,
                held_since=started,
                seen={'1001': started},
            ),
        },
    ).save(state)

    out, _ = invoke(capsys, 'show', '--config', config, '--state', state)
    shown, _ = invoke(capsys, 'show', '--config', config, '--state', state, '--json')

    other_key = f'pubsub:{other}'
    width = len(KEY)
    assert out.splitlines()[1:3] == [
        f'  {KEY:<{width}}  pulled, on {TOPIC}, delay 1m  from 2026-08-01 16:00:00'
        ' UTC, holding since 2026-08-01 16:00:00 UTC, 1 seen lately',
        f'  {other_key:<{width}}  pulled  starts from 2026-08-01 15:00:00 UTC on'
        ' its next run',
    ]
    [first, second] = json.loads(shown)['sources']
    assert first['config'] == {
        'type': 'pubsub',
        'subscription': SUBSCRIPTION,
        'topic': TOPIC,
        'include': [],
        'fields': None,
        'max_message': 1048576,
        'delay': '1m',
        'quiet_after': None,
        'start_after': None,
    }
    assert first['state'] == {
        'type': 'pubsub',
        'started': '2026-08-01T16:00:00.000Z',
        'held_since': '2026-08-01T16:00:00.000Z',
        'seen': {'1001': '2026-08-01T16:00:00.000Z'},
    }
    assert second['state'] is None


def _write_config(path: Path, *, quiet_timeout: str = '300ms') -> None:
    path.write_text(
        f'quiet_timeout: {quiet_timeout}\n'
        'linger: 0s\n'
        f'sources: [{{type: pubsub, subscription: {SUBSCRIPTION}, topic: {TOPIC},'
        ' start_after: "2026-08-01T16:00:00Z"}]\n',
    )


def test_main__run__needs_a_state_file_for_a_pubsub_source(
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
    mocker: MockerFixture,
) -> None:
    config = tmp_path / 'watch.yaml'
    _write_config(config)
    watch = mocker.patch.object(_cli, '_watch')

    err = fail(capsys, '--config', config)

    assert 'a Pub/Sub source needs --state' in err
    watch.assert_not_called()


def test_main__run__needs_the_pubsub_extra(
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
    mocker: MockerFixture,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    config = tmp_path / 'watch.yaml'
    _write_config(config)
    mocker.patch.dict(sys.modules, {'botwatch._adc': None})  # as if not installed
    monkeypatch.delattr(botwatch, '_adc', raising=False)
    watch = mocker.patch.object(_cli, '_watch')

    err = fail(capsys, '--config', config, '--state', tmp_path / 'state.yaml')

    assert "needs botwatch's pubsub extra" in err
    watch.assert_not_called()


def test_main__run__reports_and_acknowledges_messages(
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
    mocker: MockerFixture,
) -> None:
    config = tmp_path / 'watch.yaml'
    _write_config(config, quiet_timeout='5s')
    state = tmp_path / 'state.yaml'
    fake = create_fake()
    message_id = fake.publish_message(encode({'state': 'open'}), {'type': 'alert'})
    mocker.patch.object(_pubsub, 'PubSubClient', return_value=fake.create_client())

    out, _ = invoke(capsys, '--config', config, '--state', state)

    [record] = [json.loads(line) for line in out.splitlines()]
    assert record['source'] == KEY
    assert record['event']['type'] == 'pubsub.message_received'
    assert record['event']['id'] == message_id
    assert record['event']['attributes'] == {'type': 'alert'}
    assert record['event']['data'] == {'state': 'open'}
    assert 'error' not in record['event']
    assert fake.acked_messages == [message_id]
    saved = _state.StateFile.load(state).sources[KEY]
    assert isinstance(saved, pubsub.PubSubState)
    assert list(saved.seen) == [message_id]
