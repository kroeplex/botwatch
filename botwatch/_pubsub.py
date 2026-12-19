"""A thin async client for the parts of the Pub/Sub REST API that botwatch
uses: reading and creating a subscription, pulling, acknowledging and setting
acknowledgement deadlines."""

import asyncio
import httpx
import pydantic
from . import _gcp
from collections.abc import Sequence
from dataclasses import InitVar
from dataclasses import dataclass
from dataclasses import field
from datetime import datetime
from datetime import timedelta
from typing import Self

_BASE_URL = 'https://pubsub.googleapis.com/v1/'

_TIMEOUT = httpx.Timeout(10.0, read=120.0)
"""Reads long enough to outlast a pull that Pub/Sub holds open until a message
arrives, for which it documents no bound."""

DEFAULT_MAX_MESSAGES = 100

SCOPE = 'https://www.googleapis.com/auth/pubsub'
"""The OAuth scope the client's credentials need."""


class PubSubError(Exception):
    """Pub/Sub answered with an error or with nonsense, or couldn't be
    reached."""

    def __init__(self, message: str, *, status: int | None = None) -> None:
        super().__init__(message)
        self.status = status
        """The HTTP status of an error response; ``None`` for anything else."""


class PubSubTimeout(PubSubError):
    """A call outlasted its timeout, such as a pull that hung."""


class MissingCredentialsError(PubSubError):
    """No credentials were found."""


@dataclass
class Outage:
    """How long calls to Pub/Sub have kept failing, to tell a blip from a
    subscription that's down."""

    _since: float | None = None
    """When the calls began failing, by the event loop's clock."""

    def fail(self, error: PubSubError, started: float) -> float:
        """Notes a call that began at ``started``, by the event loop's clock,
        and failed with ``error``, and returns for how many seconds calls have
        been failing. A call that timed out, such as a pull that hung, was
        failing from when it began."""
        now = asyncio.get_running_loop().time()
        if self._since is None:
            self._since = started if isinstance(error, PubSubTimeout) else now
        return now - self._since

    def end(self) -> None:
        """Notes a call that succeeded."""
        self._since = None


class Subscription(pydantic.BaseModel):
    """A subscription, reduced to the fields botwatch reads."""

    model_config = pydantic.ConfigDict(frozen=True)

    name: str

    topic: str

    dead_letter_policy: dict[str, object] | None = pydantic.Field(
        default=None,
        alias='deadLetterPolicy',
    )
    """Where messages delivered too often go, if anywhere. With one, every
    delivery, a message handed back included, counts as an attempt."""

    date: datetime | None = None
    """Pub/Sub's clock as it answered, from the response's ``Date`` header,
    if it had one."""


class _Message(pydantic.BaseModel):
    message_id: str = pydantic.Field(alias='messageId')

    publish_time: datetime = pydantic.Field(alias='publishTime')

    data: pydantic.Base64Bytes = b''

    attributes: dict[str, str] = {}


class ReceivedMessage(pydantic.BaseModel):
    """A message as a pull returns it."""

    model_config = pydantic.ConfigDict(frozen=True)

    ack_id: str = pydantic.Field(alias='ackId')

    message: _Message

    @property
    def message_id(self) -> str:
        return self.message.message_id

    @property
    def publish_time(self) -> datetime:
        return self.message.publish_time

    @property
    def data(self) -> bytes:
        """The payload, decoded from base64."""
        return self.message.data

    @property
    def attributes(self) -> dict[str, str]:
        return self.message.attributes


class _PullResponse(pydantic.BaseModel):
    received_messages: tuple[ReceivedMessage, ...] = pydantic.Field(
        default=(),
        alias='receivedMessages',
    )


def _to_seconds(duration: timedelta) -> str:
    return f'{int(duration.total_seconds())}s'


def _parse[ModelT: pydantic.BaseModel](
    model: type[ModelT],
    response: httpx.Response,
) -> ModelT:
    try:
        parsed = model.model_validate_json(response.content)
    except pydantic.ValidationError as error:
        raise PubSubError(f'{response.request.url.path}: {error}') from error
    return parsed


def _parse_subscription(response: httpx.Response) -> Subscription:
    return _parse(Subscription, response).model_copy(
        update={'date': _gcp.read_date(response)},
    )


