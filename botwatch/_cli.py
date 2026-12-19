"""The ``botwatch`` command."""

import argparse
import asyncio
import contextlib
import dataclasses
import fcntl
import io
import logging
import os
import pydantic
import re
import signal
import sys
import time
import yaml
from . import _args
from . import _config
from . import _defaults
from . import _gcp
from . import _peek
from . import _pubsub
from . import _run
from . import _show
from . import _state
from . import command
from . import gcp_iam
from . import git
from . import github
from . import pubsub
from . import slack
from collections.abc import Iterator
from collections.abc import Mapping
from collections.abc import Sequence
from datetime import timedelta
from pathlib import Path
from typing import NoReturn
from typing import TextIO

_TOKEN_VARIABLES = {'slack': 'SLACK_TOKEN', 'github': 'GITHUB_TOKEN'}
"""The environment variable holding the token of each source type that needs
one."""

_PULL_REQUEST_PATTERN = re.compile(
    r'(?:https://github\.com/)?(?P<repo>[\w.-]+/[\w.-]+)(?:#|/pull/)(?P<pull>\d+)'
    r'(?:[/?#].*)?',
)
"""A pull request, as ``OWNER/REPO#NUMBER`` or its URL."""

_SOURCE_CONFIG: pydantic.TypeAdapter[_config.SourceConfig] = pydantic.TypeAdapter(
    _config.SourceConfig,
)

_USAGE_ERROR = 2
"""The exit status for a bad command line, config or environment."""

_NOTHING = 1
"""``peek``'s exit status when every source finished its look and found
nothing."""

_BUSY = 3
"""``peek``'s exit status for a live or recent run."""

_INCOMPLETE = 4
"""``peek``'s exit status when a source failed or wasn't fully looked at."""

_PEEK_STATUSES = {
    'woken': 0,
    'nothing': _NOTHING,
    'incomplete': _INCOMPLETE,
    'stopped': _BUSY,
}

_logger = logging.getLogger(__name__)


def _fail(message: str) -> NoReturn:
    print(f'botwatch: {message}', file=sys.stderr)
    raise SystemExit(_USAGE_ERROR)


@contextlib.contextmanager
def _lock_config(path: Path) -> Iterator[None]:
    """Holds an exclusive lock on the config's directory, which leaves no file
    behind, so concurrent edits don't lose each other's changes."""
    try:
        descriptor = os.open(path.resolve().parent, os.O_RDONLY)
    except OSError as error:
        _fail(f'cannot lock the config {path}: {error}')
    try:
        fcntl.flock(descriptor, fcntl.LOCK_EX)
    except OSError as error:
        os.close(descriptor)
        _fail(f'cannot lock the config {path}: {error}')
    try:
        yield
    finally:
        os.close(descriptor)


def _load_config(path: Path) -> _config.Config:
    try:
        config = _config.Config.load(path)
    except (OSError, ValueError, yaml.YAMLError) as error:
        _fail(f'bad config {path}: {error}')
    return config


def _read_state(path: Path) -> _state.StateFile:
    try:
        state = _state.StateFile.load(path)
    except (OSError, ValueError, yaml.YAMLError) as error:
        _fail(f'bad state file {path}: {error}')
    return state


def _save_config(
    config: _config.Config,
    path: Path,
) -> None:
    """Saves an edited config, once it validates as it will be read back."""
    try:
        _config.Config.model_validate(
            config.model_dump(mode='json', exclude_unset=True),
        )
    except ValueError as error:
        _fail(f'not saving the config {path}, which would not load: {error}')
    try:
        config.save(path)
    except OSError as error:
        _fail(f'cannot save the config {path}: {error}')


@dataclasses.dataclass(frozen=True)
class _Credentials:
    """What the clients authorize their calls with: each source type's token,
    and for Google Cloud, a headers getter for each client that needs one."""

    tokens: Mapping[str, str]

    get_pubsub_headers: _gcp.GetHeaders | None = None
    """For the Pub/Sub engine, if the config needs one."""

    get_iam_headers: _gcp.GetHeaders | None = None
    """For the IAM client, if the config has a ``gcp_iam`` source."""


