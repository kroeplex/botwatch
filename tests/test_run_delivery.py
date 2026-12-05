"""A run's delivery: RFC 0017's buffer, saves, replays and acknowledgement."""

import asyncio
import httpx
import io
import json
import pytest
from . import _fake_pubsub
from . import _fake_slack
from ._run_helpers import Saves
from ._run_helpers import create_clients
from ._run_helpers import create_posted
from ._run_helpers import create_rung_config
from ._run_helpers import post_and_ring
from ._run_helpers import run
from botwatch import _config
from botwatch import _quiet
from botwatch import _run
from botwatch import _state
from botwatch import slack
from datetime import timedelta
from typing import Any

_TOP = _config.SlackSourceConfig(
    type='slack',
    conversation=_fake_slack.CONVERSATION,
    poll_interval=timedelta(seconds=0.01),
)

_GONE = _config.SourceKey('slack:C0GONE')

_SEQ = 1785600200041


def _ts(number: int) -> str:
    return f'{1785600000 + number}.000000'


def _buffered(seq: int, number: int, **fields: Any) -> _state.Buffered:
    return _state.Buffered(
        seq=seq,
        source=fields.pop('source', _TOP.key),
        event=create_posted(_ts(number)),
        **fields,
    )


def _read(out: io.StringIO) -> list[dict[str, Any]]:
    return [json.loads(line) for line in out.getvalue().splitlines()]


def _config_with(**settings: Any) -> _config.Config:
    return _config.Config(
        **{
            'quiet_timeout': timedelta(seconds=1),
            'linger': timedelta(seconds=0.05),
            'sources': (_TOP,),
            **settings,
        },
    )


async def _run_on(
    fake: _fake_slack.FakeSlack,
    config: _config.Config,
    state: _state.StateFile,
    saves: Saves,
) -> _state.StateFile:
    async with fake.create_client() as client:
        new_state = await _run.run_once(
            config,
            state,
            clients=create_clients(client),
            out=saves.out,
            save=saves,
        )
    return new_state


async def test_run_once__saves_each_update_before_writing_it() -> None:
    fake = _fake_slack.FakeSlack()
    fake.post(_ts(1))
    state = _state.StateFile(sources={_TOP.key: slack.SlackState(after=_ts(1))})
    saves = Saves()

    async def post_later() -> None:
        await asyncio.sleep(0.1)
        fake.post(_ts(2))

    poster = asyncio.create_task(post_later())
    final = await _run_on(fake, _config_with(), state, saves)
    await poster

    [record] = _read(saves.out)
    saving = next(
        index
        for index, saved in enumerate(saves.states)
        if any(entry.seq == record['seq'] for entry in saved.buffer)
    )
    assert record['event']['id'] == _ts(2)
    assert _ts(2) not in saves.written[saving]  # saved first, then written
    assert saves.states[saving].sources[_TOP.key] == slack.SlackState(after=_ts(2))
    assert saves.states[saving].next_seq == record['seq'] + 1
    assert saves.states[-1] == final
    assert [entry.event.id for entry in final.buffer] == [_ts(2)]  # unacknowledged


async def test_run_once__replays_the_buffer_first() -> None:
    fake = _fake_slack.FakeSlack()
    fake.post(_ts(3))
    state = _state.StateFile(
        sources={_TOP.key: slack.SlackState(after=_ts(2))},
        buffer=(_buffered(_SEQ, 1, replayed=True), _buffered(_SEQ + 1, 2)),
        next_seq=_SEQ + 5,
    )
    saves = Saves()

    final = await _run_on(fake, _config_with(), state, saves)

    assert [
        (record['seq'], record['replay'], record['wake'], record['event']['id'])
        for record in _read(saves.out)
    ] == [
        (_SEQ, True, False, _ts(1)),
        (_SEQ + 1, True, True, _ts(2)),
        (_SEQ + 5, False, True, _ts(3)),
    ]
    # Its normal end marks what it replayed, which then only rides along.
    assert [(entry.seq, entry.replayed) for entry in final.buffer] == [
        (_SEQ, True),
        (_SEQ + 1, True),
        (_SEQ + 5, False),
    ]
    assert final.next_seq == _SEQ + 6


