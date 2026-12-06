"""The git source, against real repositories: RFC 0021."""

import asyncio
import botwatch
import contextlib
import os
import pytest
import signal
import subprocess
from ._git_repo import AUTHOR
from ._git_repo import EMAIL
from ._git_repo import MAIN
from ._git_repo import GitRepo
from botwatch import git
from botwatch.git import _git
from collections.abc import Callable
from collections.abc import Sequence
from datetime import datetime
from datetime import timedelta
from datetime import timezone
from pathlib import Path
from pytest_mock import MockerFixture

_POLL = timedelta(seconds=0.01)

_MISSING = '0123456789abcdef0123456789abcdef01234567'
"""A commit no repository has."""


@pytest.fixture(name='repo')
def _create_repo(tmp_path: Path) -> GitRepo:
    return GitRepo.create(tmp_path / 'repo')


def _watch(
    repo: GitRepo,
    state: git.GitState | None,
    *,
    ref: str = MAIN,
    delay: timedelta = timedelta(0),
) -> botwatch.Source[git.GitState, git.GitEvent]:
    return git.watch(
        str(repo.path),
        ref,
        state=state,
        poll_interval=_POLL,
        delay=delay,
    )


def _summarize(events: Sequence[git.GitEvent]) -> list[str]:
    """Each event as its commit's SHA, or as its type and ``id``."""
    return [
        event.sha if isinstance(event, git.CommitLanded) else f'{event.type} {event.id}'
        for event in events
    ]


async def test_watch__reports_each_commit_oldest_first(repo: GitRepo) -> None:
    base = repo.commit('base')
    source = _watch(repo, None)

    async with contextlib.aclosing(source):
        checkpoint = await anext(source)
        first = repo.commit('first', time=1785600000)
        second = repo.commit('second\n\nwith a body')
        update = await anext(source)

    assert checkpoint.state == git.GitState(cursor=base)
    assert _summarize(update.events) == [first, second]
    assert update.events[0] == git.CommitLanded(
        id=first,
        time=datetime(2026, 8, 1, 16, tzinfo=timezone.utc),
        sha=first,
        subject='first',
        author=AUTHOR,
        email=EMAIL,
    )
    assert isinstance(update.events[1], git.CommitLanded)
    assert update.events[1].subject == 'second'
    assert update.state == git.GitState(cursor=second)


async def test_watch__reports_a_merge_after_its_parents(repo: GitRepo) -> None:
    base = repo.commit('base')
    side = repo.commit('side', ref=None)
    main = repo.commit('main')
    merge = repo.commit('merge', parents=[main, side])
    source = _watch(repo, git.GitState(cursor=base))

    async with contextlib.aclosing(source):
        await anext(source)
        update = await anext(source)

    reported = _summarize(update.events)
    assert sorted(reported) == sorted([side, main, merge])
    assert reported[-1] == merge


async def test_watch__reports_a_forced_move_then_the_new_commits(
    repo: GitRepo,
) -> None:
    base = repo.commit('base')
    dropped = repo.commit('dropped')
    source = _watch(repo, git.GitState(cursor=dropped, moves=2))

    async with contextlib.aclosing(source):
        await anext(source)
        repo.move(MAIN, base)
        rebased = repo.commit('rebased')
        update = await anext(source)

    assert _summarize(update.events) == ['git.ref_forced ref_forced:3', rebased]
    forced = update.events[0]
    assert isinstance(forced, git.RefForced)
    assert (forced.before, forced.after) == (dropped, rebased)
    assert update.state == git.GitState(cursor=rebased, moves=3)


async def test_watch__reports_a_move_back_as_forced(repo: GitRepo) -> None:
    base = repo.commit('base')
    reported = repo.commit('reported')
    source = _watch(repo, git.GitState(cursor=reported))

    async with contextlib.aclosing(source):
        await anext(source)
        repo.move(MAIN, base)
        update = await anext(source)

    assert _summarize(update.events) == ['git.ref_forced ref_forced:1']