def _read_api_url(variable: str) -> str | None:
    """The base URL the environment variable ``variable`` gives an API in
    place of its own, a test setting, if it's set and not empty."""
    return os.environ.get(variable) or None


async def _open_clients(
    stack: contextlib.AsyncExitStack,
    credentials: _Credentials,
    *,
    commands_cwd: str | None,
) -> _config.Clients:
    """The clients, closed with ``stack``, with a Pub/Sub engine and an IAM
    client where ``credentials`` have headers for them, a process supervisor
    running commands in ``commands_cwd``, if given, and without a doorbell.
    Each calls its API at the base URL its ``BOTWATCH_*_API_URL`` variable
    gives, if set."""
    slack_client = await stack.enter_async_context(
        slack.SlackClient(
            credentials.tokens['slack'],
            base_url=_read_api_url('BOTWATCH_SLACK_API_URL'),
        ),
    )
    github_client = await stack.enter_async_context(
        github.GitHubClient(
            credentials.tokens['github'],
            base_url=_read_api_url('BOTWATCH_GITHUB_API_URL'),
        ),
    )
    pubsub_client = (
        await stack.enter_async_context(
            _pubsub.PubSubClient(
                credentials.get_pubsub_headers,
                base_url=_read_api_url('BOTWATCH_PUBSUB_API_URL'),
            ),
        )
        if credentials.get_pubsub_headers is not None
        else None
    )
    iam_client = (
        await stack.enter_async_context(
            gcp_iam.IamClient(
                credentials.get_iam_headers,
                resource_manager_url=_read_api_url(
                    'BOTWATCH_RESOURCE_MANAGER_API_URL',
                ),
                storage_url=_read_api_url('BOTWATCH_STORAGE_API_URL'),
            ),
        )
        if credentials.get_iam_headers is not None
        else None
    )
    return _config.Clients(
        slack=slack_client,
        github=github_client,
        pubsub=(
            pubsub.PubSubEngine(pubsub_client) if pubsub_client is not None else None
        ),
        gcp_iam=iam_client,
        commands=(
            command.Supervisor(cwd=commands_cwd) if commands_cwd is not None else None
        ),
    )


async def _watch(
    config: _config.Config,
    state: _state.StateFile,
    credentials: _Credentials,
    *,
    save: _run.Save | None,
    out: TextIO,
    commands_cwd: str | None = None,
) -> None:
    # SIGTERM, like SIGINT, cancels the run, so that its sources and doorbell
    # close. Everything it has written is already saved.
    loop = asyncio.get_running_loop()
    loop.add_signal_handler(signal.SIGTERM, _cancel, asyncio.current_task())
    try:
        async with contextlib.AsyncExitStack() as stack:
            clients = await _open_clients(
                stack,
                credentials,
                commands_cwd=commands_cwd,
            )
            engine = clients.pubsub
            await _run.run_once(
                config,
                state,
                clients=dataclasses.replace(
                    clients,
                    doorbell=(
                        config.ring.create(engine)
                        if config.ring is not None and engine is not None
                        else None
                    ),
                ),
                out=out,
                save=save,
            )
    finally:
        loop.remove_signal_handler(signal.SIGTERM)


async def _run_peek(
    config: _config.Config,
    state: _state.StateFile,
    credentials: _Credentials,
    *,
    timeout: timedelta,
    out: TextIO,
    commands_cwd: str | None = None,
) -> _peek.Outcome:
    # SIGTERM, from a newer run, stops the look, and only the look, so that
    # the Pub/Sub engine still hands back everything it leased.
    loop = asyncio.get_running_loop()
    stop = asyncio.Event()
    loop.add_signal_handler(signal.SIGTERM, stop.set)
    try:
        async with contextlib.AsyncExitStack() as stack:
            outcome = await _peek.peek_once(
                config,
                state,
                clients=await _open_clients(
                    stack,
                    credentials,
                    commands_cwd=commands_cwd,
                ),
                out=out,
                timeout=timeout,
                stop=stop,
            )
    finally:
        loop.remove_signal_handler(signal.SIGTERM)
        # Removing the loop's handler resets SIGTERM to its default.
        signal.signal(signal.SIGTERM, _exit_peek_on_sigterm)
    return outcome


