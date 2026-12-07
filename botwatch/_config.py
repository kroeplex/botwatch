"""The config: the sources to watch, and the run's two clocks."""

import json
import os
import pydantic
import re
import yaml
from . import _doorbell
from . import _exclude
from . import _include
from . import _source
from . import _utils
from . import file
from . import git
from . import github
from . import pubsub
from . import slack
from collections.abc import Collection
from collections.abc import Mapping
from collections.abc import Sequence
from dataclasses import dataclass
from datetime import timedelta
from pathlib import Path
from typing import Annotated
from typing import Literal
from typing import NewType
from typing import Self
from typing import assert_never

SourceKey = NewType('SourceKey', str)
"""A source's identity across runs, derived from what it watches, such as
``slack:C0123456789`` or ``slack:C0123456789/1785600000.000200``."""

_SLACK_THREAD_KEY = re.compile(
    r'slack:(?P<conversation>[A-Z0-9]+)/(?P<ts>\d{10}\.\d{6})'
)


def parse_thread_key(key: SourceKey) -> tuple[str, slack.SlackTs] | None:
    """The conversation and ``thread_ts`` a Slack thread source's key names, or
    ``None`` for any other key."""
    match = _SLACK_THREAD_KEY.fullmatch(key)
    return (match['conversation'], match['ts']) if match is not None else None


_DURATION_PATTERN = re.compile(r'(\d+(?:\.\d+)?)(ms|s|m|h|d)')

_DURATION_UNITS = {
    'ms': timedelta(milliseconds=1),
    's': timedelta(seconds=1),
    'm': timedelta(minutes=1),
    'h': timedelta(hours=1),
    'd': timedelta(days=1),
}


def _parse_duration(value: object) -> timedelta:
    """Parses text such as ``'500ms'``, ``'5s'``, ``'55m'``, ``'1h'`` or
    ``'3d'``. A timedelta passes through."""
    if isinstance(value, timedelta):
        duration = value
    elif isinstance(value, str) and (match := _DURATION_PATTERN.fullmatch(value)):
        try:
            duration = float(match[1]) * _DURATION_UNITS[match[2]]
        except OverflowError as error:
            raise ValueError(f'duration too long: {value}') from error
    else:
        raise ValueError(f'not a duration such as 5s or 55m: {value!r}')
    if duration % timedelta(milliseconds=1):
        raise ValueError(f'not a whole number of milliseconds: {value}')
    return duration


def format_duration(duration: timedelta) -> str:
    """Writes a duration in the largest unit up to hours that keeps it whole,
    so it reads back unchanged, even by a botwatch that doesn't read days."""
    milliseconds = duration // timedelta(milliseconds=1)
    unit, size = next(
        (unit, size)
        for unit, size in [('h', 3_600_000), ('m', 60_000), ('s', 1000), ('ms', 1)]
        if milliseconds % size == 0
    )
    return f'{milliseconds // size}{unit}' if milliseconds else '0s'


type Duration = Annotated[
    timedelta,
    pydantic.BeforeValidator(_parse_duration),
    pydantic.PlainSerializer(format_duration, when_used='json'),
]
"""A timedelta, written in a config as ``500ms``, ``5s``, ``55m``, ``1h`` or
``3d``."""


_MAX_QUIET_AFTER = timedelta(days=36_500)
"""The longest ``quiet_after``, so that adding it to a time can't overflow."""


def _normalize_path(path: str) -> str:
    """An absolute path, normalized without resolving symlinks."""
    if not os.path.isabs(path):
        raise ValueError(f'not an absolute path: {path}')
    return os.path.normpath(path)


type LocalPath = Annotated[str, pydantic.AfterValidator(_normalize_path)]
"""A local path, absolute and normalized, without resolving symlinks, such as
``/home/me/log.jsonl``."""


type SourceState = Annotated[
    slack.SlackState
    | github.GitHubState
    | file.FileState
    | git.GitState
    | pubsub.PubSubState,
    pydantic.Field(discriminator='type'),
]
"""Any source's state."""


type SourceEvent = (
    slack.MessagePosted
    | slack.MessageEdited
    | slack.ThreadActive
    | github.CommentPosted
    | github.ReviewSubmitted
    | github.HeadChanged
    | github.StateChanged
    | github.ChecksConcluded
    | file.RecordAppended
    | file.Rewound
    | git.CommitLanded
    | git.RefForced
    | git.CommitsSkipped
    | pubsub.MessageReceived
)
"""Every event a source can emit."""


