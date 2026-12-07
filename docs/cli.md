# CLI reference

```console
$ botwatch [run] --config CONFIG [--state STATE] [--ack SEQ]
$ botwatch add --config CONFIG slack CONVERSATION [--thread TS] [--start-after TS] [--[no-]discover-threads] [--poll-interval DURATION] [--active-poll-interval DURATION] [--active-window DURATION] [--edit-window DURATION] [--quiet-after DURATION] [--exclude RULE]…
$ botwatch add --config CONFIG github PULL_REQUEST [--start-after TIME] [--poll-interval DURATION] [--quiet-after DURATION] [--exclude RULE]…
$ botwatch add --config CONFIG file PATH [--include FIELD=PATTERN]… [--field PATH]… [--max-line BYTES] [--start-after OFFSET] [--poll-interval DURATION] [--delay DURATION] [--quiet-after DURATION]
$ botwatch add --config CONFIG git REPO --ref REF [--start-after SHA] [--poll-interval DURATION] [--delay DURATION] [--quiet-after DURATION]
$ botwatch add --config CONFIG pubsub SUBSCRIPTION [--topic TOPIC] [--include FIELD=PATTERN]… [--field PATH]… [--max-message BYTES] [--start-after TIME] [--delay DURATION] [--quiet-after DURATION]
$ botwatch defaults --config CONFIG TYPE [--reset] [--poll-interval DURATION] [--active-poll-interval DURATION] [--active-window DURATION] [--edit-window DURATION] [--[no-]discover-threads] [--delay DURATION] [--max-message BYTES] [--quiet-after DURATION] [--exclude RULE]…
$ botwatch remove --config CONFIG KEY…
$ botwatch show --config CONFIG [--state STATE] [--json]
```

`run` is the default command, so `botwatch --config CONFIG` runs. Every command
takes `-h` for its own help, and `botwatch --version` prints the version.

**Exit status**, for every command:
- **0:** success. For `run`, a normal run, whether or not anything happened.
- **2:** a bad command line, config, state file or source, a file that
  couldn't be written, stdout's reader gone, or, for `run`, a state file
  another run has saved, or whose lock another run held on to, reported on
  stderr.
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

