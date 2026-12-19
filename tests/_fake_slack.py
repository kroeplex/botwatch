"""An in-memory Slack conversation, served through :class:`httpx.MockTransport`."""

import httpx
from botwatch import slack
from botwatch.slack import _api
from dataclasses import dataclass
from dataclasses import field

CONVERSATION = 'C0123456789'


@dataclass
class FakeSlack:
    """One conversation's history and threads, answering
    ``conversations.history`` and ``conversations.replies`` the way Slack does:
    history newest first, replies oldest first with the parent atop every page,
    and both in pages of ``page_size``."""

    page_size: int = 2

    history: list[_api.Message] = field(default_factory=list)
    """Top-level messages, oldest first."""

    replies: dict[str, list[_api.Message]] = field(default_factory=dict)
    """Each thread's replies, oldest first, by the parent's ``ts``."""

    requests: list[httpx.Request] = field(default_factory=list)

    def post(
        self,
        ts: str,
        *,
        thread_ts: str | None = None,
        user: str = 'U0456ABC',
        text: str = 'hello',
    ) -> _api.Message:
        message = _api.Message(
            ts=ts,
            thread_ts=thread_ts,
            user=user,
            text=text,
        )
        if thread_ts is None:
            self.history.append(message)
        else:
            self.replies.setdefault(thread_ts, []).append(message)
        return message

    def edit(
        self,
        ts: str,
        *,
        edited_ts: str,
        thread_ts: str | None = None,
        text: str | None = None,
    ) -> _api.Message:
        """Edits a message, as of ``edited_ts``. Without ``text``, the edit
        changes the text to ``edited at <edited_ts>``."""
        messages = (
            self.history if thread_ts is None else self.replies.get(thread_ts, [])
        )
        index = next(
            number for number, message in enumerate(messages) if message.ts == ts
        )
        messages[index] = messages[index].model_copy(
            update={
                'text': text if text is not None else f'edited at {edited_ts}',
                'edited': _api.Edited(ts=edited_ts),
            },
        )
        return messages[index]

    def _list_matching(
        self,
        method: str,
        params: httpx.QueryParams,
    ) -> list[_api.Message]:
        oldest: str = params.get('oldest', '0')
        latest: str = params.get('latest', '9999999999.999999')
        inclusive = params.get('inclusive') == 'true'

        def is_between(message: _api.Message) -> bool:
            return (
                oldest <= message.ts <= latest
                if inclusive
                else oldest < message.ts < latest
            )

        if method == 'conversations.history':
            matching = [
                self._add_latest_reply(message)
                for message in reversed(self.history)
                if is_between(message)
            ]
        else:
            thread = self.replies.get(params['ts'], [])
            matching = [message for message in thread if is_between(message)]
        return matching

    def _add_latest_reply(self, message: _api.Message) -> _api.Message:
        """A top-level message as Slack returns it: a parent carries its newest
        reply."""
        replies = self.replies.get(message.ts, [])
        return message.model_copy(
            update={'latest_reply': replies[-1].ts if replies else None},
        )

    def _get_parent(self, thread_ts: str) -> _api.Message:
        parent = next(message for message in self.history if message.ts == thread_ts)
        return self._add_latest_reply(parent)

    def _serve_messages(self, request: httpx.Request) -> httpx.Response:
        method = request.url.path.rsplit('/', 1)[-1]
        matching = self._list_matching(method, request.url.params)

        offset = int(request.url.params.get('cursor') or 0)
        end = offset + min(self.page_size, int(request.url.params['limit']))
        page = matching[offset:end]
        if method == 'conversations.replies':
            page = [self._get_parent(request.url.params['ts']), *page]

        return httpx.Response(
            200,
            json={
                'ok': True,
                'messages': [message.model_dump(exclude_none=True) for message in page],
                'has_more': end < len(matching),
                'response_metadata': {
                    'next_cursor': str(end) if end < len(matching) else '',
                },
            },
        )

    def _handle(self, request: httpx.Request) -> httpx.Response:
        self.requests.append(request)
        if request.url.params['channel'] == CONVERSATION:
            response = self._serve_messages(request)
        else:
            response = httpx.Response(
                200,
                json={'ok': False, 'error': 'channel_not_found'},
            )
        return response

    def create_client(
        self,
        token: str = 'xoxb-test',
        *,
        base_url: str | None = None,
    ) -> slack.SlackClient:
        """A client served by this fake. It's built through ``_api``, so that
        it can stand in for ``slack.SlackClient`` while a test patches that."""
        return _api.SlackClient(
            token,
            transport=httpx.MockTransport(self._handle),
            base_url=base_url,
        )
