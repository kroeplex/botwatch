"""A thin async client for the parts of the Slack Web API that botwatch reads."""

import asyncio
import collections
import http
import httpx
import logging
import pydantic
from .. import _utils
from . import _ts
from collections.abc import Iterable
from collections.abc import Mapping
from dataclasses import InitVar
from dataclasses import dataclass
from dataclasses import field
from datetime import datetime
from datetime import timedelta
from datetime import timezone
from typing import Self

_BASE_URL = 'https://slack.com/api/'

_PAGE_SIZE = 200

_TIMEOUT = httpx.Timeout(30.0)

_logger = logging.getLogger(__name__)


class SlackError(Exception):
    """Slack answered a call with ``"ok": false``."""

    def __init__(
        self,
        method: str,
        error: str,
    ) -> None:
        super().__init__(f'{method}: {error}')
        self.method = method
        self.error = error


class Edited(pydantic.BaseModel):
    """Slack's record of a message's last edit."""

    model_config = pydantic.ConfigDict(frozen=True)

    ts: _ts.SlackTs
    """The edit's own ``ts``."""


class Message(pydantic.BaseModel):
    """A message as ``conversations.history`` and ``conversations.replies``
    return it, reduced to the fields botwatch reads. See
    :class:`~botwatch.slack.MessagePosted` for their meanings."""

    model_config = pydantic.ConfigDict(frozen=True)

    ts: _ts.SlackTs
    thread_ts: _ts.SlackTs | None = None

    latest_reply: _ts.SlackTs | None = None
    """The ``ts`` of the thread's newest reply, on a parent with replies."""

    user: str | None = None
    bot_id: str | None = None
    username: str | None = None
    subtype: str | None = None
    text: str = ''

    edited: Edited | None = None
    """Its last edit, if it has been edited."""

    @property
    def edited_ts(self) -> _ts.SlackTs | None:
        """The ``ts`` of its last edit, if it has been edited."""
        return self.edited.ts if self.edited is not None else None

    @property
    def latest_ts(self) -> _ts.SlackTs:
        """The ``ts`` of its thread's newest reply, or its own when it has
        none."""
        return self.latest_reply or self.ts


class _ResponseMetadata(pydantic.BaseModel):
    next_cursor: str = ''


class _MessagesPage(pydantic.BaseModel):
    """One page of a ``conversations.history`` or ``conversations.replies``
    response."""

    ok: bool
    error: str = ''
    messages: tuple[Message, ...] = ()

    has_more: bool = True
    """Whether more messages remain. Assumed when Slack doesn't say, so a page
    is never mistaken for the whole history."""

    response_metadata: _ResponseMetadata = pydantic.Field(
        default_factory=_ResponseMetadata,
    )


@dataclass(frozen=True)
class RecentHistory:
    """A conversation's newest top-level messages, from one history page."""

    messages: tuple[Message, ...]
    """Oldest first."""

    is_complete: bool
    """Whether these are all of the conversation's top-level messages."""

    fetched_at: datetime | None = None
    """When its fetch began, by the local clock; ``None`` for one not
    fetched."""

    def covers(self, after: _ts.SlackTs) -> bool:
        """Whether every top-level message after ``after`` is here."""
        return self.is_complete or (
            bool(self.messages) and self.messages[0].ts <= after
        )

    def find(self, ts: _ts.SlackTs) -> Message | None:
        return next((message for message in self.messages if message.ts == ts), None)


@dataclass(frozen=True)
class ThreadStart:
    """A thread's first message, and the replies after a position that one
    ``conversations.replies`` page shows."""

    first: Message

    replies: tuple[Message, ...]
    """Oldest first."""


@dataclass(frozen=True)
class _CachedHistory:
    fetched_at: float
    """The event loop's clock when the fetch started."""

    history: RecentHistory


def _combine_message_pages(pages: Iterable[_MessagesPage]) -> list[Message]:
    """Merges pages into one list, oldest first, without duplicates.

    Slack pages history newest first, and a message can appear on both sides of
    a page boundary.
    """
    by_ts = {message.ts: message for page in pages for message in page.messages}
    return [by_ts[ts] for ts in sorted(by_ts)]


