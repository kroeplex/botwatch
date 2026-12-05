"""A run's reports of quiet sources: RFC 0016."""

import asyncio
import json
import pytest
from . import _fake_slack
from ._run_helpers import Saves
from ._run_helpers import create_clients
from ._run_helpers import create_posted
from botwatch import _config
from botwatch import _quiet
from botwatch import _run
from botwatch import _state
from botwatch import _utils
from botwatch import slack
from datetime import datetime
from datetime import timedelta
from typing import Any

_QUIET_AFTER = timedelta(hours=1)

_PARENT = '1785600001.000000'

_TOP = _config.SlackSourceConfig(
    type='slack',
    conversation=_fake_slack.CONVERSATION,
    poll_interval=timedelta(seconds=0.01),
)

_THREAD = _config.SlackSourceConfig(
    type='slack',
    conversation=_fake_slack.CONVERSATION,
    thread_ts=_PARENT,
    poll_interval=timedelta(seconds=0.01),
    quiet_after=_QUIET_AFTER,
)

_SEQ = 1785600200041


def _ts(number: int) -> str:
    return f'{1785600000 + number}.000000'


def _conversation() -> _fake_slack.FakeSlack:
    """The thread's first message, and a top-level post after it that wakes a
    run whose top level starts at the thread."""
    fake = _fake_slack.FakeSlack()
    fake.post(_PARENT)
    fake.post(_ts(2))
    return fake


def _start(
    thread: _quiet.Activity | None,
    *,
    top_after: str = _PARENT,
    **fields: Any,
) -> _state.StateFile:
    """Both sources from the thread, the top level from ``top_after``, with
    the thread's activity, if any."""
    return _state.StateFile(
        sources={
            _TOP.key: slack.SlackState(after=top_after),
            _THREAD.key: slack.SlackState(after=_PARENT),
        },
        active={_THREAD.key: thread} if thread is not None else {},
        **fields,
    )


def _config_with(**settings: Any) -> _config.Config:
    return _config.Config(
        **{
            'quiet_timeout': timedelta(seconds=0.3),
            'linger': timedelta(seconds=0.05),
            'sources': (_TOP, _THREAD),
            **settings,
        },
    )


def _ago(duration: timedelta) -> datetime:
    return _quiet.get_now() - duration


def _rfc3339(time: datetime) -> str:
    return _utils.datetime.to_rfc3339(time)


async def _run_on(
    fake: _fake_slack.FakeSlack,
    state: _state.StateFile,
    config: _config.Config | None = None,
) -> tuple[_state.StateFile, list[dict[str, Any]], Saves]:
    """One run, returning its final state, its records, and its saves."""
    saves = Saves()
    async with fake.create_client() as client:
        final = await _run.run_once(
            config if config is not None else _config_with(),
            state,
            clients=create_clients(client),
            out=saves.out,
            save=saves,
        )
    records = [json.loads(line) for line in saves.out.getvalue().splitlines()]
    return final, records, saves


def _list_reports(records: list[dict[str, Any]]) -> list[dict[str, Any]]:
    return [
        record
        for record in records
        if record['event']['type'] == 'botwatch.source_quiet'
    ]


async def test_run_once__reports_a_quiet_source_in_a_run_that_wakes() -> None:
    quiet_since = _ago(2 * _QUIET_AFTER)
    due = quiet_since + _QUIET_AFTER
    started = _quiet.get_now()

    final, records, saves = await _run_on(
        _conversation(),
        _start(_quiet.Activity(at=quiet_since)),
    )

    assert [
        (record['source'], record['event']['type'], record['replay'], record['wake'])
        for record in records
    ] == [
        (_TOP.key, 'slack.message_posted', False, True),
        (_THREAD.key, 'botwatch.source_quiet', False, False),
    ]
    assert records[1]['event'] == {
        'type': 'botwatch.source_quiet',
        'id': _rfc3339(due),
        'time': _rfc3339(due),
        'quiet_since': _rfc3339(quiet_since),
        'due': _rfc3339(due),
    }
    reported = final.active[_THREAD.key].reported
    assert reported is not None and started <= reported <= _quiet.get_now()
    # Saved, with when it was made, before it was written.
    saving = next(
        index
        for index, saved in enumerate(saves.states)
        if any(entry.seq == records[1]['seq'] for entry in saved.buffer)
    )
    assert saves.states[saving].active[_THREAD.key].reported == reported
    assert 'botwatch.source_quiet' not in saves.written[saving]
    assert [entry.event.type for entry in final.buffer] == [
        'slack.message_posted',
        'botwatch.source_quiet',
    ]