@pytest.mark.parametrize(
    ('replayed', 'is_woken'),
    [(False, True), (True, False)],
    ids=['waking', 'riding-along'],
)
async def test_run_once__departs_a_linger_after_a_replay_that_wakes(
    replayed: bool,
    is_woken: bool,
) -> None:
    fake = _fake_slack.FakeSlack()
    fake.post(_ts(2))
    state = _state.StateFile(
        sources={_TOP.key: slack.SlackState(after=_ts(2))},
        buffer=(_buffered(_SEQ, 1, replayed=replayed),),
        next_seq=_SEQ + 1,
    )
    loop = asyncio.get_running_loop()
    started = loop.time()

    await _run_on(
        fake, _config_with(quiet_timeout=timedelta(seconds=0.5)), state, Saves()
    )
    lasted = loop.time() - started

    assert (lasted < 0.3) == is_woken


@pytest.mark.parametrize('ack', ['exit', 'explicit'])
async def test_run_once__a_normal_end_under_ack_exit_acknowledges_everything(
    ack: _config.Ack,
) -> None:
    fake = _fake_slack.FakeSlack()
    fake.post(_ts(2))
    state = _state.StateFile(
        sources={_TOP.key: slack.SlackState(after=_ts(1))},
        buffer=(_buffered(_SEQ, 1),),
        next_seq=_SEQ + 1,
    )
    saves = Saves()

    final = await _run_on(fake, _config_with(ack=ack), state, saves)

    assert [record['seq'] for record in _read(saves.out)] == [_SEQ, _SEQ + 1]
    assert [entry.seq for entry in final.buffer] == (
        [] if ack == 'exit' else [_SEQ, _SEQ + 1]
    )
    assert final.next_seq == _SEQ + 2


@pytest.mark.parametrize('ack', ['exit', 'explicit'])
async def test_run_once__a_killed_run_acknowledges_and_marks_nothing(
    ack: _config.Ack,
) -> None:
    fake = _fake_slack.FakeSlack()
    fake.post(_ts(2))
    state = _state.StateFile(
        sources={_TOP.key: slack.SlackState(after=_ts(1))},
        buffer=(_buffered(_SEQ, 1),),
        next_seq=_SEQ + 1,
    )
    saves = Saves()
    config = _config_with(
        ack=ack, quiet_timeout=timedelta(seconds=5), linger=timedelta(seconds=5)
    )

    with pytest.raises(TimeoutError):
        await asyncio.wait_for(_run_on(fake, config, state, saves), 0.3)

    assert [(entry.seq, entry.replayed) for entry in saves.states[-1].buffer] == [
        (_SEQ, False),
        (_SEQ + 1, False),
    ]


class _Gone(io.StringIO):
    """Output whose reader has gone."""

    def write(self, text: str) -> int:
        raise BrokenPipeError('the reader has gone')


@pytest.mark.parametrize('ack', ['exit', 'explicit'])
async def test_run_once__a_run_whose_output_fails_doesnt_end_normally(
    ack: _config.Ack,
) -> None:
    fake = _fake_slack.FakeSlack()
    fake.post(_ts(1))
    state = _state.StateFile(
        sources={_TOP.key: slack.SlackState(after=_ts(1))},
        buffer=(_buffered(_SEQ, 1),),
        next_seq=_SEQ + 1,
    )
    saved: list[_state.StateFile] = []

    async def save(state: _state.StateFile) -> None:
        saved.append(state)

    async with fake.create_client() as client:
        with pytest.raises(_run.OutputError, match='the reader has gone'):
            await _run.run_once(
                _config_with(ack=ack),
                state,
                clients=create_clients(client),
                out=_Gone(),
                save=save,
            )

    # Only its source's checkpoint was saved: nothing acknowledged or marked.
    assert [
        [(entry.seq, entry.replayed) for entry in state.buffer] for state in saved
    ] == [[(_SEQ, False)]]


