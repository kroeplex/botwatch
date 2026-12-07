"""Runs with file and git sources: RFC 0021."""

import asyncio
import json
import pytest
from . import _fake_slack
from ._file_helpers import append
from ._git_repo import AUTHOR
from ._git_repo import EMAIL
from ._git_repo import MAIN
from ._git_repo import GitRepo
from ._run_helpers import Saves
from ._run_helpers import create_clients
from ._run_helpers import run
from botwatch import _config
from botwatch import _defaults
from botwatch import _run
from botwatch import _state
from botwatch import file
from botwatch import git
from botwatch import slack
from collections.abc import Callable
from dataclasses import dataclass
from datetime import datetime
from datetime import timedelta
from datetime import timezone
from pathlib import Path
from typing import Any

_POLL = timedelta(seconds=0.01)

_TOP = _config.SlackSourceConfig(
    type='slack',
    conversation=_fake_slack.CONVERSATION,
    poll_interval=_POLL,
)


def _create_ts(number: int) -> str:
    return f'{1785600000 + number}.000000'


async def test_run_once__writes_file_and_git_events(tmp_path: Path) -> None:
    path = tmp_path / 'log.jsonl'
    append(path, {'n': 1})
    repo = GitRepo.create(tmp_path / 'repo')
    base = repo.commit('base')
    landed = repo.commit('landed', time=1785600000)
    file_source = _config.FileSourceConfig(
        type='file',
        path=str(path),
        poll_interval=_POLL,
        fields=('n',),
    )
    git_source = _config.GitSourceConfig(
        type='git',
        repo=str(repo.path),
        ref=MAIN,
        poll_interval=_POLL,
    )
    config = _config.Config(
        quiet_timeout=timedelta(seconds=10),
        # Long enough for both to report, however loaded the machine.
        linger=timedelta(seconds=2),
        sources=(file_source, git_source),
    )
    saves = Saves()

    async with _fake_slack.FakeSlack().create_client() as client:
        final = await _run.run_once(
            config,
            _state.StateFile(
                sources={
                    file_source.key: file.FileState(),
                    git_source.key: git.GitState(cursor=base),
                },
            ),
            clients=create_clients(client),
            out=saves.out,
            save=saves,
        )

    records = [json.loads(line) for line in saves.out.getvalue().splitlines()]
    assert sorted(
        (record['source'], record['event']['type'], record['wake'])
        for record in records
    ) == [
        (file_source.key, 'file.record_appended', True),
        (git_source.key, 'git.commit_landed', True),
    ]
    events = {record['source']: record['event'] for record in records}
    assert {**events[file_source.key], 'time': None} == {
        'type': 'file.record_appended',
        'id': '0:0',
        'time': None,
        'offset': 0,
        'record': {'n': 1},
    }
    assert events[git_source.key] == {
        'type': 'git.commit_landed',
        'id': landed,
        'time': '2026-08-01T16:00:00.000Z',
        'sha': landed,
        'subject': 'landed',
        'author': AUTHOR,
        'email': EMAIL,
    }
    assert final.sources[git_source.key] == git.GitState(cursor=landed)
    saved = _state.StateFile.from_yaml(final.to_yaml())
    assert saved.sources == final.sources
    assert file_source.key == f'file:{path}'
    assert git_source.key == f'git:{repo.path}#refs/heads/main'


@dataclass(frozen=True)
class _Run:
    started: datetime

    ended: datetime

    lines: list[dict[str, Any]]

    saves: list[_state.StateFile]


def _now() -> datetime:
    return datetime.now(timezone.utc)


def _watch_file(tmp_path: Path) -> tuple[_config.SourceConfig, Callable[[], None]]:
    path = tmp_path / 'log.jsonl'
    path.touch()
    source = _config.FileSourceConfig(
        type='file',
        path=str(path),
        poll_interval=_POLL,
        start_after=0,
    )

    def land() -> None:
        append(path, {'n': 1})

    return source, land


def _watch_git(tmp_path: Path) -> tuple[_config.SourceConfig, Callable[[], None]]:
    repo = GitRepo.create(tmp_path / 'repo')
    source = _config.GitSourceConfig(
        type='git',
        repo=str(repo.path),
        ref=MAIN,
        poll_interval=_POLL,
        start_after=repo.commit('base'),
    )

    def land() -> None:
        repo.commit('landed')

    return source, land


