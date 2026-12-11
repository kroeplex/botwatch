"""The Pub/Sub source: each message on a subscription, reported once it's
saved and only then acknowledged."""

import json
import pydantic
import re
from .. import _delay
from .. import _include
from .. import _pubsub
from .. import _source
from . import _engine
from collections.abc import Mapping
from collections.abc import Sequence
from dataclasses import dataclass
from datetime import datetime
from datetime import timedelta
from typing import Literal

DEFAULT_MAX_MESSAGE = 1 << 20
"""The largest payload reported, in bytes: 1 MiB."""

SEEN_WINDOW = timedelta(minutes=10)
"""How long a source remembers a message it reported, to drop a
redelivery."""

MAX_SEEN = 10_000
"""The most messages a source remembers."""

_JSON_VALUE: pydantic.TypeAdapter[pydantic.JsonValue] = pydantic.TypeAdapter(
    pydantic.JsonValue,
)


class PubSubState(pydantic.BaseModel):
    """How far a Pub/Sub source has got. The subscription is its cursor, so
    this holds only when it started, what it's holding back, and what it has
    reported lately."""

    model_config = pydantic.ConfigDict(extra='forbid', frozen=True)

    type: Literal['pubsub'] = 'pubsub'

    started: _delay.Time
    """When it started, by Pub/Sub's clock; messages published before then
    are dropped."""

    held_since: _delay.Time | None = pydantic.Field(
        default=None,
        exclude_if=lambda held_since: held_since is None,
    )
    """When it first held the messages it's holding back, under its
    ``delay``; ``None`` while it holds none."""

    seen: dict[str, _delay.Time] = pydantic.Field(
        default_factory=dict,
        exclude_if=lambda seen: not seen,
    )
    """Each message it has reported lately, by message ID, with when it
    reported it, so that a redelivery is dropped. Left out while empty."""

    def describe(self) -> str:
        """Where the source is up to, for people."""
        held = (
            f', holding since {self.held_since:%Y-%m-%d %H:%M:%S} UTC'
            if self.held_since is not None
            else ''
        )
        seen = f', {len(self.seen)} seen lately' if self.seen else ''
        return f'from {self.started:%Y-%m-%d %H:%M:%S} UTC{held}{seen}'


class MessageReceived(_source.Event):
    """A message arrived on the subscription. Its ``id`` is the message's ID,
    and its ``time`` when it was published."""

    type: Literal['pubsub.message_received'] = 'pubsub.message_received'

    attributes: dict[str, str]
    """The message's attributes, cut to the source's ``fields``, if it has
    any."""

    data: pydantic.JsonValue
    """The payload, decoded as UTF-8 JSON, or as a string if it isn't JSON,
    and cut to the source's ``fields``; ``None`` when the payload can't be
    reported, or is cut away."""

    error: str | None = pydantic.Field(
        default=None,
        exclude_if=lambda error: error is None,
    )
    """Why the payload can't be reported, if it can't. Left out while
    ``None``."""


type PubSubEvent = MessageReceived


@dataclass(frozen=True)
class _Settings:
    include: Sequence[Mapping[str, re.Pattern[str]]]

    fields: Sequence[str] | None

    max_message: int


@dataclass
class _Held:
    """A message held until it's reported, with the ack ID of each delivery
    of it."""

    event: MessageReceived

    ack_ids: list[str]


def _decode(data: bytes, max_message: int) -> tuple[pydantic.JsonValue, str | None]:
    """A payload as JSON, or as a string if it isn't JSON, or ``None`` with
    why it can't be reported: it's over ``max_message``, isn't UTF-8, or is
    JSON that can't be written back out, such as nesting too deep to
    validate, a lone surrogate escape, or ``NaN``."""
    value: pydantic.JsonValue = None
    error: str | None = None
    if len(data) > max_message:
        error = f'{len(data)} bytes, more than {max_message}'
    else:
        try:
            text = data.decode('utf-8')
            try:
                value = json.loads(text)
            except json.JSONDecodeError:
                value = text
            # Every event is written out again, on each replay, so one that
            # can't be would fail every later run.
            _JSON_VALUE.validate_python(value)
            json.dumps(value, ensure_ascii=False, allow_nan=False).encode()
        except pydantic.ValidationError, RecursionError:
            value = None
            error = 'cannot be reported: nested too deeply'
        except ValueError as caught:
            value = None
            error = f'cannot be reported: {caught}'
    return value, error