def _is_transient(outcome: _utils.http.Outcome) -> bool:
    """Whether an attempt failed in a way worth retrying: a network error, rate
    limiting, or a server error."""
    return isinstance(outcome, httpx.TransportError) or (
        outcome.status_code == http.HTTPStatus.TOO_MANY_REQUESTS
        or outcome.status_code >= http.HTTPStatus.INTERNAL_SERVER_ERROR
    )


def _get_retry_delay(
    outcome: _utils.http.Outcome,
    backoff: float,
) -> float:
    """Slack's ``Retry-After`` when it gave one, else the current backoff."""
    retry_after = (
        outcome.headers.get('Retry-After')
        if isinstance(outcome, httpx.Response)
        else None
    )
    return float(retry_after) if retry_after is not None else backoff


@dataclass
class SlackClient:
    """An async client for the Slack Web API, for one token.

    Use it as an async context manager. Transient failures, meaning rate
    limiting, server errors and network errors, are retried without limit,
    each logged as a warning. A Slack error response raises
    :class:`SlackError`.
    """

    token: InitVar[str]

    transport: InitVar[httpx.AsyncBaseTransport | None] = None
    """Replaces the network, e.g. with :class:`httpx.MockTransport` in tests."""

    base_url: InitVar[str | None] = None
    """The Web API's base URL in place of Slack's, such as a test's fake."""

    _http: httpx.AsyncClient = field(init=False)

    _recent_histories: dict[str, _CachedHistory] = field(
        init=False,
        default_factory=dict,
    )

    _recent_history_locks: collections.defaultdict[str, asyncio.Lock] = field(
        init=False,
        default_factory=lambda: collections.defaultdict(asyncio.Lock),
    )

    def __post_init__(
        self,
        token: str,
        transport: httpx.AsyncBaseTransport | None,
        base_url: str | None,
    ) -> None:
        self._http = httpx.AsyncClient(
            base_url=base_url if base_url is not None else _BASE_URL,
            headers={'Authorization': f'Bearer {token}'},
            timeout=_TIMEOUT,
            transport=transport,
        )

    async def __aenter__(self) -> Self:
        return self

    async def __aexit__(self, *exc_info: object) -> None:
        await self._http.aclose()

    async def _get_messages_page(
        self,
        method: str,
        params: Mapping[str, str],
    ) -> _MessagesPage:
        """Calls ``method`` until it doesn't fail transiently, and parses the
        page."""
        outcome = await _utils.http.send_until_settled(
            self._http,
            self._http.build_request('GET', method, params=params),
            is_transient=_is_transient,
            get_retry_delay=_get_retry_delay,
            logger=_logger,
        )
        outcome.raise_for_status()
        page = _MessagesPage.model_validate(outcome.json())
        if not page.ok:
            raise SlackError(method, page.error)
        return page

    async def _fetch_messages(
        self,
        method: str,
        **params: str,
    ) -> list[Message]:
        """Calls a paged messages method, following its cursor to the end."""
        first_page_params = {**params, 'limit': str(_PAGE_SIZE)}
        page = await self._get_messages_page(method, first_page_params)
        pages = [page]
        while page.response_metadata.next_cursor:
            page = await self._get_messages_page(
                method,
                {**first_page_params, 'cursor': page.response_metadata.next_cursor},
            )
            pages.append(page)
        return _combine_message_pages(pages)

    async def fetch_history(
        self,
        conversation: str,
        *,
        oldest: _ts.SlackTs,
    ) -> list[Message]:
        """A conversation's top-level messages after ``oldest``, oldest first."""
        return await self._fetch_messages(
            'conversations.history',
            channel=conversation,
            oldest=oldest,
        )

    async def fetch_replies(
        self,
        conversation: str,
        thread_ts: _ts.SlackTs,
        *,
        oldest: _ts.SlackTs,
        inclusive: bool = False,
    ) -> list[Message]:
        """A thread's replies after ``oldest``, or from it with ``inclusive``,
        oldest first, without the parent message Slack puts on every page."""
        messages = await self._fetch_messages(
            'conversations.replies',
            channel=conversation,
            ts=thread_ts,
            oldest=oldest,
            **({'inclusive': 'true'} if inclusive else {}),
        )
        return [message for message in messages if message.ts != thread_ts]

    async def fetch_thread_start(
        self,
        conversation: str,
        thread_ts: _ts.SlackTs,
        *,
        oldest: _ts.SlackTs,
    ) -> ThreadStart | None:
        """A thread's first message and its replies after ``oldest``, from one
        ``conversations.replies`` call, which is enough to confirm a reply, or
        ``None`` if the thread is gone."""
        try:
            page: _MessagesPage | None = await self._get_messages_page(
                'conversations.replies',
                {
                    'channel': conversation,
                    'ts': thread_ts,
                    'oldest': oldest,
                    'limit': str(_PAGE_SIZE),
                },
            )
        except SlackError as error:
            if error.error != 'thread_not_found':
                raise
            page = None
        messages = _combine_message_pages([page]) if page is not None else []
        first = next((message for message in messages if message.ts == thread_ts), None)
        return (
            ThreadStart(
                first=first,
                replies=tuple(
                    message
                    for message in messages
                    if message.ts != thread_ts and message.ts > oldest
                ),
            )
            if first is not None
            else None
        )

    async def fetch_message(
        self,
        conversation: str,
        ts: _ts.SlackTs,
    ) -> Message | None:
        """One top-level message, by its ``ts``, or ``None`` if it's gone."""
        page = await self._get_messages_page(
            'conversations.history',
            {'channel': conversation, 'latest': ts, 'inclusive': 'true', 'limit': '1'},
        )
        return next((message for message in page.messages if message.ts == ts), None)

    async def fetch_recent_history(
        self,
        conversation: str,
        *,
        max_age: timedelta,
        fetched_after: float | None = None,
    ) -> RecentHistory:
        """The conversation's newest top-level messages, fetched at most once per
        ``max_age`` however many sources ask, and, given ``fetched_after``, by
        the event loop's clock, by a fetch that began no earlier.

        Sources watching one conversation and its threads share this one call:
        a thread's parent carries ``latest_reply``, so a thread with no new
        replies costs no call of its own.
        """
        loop = asyncio.get_running_loop()
        # Judged from when the caller asked, so callers queued behind a slow
        # fetch share it rather than each fetching again.
        requested_at = loop.time()
        async with self._recent_history_locks[conversation]:
            cached = self._recent_histories.get(conversation)
            if (
                cached is None
                or requested_at - cached.fetched_at > max_age.total_seconds()
                or (fetched_after is not None and cached.fetched_at < fetched_after)
            ):
                fetched_at = loop.time()
                fetched_at_locally = datetime.now(timezone.utc)
                page = await self._get_messages_page(
                    'conversations.history',
                    {'channel': conversation, 'limit': str(_PAGE_SIZE)},
                )
                cached = _CachedHistory(
                    fetched_at=fetched_at,
                    history=RecentHistory(
                        messages=tuple(_combine_message_pages([page])),
                        is_complete=not page.has_more,
                        fetched_at=fetched_at_locally,
                    ),
                )
                self._recent_histories[conversation] = cached
        return cached.history

    async def fetch_latest_ts(self, conversation: str) -> _ts.SlackTs:
        """The ``ts`` of the conversation's newest top-level message, or
        ``EPOCH`` when it has none.

        Slack can return an empty page while more remain, so this follows the
        cursor until a page holds a message.
        """
        params = {'channel': conversation, 'limit': str(_PAGE_SIZE)}
        page = await self._get_messages_page('conversations.history', params)
        while not page.messages and page.response_metadata.next_cursor:
            page = await self._get_messages_page(
                'conversations.history',
                {**params, 'cursor': page.response_metadata.next_cursor},
            )
        return max((message.ts for message in page.messages), default=_ts.EPOCH)

    async def fetch_latest_reply_ts(
        self,
        conversation: str,
        thread_ts: _ts.SlackTs,
    ) -> _ts.SlackTs:
        """The ``ts`` of a thread's newest reply, or its parent's when it has
        none."""
        page = await self._get_messages_page(
            'conversations.replies',
            {'channel': conversation, 'ts': thread_ts, 'limit': '1'},
        )
        return page.messages[0].latest_ts
