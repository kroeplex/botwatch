# pylint: disable=protected-access

import asyncio
import httpx
import logging
import pytest
from botwatch import _utils
from botwatch import slack
from botwatch.slack import _api
from collections.abc import Iterator
from datetime import timedelta
from pytest_mock import MockerFixture

_CONVERSATION = 'C0123456789'

_OLDEST = '1785600000.000000'


def _create_page(
    *timestamps: str,
    next_cursor: str = '',
) -> httpx.Response:
    return httpx.Response(
        200,
        json={
            'ok': True,
            'messages': [{'ts': ts, 'text': f'at {ts}'} for ts in timestamps],
            'has_more': bool(next_cursor),
            'response_metadata': {'next_cursor': next_cursor},
        },
    )


def _create_client(
    responses: list[httpx.Response | httpx.TransportError],
    requests: list[httpx.Request],
) -> slack.SlackClient:
    """A client whose successive requests get ``responses``, raising the errors
    among them, and are recorded in ``requests``."""
    remaining: Iterator[httpx.Response | httpx.TransportError] = iter(responses)

    def handle(request: httpx.Request) -> httpx.Response:
        requests.append(request)
        response = next(remaining)
        if isinstance(response, httpx.TransportError):
            raise response
        return response

    return slack.SlackClient('xoxb-test', transport=httpx.MockTransport(handle))


@pytest.fixture(autouse=True)
def _no_backoff(mocker: MockerFixture) -> None:
    mocker.patch.object(_utils.http, 'INITIAL_BACKOFF', 0.0)


class Test_SlackClient__fetch_history:
    async def test__merges_pages_oldest_first(self) -> None:
        requests: list[httpx.Request] = []
        responses: list[httpx.Response | httpx.TransportError] = [
            _create_page('1785600003.000000', '1785600002.000000', next_cursor='next'),
            _create_page('1785600002.000000', '1785600001.000000'),
        ]

        async with _create_client(responses, requests) as client:
            messages = await client.fetch_history(_CONVERSATION, oldest=_OLDEST)

        assert [message.ts for message in messages] == [
            '1785600001.000000',
            '1785600002.000000',
            '1785600003.000000',
        ]
        assert [dict(request.url.params) for request in requests] == [
            {'channel': _CONVERSATION, 'oldest': _OLDEST, 'limit': '200'},
            {
                'channel': _CONVERSATION,
                'oldest': _OLDEST,
                'limit': '200',
                'cursor': 'next',
            },
        ]
        assert requests[0].headers['Authorization'] == 'Bearer xoxb-test'

    async def test__retries_transient_failures(
        self,
        caplog: pytest.LogCaptureFixture,
    ) -> None:
        requests: list[httpx.Request] = []
        responses: list[httpx.Response | httpx.TransportError] = [
            httpx.Response(429, headers={'Retry-After': '0'}),
            httpx.Response(503),
            httpx.ConnectError('unreachable'),
            _create_page('1785600001.000000'),
        ]

        with caplog.at_level(logging.WARNING):
            async with _create_client(responses, requests) as client:
                messages = await client.fetch_history(_CONVERSATION, oldest=_OLDEST)

        assert [message.ts for message in messages] == ['1785600001.000000']
        assert len(requests) == 4
        assert any('retrying' in record.message for record in caplog.records)

    async def test__raises_slack_errors(self) -> None:
        responses: list[httpx.Response | httpx.TransportError] = [
            httpx.Response(200, json={'ok': False, 'error': 'channel_not_found'}),
        ]

        async with _create_client(responses, []) as client:
            with pytest.raises(slack.SlackError) as raised:
                await client.fetch_history(_CONVERSATION, oldest=_OLDEST)

        assert raised.value.method == 'conversations.history'
        assert raised.value.error == 'channel_not_found'

    async def test__backs_off_exponentially(
        self,
        mocker: MockerFixture,
    ) -> None:
        mocker.patch.object(_utils.http, 'INITIAL_BACKOFF', 16.0)
        sleep = mocker.patch.object(asyncio, 'sleep')
        responses: list[httpx.Response | httpx.TransportError] = [
            *[httpx.Response(503)] * 4,
            _create_page('1785600001.000000'),
        ]

        async with _create_client(responses, []) as client:
            await client.fetch_history(_CONVERSATION, oldest=_OLDEST)

        assert [call.args[0] for call in sleep.call_args_list] == [
            16.0,
            32.0,
            60.0,
            60.0,
        ]


