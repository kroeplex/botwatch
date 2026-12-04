"""A doorbell a test rings by hand, for a Slack source."""

import asyncio
import contextlib
from botwatch.slack import _ts
from dataclasses import dataclass
from dataclasses import field
from datetime import datetime
from datetime import timedelta
from datetime import timezone


@dataclass
class FakeDoorbell:
    """Satisfies :class:`botwatch.slack.Doorbell`."""

    is_up: bool = True

    up_since: datetime | None = field(
        default_factory=lambda: datetime.now(timezone.utc),
    )

    up_at: float | None = None
    """When it last came up, by the event loop's clock; ``None`` stands for
    before any source started."""

    poll_interval: timedelta = timedelta(minutes=1)

    newest_heard: _ts.SlackTs | None = None

    heard: list[tuple[_ts.SlackTs, float]] = field(default_factory=list)
    """Each ring not yet settled: its ``ts``, and when it arrived."""

    settled: list[_ts.SlackTs] = field(default_factory=list)

    _changed: asyncio.Event = field(default_factory=asyncio.Event)

    def ring(self, ts: _ts.SlackTs) -> None:
        self.heard.append((ts, asyncio.get_running_loop().time()))
        self.newest_heard = max(self.newest_heard or ts, ts)
        self._changed.set()

    def go(self, *, up: bool) -> None:
        self.is_up = up
        self.up_since = datetime.now(timezone.utc) if up else None
        self.up_at = asyncio.get_running_loop().time() if up else None
        self._changed.set()

    def announced(
        self,
        after: _ts.SlackTs,
        *,
        heard_before: float | None = None,
    ) -> list[_ts.SlackTs]:
        return sorted(
            {
                ts
                for ts, heard_at in self.heard
                if ts > after and (heard_before is None or heard_at < heard_before)
            },
        )

    def settle(self, after: _ts.SlackTs, *, heard_before: float | None = None) -> None:
        done = [
            (ts, heard_at)
            for ts, heard_at in self.heard
            if ts <= after or (heard_before is not None and heard_at < heard_before)
        ]
        self.heard = [heard for heard in self.heard if heard not in done]
        self.settled.extend(ts for ts, _heard_at in done)

    async def wait(self, timeout: float) -> None:
        with contextlib.suppress(TimeoutError):
            await asyncio.wait_for(self._changed.wait(), max(0.0, timeout))
        self._changed.clear()
