"""Thread discovery: how a Slack conversation's top level finds replies in its
threads that no source watches. See ``docs/design.md``."""

from . import _api
from . import _doorbells
from . import _events
from . import _ts
from collections.abc import Collection
from collections.abc import Mapping
from collections.abc import Sequence
from dataclasses import dataclass
from dataclasses import field

RECORDS = 200
"""How many threads a discovering source keeps records for, the newest by
``thread_ts``: as many as the shared page shows."""


@dataclass(frozen=True)
class ThreadDiscovery:
    """What a top-level source needs to discover threads, from whoever runs
    it."""

    watched: frozenset[_ts.SlackTs] = frozenset()
    """The threads that sources of their own watch, which it never records."""

    seeds: Mapping[_ts.SlackTs, _ts.SlackTs] = field(default_factory=dict)
    """Records to start from, by ``thread_ts``, such as a removed thread
    source's ``after``."""

    def start_unchecked(
        self,
        unchecked: Collection[_ts.SlackTs],
    ) -> list[_ts.SlackTs]:
        """The seeds whose checks are pending as a source starts: those still
        ``unchecked`` from an earlier run, and the seeds, without watched
        threads."""
        return sorted({*unchecked, *self.seeds} - self.watched)

    def start(
        self,
        threads: Mapping[_ts.SlackTs, _ts.SlackTs],
    ) -> dict[_ts.SlackTs, _ts.SlackTs]:
        """The records to start from: those in ``threads``, and the seeds over
        them, without watched threads."""
        return {
            thread_ts: ts
            for thread_ts, ts in {**threads, **self.seeds}.items()
            if thread_ts not in self.watched
        }


@dataclass(frozen=True)
class Checked:
    """A thread off the shared page, checked with one ``conversations.replies``
    call for a reply after ``since``."""

    since: _ts.SlackTs

    thread: _api.ThreadStart | None
    """What the call returned: ``None`` for a thread that's gone."""

    @property
    def newest(self) -> _ts.SlackTs | None:
        """The newest reply the call returned after ``since``, if any."""
        return max(
            (
                reply.ts
                for reply in (self.thread.replies if self.thread is not None else ())
                if reply.ts > self.since
            ),
            default=None,
        )


def _to_announcement(
    first: _api.Message,
    conversation: str,
    *,
    since: _ts.SlackTs,
    latest_reply: _ts.SlackTs,
) -> _events.ThreadActive:
    return _events.ThreadActive(
        id=f'{first.ts}/{latest_reply}',
        time=_ts.ts_to_datetime(latest_reply),
        conversation=conversation,
        thread_ts=first.ts,
        since=since,
        latest_reply=latest_reply,
        user=first.user,
        bot_id=first.bot_id,
        username=first.username,
        text=first.text,
    )


def _is_first_message(message: _api.Message) -> bool:
    """Whether a top-level message starts its own thread, or would: not a
    reply also sent to the channel."""
    return message.thread_ts is None or message.thread_ts == message.ts


def is_off_page(recent: _api.RecentHistory, thread_ts: _ts.SlackTs) -> bool:
    """Whether a thread's first message is older than every message
    ``recent`` shows, while it's incomplete. Missing from it isn't enough,
    since a new message and its first reply can ring before the message is
    readable."""
    return bool(recent.messages) and not recent.covers(thread_ts)


