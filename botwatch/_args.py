"""The ``botwatch`` command's command line."""

import argparse
import pydantic
import sys
from . import __version__
from . import _duration
from . import _peek
from collections.abc import Sequence
from datetime import timedelta
from pathlib import Path

_TOKEN_EPILOG = (
    'Slack sources read their token from $SLACK_TOKEN, and GitHub sources from'
    ' $GITHUB_TOKEN. Pub/Sub and gcp_iam sources and the doorbell use'
    " Application Default Credentials, through botwatch's gcp extra. File, git"
    ' and command sources need none; a command runs with botwatch\'s'
    ' environment.'
)

_SOURCE_TYPES = ['slack', 'github', 'file', 'git', 'pubsub', 'gcp_iam', 'command']


_DURATION: pydantic.TypeAdapter[timedelta] = pydantic.TypeAdapter(
    _duration.Duration,
)


def _parse_seq(text: str) -> int:
    """A ``seq`` to acknowledge, for ``--ack``."""
    try:
        seq = int(text)
    except ValueError:
        seq = -1
    if seq < 0:
        raise argparse.ArgumentTypeError(f'not a seq such as 1785600200041: {text}')
    return seq


def _parse_duration(text: str) -> timedelta:
    try:
        duration = _DURATION.validate_python(text)
    except ValueError:
        duration = timedelta(-1)
    if duration < timedelta(0):
        raise argparse.ArgumentTypeError(f'not a duration such as 5s or 55m: {text}')
    return duration