@dataclass
class PubSubClient:
    """An async client for the Pub/Sub REST API.

    Use it as an async context manager. It doesn't retry: its callers decide
    for themselves how long to keep trying. It raises only
    :class:`PubSubError`. After Pub/Sub rejects the credentials, with a 401,
    its next call refreshes them first.
    """

    get_headers: _gcp.GetHeaders

    transport: InitVar[httpx.AsyncBaseTransport | None] = None
    """Replaces the network, e.g. with :class:`httpx.MockTransport` in tests."""

    base_url: InitVar[str | None] = None
    """The REST API's base URL in place of Google's, such as a test's fake."""

    _http: httpx.AsyncClient = field(init=False)

    _is_rejected: bool = field(default=False, init=False)
    """Whether Pub/Sub last rejected the credentials."""

    def __post_init__(
        self,
        transport: httpx.AsyncBaseTransport | None,
        base_url: str | None,
    ) -> None:
        self._http = httpx.AsyncClient(
            base_url=base_url if base_url is not None else _BASE_URL,
            timeout=_TIMEOUT,
            transport=transport,
        )

    async def __aenter__(self) -> Self:
        return self

    async def __aexit__(self, *exc_info: object) -> None:
        await self._http.aclose()

    async def _send(
        self,
        method: str,
        path: str,
        body: object = None,
        *,
        allow_not_found: bool = False,
    ) -> httpx.Response | None:
        """Sends one request, returning its response, or ``None`` for a 404 when
        ``allow_not_found``."""
        refresh, self._is_rejected = self._is_rejected, False
        try:
            headers = dict(await self.get_headers(refresh=refresh))
        except _gcp.MissingCredentialsError as error:
            raise MissingCredentialsError(str(error)) from error
        except _gcp.CredentialsError as error:
            raise PubSubError(str(error)) from error
        try:
            response = await self._http.request(
                method,
                path,
                json=body,
                headers=headers,
            )
        except httpx.TimeoutException as error:
            raise PubSubTimeout(f'{method} {path}: {error!r}') from error
        except httpx.TransportError as error:
            raise PubSubError(f'{method} {path}: {error!r}') from error
        self._is_rejected = (
            self._is_rejected or response.status_code == httpx.codes.UNAUTHORIZED
        )
        if response.status_code == httpx.codes.NOT_FOUND and allow_not_found:
            result = None
        elif response.is_error:
            raise PubSubError(
                f'{method} {path}: {_gcp.describe_error(response)}',
                status=response.status_code,
            )
        else:
            result = response
        return result

    async def get_subscription(self, name: str) -> Subscription | None:
        """The subscription, or ``None`` if it doesn't exist."""
        response = await self._send('GET', name, allow_not_found=True)
        return _parse_subscription(response) if response is not None else None

    async def create_subscription(
        self,
        name: str,
        *,
        topic: str,
        ack_deadline: timedelta,
        message_retention: timedelta,
        expire_after: timedelta,
    ) -> Subscription:
        """Creates the subscription on ``topic``, without a filter."""
        response = await self._send(
            'PUT',
            name,
            {
                'topic': topic,
                'ackDeadlineSeconds': int(ack_deadline.total_seconds()),
                'messageRetentionDuration': _to_seconds(message_retention),
                'expirationPolicy': {'ttl': _to_seconds(expire_after)},
            },
        )
        assert response is not None
        return _parse_subscription(response)

    async def pull(
        self,
        name: str,
        *,
        max_messages: int = DEFAULT_MAX_MESSAGES,
        return_immediately: bool = False,
    ) -> tuple[ReceivedMessage, ...]:
        """Up to ``max_messages`` of the messages waiting on the subscription,
        which Pub/Sub may hold the request open for until one arrives, unless
        told to ``return_immediately``; possibly none."""
        response = await self._send(
            'POST',
            f'{name}:pull',
            {
                'maxMessages': max_messages,
                **({'returnImmediately': True} if return_immediately else {}),
            },
        )
        assert response is not None
        return _parse(_PullResponse, response).received_messages

    async def acknowledge(self, name: str, ack_ids: Sequence[str]) -> None:
        if ack_ids:
            await self._send('POST', f'{name}:acknowledge', {'ackIds': list(ack_ids)})

    async def modify_ack_deadline(
        self,
        name: str,
        ack_ids: Sequence[str],
        deadline: timedelta,
    ) -> None:
        """Sets the messages' acknowledgement deadline to ``deadline`` from
        now; ``0s`` hands them back for Pub/Sub to deliver again at once."""
        if ack_ids:
            await self._send(
                'POST',
                f'{name}:modifyAckDeadline',
                {
                    'ackIds': list(ack_ids),
                    'ackDeadlineSeconds': int(deadline.total_seconds()),
                },
            )