async def test_run_once__never_buffers_a_failure() -> None:
    fake = _fake_slack.FakeSlack()
    missing = _config.SlackSourceConfig(type='slack', conversation='C0NO')
    saves = Saves()

    final = await _run_on(
        fake,
        _config_with(
            quiet_timeout=timedelta(seconds=0.2),
            sources=(missing,),
        ),
        _state.StateFile(next_seq=_SEQ),
        saves,
    )

    [record] = _read(saves.out)
    assert (record['seq'], record['replay'], record['wake']) == (_SEQ, False, False)
    assert record['event']['type'] == 'botwatch.source_failed'
    assert saves.states[0].next_seq == _SEQ + 1  # its seq is saved first
    assert not final.buffer


async def test_run_once__keeps_a_removed_sources_buffered_events() -> None:
    fake = _fake_slack.FakeSlack()
    fake.post(_ts(1))
    state = _state.StateFile(
        sources={
            _TOP.key: slack.SlackState(after=_ts(1)),
            _GONE: slack.SlackState(after=_ts(1)),
        },
        buffer=(_buffered(_SEQ, 1, source=_GONE),),
        next_seq=_SEQ + 1,
    )
    saves = Saves()

    final = await _run_on(fake, _config_with(), state, saves)

    assert [(record['source'], record['replay']) for record in _read(saves.out)] == [
        (_GONE, True),
    ]
    assert set(final.sources) == {_TOP.key}
    assert [(entry.source, entry.replayed) for entry in final.buffer] == [
        (_GONE, True),
    ]


async def test_run_once__keeps_a_removed_threads_state_until_its_seed_is_saved() -> (
    None
):
    """A removed thread's state seeds its conversation's discovering top
    level, so a save before that source's starting checkpoint keeps it, and
    its activity with it."""
    fake = _fake_slack.FakeSlack()
    fake.post(_ts(1))
    fake.post(_ts(9))
    released = asyncio.Event()

    async def handle(request: httpx.Request) -> httpx.Response:
        if request.url.path.endswith('conversations.history'):
            await released.wait()
        return fake._handle(request)  # pylint: disable=protected-access

    thread_key = _config.SourceKey(f'slack:{_fake_slack.CONVERSATION}/{_ts(1)}')
    other = _config.SlackSourceConfig(
        type='slack',
        conversation=_fake_slack.CONVERSATION,
        thread_ts=_ts(9),
        poll_interval=timedelta(minutes=1),
    )
    config = _config_with(
        sources=(_TOP.model_copy(update={'discover_threads': True}), other),
        quiet_timeout=timedelta(seconds=0.3),
    )
    state = _state.StateFile(
        sources={
            other.key: slack.SlackState(after=_ts(9)),
            thread_key: slack.SlackState(after=_ts(1)),
        },
        active={thread_key: _quiet.Activity(at=_quiet.get_now())},
    )
    saves = Saves()

    async def release_later() -> None:
        await asyncio.sleep(0.1)
        released.set()

    releaser = asyncio.create_task(release_later())
    async with slack.SlackClient(
        'xoxb-test',
        transport=httpx.MockTransport(handle),
    ) as client:
        await _run.run_once(
            config,
            state,
            clients=create_clients(client),
            out=saves.out,
            save=saves,
        )
    await releaser

    # The thread source checkpointed first, while the top level waited on
    # Slack: that save kept the removed thread, and the top level's dropped it.
    assert set(saves.states[0].sources) == {other.key, thread_key}
    assert set(saves.states[0].active) == {other.key, thread_key, _TOP.key}
    top = saves.states[1].sources[_TOP.key]
    assert isinstance(top, slack.SlackState)
    assert top.threads == {_ts(1): _ts(1)}  # seeded
    assert set(saves.states[1].sources) == {other.key, _TOP.key}
    assert set(saves.states[1].active) == {other.key, _TOP.key}