async def test_watch__counts_a_missing_cursor_as_forced(repo: GitRepo) -> None:
    history = repo.commit_many(3)
    source = _watch(repo, git.GitState(cursor=_MISSING))

    async with contextlib.aclosing(source):
        await anext(source)
        update = await anext(source)

    assert _summarize(update.events) == ['git.ref_forced ref_forced:1', *history]


async def test_watch__reports_the_newest_commits_after_a_skip(repo: GitRepo) -> None:
    base = repo.commit('base')
    source = _watch(repo, None)

    async with contextlib.aclosing(source):
        await anext(source)
        landed = repo.commit_many(git.MAX_COMMITS + 5)
        update = await anext(source)

    skipped = update.events[0]
    assert isinstance(skipped, git.CommitsSkipped)
    assert (skipped.id, skipped.count, skipped.before, skipped.after) == (
        'commits_skipped:1',
        5,
        base,
        landed[-1],
    )
    assert _summarize(update.events[1:]) == landed[5:]
    assert update.state == git.GitState(cursor=landed[-1], moves=1)


async def test_watch__counts_a_missing_cursors_whole_history_as_skipped(
    repo: GitRepo,
) -> None:
    history = repo.commit_many(git.MAX_COMMITS + 2)
    source = _watch(repo, git.GitState(cursor=_MISSING))

    async with contextlib.aclosing(source):
        await anext(source)
        update = await anext(source)

    assert _summarize(update.events[:2]) == [
        'git.ref_forced ref_forced:1',
        'git.commits_skipped commits_skipped:2',
    ]
    assert isinstance(update.events[1], git.CommitsSkipped)
    assert update.events[1].count == 2
    assert _summarize(update.events[2:]) == history[2:]


async def test_watch__waits_for_a_missing_ref(repo: GitRepo) -> None:
    repo.commit('base')
    branch = 'refs/heads/feature'
    source = _watch(repo, None, ref=branch)

    async with contextlib.aclosing(source):
        checkpoint = await anext(source)
        started = repo.commit('started', ref=branch)
        seen = await anext(source)
        landed = repo.commit('landed', ref=branch)
        update = await anext(source)
        repo.delete(branch)
        pulling = asyncio.ensure_future(anext(source))
        await asyncio.sleep(0.1)  # polls without the ref
        is_quiet = not pulling.done()
        back = repo.commit('back', parents=[landed], ref=branch)
        returned = await pulling

    assert checkpoint.state == git.GitState(cursor=None)
    # A fresh source starts silently from the first commit it sees.
    assert (seen.events, seen.state) == ((), git.GitState(cursor=started))
    assert _summarize(update.events) == [landed]
    assert is_quiet
    assert _summarize(returned.events) == [back]


async def test_watch__peels_an_annotated_tag(repo: GitRepo) -> None:
    base = repo.commit('base')
    repo.git('tag', '--annotate', '--message', 'one', 'v1', base)
    source = _watch(repo, None, ref='refs/tags/v1')

    async with contextlib.aclosing(source):
        checkpoint = await anext(source)

    assert checkpoint.state == git.GitState(cursor=base)


def _nest_in_a_repository(path: Path) -> Path:
    """A directory inside a repository, which isn't one itself."""
    GitRepo.create(path / 'outer').commit('base')
    nested = path / 'outer' / 'nested'
    nested.mkdir()
    return nested


@pytest.mark.parametrize(
    ('make', 'message'),
    [
        (lambda path: path, 'not a git repository'),
        (lambda path: path / 'missing', 'cannot change to'),
        (_nest_in_a_repository, 'not a git repository'),
    ],
    ids=['not_a_repository', 'missing', 'inside_a_repository'],
)
async def test_watch__fails_outside_a_repository(
    make: Callable[[Path], Path],
    message: str,
    tmp_path: Path,
) -> None:
    source = git.watch(str(make(tmp_path)), MAIN, state=None)

    async with contextlib.aclosing(source):
        with pytest.raises(git.GitError, match=message):
            await anext(source)


