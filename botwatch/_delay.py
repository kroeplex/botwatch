"""The capped delay a local source can hold its events back for, so that a busy
source wakes its caller at most once per ``delay``. See RFC 0021.

A source holds the events it finds, and reports them ``delay`` after it found
the first, including anything found meanwhile. New events never move that
deadline. The time it started holding, ``held_since``, is kept in the source's
state, so that the deadline outlives the run.
"""

import pydantic
from . import _quiet
from . import _utils
from datetime import datetime
from datetime import timedelta
from datetime import timezone
from typing import Annotated

type Time = Annotated[
    pydantic.AwareDatetime,
    pydantic.AfterValidator(lambda time: time.astimezone(timezone.utc)),
    pydantic.PlainSerializer(_utils.datetime.to_rfc3339, when_used='json'),
]
"""A time by the local clock, in UTC, written in RFC 3339."""


def get_now() -> datetime:
    """The local clock, to the millisecond a state file keeps."""
    return _quiet.get_now()


def is_due(held_since: datetime | None, delay: timedelta, now: datetime) -> bool:
    """Whether events held since ``held_since`` are due by ``now``."""
    return held_since is not None and now >= held_since + delay


def find_wait(
    held_since: datetime | None,
    delay: timedelta,
    poll_interval: timedelta,
    now: datetime,
) -> float:
    """Seconds until a source's next poll: ``poll_interval``, or less, while it
    holds events, to poll once more as they fall due."""
    until_due = held_since + delay - now if held_since is not None else poll_interval
    return max(0.0, min(poll_interval, until_due).total_seconds())