async def _run_until_reported(
    config: _config.Config,
    local: _config.SourceConfig,
    land: Callable[[], None],
) -> list[_Run]:
    """Runs botwatch, carrying the state from run to run, beside a Slack
    conversation with a post every 150ms, until ``local`` reports, having
    called ``land`` after the first run."""
    fake = _fake_slack.FakeSlack()
    fake.post(_create_ts(0))

    async def post() -> None:
        for number in range(1, 1000):
            await asyncio.sleep(0.15)
            fake.post(_create_ts(number))

    runs: list[_Run] = []
    state = _state.StateFile(sources={_TOP.key: slack.SlackState(after=_create_ts(0))})
    async with fake.create_client() as client:
        poster = asyncio.create_task(post())
        while not any(
            line['source'] == local.key for run in runs for line in run.lines
        ):
            assert len(runs) < 30
            if len(runs) == 1:
                land()
            saves = Saves()
            started = _now()
            state, _ = await run(config, state, client, out=saves.out, save=saves)
            runs.append(
                _Run(
                    started=started,
                    ended=_now(),
                    lines=[
                        json.loads(line) for line in saves.out.getvalue().splitlines()
                    ],
                    saves=saves.states,
                ),
            )
        poster.cancel()
    return runs


@pytest.mark.timeout(20)
@pytest.mark.parametrize('create', [_watch_file, _watch_git], ids=['file', 'git'])
async def test_run_once__reports_within_its_delay_and_a_run_beside_a_busier_source(
    create: Callable[[Path], tuple[_config.SourceConfig, Callable[[], None]]],
    tmp_path: Path,
) -> None:
    local, land = create(tmp_path)
    delay = timedelta(seconds=1.5)
    config = _config.Config(
        quiet_timeout=timedelta(seconds=2),
        # Long enough for the git source to report once due, however loaded
        # the machine.
        linger=timedelta(seconds=0.3),
        defaults=_defaults.Defaults(
            file=_defaults.LocalDefaults(delay=delay),
            git=_defaults.LocalDefaults(delay=delay),
        ),
        sources=(_TOP, local),
    )

    runs = await _run_until_reported(config, local, land)

    holds = [
        (index, held_since)
        for index, run in enumerate(runs)
        for saved in run.saves
        if (held_since := getattr(saved.sources.get(local.key), 'held_since', None))
    ]
    reporting = len(runs) - 1
    assert holds
    first_held, held_since = holds[0]
    # Held across runs that the busier source ended, each starting from the
    # saved deadline.
    assert first_held < reporting - 1
    assert {held for _, held in holds} == {held_since}
    # Reported by the run in progress as it falls due, or else the next.
    due = held_since + delay
    assert sum(run.ended > due for run in runs[:reporting]) <= 1
    assert all(
        line['source'] == _TOP.key for run in runs[:reporting] for line in run.lines
    )


async def test_run_once__replays_records_after_one_it_cant_write(
    tmp_path: Path,
) -> None:
    path = tmp_path / 'log.jsonl'
    offsets = append(path, '{"a": "\\ud83d"}\n', {'n': 1})
    source = _config.FileSourceConfig(type='file', path=str(path), poll_interval=_POLL)
    config = _config.Config(
        quiet_timeout=timedelta(seconds=2),
        linger=timedelta(seconds=0.05),
        sources=(source,),
    )
    state = _state.StateFile(sources={source.key: file.FileState()})
    outputs: list[list[dict[str, Any]]] = []

    async with _fake_slack.FakeSlack().create_client() as client:
        for _ in range(2):  # the second replays the first's output
            saves = Saves()
            state, _ = await run(config, state, client, out=saves.out, save=saves)
            outputs.append(
                [json.loads(line) for line in saves.out.getvalue().splitlines()],
            )

    assert [
        [(line['replay'], line['event']['id']) for line in lines] for lines in outputs
    ] == [[(False, f'0:{offsets[1]}')], [(True, f'0:{offsets[1]}')]]
    assert _state.StateFile.from_yaml(state.to_yaml()) == state
