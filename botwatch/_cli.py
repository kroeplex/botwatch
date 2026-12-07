"""The ``botwatch`` command."""

import argparse
import asyncio
import contextlib
import fcntl
import io
import logging
import os
import pydantic
import re
import signal
import sys
import yaml
from . import __version__
from . import _config
from . import _defaults
from . import _pubsub
from . import _run
from . import _show
from . import _state
from . import git
from . import github
from . import pubsub
from . import slack
from collections.abc import Iterator
from collections.abc import Mapping
from collections.abc import Sequence
from pathlib import Path
from typing import NoReturn
from typing import TextIO

_TOKEN_VARIABLES = {'slack': 'SLACK_TOKEN', 'github': 'GITHUB_TOKEN'}
"""The environment variable holding the token of each source type that needs
one."""

_TOKEN_EPILOG = (
    'Slack sources read their token from $SLACK_TOKEN, and GitHub sources from'
    ' $GITHUB_TOKEN. Pub/Sub sources and the doorbell use Application Default'
    " Credentials, through botwatch's pubsub extra. File and git sources need"
    ' none.'
)

_SOURCE_TYPES = ['slack', 'github', 'file', 'git', 'pubsub']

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


def _fail(message: str) -> NoReturn:
    print(f'botwatch: {message}', file=sys.stderr)
    raise SystemExit(_USAGE_ERROR)


def _parse_seq(text: str) -> int:
    """A ``seq`` to acknowledge, for ``--ack``."""
    try:
        seq = int(text)
    except ValueError:
        seq = -1
    if seq < 0:
        raise argparse.ArgumentTypeError(f'not a seq such as 1785600200041: {text}')
    return seq


def _add_config_argument(parser: argparse.ArgumentParser) -> None:
    parser.add_argument(
        '--config',
        type=Path,
        required=True,
        help='a YAML (or JSON) file naming the sources to watch',
    )


def _add_setting_arguments(parser: argparse.ArgumentParser) -> None:
    parser.add_argument(
        '--poll-interval',
        metavar='DURATION',
        help=(
            'how often to poll, e.g. 15s; for slack, while quiet; not for pubsub'
            ' (built in: 30s for slack, 1m for github, 1s for file, 5s for git)'
        ),
    )
    parser.add_argument(
        '--delay',
        metavar='DURATION',
        help=(
            'file, git and pubsub only: hold what a source finds, and report it'
            ' this long after the first, with whatever it finds meanwhile, e.g.'
            ' 60s; 0s reports at once (built in: 0s)'
        ),
    )
    parser.add_argument(
        '--max-message',
        type=int,
        metavar='BYTES',
        help=(
            'pubsub only: the largest payload decoded; a larger one is reported'
            ' with an error instead (built in: 1048576)'
        ),
    )
    parser.add_argument(
        '--active-poll-interval',
        metavar='DURATION',
        help='slack only: how often to poll while active (built in: 10s)',
    )
    parser.add_argument(
        '--active-window',
        metavar='DURATION',
        help=(
            'slack only: how long a conversation stays active after a message'
            ' (built in: 10m)'
        ),
    )
    parser.add_argument(
        '--edit-window',
        metavar='DURATION',
        help=(
            "slack only: how long after a message's posting an edit to it is"
            ' reported; 0s reports none (built in: 15m)'
        ),
    )
    parser.add_argument(
        '--discover-threads',
        action=argparse.BooleanOptionalAction,
        help=(
            "slack only: on a conversation's top level, also announce a reply in"
            ' any of its threads that no source watches, as slack.thread_active'
            ' (built in: off)'
        ),
    )
    parser.add_argument(
        '--quiet-after',
        metavar='DURATION',
        help=(
            'report a source that has had no events for this long, such as 3d,'
            ' as botwatch.source_quiet, and again after each further'
            ' DURATION since its last report; in slack defaults, for thread'
            ' sources only (built in: never)'
        ),
    )
    parser.add_argument(
        '--exclude',
        action='append',
        default=[],
        metavar='RULE',
        help=(
            'slack and github only: skip matching events: a YAML mapping of'
            ' user and text (a regex), plus bot_id and username for slack, and'
            ' type (such as github.head_changed) for github, e.g.'
            ' "{user: U0123BOT}"; repeatable'
        ),
    )


