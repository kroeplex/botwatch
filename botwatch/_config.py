"""The config: the sources to watch, and the run's two clocks."""

import json
import os
import pydantic
import re
import yaml
from . import _defaults
from . import _duration
from . import _exclude
from . import _include
from . import _source
from . import _utils
from . import file
from . import gcp_iam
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
    | pubsub.PubSubState
    | gcp_iam.IamState,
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
    | gcp_iam.BindingAdded
    | gcp_iam.BindingRemoved
)
"""Every event a source can emit."""


type Ack = Literal['explicit', 'exit']
"""What acknowledges a run's output: the caller, naming the last event it
handled as it starts its next run (``explicit``), or the run's own normal end
(``exit``)."""


@dataclass(frozen=True)
class Clients:
    """One API client per source type, shared by every source of that type, the
    Pub/Sub engine, if the config has a Pub/Sub source or a ring source, and
    the ring source, the doorbell, on that engine, if it has one."""

    slack: slack.SlackClient

    github: github.GitHubClient

    doorbell: pubsub.RingSource | None = None

    pubsub: pubsub.PubSubEngine | None = None

    gcp_iam: gcp_iam.IamClient | None = None
    """The IAM client, if the config has a ``gcp_iam`` source."""

    def __post_init__(self) -> None:
        if self.doorbell is not None and self.doorbell.engine is not self.pubsub:
            raise ValueError('the doorbell rings through the Pub/Sub engine')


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


_DEFAULT_SAFETY_NET = timedelta(minutes=5)


class PubSubRingConfig(pydantic.BaseModel):
    """A Pub/Sub subscription whose messages ring other sources rather than
    being reported: with ``rings: slack``, each is a Slack doorbell, which
    rings the Slack sources it names. It configures the Pub/Sub engine rather
    than being a source in the select, so it has no key, state or activity,
    and ``defaults.pubsub`` doesn't apply to it."""

    model_config = pydantic.ConfigDict(extra='forbid', frozen=True)

    type: Literal['pubsub']

    subscription: SubscriptionName
    """The caller's own subscription, such as
    ``projects/my-project/subscriptions/botwatch-me``."""

    topic: TopicName | None = None
    """The topic the publisher rings, to create the subscription on if it's
    missing, which it must then be attached to, such as
    ``projects/app-project/topics/slack-doorbells``; without it, a missing
    subscription leaves the doorbell down for the run."""

    rings: Literal['slack']
    """What its messages ring: Slack sources, as Slack doorbells."""

    safety_net: _duration.Duration = pydantic.Field(
        default=_DEFAULT_SAFETY_NET,
        gt=timedelta(0),
    )
    """How often a rung source polls while the ring source is up."""

    def create(self, engine: pubsub.PubSubEngine) -> pubsub.RingSource:
        """Its ring source, on ``engine``."""
        return pubsub.RingSource(
            engine,
            self.subscription,
            topic=self.topic,
            poll_interval=self.safety_net,
        )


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

    poll_interval: _duration.Duration = pydantic.Field(
        default=_DEFAULT_SAFETY_NET,
        gt=timedelta(0),
    )
    """The safety net while the doorbell is up."""

    pubsub: PubSubDoorbellConfig

    def to_ring(self) -> PubSubRingConfig:
        """The ring source it stands for."""
        return PubSubRingConfig(
            type='pubsub',
            subscription=self.pubsub.subscription,
            topic=self.pubsub.topic,
            rings='slack',
            safety_net=self.poll_interval,
        )