File and git sources need no token. Pub/Sub sources, like the doorbell, use
Application Default Credentials, and need botwatch's `pubsub` extra: without
it, a run exits 2.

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
that another run has saved since this one read or wrote it.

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
```

Watches a Slack conversation's top level, or with `--thread` one thread in it,
a GitHub pull request's comments, reviews, pushes and state changes, the
records appended to a JSON-lines file, the commits that land on a ref of a
local git repository, or the messages on a Pub/Sub subscription. Prints `added`, `updated` or `unchanged`, and the
source's key.

| Option | Meaning |
| --- | --- |
| `CONVERSATION` | The conversation ID, such as `C0123456789`. |
| `PULL_REQUEST` | `OWNER/REPO#NUMBER`, such as `octo-org/octo-repo#26`, or the pull request's URL. |
| `PATH` | The JSON-lines file, made absolute and normalized without resolving symlinks. It needn't exist yet. |
| `REPO` | The local repository, made absolute and normalized. |
| `SUBSCRIPTION` | The Pub/Sub subscription's full name, such as `projects/my-project/subscriptions/alerts`. Use one of your own: callers sharing one split its messages. |
| `--topic TOPIC` | Pub/Sub only: the topic's full name, such as `projects/app-project/topics/alerts`, to create a missing subscription on, which an existing one must then be attached to. Without it, a missing subscription fails the source. |
| `--thread TS` | Slack only: the `ts` of the thread's first message, such as `1785600000.000200`. |
| `--ref REF` | Git only, and required: the ref to watch, such as `main`, which is resolved to its full name, `refs/heads/main`, with `git rev-parse --symbolic-full-name`. A name starting `refs/` is kept as it is, so it can name a ref that doesn't exist yet. |
| `--start-after POSITION` | Where the source starts until a run has saved its state: the newest `ts` (Slack) or time such as `2026-08-01T16:00:00Z` (GitHub) the caller has read there, not that of its own reply, which can land after messages it hasn't seen; a byte offset in the file, where one inside a line moves to the next line (file); the full SHA of the commit last read (git); or a time (Pub/Sub), to report the messages published from then on that the subscription still holds. GitHub events in that second are reported again, and pushes are reported from the source's first run on. Without it, the source starts from the run that first watches it: at the end of the file, or at the beginning of one that appears, or at the ref's commit. |
| `--include FIELD=PATTERN` | File and Pub/Sub only: report only the records whose `FIELD`, a dotted path such as `message.stop_reason`, matches `PATTERN`, a regular expression, in full. For Pub/Sub, a record is the message's view, `{"attributes": …, "data": …}`, so a path starts `attributes.` or `data.`. Repeat it to narrow one rule: every `FIELD` must match. It's split on the first `=`. More than one rule, of which a record must match any, needs the config. A Pub/Sub message that matches no rule is acknowledged and dropped, and one whose payload can't be reported is reported whatever the rules say. |
| `--field PATH` | File and Pub/Sub only: keep just this field of each record reported, a dotted path, nested as it was. Repeat it for more. Without it, the whole record is kept. |
| `--max-line BYTES` | File only: the longest line read; longer ones are skipped with a warning. Unset, it's `1048576`. |
| `--max-message BYTES` | Pub/Sub only: the largest payload decoded; a larger one is reported with `data: null` and an `error`. Unset, it falls back to the type's default, or else `1048576`. |
| `--discover-threads`, `--no-discover-threads` | Slack only, for a conversation's top level: also announce a reply in any of its threads that no source watches, as `slack.thread_active`, or stop. Its `since` is the `--start-after` for a thread source that reads the reply. Unset, it falls back to the type's default (see `defaults`), or else off. |
| `--poll-interval DURATION` | Not for Pub/Sub, which pulls: how often to poll, such as `15s`; for Slack, while the conversation is quiet. Unset, it falls back to the type's default (see `defaults`), or else `30s` for Slack, `1m` for GitHub, `1s` for a file, `5s` for git. |
| `--delay DURATION` | File, git and Pub/Sub only: hold what the source finds, and report it this long after the first, with whatever it finds meanwhile, such as `60s`, so a busy source wakes the caller at most once per `DURATION`. New events never move the deadline, which outlives the run. Unset, it falls back to the type's default, or else `0s`, which reports at once. |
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
`git` or `pubsub`, and prints `updated` or `unchanged`. A default poll
interval, active poll interval, active window, edit window, delay or largest
Pub/Sub payload applies to each source that doesn't set its own,
`--discover-threads` (or `--no-discover-threads`) applies to each Slack top
level that doesn't set its own, `--quiet-after` applies to each GitHub, file,
git and Pub/Sub source, and each Slack thread, that doesn't set its own, so a top
level that discovers threads is never reported quiet unless it sets its own,
and default exclude rules apply ahead of each Slack or GitHub source's own.
File and git defaults take only `--poll-interval`, `--delay` and
`--quiet-after`, and Pub/Sub defaults only `--delay`, `--max-message` and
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
and the doorbell, if any, set through the `doorbell` key or as a ring source,
with its subscription, its topic, if any, and its safety net, then each
source with the poll interval it runs at, or for a Pub/Sub source `pulled`
and the topic it's created on, if any, how long it reports edits, whether
it discovers threads, its delay, and after how long it's reported quiet, its
type's defaults applied, and, given the state, how far it has got, such as
`at byte 1234, 1 rewind` for a file, `at
1a2b3c4d5e6f` for a git ref, or `from 2026-08-01 16:00:00 UTC, 3 seen lately`
for a subscription, with when it started holding events, if it is,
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
    "pubsub": {"delay": null, "max_message": null, "quiet_after": null}
  },
  "doorbell": null,
  "ring": null,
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

`doorbell` is the `doorbell` key as written, and `ring` the doorbell as it
runs, a ring source with `type`, `subscription`, `topic`, `rings` and
`safety_net`, from either form, or `null` without one. A source's `config` is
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
with when, are as the design describes for
[files](design.md#the-file-source), [git](design.md#the-git-source) and
[Pub/Sub](design.md#the-pubsub-source); `seen` is left out while empty, and
`held_since`, and a file's `device`, `inode`, hashes and `pending_rewind`, are
left out while unset. `active` is when the source
was last active, `at`, and when it was last reported quiet, `reported`, left
out until it is, or `null` until a run has saved the source's activity.
`buffered` counts the events awaiting acknowledgement, and `oldest_buffered`
is the oldest, or `null`, with `"replayed": true` once a run that replayed it
has ended normally.