def _to_event(
    message: _pubsub.ReceivedMessage,
    settings: _Settings,
) -> MessageReceived | None:
    """The event for ``message``, if it's reported: if its view matches the
    include rules, or its payload can't be reported, whatever they say."""
    value, error = _decode(message.data, settings.max_message)
    view: dict[str, pydantic.JsonValue] = {
        'attributes': dict(message.attributes),
        'data': value,
    }
    event: MessageReceived | None = None
    if error is not None or _include.is_included(view, settings.include):
        kept = _include.keep_fields(view, settings.fields)
        event = MessageReceived(
            id=message.message_id,
            time=message.publish_time,
            attributes=kept.get('attributes', {}),
            data=kept.get('data'),
            error=error,
        )
    return event


def prune_seen(
    seen: Mapping[str, datetime],
    now: datetime,
    opened: datetime,
) -> dict[str, datetime]:
    """``seen`` without the messages reported more than :data:`SEEN_WINDOW`
    before ``now``, and only the newest :data:`MAX_SEEN` of the rest. A
    message's window starts no earlier than ``opened``, when this run opened
    the subscription, since a redelivery comes back only while a run is
    pulling, however long ago the message was reported."""
    kept = sorted(
        (
            (message_id, reported)
            for message_id, reported in seen.items()
            if max(reported, opened) > now - SEEN_WINDOW
        ),
        key=lambda item: item[1],
    )
    return dict(kept[-MAX_SEEN:])


def _hold(
    messages: Sequence[_pubsub.ReceivedMessage],
    saved: PubSubState,
    held: dict[str, _Held],
    settings: _Settings,
) -> list[str]:
    """Adds the messages to report to ``held``, and returns the ack IDs of
    those to drop: published before the source started, reported already,
    or not included. A message already held keeps the ack ID of each
    delivery of it, to acknowledge once it's saved."""
    dropped: list[str] = []
    for message in messages:
        event = (
            _to_event(message, settings)
            if message.message_id not in held
            and message.publish_time >= saved.started
            and message.message_id not in saved.seen
            else None
        )
        if message.message_id in held:
            held[message.message_id].ack_ids.append(message.ack_id)
        elif event is not None:
            held[message.message_id] = _Held(event, [message.ack_id])
        else:
            dropped.append(message.ack_id)
    return dropped


def _choose_update(
    saved: PubSubState,
    held: Mapping[str, _Held],
    *,
    now: datetime,
    opened: datetime,
    delay: timedelta,
    is_full: bool,
) -> _source.Update[PubSubState, PubSubEvent] | None:
    """What the source yields, from the state last yielded, ``saved``, and the
    messages it holds: their report, without a delay, once due, or once the
    feed is full; the checkpoint that starts holding them; or nothing. Each
    update prunes ``seen``."""
    update: _source.Update[PubSubState, PubSubEvent] | None
    if held and (not delay or is_full or _delay.is_due(saved.held_since, delay, now)):
        update = _source.Update(
            events=tuple(entry.event for entry in held.values()),
            state=saved.model_copy(
                update={
                    'held_since': None,
                    'seen': prune_seen(
                        {**saved.seen, **{message_id: now for message_id in held}},
                        now,
                        opened,
                    ),
                },
            ),
        )
    elif held and saved.held_since is None:
        update = _source.Update(
            events=(),
            state=saved.model_copy(
                update={
                    'held_since': now,
                    'seen': prune_seen(saved.seen, now, opened),
                },
            ),
        )
    else:
        update = None
    return update


def _find_wait(
    saved: PubSubState,
    held: Mapping[str, _Held],
    delay: timedelta,
    now: datetime,
) -> float | None:
    """Seconds to wait for more messages: until the messages held fall due,
    or, holding none, for as long as it takes."""
    return (
        max(0.0, (saved.held_since + delay - now).total_seconds())
        if held and saved.held_since is not None
        else None
    )


