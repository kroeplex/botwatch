"""The events a Slack source reports."""

import pydantic
from .. import _source
from . import _ts
from typing import Annotated
from typing import Literal

type ConversationId = Annotated[
    str,
    pydantic.StringConstraints(pattern=r'^[A-Z0-9]+$'),
]
"""A conversation's ID, such as ``C0123456789``: a channel, private channel, DM
or group DM."""


class _MessageEvent(_source.Event):
    """An event about one message, carrying the message as it was read."""

    conversation: ConversationId

    ts: _ts.SlackTs
    """The message's ``ts``, its ID within the conversation."""

    thread_ts: _ts.SlackTs | None
    """The thread's parent ``ts``, on a reply or on a parent with replies."""

    user: str | None
    """The author's user ID. An app's bot user has one too."""

    bot_id: str | None
    """The app integration that posted it, if an app did."""

    username: str | None
    """The display name an app set when posting with ``chat:write.customize``."""

    subtype: str | None
    """Slack's message subtype, such as ``thread_broadcast``. ``None`` on
    ordinary messages."""

    text: str


class MessagePosted(_MessageEvent):
    """A message was posted to a conversation's top level, or to a thread."""

    type: Literal['slack.message_posted'] = 'slack.message_posted'


class MessageEdited(_MessageEvent):
    """A message the source reported was edited within its ``edit_window``.
    It carries the message's text as of that edit."""

    type: Literal['slack.message_edited'] = 'slack.message_edited'

    edited_ts: _ts.SlackTs
    """The edit's own ``ts``, which Slack gives as ``edited.ts``."""


class ThreadActive(_source.Event):
    """A thread that no source watches has a reply the source hasn't
    announced. Its ``id`` is ``<thread_ts>/<latest_reply>``, and its ``time``
    is ``latest_reply``'s. It carries the thread's first message, so the
    caller can judge the thread without another call."""

    type: Literal['slack.thread_active'] = 'slack.thread_active'

    conversation: ConversationId

    thread_ts: _ts.SlackTs
    """The thread's first message's ``ts``."""

    since: _ts.SlackTs
    """A position to pass as a new thread source's ``start_after``: every
    reply after it is one the caller hasn't been told about."""

    latest_reply: _ts.SlackTs
    """The newest reply's ``ts``, as the source saw it."""

    user: str | None
    """The first message's author's user ID."""

    bot_id: str | None
    """The app integration that posted the first message, if an app did."""

    username: str | None
    """The display name an app set when posting the first message."""

    text: str
    """The first message's text."""


type SlackMessageEvent = MessagePosted | MessageEdited
"""The Slack events about one message, which exclude rules match."""


type SlackEvent = MessagePosted | MessageEdited | ThreadActive
"""Every event a Slack source reports."""
