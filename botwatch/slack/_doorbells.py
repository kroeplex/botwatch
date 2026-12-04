"""Slack doorbells: what a publisher sends when a message lands or is edited,
and what a source hears."""

import re
from . import _ts
from collections.abc import Collection
from collections.abc import Mapping
from dataclasses import dataclass
from datetime import datetime
from datetime import timedelta
from typing import Protocol

CONTRACT_VERSION = '1'
"""The doorbell contract's version, as its ``botwatch`` attribute carries it."""

_SILENT_SUBTYPES = frozenset({'message_changed', 'message_deleted', 'message_replied'})
"""Subtypes of ``message`` event that change or annotate an existing message
rather than add one. Only a ``message_changed`` that edits it rings."""

_TS_PATTERN = re.compile(r'\d{10}\.\d{6}')

_CONVERSATION_PATTERN = re.compile(r'[A-Z0-9]+')


@dataclass(frozen=True)
class Ring:
    """A doorbell for one view of a conversation, its top level or one thread:
    for a new message, or for an edit to one."""

    conversation: str

    thread_ts: _ts.SlackTs | None
    """The thread's parent ``ts``, or ``None`` for the top level."""

    ts: _ts.SlackTs
    """The ``ts`` of the message that's new, or edited."""

    edited: _ts.SlackTs | None = None
    """The edit's own ``ts``, on an edit's ring."""

    def is_answered(
        self,
        after: _ts.SlackTs,
        reported: Mapping[_ts.SlackTs, _ts.SlackTs | None],
    ) -> bool:
        """Whether a source that reports only messages after ``after``, and
        has recorded the edits in ``reported``, has answered this ring.

        A new message's ring is answered once ``after`` reaches it. An edit's
        ring is answered once a poll has shown its message at that edit or
        later, and at once for a message before ``after`` that the source
        doesn't watch for edits. One for a message after ``after`` waits for
        that message.
        """
        shown = reported.get(self.ts)
        return (
            self.ts <= after
            if self.edited is None or self.ts not in reported
            else shown is not None and shown >= self.edited
        )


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
        """The ``ts`` of each message rung, as new or edited, and not yet
        reached by ``after``, oldest first; given ``heard_before``, by the
        event loop's clock, only of those rung before then."""

    def rung_edits(
        self,
        after: _ts.SlackTs,
        reported: Mapping[_ts.SlackTs, _ts.SlackTs | None],
        *,
        heard_before: float | None = None,
    ) -> list[_ts.SlackTs]:
        """The ``ts`` of each message in ``reported`` with an edit rung that no
        poll has shown yet, oldest first; given ``heard_before``, only of those
        rung before then."""

    def acknowledge(
        self,
        after: _ts.SlackTs,
        reported: Mapping[_ts.SlackTs, _ts.SlackTs | None],
        *,
        heard_before: float | None = None,
    ) -> None:
        """Acknowledges the rings that ``after`` and ``reported`` answer, as
        :meth:`Ring.is_answered` has it, and those heard before
        ``heard_before``, by the event loop's clock."""

    def rung_threads(self, *, heard_before: float | None = None) -> list[Ring]:
        """Each ring heard for a new reply in a thread of the conversation that
        no source watches, not yet acknowledged, oldest ``ts`` first; given
        ``heard_before``, only those rung before then. Only a top-level source
        that discovers threads hears any, and they never count among its own
        rings."""

    def acknowledge_threads(self, rings: Collection[Ring]) -> None:
        """Acknowledges the rings heard for unwatched threads that are among
        ``rings``."""

    async def wait(self, timeout: float) -> None:
        """Waits up to ``timeout`` seconds for a ring, or for the doorbell to go
        up or down."""


def _is_ts(value: object) -> bool:
    return isinstance(value, str) and _TS_PATTERN.fullmatch(value) is not None


def _get_edited_ts(message: object) -> object:
    """A Slack message object's ``edited.ts``, if it has one."""
    edited = message.get('edited') if isinstance(message, Mapping) else None
    return edited.get('ts') if isinstance(edited, Mapping) else None


def _to_attributes(ring: Ring) -> dict[str, str]:
    thread = {'thread_ts': ring.thread_ts} if ring.thread_ts is not None else {}
    edited = {'edited': ring.edited} if ring.edited is not None else {}
    return {
        'botwatch': CONTRACT_VERSION,
        'type': 'slack',
        'conversation': ring.conversation,
        **thread,
        'ts': ring.ts,
        **edited,
    }


def doorbells(event: Mapping[str, object]) -> list[dict[str, str]]:
    """The doorbells to publish for an Events API event, as Pub/Sub attribute
    sets: one for each view of its conversation that a new message lands in,
    or that an edited message is in.

    A top-level message, including a thread's parent, rings the top level; a
    reply rings its thread; and a reply also sent to the channel rings both.
    An edit, a ``message_changed`` whose message's ``edited.ts`` differs from
    its previous message's, rings with its ``edited.ts`` too, and so does one
    without a previous message. Any other event, and a ``message`` event that
    otherwise changes or annotates an existing message, rings nothing.
    """
    conversation = event.get('channel')
    subtype = event.get('subtype')
    is_change = subtype == 'message_changed'
    found = event.get('message') if is_change else event
    message: Mapping[str, object] = found if isinstance(found, Mapping) else {}
    ts = message.get('ts')
    thread_ts = message.get('thread_ts')
    edited = _get_edited_ts(message) if is_change else None
    previous = event.get('previous_message')
    is_edit = (
        is_change
        and _is_ts(edited)
        and (not isinstance(previous, Mapping) or _get_edited_ts(previous) != edited)
    )
    does_ring = (
        event.get('type') == 'message'
        and (is_edit or subtype not in _SILENT_SUBTYPES)
        and isinstance(conversation, str)
        and _CONVERSATION_PATTERN.fullmatch(conversation) is not None
        and _is_ts(ts)
        and (thread_ts is None or _is_ts(thread_ts))
    )
    rings: list[Ring] = []
    if does_ring:
        assert isinstance(conversation, str) and isinstance(ts, str)
        assert edited is None or isinstance(edited, str)
        is_reply = isinstance(thread_ts, str) and thread_ts != ts
        if not is_reply or message.get('subtype') == 'thread_broadcast':
            rings.append(
                Ring(conversation=conversation, thread_ts=None, ts=ts, edited=edited),
            )
        if is_reply:
            assert isinstance(thread_ts, str)
            rings.append(
                Ring(
                    conversation=conversation,
                    thread_ts=thread_ts,
                    ts=ts,
                    edited=edited,
                ),
            )
    return [_to_attributes(ring) for ring in rings]


def parse_doorbell(attributes: Mapping[str, str]) -> Ring | None:
    """The ring a doorbell's attributes describe, or ``None`` for one of a
    version or type this botwatch doesn't know, or that's malformed.
    Attributes it doesn't know are ignored."""
    conversation = attributes.get('conversation', '')
    ts = attributes.get('ts')
    thread_ts = attributes.get('thread_ts')
    edited = attributes.get('edited')
    is_valid = (
        attributes.get('botwatch') == CONTRACT_VERSION
        and attributes.get('type') == 'slack'
        and _CONVERSATION_PATTERN.fullmatch(conversation) is not None
        and _is_ts(ts)
        and (thread_ts is None or _is_ts(thread_ts))
        and (edited is None or _is_ts(edited))
    )
    return (
        Ring(conversation=conversation, thread_ts=thread_ts, ts=ts, edited=edited)
        if is_valid and ts is not None
        else None
    )