def watch(
    engine: _engine.PubSubEngine,
    subscription: str,
    *,
    state: PubSubState | None,
    topic: str | None = None,
    include: Sequence[Mapping[str, re.Pattern[str]]] = (),
    fields: Sequence[str] | None = None,
    max_message: int = DEFAULT_MAX_MESSAGE,
    delay: timedelta = timedelta(0),
    once: bool = False,
) -> _source.Source[PubSubState, PubSubEvent]:
    """Watches a Pub/Sub subscription, forever, through ``engine``, or with
    ``once``, for one look.

    Opens the subscription, creating it on ``topic`` if it's missing and
    ``topic`` is given. Starts from ``state``, or when it's ``None`` from now,
    by Pub/Sub's clock, and first yields that state as a checkpoint. Then it
    reports each message published since it started, as
    :class:`MessageReceived`, when its view, ``{"attributes": …, "data": …}``,
    matches any of ``include``, or always without any, cut to ``fields``, if
    given. A payload over ``max_message`` bytes, not UTF-8, or that can't be
    written back out as JSON is reported with ``data`` ``None`` and an
    ``error``, whatever ``include`` says.

    It acknowledges a message only once it's resumed after yielding the
    update that reports it, and so once that update is saved, and other
    messages, such as one not included or reported already, at once. A
    message it holds stays leased; closing hands it back, to be delivered
    again at once.

    With a ``delay``, it holds the messages it pulls, and reports them
    ``delay`` after it first held one, with those pulled meanwhile, or as soon
    as the engine's cap on leased messages is reached. The checkpoint that
    starts holding saves ``held_since``, so that the deadline outlives the
    run.

    With ``once``, it never creates the subscription, and pulls, each pull
    answered at once rather than held open, until a pull returns something to
    report, which it yields, or returns nothing, and then returns. It
    acknowledges what it drops, and never what it reports, which closing
    hands back. It raises :class:`MissingSubscriptionError` for
    a missing subscription, and :class:`DeadLetterPolicyError`, without
    pulling, for one with a dead-letter policy, under which a hand-back
    counts as a delivery attempt.

    Raises :class:`~botwatch._pubsub.PubSubError` for a failure that trying
    again won't change, such as a missing subscription without ``topic``.
    """
    settings = _Settings(include=include, fields=fields, max_message=max_message)
    feed = engine.feed(subscription, topic=topic, may_create=not once)
    return (
        _look(feed, state, settings, delay=delay)
        if once
        else _watch(feed, state, settings, delay=delay)
    )


async def _watch(
    feed: _engine.Feed,
    state: PubSubState | None,
    settings: _Settings,
    *,
    delay: timedelta,
) -> _source.Source[PubSubState, PubSubEvent]:
    """Watches ``feed``'s subscription, forever, as :func:`watch`
    describes."""
    try:
        saved = state if state is not None else PubSubState(started=await feed.open())
        opened = _delay.get_now()
        yield _source.Update(events=(), state=saved)
        if state is not None:
            await feed.open()
            opened = _delay.get_now()

        held: dict[str, _Held] = {}
        while True:
            messages = await feed.pull(
                _find_wait(saved, held, delay, _delay.get_now()),
            )
            feed.acknowledge(_hold(messages, saved, held, settings))
            update = _choose_update(
                saved,
                held,
                now=_delay.get_now(),
                opened=opened,
                delay=delay,
                is_full=feed.is_full,
            )
            if update is not None:
                yield update
                # Before any await: the update is saved, and a run departing
                # at once cancels the source at its next await.
                if update.events:
                    feed.acknowledge(
                        [ack_id for entry in held.values() for ack_id in entry.ack_ids],
                    )
                    held = {}
                saved = update.state
    finally:
        feed.close()


async def _look(
    feed: _engine.Feed,
    state: PubSubState | None,
    settings: _Settings,
    *,
    delay: timedelta,
) -> _source.Source[PubSubState, PubSubEvent]:
    """One look at ``feed``'s subscription, as :func:`watch` describes with
    ``once``."""
    try:
        found = await feed.look_up()
        if found.dead_letter_policy is not None:
            raise _engine.DeadLetterPolicyError(
                f'{feed.subscription} has a dead-letter policy, under which'
                ' handing messages back counts as a delivery attempt',
            )
        saved = (
            state
            if state is not None
            else PubSubState(
                started=found.date if found.date is not None else _delay.get_now(),
            )
        )
        opened = _delay.get_now()
        yield _source.Update(events=(), state=saved)

        held: dict[str, _Held] = {}
        is_pulling = True
        while is_pulling:
            messages = await feed.pull(until_any=False)
            feed.acknowledge(_hold(messages, saved, held, settings))
            is_pulling = bool(messages) and not held
        update = _choose_update(
            saved,
            held,
            now=_delay.get_now(),
            opened=opened,
            delay=delay,
            is_full=feed.is_full,
        )
        if update is not None:
            yield update
    finally:
        feed.close()
