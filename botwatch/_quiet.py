"""Quiet sources: when each source was last active, and the report that one has
gone quiet, which the caller can act on by removing it."""

import pydantic
from . import _source
from . import _utils
from datetime import datetime
from datetime import timedelta
from datetime import timezone
from typing import Literal


def get_now() -> datetime:
    """The local clock, to the millisecond a state file keeps, so that what a
    run computes from it matches what the next run computes from the saved
    copy."""
    now = datetime.now(timezone.utc)
    return now.replace(microsecond=now.microsecond // 1000 * 1000)


class SourceQuiet(_source.Event):
    """A source has had no activity for its ``quiet_after``, or for another
    ``quiet_after`` since its last report. Its ``id`` and ``time`` are
    :attr:`due`."""

    type: Literal['botwatch.source_quiet'] = 'botwatch.source_quiet'

    quiet_since: datetime
    """When the source was last active."""

    due: datetime
    """When this report fell due."""

    @pydantic.field_serializer('quiet_since', 'due', when_used='json')
    def _serialize_times(self, time: datetime) -> str:
        return _utils.datetime.to_rfc3339(time)


class Activity(pydantic.BaseModel):
    """When a source was last active, and when its last report was made."""

    model_config = pydantic.ConfigDict(extra='forbid', frozen=True)

    at: datetime
    """When it last delivered events, after exclusion, or else when a run
    first saw it."""

    reported: datetime | None = pydantic.Field(
        default=None,
        exclude_if=lambda reported: reported is None,
    )
    """When its last report was made, if ever. One made before :attr:`at` is
    from an earlier quiet stretch. Left out while ``None``."""

    @pydantic.field_serializer('at', 'reported', when_used='json')
    def _serialize_times(self, time: datetime | None) -> str | None:
        return _utils.datetime.to_rfc3339(time)

    def find_due(self, quiet_after: timedelta) -> datetime:
        """When its next report falls due: ``quiet_after`` after it went
        quiet, or after its last report, if that was made since."""
        start = (
            self.reported
            if self.reported is not None and self.reported >= self.at
            else self.at
        )
        return start + quiet_after

    def report(self, quiet_after: timedelta, now: datetime) -> SourceQuiet | None:
        """The report due by ``now``, if one is."""
        due = self.find_due(quiet_after)
        return (
            SourceQuiet(
                id=_utils.datetime.to_rfc3339(due),
                time=due,
                quiet_since=self.at,
                due=due,
            )
            if due <= now
            else None
        )
