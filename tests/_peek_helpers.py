"""Peeking in tests."""

import asyncio
import contextlib
import dataclasses
import httpx
import io
import json
from . import _fake_github
from . import _fake_iam
from . import _fake_pubsub
from . import _fake_slack
from ._run_helpers import create_clients
from botwatch import _config
from botwatch import _peek
from botwatch import _state
from botwatch import command
from botwatch import pubsub
from botwatch import slack
from datetime import timedelta
from pathlib import Path
from typing import Any


def create_hanging_slack(called: Path | None = None) -> slack.SlackClient:
    """A Slack client whose calls never return, which creates ``called``, if
    given, as the first call starts."""

    async def hang(_request: httpx.Request) -> httpx.Response:
        if called is not None:
            called.touch()
        await asyncio.sleep(60)
        raise AssertionError('never answered')

    return slack.SlackClient('xoxb-test', transport=httpx.MockTransport(hang))


async def peek(
    config: _config.Config,
    state: _state.StateFile,
    *,
    fake_slack: _fake_slack.FakeSlack | None = None,
    slack_client: slack.SlackClient | None = None,
    fake_github: _fake_github.FakeGitHub | None = None,
    fake_pubsub: _fake_pubsub.FakePubSub | None = None,
    fake_iam: _fake_iam.FakeIam | None = None,
    commands_cwd: Path | None = None,
    timeout: timedelta = _peek.TIMEOUT,
) -> tuple[_peek.Outcome, list[dict[str, Any]]]:
    """One peek, on fakes, and with a process supervisor running commands in
    ``commands_cwd``, if given, returning how it ended and its records, each
    checked against :class:`botwatch._peek.PeekRecord`."""
    out = io.StringIO()
    async with contextlib.AsyncExitStack() as stack:
        clients = create_clients(
            await stack.enter_async_context(
                (
                    slack_client
                    if slack_client is not None
                    else (fake_slack or _fake_slack.FakeSlack()).create_client()
                ),
            ),
            await stack.enter_async_context(
                (fake_github or _fake_github.FakeGitHub()).create_client(),
            ),
        )
        if fake_pubsub is not None:
            clients = dataclasses.replace(
                clients,
                pubsub=pubsub.PubSubEngine(
                    await stack.enter_async_context(fake_pubsub.create_client()),
                ),
            )
        if fake_iam is not None:
            clients = dataclasses.replace(
                clients,
                gcp_iam=await stack.enter_async_context(fake_iam.create_client()),
            )
        if commands_cwd is not None:
            clients = dataclasses.replace(
                clients,
                commands=command.Supervisor(cwd=str(commands_cwd)),
            )
        outcome = await _peek.peek_once(
            config,
            state,
            clients=clients,
            out=out,
            timeout=timeout,
        )
    records = [json.loads(line) for line in out.getvalue().splitlines()]
    for record in records:
        _peek.PeekRecord.model_validate(record)
    return outcome, records


def summarize(records: list[dict[str, Any]]) -> list[tuple[Any, ...]]:
    """Each record's ``seq``, if any, ``replay``, ``wake``, source and event
    type."""
    return [
        (
            record.get('seq'),
            record['replay'],
            record['wake'],
            record['source'],
            record['event']['type'],
        )
        for record in records
    ]
