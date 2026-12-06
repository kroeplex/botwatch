"""Real git repositories, made with the git CLI, for tests."""

import os
import subprocess
from dataclasses import dataclass
from pathlib import Path
from typing import Self

MAIN = 'refs/heads/main'

AUTHOR = 'Ada Lovelace'

EMAIL = 'ada@example.com'

_ENVIRONMENT = {
    # Leaves out the machine's own settings, such as commit signing.
    'GIT_CONFIG_GLOBAL': os.devnull,
    'GIT_CONFIG_NOSYSTEM': '1',
    'GIT_AUTHOR_NAME': AUTHOR,
    'GIT_AUTHOR_EMAIL': EMAIL,
    'GIT_COMMITTER_NAME': 'Charles Babbage',
    'GIT_COMMITTER_EMAIL': 'charles@example.com',
}


_EMPTY_TREE = '4b825dc642cb6eb9a060e54bf8d69288fbee4904'
"""The SHA-1 of the empty tree, which every repository has without writing
it."""


@dataclass(frozen=True)
class GitRepo:
    """A repository whose commits all have the empty tree, made with
    ``commit-tree`` and ``update-ref``, so that no working tree is needed."""

    path: Path

    @classmethod
    def create(cls, path: Path) -> Self:
        repo = cls(path)
        path.mkdir(parents=True, exist_ok=True)
        repo.git('init', '--quiet', '--initial-branch=main', '--ref-format=files')
        return repo

    def git(self, *arguments: str) -> str:
        """Runs git in the repository, returning its stdout."""
        return subprocess.run(
            ['git', '-C', str(self.path), *arguments],
            check=True,
            capture_output=True,
            text=True,
            env={**os.environ, **_ENVIRONMENT},
        ).stdout.strip()

    def find(self, ref: str = MAIN) -> str | None:
        """The commit ``ref`` is at, if it exists."""
        found = subprocess.run(
            ['git', '-C', str(self.path), 'rev-parse', '--verify', '--quiet', ref],
            capture_output=True,
            text=True,
            check=False,
        )
        return found.stdout.strip() if found.returncode == 0 else None

    def commit(
        self,
        subject: str,
        *,
        parents: list[str] | None = None,
        ref: str | None = MAIN,
        time: int | None = None,
    ) -> str:
        """A new commit, after ``parents``, or else after ``ref``'s commit if
        it has one, which moves ``ref`` to it, if given. ``time`` is its
        committer time, as a Unix time."""
        found = self.find(ref) if ref is not None and parents is None else None
        after = parents if parents is not None else [found] if found else []
        sha = self._commit_tree(subject, after, time)
        if ref is not None:
            self.move(ref, sha)
        return sha

    def commit_many(self, count: int, *, ref: str = MAIN) -> list[str]:
        """``count`` commits in a row on ``ref``, oldest first, in one
        ``fast-import``."""
        found = self.find(ref)
        commands: list[str] = []
        for number in range(count):
            subject = f'commit {number}'
            commands += [
                f'commit {ref}',
                f'author {AUTHOR} <{EMAIL}> {1785600000 + number} +0000',
                f'committer {AUTHOR} <{EMAIL}> {1785600000 + number} +0000',
                f'data {len(subject)}',
                subject,
            ]
            if number == 0 and found is not None:
                commands.append(f'from {found}')
            commands.append('')
        subprocess.run(
            ['git', '-C', str(self.path), 'fast-import', '--quiet'],
            input='\n'.join(commands) + '\n',
            check=True,
            capture_output=True,
            text=True,
            env={**os.environ, **_ENVIRONMENT},
        )
        return self.git('rev-list', '--reverse', f'--max-count={count}', ref).split()

    def _commit_tree(self, subject: str, parents: list[str], time: int | None) -> str:
        dated = {'GIT_COMMITTER_DATE': f'{time} +0000'} if time is not None else {}
        return subprocess.run(
            [
                'git',
                '-C',
                str(self.path),
                'commit-tree',
                _EMPTY_TREE,
                *(argument for parent in parents for argument in ('-p', parent)),
                '-m',
                subject,
            ],
            check=True,
            capture_output=True,
            text=True,
            env={**os.environ, **_ENVIRONMENT, **dated},
        ).stdout.strip()

    def move(self, ref: str, sha: str) -> None:
        """Moves ``ref`` to ``sha``, as a reset or a forced push does."""
        self.git('update-ref', ref, sha)

    def write_ref(self, ref: str, sha: str) -> None:
        """Moves ``ref`` to ``sha`` without running git, by writing its loose
        ref file atomically, so it costs nothing however loaded the machine."""
        path = self.path / '.git' / ref
        path.parent.mkdir(parents=True, exist_ok=True)
        written = path.with_name(f'{path.name}.new')
        written.write_text(f'{sha}\n')
        os.replace(written, path)

    def delete(self, ref: str) -> None:
        self.git('update-ref', '-d', ref)