type Ack = Literal['explicit', 'exit']
"""What acknowledges a run's output: the caller, naming the last event it
handled as it starts its next run (``explicit``), or the run's own normal end
(``exit``)."""


@dataclass(frozen=True)
class Clients:
    """One API client per source type, shared by every source of that type, the
    Pub/Sub engine, if the config has a Pub/Sub source, and the doorbell, if
    it has one."""

    slack: slack.SlackClient

    github: github.GitHubClient

    doorbell: _doorbell.PubSubDoorbell | None = None

    pubsub: pubsub.PubSubEngine | None = None


type TopicName = Annotated[
    str,
    pydantic.StringConstraints(pattern=r'^projects/[^/]+/topics/[^/]+$'),
]
"""A Pub/Sub topic's full name, such as
``projects/app-project/topics/slack-doorbells``."""

type SubscriptionName = Annotated[
    str,
    pydantic.StringConstraints(pattern=r'^projects/[^/]+/subscriptions/[^/]+$'),
]
"""A Pub/Sub subscription's full name, such as
``projects/my-project/subscriptions/botwatch-me``."""


def get_pubsub_key(subscription: str) -> SourceKey:
    """The key of the Pub/Sub source on ``subscription``."""
    return SourceKey(f'pubsub:{subscription}')


class PubSubDoorbellConfig(pydantic.BaseModel):
    """Where a doorbell hears its rings."""

    model_config = pydantic.ConfigDict(extra='forbid', frozen=True)

    topic: TopicName
    """The topic the publisher rings, such as
    ``projects/app-project/topics/slack-doorbells``."""

    subscription: SubscriptionName
    """The caller's own subscription to it, created if missing, such as
    ``projects/my-project/subscriptions/botwatch-me``."""


class DoorbellConfig(pydantic.BaseModel):
    """A doorbell, which wakes a Slack source as soon as its conversation
    changes."""

    model_config = pydantic.ConfigDict(extra='forbid', frozen=True)

    poll_interval: Duration = pydantic.Field(
        default=timedelta(minutes=5),
        gt=timedelta(0),
    )
    """The safety net while the doorbell is up."""

    pubsub: PubSubDoorbellConfig


