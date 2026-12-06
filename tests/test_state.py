import pydantic
import pytest
from ._run_helpers import create_posted
from botwatch import _config
from botwatch import _quiet
from botwatch import _state
from botwatch import file
from botwatch import git
from botwatch import slack
from datetime import datetime
from datetime import timezone
from pathlib import Path
from pytest_mock import MockerFixture

_STATE = _state.StateFile(
    sources={
        _config.SourceKey('slack:C1'): slack.SlackState(after='1785600001.000000'),
        _config.SourceKey('slack:C1/1785600000.000100'): slack.SlackState(
            after='1785600002.000000',
        ),
    },
)


def test_StateFile__round_trips_through_yaml() -> None:
    text = _STATE.to_yaml()

    assert text == (
        'sources:\n'
        '  slack:C1:\n'
        '    type: slack\n'
        "    after: '1785600001.000000'\n"
        '  slack:C1/1785600000.000100:\n'
        '    type: slack\n'
        "    after: '1785600002.000000'\n"
    )
    assert _state.StateFile.from_yaml(text) == _STATE


@pytest.mark.parametrize(
    'text',
    [
        "sources: {'slack:C1': {type: svn, after: '1785600001.000000'}}",
        "sources: {'slack:C1': {type: slack, after: 'soon'}}",
        'cursors: {}',
    ],
)
def test_StateFile__from_yaml__rejects_invalid(text: str) -> None:
    with pytest.raises(pydantic.ValidationError):
        _state.StateFile.from_yaml(text)


def test_StateFile__keeps_reported_messages() -> None:
    state = _state.StateFile(
        sources={
            _config.SourceKey('slack:C1'): slack.SlackState(
                after='1785600002.000000',
                reported={
                    '1785600001.000000': None,
                    '1785600002.000000': '1785600003.000000',
                },
            ),
        },
    )

    text = state.to_yaml()

    assert text == (
        'sources:\n'
        '  slack:C1:\n'
        '    type: slack\n'
        "    after: '1785600002.000000'\n"
        '    reported:\n'
        "      '1785600001.000000': null\n"
        "      '1785600002.000000': '1785600003.000000'\n"
    )
    assert _state.StateFile.from_yaml(text) == state


def test_StateFile__leaves_out_an_empty_reported_and_threads() -> None:
    text = "sources: {'slack:C1': {type: slack, after: '1785600001.000000'}}"

    state = _state.StateFile.from_yaml(text)

    assert state.sources[_config.SourceKey('slack:C1')] == slack.SlackState(
        after='1785600001.000000',
        reported={},
        threads={},
    )
    assert 'reported' not in state.to_yaml()
    assert 'threads' not in state.to_yaml()


def test_StateFile__keeps_recorded_threads() -> None:
    state = _state.StateFile(
        sources={
            _config.SourceKey('slack:C1'): slack.SlackState(
                after='1785600002.000000',
                threads={
                    '1785600001.000000': '1785600003.000000',
                    '1785600002.000000': '1785600002.000000',
                },
            ),
        },
    )

    text = state.to_yaml()

    assert text == (
        'sources:\n'
        '  slack:C1:\n'
        '    type: slack\n'
        "    after: '1785600002.000000'\n"
        '    threads:\n'
        "      '1785600001.000000': '1785600003.000000'\n"
        "      '1785600002.000000': '1785600002.000000'\n"
    )
    assert _state.StateFile.from_yaml(text) == state


def test_StateFile__keeps_each_sources_activity() -> None:
    at = datetime(2026, 8, 1, 16, tzinfo=timezone.utc)
    state = _STATE.model_copy(
        update={
            'active': {
                _config.SourceKey('slack:C1'): _quiet.Activity(at=at),
                _config.SourceKey('slack:C1/1785600000.000100'): _quiet.Activity(
                    at=at,
                    reported=at.replace(day=4),
                ),
            },
        },
    )

    text = state.to_yaml()

    assert text.endswith(
        'active:\n'
        '  slack:C1:\n'
        "    at: '2026-08-01T16:00:00.000Z'\n"
        '  slack:C1/1785600000.000100:\n'
        "    at: '2026-08-01T16:00:00.000Z'\n"
        "    reported: '2026-08-04T16:00:00.000Z'\n"
    )
    assert _state.StateFile.from_yaml(text) == state
    assert 'active' not in _STATE.to_yaml()  # left out while empty


def test_StateFile__keeps_a_buffered_quiet_report() -> None:
    due = datetime(2026, 8, 4, 16, tzinfo=timezone.utc)
    state = _state.StateFile(
        buffer=(
            _state.Buffered(
                seq=41,
                source=_config.SourceKey('slack:C1'),
                event=_quiet.SourceQuiet(
                    id='2026-08-04T16:00:00.000Z',
                    time=due,
                    quiet_since=due.replace(day=1),
                    due=due,
                ),
            ),
        ),
        next_seq=42,
    )

    assert _state.StateFile.from_yaml(state.to_yaml()) == state


def test_StateFile__load__treats_a_missing_file_as_empty(tmp_path: Path) -> None:
    assert _state.StateFile.load(tmp_path / 'state.yaml') == _state.StateFile()


def test_StateFile__save(tmp_path: Path) -> None:
    path = tmp_path / 'state.yaml'
    path.write_text('stale')

    _STATE.save(path)

    assert _state.StateFile.load(path) == _STATE
    assert [child.name for child in tmp_path.iterdir()] == ['state.yaml']


