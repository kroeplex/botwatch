import pytest
from botwatch import slack
from botwatch.slack import _doorbells

_TS = '1785600002.000000'

_PARENT = '1785600001.000000'


def _ring(thread_ts: str | None = None) -> dict[str, str]:
    thread = {'thread_ts': thread_ts} if thread_ts is not None else {}
    return {
        'botwatch': '1',
        'type': 'slack',
        'conversation': 'C0123456789',
        **thread,
        'ts': _TS,
    }


def _message(**fields: object) -> dict[str, object]:
    return {'type': 'message', 'channel': 'C0123456789', 'ts': _TS, **fields}


@pytest.mark.parametrize(
    ('event', 'rings'),
    [
        pytest.param(_message(), [_ring()], id='top-level'),
        pytest.param(_message(subtype='bot_message'), [_ring()], id='bot'),
        pytest.param(_message(thread_ts=_TS), [_ring()], id='parent'),
        pytest.param(_message(thread_ts=_PARENT), [_ring(_PARENT)], id='reply'),
        pytest.param(
            _message(thread_ts=_PARENT, subtype='thread_broadcast'),
            [_ring(), _ring(_PARENT)],
            id='broadcast',
        ),
        pytest.param(_message(subtype='message_changed'), [], id='edit'),
        pytest.param(_message(subtype='message_deleted'), [], id='deletion'),
        pytest.param(_message(subtype='message_replied'), [], id='replied'),
        pytest.param({**_message(), 'type': 'reaction_added'}, [], id='not-a-message'),
        pytest.param(_message(ts='soon'), [], id='malformed'),
    ],
)
def test_doorbells(event: dict[str, object], rings: list[dict[str, str]]) -> None:
    assert slack.doorbells(event) == rings


def test_parse_doorbell__reads_what_doorbells_writes() -> None:
    attributes = slack.doorbells(_message(thread_ts=_PARENT))[0]

    assert _doorbells.parse_doorbell({**attributes, 'extra': 'ignored'}) == (
        _doorbells.Ring(conversation='C0123456789', thread_ts=_PARENT, ts=_TS)
    )


@pytest.mark.parametrize(
    'attributes',
    [
        pytest.param({**_ring(), 'botwatch': '2'}, id='unknown-version'),
        pytest.param({**_ring(), 'type': 'github'}, id='unknown-type'),
        pytest.param({**_ring(), 'ts': 'soon'}, id='malformed'),
        pytest.param({}, id='empty'),
    ],
)
def test_parse_doorbell__ignores_what_it_doesnt_know(
    attributes: dict[str, str],
) -> None:
    assert _doorbells.parse_doorbell(attributes) is None
