"""Google Cloud credentials from Application Default Credentials. Needs the
``gcp`` extra, so only a config that reads Google Cloud imports this."""

import asyncio
import google.auth
import google.auth.credentials
import google.auth.exceptions
from . import _gcp
from collections.abc import Mapping
from collections.abc import Sequence
from google.auth.transport import requests as auth_requests


def get_headers_getter(scopes: Sequence[str]) -> _gcp.GetHeaders:
    """A getter for the headers that authorize a call, for ``scopes``, with
    whatever credentials ADC finds: the token, and the quota project they
    name, if any. They're looked up on first use and refreshed in a thread,
    since ``google-auth`` works synchronously. Credentials that can't be found
    raise :class:`~botwatch._gcp.MissingCredentialsError`, and the next call
    looks for them again; a refresh that fails for a network failure raises
    :class:`~botwatch._gcp.CredentialsUnreachableError`; and any other
    failure, such as a rejected refresh, raises
    :class:`~botwatch._gcp.CredentialsError`."""
    lock = asyncio.Lock()
    found: list[google.auth.credentials.Credentials] = []

    async def get_headers(*, refresh: bool = False) -> Mapping[str, str]:
        headers: dict[str, str] = {}
        try:
            async with lock:
                if not found:
                    credentials, _project = await asyncio.to_thread(
                        google.auth.default,
                        scopes=list(scopes),
                    )
                    found.append(credentials)
                if refresh or not found[0].valid:
                    await asyncio.to_thread(found[0].refresh, auth_requests.Request())
                found[0].apply(headers)  # type: ignore[no-untyped-call]  # untyped upstream
        except google.auth.exceptions.DefaultCredentialsError as error:
            raise _gcp.MissingCredentialsError(f'credentials: {error}') from error
        except google.auth.exceptions.TransportError as error:
            raise _gcp.CredentialsUnreachableError(f'credentials: {error}') from error
        except google.auth.exceptions.GoogleAuthError as error:
            raise _gcp.CredentialsError(f'credentials: {error}') from error
        return headers

    return get_headers