def _cancel(task: asyncio.Task[None] | None) -> None:
    if task is not None:
        task.cancel()


def _has_sources(
    config: _config.Config,
    kind: type[
        _config.PubSubSourceConfig
        | _config.GcpIamSourceConfig
        | _config.CommandSourceConfig
    ],
) -> bool:
    """Whether the config has a source of ``kind``; the ring source isn't
    one."""
    return any(isinstance(source, kind) for source in config.watched)


def _find_commands_cwd(config: _config.Config, path: Path) -> str | None:
    """Where the commands of the config at ``path`` run unless they set their
    own directory, its file's, if it has a command source."""
    return (
        os.path.dirname(os.path.abspath(path))
        if _has_sources(config, _config.CommandSourceConfig)
        else None
    )


def _get_adc_headers_getter(scope: str, *, needed_by: str) -> _gcp.GetHeaders:
    """Tokens for ``scope`` from Application Default Credentials, which need
    the ``gcp`` extra, for what ``needed_by`` names."""
    try:
        # Imported here: only a config that reads Google Cloud needs the extra.
        from . import _adc  # pylint: disable=import-outside-toplevel
    except ImportError as error:
        _fail(f"{needed_by} needs botwatch's gcp extra, botwatch[gcp]: {error}")
    return _adc.get_headers_getter([scope])


def _read_tokens(config: _config.Config) -> dict[str, str]:
    """Each source type's token, failing if a configured type has none."""
    tokens = {
        kind: os.environ.get(variable, '')
        for kind, variable in _TOKEN_VARIABLES.items()
    }
    missing = sorted(
        {
            _TOKEN_VARIABLES[source.type]
            for source in config.watched
            if source.type in tokens and not tokens[source.type]
        },
    )
    if missing:
        _fail('set ' + ' and '.join(missing))
    return tokens


def _read_credentials(config: _config.Config, *, has_ring: bool) -> _Credentials:
    """The credentials the config's sources need, and the doorbell's, if it
    ``has_ring``."""
    return _Credentials(
        tokens=_read_tokens(config),
        get_pubsub_headers=(
            _get_adc_headers_getter(
                _pubsub.SCOPE,
                needed_by='a Pub/Sub source or a doorbell',
            )
            if has_ring or _has_sources(config, _config.PubSubSourceConfig)
            else None
        ),
        get_iam_headers=(
            _get_adc_headers_getter(gcp_iam.SCOPE, needed_by='a gcp_iam source')
            if _has_sources(config, _config.GcpIamSourceConfig)
            else None
        ),
    )


def _open_state(path: Path) -> tuple[_state.StateStore, _state.StateFile]:
    try:
        opened = _state.StateStore.open(path)
    except (OSError, ValueError, yaml.YAMLError) as error:
        _fail(f'bad state file {path}: {error}')
    return opened


def _acknowledge(state: _state.StateFile, seq: int) -> _state.StateFile:
    """``state`` without the buffered events ``--ack SEQ`` acknowledges. A
    ``seq`` never issued acknowledges nothing, with a warning."""
    is_issued = seq == 0 or state.is_issued(seq)
    if not is_issued:
        print(
            f'botwatch: warning: --ack {seq} was never issued, so it'
            ' acknowledges nothing',
            file=sys.stderr,
        )
    return state.acknowledge(seq) if is_issued else state


