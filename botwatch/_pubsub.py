"""A thin async client for the parts of the Pub/Sub REST API that a doorbell
uses: reading and creating a subscription, pulling and acknowledging."""

import httpx
import pydantic
from collections.abc import Awaitable
from collections.abc import Callable
from collections.abc import Mapping
from collections.abc import Sequence
from dataclasses import InitVar
from dataclasses import dataclass
from dataclasses import field
from datetime import timedelta
from typing import Self

_BASE_URL = 'https://pubsub.googleapis.com/v1/'

_TIMEOUT = httpx.Timeout(10.0, read=120.0)
"""Reads long enough to outlast a pull that Pub/Sub holds open until a message
arrives, for which it documents no bound."""

_MAX_MESSAGES = 100

type GetHeaders = Callable[[], Awaitable[Mapping[str, str]]]
"""Returns the headers that authorize a call to Pub/Sub, refreshing them as
needed: ``Authorization``, and a quota project when the credentials name
one."""


class PubSubError(Exception):
    """Pub/Sub answered with an error or with nonsense, or couldn't be
    reached."""


class PubSubTimeout(PubSubError):
    """A call outlasted its timeout, such as a pull that hung."""


class _Error(pydantic.BaseModel):
    message: str = ''


class _ErrorBody(pydantic.BaseModel):
    error: _Error = _Error()


class Subscription(pydantic.BaseModel):
    """A subscription, reduced to the fields a doorbell reads."""

    model_config = pydantic.ConfigDict(frozen=True)

    name: str

    topic: str


class _Message(pydantic.BaseModel):
    attributes: dict[str, str] = {}


class ReceivedMessage(pydantic.BaseModel):
    """A message as a pull returns it."""

    model_config = pydantic.ConfigDict(frozen=True)

    ack_id: str = pydantic.Field(alias='ackId')

    message: _Message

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


def _describe_error(response: httpx.Response) -> str:
    """The message in an error response, or its status line when the body
    isn't Pub/Sub's JSON, as for an HTML page from a front end."""
    try:
        message = _ErrorBody.model_validate_json(
            response.content or b'{}'
        ).error.message
    except pydantic.ValidationError:
        message = response.reason_phrase
    return f'HTTP {response.status_code}: {message}'


def _parse[ModelT: pydantic.BaseModel](
    model: type[ModelT],
    response: httpx.Response,
) -> ModelT:
    try:
        parsed = model.model_validate_json(response.content)
    except pydantic.ValidationError as error:
        raise PubSubError(f'{response.request.url.path}: {error}') from error
    return parsed


@dataclass
class PubSubClient:
    """An async client for the Pub/Sub REST API.

    Use it as an async context manager. It doesn't retry: a doorbell decides
    for itself how long to keep trying. It raises only :class:`PubSubError`.
    """

    get_headers: GetHeaders

    transport: InitVar[httpx.AsyncBaseTransport | None] = None
    """Replaces the network, e.g. with :class:`httpx.MockTransport` in tests."""

    _http: httpx.AsyncClient = field(init=False)

    def __post_init__(self, transport: httpx.AsyncBaseTransport | None) -> None:
        self._http = httpx.AsyncClient(
            base_url=_BASE_URL,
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
        headers = dict(await self.get_headers())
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
        if response.status_code == httpx.codes.NOT_FOUND and allow_not_found:
            result = None
        elif response.is_error:
            raise PubSubError(f'{method} {path}: {_describe_error(response)}')
        else:
            result = response
        return result

    async def get_subscription(self, name: str) -> Subscription | None:
        """The subscription, or ``None`` if it doesn't exist."""
        response = await self._send('GET', name, allow_not_found=True)
        return _parse(Subscription, response) if response is not None else None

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
        return _parse(Subscription, response)

    async def pull(self, name: str) -> tuple[ReceivedMessage, ...]:
        """The messages waiting on the subscription, which Pub/Sub may hold
        the request open for until one arrives; possibly none."""
        response = await self._send(
            'POST',
            f'{name}:pull',
            {'maxMessages': _MAX_MESSAGES},
        )
        assert response is not None
        return _parse(_PullResponse, response).received_messages

    async def acknowledge(self, name: str, ack_ids: Sequence[str]) -> None:
        if ack_ids:
            await self._send('POST', f'{name}:acknowledge', {'ackIds': list(ack_ids)})
