import pytest
from botwatch import slack
from botwatch.slack import _doorbells

_TS = '1785600002.000000'

_PARENT = '1785600001.000000'


_EDITED = '1785600003.000000'


def _ring(
    thread_ts: str | None = None,
    *,
    edited: str | None = None,
) -> dict[str, str]:
    thread = {'thread_ts': thread_ts} if thread_ts is not None else {}
    edit = {'edited': edited} if edited is not None else {}
    return {
        'botwatch': '1',
        'type': 'slack',
        'conversation': 'C0123456789',
        **thread,
        'ts': _TS,
        **edit,
    }


def _message(**fields: object) -> dict[str, object]:
    return {'type': 'message', 'channel': 'C0123456789', 'ts': _TS, **fields}


def _change(
    *,
    edited: str | None = _EDITED,
    previous: str | None = None,
    has_previous: bool = True,
    **fields: object,
) -> dict[str, object]:
    """A ``message_changed`` event, its message edited at ``edited`` and its
    previous message at ``previous``."""
    message = {
        'type': 'message',
        'ts': _TS,
        'text': 'after',
        **({'edited': {'user': 'U1', 'ts': edited}} if edited is not None else {}),
        **fields,
    }
    previous_message = {
        'type': 'message',
        'ts': _TS,
        'text': 'before',
        **({'edited': {'user': 'U1', 'ts': previous}} if previous is not None else {}),
        **fields,
    }
    return {
        'type': 'message',
        'subtype': 'message_changed',
        'channel': 'C0123456789',
        'ts': '1785600009.000000',
        'hidden': True,
        'message': message,
        **({'previous_message': previous_message} if has_previous else {}),
    }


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
        pytest.param(_message(subtype='message_changed'), [], id='change-malformed'),
        pytest.param(_change(), [_ring(edited=_EDITED)], id='edit'),
        pytest.param(
            _change(previous='1785600002.500000'),
            [_ring(edited=_EDITED)],
            id='edit-again',
        ),
        pytest.param(
            _change(has_previous=False),
            [_ring(edited=_EDITED)],
            id='edit-without-previous',
        ),
        pytest.param(
            _change(thread_ts=_PARENT),
            [_ring(_PARENT, edited=_EDITED)],
            id='edit-reply',
        ),
        pytest.param(
            _change(thread_ts=_PARENT, subtype='thread_broadcast'),
            [_ring(edited=_EDITED), _ring(_PARENT, edited=_EDITED)],
            id='edit-broadcast',
        ),
        pytest.param(_change(previous=_EDITED), [], id='unfurl'),
        pytest.param(_change(edited=None), [], id='never-edited'),
        pytest.param(_change(edited='soon'), [], id='edit-malformed'),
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


def test_parse_doorbell__reads_an_edit() -> None:
    attributes = slack.doorbells(_change())[0]

    assert _doorbells.parse_doorbell(attributes) == _doorbells.Ring(
        conversation='C0123456789',
        thread_ts=None,
        ts=_TS,
        edited=_EDITED,
    )


@pytest.mark.parametrize(
    ('ring', 'reported', 'is_answered'),
    [
        pytest.param(_doorbells.Ring('C1', None, _TS), {}, True, id='new-reached'),
        pytest.param(_doorbells.Ring('C1', None, _EDITED), {}, False, id='new-ahead'),
        pytest.param(
            _doorbells.Ring('C1', None, _TS, edited=_EDITED),
            {_TS: None},
            False,
            id='edit-unseen',
        ),
        pytest.param(
            _doorbells.Ring('C1', None, _TS, edited=_EDITED),
            {_TS: '1785600002.500000'},
            False,
            id='edit-older-seen',
        ),
        pytest.param(
            _doorbells.Ring('C1', None, _TS, edited=_EDITED),
            {_TS: _EDITED},
            True,
            id='edit-seen',
        ),
        pytest.param(
            _doorbells.Ring('C1', None, _TS, edited=_EDITED),
            {},
            True,
            id='edit-unwatched',
        ),
        pytest.param(
            _doorbells.Ring('C1', None, _EDITED, edited='1785600004.000000'),
            {},
            False,
            id='edit-ahead',
        ),
    ],
)
def test_Ring__is_answered(
    ring: _doorbells.Ring,
    reported: dict[str, str | None],
    is_answered: bool,
) -> None:
    assert ring.is_answered(_TS, reported) is is_answered


@pytest.mark.parametrize(
    'attributes',
    [
        pytest.param({**_ring(), 'botwatch': '2'}, id='unknown-version'),
        pytest.param({**_ring(), 'type': 'github'}, id='unknown-type'),
        pytest.param({**_ring(), 'ts': 'soon'}, id='malformed'),
        pytest.param({**_ring(), 'edited': 'soon'}, id='malformed-edit'),
        pytest.param({}, id='empty'),
    ],
)
def test_parse_doorbell__ignores_what_it_doesnt_know(
    attributes: dict[str, str],
) -> None:
    assert _doorbells.parse_doorbell(attributes) is None