def _open_output() -> TextIO:
    """stdout, through a descriptor of its own, so that a write stuck on a
    reader that has stopped draining it never holds up the exit, which
    flushes ``sys.stdout``."""
    try:
        descriptor = os.dup(sys.stdout.fileno())
    except OSError, ValueError:  # such as a stdout with no descriptor
        out: TextIO = sys.stdout
    else:
        # Left open: a write stuck in its thread may still hold it at exit.
        out = open(  # pylint: disable=consider-using-with
            descriptor,
            'w',
            encoding='utf-8',
            closefd=True,
        )
    return out


def _discard_output(out: TextIO) -> None:
    """Points ``out`` at the null device, once its reader has gone, so that
    flushing it on exit doesn't fail again."""
    with contextlib.suppress(OSError, ValueError):
        devnull = os.open(os.devnull, os.O_WRONLY)
        os.dup2(devnull, out.fileno())
        os.close(devnull)


def _exit_on_sigterm(_signal: int, _frame: object) -> None:
    raise SystemExit(128 + signal.SIGTERM)


@contextlib.contextmanager
def _lock_state(path: Path | None) -> Iterator[None]:
    """Holds the state file's lock, if there's a state file, and until the
    run starts, ends on SIGTERM, as it does while running: a newer run on the
    same state file sends it once it has the lock's PID."""
    previous = signal.signal(signal.SIGTERM, _exit_on_sigterm)
    try:
        with contextlib.ExitStack() as stack:
            if path is not None:
                try:
                    stack.enter_context(_state.lock(path))
                except (OSError, _state.LockError) as error:
                    _fail(f'cannot lock the state file {path}: {error}')
            yield
    finally:
        signal.signal(signal.SIGTERM, previous)


def _exit_peek_on_sigterm(_signal: int, _frame: object) -> None:
    raise SystemExit(_BUSY)


@contextlib.contextmanager
def _lock_state_for_peek(path: Path) -> Iterator[None]:
    """Holds the state file's lock for a peek, exiting 3 if a run holds it,
    and 2 if another peek does, and until the look starts, ends with 3 on
    SIGTERM, as a newer run sends it."""
    previous = signal.signal(signal.SIGTERM, _exit_peek_on_sigterm)
    try:
        with contextlib.ExitStack() as stack:
            try:
                stack.enter_context(_state.lock_for_peek(path))
            except _state.LockHeldError as error:
                if error.is_peek:
                    _fail(str(error))
                raise SystemExit(_BUSY) from None
            except OSError as error:
                _fail(f'cannot lock the state file {path}: {error}')
            yield
    finally:
        signal.signal(signal.SIGTERM, previous)


def _is_recent(path: Path, idle: timedelta) -> bool:
    """Whether the file at ``path`` was written less than ``idle`` ago."""
    try:
        age = time.time() - path.stat().st_mtime
    except FileNotFoundError:
        age = None
    return age is not None and age < idle.total_seconds()


def _peek_at_watch_set(args: argparse.Namespace) -> _peek.Outcome:
    """Peeks at the watch set ``args`` name, holding the state file's lock,
    and returns how the peek ended."""
    config = _load_config(args.config)
    with _lock_state_for_peek(args.state):
        if args.idle is not None and _is_recent(args.state, args.idle):
            raise SystemExit(_BUSY)
        state = _read_state(args.state)
        # A peek starts no doorbell.
        credentials = _read_credentials(config, has_ring=False)
        out = _open_output()
        try:
            outcome = asyncio.run(
                _run_peek(
                    config,
                    state,
                    credentials,
                    timeout=args.timeout,
                    out=out,
                    commands_cwd=_find_commands_cwd(config, args.config),
                ),
            )
        except _run.OutputError as error:
            _discard_output(out)
            _fail(str(error))
        except KeyboardInterrupt:
            raise SystemExit(128 + signal.SIGINT) from None
    return outcome


def _peek_command(args: argparse.Namespace) -> None:
    # Python's own exit status for a crash, 1, would read as "nothing
    # pending", so anything unexpected exits 2.
    try:
        outcome = _peek_at_watch_set(args)
    except Exception:
        _logger.exception('peek failed')
        raise SystemExit(_USAGE_ERROR) from None
    raise SystemExit(_PEEK_STATUSES[outcome])