def discover(
    threads: Mapping[_ts.SlackTs, _ts.SlackTs],
    recent: _api.RecentHistory,
    *,
    conversation: str,
    after: _ts.SlackTs,
    new_messages: Sequence[_api.Message],
    watched: Collection[_ts.SlackTs],
    checked: Mapping[_ts.SlackTs, Checked],
) -> tuple[list[_events.ThreadActive], dict[_ts.SlackTs, _ts.SlackTs]]:
    """Compares the records of threads no source watches against a poll's
    shared page and ``new_messages``, those after ``after`` it read, some
    perhaps beyond the page, and against the threads off the page that it
    ``checked``, and returns the announcements, oldest ``latest_reply``
    first, and the records after them.

    Every first message on the page or among ``new_messages`` that no source
    watches is compared. One
    newer than ``after``, the poll's starting position, and not yet recorded,
    is recorded at its own ``ts``; any other unrecorded one, silently at its
    newest. One whose ``latest_reply`` is newer than its record is then
    announced from the record, which moves to it. A checked thread that shows
    a reply after its ``since`` is announced from it, and moves a record it
    has. Records of watched threads are dropped, those the page doesn't show
    are otherwise left alone, and only the newest :data:`RECORDS` are kept.
    """
    records = {
        thread_ts: ts for thread_ts, ts in threads.items() if thread_ts not in watched
    }
    announcements: list[_events.ThreadActive] = []
    beyond_page = [
        message for message in new_messages if recent.find(message.ts) is None
    ]
    for message in sorted(
        [*recent.messages, *beyond_page],
        key=lambda message: message.ts,
    ):
        if _is_first_message(message) and message.ts not in watched:
            recorded = records.setdefault(
                message.ts,
                message.ts if message.ts > after else message.latest_ts,
            )
            if message.latest_reply is not None and message.latest_reply > recorded:
                announcements.append(
                    _to_announcement(
                        message,
                        conversation,
                        since=recorded,
                        latest_reply=message.latest_reply,
                    ),
                )
                records[message.ts] = message.latest_reply
    for thread_ts, result in sorted(checked.items()):
        newest = result.newest
        if (
            result.thread is not None
            and newest is not None
            and thread_ts not in watched
        ):
            announcements.append(
                _to_announcement(
                    result.thread.first,
                    conversation,
                    since=result.since,
                    latest_reply=newest,
                ),
            )
            if thread_ts in records:
                records[thread_ts] = max(records[thread_ts], newest)
    return (
        sorted(
            announcements,
            key=lambda announcement: (
                announcement.latest_reply,
                announcement.thread_ts,
            ),
        ),
        dict(sorted(records.items())[-RECORDS:]),
    )


def find_recorded(
    rings: Sequence[_doorbells.Ring],
    threads: Mapping[_ts.SlackTs, _ts.SlackTs],
) -> set[_doorbells.Ring]:
    """The rings for unwatched threads that the records in ``threads`` reach,
    which are answered."""
    return {
        ring
        for ring in rings
        if ring.thread_ts is not None
        and ring.ts <= threads.get(ring.thread_ts, _ts.EPOCH)
    }


def find_sinces(
    threads: Mapping[_ts.SlackTs, _ts.SlackTs],
    recent: _api.RecentHistory,
    *,
    rings: Sequence[_doorbells.Ring],
    seeds: Collection[_ts.SlackTs],
) -> dict[_ts.SlackTs, _ts.SlackTs]:
    """The threads off ``recent`` to check, each with the position to check it
    from: each of ``seeds`` with a record, from its record; and each thread
    with one of ``rings`` that its record doesn't reach, from its record, or
    else from one microsecond before its oldest such ring. That's safe, since
    a ``start_after`` is exclusive and a ``ts`` is unique within a
    conversation."""
    return {
        **{
            ring.thread_ts: threads.get(ring.thread_ts, _ts.just_before(ring.ts))
            for ring in sorted(rings, key=lambda ring: ring.ts, reverse=True)
            if ring.thread_ts is not None
            and is_off_page(recent, ring.thread_ts)
            and ring.ts > threads.get(ring.thread_ts, _ts.EPOCH)
        },
        **{
            thread_ts: threads[thread_ts]
            for thread_ts in seeds
            if thread_ts in threads and is_off_page(recent, thread_ts)
        },
    }


async def check(
    client: _api.SlackClient,
    conversation: str,
    sinces: Mapping[_ts.SlackTs, _ts.SlackTs],
) -> dict[_ts.SlackTs, Checked]:
    """Checks each thread in ``sinces`` for a reply after its position, with
    one ``conversations.replies`` call."""
    return {
        thread_ts: Checked(
            since=since,
            thread=await client.fetch_thread_start(
                conversation,
                thread_ts,
                oldest=since,
            ),
        )
        for thread_ts, since in sorted(sinces.items())
    }


def find_confirmed(
    rings: Sequence[_doorbells.Ring],
    checked: Mapping[_ts.SlackTs, Checked],
) -> set[_doorbells.Ring]:
    """Those of ``rings``, pending when the threads were ``checked``, for a
    thread whose check showed a reply after its ``since``, which they all
    come after, so its announcement answers them."""
    confirmed = {
        thread_ts for thread_ts, result in checked.items() if result.newest is not None
    }
    return {ring for ring in rings if ring.thread_ts in confirmed}