@pytest.mark.parametrize(
    ('since_report', 'is_due'),
    [(_QUIET_AFTER + timedelta(minutes=1), True), (_QUIET_AFTER / 2, False)],
    ids=['due', 'not-yet'],
)
async def test_run_once__reports_again_quiet_after_after_each_report(
    since_report: timedelta,
    is_due: bool,
) -> None:
    reported = _ago(since_report)
    quiet_since = reported - 2 * _QUIET_AFTER
    due = reported + _QUIET_AFTER

    final, records, _ = await _run_on(
        _conversation(),
        _start(_quiet.Activity(at=quiet_since, reported=reported)),
    )

    assert [record['event'] for record in _list_reports(records)] == (
        [
            {
                'type': 'botwatch.source_quiet',
                'id': _rfc3339(due),
                'time': _rfc3339(due),
                'quiet_since': _rfc3339(quiet_since),
                'due': _rfc3339(due),
            },
        ]
        if is_due
        else []
    )
    assert (final.active[_THREAD.key].reported != reported) == is_due


async def test_run_once__reports_a_long_gap_once() -> None:
    quiet_since = _ago(10 * _QUIET_AFTER)
    fake = _conversation()

    state, first, _ = await _run_on(fake, _start(_quiet.Activity(at=quiet_since)))
    fake.post(_ts(3))
    _, second, _ = await _run_on(fake, state.acknowledge(first[-1]['seq']))

    assert [record['event']['due'] for record in _list_reports(first)] == [
        _rfc3339(quiet_since + _QUIET_AFTER),
    ]
    assert [record['event']['type'] for record in second] == ['slack.message_posted']


async def test_run_once__restarts_the_quiet_time_on_activity() -> None:
    fake = _conversation()
    fake.post(_ts(3), thread_ts=_PARENT)
    quiet_since = _ago(3 * _QUIET_AFTER)
    reported = _ago(_QUIET_AFTER * 1.5)
    started = _quiet.get_now()

    final, records, _ = await _run_on(
        fake,
        _start(_quiet.Activity(at=quiet_since, reported=reported)),
    )

    assert (_THREAD.key, 'slack.message_posted') in {
        (record['source'], record['event']['type']) for record in records
    }
    assert not _list_reports(records)
    assert final.active[_THREAD.key].at >= started
    assert final.active[_THREAD.key].reported == reported


@pytest.mark.parametrize(
    ('replayed', 'is_reported'),
    [(None, False), (True, False), (False, True)],
    ids=['nothing', 'riding-along', 'waking-replay'],
)
async def test_run_once__reports_only_in_a_run_that_wakes(
    replayed: bool | None,
    is_reported: bool,
) -> None:
    buffer = (
        (
            _state.Buffered(
                seq=_SEQ,
                source=_TOP.key,
                replayed=replayed,
                event=create_posted(_ts(2)),
            ),
        )
        if replayed is not None
        else ()
    )

    final, records, _ = await _run_on(
        _conversation(),
        _start(
            _quiet.Activity(at=_ago(2 * _QUIET_AFTER)),
            top_after=_ts(2),
            buffer=buffer,
            next_seq=_SEQ + 1,
        ),
    )

    assert len(records) == len(buffer) + is_reported
    assert bool(_list_reports(records)) == is_reported
    assert (final.active[_THREAD.key].reported is not None) == is_reported