def _run_command(args: argparse.Namespace) -> None:
    if args.ack is not None and args.state is None:
        _fail('--ack needs --state, which holds what it acknowledges')
    config = _load_config(args.config)
    if args.state is None and _has_sources(config, _config.PubSubSourceConfig):
        _fail(
            'a Pub/Sub source needs --state: it consumes the messages it'
            ' reports, so it needs a durable record of them',
        )
    if args.state is not None and not os.access(args.state.parent, os.W_OK):
        _fail(f'cannot write a state file in {args.state.parent}')
    with _lock_state(args.state):
        store, state = (
            _open_state(args.state)
            if args.state is not None
            else (None, _state.StateFile())
        )
        if args.ack is not None:
            state = _acknowledge(state, args.ack)

        credentials = _read_credentials(config, has_ring=config.ring is not None)
        save = store.save if store is not None else None
        out = _open_output()
        try:
            asyncio.run(
                _watch(
                    config,
                    state,
                    credentials,
                    save=save,
                    out=out,
                    commands_cwd=_find_commands_cwd(config, args.config),
                ),
            )
        except _state.SaveError as error:
            _fail(str(error))
        except _run.OutputError as error:
            _discard_output(out)
            _fail(str(error))
        except KeyboardInterrupt:
            raise SystemExit(128 + signal.SIGINT) from None
        except asyncio.CancelledError:
            raise SystemExit(128 + signal.SIGTERM) from None


def _resolve_ref(repo: str, name: str) -> str:
    """The full name of the ref ``name`` stands for in ``repo``."""
    try:
        full_name = asyncio.run(git.resolve_full_name(repo, name))
    except (OSError, git.GitError) as error:
        _fail(f'bad source: {error}')
    return full_name


def _check_target_options(args: argparse.Namespace) -> None:
    """Fails on an option ``add`` was given for another type of source, or
    on a git source without ``--ref``."""
    if args.thread is not None and args.type != 'slack':
        _fail('--thread is only for slack sources')
    if (args.ref is not None) != (args.type == 'git'):
        _fail('--ref is for git sources, and they need it')
    if args.topic is not None and args.type != 'pubsub':
        _fail('--topic is only for pubsub sources')
    if args.member is not None and args.type != 'gcp_iam':
        _fail('--member is only for gcp_iam sources')
    if args.type != 'command' and (args.argv or args.cwd is not None or args.env):
        _fail('a command, --cwd and --env are only for command sources')


def _parse_env(options: Sequence[str]) -> dict[str, str]:
    """The variables ``--env NAME=VALUE`` options give, each split on its
    first ``=``."""
    env: dict[str, str] = {}
    for option in options:
        name, is_split, value = option.partition('=')
        if not is_split:
            _fail(f'bad source: not NAME=VALUE: {option}')
        env[name] = value
    return env


def _describe_command(args: argparse.Namespace) -> dict[str, object]:
    """The command ``add``'s arguments give: its name, and its ``argv``,
    ``cwd`` and ``env``, if given. A command given runs in ``--cwd``, or else
    the directory ``add`` runs in, made absolute."""
    target: dict[str, object] = {'type': 'command', 'name': args.target}
    if args.argv:
        target['argv'] = args.argv
    if args.cwd is not None or args.argv:
        target['cwd'] = os.path.abspath(args.cwd if args.cwd is not None else '.')
    if args.env:
        target['env'] = _parse_env(args.env)
    return target


