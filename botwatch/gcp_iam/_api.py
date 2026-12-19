"""A thin async client for reading a Google Cloud resource's IAM policy:
a project's through Resource Manager v3, and a bucket's through the Cloud
Storage JSON API."""

import asyncio
import http
import httpx
import logging
import pydantic
from .. import _gcp
from .. import _utils
from dataclasses import InitVar
from dataclasses import dataclass
from dataclasses import field
from datetime import datetime
from datetime import timezone
from typing import Self

SCOPE = 'https://www.googleapis.com/auth/cloud-platform'
"""The OAuth scope the client's credentials need. The caller's IAM
permissions, not the scope, limit what it reads."""

_RESOURCE_MANAGER_URL = 'https://cloudresourcemanager.googleapis.com/v3/'

_STORAGE_URL = 'https://storage.googleapis.com/storage/v1/'

_POLICY_VERSION = 3
"""The policy version asked for, the one that returns conditional bindings
whole."""

_TIMEOUT = httpx.Timeout(30.0)

_TRANSIENT_STATUSES = frozenset(
    {http.HTTPStatus.REQUEST_TIMEOUT, http.HTTPStatus.TOO_MANY_REQUESTS},
)

_logger = logging.getLogger(__name__)


class IamError(Exception):
    """A call failed in a way retrying won't fix, such as a permission denied
    or a missing bucket, or the API answered with nonsense."""

    def __init__(self, message: str, *, status: int | None = None) -> None:
        super().__init__(message)
        self.status = status
        """The HTTP status of an error response; ``None`` for anything else."""


class PolicyCondition(pydantic.BaseModel):
    """A binding's condition, as the API returns it, reduced to the fields
    botwatch reads."""

    model_config = pydantic.ConfigDict(frozen=True)

    title: str = ''

    expression: str


class PolicyBinding(pydantic.BaseModel):
    """A role, the principals that hold it, and the condition it's under, if
    any, as the API returns it."""

    model_config = pydantic.ConfigDict(frozen=True)

    role: str

    members: tuple[str, ...] = ()

    condition: PolicyCondition | None = None


class Policy(pydantic.BaseModel):
    """A resource's IAM policy, reduced to its bindings and ``etag``; audit
    configs are ignored."""

    model_config = pydantic.ConfigDict(frozen=True)

    etag: str = ''
    """Changes on every write to the policy."""

    bindings: tuple[PolicyBinding, ...] = ()

    answered_at: datetime = pydantic.Field(
        default_factory=lambda: datetime.now(timezone.utc),
    )
    """When the API answered, by its response's ``Date``, or else by the local
    clock."""


def _is_transient(outcome: _utils.http.Outcome) -> bool:
    """Whether an attempt failed in a way worth retrying: a network error, a
    timeout, rate limiting, or a server error."""
    return isinstance(outcome, httpx.TransportError) or (
        outcome.status_code in _TRANSIENT_STATUSES
        or outcome.status_code >= http.HTTPStatus.INTERNAL_SERVER_ERROR
    )


def _get_retry_delay(_outcome: _utils.http.Outcome, backoff: float) -> float:
    return backoff


def _join(base_url: str, path: str) -> str:
    """``path`` under ``base_url``, whether or not that ends in a slash, as
    httpx joins a client's base URL with a request's path."""
    return base_url.removesuffix('/') + '/' + path


def _parse_policy(response: httpx.Response) -> Policy:
    try:
        policy = Policy.model_validate_json(response.content)
    except pydantic.ValidationError as error:
        raise IamError(f'{response.request.url.path}: {error}') from error
    date = _gcp.read_date(response)
    return (
        policy.model_copy(update={'answered_at': date}) if date is not None else policy
    )


