import google.auth
import google.auth.exceptions
import pytest
from botwatch import _adc
from botwatch import _pubsub
from pytest_mock import MockerFixture
from typing import Any


async def test_get_headers_getter__looks_again_for_missing_credentials(
    mocker: MockerFixture,
) -> None:
    credentials = mocker.Mock(valid=True)
    credentials.apply.side_effect = lambda headers: headers.update(
        {'Authorization': 'Bearer ya29.test'},
    )
    exceptions: Any = google.auth.exceptions  # untyped upstream
    default = mocker.patch.object(
        google.auth,
        'default',
        side_effect=[
            exceptions.DefaultCredentialsError('none found'),
            (credentials, 'my-project'),
        ],
    )
    get_headers = _adc.get_headers_getter()

    with pytest.raises(_pubsub.MissingCredentialsError, match='none found'):
        await get_headers()
    headers = await get_headers()

    assert headers == {'Authorization': 'Bearer ya29.test'}
    assert default.call_count == 2


async def test_get_headers_getter__refreshes_when_asked(mocker: MockerFixture) -> None:
    credentials = mocker.Mock(valid=True)
    mocker.patch.object(google.auth, 'default', return_value=(credentials, None))
    get_headers = _adc.get_headers_getter()

    await get_headers()
    await get_headers(refresh=True)

    credentials.refresh.assert_called_once()


async def test_get_headers_getter__fails_a_refresh_as_transient(
    mocker: MockerFixture,
) -> None:
    credentials = mocker.Mock(valid=False)
    exceptions: Any = google.auth.exceptions  # untyped upstream
    credentials.refresh.side_effect = exceptions.RefreshError('expired')
    mocker.patch.object(google.auth, 'default', return_value=(credentials, None))

    with pytest.raises(_pubsub.PubSubError, match='expired') as raised:
        await _adc.get_headers_getter()()

    assert not isinstance(raised.value, _pubsub.MissingCredentialsError)