def _describe_target(args: argparse.Namespace) -> dict[str, object]:
    """The thing ``add``'s arguments name, as the start of a source config. A
    local path is made absolute, and a short ref name full."""
    target: dict[str, object]
    _check_target_options(args)
    if args.type == 'pubsub':
        target = {'type': 'pubsub', 'subscription': args.target}
        if args.topic is not None:
            target['topic'] = args.topic
    elif args.type == 'slack':
        target = {'type': 'slack', 'conversation': args.target}
        if args.thread is not None:
            target['thread_ts'] = args.thread
    elif args.type == 'gcp_iam':
        target = {'type': 'gcp_iam', 'resource': args.target}
        if args.member is not None:
            target['member'] = args.member
    elif args.type == 'command':
        target = _describe_command(args)
    elif args.type == 'file':
        target = {'type': 'file', 'path': os.path.abspath(args.target)}
    elif args.type == 'git':
        repo = os.path.abspath(args.target)
        target = {'type': 'git', 'repo': repo, 'ref': _resolve_ref(repo, args.ref)}
    elif (match := _PULL_REQUEST_PATTERN.fullmatch(args.target)) is None:
        _fail(f'not a pull request such as octo-org/octo-repo#26: {args.target}')
    else:
        target = {'type': 'github', 'repo': match['repo'], 'pull': match['pull']}
    return target


def _parse_include(rule: Sequence[str]) -> dict[str, str]:
    """The include rule ``--include FIELD=PATTERN`` options give, each split
    on its first ``=``."""
    parsed: dict[str, str] = {}
    for option in rule:
        path, is_split, pattern = option.partition('=')
        if not is_split:
            raise ValueError(f'not FIELD=PATTERN: {option}')
        parsed[path] = pattern
    return parsed


def _written(model: pydantic.BaseModel) -> dict[str, object]:
    """What a config writes for ``model``: the settings that were given, even
    those equal to a default."""
    return model.model_dump(mode='json', exclude_unset=True)


def _parse_settings(args: argparse.Namespace) -> dict[str, object]:
    """The settings ``--poll-interval``, ``--delay``, ``--timeout``,
    ``--max-message``, ``--active-poll-interval``, ``--active-window``,
    ``--edit-window``, ``--[no-]discover-threads``, ``--quiet-after`` and
    ``--exclude`` give. Raises :class:`yaml.YAMLError` for a rule that isn't
    YAML."""
    settings: dict[str, object] = {
        name: value
        for name in [
            'poll_interval',
            'delay',
            'timeout',
            'max_message',
            'active_poll_interval',
            'active_window',
            'edit_window',
            'discover_threads',
            'quiet_after',
        ]
        if (value := getattr(args, name)) is not None
    }
    if args.exclude:
        settings['exclude'] = [yaml.safe_load(rule) for rule in args.exclude]
    return settings


def _find_key(given: Mapping[str, object]) -> _config.SourceKey:
    """The key of the source ``given`` describes. A command source's comes
    from its name alone, since an update can leave out its command. Raises
    :class:`ValueError` for a source that isn't valid."""
    return (
        _config.get_command_key(str(given['name']))
        if given['type'] == 'command'
        else _SOURCE_CONFIG.validate_python(given).key
    )


def _is_listed(args: argparse.Namespace, kept: Mapping[str, object]) -> bool:
    """Whether ``--start-after`` is a YAML list: for a gcp_iam source, its
    bindings, and for a command source polling ``json``, its ids, by the
    mode and format given, or else kept."""
    mode = args.mode if args.mode is not None else kept.get('mode', 'poll')
    format_ = args.format if args.format is not None else kept.get('format', 'text')
    return args.type == 'gcp_iam' or (
        args.type == 'command' and mode == 'poll' and format_ == 'json'
    )


