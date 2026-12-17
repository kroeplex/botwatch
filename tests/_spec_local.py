"""The run spec's sources besides Slack and GitHub, and the changes made
to them over time."""

import asyncio
import dataclasses
from . import _fake_iam
from . import _fake_pubsub
from ._command_helpers import SpecCommands
from ._file_helpers import append
from ._file_helpers import create_include
from ._git_repo import MAIN
from ._git_repo import GitRepo
from ._iam_helpers import create_fake_iam
from ._iam_helpers import list_iam_triples
from ._pubsub_helpers import SOURCE as PUBSUB_SOURCE
from ._pubsub_helpers import create_fake
from ._pubsub_helpers import encode
from botwatch import _config
from botwatch import _state
from botwatch import file
from botwatch import gcp_iam
from botwatch import git
from botwatch import pubsub
from botwatch.file import _watch as _file_watch
from datetime import datetime
from datetime import timedelta
from pathlib import Path


@dataclasses.dataclass(frozen=True)
class Local:
    """A JSON-lines file, a git repository and a Pub/Sub subscription, each
    with some history before the sources start, and the sources that watch
    them, each holding what it finds for a moment."""

    path: Path

    repo: GitRepo

    base: str
    """The commit ``main`` is at as the sources start."""

    steps: tuple[str, ...]
    """The commit ``main`` moves to at each step of :func:`commit_over_time`,
    made in advance."""

    parents: dict[str, list[str]]
    """Each commit that lands after ``base``, by SHA, with its parents."""

    file_source: _config.FileSourceConfig

    git_source: _config.GitSourceConfig

    fake_pubsub: _fake_pubsub.FakePubSub

    started: datetime
    """When the Pub/Sub source starts, by Pub/Sub's clock: after a backlog
    that it never reports."""

    pubsub_source: _config.PubSubSourceConfig

    fake_iam: _fake_iam.FakeIam

    iam_source: _config.GcpIamSourceConfig
    """Watches one member's bindings in a bucket's policy, which another
    member's are written to as well."""

    commands: SpecCommands
    """Command sources on files changed over time."""

    def is_caught_up(self, state: _state.StateFile) -> bool:
        """Whether the file, git, Pub/Sub, IAM and command sources in
        ``state`` have reported everything, holding nothing back, and the
        source's subscription has had every message acknowledged."""
        file_state = state.sources.get(self.file_source.key)
        git_state = state.sources.get(self.git_source.key)
        pubsub_state = state.sources.get(self.pubsub_source.key)
        iam_state = state.sources.get(self.iam_source.key)
        return (
            isinstance(iam_state, gcp_iam.IamState)
            and {binding.triple for binding in iam_state.bindings}
            == list_iam_triples(self.fake_iam)
        ) and (
            isinstance(file_state, file.FileState)
            and file_state.held_since is None
            and file_state.offset == self.path.stat().st_size
            and isinstance(git_state, git.GitState)
            and git_state.held_since is None
            and git_state.cursor == self.steps[-1]
            and isinstance(pubsub_state, pubsub.PubSubState)
            and pubsub_state.held_since is None
            and not self.fake_pubsub.count_unacknowledged()
            and self.commands.is_caught_up(state)
        )

    @classmethod
    def create(cls, directory: Path) -> 'Local':
        path = directory / 'log.jsonl'
        append(path, {'n': 0}, {'skip': 0})
        repo = GitRepo.create(directory / 'repo')
        repo.commit('before')
        base = repo.commit('base')
        parents: dict[str, list[str]] = {}
        steps: list[str] = []
        for number in range(1, 13):
            main = steps[-1] if steps else base
            if number == 5:  # a merge
                side = repo.commit('side', parents=[main], ref=None)
                beside = repo.commit('beside', parents=[main], ref=None)
                parents |= {side: [main], beside: [main]}
                merged = [beside, side]
            else:
                merged = [main]
            steps.append(repo.commit(f'step {number}', parents=merged, ref=None))
            parents[steps[-1]] = merged
        delay = timedelta(seconds=0.03)
        fake_pubsub = create_fake(skew=timedelta(minutes=5))
        started = fake_pubsub.now()
        fake_pubsub.publish_message(
            encode({'n': 0}),
            publish_time=started - timedelta(seconds=1),
        )
        return cls(
            path=path,
            repo=repo,
            base=base,
            steps=tuple(steps),
            parents=parents,
            file_source=_config.FileSourceConfig(
                type='file',
                path=str(path),
                include=create_include({'n': r'\d+'}),
                fields=('n',),
                poll_interval=timedelta(seconds=0.02),
                delay=delay,
            ),
            git_source=_config.GitSourceConfig(
                type='git',
                repo=str(repo.path),
                ref=MAIN,
                poll_interval=timedelta(seconds=0.05),
                delay=delay,
            ),
            fake_pubsub=fake_pubsub,
            started=started,
            pubsub_source=PUBSUB_SOURCE.model_copy(
                update={
                    'include': create_include({'data.n': r'\d+'}),
                    'fields': ('data.n',),
                    'delay': delay,
                },
            ),
            fake_iam=create_fake_iam(),
            iam_source=_config.GcpIamSourceConfig(
                type='gcp_iam',
                resource=_fake_iam.BUCKET,
                member=_fake_iam.MEMBER,
                poll_interval=timedelta(seconds=0.01),
            ),
            commands=SpecCommands.create(directory, delay),
        )


async def append_over_time(path: Path, count: int) -> list[str]:
    """Appends ``count`` records that a file source includes 20ms apart, each
    with one it doesn't, returning the ``id`` each included one takes."""
    ids: list[str] = []
    for number in range(1, count + 1):
        await asyncio.sleep(0.02)
        offset = append(path, {'n': number}, {'skip': number})[0]
        ids.append(f'0:{offset}')
    return ids


async def publish_over_time(fake: _fake_pubsub.FakePubSub, count: int) -> list[str]:
    """Publishes ``count`` messages that a Pub/Sub source includes 20ms apart,
    each with one it doesn't, and has Pub/Sub deliver again whatever is
    leased twice along the way, returning the ID of each included one."""
    ids: list[str] = []
    for number in range(1, count + 1):
        await asyncio.sleep(0.02)
        ids.append(fake.publish_message(encode({'n': number})))
        fake.publish_message(encode({'skip': number}))
        if number in (4, 9):
            fake.expire_leases()
    return ids


async def commit_over_time(local: Local) -> dict[str, list[str]]:
    """Moves ``main`` along :attr:`Local.steps` 20ms apart, as commits and a
    merge land on it, returning each commit's parents, by SHA."""
    for sha in local.steps:
        await asyncio.sleep(0.02)
        local.repo.write_ref(MAIN, sha)
    return local.parents
