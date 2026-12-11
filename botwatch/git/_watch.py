"""The git source: the commits that land on a ref of a local repository."""

import asyncio
import pydantic
import re
from .. import _delay
from .. import _source
from . import _git
from dataclasses import dataclass
from datetime import datetime
from datetime import timedelta
from datetime import timezone
from typing import Annotated
from typing import Literal

DEFAULT_POLL_INTERVAL = timedelta(seconds=5)

MAX_COMMITS = 100
"""The most commits one report carries: the newest, after a
``git.commits_skipped`` for the rest."""

type Sha = Annotated[
    str,
    pydantic.StringConstraints(pattern=r'^[0-9a-f]{40}(?:[0-9a-f]{24})?$'),
]
"""A commit's full SHA, SHA-1 or SHA-256."""

_REF_PATTERN = re.compile(r'refs/[^\s~^:?*\[\\]+')


def _check_ref(ref: str) -> str:
    if (
        not _REF_PATTERN.fullmatch(ref)
        or '..' in ref
        or '@{' in ref
        or '//' in ref
        or ref.endswith(('/', '.', '.lock'))
    ):
        raise ValueError(f'not a full ref name such as refs/heads/main: {ref!r}')
    return ref


type Ref = Annotated[str, pydantic.AfterValidator(_check_ref)]
"""A ref's full name, such as ``refs/heads/main`` or ``refs/tags/v1``."""


class GitState(pydantic.BaseModel):
    """How far a git source has got: the commit it last reported."""

    model_config = pydantic.ConfigDict(extra='forbid', frozen=True)

    type: Literal['git'] = 'git'

    cursor: Sha | None = None
    """The commit last reported, or that the source started from; ``None``
    until the ref is first seen."""

    moves: int = pydantic.Field(default=0, ge=0)
    """How many forced moves and skips the source has reported, which numbers
    each, so that no ``id`` repeats."""

    held_since: _delay.Time | None = pydantic.Field(
        default=None,
        exclude_if=lambda held_since: held_since is None,
    )
    """When the source first found the commits it's holding back, under its
    ``delay``; ``None`` while it holds none."""

    def describe(self) -> str:
        """Where the source is up to, for people."""
        position = (
            f'at {self.cursor[:12]}'
            if self.cursor is not None
            else 'waiting for the ref'
        )
        held = (
            f', holding since {self.held_since:%Y-%m-%d %H:%M:%S} UTC'
            if self.held_since is not None
            else ''
        )
        return position + held


class CommitLanded(_source.Event):
    """A commit landed on the ref. Its ``id`` is its SHA, and its ``time`` is
    when it was committed."""

    type: Literal['git.commit_landed'] = 'git.commit_landed'

    sha: Sha

    subject: str
    """The first line of its message."""

    author: str
    """The author's name."""

    email: str
    """The author's email."""


class RefForced(_source.Event):
    """The ref moved to a commit whose history doesn't hold the one last
    reported, such as after a rebase or a reset. The new commits follow. Its
    ``id`` is ``ref_forced:<moves>``, and its ``time`` is when the source found
    it."""

    type: Literal['git.ref_forced'] = 'git.ref_forced'

    before: Sha
    """The commit last reported, which may no longer exist."""

    after: Sha


class CommitsSkipped(_source.Event):
    """More commits landed than one report carries, and only the newest are
    reported, after this. Its ``id`` is ``commits_skipped:<moves>``, and its
    ``time`` is when the source found them."""

    type: Literal['git.commits_skipped'] = 'git.commits_skipped'

    count: int
    """How many commits were left out."""

    before: Sha
    """The commit last reported."""

    after: Sha
    """The commit the ref is at."""


type GitEvent = CommitLanded | RefForced | CommitsSkipped

_FORMAT = '%H%n%an%n%ae%n%ct%n%s'
"""Each commit's SHA, author's name and email, committer time and subject, a
line each: none of them can hold a newline."""


async def _resolve(repo: str, revision: str) -> str | None:
    """The commit ``revision`` names, peeling a tag, or ``None`` if there's
    none."""
    completed = await _git.run_git(
        repo,
        'rev-parse',
        '--verify',
        '--quiet',
        f'{revision}^{{commit}}',
        statuses=(0, 1),
    )
    return completed.out.strip() if completed.status == 0 else None


async def _is_ancestor(repo: str, ancestor: str, commit: str) -> bool:
    completed = await _git.run_git(
        repo,
        'merge-base',
        '--is-ancestor',
        ancestor,
        commit,
        statuses=(0, 1),
    )
    return completed.status == 0


def _parse_commit(entry: str) -> CommitLanded:
    sha, author, email, committed, subject = entry.split('\n', 4)
    return CommitLanded(
        id=sha,
        time=datetime.fromtimestamp(int(committed), timezone.utc),
        sha=sha,
        subject=subject,
        author=author,
        email=email,
    )


