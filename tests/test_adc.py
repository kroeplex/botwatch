import dataclasses
import google.auth
import google.auth.exceptions
import http.server
import json
import pytest
import threading
import urllib.parse
from botwatch import _adc
from botwatch import _gcp
from collections.abc import Iterator
from cryptography.hazmat.primitives import serialization
from cryptography.hazmat.primitives.asymmetric import rsa
from pathlib import Path
from pytest_mock import MockerFixture
from typing import Any

_SCOPE = 'https://www.googleapis.com/auth/cloud-platform'

_GRANTED_TOKEN = 'ya29.granted'


@dataclasses.dataclass(frozen=True)
class _TokenEndpoint:
    """An OAuth token endpoint on a local port, which grants every request."""

    uri: str

    forms: list[dict[str, list[str]]]
    """Each request's form, in order."""


@pytest.fixture(name='token_endpoint')
def _serve_token_endpoint() -> Iterator[_TokenEndpoint]:
    forms: list[dict[str, list[str]]] = []

    class Handler(http.server.BaseHTTPRequestHandler):
        def do_POST(self) -> None:  # pylint: disable=invalid-name
            length = int(self.headers['Content-Length'])
            forms.append(urllib.parse.parse_qs(self.rfile.read(length).decode()))
            body = json.dumps(
                {'access_token': _GRANTED_TOKEN, 'expires_in': 3600},
            ).encode()
            self.send_response(200)
            self.send_header('Content-Type', 'application/json')
            self.send_header('Content-Length', str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    server = http.server.HTTPServer(('127.0.0.1', 0), Handler)
    thread = threading.Thread(target=server.serve_forever)
    thread.start()
    try:
        yield _TokenEndpoint(
            uri=f'http://127.0.0.1:{server.server_port}/token',
            forms=forms,
        )
    finally:
        server.shutdown()
        thread.join()
        server.server_close()


def _write_service_account_key(path: Path, *, token_uri: str) -> None:
    """Writes a service account key file, with a new private key, whose tokens
    come from ``token_uri``."""
    private_key = rsa.generate_private_key(public_exponent=65537, key_size=2048)
    path.write_text(
        json.dumps(
            {
                'type': 'service_account',
                'project_id': 'my-project',
                'private_key_id': 'test-key',
                'private_key': private_key.private_bytes(
                    serialization.Encoding.PEM,
                    serialization.PrivateFormat.PKCS8,
                    serialization.NoEncryption(),
                ).decode(),
                'client_email': 'botwatch@my-project.iam.gserviceaccount.com',
                'client_id': '1',
                'token_uri': token_uri,
            },
        ),
    )


async def test_get_headers_getter__gets_a_service_accounts_token_from_its_token_uri(
    token_endpoint: _TokenEndpoint,
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    key_file = tmp_path / 'service-account.json'
    _write_service_account_key(key_file, token_uri=token_endpoint.uri)
    monkeypatch.setenv('GOOGLE_APPLICATION_CREDENTIALS', str(key_file))

    headers = await _adc.get_headers_getter([_SCOPE])()

    assert headers == {'authorization': f'Bearer {_GRANTED_TOKEN}'}
    [form] = token_endpoint.forms
    assert form['grant_type'] == ['urn:ietf:params:oauth:grant-type:jwt-bearer']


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
    get_headers = _adc.get_headers_getter([_SCOPE])

    with pytest.raises(_gcp.MissingCredentialsError, match='none found'):
        await get_headers()
    headers = await get_headers()

    assert headers == {'Authorization': 'Bearer ya29.test'}
    assert default.call_count == 2


async def test_get_headers_getter__refreshes_when_asked(mocker: MockerFixture) -> None:
    credentials = mocker.Mock(valid=True)
    mocker.patch.object(google.auth, 'default', return_value=(credentials, None))
    get_headers = _adc.get_headers_getter([_SCOPE])

    await get_headers()
    await get_headers(refresh=True)

    credentials.refresh.assert_called_once()


async def test_get_headers_getter__raises_a_failed_refresh(
    mocker: MockerFixture,
) -> None:
    credentials = mocker.Mock(valid=False)
    exceptions: Any = google.auth.exceptions  # untyped upstream
    credentials.refresh.side_effect = exceptions.RefreshError('expired')
    mocker.patch.object(google.auth, 'default', return_value=(credentials, None))

    with pytest.raises(_gcp.CredentialsError, match='expired') as raised:
        await _adc.get_headers_getter([_SCOPE])()

    assert not isinstance(raised.value, _gcp.MissingCredentialsError)


async def test_get_headers_getter__raises_an_unreachable_refresh(
    mocker: MockerFixture,
) -> None:
    credentials = mocker.Mock(valid=False)
    exceptions: Any = google.auth.exceptions  # untyped upstream
    credentials.refresh.side_effect = exceptions.TransportError('unreachable')
    mocker.patch.object(google.auth, 'default', return_value=(credentials, None))

    with pytest.raises(_gcp.CredentialsUnreachableError, match='unreachable'):
        await _adc.get_headers_getter([_SCOPE])()


async def test_get_headers_getter__asks_for_its_scopes(mocker: MockerFixture) -> None:
    credentials = mocker.Mock(valid=True)
    default = mocker.patch.object(
        google.auth,
        'default',
        return_value=(credentials, None),
    )

    await _adc.get_headers_getter([_SCOPE])()

    default.assert_called_once_with(scopes=[_SCOPE])