def _build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog='botwatch',
        description=(
            'Block until something happens at a configured source, then write'
            ' the events to stdout as JSON lines. `run` is the default command;'
            ' `botwatch COMMAND -h` describes each.'
        ),
        epilog=_TOKEN_EPILOG,
        suggest_on_error=True,
    )
    parser.add_argument(
        '--version',
        action='version',
        version=f'%(prog)s {__version__}',
    )
    commands = parser.add_subparsers(dest='command', required=True)

    run = commands.add_parser(
        'run',
        help='wait for events and write them as JSON lines (the default)',
        description=(
            'Wait until something happens at a configured source, write the'
            ' events to stdout as JSON lines, and exit, first writing again'
            ' those not yet acknowledged. The state is saved as the run goes.'
            ' The config is read once, as the run starts.'
        ),
        epilog=(
            f'{_TOKEN_EPILOG} A Pub/Sub source needs --state. A run holds a lock'
            ' on the state file, in a sidecar ending .lock, and stops any run'
            ' already holding it, so the newest run wins.'
        ),
    )
    _add_config_argument(run)
    run.add_argument(
        '--state',
        type=Path,
        help=(
            'where to keep how far each source got, between runs; without it,'
            ' every run starts each source from its start_after, or else from'
            ' now'
        ),
    )
    run.add_argument(
        '--ack',
        type=_parse_seq,
        metavar='SEQ',
        help=(
            'acknowledge the output up to and including the record with this'
            ' seq, the last the caller handled, so it is not printed again;'
            ' 0 acknowledges nothing; needs --state'
        ),
    )

    add = commands.add_parser(
        'add',
        help='watch a source, creating the config if needed',
        description=(
            'Watch a Slack conversation or one of its threads, a GitHub pull'
            " request's comments and reviews, the records appended to a"
            ' JSON-lines file, the commits that land on a ref of a local git'
            ' repository, or the messages on a Pub/Sub subscription. For a'
            ' source already watched, the'
            ' options given replace its settings, and the rest are kept;'
            ' `--exclude`, `--include` and `--field` each replace the whole'
            ' list. Settings a source leaves'
            " unset fall back to its type's defaults (see `botwatch defaults`)."
        ),
    )
    _add_config_argument(add)
    add.add_argument('type', choices=_SOURCE_TYPES, help='the kind of source')
    add.add_argument(
        'target',
        help=(
            'for slack, the conversation ID, e.g. C0123456789; for github, the'
            ' pull request as OWNER/REPO#NUMBER or its URL; for file, its path;'
            " for git, the repository's path; for pubsub, the subscription's"
            ' full name, projects/PROJECT/subscriptions/NAME'
        ),
    )
    add.add_argument(
        '--thread',
        metavar='TS',
        help="slack only: a thread's first message `ts`, to watch just that thread",
    )
    add.add_argument(
        '--ref',
        metavar='REF',
        help=(
            'git only, and required: the ref to watch, such as main or'
            ' refs/heads/main; a short name is resolved to its full name'
        ),
    )
    add.add_argument(
        '--topic',
        metavar='TOPIC',
        help=(
            "pubsub only: the topic's full name, projects/PROJECT/topics/NAME,"
            ' to create a missing subscription on, which it must then be'
            ' attached to (default: a missing subscription fails the source)'
        ),
    )
    add.add_argument(
        '--start-after',
        metavar='POSITION',
        help=(
            'where it starts until it has saved state: the newest `ts` (slack)'
            ' or time such as 2026-08-01T16:00:00Z (github) already read there,'
            ' not that of your own reply; a byte offset (file); the full'
            ' SHA of a commit (git); or a time, to report the messages'
            ' published since that the subscription still holds (pubsub)'
            ' (default: the run that first watches it)'
        ),
    )
    add.add_argument(
        '--include',
        action='append',
        default=[],
        metavar='FIELD=PATTERN',
        help=(
            'file and pubsub only: report only records whose FIELD, a dotted'
            ' path, matches PATTERN, a regex, in full, e.g. type=assistant, or'
            ' for pubsub, attributes.type=alert or data.incident.state=open;'
            ' repeatable, each narrowing one rule (more rules need the config)'
        ),
    )
    add.add_argument(
        '--field',
        action='append',
        default=[],
        metavar='PATH',
        dest='fields',
        help=(
            'file and pubsub only: keep just this field of each record'
            ' reported, a dotted path, e.g. message.role, or for pubsub,'
            ' data.incident.summary; repeatable (default: the whole record)'
        ),
    )
    add.add_argument(
        '--max-line',
        type=int,
        metavar='BYTES',
        help='file only: the longest line read (built in: 1048576)',
    )
    _add_setting_arguments(add)

    defaults = commands.add_parser(
        'defaults',
        help='set the settings every source of a type falls back on',
        description=(
            'Set the defaults for every source of a type: its poll intervals,'
            ' active and edit windows, thread discovery for Slack top levels,'
            ' delay, largest Pub/Sub payload, and quiet time, for Slack threads'
            ' only, unless a source sets its own, and exclude rules applied'
            " ahead of each Slack or GitHub source's own. The"
            ' options given replace those settings, and the rest are kept;'
            ' `--exclude` replaces the whole list.'
        ),
    )
    _add_config_argument(defaults)
    defaults.add_argument('type', choices=_SOURCE_TYPES, help='the kind of source')
    defaults.add_argument(
        '--reset',
        action='store_true',
        help="drop the type's defaults before applying the options given",
    )
    _add_setting_arguments(defaults)

    remove = commands.add_parser(
        'remove',
        help='stop watching sources',
        description=(
            'Stop watching sources, by key. Their state is dropped on the next run.'
        ),
    )
    _add_config_argument(remove)
    remove.add_argument('keys', nargs='+', metavar='KEY', help='e.g. slack:C0123456789')

    show = commands.add_parser(
        'show',
        help='check and list the sources, and where each is up to',
        description=(
            'Validate the config, and the state file if given, and list each'
            ' source with its position.'
        ),
    )
    _add_config_argument(show)
    show.add_argument('--state', type=Path, help='the state file to read')
    show.add_argument('--json', action='store_true', help='print JSON instead')

    return parser


