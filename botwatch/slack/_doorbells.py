"""Slack doorbells: what a publisher sends when a message lands, and what a
source hears."""

import re
from . import _ts
from collections.abc import Mapping
from dataclasses import dataclass
from datetime import datetime
from datetime import timedelta
from typing import Protocol

CONTRACT_VERSION = '1'
"""The doorbell contract's version, as its ``botwatch`` attribute carries it."""

_SILENT_SUBTYPES = frozenset({'message_changed', 'message_deleted', 'message_replied'})
"""Subtypes of ``message`` event that change or annotate an existing message
rather than add one, so polling reports nothing for them."""

_TS_PATTERN = re.compile(r'\d{10}\.\d{6}')

_CONVERSATION_PATTERN = re.compile(r'[A-Z0-9]+')


@dataclass(frozen=True)
class Ring:
    """A doorbell for one view of a conversation: its top level, or one
    thread."""

    conversation: str

    thread_ts: _ts.SlackTs | None
    """The thread's parent ``ts``, or ``None`` for the top level."""

    ts: _ts.SlackTs
    """The new message's ``ts``."""


class Doorbell(Protocol):
    """What a Slack source needs of its doorbell: the rings it has heard for
    its own view of a conversation."""

    @property
    def is_up(self) -> bool: ...

    @property
    def up_since(self) -> datetime | None:
        """When it last came up, by the local clock, while it's up."""

    @property
    def up_at(self) -> float | None:
        """When it last came up, by the event loop's clock, while it's up."""

    @property
    def poll_interval(self) -> timedelta:
        """The safety net while the doorbell is up."""

    @property
    def newest_heard(self) -> _ts.SlackTs | None:
        """The newest ``ts`` any ring has announced, if one has."""

    def announced(
        self,
        after: _ts.SlackTs,
        *,
        heard_before: float | None = None,
    ) -> list[_ts.SlackTs]:
        """The ``ts`` of each message rung and not yet reached by ``after``,
        oldest first; given ``heard_before``, by the event loop's clock, only
        of those rung before then."""

    def settle(self, after: _ts.SlackTs, *, heard_before: float | None = None) -> None:
        """Acknowledges the rings ``after`` has reached, and those heard before
        ``heard_before``, by the event loop's clock."""

    async def wait(self, timeout: float) -> None:
        """Waits up to ``timeout`` seconds for a ring, or for the doorbell to go
        up or down."""


def _is_ts(value: object) -> bool:
    return isinstance(value, str) and _TS_PATTERN.fullmatch(value) is not None


def _to_attributes(ring: Ring) -> dict[str, str]:
    thread = {'thread_ts': ring.thread_ts} if ring.thread_ts is not None else {}
    return {
        'botwatch': CONTRACT_VERSION,
        'type': 'slack',
        'conversation': ring.conversation,
        **thread,
        'ts': ring.ts,
    }


def doorbells(event: Mapping[str, object]) -> list[dict[str, str]]:
    """The doorbells to publish for an Events API event, as Pub/Sub attribute
    sets: one for each view of its conversation that a new message lands in.

    A top-level message, including a thread's parent, rings the top level; a
    reply rings its thread; and a reply also sent to the channel rings both.
    Any other event, and a ``message`` event that changes or annotates an
    existing message, rings nothing.
    """
    conversation = event.get('channel')
    ts = event.get('ts')
    thread_ts = event.get('thread_ts')
    is_new_message = (
        event.get('type') == 'message'
        and event.get('subtype') not in _SILENT_SUBTYPES
        and isinstance(conversation, str)
        and _CONVERSATION_PATTERN.fullmatch(conversation) is not None
        and _is_ts(ts)
        and (thread_ts is None or _is_ts(thread_ts))
    )
    rings: list[Ring] = []
    if is_new_message:
        assert isinstance(conversation, str) and isinstance(ts, str)
        is_reply = isinstance(thread_ts, str) and thread_ts != ts
        if not is_reply or event.get('subtype') == 'thread_broadcast':
            rings.append(Ring(conversation=conversation, thread_ts=None, ts=ts))
        if is_reply:
            assert isinstance(thread_ts, str)
            rings.append(Ring(conversation=conversation, thread_ts=thread_ts, ts=ts))
    return [_to_attributes(ring) for ring in rings]


def parse_doorbell(attributes: Mapping[str, str]) -> Ring | None:
    """The ring a doorbell's attributes describe, or ``None`` for one of a
    version or type this botwatch doesn't know, or that's malformed.
    Attributes it doesn't know are ignored."""
    conversation = attributes.get('conversation', '')
    ts = attributes.get('ts')
    thread_ts = attributes.get('thread_ts')
    is_valid = (
        attributes.get('botwatch') == CONTRACT_VERSION
        and attributes.get('type') == 'slack'
        and _CONVERSATION_PATTERN.fullmatch(conversation) is not None
        and _is_ts(ts)
        and (thread_ts is None or _is_ts(thread_ts))
    )
    return (
        Ring(conversation=conversation, thread_ts=thread_ts, ts=ts)
        if is_valid and ts is not None
        else None
    )