class SlackSourceConfig(pydantic.BaseModel):
    """Watches a Slack conversation's top level, or with ``thread_ts`` one
    thread."""

    model_config = pydantic.ConfigDict(extra='forbid', frozen=True)

    type: Literal['slack']

    conversation: slack.ConversationId

    thread_ts: slack.SlackTs | None = None
    """The thread's parent ``ts``, to watch that thread."""

    poll_interval: Duration = pydantic.Field(
        default=slack.DEFAULT_POLL_INTERVAL,
        gt=timedelta(0),
    )
    """How often to poll while the conversation is quiet."""

    active_poll_interval: Duration = pydantic.Field(
        default=slack.DEFAULT_ACTIVE_POLL_INTERVAL,
        gt=timedelta(0),
    )
    """How often to poll while the conversation is active, if more often."""

    active_window: Duration = pydantic.Field(
        default=slack.DEFAULT_ACTIVE_WINDOW,
        ge=timedelta(0),
    )
    """How long a conversation stays active after a message."""

    edit_window: Duration = pydantic.Field(
        default=slack.DEFAULT_EDIT_WINDOW,
        ge=timedelta(0),
    )
    """How long after a message's posting an edit to it is reported; ``0s``
    reports none."""

    exclude: tuple[slack.ExcludeRule, ...] = ()
    """Messages to skip, posted or edited: those matching any of these rules,
    such as the caller's own posts. Skipped messages still advance the
    source."""

    start_after: slack.SlackTs | None = None
    """Where the source starts while it has no saved state: after this ``ts``,
    such as that of the newest message the caller has read there, not of its
    own reply. Without it, the source starts from the run that first watches
    it."""

    discover_threads: bool = False
    """For a top level: also announce a reply in any of the conversation's
    threads that no source watches, as ``slack.thread_active``."""

    quiet_after: Duration | None = pydantic.Field(
        default=None,
        gt=timedelta(0),
        le=_MAX_QUIET_AFTER,
    )
    """How long it can go without events before it's reported as
    ``botwatch.source_quiet``, and again after each further ``quiet_after``
    since its last report; ``None`` never reports it."""

    @pydantic.model_validator(mode='after')
    def _check_discovery_is_top_level(self) -> Self:
        if self.discover_threads and self.thread_ts is not None:
            raise ValueError("only a conversation's top level discovers threads")
        return self

    @property
    def key(self) -> SourceKey:
        thread = f'/{self.thread_ts}' if self.thread_ts is not None else ''
        return SourceKey(f'slack:{self.conversation}{thread}')

    @property
    def start_state(self) -> slack.SlackState | None:
        """The state it starts from while it has no saved state, if not now."""
        return (
            slack.SlackState(after=self.start_after)
            if self.start_after is not None
            else None
        )

    def watch(
        self,
        clients: Clients,
        *,
        state: SourceState | None,
        watched_threads: Collection[slack.SlackTs] = (),
        seeds: Mapping[slack.SlackTs, slack.SlackTs] | None = None,
    ) -> _source.Source[slack.SlackState, slack.SlackEvent]:
        """Its source, from ``state``, or else its start state; a state of
        another type, which its key rules out, counts as none. A top level that
        discovers threads skips ``watched_threads``, those with sources of
        their own, and starts from the records in ``seeds``. Exclude rules
        never apply to its announcements."""
        return _exclude.exclude_events(
            slack.watch(
                clients.slack,
                self.conversation,
                state=(
                    state if isinstance(state, slack.SlackState) else self.start_state
                ),
                thread_ts=self.thread_ts,
                poll_interval=self.poll_interval,
                active_poll_interval=self.active_poll_interval,
                active_window=self.active_window,
                edit_window=self.edit_window,
                doorbell=(
                    clients.doorbell.listen(
                        self.conversation,
                        self.thread_ts,
                        discovers_threads=self.discover_threads,
                    )
                    if clients.doorbell is not None
                    else None
                ),
                discovery=(
                    slack.ThreadDiscovery(
                        watched=frozenset(watched_threads),
                        seeds=seeds or {},
                    )
                    if self.discover_threads
                    else None
                ),
            ),
            lambda event: not isinstance(event, slack.ThreadActive)
            and any(rule.matches(event) for rule in self.exclude),
        )


class GitHubSourceConfig(pydantic.BaseModel):
    """Watches a pull request's conversation comments and reviews."""

    model_config = pydantic.ConfigDict(extra='forbid', frozen=True)

    type: Literal['github']

    repo: github.Repo

    pull: int = pydantic.Field(gt=0)
    """The pull request's number."""

    poll_interval: Duration = pydantic.Field(
        default=github.DEFAULT_POLL_INTERVAL,
        gt=timedelta(0),
    )

    exclude: tuple[github.ExcludeRule, ...] = ()
    """Comments and reviews to skip: those matching any of these rules, such as
    the caller's own. Skipped ones still advance the source."""

    quiet_after: Duration | None = pydantic.Field(
        default=None,
        gt=timedelta(0),
        le=_MAX_QUIET_AFTER,
    )
    """How long it can go without events before it's reported as
    ``botwatch.source_quiet``, and again after each further ``quiet_after``
    since its last report; ``None`` never reports it."""

    start_after: github.Time | None = None
    """Where the source starts while it has no saved state: from this time on,
    such as that of the newest event the caller has read there, not of its own
    comment. Events in that same second are reported again. Without it, the
    source starts from the run that first watches it."""

    @property
    def key(self) -> SourceKey:
        return SourceKey(f'github:{self.repo}#{self.pull}')

    @property
    def start_state(self) -> github.GitHubState | None:
        """The state it starts from while it has no saved state, if not now:
        from the start of ``start_after``'s second, since GitHub's times are
        whole seconds."""
        return (
            github.GitHubState(after=self.start_after.replace(microsecond=0))
            if self.start_after is not None
            else None
        )

    def watch(
        self,
        clients: Clients,
        *,
        state: SourceState | None,
    ) -> _source.Source[github.GitHubState, github.GitHubEvent]:
        """Its source, from ``state``, or else its start state; a state of
        another type, which its key rules out, counts as none."""
        return _exclude.exclude_events(
            github.watch(
                clients.github,
                self.repo,
                self.pull,
                state=(
                    state if isinstance(state, github.GitHubState) else self.start_state
                ),
                poll_interval=self.poll_interval,
            ),
            lambda event: any(rule.matches(event) for rule in self.exclude),
        )