def _parse_args(argv: Sequence[str] | None) -> argparse.Namespace:
    arguments = list(sys.argv[1:] if argv is None else argv)
    # `run` takes only options, so a leading option of its own means `run`.
    is_run = bool(arguments) and (
        arguments[0].startswith('-')
        and arguments[0] not in ('-h', '--help', '--version')
    )
    return _build_parser().parse_args(['run', *arguments] if is_run else arguments)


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


async def _watch(
    config: _config.Config,
    state: _state.StateFile,
    tokens: Mapping[str, str],
    get_pubsub_headers: _pubsub.GetHeaders | None,
    *,
    save: _run.Save | None,
    out: TextIO,
) -> None:
    # SIGTERM, like SIGINT, cancels the run, so that its sources and doorbell
    # close. Everything it has written is already saved.
    loop = asyncio.get_running_loop()
    loop.add_signal_handler(signal.SIGTERM, _cancel, asyncio.current_task())
    try:
        async with contextlib.AsyncExitStack() as stack:
            slack_client = await stack.enter_async_context(
                slack.SlackClient(tokens['slack']),
            )
            github_client = await stack.enter_async_context(
                github.GitHubClient(tokens['github']),
            )
            pubsub_client = (
                await stack.enter_async_context(
                    _pubsub.PubSubClient(get_pubsub_headers),
                )
                if get_pubsub_headers is not None
                else None
            )
            engine = (
                pubsub.PubSubEngine(pubsub_client)
                if pubsub_client is not None
                else None
            )
            doorbell = (
                config.ring.create(engine)
                if config.ring is not None and engine is not None
                else None
            )
            await _run.run_once(
                config,
                state,
                clients=_config.Clients(
                    slack=slack_client,
                    github=github_client,
                    doorbell=doorbell,
                    pubsub=engine,
                ),
                out=out,
                save=save,
            )
    finally:
        loop.remove_signal_handler(signal.SIGTERM)


