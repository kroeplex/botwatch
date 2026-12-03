import httpx
import logging
from botwatch import _utils

_logger = logging.getLogger(__name__)


async def test_send_until_settled__retries_no_response_as_flaky_by_default() -> None:
    requests: list[httpx.Request] = []

    def handle(request: httpx.Request) -> httpx.Response:
        requests.append(request)
        return httpx.Response(401)

    async with httpx.AsyncClient(transport=httpx.MockTransport(handle)) as client:
        response = await _utils.http.send_until_settled(
            client,
            client.build_request('GET', 'https://example.com/'),
            is_transient=lambda _outcome: False,
            get_retry_delay=lambda _outcome, backoff: backoff,
            logger=_logger,
        )

    assert response.status_code == 401
    assert len(requests) == 1
