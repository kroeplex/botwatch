"""The settings every source of a type falls back on."""

import pydantic
from . import _duration
from . import github
from . import slack
from datetime import timedelta


class PollDefaults(pydantic.BaseModel):
    """Settings for every source of one type."""

    model_config = pydantic.ConfigDict(extra='forbid', frozen=True)

    poll_interval: _duration.Duration | None = pydantic.Field(
        default=None,
        gt=timedelta(0),
    )
    """The poll interval of each source that doesn't set its own."""


class TypeDefaults[RuleT: pydantic.BaseModel](PollDefaults):
    """Settings for every source of a type with exclude rules."""

    exclude: tuple[RuleT, ...] = ()
    """Rules every source applies ahead of its own, such as one skipping the
    caller's own posts."""


class SlackDefaults(TypeDefaults[slack.ExcludeRule]):
    """Settings for every Slack source."""

    active_poll_interval: _duration.Duration | None = pydantic.Field(
        default=None,
        gt=timedelta(0),
    )
    """The active poll interval of each source that doesn't set its own."""

    active_window: _duration.Duration | None = pydantic.Field(
        default=None,
        ge=timedelta(0),
    )
    """The active window of each source that doesn't set its own."""

    edit_window: _duration.Duration | None = pydantic.Field(
        default=None,
        ge=timedelta(0),
    )
    """The edit window of each source that doesn't set its own."""

    discover_threads: bool | None = None
    """Whether each top-level source that doesn't set its own discovers
    threads. Thread sources never do."""

    quiet_after: _duration.Duration | None = pydantic.Field(
        default=None,
        gt=timedelta(0),
        le=_duration.MAX_QUIET_AFTER,
    )
    """The ``quiet_after`` of each thread source that doesn't set its own. Top
    levels never inherit it."""


class GitHubDefaults(TypeDefaults[github.ExcludeRule]):
    """Settings for every GitHub source."""

    quiet_after: _duration.Duration | None = pydantic.Field(
        default=None,
        gt=timedelta(0),
        le=_duration.MAX_QUIET_AFTER,
    )
    """The ``quiet_after`` of each source that doesn't set its own."""


class LocalDefaults(PollDefaults):
    """Settings for every source of a local type, file or git. They have no
    defaults for which records to report: rules are OR'd, so a default would
    widen each source rather than narrow it."""

    delay: _duration.Duration | None = pydantic.Field(default=None, ge=timedelta(0))
    """The delay of each source that doesn't set its own."""

    quiet_after: _duration.Duration | None = pydantic.Field(
        default=None,
        gt=timedelta(0),
        le=_duration.MAX_QUIET_AFTER,
    )
    """The ``quiet_after`` of each source that doesn't set its own."""


class PubSubDefaults(pydantic.BaseModel):
    """Settings for every Pub/Sub source. Like file sources', they have no
    defaults for which messages to report."""

    model_config = pydantic.ConfigDict(extra='forbid', frozen=True)

    delay: _duration.Duration | None = pydantic.Field(default=None, ge=timedelta(0))
    """The delay of each source that doesn't set its own."""

    max_message: int | None = pydantic.Field(default=None, gt=0)
    """The largest payload decoded by each source that doesn't set its
    own."""

    quiet_after: _duration.Duration | None = pydantic.Field(
        default=None,
        gt=timedelta(0),
        le=_duration.MAX_QUIET_AFTER,
    )
    """The ``quiet_after`` of each source that doesn't set its own."""


class GcpIamDefaults(PollDefaults):
    """Settings for every ``gcp_iam`` source."""

    quiet_after: _duration.Duration | None = pydantic.Field(
        default=None,
        gt=timedelta(0),
        le=_duration.MAX_QUIET_AFTER,
    )
    """The ``quiet_after`` of each source that doesn't set its own."""


class CommandDefaults(PollDefaults):
    """Settings for every command source. Like file sources', they have no
    defaults for which records to report."""

    timeout: _duration.Duration | None = pydantic.Field(
        default=None,
        gt=timedelta(0),
    )
    """The timeout of each poll source that doesn't set its own."""

    delay: _duration.Duration | None = pydantic.Field(default=None, ge=timedelta(0))
    """The delay of each source that doesn't set its own."""

    quiet_after: _duration.Duration | None = pydantic.Field(
        default=None,
        gt=timedelta(0),
        le=_duration.MAX_QUIET_AFTER,
    )
    """The ``quiet_after`` of each source that doesn't set its own."""


type AnyDefaults = (
    SlackDefaults
    | GitHubDefaults
    | LocalDefaults
    | PubSubDefaults
    | GcpIamDefaults
    | CommandDefaults
)
"""One type's defaults."""


class Defaults(pydantic.BaseModel):
    """Settings for every source of each type."""

    model_config = pydantic.ConfigDict(extra='forbid', frozen=True)

    slack: SlackDefaults = SlackDefaults()

    github: GitHubDefaults = GitHubDefaults()

    file: LocalDefaults = LocalDefaults()

    git: LocalDefaults = LocalDefaults()

    pubsub: PubSubDefaults = PubSubDefaults()

    gcp_iam: GcpIamDefaults = GcpIamDefaults()

    command: CommandDefaults = CommandDefaults()