def _cancel(task: asyncio.Task[None] | None) -> None:
    if task is not None:
        task.cancel()


def _has_pubsub_sources(config: _config.Config) -> bool:
    """Whether the config has a Pub/Sub source, other than the ring source."""
    return any(
        isinstance(source, _config.PubSubSourceConfig) for source in config.watched
    )


def _get_pubsub_headers_getter() -> _pubsub.GetHeaders:
    """Pub/Sub tokens from Application Default Credentials, which need the
    ``pubsub`` extra."""
    try:
        # Imported here: only a config that reads Pub/Sub needs the extra.
        from . import _adc  # pylint: disable=import-outside-toplevel
    except ImportError as error:
        _fail(
            "a Pub/Sub source or a doorbell needs botwatch's pubsub extra,"
            f' botwatch[pubsub]: {error}',
        )
    return _adc.get_headers_getter()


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


def _run_command(args: argparse.Namespace) -> None:
    if args.ack is not None and args.state is None:
        _fail('--ack needs --state, which holds what it acknowledges')
    config = _load_config(args.config)
    if args.state is None and _has_pubsub_sources(config):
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

        tokens = _read_tokens(config)
        get_pubsub_headers = (
            _get_pubsub_headers_getter()
            if config.ring is not None or _has_pubsub_sources(config)
            else None
        )
        save = store.save if store is not None else None
        out = _open_output()
        try:
            asyncio.run(
                _watch(config, state, tokens, get_pubsub_headers, save=save, out=out),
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


def _describe_target(args: argparse.Namespace) -> dict[str, object]:
    """The thing ``add``'s arguments name, as the start of a source config. A
    local path is made absolute, and a short ref name full."""
    target: dict[str, object]
    if args.thread is not None and args.type != 'slack':
        _fail('--thread is only for slack sources')
    if (args.ref is not None) != (args.type == 'git'):
        _fail('--ref is for git sources, and they need it')
    if args.topic is not None and args.type != 'pubsub':
        _fail('--topic is only for pubsub sources')
    if args.type == 'pubsub':
        target = {'type': 'pubsub', 'subscription': args.target}
        if args.topic is not None:
            target['topic'] = args.topic
    elif args.type == 'slack':
        target = {'type': 'slack', 'conversation': args.target}
        if args.thread is not None:
            target['thread_ts'] = args.thread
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
    """The settings ``--poll-interval``, ``--delay``, ``--max-message``,
    ``--active-poll-interval``, ``--active-window``, ``--edit-window``,
    ``--[no-]discover-threads``, ``--quiet-after`` and ``--exclude`` give.
    Raises :class:`yaml.YAMLError` for a rule that isn't YAML."""
    settings: dict[str, object] = {
        name: value
        for name in [
            'poll_interval',
            'delay',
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


def _parse_source(
    args: argparse.Namespace,
    config: _config.Config,
) -> _config.SourceConfig:
    """The source ``add``'s arguments describe. Settings they don't give keep
    the values of the source already watched, if there is one."""
    try:
        given = {**_describe_target(args), **_parse_settings(args)}
        if args.start_after is not None:
            given['start_after'] = args.start_after
        if args.include:
            given['include'] = [_parse_include(args.include)]
        if args.fields:
            given['fields'] = args.fields
        if args.max_line is not None:
            given['max_line'] = args.max_line
        existing = config.find(_SOURCE_CONFIG.validate_python(given).key)
        kept = (
            existing.model_dump(mode='json', exclude_unset=True)
            if existing is not None
            else {}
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
    args = _parse_args(argv)
    {
        'run': _run_command,
        'add': _add_command,
        'defaults': _defaults_command,
        'remove': _remove_command,
        'show': _show_command,
    }[args.command](args)