@dataclass
class IamClient:
    """An async client for reading IAM policies.

    Use it as an async context manager. Transient failures, meaning HTTP 408,
    429 and 5xx and network errors, a refresh's included, are retried without
    limit, each retry logged as a warning. An authentication failure, a 401,
    missing credentials or a rejected refresh, is tried again, after a 401
    with the credentials refreshed, and raises on the
    :data:`~botwatch._gcp.MAX_AUTH_FAILURES`\\ th in a row. Any other error
    raises :class:`IamError`.
    """

    get_headers: _gcp.GetHeaders

    transport: InitVar[httpx.AsyncBaseTransport | None] = None
    """Replaces the network, e.g. with :class:`httpx.MockTransport` in tests."""

    resource_manager_url: InitVar[str | None] = None
    """Resource Manager's base URL in place of Google's, such as a test's
    fake."""

    storage_url: InitVar[str | None] = None
    """The Cloud Storage JSON API's base URL in place of Google's, such as a
    test's fake."""

    _http: httpx.AsyncClient = field(init=False)

    _resource_manager_url: str = field(init=False)

    _storage_url: str = field(init=False)

    def __post_init__(
        self,
        transport: httpx.AsyncBaseTransport | None,
        resource_manager_url: str | None,
        storage_url: str | None,
    ) -> None:
        self._http = httpx.AsyncClient(timeout=_TIMEOUT, transport=transport)
        self._resource_manager_url = (
            resource_manager_url
            if resource_manager_url is not None
            else _RESOURCE_MANAGER_URL
        )
        self._storage_url = storage_url if storage_url is not None else _STORAGE_URL

    async def __aenter__(self) -> Self:
        return self

    async def __aexit__(self, *exc_info: object) -> None:
        await self._http.aclose()

    def _build_request(
        self,
        resource: str,
        headers: dict[str, str],
    ) -> httpx.Request:
        """The getIamPolicy request for ``resource``, by its collection."""
        collection, _, name = resource.partition('/')
        if collection == 'projects':
            request = self._http.build_request(
                'POST',
                _join(self._resource_manager_url, f'{resource}:getIamPolicy'),
                json={'options': {'requestedPolicyVersion': _POLICY_VERSION}},
                headers=headers,
            )
        elif collection == 'buckets':
            request = self._http.build_request(
                'GET',
                _join(self._storage_url, f'b/{name}/iam'),
                params={'optionsRequestedPolicyVersion': str(_POLICY_VERSION)},
                headers=headers,
            )
        else:
            raise ValueError(f'not a project or a bucket: {resource}')
        return request

    async def _try_authorized(
        self,
        resource: str,
        *,
        refresh: bool,
    ) -> httpx.Response | _gcp.CredentialsError:
        """One authorized call, retried until it doesn't fail transiently, or
        why it couldn't be authorized."""
        try:
            headers = dict(await self.get_headers(refresh=refresh))
        except _gcp.CredentialsError as error:
            outcome: httpx.Response | _gcp.CredentialsError = error
        else:
            outcome = await _utils.http.send_until_settled(
                self._http,
                self._build_request(resource, headers),
                is_transient=_is_transient,
                get_retry_delay=_get_retry_delay,
                logger=_logger,
            )
        return outcome

    async def fetch_policy(self, resource: str) -> Policy:
        """The IAM policy of ``resource``, ``projects/<project-id>`` or
        ``buckets/<bucket>``, with its conditional bindings whole."""
        failures = 0
        backoff = _utils.http.INITIAL_BACKOFF
        outcome = await self._try_authorized(resource, refresh=False)
        while not isinstance(outcome, httpx.Response) or (
            outcome.status_code == http.HTTPStatus.UNAUTHORIZED
        ):
            # A refresh that couldn't reach the network is transient.
            if not isinstance(outcome, _gcp.CredentialsUnreachableError):
                failures += 1
            reason = (
                _gcp.describe_error(outcome)
                if isinstance(outcome, httpx.Response)
                else str(outcome)
            )
            if failures == _gcp.MAX_AUTH_FAILURES:
                raise IamError(
                    f'{resource}: {reason}',
                    status=(
                        outcome.status_code
                        if isinstance(outcome, httpx.Response)
                        else None
                    ),
                )
            _logger.warning('%s: %s; retrying in %.1fs', resource, reason, backoff)
            await asyncio.sleep(backoff)
            backoff = min(backoff * 2, _utils.http.MAX_BACKOFF)
            outcome = await self._try_authorized(
                resource,
                refresh=isinstance(outcome, httpx.Response),
            )
        if outcome.is_error:
            raise IamError(
                f'{resource}: {_gcp.describe_error(outcome)}',
                status=outcome.status_code,
            )
        return _parse_policy(outcome)