async def test_SlackClient__fetch_replies__omits_the_parent() -> None:
    requests: list[httpx.Request] = []
    responses: list[httpx.Response | httpx.TransportError] = [
        _create_page('1785600000.000100', '1785600001.000000', next_cursor='next'),
        _create_page('1785600000.000100', '1785600002.000000'),
    ]

    async with _create_client(responses, requests) as client:
        messages = await client.fetch_replies(
            _CONVERSATION,
            '1785600000.000100',
            oldest=_OLDEST,
        )

    assert [message.ts for message in messages] == [
        '1785600001.000000',
        '1785600002.000000',
    ]
    assert requests[0].url.path == '/api/conversations.replies'
    assert requests[0].url.params['ts'] == '1785600000.000100'


async def test_SlackClient__fetch_replies__inclusive() -> None:
    requests: list[httpx.Request] = []
    responses: list[httpx.Response | httpx.TransportError] = [_create_page()]

    async with _create_client(responses, requests) as client:
        await client.fetch_replies(
            _CONVERSATION,
            '1785600000.000100',
            oldest=_OLDEST,
            inclusive=True,
        )

    assert requests[0].url.params['oldest'] == _OLDEST
    assert requests[0].url.params['inclusive'] == 'true'


async def test_SlackClient__fetch_thread_start() -> None:
    requests: list[httpx.Request] = []
    responses: list[httpx.Response | httpx.TransportError] = [
        _create_page('1785600000.000100', '1785600001.000000', next_cursor='next'),
    ]

    async with _create_client(responses, requests) as client:
        thread = await client.fetch_thread_start(
            _CONVERSATION,
            '1785600000.000100',
            oldest=_OLDEST,
        )

    assert thread is not None
    assert thread.first.text == 'at 1785600000.000100'
    assert [reply.ts for reply in thread.replies] == ['1785600001.000000']
    assert len(requests) == 1  # one page is enough to confirm a reply
    assert dict(requests[0].url.params) == {
        'channel': _CONVERSATION,
        'ts': '1785600000.000100',
        'oldest': _OLDEST,
        'limit': '200',
    }


async def test_SlackClient__fetch_thread_start__of_a_thread_thats_gone() -> None:
    requests: list[httpx.Request] = []
    responses: list[httpx.Response | httpx.TransportError] = [
        httpx.Response(200, json={'ok': False, 'error': 'thread_not_found'}),
    ]

    async with _create_client(responses, requests) as client:
        thread = await client.fetch_thread_start(
            _CONVERSATION,
            '1785600000.000100',
            oldest=_OLDEST,
        )

    assert thread is None


def test_Message__reads_its_edit() -> None:
    message = _api.Message.model_validate(
        {
            'ts': '1785600001.000000',
            'text': 'fixed',
            'edited': {'user': 'U0456ABC', 'ts': '1785600002.000000'},
        },
    )

    assert message.edited_ts == '1785600002.000000'
    assert _api.Message(ts='1785600001.000000').edited_ts is None


@pytest.mark.parametrize(
    ('found', 'text'),
    [
        pytest.param('1785600001.000000', 'at 1785600001.000000', id='found'),
        pytest.param('1785600000.500000', None, id='gone'),
    ],
)
async def test_SlackClient__fetch_message(found: str, text: str | None) -> None:
    requests: list[httpx.Request] = []
    responses: list[httpx.Response | httpx.TransportError] = [_create_page(found)]

    async with _create_client(responses, requests) as client:
        message = await client.fetch_message(_CONVERSATION, '1785600001.000000')

    assert (message.text if message is not None else None) == text
    assert requests[0].url.path == '/api/conversations.history'
    assert dict(requests[0].url.params) == {
        'channel': _CONVERSATION,
        'latest': '1785600001.000000',
        'inclusive': 'true',
        'limit': '1',
    }


@pytest.mark.parametrize(
    ('outcome', 'delay'),
    [
        (httpx.Response(429, headers={'Retry-After': '7'}), 7.0),
        (httpx.Response(503), 4.0),
        (httpx.ConnectError('unreachable'), 4.0),
    ],
)
def test_get_retry_delay(
    outcome: httpx.Response | httpx.TransportError,
    delay: float,
) -> None:
    assert _api._get_retry_delay(outcome, 4.0) == delay


