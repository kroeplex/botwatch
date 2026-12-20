# CLI reference

```console
$ botwatch [run] --config CONFIG [--state STATE] [--ack SEQ]
$ botwatch peek --config CONFIG --state STATE [--idle DURATION] [--timeout DURATION]
$ botwatch add --config CONFIG slack CONVERSATION [--thread TS] [--start-after TS] [--[no-]discover-threads] [--poll-interval DURATION] [--active-poll-interval DURATION] [--active-window DURATION] [--edit-window DURATION] [--quiet-after DURATION] [--exclude RULE]…
$ botwatch add --config CONFIG github PULL_REQUEST [--start-after TIME] [--poll-interval DURATION] [--quiet-after DURATION] [--exclude RULE]…
$ botwatch add --config CONFIG file PATH [--include FIELD=PATTERN]… [--field PATH]… [--max-line BYTES] [--start-after OFFSET] [--poll-interval DURATION] [--delay DURATION] [--quiet-after DURATION]
$ botwatch add --config CONFIG git REPO --ref REF [--start-after SHA] [--poll-interval DURATION] [--delay DURATION] [--quiet-after DURATION]
$ botwatch add --config CONFIG pubsub SUBSCRIPTION [--topic TOPIC] [--include FIELD=PATTERN]… [--field PATH]… [--max-message BYTES] [--start-after TIME] [--delay DURATION] [--quiet-after DURATION]
$ botwatch add --config CONFIG gcp_iam RESOURCE [--member PRINCIPAL] [--start-after BINDINGS] [--poll-interval DURATION] [--quiet-after DURATION]
$ botwatch add --config CONFIG command NAME [--mode poll|stream] [--format text|json] [--id-field PATH] [--include FIELD=PATTERN]… [--field PATH]… [--cwd DIR] [--env NAME=VALUE]… [--start-after POSITION] [--poll-interval DURATION] [--timeout DURATION] [--max-output BYTES] [--max-line BYTES] [--delay DURATION] [--quiet-after DURATION] -- COMMAND [ARG…]
$ botwatch defaults --config CONFIG TYPE [--reset] [--poll-interval DURATION] [--active-poll-interval DURATION] [--active-window DURATION] [--edit-window DURATION] [--[no-]discover-threads] [--delay DURATION] [--timeout DURATION] [--max-message BYTES] [--quiet-after DURATION] [--exclude RULE]…
$ botwatch remove --config CONFIG KEY…
$ botwatch show --config CONFIG [--state STATE] [--json]
```

`run` is the default command, so `botwatch --config CONFIG` runs. Every command
takes `-h` for its own help, and `botwatch --version` prints the version. The
binary is the `botwatch-cli` crate's, and [Install](../README.md#install) says
how to build it.