class FileSourceConfig(pydantic.BaseModel):
    """Watches the records appended to a JSON-lines file."""

    model_config = pydantic.ConfigDict(extra='forbid', frozen=True)

    type: Literal['file']

    path: LocalPath

    include: tuple[file.IncludeRule, ...] = ()
    """The records to report: those matching any of these rules, or every
    record without any. A rule maps field paths to regular expressions, each
    matched in full against the value as JSON text, a string as it is."""

    fields: tuple[file.FieldPath, ...] | None = None
    """The field paths to keep in each record reported, each nested as it was;
    ``None`` keeps the whole record."""

    max_line: int = pydantic.Field(default=file.DEFAULT_MAX_LINE, gt=0)
    """The longest line read, in bytes; longer ones are skipped with a
    warning."""

    poll_interval: Duration = pydantic.Field(
        default=file.DEFAULT_POLL_INTERVAL,
        gt=timedelta(0),
    )

    delay: Duration = pydantic.Field(default=timedelta(0), ge=timedelta(0))
    """How long after it finds a record it reports, with those found
    meanwhile; ``0s`` reports each poll's at once."""

    quiet_after: Duration | None = pydantic.Field(
        default=None,
        gt=timedelta(0),
        le=_MAX_QUIET_AFTER,
    )
    """How long it can go without events before it's reported as
    ``botwatch.source_quiet``, and again after each further ``quiet_after``
    since its last report; ``None`` never reports it."""

    start_after: int | None = pydantic.Field(default=None, ge=0)
    """Where the source starts while it has no saved state: at this byte
    offset, or at the next line if it's inside one. Without it, the source
    starts at the end of the file as the run that first watches it finds it."""

    @property
    def key(self) -> SourceKey:
        return SourceKey(f'file:{self.path}')

    @property
    def start_state(self) -> file.FileState | None:
        """The state it starts from while it has no saved state, if not the end
        of the file."""
        return (
            file.FileState(offset=self.start_after)
            if self.start_after is not None
            else None
        )

    def watch(
        self,
        clients: Clients,  # pylint: disable=unused-argument
        *,
        state: SourceState | None,
    ) -> _source.Source[file.FileState, file.FileEvent]:
        """Its source, from ``state``, or else its start state; a state of
        another type, which its key rules out, counts as none."""
        return file.watch(
            self.path,
            state=state if isinstance(state, file.FileState) else self.start_state,
            include=self.include,
            fields=self.fields,
            max_line=self.max_line,
            poll_interval=self.poll_interval,
            delay=self.delay,
        )


class GitSourceConfig(pydantic.BaseModel):
    """Watches the commits that land on a ref of a local repository."""

    model_config = pydantic.ConfigDict(extra='forbid', frozen=True)

    type: Literal['git']

    repo: LocalPath
    """The repository's working tree or git directory."""

    ref: git.Ref
    """The ref's full name, such as ``refs/heads/main``."""

    poll_interval: Duration = pydantic.Field(
        default=git.DEFAULT_POLL_INTERVAL,
        gt=timedelta(0),
    )

    delay: Duration = pydantic.Field(default=timedelta(0), ge=timedelta(0))
    """How long after it finds a commit it reports, with those landed
    meanwhile; ``0s`` reports each poll's at once."""

    quiet_after: Duration | None = pydantic.Field(
        default=None,
        gt=timedelta(0),
        le=_MAX_QUIET_AFTER,
    )
    """How long it can go without events before it's reported as
    ``botwatch.source_quiet``, and again after each further ``quiet_after``
    since its last report; ``None`` never reports it."""

    start_after: git.Sha | None = None
    """Where the source starts while it has no saved state: after this commit,
    by its full SHA. Without it, the source starts at the ref's commit as the
    run that first watches it finds it."""

    @property
    def key(self) -> SourceKey:
        return SourceKey(f'git:{self.repo}#{self.ref}')

    @property
    def start_state(self) -> git.GitState | None:
        """The state it starts from while it has no saved state, if not the
        ref's current commit."""
        return (
            git.GitState(cursor=self.start_after)
            if self.start_after is not None
            else None
        )

    def watch(
        self,
        clients: Clients,  # pylint: disable=unused-argument
        *,
        state: SourceState | None,
    ) -> _source.Source[git.GitState, git.GitEvent]:
        """Its source, from ``state``, or else its start state; a state of
        another type, which its key rules out, counts as none."""
        return git.watch(
            self.repo,
            self.ref,
            state=state if isinstance(state, git.GitState) else self.start_state,
            poll_interval=self.poll_interval,
            delay=self.delay,
        )


