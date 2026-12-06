"""Running git, asynchronously, in a local repository."""

import asyncio
import contextlib
import os
from collections.abc import Collection
from dataclasses import dataclass

_ENVIRONMENT = {
    # Reading never takes the index lock, so a watcher can't hold up a commit.
    'GIT_OPTIONAL_LOCKS': '0',
    'GIT_TERMINAL_PROMPT': '0',
    'LC_ALL': 'C',
}


_DROPPED = frozenset(
    {'GIT_DIR', 'GIT_WORK_TREE', 'GIT_COMMON_DIR', 'GIT_NAMESPACE'},
)
"""Variables that would point git somewhere other than ``repo``."""


def _build_environment(repo: str) -> dict[str, str]:
    """The environment git runs in: the caller's, without anything that
    points git elsewhere, and kept from searching above ``repo``, so that a
    directory inside another repository isn't taken for one."""
    return {
        **{name: value for name, value in os.environ.items() if name not in _DROPPED},
        **_ENVIRONMENT,
        'GIT_CEILING_DIRECTORIES': os.path.dirname(repo),
    }


class GitError(Exception):
    """git failed, such as on a path that isn't a repository, or one it
    refuses as another user's."""


@dataclass(frozen=True)
class Completed:
    """What a git command that finished printed, and its exit status."""

    status: int

    out: str
    """Its stdout, decoded as UTF-8 with replacement."""


async def run_git(
    repo: str,
    *arguments: str,
    statuses: Collection[int] = (0,),
) -> Completed:
    """Runs ``git -C <repo> --no-pager <arguments>``. Raises
    :class:`GitError`, with git's message, unless it exits with one of
    ``statuses``. Cancelled, it kills and reaps the process."""
    process = await asyncio.create_subprocess_exec(
        'git',
        '-C',
        repo,
        '--no-pager',
        *arguments,
        stdin=asyncio.subprocess.DEVNULL,
        stdout=asyncio.subprocess.PIPE,
        stderr=asyncio.subprocess.PIPE,
        env=_build_environment(repo),
    )
    try:
        out, err = await process.communicate()
    finally:
        if process.returncode is None:
            with contextlib.suppress(ProcessLookupError):
                process.kill()
            await process.wait()
    status = await process.wait()  # already exited, so at once
    if status not in statuses:
        message = err.decode('utf-8', 'replace').strip() or f'exit status {status}'
        raise GitError(f'git {arguments[0]} in {repo}: {message}')
    return Completed(status=status, out=out.decode('utf-8', 'replace'))


async def resolve_full_name(repo: str, name: str) -> str:
    """The full name of the ref ``name`` stands for, such as
    ``refs/heads/main`` for ``main``. A full name is kept as it is, even if
    it doesn't exist yet."""
    full_name = (
        name
        if name.startswith('refs/')
        else (
            await run_git(repo, 'rev-parse', '--symbolic-full-name', name)
        ).out.strip()
    )
    if not full_name.startswith('refs/'):
        raise GitError(f'{name} is not a ref in {repo}')
    return full_name
