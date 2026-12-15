"""What the Google Cloud API clients share: the headers that authorize their
calls, the errors getting them raises, and reading Google's responses. It
doesn't import ``google-auth``, so code that handles these errors doesn't need
the ``gcp`` extra."""

import email.utils
import httpx
import pydantic
from collections.abc import Awaitable
from collections.abc import Mapping
from datetime import datetime
from datetime import timezone
from typing import Protocol

MAX_AUTH_FAILURES = 3
"""How many authentication failures in a row fail a source or the doorbell:
401s, each refreshing the credentials, missing credentials, and, for a
``gcp_iam`` source, rejected refreshes."""


class GetHeaders(Protocol):  # pylint: disable=too-few-public-methods
    """Returns the headers that authorize a call to a Google Cloud API:
    ``Authorization``, and a quota project when the credentials name one. It
    refreshes them as needed, and at once when asked to ``refresh``, such as
    after the API has rejected them. It raises :class:`CredentialsError`."""

    def __call__(self, *, refresh: bool = False) -> Awaitable[Mapping[str, str]]: ...


class CredentialsError(Exception):
    """Credentials couldn't be had, such as when a refresh failed."""


class MissingCredentialsError(CredentialsError):
    """No credentials were found."""


class CredentialsUnreachableError(CredentialsError):
    """The credentials couldn't be refreshed for a network failure, such as
    an unreachable token endpoint."""


class _Error(pydantic.BaseModel):
    message: str = ''


class _ErrorBody(pydantic.BaseModel):
    error: _Error = _Error()


def describe_error(response: httpx.Response) -> str:
    """The message in an error response, or its status line when the body
    isn't Google's JSON, as for an HTML page from a front end."""
    try:
        message = _ErrorBody.model_validate_json(
            response.content or b'{}'
        ).error.message
    except pydantic.ValidationError:
        message = response.reason_phrase
    return f'HTTP {response.status_code}: {message}'


def read_date(response: httpx.Response) -> datetime | None:
    """The response's ``Date``, if it has one that parses."""
    header = response.headers.get('Date')
    try:
        date = (
            email.utils.parsedate_to_datetime(header).astimezone(timezone.utc)
            if header is not None
            else None
        )
    except TypeError, ValueError:
        date = None
    return date
