"""What ``botwatch show`` prints: the config and the state file, as JSON or as
a table."""

import json
import pydantic
from . import _config
from . import _defaults
from . import _duration
from . import _pubsub_config
from . import _quiet
from . import _state
from . import slack
from datetime import timedelta
from pathlib import Path


def _describe_position(
    source: _config.SourceConfig,
    state: _config.SourceState | None,
) -> str:
    """Where a source is up to, with how many threads it has recorded if it
    discovers them, or else where its next run starts it."""
    start = source.start_state
    start_text = start.describe() if start is not None else 'from now'
    threads = (
        len(state.threads)
        if isinstance(source, _config.SlackSourceConfig)
        and source.discover_threads
        and isinstance(state, slack.SlackState)
        else None
    )
    noun = 'thread' if threads == 1 else 'threads'
    recorded = f', {threads} {noun} recorded' if threads is not None else ''
    return (
        state.describe() + recorded
        if state is not None
        else f'starts {start_text} on its next run'
    )


class ShownSource(pydantic.BaseModel):
    key: _config.SourceKey

    config: _config.SourceConfig
    """Its settings as it runs, with its type's defaults applied."""

    state: _config.SourceState | None
    """``None`` when it has no saved state."""

    active: _quiet.Activity | None
    """When it was last active, and last reported quiet; ``None`` until a run
    has saved it."""


class Shown(pydantic.BaseModel):
    """What ``show --json`` prints."""

    quiet_timeout: _duration.Duration

    linger: _duration.Duration

    ack: _config.Ack

    defaults: _defaults.Defaults

    doorbell: _pubsub_config.DoorbellConfig | None
    """The ``doorbell`` key, as configured."""

    ring: _pubsub_config.PubSubRingConfig | None
    """The ring source, the doorbell, from either the ``doorbell`` key or an
    entry in ``sources``."""

    sources: tuple[ShownSource, ...]

    unconfigured_state: tuple[_config.SourceKey, ...]
    """Keys in the state file that are no longer configured."""

    buffered: int
    """How many events the state file holds printed and not yet
    acknowledged."""

    oldest_buffered: _state.Buffered | None
    """The oldest of them, if any."""


def _describe_pace(
    source: (
        _config.SlackSourceConfig
        | _config.GitHubSourceConfig
        | _config.FileSourceConfig
        | _config.GitSourceConfig
        | _config.GcpIamSourceConfig
        | _config.CommandSourceConfig
    ),
) -> str:
    """How often ``source`` polls, such as ``every 30s, 10s while active``,
    and for how long it reports edits, such as ``, edits within 15m``."""
    interval = _duration.format_duration(source.poll_interval)
    active = (
        source.active_poll_interval
        if isinstance(source, _config.SlackSourceConfig)
        and source.active_window > timedelta(0)
        else source.poll_interval
    )
    edit_window = (
        source.edit_window
        if isinstance(source, _config.SlackSourceConfig)
        else timedelta(0)
    )
    pace = (
        f'every {interval}, {_duration.format_duration(active)} while active'
        if active < source.poll_interval
        else f'every {interval}'
    )
    edits = (
        f', edits within {_duration.format_duration(edit_window)}'
        if edit_window > timedelta(0)
        else ''
    )
    return pace + edits


def _describe_reads(source: _config.SourceConfig) -> str:
    """How ``source`` reads, such as ``every 30s, 10s while active``; for
    Pub/Sub, ``pulled`` and the topic it's created on, such as ``, on
    projects/app/topics/alerts``; or for a command stream, ``streamed``."""
    reads: str
    if isinstance(source, _config.PubSubSourceConfig):
        reads = 'pulled' + (f', on {source.topic}' if source.topic is not None else '')
    elif isinstance(source, _config.CommandSourceConfig) and source.mode == 'stream':
        reads = 'streamed'
    else:
        reads = _describe_pace(source)
    return reads


def _describe_settings(source: _config.SourceConfig) -> str:
    """How ``source`` reads, as :func:`_describe_reads` has it; for how long
    it reports edits, such as
    ``, edits within 15m``; whether it discovers threads; how long it holds
    what it finds, such as ``, delay 60s``; and after how long it's reported
    quiet."""
    reads = _describe_reads(source)
    discovers = (
        ', discovers threads'
        if isinstance(source, _config.SlackSourceConfig) and source.discover_threads
        else ''
    )
    delay = (
        f', delay {_duration.format_duration(source.delay)}'
        if isinstance(source, _config.DELAYED_SOURCE_CONFIGS)
        and source.delay > timedelta(0)
        else ''
    )
    quiet = (
        f', reported quiet after {_duration.format_duration(source.quiet_after)}'
        if source.quiet_after is not None
        else ''
    )
    return reads + discovers + delay + quiet


def _describe_activity(active: _quiet.Activity | None) -> str:
    """Since when a source has been quiet, and when it was last reported, such
    as ``, quiet since 2026-08-01 16:00:00 UTC``."""
    quiet = (
        f', quiet since {active.at:%Y-%m-%d %H:%M:%S} UTC' if active is not None else ''
    )
    reported = (
        f', last reported {active.reported:%Y-%m-%d %H:%M:%S} UTC'
        if active is not None and active.reported is not None
        else ''
    )
    return quiet + reported


def print_table(shown: Shown, state_path: Path | None) -> None:
    quiet_timeout = _duration.format_duration(shown.quiet_timeout)
    linger = _duration.format_duration(shown.linger)
    print(f'quiet_timeout {quiet_timeout}, linger {linger}, ack {shown.ack}')
    for kind, defaults in shown.defaults:
        written = defaults.model_dump(mode='json', exclude_unset=True)
        if written:
            print(f'defaults for {kind}: {json.dumps(written)}')
    if shown.ring is not None:
        topic = f' on {shown.ring.topic}' if shown.ring.topic is not None else ''
        safety_net = _duration.format_duration(shown.ring.safety_net)
        print(
            f'doorbell {shown.ring.subscription}{topic}, safety net {safety_net}',
        )
    width = max((len(source.key) for source in shown.sources), default=0)
    for source in shown.sources:
        settings = _describe_settings(source.config)
        position = (
            f'  {_describe_position(source.config, source.state)}'
            + _describe_activity(source.active)
            if state_path is not None
            else ''
        )
        print(f'  {source.key:<{width}}  {settings}{position}')
    if not shown.sources:
        print('  no sources')
    if state_path is not None:
        print(_describe_buffer(shown.buffered, shown.oldest_buffered))
    if shown.unconfigured_state:
        print(f'In {state_path} but no longer configured, dropped on the next run:')
        for key in shown.unconfigured_state:
            print(f'  {key}')


def _describe_buffer(count: int, oldest: _state.Buffered | None) -> str:
    """How many events await acknowledgement, and which is the oldest."""
    noun = 'event' if count == 1 else 'events'
    return (
        f'{count} {noun} awaiting acknowledgement, the oldest seq {oldest.seq}:'
        f' {oldest.event.type} from {oldest.source}'
        f' at {oldest.event.time:%Y-%m-%d %H:%M:%S} UTC'
        if oldest is not None
        else 'no events awaiting acknowledgement'
    )
