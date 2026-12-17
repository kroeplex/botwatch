"""Running botwatch's sources in tests."""

import asyncio
import dataclasses
import io
import json
from . import _fake_github
from . import _fake_pubsub
from . import _fake_slack
from botwatch import _config
from botwatch import _pubsub
from botwatch import _pubsub_config
from botwatch import _run
from botwatch import _state
from botwatch import github
from botwatch import pubsub
from botwatch import slack
from botwatch.slack import _ts
from collections.abc import Callable
from datetime import timedelta
from typing import Literal

PARENT = '1785600000.000000'
"""The first message of :data:`THREAD`."""

POLL = timedelta(seconds=0.005)

TOP = _config.SlackSourceConfig(
    type='slack',
    conversation=_fake_slack.CONVERSATION,
    poll_interval=POLL,
)

THREAD = _config.SlackSourceConfig(
    type='slack',
    conversation=_fake_slack.CONVERSATION,
    thread_ts=PARENT,
    poll_interval=POLL,
)

PULL_REQUEST = _config.GitHubSourceConfig(
    type='github',
    repo=_fake_github.REPO,
    pull=_fake_github.PULL,
    poll_interval=POLL,
)


def create_ts(number: int) -> str:
    return f'{1785600000 + number}.000000'


def read_records(out: io.StringIO) -> list[tuple[str, str, str]]:
    """Each record's source, event type and event id."""
    records = [json.loads(line) for line in out.getvalue().splitlines()]
    return [
        (record['source'], record['event']['type'], record['event']['id'])
        for record in records
    ]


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
    """One run on ``client``, and on a Pub/Sub engine through
    ``pubsub_client``, with the config's ring source, if it has one,
    returning its state and output."""
    clients = create_clients(client)
    if pubsub_client is not None:
        engine = pubsub.PubSubEngine(pubsub_client)
        clients = dataclasses.replace(
            clients,
            pubsub=engine,
            doorbell=config.ring.create(engine) if config.ring is not None else None,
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


def create_doorbell_config(poll_interval: timedelta) -> _pubsub_config.DoorbellConfig:
    return _pubsub_config.DoorbellConfig(
        poll_interval=poll_interval,
        pubsub=_pubsub_config.PubSubDoorbellConfig(
            topic=_fake_pubsub.TOPIC,
            subscription=_fake_pubsub.SUBSCRIPTION,
        ),
    )


def create_ring_config(
    safety_net: timedelta,
    *,
    subscription: str = _fake_pubsub.SUBSCRIPTION,
) -> _pubsub_config.PubSubRingConfig:
    """A ``rings: slack`` entry on ``subscription``, attached to
    :data:`_fake_pubsub.TOPIC`."""
    return _pubsub_config.PubSubRingConfig(
        type='pubsub',
        subscription=subscription,
        topic=_fake_pubsub.TOPIC,
        rings='slack',
        safety_net=safety_net,
    )


type RingForm = Literal['doorbell', 'rings']
"""How a config sets its doorbell: through the ``doorbell`` key, or as a
``rings: slack`` entry in its sources."""

RING_FORMS: tuple[RingForm, ...] = ('doorbell', 'rings')


def with_doorbell(
    config: _config.Config,
    safety_net: timedelta,
    form: RingForm,
) -> _config.Config:
    """``config`` with a doorbell on :data:`_fake_pubsub.SUBSCRIPTION`, set
    as ``form`` says."""
    return (
        config.model_copy(update={'doorbell': create_doorbell_config(safety_net)})
        if form == 'doorbell'
        else config.model_copy(
            update={
                'sources': (
                    *config.sources,
                    create_ring_config(safety_net),
                ),
            },
        )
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
    form: RingForm = 'doorbell',
) -> _config.Config:
    """A config with a doorbell, set as ``form`` says, watching ``top``,
    which polls at once when it rings and every minute otherwise."""
    quiet = timedelta(minutes=1)
    return with_doorbell(
        _config.Config(
            quiet_timeout=quiet_timeout,
            linger=linger,
            sources=(
                top.model_copy(
                    update={
                        'poll_interval': quiet,
                        'active_poll_interval': timedelta(seconds=0.05),
                    },
                ),
            ),
        ),
        quiet,
        form,
    )