async def test_run_once__acknowledges_a_ring_once_its_update_is_saved() -> None:
    fake_slack = _fake_slack.FakeSlack()
    fake_slack.post(_ts(1))
    fake_pubsub = _fake_pubsub.FakePubSub()
    config = create_rung_config(
        _TOP,
        quiet_timeout=timedelta(seconds=2),
        linger=timedelta(seconds=0.3),
    )
    acked_at_save: list[list[str]] = []
    saves = Saves(
        on_save=lambda state: acked_at_save.append(list(fake_pubsub.acked)),
    )

    async with (
        fake_slack.create_client() as slack_client,
        fake_pubsub.create_client() as pubsub_client,
    ):
        ringer = asyncio.create_task(
            post_and_ring(fake_slack, fake_pubsub, _ts(2), delay=0.2),
        )
        await run(
            config,
            _state.StateFile(),
            slack_client,
            pubsub_client=pubsub_client,
            out=saves.out,
            save=saves,
        )
        await ringer

    saving = next(
        index
        for index, saved in enumerate(saves.states)
        if any(entry.event.id == _ts(2) for entry in saved.buffer)
    )
    assert not acked_at_save[saving]  # the ring was still held as it saved
    assert fake_pubsub.acked == ['ack-1']  # and acknowledged once it had


async def test_run_once__seeds_a_removed_thread_once_beside_a_failing_source() -> None:
    """A removed thread's state is kept only until the discovering top level
    it seeds has saved its checkpoint, whatever another source does, so its
    reply is announced once."""
    fake = _fake_slack.FakeSlack()
    fake.post(_ts(1))
    fake.post(_ts(2), thread_ts=_ts(1))
    thread_key = _config.SourceKey(f'slack:{_fake_slack.CONVERSATION}/{_ts(1)}')
    config = _config_with(
        quiet_timeout=timedelta(seconds=0.3),
        sources=(
            _TOP.model_copy(update={'discover_threads': True}),
            _config.SlackSourceConfig(type='slack', conversation='C0NO'),
        ),
    )
    state = _state.StateFile(sources={thread_key: slack.SlackState(after=_ts(1))})
    announced: list[tuple[str, bool]] = []
    kept: list[bool] = []

    for _ in range(3):
        saves = Saves()
        state = await _run_on(fake, config, state, saves)
        records = _read(saves.out)
        announced.extend(
            (record['event']['id'], record['wake'])
            for record in records
            if record['event']['type'] == 'slack.thread_active'
        )
        kept.append(thread_key in state.sources)
        assert 'botwatch.source_failed' in {
            record['event']['type'] for record in records
        }
        state = state.acknowledge(records[-1]['seq'])  # everything handled

    assert announced == [(f'{_ts(1)}/{_ts(2)}', True)]
    assert kept == [False, False, False]


async def test_run_once__a_failed_save_for_a_doorbell_failure_ends_the_run_at_once() -> (
    None
):
    fake_slack = _fake_slack.FakeSlack()
    fake_slack.post(_ts(1))
    fake_pubsub = _fake_pubsub.FakePubSub(
        subscriptions={_fake_pubsub.SUBSCRIPTION: 'projects/app/topics/other'},
    )
    config = create_rung_config(
        _TOP,
        quiet_timeout=timedelta(seconds=4),
        linger=timedelta(seconds=4),
    )
    saved: list[_state.StateFile] = []

    async def save(state: _state.StateFile) -> None:
        if state.next_seq == _SEQ + 1:  # the failure's seq
            raise _state.SaveError('disk full')
        saved.append(state)

    loop = asyncio.get_running_loop()
    started = loop.time()
    async with (
        fake_slack.create_client() as slack_client,
        fake_pubsub.create_client() as pubsub_client,
    ):
        with pytest.raises(_state.SaveError, match='disk full'):
            await run(
                config,
                _state.StateFile(next_seq=_SEQ),
                slack_client,
                pubsub_client=pubsub_client,
                save=save,
            )

    assert loop.time() - started < 2  # not at the end of the run
    assert all(state.next_seq == _SEQ for state in saved)