def _parse_source(
    args: argparse.Namespace,
    config: _config.Config,
) -> _config.SourceConfig:
    """The source ``add``'s arguments describe. Settings they don't give keep
    the values of the source already watched, if there is one."""
    try:
        given = {**_describe_target(args), **_parse_settings(args)}
        given.update(
            {
                name: value
                for name in ['mode', 'format', 'id_field', 'max_output', 'max_line']
                if (value := getattr(args, name)) is not None
            },
        )
        if args.include:
            given['include'] = [_parse_include(args.include)]
        if args.fields:
            given['fields'] = args.fields
        existing = config.find(_find_key(given))
        kept = (
            existing.model_dump(mode='json', exclude_unset=True)
            if existing is not None
            else {}
        )
        if args.start_after is not None:
            given['start_after'] = (
                yaml.safe_load(args.start_after)
                if _is_listed(args, kept)
                else args.start_after
            )
        source = _SOURCE_CONFIG.validate_python({**kept, **given})
    except (ValueError, yaml.YAMLError) as error:
        _fail(f'bad source: {error}')
    return source


def _add_command(args: argparse.Namespace) -> None:
    with _lock_config(args.config):
        config = _load_config(args.config) if args.config.exists() else _config.Config()
        source = _parse_source(args, config)
        existing = config.find(source.key)
        if existing is not None and _written(existing) == _written(source):
            status = 'unchanged'
        else:
            status = 'updated' if existing is not None else 'added'
            _save_config(config.with_source(source), args.config)
    print(f'{status} {source.key}')


def _defaults_command(args: argparse.Namespace) -> None:
    with _lock_config(args.config):
        config = _load_config(args.config) if args.config.exists() else _config.Config()
        existing: _defaults.AnyDefaults = getattr(config.defaults, args.type)
        try:
            updated = type(existing).model_validate(
                {
                    **({} if args.reset else _written(existing)),
                    **_parse_settings(args),
                },
            )
        except (ValueError, yaml.YAMLError) as error:
            _fail(f'bad defaults: {error}')
        if _written(updated) == _written(existing):
            status = 'unchanged'
        else:
            status = 'updated'
            _save_config(
                config.with_defaults(
                    config.defaults.model_copy(update={args.type: updated}),
                ),
                args.config,
            )
    print(f'{status} defaults for {args.type}')


def _remove_command(args: argparse.Namespace) -> None:
    keys = [_config.SourceKey(key) for key in args.keys]
    with _lock_config(args.config):
        config = _load_config(args.config)
        removed = [key for key in keys if config.find(key) is not None]
        if removed:
            _save_config(config.without(removed), args.config)
    for key in keys:
        if key in removed:
            print(f'removed {key}')
        else:
            print(f'botwatch: not watched: {key}', file=sys.stderr)


def _show_command(args: argparse.Namespace) -> None:
    config = _load_config(args.config)
    if args.state is not None and not args.state.exists():
        print(f'botwatch: no state file at {args.state} yet', file=sys.stderr)
    state = _read_state(args.state) if args.state is not None else _state.StateFile()
    stored = state.sources
    keys = {source.key for source in config.watched}
    shown = _show.Shown(
        quiet_timeout=config.quiet_timeout,
        linger=config.linger,
        ack=config.ack,
        defaults=config.defaults,
        doorbell=config.doorbell,
        ring=config.ring,
        sources=tuple(
            _show.ShownSource(
                key=source.key,
                config=config.resolve(source),
                state=stored.get(source.key),
                active=state.active.get(source.key),
            )
            for source in config.watched
        ),
        unconfigured_state=tuple(sorted(key for key in stored if key not in keys)),
        buffered=len(state.buffer),
        oldest_buffered=state.buffer[0] if state.buffer else None,
    )
    if args.json:
        print(shown.model_dump_json(indent=2))
    else:
        _show.print_table(shown, args.state)


def main(argv: Sequence[str] | None = None) -> None:
    logging.basicConfig(
        format='botwatch: %(levelname)s: %(message)s',
        level=logging.WARNING,
    )
    if isinstance(sys.stdout, io.TextIOWrapper):
        sys.stdout.reconfigure(encoding='utf-8')  # JSON Lines is UTF-8
    args = _args.parse_args(argv)
    {
        'run': _run_command,
        'peek': _peek_command,
        'add': _add_command,
        'defaults': _defaults_command,
        'remove': _remove_command,
        'show': _show_command,
    }[args.command](args)
