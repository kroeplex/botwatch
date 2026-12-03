"""HTTP calls that retry transient failures without limit, and flaky ones a few
times, for API clients."""

import asyncio
import httpx
import logging
from collections.abc import Callable

INITIAL_BACKOFF = 1.0
"""Seconds before the first retry; doubles per retry."""

MAX_BACKOFF = 60.0

MAX_FLAKY_RETRIES = 3
"""How many times one call retries flaky failures, in all."""

type Outcome = httpx.Response | httpx.TransportError
"""What one attempt at a call produced: a response, or a network error."""


def _describe(outcome: Outcome) -> str:
    return (
        f'HTTP {outcome.status_code}'
        if isinstance(outcome, httpx.Response)
        else repr(outcome)
    )


async def _try_send(
    client: httpx.AsyncClient,
    request: httpx.Request,
) -> Outcome:
    try:
        outcome: Outcome = await client.send(request)
    except httpx.TransportError as error:
        outcome = error
    return outcome


def _is_never_flaky(_response: httpx.Response) -> bool:
    return False


async def send_until_settled(
    client: httpx.AsyncClient,
    request: httpx.Request,
    *,
    is_transient: Callable[[Outcome], bool],
    get_retry_delay: Callable[[Outcome, float], float],
    logger: logging.Logger,
    is_flaky: Callable[[httpx.Response], bool] = _is_never_flaky,
) -> httpx.Response:
    """Sends ``request`` until it doesn't fail transiently, logging each retry.

    A flaky error response, one usually brief but possibly lasting, is retried
    too, at most :data:`MAX_FLAKY_RETRIES` times in all, and then returned. A
    response that is both transient and flaky counts as transient.

    Between attempts, of either kind, it waits
    ``get_retry_delay(outcome, backoff)`` seconds, where ``backoff`` starts at
    :data:`INITIAL_BACKOFF` and doubles up to :data:`MAX_BACKOFF`, for the
    service to override with what it asked for.
    """
    backoff = INITIAL_BACKOFF
    flaky_retries = 0
    outcome = await _try_send(client, request)
    while (transient := is_transient(outcome)) or (
        isinstance(outcome, httpx.Response)
        and is_flaky(outcome)
        and flaky_retries < MAX_FLAKY_RETRIES
    ):
        if not transient:
            flaky_retries += 1
        delay = get_retry_delay(outcome, backoff)
        logger.warning(
            '%s %s: %s; retrying in %.1fs',
            request.url.host,
            request.url.path,
            _describe(outcome),
            delay,
        )
        await asyncio.sleep(delay)
        backoff = min(backoff * 2, MAX_BACKOFF)
        outcome = await _try_send(client, request)
    assert isinstance(outcome, httpx.Response)  # errors are transient
    return outcome
