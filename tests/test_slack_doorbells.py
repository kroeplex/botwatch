import pytest
from botwatch.slack import _doorbells

_TS = '1785600002.000000'

_PARENT = '1785600001.000000'


_EDITED = '1785600003.000000'


def _ring(thread_ts: str | None = None) -> dict[str, str]:
    thread = {'thread_ts': thread_ts} if thread_ts is not None else {}
    return {
        'botwatch': '1',
        'type': 'slack',
        'conversation': 'C0123456789',
        **thread,
        'ts': _TS,
    }


def test_parse_doorbell__ignores_unknown_attributes() -> None:
    assert _doorbells.parse_doorbell({**_ring(_PARENT), 'extra': 'ignored'}) == (
        _doorbells.Ring(conversation='C0123456789', thread_ts=_PARENT, ts=_TS)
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