async def test_run_once__replays_a_report_without_waking() -> None:
    due = _ago(_QUIET_AFTER)
    report = _quiet.SourceQuiet(
        id=_rfc3339(due),
        time=due,
        quiet_since=due - _QUIET_AFTER,
        due=due,
    )
    state = _start(
        _quiet.Activity(at=due - _QUIET_AFTER, reported=_ago(timedelta(0))),
        top_after=_ts(2),
        buffer=(_state.Buffered(seq=_SEQ, source=_THREAD.key, event=report),),
        next_seq=_SEQ + 1,
    )
    loop = asyncio.get_running_loop()
    started = loop.time()

    final, records, _ = await _run_on(
        _conversation(),
        state,
        _config_with(quiet_timeout=timedelta(seconds=0.5)),
    )

    assert loop.time() - started >= 0.5  # it never started the linger
    assert [
        (record['seq'], record['replay'], record['wake']) for record in records
    ] == [
        (_SEQ, True, False),
    ]
    assert records[0]['event'] == report.model_dump(mode='json')
    assert [entry.event for entry in final.buffer] == [report]


async def test_run_once__doesnt_count_excluded_events_as_activity() -> None:
    fake = _conversation()
    fake.post(_ts(3), thread_ts=_PARENT, user='U0ME')
    quiet_since = _ago(2 * _QUIET_AFTER)
    config = _config_with(
        sources=(
            _TOP,
            _THREAD.model_copy(update={'exclude': (slack.ExcludeRule(user='U0ME'),)}),
        ),
    )

    final, records, _ = await _run_on(
        fake,
        _start(_quiet.Activity(at=quiet_since)),
        config,
    )

    assert final.sources[_THREAD.key] == slack.SlackState(after=_ts(3))  # read
    assert final.active[_THREAD.key].at == quiet_since
    assert [record['source'] for record in _list_reports(records)] == [_THREAD.key]


async def test_run_once__doesnt_count_replays_as_activity() -> None:
    quiet_since = _ago(2 * _QUIET_AFTER)
    replayed = create_posted(_ts(3)).model_copy(update={'thread_ts': _PARENT})

    final, records, _ = await _run_on(
        _conversation(),
        _start(
            _quiet.Activity(at=quiet_since),
            top_after=_ts(2),
            buffer=(_state.Buffered(seq=_SEQ, source=_THREAD.key, event=replayed),),
            next_seq=_SEQ + 1,
        ),
    )

    assert [(record['source'], record['wake']) for record in records] == [
        (_THREAD.key, True),
        (_THREAD.key, False),
    ]
    assert final.active[_THREAD.key].at == quiet_since


async def test_run_once__drops_a_removed_sources_quiet_time() -> None:
    fake = _conversation()
    quiet_since = _ago(2 * _QUIET_AFTER)
    removed = _config_with(sources=(_TOP,))

    dropped, _, _ = await _run_on(
        fake,
        _start(_quiet.Activity(at=quiet_since)),
        removed,
    )
    fake.post(_ts(3))  # so that the run adding it again wakes
    started = _quiet.get_now()
    added_again, records, _ = await _run_on(fake, dropped)

    assert set(dropped.active) == {_TOP.key}
    assert added_again.active[_THREAD.key].at >= started
    assert not _list_reports(records)


async def test_run_once__starts_every_quiet_time_from_a_state_file_without_one() -> (
    None
):
    state = _state.StateFile.from_yaml(
        'sources:\n'
        f"  {_TOP.key}: {{type: slack, after: '{_PARENT}'}}\n"
        f"  {_THREAD.key}: {{type: slack, after: '{_PARENT}'}}\n"
        f"  slack:C0GONE: {{type: slack, after: '{_PARENT}'}}\n",
    )
    started = _quiet.get_now()

    final, records, saves = await _run_on(_conversation(), state)

    assert not state.active
    assert set(saves.states[0].active) == {_TOP.key, _THREAD.key}
    assert started <= final.active[_THREAD.key].at <= _quiet.get_now()
    assert final.active[_TOP.key].at >= final.active[_THREAD.key].at  # active
    assert not _list_reports(records)  # nothing backfilled from its state