_BUFFERED = _state.StateFile(
    sources={
        _config.SourceKey('slack:C1'): slack.SlackState(after='1785600002.000000')
    },
    buffer=(
        _state.Buffered(
            seq=41,
            source=_config.SourceKey('slack:C1'),
            replayed=True,
            event=create_posted('1785600001.000000'),
        ),
        _state.Buffered(
            seq=43,
            source=_config.SourceKey('slack:C0GONE'),
            event=create_posted('1785600002.000000'),
        ),
    ),
    next_seq=44,
    generation='0123abcd',
)


def test_StateFile__keeps_the_buffer() -> None:
    text = _BUFFERED.to_yaml()

    assert _state.StateFile.from_yaml(text) == _BUFFERED
    assert text.count('replayed: true') == 1
    assert 'replayed: false' not in text
    assert 'next_seq: 44\n' in text
    assert 'buffer' not in _STATE.to_yaml()  # left out while empty


@pytest.mark.parametrize(
    ('seq', 'kept'),
    [(0, [41, 43]), (41, [43]), (42, [43]), (43, []), (100, [])],
)
def test_StateFile__acknowledge(seq: int, kept: list[int]) -> None:
    assert [entry.seq for entry in _BUFFERED.acknowledge(seq).buffer] == kept


@pytest.mark.parametrize(
    ('seq', 'is_issued'),
    [(1, True), (43, True), (44, False), (100, False)],
)
def test_StateFile__is_issued(seq: int, is_issued: bool) -> None:
    assert _BUFFERED.is_issued(seq) == is_issued
    assert not _state.StateFile().is_issued(seq)  # a new file has issued none


class Test_StateStore:
    async def test__saves_with_a_fresh_generation(self, tmp_path: Path) -> None:
        path = tmp_path / 'state.yaml'
        store, state = _state.StateStore.open(path)

        await store.save(_STATE)
        first = _state.StateFile.load(path).generation
        await store.save(_STATE)
        second = _state.StateFile.load(path)

        assert state == _state.StateFile()
        assert first is not None
        assert second.generation not in (None, first)
        assert second.model_copy(update={'generation': None}) == _STATE
        assert store.generation == second.generation

    @pytest.mark.parametrize('previous', [None, _STATE], ids=['new', 'existing'])
    async def test__refuses_to_save_over_another_runs_save(
        self,
        previous: _state.StateFile | None,
        tmp_path: Path,
    ) -> None:
        path = tmp_path / 'state.yaml'
        if previous is not None:
            previous.save(path)
        store, _ = _state.StateStore.open(path)
        other, _ = _state.StateStore.open(path)
        await other.save(_BUFFERED)

        with pytest.raises(_state.ConflictError, match='another run'):
            await store.save(_STATE)

        assert _state.StateFile.load(path).buffer == _BUFFERED.buffer

    async def test__refuses_once_the_file_is_deleted(self, tmp_path: Path) -> None:
        path = tmp_path / 'state.yaml'
        store, _ = _state.StateStore.open(path)
        await store.save(_STATE)
        path.unlink()

        with pytest.raises(_state.ConflictError):
            await store.save(_STATE)

        assert not path.exists()

    async def test__fails_when_saving_fails(
        self,
        tmp_path: Path,
        mocker: MockerFixture,
    ) -> None:
        path = tmp_path / 'state.yaml'
        store, _ = _state.StateStore.open(path)
        mocker.patch.object(_state.StateFile, 'save', side_effect=OSError('full'))

        with pytest.raises(_state.SaveError, match='cannot save.*full'):
            await store.save(_STATE)

        assert store.generation is None  # the next save expects the old file


def test_StateFile__keeps_file_and_git_states() -> None:
    held_since = datetime(2026, 8, 1, 16, tzinfo=timezone.utc)
    state = _state.StateFile(
        sources={
            _config.SourceKey('file:/log.jsonl'): file.FileState(
                offset=120,
                device=16777232,
                inode=4242,
                start_hash='0123456789abcdef',
                end_hash='fedcba9876543210',
                rewinds=1,
                pending_rewind=file.PendingRewind(reason='truncated', time=held_since),
                held_since=held_since,
            ),
            _config.SourceKey('file:/new.jsonl'): file.FileState(),
            _config.SourceKey('git:/repo#refs/heads/main'): git.GitState(
                cursor='a' * 40,
                moves=2,
                held_since=held_since,
            ),
            _config.SourceKey('git:/repo#refs/heads/next'): git.GitState(),
        },
    )

    text = state.to_yaml()

    assert text == (
        'sources:\n'
        '  file:/log.jsonl:\n'
        '    type: file\n'
        '    offset: 120\n'
        '    device: 16777232\n'
        '    inode: 4242\n'
        '    start_hash: 0123456789abcdef\n'
        '    end_hash: fedcba9876543210\n'
        '    rewinds: 1\n'
        '    pending_rewind:\n'
        '      reason: truncated\n'
        "      time: '2026-08-01T16:00:00.000Z'\n"
        "    held_since: '2026-08-01T16:00:00.000Z'\n"
        '  file:/new.jsonl:\n'
        '    type: file\n'
        '    offset: 0\n'
        '    rewinds: 0\n'
        '  git:/repo#refs/heads/main:\n'
        '    type: git\n'
        f'    cursor: {'a' * 40}\n'
        '    moves: 2\n'
        "    held_since: '2026-08-01T16:00:00.000Z'\n"
        '  git:/repo#refs/heads/next:\n'
        '    type: git\n'
        '    cursor: null\n'
        '    moves: 0\n'
    )
    assert _state.StateFile.from_yaml(text) == state