@dataclass(frozen=True)
class _Range:
    """The commits new since the cursor."""

    is_forced: bool
    """Whether the cursor isn't in the new commit's history, or no longer
    exists."""

    commits: list[CommitLanded]
    """The newest :data:`MAX_COMMITS`, oldest first, after their parents."""

    skipped: int
    """How many older ones were left out."""


async def _list_range(repo: str, cursor: str, new: str) -> _Range:
    """The commits in ``new``'s history and not in ``cursor``'s, or all of
    them when ``cursor`` no longer exists."""
    is_found = await _resolve(repo, cursor) is not None
    is_forced = not is_found or not await _is_ancestor(repo, cursor, new)
    revisions = [f'{cursor}..{new}'] if is_found else [new]
    # Limited before reversed, so the newest one more than the cap, oldest
    # first.
    log = await _git.run_git(
        repo,
        'log',
        '--reverse',
        '--topo-order',
        # A user's log.showSignature would add lines that break the format.
        '--no-show-signature',
        '-z',
        f'--max-count={MAX_COMMITS + 1}',
        f'--format={_FORMAT}',
        *revisions,
        '--',
    )
    commits = [_parse_commit(entry) for entry in log.out.split('\0') if entry]
    total = (
        int(
            (
                await _git.run_git(repo, 'rev-list', '--count', *revisions, '--')
            ).out.strip(),
        )
        if len(commits) > MAX_COMMITS
        else len(commits)
    )
    return _Range(
        is_forced=is_forced,
        commits=commits[-MAX_COMMITS:],
        skipped=total - min(total, MAX_COMMITS),
    )


async def _report(
    repo: str,
    state: GitState,
    new: str | None,
    now: datetime,
) -> _source.Update[GitState, GitEvent]:
    """The update that reports the commits from ``state``'s cursor to
    ``new``, or, with none, a checkpoint without ``held_since``."""
    update: _source.Update[GitState, GitEvent]
    if state.cursor is None or new is None or new == state.cursor:
        update = _source.Update(
            events=(),
            state=state.model_copy(update={'held_since': None}),
        )
    else:
        found = await _list_range(repo, state.cursor, new)
        moves = state.moves
        events: list[GitEvent] = []
        if found.is_forced:
            moves += 1
            events.append(
                RefForced(
                    id=f'ref_forced:{moves}',
                    time=now,
                    before=state.cursor,
                    after=new,
                ),
            )
        if found.skipped:
            moves += 1
            events.append(
                CommitsSkipped(
                    id=f'commits_skipped:{moves}',
                    time=now,
                    count=found.skipped,
                    before=state.cursor,
                    after=new,
                ),
            )
        update = _source.Update(
            events=(*events, *found.commits),
            state=GitState(cursor=new, moves=moves),
        )
    return update


async def watch(
    repo: str,
    ref: str,
    *,
    state: GitState | None,
    poll_interval: timedelta = DEFAULT_POLL_INTERVAL,
    delay: timedelta = timedelta(0),
    once: bool = False,
) -> _source.Source[GitState, GitEvent]:
    """Watches the commits that land on ``ref``, a full name such as
    ``refs/heads/main``, in the local repository ``repo``, forever, or with
    ``once``, for one poll.

    Starts from ``state``, or when it's ``None`` from the ref's current commit,
    or from the first commit it sees there, reporting nothing. It first yields
    that state as a checkpoint, then polls every ``poll_interval``, and
    reports each commit new since the last one reported, oldest first, after
    their parents, and at most :data:`MAX_COMMITS` at a time. A ref that moved
    to a commit whose history doesn't hold the last one reported is reported
    as forced first. A ref that's missing reports nothing until it's back.

    With a ``delay``, it holds the commits it finds, and reports them
    ``delay`` after it found the first, from where it last reported to where
    the ref is then. The checkpoint that starts holding saves
    ``held_since``, so that the deadline outlives the run.

    With ``once``, it makes its opening poll, yields an update if the poll
    found anything, and returns.

    Raises :class:`GitError` for a ``repo`` that's missing or isn't a
    repository, or that git refuses.
    """
    current = state if state is not None else GitState(cursor=await _resolve(repo, ref))
    yield _source.Update(events=(), state=current)

    wait = 0.0
    is_polling = True
    while is_polling:
        await asyncio.sleep(wait)
        new = await _resolve(repo, ref)
        now = _delay.get_now()
        update: _source.Update[GitState, GitEvent] | None
        if current.cursor is None:
            update = (
                _source.Update(
                    events=(),
                    state=current.model_copy(update={'cursor': new}),
                )
                if new is not None
                else None
            )
        elif current.held_since is not None:
            update = (
                await _report(repo, current, new, now)
                if _delay.is_due(current.held_since, delay, now)
                else None
            )
        elif new is not None and new != current.cursor:
            update = (
                _source.Update(
                    events=(),
                    state=current.model_copy(update={'held_since': now}),
                )
                if delay
                else await _report(repo, current, new, now)
            )
        else:
            update = None
        if update is not None:
            yield update
            current = update.state
        wait = _delay.find_wait(
            current.held_since,
            delay,
            poll_interval,
            _delay.get_now(),
        )
        is_polling = not once