def _parse_timeout(text: str) -> timedelta:
    """A peek's ``--timeout``: more than zero."""
    timeout = _parse_duration(text)
    if timeout <= timedelta(0):
        raise argparse.ArgumentTypeError(f'not more than 0s: {text}')
    return timeout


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
            ' or a command stream (built in: 30s for slack, 1m for github, 1s'
            ' for file, 5s for git, 1m for gcp_iam and command)'
        ),
    )
    parser.add_argument(
        '--delay',
        metavar='DURATION',
        help=(
            'file, git, pubsub and command only: hold what a source finds, and'
            ' report it'
            ' this long after the first, with whatever it finds meanwhile, e.g.'
            ' 60s; 0s reports at once (built in: 0s)'
        ),
    )
    parser.add_argument(
        '--timeout',
        metavar='DURATION',
        help=(
            "command polls only: how long the command may run before it's"
            ' stopped, failing the poll (built in: 30s)'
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

    peek = commands.add_parser(
        'peek',
        help='print what a run would report, without consuming it',
        description=(
            'Look once at every source, from the state file, and print what a'
            ' run would report, as JSON lines: the events not yet acknowledged,'
            ' and then whatever a source has new, ending at the first record'
            ' that would wake the caller. It never saves the state file, marks'
            ' nothing replayed, and hands back every Pub/Sub message it pulled'
            ' that a run would report.'
        ),
        epilog=(
            f'{_TOKEN_EPILOG} Exit status: 0 if it printed a record that would'
            ' wake the caller; 1 if every source finished its look and found'
            ' nothing; 4 if a source failed or was not fully looked at; 3 if'
            ' a run holds the state file, or saved it within --idle; 2 for an'
            ' error, or another peek holding the state file. Run it as the'
            " caller's user, on the caller's host."
        ),
    )
    _add_config_argument(peek)
    peek.add_argument(
        '--state',
        type=Path,
        required=True,
        help="the caller's state file, which a peek reads and never saves",
    )
    peek.add_argument(
        '--idle',
        type=_parse_duration,
        metavar='DURATION',
        help=(
            'exit 3, printing nothing, if the state file was saved less than'
            ' DURATION ago, such as 5m, as by a caller still acting on its'
            ' last run'
        ),
    )
    peek.add_argument(
        '--timeout',
        type=_parse_timeout,
        default=_peek.TIMEOUT,
        metavar='DURATION',
        help=(
            'how long to look, such as 30s; a newer run stops the look at once'
            f' (default: {_duration.format_duration(_peek.TIMEOUT)})'
        ),
    )

    add = commands.add_parser(
        'add',
        help='watch a source, creating the config if needed',
        description=(
            'Watch a Slack conversation or one of its threads, a GitHub pull'
            " request's comments and reviews, the records appended to a"
            ' JSON-lines file, the commits that land on a ref of a local git'
            ' repository, the messages on a Pub/Sub subscription, the'
            " bindings in a Google Cloud project's or bucket's IAM policy, or"
            ' the output of a command of your own, given after --. For a'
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
            ' full name, projects/PROJECT/subscriptions/NAME; for gcp_iam, the'
            ' resource, projects/PROJECT or buckets/BUCKET; for command, a name'
            ' for it, such as app-log'
        ),
    )
    add.add_argument(
        'argv',
        nargs='*',
        metavar='-- COMMAND [ARG ...]',
        help=(
            'command only, and required for a new source: the command to run'
            ' and its arguments, after --, run without a shell; for a source'
            ' already watched, replaces its command and its directory'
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
        '--member',
        metavar='PRINCIPAL',
        help=(
            "gcp_iam only: watch only this principal's bindings, as the policy"
            ' writes it, e.g. user:alice@example.com (default: every binding)'
        ),
    )
    add.add_argument(
        '--start-after',
        metavar='POSITION',
        help=(
            'where it starts until it has saved state: the newest `ts` (slack)'
            ' or time such as 2026-08-01T16:00:00Z (github) already read there,'
            ' not that of your own reply; a byte offset (file); the full'
            ' SHA of a commit (git); a time, to report the messages'
            ' published since that the subscription still holds (pubsub); or'
            " the bindings already known of, as YAML, such as '[]' to report"
            ' every binding the first poll finds (gcp_iam); for command, the'
            ' output already known of, such as \'\' to report the first poll\'s,'
            ' the ids as YAML for a json poll, such as \'[]\', or the first'
            ' cursor for a stream'
            ' (default: the run that first watches it)'
        ),
    )
    add.add_argument(
        '--include',
        action='append',
        default=[],
        metavar='FIELD=PATTERN',
        help=(
            'file, pubsub and command (json) only: report only records whose'
            ' FIELD, a dotted'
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
            'file, pubsub and command (json) only: keep just this field of each'
            ' record'
            ' reported, a dotted path, e.g. message.role, or for pubsub,'
            ' data.incident.summary; repeatable (default: the whole record)'
        ),
    )
    add.add_argument(
        '--max-line',
        type=int,
        metavar='BYTES',
        help=(
            'file and command streams only: the longest line read (built in:'
            ' 1048576)'
        ),
    )
    add.add_argument(
        '--mode',
        choices=['poll', 'stream'],
        help=(
            'command only: run the command every --poll-interval and report'
            ' when its output changes, or run it as one long-running process'
            ' printing JSON lines (default: poll)'
        ),
    )
    add.add_argument(
        '--format',
        choices=['text', 'json'],
        help=(
            'command polls only: report the whole output when it changes, or'
            ' read it as JSON lines and report each record whose id is new'
            ' (default: text)'
        ),
    )
    add.add_argument(
        '--id-field',
        metavar='PATH',
        help=("command (json) only: the dotted path of a record's id (default:" ' id)'),
    )
    add.add_argument(
        '--cwd',
        metavar='DIR',
        help=(
            'command only: where the command runs, made absolute (default: the'
            ' directory add runs in, when the command is given)'
        ),
    )
    add.add_argument(
        '--env',
        action='append',
        default=[],
        metavar='NAME=VALUE',
        help=(
            "command only: a variable merged over botwatch's environment;"
            ' repeatable, together replacing the whole set'
        ),
    )
    add.add_argument(
        '--max-output',
        type=int,
        metavar='BYTES',
        help=(
            'command polls only: the most the command may print; more fails'
            ' the poll (built in: 65536)'
        ),
    )
    _add_setting_arguments(add)

    defaults = commands.add_parser(
        'defaults',
        help='set the settings every source of a type falls back on',
        description=(
            'Set the defaults for every source of a type: its poll intervals,'
            ' active and edit windows, thread discovery for Slack top levels,'
            ' delay, command timeout, largest Pub/Sub payload, and quiet time,'
            ' for Slack threads'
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


def parse_args(argv: Sequence[str] | None) -> argparse.Namespace:
    """The command line ``argv``, or else ``sys.argv``'s, parsed. Exits 2 on
    a bad one."""
    arguments = list(sys.argv[1:] if argv is None else argv)
    # `run` takes only options, so a leading option of its own means `run`.
    is_run = bool(arguments) and (
        arguments[0].startswith('-')
        and arguments[0] not in ('-h', '--help', '--version')
    )
    return _build_parser().parse_args(['run', *arguments] if is_run else arguments)
