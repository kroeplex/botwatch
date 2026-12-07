"""A doorbell a test rings by hand, for a Slack source."""

import asyncio
import botwatch
import contextlib
from . import _fake_slack
from botwatch import slack
from botwatch.slack import _ts
from collections.abc import Callable
from collections.abc import Collection
from collections.abc import Mapping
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

    heard: list[tuple[slack.Ring, float]] = field(default_factory=list)
    """Each ring not yet acknowledged, and when it arrived."""

    thread_heard: list[tuple[slack.Ring, float]] = field(default_factory=list)
    """Each ring for an unwatched thread not yet acknowledged, and when it
    arrived."""

    acknowledged: list[slack.Ring] = field(default_factory=list)

    _changed: asyncio.Event = field(default_factory=asyncio.Event)

    def ring(self, ts: _ts.SlackTs, *, edited: _ts.SlackTs | None = None) -> None:
        """Rings for a new message, or with ``edited`` for an edit to one."""
        ring = slack.Ring(
            conversation=_fake_slack.CONVERSATION,
            thread_ts=None,
            ts=ts,
            edited=edited,
        )
        self.heard.append((ring, asyncio.get_running_loop().time()))
        self.newest_heard = max(self.newest_heard or ts, ts)
        self._changed.set()

    def ring_thread(self, thread_ts: _ts.SlackTs, ts: _ts.SlackTs) -> None:
        """Rings for a new reply in a thread no source watches, as the ring
        source routes it to a top level that discovers threads."""
        ring = slack.Ring(
            conversation=_fake_slack.CONVERSATION,
            thread_ts=thread_ts,
            ts=ts,
        )
        self.thread_heard.append((ring, asyncio.get_running_loop().time()))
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
                ring.ts
                for ring, heard_at in self.heard
                if ring.ts > after and (heard_before is None or heard_at < heard_before)
            },
        )

    def rung_edits(
        self,
        after: _ts.SlackTs,
        reported: Mapping[_ts.SlackTs, _ts.SlackTs | None],
        *,
        heard_before: float | None = None,
    ) -> list[_ts.SlackTs]:
        return sorted(
            {
                ring.ts
                for ring, heard_at in self.heard
                if ring.edited is not None
                and ring.ts <= after
                and not ring.is_answered(after, reported)
                and (heard_before is None or heard_at < heard_before)
            },
        )

    def acknowledge(
        self,
        after: _ts.SlackTs,
        reported: Mapping[_ts.SlackTs, _ts.SlackTs | None],
        *,
        heard_before: float | None = None,
    ) -> None:
        done = [
            (ring, heard_at)
            for ring, heard_at in self.heard
            if ring.is_answered(after, reported)
            or (heard_before is not None and heard_at < heard_before)
        ]
        self.heard = [heard for heard in self.heard if heard not in done]
        self.acknowledged.extend(ring for ring, _heard_at in done)

    def rung_threads(self, *, heard_before: float | None = None) -> list[slack.Ring]:
        return sorted(
            (
                ring
                for ring, heard_at in self.thread_heard
                if heard_before is None or heard_at < heard_before
            ),
            key=lambda ring: ring.ts,
        )

    def acknowledge_threads(self, rings: Collection[slack.Ring]) -> None:
        done = [
            (ring, heard_at) for ring, heard_at in self.thread_heard if ring in rings
        ]
        self.thread_heard = [heard for heard in self.thread_heard if heard not in done]
        self.acknowledged.extend(ring for ring, _heard_at in done)

    async def wait(self, timeout: float) -> None:
        with contextlib.suppress(TimeoutError):
            await asyncio.wait_for(self._changed.wait(), max(0.0, timeout))
        self._changed.clear()


async def resume_until(
    source: botwatch.Source[slack.SlackState, slack.SlackEvent],
    condition: Callable[[], object],
) -> None:
    """Asks ``source`` for its next update, as a consumer that has saved the
    last one does, until ``condition`` holds, then cancels the pull."""
    pull = asyncio.ensure_future(anext(source))
    try:
        async with asyncio.timeout(2):
            while not condition():
                await asyncio.sleep(0.01)
    finally:
        pull.cancel()
        with contextlib.suppress(asyncio.CancelledError):
            await pull
