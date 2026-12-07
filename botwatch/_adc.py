"""Pub/Sub credentials from Application Default Credentials. Needs the
``pubsub`` extra, so only a config that reads Pub/Sub imports this."""

import asyncio
import google.auth
import google.auth.credentials
import google.auth.exceptions
from . import _pubsub
from collections.abc import Mapping
from google.auth.transport import requests as auth_requests

_SCOPE = 'https://www.googleapis.com/auth/pubsub'


def get_headers_getter() -> _pubsub.GetHeaders:
    """A getter for the headers that authorize a call with whatever
    credentials ADC finds: the token, and the quota project they name, if any.
    They're looked up on first use and refreshed in a thread, since
    ``google-auth`` works synchronously. Credentials that can't be found
    raise :class:`~botwatch._pubsub.MissingCredentialsError`, which trying
    again won't fix; any other failure, such as a failed refresh, raises
    :class:`~botwatch._pubsub.PubSubError`, which it might."""
    lock = asyncio.Lock()
    found: list[google.auth.credentials.Credentials] = []

    async def get_headers(*, refresh: bool = False) -> Mapping[str, str]:
        headers: dict[str, str] = {}
        try:
            async with lock:
                if not found:
                    credentials, _project = await asyncio.to_thread(
                        google.auth.default,
                        scopes=[_SCOPE],
                    )
                    found.append(credentials)
                if refresh or not found[0].valid:
                    await asyncio.to_thread(found[0].refresh, auth_requests.Request())
                found[0].apply(headers)  # type: ignore[no-untyped-call]  # untyped upstream
        except google.auth.exceptions.DefaultCredentialsError as error:
            raise _pubsub.MissingCredentialsError(f'credentials: {error}') from error
        except google.auth.exceptions.GoogleAuthError as error:
            raise _pubsub.PubSubError(f'credentials: {error}') from error
        return headers

    return get_headers
