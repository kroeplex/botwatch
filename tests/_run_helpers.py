"""Running botwatch's sources in tests."""

import asyncio
import dataclasses
import io
from . import _fake_github
from . import _fake_pubsub
from . import _fake_slack
from botwatch import _config
from botwatch import _doorbell
from botwatch import _pubsub
from botwatch import _run
from botwatch import _state
from botwatch import github
from botwatch import slack
from botwatch.slack import _ts
from collections.abc import Callable
from datetime import timedelta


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
    out: io.StringIO | None = None,
    save: _run.Save | None = None,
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
    out = out if out is not None else io.StringIO()
    new_state = await _run.run_once(
        config,
        state,
        clients=clients,
        out=out,
        save=save,
    )
    return new_state, out


@dataclasses.dataclass
class Saves:
    """A run's ``save``, which keeps every state it's given, in order, with
    what the run had written by then."""

    out: io.StringIO = dataclasses.field(default_factory=io.StringIO)

    states: list[_state.StateFile] = dataclasses.field(default_factory=list)

    written: list[str] = dataclasses.field(default_factory=list)
    """``out``'s text at each save."""

    on_save: Callable[[_state.StateFile], None] = lambda _state: None
    """Called with each state as it's saved."""

    async def __call__(self, state: _state.StateFile) -> None:
        self.on_save(state)
        self.states.append(state)
        self.written.append(self.out.getvalue())


def create_posted(ts: str, *, text: str = 'hello') -> slack.MessagePosted:
    """A post to :data:`_fake_slack.CONVERSATION`'s top level."""
    return slack.MessagePosted(
        id=ts,
        time=_ts.ts_to_datetime(ts),
        conversation=_fake_slack.CONVERSATION,
        ts=ts,
        thread_ts=None,
        user='U0456ABC',
        bot_id=None,
        username=None,
        subtype=None,
        text=text,
    )


def create_doorbell_config(poll_interval: timedelta) -> _config.DoorbellConfig:
    return _config.DoorbellConfig(
        poll_interval=poll_interval,
        pubsub=_config.PubSubDoorbellConfig(
            topic=_fake_pubsub.TOPIC,
            subscription=_fake_pubsub.SUBSCRIPTION,
        ),
    )


async def post_and_ring(
    fake_slack: _fake_slack.FakeSlack,
    fake_pubsub: _fake_pubsub.FakePubSub,
    ts: str,
    *,
    delay: float,
) -> None:
    """Posts ``ts`` to the top level after ``delay`` seconds, and rings for
    it, as a publisher would."""
    await asyncio.sleep(delay)
    fake_slack.post(ts, text='rung')
    for attributes in slack.doorbells(
        {'type': 'message', 'channel': _fake_slack.CONVERSATION, 'ts': ts},
    ):
        fake_pubsub.publish(attributes)


def create_rung_config(
    top: _config.SlackSourceConfig,
    *,
    quiet_timeout: timedelta,
    linger: timedelta,
) -> _config.Config:
    """A config with a doorbell, watching ``top``, which polls at once when
    it rings and every minute otherwise."""
    quiet = timedelta(minutes=1)
    return _config.Config(
        quiet_timeout=quiet_timeout,
        linger=linger,
        doorbell=create_doorbell_config(quiet),
        sources=(
            top.model_copy(
                update={
                    'poll_interval': quiet,
                    'active_poll_interval': timedelta(seconds=0.05),
                },
            ),
        ),
    )