**Exit status**, for every command but `peek`, which has
[its own](#peek):
- **0:** success. For `run`, a normal run, whether or not anything happened.
- **2:** a bad command line, config, state file or source, a file that
  couldn't be written, stdout's reader gone, or, for `run`, a state file
  that changed while it ran, as by another run's save or an edit, or whose
  lock another run held on to, reported on stderr.
- **130, 143:** `run` was stopped by SIGINT or SIGTERM, such as by a newer
  run on the same state file. It closes its sources first.
- **Anything else:** botwatch itself crashed. No file it was writing is left
  half-written.

## `run`

```console
$ botwatch [run] --config CONFIG [--state STATE] [--ack SEQ]
```

Writes the events not yet acknowledged, then waits until something happens at
a configured source, writes the new events to stdout as JSON lines, and exits.
It saves the state as it goes.

| Option | Meaning |
| --- | --- |
| `--config CONFIG` | A YAML (or JSON) file naming the sources to watch. See [Configuration](../README.md#configuration). |
| `--state STATE` | Where to keep how far each source got between runs, and the events written and not yet acknowledged. It's created if missing, with a lock sidecar beside it, `STATE.lock`. Without it, every run starts each source from its `start_after`, or else from now, and nothing is written again. A Pub/Sub source needs it; the doorbell doesn't. |
| `--ack SEQ` | Acknowledges the output up to and including the record with this `seq`, the last one the caller handled, before anything is written. `0` acknowledges nothing. A `SEQ` that's no longer buffered drops nothing more, and one never issued acknowledges nothing, with a warning on stderr. Needs `--state`. |

| Environment | Meaning |
| --- | --- |
| `SLACK_TOKEN` | The Slack token Slack sources read with. Required when any are configured. |
| `GITHUB_TOKEN` | The GitHub token GitHub sources read with. Required when any are configured. |

The [test settings](#test-settings) point it at fakes of the APIs it calls.

File, git and command sources need no token; a command runs with botwatch's
environment, tokens included. Pub/Sub and `gcp_iam` sources, like the
doorbell, use Application Default Credentials.

A command source's command runs in its `cwd`, or else the config file's
directory. stderr is forwarded to botwatch's, each line prefixed with the
source's key. As the run ends, every command still running is sent SIGTERM,
along with its process group, and SIGKILL 3s later if any of it is still
there.

The config is read once, as the run starts, so a source added during a run is
first watched by the next one. Without a `start_after`, it starts from that
run's start.

**Acknowledgement.** Until it's acknowledged, every run writes an event again,
first, as a replay. The config's `ack` chooses what acknowledges it:
`explicit`, the default, takes only `--ack`, and `exit` takes a run's normal
end, which acknowledges everything it wrote. A replay wakes the caller once:
it starts the run's `linger`, and after a run that replayed it has ended
normally, it only rides along with later wakes. See
[Output](../README.md#output).

**Saving.** Each update is saved, with its events, before they're written, so
a run that's killed has saved everything it wrote, and the next run writes it
again if it wasn't acknowledged. A run that ends normally saves once more. A
bad config or state file, a missing token, `--ack` without `--state`, or a
state file in a directory botwatch can't write to exits 2 before the run, as
does a Pub/Sub source without `--state`, since it consumes the messages it
reports. A state file that can't be saved exits 2 when it happens, as does one
that has changed since this run read or wrote it, as when another run has saved
it or it has been edited.

**The lock.** A run holds a lock on its state file, an `flock` on `STATE.lock`,
which is never removed, and writes its host and PID there while it holds it.
The newest run wins: one that finds the lock held sends SIGTERM to the PID in
the sidecar, which ends that run with exit status 143, and waits up to 10s for
the lock, exiting 2 if it isn't freed. So starting a run on a state file that
another run is using replaces that run.

**Output.** stdout carries only JSON lines, one record each. See
[Output](../README.md#output). A reader that stops reading stdout never holds
up the sources, only the run's exit, and one that has gone ends the run with
exit status 2, acknowledging nothing. Diagnostics and retries are logged to
stderr.

**Outages.** A Slack or GitHub call retries server errors, network errors and
timeouts after 1s, 2s, 4s, 8s and 16s, and so a Slack answer of
`service_unavailable`, `internal_error` or `fatal_error`. Once its retries
run out, its poll has failed: the source prints `botwatch.source_down`, once
per run of failed polls, which a poll that succeeds ends, and polls again at
its pace. Rate limiting is waited out, however long Slack or GitHub asks,
never fails a poll, and never lengthens those retries' waits. The sources on
one Slack conversation share its newest page, so an outage of that page is
printed once, under the key of the source that found it. An error that isn't
transient, such as any other Slack error response or a GitHub 401 that
outlasts its three retries, fails the source, as `botwatch.source_failed`.

## `peek`

```console
$ botwatch peek --config CONFIG --state STATE [--idle DURATION] [--timeout DURATION]
```

Looks once at every source, from where the state file has it, and prints what
a run would report, without consuming it, so that a supervisor can tell
whether a caller that has stopped running botwatch has something waiting for
it. Run it as the caller's user on the caller's host: it reads with the
caller's tokens and credentials, and takes the caller's lock.

| Option | Meaning |
| --- | --- |
| `--config CONFIG` | The caller's config. |
| `--state STATE` | The caller's state file, which a peek reads and never saves. |
| `--idle DURATION` | Exits 3, printing nothing, if the state file was saved less than `DURATION` ago, such as `5m`. A run saves it as it goes and last as it ends, so its age is how long the caller has gone without a run, which tells a stalled caller from one still acting on its last output. |
| `--timeout DURATION` | How long to look, `10s` unless given. Any length is safe: a newer run stops the look at once. |

It takes the tokens and credentials a run does.

**What it prints.** First the events not yet acknowledged, as a run replays
them, marking nothing replayed. If one of them would wake the caller, it
stops there. Otherwise it makes each source's opening poll, all at once, and
stops at the first source with something new, once every source has
finished, or at the timeout. Each record is a run's, with `seq` only on a
replay, since a peek issues none:

```json
{"replay": false, "wake": true, "source": "slack:C0123456789", "event": {"type": "slack.message_posted", "id": "…", "time": "…", …}}
```

A source that fails is printed as `botwatch.source_failed`, as a run prints
it, and a Slack or GitHub source whose API is down as `botwatch.source_down`,
which keeps trying until the timeout. One it couldn't fully look at is
printed as `botwatch.source_unchecked`, with a `reason`:
- `dead_letter_policy`: its Pub/Sub subscription has a dead-letter policy,
  under which handing a message back counts as a delivery attempt, so it
  isn't pulled.
- `missing_subscription`: its subscription doesn't exist. A peek never
  creates one.
- `cut_off`: a Pub/Sub pull request was in flight at the timeout, which is
  rare, since a peek's pulls are answered at once. Its messages come back to
  the caller after the subscription's acknowledgement deadline.
- `timeout`: it hadn't finished its look by then, such as a command stream
  that ignores `BOTWATCH_ONCE` and printed no record, or a Slack or GitHub
  source whose API is down.

None of these wakes the caller, and none has a `seq`.

**What it changes.** It never saves the state file, so every source's
position stays where the caller left it. It starts no doorbell, since that
would take its rings, so it can't see what only a ring shows, such as an
edit to a message that has scrolled out of the conversation's newest 200, and
it makes no quiet reports. A delay doesn't hold anything back from it. A
Pub/Sub source alone changes:
- It acknowledges what a run would drop: messages published before the
  source started, already reported, or matching no `include` rule.
- It hands back everything else it pulled, for the caller's next run to get
  at once.

**Who else is running.** A peek holds the state file's lock while it looks,
writing its host and PID on the sidecar's first line and `peek` on its
second.
- A run holding the lock: the peek prints nothing and exits 3. A run is
  never disturbed.
- A run that starts during a peek ends it, as the newest run does: the peek
  stops looking at once, whatever its `--timeout`, still hands back
  everything it pulled, within its 5s drain, and exits 3, inside the run's
  10s wait.
- Another peek holding the lock: it exits 2.

**Exit status:**
- **0:** it printed a record that would wake the caller.
- **1:** every source finished its look and found nothing.
- **4:** the look was incomplete: a source failed or was unchecked.
- **3:** a run holds the state file, saved it within `--idle`, or took over.
- **2:** an error, as for any command, botwatch itself crashing included,
  or another peek holding the state file.
- **130:** it was stopped by SIGINT.

**Cost.** Each source's opening poll, with no cache to make it cheaper: one
`conversations.history` call per Slack conversation, plus one
`conversations.replies` call per thread off its newest 200 messages; about
seven calls per GitHub pull request, against the caller's own token; a local
read for a file or git source; a pull per Pub/Sub source; one
getIamPolicy call per `gcp_iam` source; and one run of each command source's
command, a stream's started with `BOTWATCH_ONCE=1` so that it can print what's
pending and exit. A peek runs the caller's commands as a run does, so a
watched command is best read-only. Peek only
callers that are idle, with `--idle`, and at intervals of minutes: a caller
watching 30 pull requests, peeked every 5 minutes while idle, spends about
half its GitHub budget.

## `add`

```console
$ botwatch add --config CONFIG slack CONVERSATION [--thread TS] [--start-after TS] [--[no-]discover-threads] [--poll-interval DURATION] [--active-poll-interval DURATION] [--active-window DURATION] [--edit-window DURATION] [--quiet-after DURATION] [--exclude RULE]…
added slack:C0123456789/1785600000.000200
$ botwatch add --config CONFIG github PULL_REQUEST [--start-after TIME] [--poll-interval DURATION] [--quiet-after DURATION] [--exclude RULE]…
added github:octo-org/octo-repo#26
$ botwatch add --config CONFIG file PATH [--include FIELD=PATTERN]… [--field PATH]… [--max-line BYTES] [--start-after OFFSET] [--poll-interval DURATION] [--delay DURATION] [--quiet-after DURATION]
added file:/home/me/session.jsonl
$ botwatch add --config CONFIG git REPO --ref REF [--start-after SHA] [--poll-interval DURATION] [--delay DURATION] [--quiet-after DURATION]
added git:/home/me/repo#refs/heads/main
$ botwatch add --config CONFIG pubsub SUBSCRIPTION [--topic TOPIC] [--include FIELD=PATTERN]… [--field PATH]… [--max-message BYTES] [--start-after TIME] [--delay DURATION] [--quiet-after DURATION]
added pubsub:projects/my-project/subscriptions/alerts
$ botwatch add --config CONFIG gcp_iam RESOURCE [--member PRINCIPAL] [--start-after BINDINGS] [--poll-interval DURATION] [--quiet-after DURATION]
added gcp_iam:buckets/my-bucket#user:alice@example.com
$ botwatch add --config CONFIG command NAME [--mode poll|stream] [--format text|json] [--id-field PATH] [--include FIELD=PATTERN]… [--field PATH]… [--cwd DIR] [--env NAME=VALUE]… [--start-after POSITION] [--poll-interval DURATION] [--timeout DURATION] [--max-output BYTES] [--max-line BYTES] [--delay DURATION] [--quiet-after DURATION] -- COMMAND [ARG…]
added command:repo-permission
```

Watches a Slack conversation's top level, or with `--thread` one thread in it,
a GitHub pull request's comments, reviews, pushes and state changes, the
records appended to a JSON-lines file, the commits that land on a ref of a
local git repository, the messages on a Pub/Sub subscription, the bindings
in a Google Cloud project's or bucket's IAM policy, or the output of a command
of the caller's own. Prints `added`, `updated` or `unchanged`, and the
source's key.

| Option | Meaning |
| --- | --- |
| `CONVERSATION` | The conversation ID, such as `C0123456789`. |
| `PULL_REQUEST` | `OWNER/REPO#NUMBER`, such as `octo-org/octo-repo#26`, or the pull request's URL. |
| `PATH` | The JSON-lines file, made absolute and normalized without resolving symlinks. It needn't exist yet. |
| `REPO` | The local repository, made absolute and normalized. |
| `SUBSCRIPTION` | The Pub/Sub subscription's full name, such as `projects/my-project/subscriptions/alerts`. Use one of your own: callers sharing one split its messages. |
| `RESOURCE` | The Google Cloud resource whose IAM policy to watch: `projects/PROJECT_ID` or `buckets/BUCKET`. |
| `NAME` | Command only: the source's name, such as `repo-permission`, letters, digits, `.`, `_` and `-`, which makes its key, `command:NAME`, so editing its command keeps its key. |
| `-- COMMAND [ARG…]` | Command only, and required for a new source: the command and its arguments, after `--`, run without a shell; `sh -c '…'` opts into one. Given for a source already watched, it replaces the command, and its directory, as `--cwd` has it. |
| `--mode poll\|stream` | Command only: `poll`, the default, runs the command every `--poll-interval` to completion and reports when its output changes; `stream` runs it as one long-running process printing JSON lines, each a record with an id, started with `BOTWATCH_CURSOR` set to the last record's id, if any, and started again, after a backoff, whenever it exits. |
| `--format text\|json` | Command polls only: `text`, the default, reports the whole output when it differs from the last poll's, as `command.changed`; `json` reads it as JSON lines, each a record with an id, and reports each record whose id wasn't in the last poll's, as `command.record`. |
| `--id-field PATH` | Command (`json` or stream) only: the dotted path of a record's id, a non-empty string or an integer. Unset, it's `id`. |
| `--cwd DIR` | Command only: where the command runs, made absolute. When the command is given without it, the directory `add` runs in. A source with neither runs in the config file's directory. |
| `--env NAME=VALUE` | Command only: a variable merged over botwatch's environment, split on the first `=`. Repeat it for more; together they replace the whole set. |
| `--timeout DURATION` | Command polls only: how long the command may run before it's stopped, failing the poll. Unset, it falls back to the type's default, or else `30s`. |
| `--max-output BYTES` | Command polls only: the most the command may print; more fails the poll. Unset, it's `65536`. |
| `--member PRINCIPAL` | `gcp_iam` only: watch only this principal's bindings, as the policy writes it, such as `user:alice@example.com`, `group:…`, `serviceAccount:…` or `allUsers`, matched exactly. It's part of the key, so two sources can watch one resource for different principals. |
| `--topic TOPIC` | Pub/Sub only: the topic's full name, such as `projects/app-project/topics/alerts`, to create a missing subscription on, which an existing one must then be attached to. Without it, a missing subscription fails the source. |
| `--thread TS` | Slack only: the `ts` of the thread's first message, such as `1785600000.000200`. |
| `--ref REF` | Git only, and required: the ref to watch, such as `main`, which is resolved to its full name, `refs/heads/main`, with `git rev-parse --symbolic-full-name`. A name starting `refs/` is kept as it is, so it can name a ref that doesn't exist yet. |
| `--start-after POSITION` | Where the source starts until a run has saved its state: the newest `ts` (Slack) or time such as `2026-08-01T16:00:00Z` (GitHub) the caller has read there, not that of its own reply, which can land after messages it hasn't seen; a byte offset in the file, where one inside a line moves to the next line (file); the full SHA of the commit last read (git); a time (Pub/Sub), to report the messages published from then on that the subscription still holds; the bindings the caller already knows of (`gcp_iam`), as a YAML list of `{role, member, condition}`, the condition `{title, expression}` or `null`, so the first poll reports the rest, and `'[]'` reports every binding it finds, with entries for other principals than `--member` ignored; or for a command, the output the caller knows of, as given, so `''` reports the first poll's output, the ids it knows of for a `json` poll, as a YAML list, so `'[]'` reports every record the first poll finds, or a stream's first cursor. GitHub events in that second are reported again, and pushes are reported from the source's first run on. Without it, the source starts from the run that first watches it: at the end of the file, or at the beginning of one that appears, at the ref's commit, or at the policy or the command's output as it finds it, or for a stream, wherever its command starts. |
| `--include FIELD=PATTERN` | File, Pub/Sub and command (`json` or stream) only: report only the records whose `FIELD`, a dotted path such as `message.stop_reason`, matches `PATTERN`, a regular expression, in full. For Pub/Sub, a record is the message's view, `{"attributes": …, "data": …}`, so a path starts `attributes.` or `data.`. Repeat it to narrow one rule: every `FIELD` must match. It's split on the first `=`. More than one rule, of which a record must match any, needs the config. A Pub/Sub message that matches no rule is acknowledged and dropped, and one whose payload can't be reported is reported whatever the rules say. |
| `--field PATH` | File, Pub/Sub and command (`json` or stream) only: keep just this field of each record reported, a dotted path, nested as it was. Repeat it for more. Without it, the whole record is kept. |
| `--max-line BYTES` | File and command streams only: the longest line read; longer ones are skipped with a warning. Unset, it's `1048576`. |
| `--max-message BYTES` | Pub/Sub only: the largest payload decoded; a larger one is reported with `data: null` and an `error`. Unset, it falls back to the type's default, or else `1048576`. |
| `--discover-threads`, `--no-discover-threads` | Slack only, for a conversation's top level: also announce a reply in any of its threads that no source watches, as `slack.thread_active`, or stop. Its `since` is the `--start-after` for a thread source that reads the reply. Unset, it falls back to the type's default (see `defaults`), or else off. |
| `--poll-interval DURATION` | Not for Pub/Sub, which pulls, or a command stream: how often to poll, such as `15s`; for Slack, while the conversation is quiet; for a command, counted from the end of the last poll. Unset, it falls back to the type's default (see `defaults`), or else `30s` for Slack, `1m` for GitHub, `1s` for a file, `5s` for git, `1m` for `gcp_iam` and a command. |
| `--delay DURATION` | File, git, Pub/Sub and command only: hold what the source finds, and report it this long after the first, with whatever it finds meanwhile, such as `60s`, so a busy source wakes the caller at most once per `DURATION`. New events never move the deadline, which outlives the run. Unset, it falls back to the type's default, or else `0s`, which reports at once. |
| `--active-poll-interval DURATION` | Slack only: how often to poll while the conversation is active, if more often. Unset, it falls back likewise, or else `10s`. |
| `--active-window DURATION` | Slack only: how long a message keeps its conversation active, such as `5m`; `0s` keeps it quiet. Unset, it falls back likewise, or else `10m`. |
| `--edit-window DURATION` | Slack only: how long after a message's posting an edit to it is reported, as `slack.message_edited`, such as `5m`; `0s` reports none. Unset, it falls back likewise, or else `15m`. |
| `--quiet-after DURATION` | How long the source can go without events, such as `3d`, before a run that wakes reports it as `botwatch.source_quiet`, and again after each further `DURATION` since its last report, while it stays quiet. Unset, it falls back to the type's default, for a Slack thread or a GitHub pull request, or else it's never reported. |
| `--exclude RULE` | Slack and GitHub only: events to skip, as a YAML mapping, such as `'{user: U0123BOT}'` or `"{text: '^\[op 1\]'}"`. Repeat it for more rules. See [Configuration](../README.md#configuration). |

For a source that's already watched, the options given replace its settings
and the rest are kept; `--exclude`, `--include` and `--field` each replace
the whole list. To reset a source,
`remove` it and `add` it again. Its key is unchanged either way, so it keeps its
place in the state file. The config is created if it doesn't exist.

## `defaults`

```console
$ botwatch defaults --config CONFIG slack --exclude '{user: U0123BOT}'
updated defaults for slack
```

Sets the defaults for every source of a type, `slack`, `github`, `file`,
`git`, `pubsub`, `gcp_iam` or `command`, and prints `updated` or `unchanged`.
A default poll interval, active poll interval, active window, edit window,
delay, command timeout or largest Pub/Sub payload applies to each source that
doesn't set its own, a command's poll interval and timeout to polls only,
`--discover-threads` (or `--no-discover-threads`) applies to each Slack top
level that doesn't set its own, `--quiet-after` applies to each GitHub, file,
git, Pub/Sub, `gcp_iam` and command source, and each Slack thread, that doesn't set its
own, so a top
level that discovers threads is never reported quiet unless it sets its own,
and default exclude rules apply ahead of each Slack or GitHub source's own.
File and git defaults take only `--poll-interval`, `--delay` and
`--quiet-after`, `gcp_iam` defaults only `--poll-interval` and
`--quiet-after`, command defaults only `--poll-interval`, `--timeout`,
`--delay` and `--quiet-after`, and Pub/Sub defaults only `--delay`, `--max-message` and
`--quiet-after`: a default include rule would widen each source, since its
rules are OR'd. As with `add`, the
options given replace those settings and the rest are kept, and the config is
created if it doesn't exist. `--reset` drops the type's defaults first, so `--reset`
alone clears them.

## `remove`

```console
$ botwatch remove --config CONFIG KEY…
removed slack:C0123456789/1785600000.000200
```

Stops watching the sources with these keys, as `add` and `show` print them.
Prints `removed` and each key removed; a key that isn't watched is reported on
stderr and isn't an error. The next run drops their entries from the state file,
but keeps the events they reported until they're acknowledged. A removed
thread's position first seeds its conversation's top level, if that discovers
threads, so a reply posted in the meantime is still announced.

`add`, `defaults` and `remove` rewrite the config atomically, keeping just the
settings it gives, so comments and formatting in it are lost. A `.json` config stays JSON.
They hold a lock on its directory, so edits made at the same time all land.
An edit that would leave a config that doesn't load, such as a Pub/Sub source
on the doorbell's subscription, exits 2 and saves nothing.

## `show`

```console
$ botwatch show --config CONFIG [--state STATE] [--json]
quiet_timeout 55m, linger 5s, ack explicit
defaults for slack: {"exclude": [{"user": "U0123BOT"}], "quiet_after": "72h"}
  slack:C0123456789                    every 30s, 10s while active, edits within 15m, discovers threads  after 2026-08-01 16:02:03 UTC, 12 threads recorded, quiet since 2026-08-01 16:02:05 UTC
  slack:C0123456789/1785600000.000200  every 15s, 10s while active, edits within 15m, reported quiet after 72h  after 2026-07-20 09:14:00 UTC, quiet since 2026-07-20 09:14:02 UTC, last reported 2026-07-26 10:00:00 UTC
2 events awaiting acknowledgement, the oldest seq 1785600200041: slack.message_posted from slack:C0123456789 at 2026-08-01 16:02:03 UTC
In state.yaml but no longer configured, dropped on the next run:
  slack:C0OLD
```

Validates the config, and the state file if given, and lists the defaults set
and the doorbell, if any, with its subscription, its topic and its safety
net, then each source with the poll interval it runs at, or for a Pub/Sub
source `pulled`
and the topic it's created on, if any, or for a command stream `streamed`, how long it reports edits, whether
it discovers threads, its delay, and after how long it's reported quiet, its
type's defaults applied, and, given the state, how far it has got, such as
`at byte 1234, 1 rewind` for a file, `at
1a2b3c4d5e6f` for a git ref, or `from 2026-08-01 16:00:00 UTC, 3 seen lately`
for a subscription, `knowing 2 bindings` for an IAM policy, or `knowing 3
ids` for a command's `json` poll, `after s=1a2b` for its stream, or `knowing
its output 0123456789ab` for its text poll, with `, 2 changes` once a poll
has reported a change, with when it
started holding events, if it is,
and a discovering source's count of recorded threads, since
when it has been quiet and when it was last reported quiet, and how many
events await acknowledgement, with the oldest. It also
lists state entries for sources no longer configured. A state file that
doesn't exist yet is noted on stderr.

With `--json` it prints one JSON object instead:

```json
{
  "quiet_timeout": "55m",
  "linger": "5s",
  "ack": "explicit",
  "defaults": {
    "slack": {"poll_interval": null, "exclude": [{"user": "U0123BOT", "bot_id": null, "username": null, "text": null}], "active_poll_interval": null, "active_window": null, "edit_window": null, "discover_threads": null, "quiet_after": "72h"},
    "github": {"poll_interval": null, "exclude": [], "quiet_after": null},
    "file": {"poll_interval": null, "delay": null, "quiet_after": null},
    "git": {"poll_interval": null, "delay": null, "quiet_after": null},
    "pubsub": {"delay": null, "max_message": null, "quiet_after": null},
    "gcp_iam": {"poll_interval": null, "quiet_after": null},
    "command": {"poll_interval": null, "timeout": null, "delay": null, "quiet_after": null}
  },
  "doorbell": null,
  "sources": [
    {
      "key": "slack:C0123456789",
      "config": {"type": "slack", "conversation": "C0123456789", "thread_ts": null, "poll_interval": "30s", "active_poll_interval": "10s", "active_window": "10m", "edit_window": "15m", "exclude": [{"user": "U0123BOT", "bot_id": null, "username": null, "text": null}], "start_after": null, "discover_threads": true, "quiet_after": null},
      "state": {"type": "slack", "after": "1785600123.000100", "reported": {"1785600123.000100": null}, "threads": {"1785600123.000100": "1785600123.000100"}},
      "active": {"at": "2026-08-01T16:02:05.120Z"}
    }
  ],
  "unconfigured_state": ["slack:C0OLD"],
  "buffered": 2,
  "oldest_buffered": {"seq": 1785600200041, "source": "slack:C0123456789", "event": {"type": "slack.message_posted", "id": "1785600123.000100", …}}
}
```

`doorbell` is the `doorbell` key as it runs, with its built-in
`poll_interval`, or `null` without one. A source's `config` is
as it runs, so its `exclude` leads with its type's default rules; don't
repeat those in `add --exclude`. `state` is `null` for a source with no saved
state, or when no `--state` is given. A Slack state's
`reported` lists the messages it's still watching for edits, `threads` a
discovering source's records, the newest `ts` in each unwatched thread that
the caller has been told about, and `unchecked` the seeded threads whose
check is pending; each is left out when empty. A file state's `offset`,
`device`, `inode`, hashes, `rewinds`, `pending_rewind` and `held_since`, and a
git state's `cursor`, `moves` and `held_since`, and a Pub/Sub state's
`started`, `held_since` and `seen`, the messages it reported lately by ID,
with when, a `gcp_iam` state's `bindings` and `changes`, and a command
state's `command`, `output`, `ids`, `cursor`, `changes` and `held_since`, are
as the design describes for [files](design.md#the-file-source),
[git](design.md#the-git-source), [Pub/Sub](design.md#the-pubsub-source),
[IAM policies](design.md#the-gcp_iam-source) and
[commands](design.md#the-command-source); `seen` is left out while empty, and
`held_since`, a file's `device`, `inode`, hashes and `pending_rewind`, and a
command's `command`, `output`, `ids` and `cursor`, are left out while
unset. `active` is when the source
was last active, `at`, and when it was last reported quiet, `reported`, left
out until it is, or `null` until a run has saved the source's activity.
`buffered` counts the events awaiting acknowledgement, and `oldest_buffered`
is the oldest, or `null`, with `"replayed": true` once a run that replayed it
has ended normally.

## Test settings

These point botwatch at fakes of the APIs it calls, and shorten its waits on
them, for black-box tests of the `botwatch` command, such as the conformance
suite. They're **not for production use**: botwatch sends its tokens and
credentials wherever they point.

| Environment | Meaning |
| --- | --- |
| `BOTWATCH_SLACK_API_URL` | The Slack Web API's base URL, in place of `https://slack.com/api/`. |
| `BOTWATCH_GITHUB_API_URL` | The GitHub REST API's, in place of `https://api.github.com/`. |
| `BOTWATCH_PUBSUB_API_URL` | The Pub/Sub REST API's, for Pub/Sub sources and the doorbell, in place of `https://pubsub.googleapis.com/v1/`. |
| `BOTWATCH_RESOURCE_MANAGER_API_URL` | Resource Manager's, for a `gcp_iam` source on a project, in place of `https://cloudresourcemanager.googleapis.com/v3/`. |
| `BOTWATCH_STORAGE_API_URL` | The Cloud Storage JSON API's, for a `gcp_iam` source on a bucket, in place of `https://storage.googleapis.com/storage/v1/`. |
| `BOTWATCH_RETRY_BACKOFF` | The wait before a Slack or GitHub call's first retry of the API failing, with a server error, a network error or a timeout, in place of `1s`, such as `10ms`. Each later retry waits twice as long as the one before, and the call gives up after the fifth, failing its poll. |

Each `_API_URL` is the base URL the API's paths are appended to, with or
without a trailing slash, such as `http://127.0.0.1:8080/`. Unset or empty,
botwatch calls the API itself, and retries after `1s`. `run` and `peek` read
them.

**Credentials.** Application Default Credentials can come from a fake too:
point `GOOGLE_APPLICATION_CREDENTIALS` at a service account key file, with
any RSA key the test generates, whose `token_uri` is the fake's token
endpoint. botwatch signs a JWT with the key and exchanges it there for the
token it sends. An `authorized_user` file won't do, since botwatch sends its
refresh to Google's token endpoint whatever the file's `token_uri` says.

**Durations.** Every duration takes milliseconds, such as `50ms`.