class PubSubSourceConfig(pydantic.BaseModel):
    """Watches the messages on a Pub/Sub subscription."""

    model_config = pydantic.ConfigDict(extra='forbid', frozen=True)

    type: Literal['pubsub']

    subscription: SubscriptionName
    """The caller's own subscription, such as
    ``projects/my-project/subscriptions/alerts``."""

    topic: TopicName | None = None
    """The topic to create the subscription on if it's missing, which it must
    then be attached to; without it, a missing subscription fails the
    source."""

    include: tuple[_include.IncludeRule, ...] = ()
    """The messages to report: those whose view, ``{"attributes": …, "data":
    …}``, matches any of these rules, or every message without any. One
    whose payload can't be reported is reported whatever they say."""

    fields: tuple[_include.FieldPath, ...] | None = None
    """The field paths of the view to keep in each message reported, each
    nested as it was; ``None`` keeps the whole view."""

    max_message: int = pydantic.Field(default=pubsub.DEFAULT_MAX_MESSAGE, gt=0)
    """The largest payload decoded, in bytes; a larger one is reported with
    an ``error`` instead."""

    delay: Duration = pydantic.Field(default=timedelta(0), ge=timedelta(0))
    """How long after it pulls a message it reports, with those pulled
    meanwhile; ``0s`` reports each pull's at once."""

    quiet_after: Duration | None = pydantic.Field(
        default=None,
        gt=timedelta(0),
        le=_MAX_QUIET_AFTER,
    )
    """How long it can go without events before it's reported as
    ``botwatch.source_quiet``, and again after each further ``quiet_after``
    since its last report; ``None`` never reports it."""

    start_after: github.Time | None = None
    """When the source starts while it has no saved state, such as before
    now: it reports the messages published from then on that the
    subscription still holds. Without it, the source starts from the run
    that first watches it."""

    @property
    def key(self) -> SourceKey:
        return get_pubsub_key(self.subscription)

    @property
    def start_state(self) -> pubsub.PubSubState | None:
        """The state it starts from while it has no saved state, if not
        now."""
        return (
            pubsub.PubSubState(started=self.start_after)
            if self.start_after is not None
            else None
        )

    def watch(
        self,
        clients: Clients,
        *,
        state: SourceState | None,
    ) -> _source.Source[pubsub.PubSubState, pubsub.PubSubEvent]:
        """Its source, from ``state``, or else its start state; a state of
        another type, which its key rules out, counts as none. Raises
        :class:`ValueError` without a Pub/Sub engine in ``clients``."""
        if clients.pubsub is None:
            raise ValueError('a Pub/Sub source needs a Pub/Sub engine')
        return pubsub.watch(
            clients.pubsub,
            self.subscription,
            state=(
                state if isinstance(state, pubsub.PubSubState) else self.start_state
            ),
            topic=self.topic,
            include=self.include,
            fields=self.fields,
            max_message=self.max_message,
            delay=self.delay,
        )


type SourceConfig = Annotated[
    SlackSourceConfig
    | GitHubSourceConfig
    | FileSourceConfig
    | GitSourceConfig
    | PubSubSourceConfig,
    pydantic.Field(discriminator='type'),
]


class PollDefaults(pydantic.BaseModel):
    """Settings for every source of one type."""

    model_config = pydantic.ConfigDict(extra='forbid', frozen=True)

    poll_interval: Duration | None = pydantic.Field(default=None, gt=timedelta(0))
    """The poll interval of each source that doesn't set its own."""


