"""The Pub/Sub parts of a config: topic and subscription names, and the ring
source and doorbell that configure the Pub/Sub engine."""

import pydantic
from . import _duration
from . import pubsub
from datetime import timedelta
from typing import Annotated
from typing import Literal

type TopicName = Annotated[
    str,
    pydantic.StringConstraints(pattern=r'^projects/[^/]+/topics/[^/]+$'),
]
"""A Pub/Sub topic's full name, such as
``projects/app-project/topics/slack-doorbells``."""

type SubscriptionName = Annotated[
    str,
    pydantic.StringConstraints(pattern=r'^projects/[^/]+/subscriptions/[^/]+$'),
]
"""A Pub/Sub subscription's full name, such as
``projects/my-project/subscriptions/botwatch-me``."""


_DEFAULT_SAFETY_NET = timedelta(minutes=5)


class PubSubRingConfig(pydantic.BaseModel):
    """A Pub/Sub subscription whose messages ring other sources rather than
    being reported: with ``rings: slack``, each is a Slack doorbell, which
    rings the Slack sources it names. It configures the Pub/Sub engine rather
    than being a source in the select, so it has no key, state or activity,
    and ``defaults.pubsub`` doesn't apply to it."""

    model_config = pydantic.ConfigDict(extra='forbid', frozen=True)

    type: Literal['pubsub']

    subscription: SubscriptionName
    """The caller's own subscription, such as
    ``projects/my-project/subscriptions/botwatch-me``."""

    topic: TopicName | None = None
    """The topic the publisher rings, to create the subscription on if it's
    missing, which it must then be attached to, such as
    ``projects/app-project/topics/slack-doorbells``; without it, a missing
    subscription leaves the doorbell down for the run."""

    rings: Literal['slack']
    """What its messages ring: Slack sources, as Slack doorbells."""

    safety_net: _duration.Duration = pydantic.Field(
        default=_DEFAULT_SAFETY_NET,
        gt=timedelta(0),
    )
    """How often a rung source polls while the ring source is up."""

    def create(self, engine: pubsub.PubSubEngine) -> pubsub.RingSource:
        """Its ring source, on ``engine``."""
        return pubsub.RingSource(
            engine,
            self.subscription,
            topic=self.topic,
            poll_interval=self.safety_net,
        )


class PubSubDoorbellConfig(pydantic.BaseModel):
    """Where a doorbell hears its rings."""

    model_config = pydantic.ConfigDict(extra='forbid', frozen=True)

    topic: TopicName
    """The topic the publisher rings, such as
    ``projects/app-project/topics/slack-doorbells``."""

    subscription: SubscriptionName
    """The caller's own subscription to it, created if missing, such as
    ``projects/my-project/subscriptions/botwatch-me``."""


class DoorbellConfig(pydantic.BaseModel):
    """A doorbell, which wakes a Slack source as soon as its conversation
    changes."""

    model_config = pydantic.ConfigDict(extra='forbid', frozen=True)

    poll_interval: _duration.Duration = pydantic.Field(
        default=_DEFAULT_SAFETY_NET,
        gt=timedelta(0),
    )
    """The safety net while the doorbell is up."""

    pubsub: PubSubDoorbellConfig

    def to_ring(self) -> PubSubRingConfig:
        """The ring source it stands for."""
        return PubSubRingConfig(
            type='pubsub',
            subscription=self.pubsub.subscription,
            topic=self.pubsub.topic,
            rings='slack',
            safety_net=self.poll_interval,
        )
