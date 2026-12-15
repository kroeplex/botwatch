"""Google Cloud credentials in tests."""

from botwatch import _gcp
from typing import Protocol


class _Credentialed(Protocol):  # pylint: disable=too-few-public-methods
    """A fake whose credentials go missing and are refreshed."""

    refreshes: int
    """How many times its credentials have been refreshed."""

    missing_credentials: int
    """How many more times its credentials can't be found."""


def create_get_headers(fake: _Credentialed) -> _gcp.GetHeaders:
    """The credentials of a client of ``fake``: missing while it says so, and
    otherwise a test token."""

    async def get_headers(*, refresh: bool = False) -> dict[str, str]:
        fake.refreshes += refresh
        if fake.missing_credentials:
            fake.missing_credentials -= 1
            raise _gcp.MissingCredentialsError('credentials: none found')
        return {'Authorization': 'Bearer ya29.test'}

    return get_headers