class SlackSourceConfig(pydantic.BaseModel):
    """Watches a Slack conversation's top level, or with ``thread_ts`` one
    thread."""

    model_config = pydantic.ConfigDict(extra='forbid', frozen=True)

    type: Literal['slack']

    conversation: slack.ConversationId

    thread_ts: slack.SlackTs | None = None
    """The thread's parent ``ts``, to watch that thread."""

    poll_interval: _duration.Duration = pydantic.Field(
        default=slack.DEFAULT_POLL_INTERVAL,
        gt=timedelta(0),
    )
    """How often to poll while the conversation is quiet."""

    active_poll_interval: _duration.Duration = pydantic.Field(
        default=slack.DEFAULT_ACTIVE_POLL_INTERVAL,
        gt=timedelta(0),
    )
    """How often to poll while the conversation is active, if more often."""

    active_window: _duration.Duration = pydantic.Field(
        default=slack.DEFAULT_ACTIVE_WINDOW,
        ge=timedelta(0),
    )
    """How long a conversation stays active after a message."""

    edit_window: _duration.Duration = pydantic.Field(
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

    quiet_after: _duration.Duration | None = pydantic.Field(
        default=None,
        gt=timedelta(0),
        le=_duration.MAX_QUIET_AFTER,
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
        once: bool = False,
    ) -> _source.Source[slack.SlackState, slack.SlackEvent]:
        """Its source, from ``state``, or else its start state; a state of
        another type, which its key rules out, counts as none. A top level that
        discovers threads skips ``watched_threads``, those with sources of
        their own, and starts from the records in ``seeds``. Exclude rules
        never apply to its announcements. With ``once``, it makes one
        poll."""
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
                once=once,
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

    poll_interval: _duration.Duration = pydantic.Field(
        default=github.DEFAULT_POLL_INTERVAL,
        gt=timedelta(0),
    )

    exclude: tuple[github.ExcludeRule, ...] = ()
    """Comments and reviews to skip: those matching any of these rules, such as
    the caller's own. Skipped ones still advance the source."""

    quiet_after: _duration.Duration | None = pydantic.Field(
        default=None,
        gt=timedelta(0),
        le=_duration.MAX_QUIET_AFTER,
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
        once: bool = False,
    ) -> _source.Source[github.GitHubState, github.GitHubEvent]:
        """Its source, from ``state``, or else its start state; a state of
        another type, which its key rules out, counts as none. With ``once``,
        it makes one poll."""
        return _exclude.exclude_events(
            github.watch(
                clients.github,
                self.repo,
                self.pull,
                state=(
                    state if isinstance(state, github.GitHubState) else self.start_state
                ),
                poll_interval=self.poll_interval,
                once=once,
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

    poll_interval: _duration.Duration = pydantic.Field(
        default=file.DEFAULT_POLL_INTERVAL,
        gt=timedelta(0),
    )

    delay: _duration.Duration = pydantic.Field(default=timedelta(0), ge=timedelta(0))
    """How long after it finds a record it reports, with those found
    meanwhile; ``0s`` reports each poll's at once."""

    quiet_after: _duration.Duration | None = pydantic.Field(
        default=None,
        gt=timedelta(0),
        le=_duration.MAX_QUIET_AFTER,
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
        once: bool = False,
    ) -> _source.Source[file.FileState, file.FileEvent]:
        """Its source, from ``state``, or else its start state; a state of
        another type, which its key rules out, counts as none. With ``once``,
        it makes one poll."""
        return file.watch(
            self.path,
            state=state if isinstance(state, file.FileState) else self.start_state,
            include=self.include,
            fields=self.fields,
            max_line=self.max_line,
            poll_interval=self.poll_interval,
            delay=self.delay,
            once=once,
        )


class GitSourceConfig(pydantic.BaseModel):
    """Watches the commits that land on a ref of a local repository."""

    model_config = pydantic.ConfigDict(extra='forbid', frozen=True)

    type: Literal['git']

    repo: LocalPath
    """The repository's working tree or git directory."""

    ref: git.Ref
    """The ref's full name, such as ``refs/heads/main``."""

    poll_interval: _duration.Duration = pydantic.Field(
        default=git.DEFAULT_POLL_INTERVAL,
        gt=timedelta(0),
    )

    delay: _duration.Duration = pydantic.Field(default=timedelta(0), ge=timedelta(0))
    """How long after it finds a commit it reports, with those landed
    meanwhile; ``0s`` reports each poll's at once."""

    quiet_after: _duration.Duration | None = pydantic.Field(
        default=None,
        gt=timedelta(0),
        le=_duration.MAX_QUIET_AFTER,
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
        once: bool = False,
    ) -> _source.Source[git.GitState, git.GitEvent]:
        """Its source, from ``state``, or else its start state; a state of
        another type, which its key rules out, counts as none. With ``once``,
        it makes one poll."""
        return git.watch(
            self.repo,
            self.ref,
            state=state if isinstance(state, git.GitState) else self.start_state,
            poll_interval=self.poll_interval,
            delay=self.delay,
            once=once,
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

    delay: _duration.Duration = pydantic.Field(default=timedelta(0), ge=timedelta(0))
    """How long after it pulls a message it reports, with those pulled
    meanwhile; ``0s`` reports each pull's at once."""

    quiet_after: _duration.Duration | None = pydantic.Field(
        default=None,
        gt=timedelta(0),
        le=_duration.MAX_QUIET_AFTER,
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
        once: bool = False,
    ) -> _source.Source[pubsub.PubSubState, pubsub.PubSubEvent]:
        """Its source, from ``state``, or else its start state; a state of
        another type, which its key rules out, counts as none. With ``once``,
        it makes one look, and never creates its subscription. Raises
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
            once=once,
        )


class GcpIamSourceConfig(pydantic.BaseModel):
    """Watches the bindings in a Google Cloud resource's IAM policy."""

    model_config = pydantic.ConfigDict(extra='forbid', frozen=True)

    type: Literal['gcp_iam']

    resource: gcp_iam.Resource
    """``projects/<project-id>`` or ``buckets/<bucket>``."""

    member: gcp_iam.Member | None = None
    """The one principal whose bindings to watch, as the policy writes it,
    such as ``user:alice@example.com``; ``None`` watches every binding."""

    poll_interval: _duration.Duration = pydantic.Field(
        default=gcp_iam.DEFAULT_POLL_INTERVAL,
        gt=timedelta(0),
    )

    quiet_after: _duration.Duration | None = pydantic.Field(
        default=None,
        gt=timedelta(0),
        le=_duration.MAX_QUIET_AFTER,
    )
    """How long it can go without events before it's reported as
    ``botwatch.source_quiet``, and again after each further ``quiet_after``
    since its last report; ``None`` never reports it."""

    start_after: tuple[gcp_iam.Binding, ...] | None = None
    """The bindings the caller already knows of, which the source starts from
    while it has no saved state, so that its first poll reports the rest;
    ``[]`` reports every binding present then. Without it, the source starts
    from the policy as the run that first watches it finds it."""

    @property
    def key(self) -> SourceKey:
        member = f'#{self.member}' if self.member is not None else ''
        return SourceKey(f'gcp_iam:{self.resource}{member}')

    @property
    def start_state(self) -> gcp_iam.IamState | None:
        """The state it starts from while it has no saved state, if not the
        policy as it finds it: the ``start_after`` bindings, or with a
        ``member`` only that principal's."""
        return (
            gcp_iam.IamState(
                bindings=gcp_iam.select_bindings(self.start_after, self.member),
            )
            if self.start_after is not None
            else None
        )

    def watch(
        self,
        clients: Clients,
        *,
        state: SourceState | None,
        once: bool = False,
    ) -> _source.Source[gcp_iam.IamState, gcp_iam.IamEvent]:
        """Its source, from ``state``, or else its start state; a state of
        another type, which its key rules out, counts as none. With ``once``,
        it makes one call. Raises :class:`ValueError` without an IAM client in
        ``clients``."""
        if clients.gcp_iam is None:
            raise ValueError('a gcp_iam source needs an IAM client')
        return gcp_iam.watch(
            clients.gcp_iam,
            self.resource,
            state=state if isinstance(state, gcp_iam.IamState) else self.start_state,
            member=self.member,
            poll_interval=self.poll_interval,
            once=once,
        )


DELAYED_SOURCE_CONFIGS = (FileSourceConfig, GitSourceConfig, PubSubSourceConfig)
"""The source types that take a ``delay``."""


type SourceConfig = Annotated[
    SlackSourceConfig
    | GitHubSourceConfig
    | FileSourceConfig
    | GitSourceConfig
    | PubSubSourceConfig
    | GcpIamSourceConfig,
    pydantic.Field(discriminator='type'),
]
"""A source in the select."""


def _tag_entry(entry: object) -> str | None:
    """The kind of an entry in a config's ``sources``: its ``type``, or
    ``ring`` for a Pub/Sub one that rings, or sets ``safety_net``, which only
    a ring source takes."""
    kind, is_ring = (
        (entry.get('type'), 'rings' in entry or 'safety_net' in entry)
        if isinstance(entry, dict)
        else (getattr(entry, 'type', None), isinstance(entry, PubSubRingConfig))
    )
    return (
        'ring' if kind == 'pubsub' and is_ring else None if kind is None else str(kind)
    )


type SourceEntry = Annotated[
    Annotated[SlackSourceConfig, pydantic.Tag('slack')]
    | Annotated[GitHubSourceConfig, pydantic.Tag('github')]
    | Annotated[FileSourceConfig, pydantic.Tag('file')]
    | Annotated[GitSourceConfig, pydantic.Tag('git')]
    | Annotated[PubSubSourceConfig, pydantic.Tag('pubsub')]
    | Annotated[GcpIamSourceConfig, pydantic.Tag('gcp_iam')]
    | Annotated[PubSubRingConfig, pydantic.Tag('ring')],
    pydantic.Discriminator(_tag_entry),
]
"""An entry in a config's ``sources``: a source, or the ring source."""


class Config(pydantic.BaseModel):
    """What one run watches, and how long it waits."""

    model_config = pydantic.ConfigDict(extra='forbid', frozen=True)

    quiet_timeout: _duration.Duration = pydantic.Field(
        default=timedelta(minutes=20),
        gt=timedelta(0),
    )
    """How long a run waits for its first event."""

    linger: _duration.Duration = pydantic.Field(
        default=timedelta(seconds=5),
        ge=timedelta(0),
    )
    """How much longer a run collects events after its first."""

    ack: Ack = 'explicit'
    """What acknowledges a run's output. Until it's acknowledged, every run
    prints it again."""

    defaults: _defaults.Defaults = _defaults.Defaults()

    doorbell: DoorbellConfig | None = None
    """Wakes Slack sources as soon as their conversations change, if set:
    shorthand for a ring source in ``sources``."""

    sources: tuple[SourceEntry, ...] = ()
    """The sources in the select, and the ring source, if there is one."""

    @pydantic.field_validator('sources')
    @classmethod
    def _check_unique_keys(
        cls,
        sources: Sequence[SourceEntry],
    ) -> Sequence[SourceEntry]:
        keys = [
            source.key for source in sources if not isinstance(source, PubSubRingConfig)
        ]
        duplicates = sorted({key for key in keys if keys.count(key) > 1})
        if duplicates:
            listed = ', '.join(duplicates)
            raise ValueError(f'sources watched twice: {listed}')
        return sources

    @pydantic.model_validator(mode='after')
    def _check_ring(self) -> Self:
        """A Slack source takes one doorbell, so a config has at most one
        ring source, counting the ``doorbell`` key. A ring source and a
        source sharing a subscription would split its messages."""
        rings = [
            *(entry for entry in self.sources if isinstance(entry, PubSubRingConfig)),
            *([self.doorbell.to_ring()] if self.doorbell is not None else []),
        ]
        if len(rings) > 1:
            raise ValueError(
                'more than one ring source, counting the doorbell key: a config'
                ' has at most one',
            )
        if rings and self.find(get_pubsub_key(rings[0].subscription)) is not None:
            raise ValueError(
                f'{rings[0].subscription} is both the doorbell and a source:'
                ' each needs a subscription of its own',
            )
        return self

    @property
    def watched(self) -> tuple[SourceConfig, ...]:
        """The sources in the select: every entry in ``sources`` but the ring
        source."""
        return tuple(
            entry for entry in self.sources if not isinstance(entry, PubSubRingConfig)
        )

    @property
    def ring(self) -> PubSubRingConfig | None:
        """The ring source, the doorbell: the entry in ``sources`` that rings,
        or the one the ``doorbell`` key stands for, if either."""
        return next(
            (entry for entry in self.sources if isinstance(entry, PubSubRingConfig)),
            self.doorbell.to_ring() if self.doorbell is not None else None,
        )

    def resolve(self, source: SourceConfig) -> SourceConfig:
        """``source``, as configured, as it runs: with its type's defaults
        applied, their exclude rules, for a type that has them, ahead of its
        own and each of their other settings unless it sets its own. Slack's
        ``discover_threads`` applies to top levels only, and its
        ``quiet_after`` to threads only."""
        defaults: _defaults.AnyDefaults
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
            case GcpIamSourceConfig():
                defaults = self.defaults.gcp_iam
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
            if isinstance(defaults, _defaults.TypeDefaults)
            and isinstance(source, SlackSourceConfig | GitHubSourceConfig)
            else {}
        )
        return source.model_copy(update={**inherited, **excluded})

    def list_threads(self, conversation: str) -> frozenset[slack.SlackTs]:
        """The ``thread_ts`` of each thread source on ``conversation``."""
        return frozenset(
            source.thread_ts
            for source in self.watched
            if isinstance(source, SlackSourceConfig)
            and source.conversation == conversation
            and source.thread_ts is not None
        )

    def with_defaults(self, defaults: _defaults.Defaults) -> Self:
        return self.model_copy(update={'defaults': defaults})

    def find(self, key: SourceKey) -> SourceConfig | None:
        return next((source for source in self.watched if source.key == key), None)

    def with_source(self, source: SourceConfig) -> Self:
        """This config with ``source`` added, or replacing the one with its key
        in place."""
        sources = [
            (
                source
                if not isinstance(existing, PubSubRingConfig)
                and existing.key == source.key
                else existing
            )
            for existing in self.sources
        ]
        if self.find(source.key) is None:
            sources.append(source)
        return self.model_copy(update={'sources': tuple(sources)})

    def without(self, keys: Collection[SourceKey]) -> Self:
        """This config without the sources whose keys are in ``keys``. The
        ring source stays."""
        return self.model_copy(
            update={
                'sources': tuple(
                    entry
                    for entry in self.sources
                    if isinstance(entry, PubSubRingConfig) or entry.key not in keys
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
