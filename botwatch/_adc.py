"""Pub/Sub access tokens from Application Default Credentials. Needs the
``pubsub`` extra, so only a config with a doorbell imports this."""

import asyncio
import google.auth
import google.auth.credentials
import google.auth.exceptions
from . import _pubsub
from google.auth.transport import requests as auth_requests

_SCOPE = 'https://www.googleapis.com/auth/pubsub'


def get_token_getter() -> _pubsub.GetToken:
    """A token getter for whatever credentials ADC finds, looked up on first
    use and refreshed in a thread, since ``google-auth`` works synchronously.
    Any failure raises :class:`~botwatch._pubsub.PubSubError`, so that the
    doorbell counts as down rather than the run failing."""
    lock = asyncio.Lock()
    found: list[google.auth.credentials.Credentials] = []

    async def get_token() -> str:
        try:
            async with lock:
                if not found:
                    credentials, _project = await asyncio.to_thread(
                        google.auth.default,
                        scopes=[_SCOPE],
                    )
                    found.append(credentials)
                if not found[0].valid:
                    await asyncio.to_thread(found[0].refresh, auth_requests.Request())
        except google.auth.exceptions.GoogleAuthError as error:
            raise _pubsub.PubSubError(f'credentials: {error}') from error
        token = found[0].token
        assert isinstance(token, str)
        return token

    return get_token