class Test_SlackClient__fetch_recent_history:
    async def test__shares_one_call_while_fresh(self) -> None:
        requests: list[httpx.Request] = []
        responses: list[httpx.Response | httpx.TransportError] = [
            _create_page('1785600002.000000', '1785600001.000000'),
        ]

        async with _create_client(responses, requests) as client:
            histories = await asyncio.gather(
                *[
                    client.fetch_recent_history(
                        _CONVERSATION,
                        max_age=timedelta(minutes=1),
                    )
                    for _ in range(3)
                ],
            )

        assert len(requests) == 1
        assert all(history == histories[0] for history in histories)
        assert [message.ts for message in histories[0].messages] == [
            '1785600001.000000',
            '1785600002.000000',
        ]
        assert histories[0].is_complete

    async def test__fetches_again_once_stale(self) -> None:
        requests: list[httpx.Request] = []
        responses: list[httpx.Response | httpx.TransportError] = [
            _create_page('1785600001.000000'),
            _create_page('1785600002.000000', '1785600001.000000'),
        ]

        async with _create_client(responses, requests) as client:
            await client.fetch_recent_history(_CONVERSATION, max_age=timedelta(0))
            history = await client.fetch_recent_history(
                _CONVERSATION,
                max_age=timedelta(0),
            )

        assert len(requests) == 2
        assert len(history.messages) == 2

    async def test__does_not_keep_a_failure(self) -> None:
        requests: list[httpx.Request] = []
        responses: list[httpx.Response | httpx.TransportError] = [
            httpx.Response(200, json={'ok': False, 'error': 'not_in_channel'}),
            _create_page('1785600001.000000'),
        ]

        async with _create_client(responses, requests) as client:
            with pytest.raises(slack.SlackError):
                await client.fetch_recent_history(
                    _CONVERSATION,
                    max_age=timedelta(minutes=1),
                )
            history = await client.fetch_recent_history(
                _CONVERSATION,
                max_age=timedelta(minutes=1),
            )

        assert len(requests) == 2
        assert len(history.messages) == 1

    async def test__callers_queued_behind_a_slow_fetch_share_it(self) -> None:
        requests: list[httpx.Request] = []

        async def handle(request: httpx.Request) -> httpx.Response:
            requests.append(request)
            await asyncio.sleep(0.1)  # outlasts max_age
            return _create_page('1785600001.000000')

        transport = httpx.MockTransport(handle)
        async with slack.SlackClient('xoxb-test', transport=transport) as client:
            await asyncio.gather(
                *[
                    client.fetch_recent_history(
                        _CONVERSATION,
                        max_age=timedelta(milliseconds=50),
                    )
                    for _ in range(3)
                ],
            )

        assert len(requests) == 1

    async def test__survives_cancelling_the_caller_fetching(self) -> None:
        requests: list[httpx.Request] = []
        fetching = asyncio.Event()

        async def handle(request: httpx.Request) -> httpx.Response:
            requests.append(request)
            if len(requests) == 1:
                fetching.set()
                await asyncio.Event().wait()  # until cancelled
            return _create_page('1785600001.000000')

        transport = httpx.MockTransport(handle)
        async with slack.SlackClient('xoxb-test', transport=transport) as client:
            first = asyncio.create_task(
                client.fetch_recent_history(
                    _CONVERSATION,
                    max_age=timedelta(minutes=1),
                ),
            )
            await fetching.wait()
            second = asyncio.create_task(
                client.fetch_recent_history(
                    _CONVERSATION,
                    max_age=timedelta(minutes=1),
                ),
            )
            await asyncio.sleep(0)  # until it waits for the lock
            first.cancel()
            history = await second

        with pytest.raises(asyncio.CancelledError):
            await first
        assert len(requests) == 2
        assert len(history.messages) == 1


@pytest.mark.parametrize(
    ('timestamps', 'is_complete', 'after', 'covers'),
    [
        (['1785600002.000000'], True, '1785600000.000000', True),
        (['1785600002.000000'], False, '1785600002.000000', True),
        (['1785600002.000000'], False, '1785600001.000000', False),
        ([], False, '1785600001.000000', False),
        ([], True, '0000000000.000000', True),
        (['1785600002.000000'], False, '0000000000.000000', False),
    ],
)
def test_RecentHistory__covers(
    timestamps: list[str],
    is_complete: bool,
    after: str,
    covers: bool,
) -> None:
    history = _api.RecentHistory(
        messages=tuple(_api.Message(ts=ts) for ts in timestamps),
        is_complete=is_complete,
    )

    assert history.covers(after) is covers