async def test_watch__holds_commits_for_its_delay(repo: GitRepo) -> None:
    base = repo.commit('base')
    delay = timedelta(seconds=0.2)
    source = _watch(repo, git.GitState(cursor=base), delay=delay)
    loop = asyncio.get_running_loop()

    async with contextlib.aclosing(source):
        await anext(source)
        first = repo.commit('first')
        holding = await anext(source)
        held_at = loop.time()
        second = repo.commit('second')
        update = await anext(source)
        reported_at = loop.time()

    assert holding.events == ()
    assert holding.state.cursor == base
    assert holding.state.held_since is not None
    # Reported from the cursor to the ref as it is then.
    assert _summarize(update.events) == [first, second]
    assert update.state == git.GitState(cursor=second)
    assert reported_at - held_at >= delay.total_seconds() - 0.02


async def test_watch__reports_at_once_a_hold_past_its_deadline(
    repo: GitRepo,
) -> None:
    base = repo.commit('base')
    landed = repo.commit('landed')
    held = git.GitState(
        cursor=base,
        held_since=datetime.now(timezone.utc) - timedelta(minutes=5),
    )
    source = _watch(repo, held, delay=timedelta(minutes=1))

    async with contextlib.aclosing(source):
        checkpoint = await anext(source)
        update = await asyncio.wait_for(anext(source), 2)

    assert checkpoint.state == held
    assert _summarize(update.events) == [landed]
    assert update.state.held_since is None


async def test_watch__clears_a_hold_whose_commits_are_gone(repo: GitRepo) -> None:
    base = repo.commit('base')
    source = _watch(repo, git.GitState(cursor=base), delay=timedelta(seconds=0.1))

    async with contextlib.aclosing(source):
        await anext(source)
        repo.commit('reset away')
        holding = await anext(source)
        repo.move(MAIN, base)
        cleared = await anext(source)

    assert holding.state.held_since is not None
    assert (cleared.events, cleared.state) == ((), git.GitState(cursor=base))


async def test_run_git__kills_and_reaps_git_when_cancelled(
    tmp_path: Path,
    mocker: MockerFixture,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    hanging = tmp_path / 'bin' / 'git'
    hanging.parent.mkdir()
    hanging.write_text('#!/bin/sh\nexec sleep 30\n')
    hanging.chmod(0o755)
    path = os.environ['PATH']
    monkeypatch.setenv('PATH', f'{hanging.parent}{os.pathsep}{path}')
    spawn = mocker.spy(asyncio, 'create_subprocess_exec')

    running = asyncio.create_task(_git.run_git(str(tmp_path), 'rev-parse'))
    while not spawn.spy_return_list:
        await asyncio.sleep(0.01)
    process = spawn.spy_return_list[0]
    running.cancel()
    with pytest.raises(asyncio.CancelledError):
        await running

    assert process.returncode == -signal.SIGKILL


async def test_watch__reads_signed_commits_whatever_log_shows(
    repo: GitRepo,
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    mocker: MockerFixture,
) -> None:
    key = tmp_path / 'key'
    base = repo.commit('base')
    try:
        subprocess.run(
            ['ssh-keygen', '-q', '-t', 'ed25519', '-N', '', '-f', str(key)],
            check=True,
            capture_output=True,
        )
        signed = repo.git(
            '-c',
            'gpg.format=ssh',
            '-c',
            f'user.signingkey={key}',
            'commit-tree',
            repo.git('hash-object', '-t', 'tree', os.devnull),
            '-p',
            base,
            '-S',
            '-m',
            'signed',
        )
    except (OSError, subprocess.CalledProcessError) as error:
        pytest.skip(f'cannot sign a commit with an SSH key here: {error}')
    repo.move(MAIN, signed)
    for name, value in {
        'GIT_CONFIG_COUNT': '1',
        'GIT_CONFIG_KEY_0': 'log.showSignature',
        'GIT_CONFIG_VALUE_0': 'true',
    }.items():
        monkeypatch.setenv(name, value)
    run_git = mocker.spy(_git, 'run_git')
    source = _watch(repo, git.GitState(cursor=base))

    async with contextlib.aclosing(source):
        await anext(source)
        update = await anext(source)

    assert _summarize(update.events) == [signed]
    assert isinstance(update.events[0], git.CommitLanded)
    assert update.events[0].subject == 'signed'
    assert any(
        'log' in call.args and '--no-show-signature' in call.args
        for call in run_git.call_args_list
    )