class TypeDefaults[RuleT: pydantic.BaseModel](PollDefaults):
    """Settings for every source of a type with exclude rules."""

    exclude: tuple[RuleT, ...] = ()
    """Rules every source applies ahead of its own, such as one skipping the
    caller's own posts."""


class SlackDefaults(TypeDefaults[slack.ExcludeRule]):
    """Settings for every Slack source."""

    active_poll_interval: Duration | None = pydantic.Field(
        default=None,
        gt=timedelta(0),
    )
    """The active poll interval of each source that doesn't set its own."""

    active_window: Duration | None = pydantic.Field(default=None, ge=timedelta(0))
    """The active window of each source that doesn't set its own."""

    edit_window: Duration | None = pydantic.Field(default=None, ge=timedelta(0))
    """The edit window of each source that doesn't set its own."""

    discover_threads: bool | None = None
    """Whether each top-level source that doesn't set its own discovers
    threads. Thread sources never do."""

    quiet_after: Duration | None = pydantic.Field(
        default=None,
        gt=timedelta(0),
        le=_MAX_QUIET_AFTER,
    )
    """The ``quiet_after`` of each thread source that doesn't set its own. Top
    levels never inherit it."""


class GitHubDefaults(TypeDefaults[github.ExcludeRule]):
    """Settings for every GitHub source."""

    quiet_after: Duration | None = pydantic.Field(
        default=None,
        gt=timedelta(0),
        le=_MAX_QUIET_AFTER,
    )
    """The ``quiet_after`` of each source that doesn't set its own."""


class LocalDefaults(PollDefaults):
    """Settings for every source of a local type, file or git. They have no
    defaults for which records to report: rules are OR'd, so a default would
    widen each source rather than narrow it."""

    delay: Duration | None = pydantic.Field(default=None, ge=timedelta(0))
    """The delay of each source that doesn't set its own."""

    quiet_after: Duration | None = pydantic.Field(
        default=None,
        gt=timedelta(0),
        le=_MAX_QUIET_AFTER,
    )
    """The ``quiet_after`` of each source that doesn't set its own."""


class PubSubDefaults(pydantic.BaseModel):
    """Settings for every Pub/Sub source. Like file sources', they have no
    defaults for which messages to report."""

    model_config = pydantic.ConfigDict(extra='forbid', frozen=True)

    delay: Duration | None = pydantic.Field(default=None, ge=timedelta(0))
    """The delay of each source that doesn't set its own."""

    max_message: int | None = pydantic.Field(default=None, gt=0)
    """The largest payload decoded by each source that doesn't set its
    own."""

    quiet_after: Duration | None = pydantic.Field(
        default=None,
        gt=timedelta(0),
        le=_MAX_QUIET_AFTER,
    )
    """The ``quiet_after`` of each source that doesn't set its own."""


type AnyDefaults = SlackDefaults | GitHubDefaults | LocalDefaults | PubSubDefaults
"""One type's defaults."""


class Defaults(pydantic.BaseModel):
    """Settings for every source of each type."""

    model_config = pydantic.ConfigDict(extra='forbid', frozen=True)

    slack: SlackDefaults = SlackDefaults()

    github: GitHubDefaults = GitHubDefaults()

    file: LocalDefaults = LocalDefaults()

    git: LocalDefaults = LocalDefaults()

    pubsub: PubSubDefaults = PubSubDefaults()


