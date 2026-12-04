"""Running botwatch's sources in tests."""

import dataclasses
import io
from . import _fake_github
from . import _fake_pubsub
from botwatch import _config
from botwatch import _doorbell
from botwatch import _pubsub
from botwatch import _run
from botwatch import _state
from botwatch import github
from botwatch import slack


def create_clients(
    slack_client: slack.SlackClient,
    github_client: github.GitHubClient | None = None,
) -> _config.Clients:
    return _config.Clients(
        slack=slack_client,
        github=github_client or _fake_github.FakeGitHub().create_client(),
    )


async def run(
    config: _config.Config,
    state: _state.StateFile,
    client: slack.SlackClient,
    *,
    pubsub_client: _pubsub.PubSubClient | None = None,
) -> tuple[_state.StateFile, io.StringIO]:
    """One run on ``client``, and on a doorbell through ``pubsub_client``
    when the config has one, returning its state and output."""
    clients = create_clients(client)
    if config.doorbell is not None and pubsub_client is not None:
        clients = dataclasses.replace(
            clients,
            doorbell=_doorbell.PubSubDoorbell(
                pubsub_client,
                topic=_fake_pubsub.TOPIC,
                subscription=_fake_pubsub.SUBSCRIPTION,
                poll_interval=config.doorbell.poll_interval,
            ),
        )
    out = io.StringIO()
    new_state = await _run.run_once(config, state, clients=clients, out=out)
    return new_state, out
