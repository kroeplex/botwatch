"""How often a Slack source polls: faster while its conversation is active,
and through the shared history while the source is in view of it."""

from . import _api
from . import _ts
from datetime import datetime
from datetime import timedelta

OUT_OF_VIEW = _api.RecentHistory(messages=(), is_complete=False)
"""What a thread reads in place of the shared history once a page has shown
its first message to be older than the page: nothing, so the thread calls
``conversations.replies`` on every poll. The message only ever scrolls further
out. A short page can still mislead it, which costs a replies call per poll
until the next run."""


def stays_in_view(recent: _api.RecentHistory, thread_ts: _ts.SlackTs | None) -> bool:
    """Whether ``recent`` leaves the top level, or a thread, in view of the
    shared history: unless it shows something, and the thread's first message
    is older than all of it."""
    return thread_ts is None or not recent.messages or recent.covers(thread_ts)


def find_newest_ts(
    recent: _api.RecentHistory,
    *,
    is_in_view: bool,
    after: _ts.SlackTs,
) -> _ts.SlackTs:
    """The newest message a source can see without a call of its own: any
    message or reply in ``recent`` while it's in view of the shared history,
    and otherwise the source's own newest, ``after``."""
    shared = [message.latest_ts for message in recent.messages] if is_in_view else []
    return max([after, *shared])


def choose_poll_interval(
    newest: _ts.SlackTs,
    *,
    now: datetime,
    poll_interval: timedelta,
    active_poll_interval: timedelta,
    active_window: timedelta,
) -> timedelta:
    """``active_poll_interval``, when it's the shorter, while ``newest`` is
    within ``active_window`` of ``now``, and ``poll_interval`` otherwise. A
    ``newest`` after ``now``, by clock skew, counts as just posted."""
    age = max(now - _ts.ts_to_datetime(newest), timedelta(0))
    return (
        min(poll_interval, active_poll_interval)
        if age < active_window
        else poll_interval
    )