class Config(pydantic.BaseModel):
    """What one run watches, and how long it waits."""

    model_config = pydantic.ConfigDict(extra='forbid', frozen=True)

    quiet_timeout: Duration = pydantic.Field(
        default=timedelta(minutes=20),
        gt=timedelta(0),
    )
    """How long a run waits for its first event."""

    linger: Duration = pydantic.Field(
        default=timedelta(seconds=5),
        ge=timedelta(0),
    )
    """How much longer a run collects events after its first."""

    ack: Ack = 'explicit'
    """What acknowledges a run's output. Until it's acknowledged, every run
    prints it again."""

    defaults: Defaults = Defaults()

    doorbell: DoorbellConfig | None = None
    """Wakes Slack sources as soon as their conversations change, if set."""

    sources: tuple[SourceConfig, ...] = ()

    @pydantic.field_validator('sources')
    @classmethod
    def _check_unique_keys(
        cls,
        sources: Sequence[SourceConfig],
    ) -> Sequence[SourceConfig]:
        keys = [source.key for source in sources]
        duplicates = sorted({key for key in keys if keys.count(key) > 1})
        if duplicates:
            listed = ', '.join(duplicates)
            raise ValueError(f'sources watched twice: {listed}')
        return sources

    @pydantic.model_validator(mode='after')
    def _check_doorbell_is_apart(self) -> Self:
        """A doorbell and a source sharing a subscription would split its
        messages."""
        if (
            self.doorbell is not None
            and self.find(get_pubsub_key(self.doorbell.pubsub.subscription)) is not None
        ):
            raise ValueError(
                f'{self.doorbell.pubsub.subscription} is both the doorbell and'
                ' a source: each needs a subscription of its own',
            )
        return self

    def resolve(self, source: SourceConfig) -> SourceConfig:
        """``source``, as configured, as it runs: with its type's defaults
        applied, their exclude rules, for a type that has them, ahead of its
        own and each of their other settings unless it sets its own. Slack's
        ``discover_threads`` applies to top levels only, and its
        ``quiet_after`` to threads only."""
        defaults: AnyDefaults
        match source:
            case SlackSourceConfig() if source.thread_ts is not None:
                defaults = self.defaults.slack.model_copy(
                    update={'discover_threads': None},
                )
            case SlackSourceConfig():
                defaults = self.defaults.slack.model_copy(
                    update={'quiet_after': None},
                )
            case GitHubSourceConfig():
                defaults = self.defaults.github
            case FileSourceConfig():
                defaults = self.defaults.file
            case GitSourceConfig():
                defaults = self.defaults.git
            case PubSubSourceConfig():
                defaults = self.defaults.pubsub
            case _:
                assert_never(source)
        inherited = {
            name: value
            for name, value in defaults
            if name != 'exclude'
            and value is not None
            and name not in source.model_fields_set
        }
        excluded = (
            {'exclude': (*defaults.exclude, *source.exclude)}
            if isinstance(defaults, TypeDefaults)
            and isinstance(source, SlackSourceConfig | GitHubSourceConfig)
            else {}
        )
        return source.model_copy(update={**inherited, **excluded})

    def list_threads(self, conversation: str) -> frozenset[slack.SlackTs]:
        """The ``thread_ts`` of each thread source on ``conversation``."""
        return frozenset(
            source.thread_ts
            for source in self.sources
            if isinstance(source, SlackSourceConfig)
            and source.conversation == conversation
            and source.thread_ts is not None
        )

    def with_defaults(self, defaults: Defaults) -> Self:
        return self.model_copy(update={'defaults': defaults})

    def find(self, key: SourceKey) -> SourceConfig | None:
        return next((source for source in self.sources if source.key == key), None)

    def with_source(self, source: SourceConfig) -> Self:
        """This config with ``source`` added, or replacing the one with its key
        in place."""
        sources = [
            source if existing.key == source.key else existing
            for existing in self.sources
        ]
        if self.find(source.key) is None:
            sources.append(source)
        return self.model_copy(update={'sources': tuple(sources)})

    def without(self, keys: Collection[SourceKey]) -> Self:
        """This config without the sources whose keys are in ``keys``."""
        return self.model_copy(
            update={
                'sources': tuple(
                    source for source in self.sources if source.key not in keys
                ),
            },
        )

    def to_text(self, *, is_json: bool = False) -> str:
        """The config as YAML, or JSON, with just the settings that were
        given."""
        document = self.model_dump(mode='json', exclude_unset=True)
        return (
            json.dumps(document, indent=2) + '\n'
            if is_json
            else yaml.safe_dump(document, sort_keys=False)
        )

    @classmethod
    def load(cls, path: Path) -> Self:
        """Reads a config file: JSON when ``path`` ends in ``.json``, as
        :meth:`save` writes it, and YAML otherwise."""
        text = path.read_text(encoding='utf-8')
        return (
            cls.model_validate_json(text)
            if path.suffix == '.json'
            else cls.model_validate(yaml.safe_load(text))
        )

    def save(self, path: Path) -> None:
        """Writes the config atomically, as JSON when ``path`` ends in ``.json``
        and as YAML otherwise."""
        _utils.files.write_atomically(
            path, self.to_text(is_json=path.suffix == '.json')
        )
