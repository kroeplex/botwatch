# CLI reference

```console
$ botwatch [run] --config CONFIG [--state STATE] [--ack SEQ]
$ botwatch add --config CONFIG slack CONVERSATION [--thread TS] [--start-after TS] [--[no-]discover-threads] [--poll-interval DURATION] [--active-poll-interval DURATION] [--active-window DURATION] [--edit-window DURATION] [--quiet-after DURATION] [--exclude RULE]…
$ botwatch defaults --config CONFIG TYPE [--reset] [--poll-interval DURATION] [--active-poll-interval DURATION] [--active-window DURATION] [--edit-window DURATION] [--[no-]discover-threads] [--quiet-after DURATION] [--exclude RULE]…
$ botwatch remove --config CONFIG KEY…
$ botwatch show --config CONFIG [--state STATE] [--json]
```

`run` is the default command, so `botwatch --config CONFIG` runs. Every command
takes `-h` for its own help, and `botwatch --version` prints the version.

**Exit status**, for every command:
- **0:** success. For `run`, a normal run, whether or not anything happened.
- **2:** a bad command line, config, state file or source, a file that
  couldn't be written, stdout's reader gone, or, for `run`, a state file
  another run has saved, reported on stderr.
- **130, 143:** `run` was stopped by SIGINT or SIGTERM. It closes its sources
  first.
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
| `--state STATE` | Where to keep how far each source got between runs, and the events written and not yet acknowledged. It's created if missing. Without it, every run starts each source from its `start_after`, or else from now, and nothing is written again. |
| `--ack SEQ` | Acknowledges the output up to and including the record with this `seq`, the last one the caller handled, before anything is written. `0` acknowledges nothing. A `SEQ` that's no longer buffered drops nothing more, and one never issued acknowledges nothing, with a warning on stderr. Needs `--state`. |

| Environment | Meaning |
| --- | --- |
| `SLACK_TOKEN` | The Slack token Slack sources read with. Required when any are configured. |
| `GITHUB_TOKEN` | The GitHub token GitHub sources read with. Required when any are configured. |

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
state file in a directory botwatch can't write to exits 2 before the run. A
state file that can't be saved exits 2 when it happens, as does one that
another run has saved since this one read or wrote it: only one run may use a
state file at a time.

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
```

Watches a Slack conversation's top level, or with `--thread` one thread in it,
or a GitHub pull request's comments, reviews, pushes and state changes. Prints
`added`, `updated` or `unchanged`, and the source's key.

| Option | Meaning |
| --- | --- |
| `CONVERSATION` | The conversation ID, such as `C0123456789`. |
| `PULL_REQUEST` | `OWNER/REPO#NUMBER`, such as `octo-org/octo-repo#26`, or the pull request's URL. |
| `--thread TS` | Slack only: the `ts` of the thread's first message, such as `1785600000.000200`. |
| `--start-after POSITION` | Where the source starts until a run has saved its state: the newest `ts` (Slack) or time such as `2026-08-01T16:00:00Z` (GitHub) the caller has read there, not that of its own reply, which can land after messages it hasn't seen. GitHub events in that second are reported again, and pushes are reported from the source's first run on. Without it, the source starts from the run that first watches it. |
| `--discover-threads`, `--no-discover-threads` | Slack only, for a conversation's top level: also announce a reply in any of its threads that no source watches, as `slack.thread_active`, or stop. Its `since` is the `--start-after` for a thread source that reads the reply. Unset, it falls back to the type's default (see `defaults`), or else off. |
| `--poll-interval DURATION` | How often to poll, such as `15s`; for Slack, while the conversation is quiet. Unset, it falls back to the type's default (see `defaults`), or else `30s` for Slack, `1m` for GitHub. |
| `--active-poll-interval DURATION` | Slack only: how often to poll while the conversation is active, if more often. Unset, it falls back likewise, or else `10s`. |
| `--active-window DURATION` | Slack only: how long a message keeps its conversation active, such as `5m`; `0s` keeps it quiet. Unset, it falls back likewise, or else `10m`. |
| `--edit-window DURATION` | Slack only: how long after a message's posting an edit to it is reported, as `slack.message_edited`, such as `5m`; `0s` reports none. Unset, it falls back likewise, or else `15m`. |
| `--quiet-after DURATION` | How long the source can go without events, such as `3d`, before a run that wakes reports it as `botwatch.source_quiet`, and again after each further `DURATION` since its last report, while it stays quiet. Unset, it falls back to the type's default, for a Slack thread or a GitHub pull request, or else it's never reported. |
| `--exclude RULE` | Events to skip, as a YAML mapping, such as `'{user: U0123BOT}'` or `"{text: '^\[op 1\]'}"`. Repeat it for more rules. See [Configuration](../README.md#configuration). |

For a source that's already watched, the options given replace its settings
and the rest are kept; `--exclude` replaces the whole list. To reset a source,
`remove` it and `add` it again. Its key is unchanged either way, so it keeps its
place in the state file. The config is created if it doesn't exist.

## `defaults`

```console
$ botwatch defaults --config CONFIG slack --exclude '{user: U0123BOT}'
updated defaults for slack
```

Sets the defaults for every source of a type, `slack` or `github`, and prints
`updated` or `unchanged`. A default poll interval, active poll interval,
active window or edit window applies to each source that doesn't set its own,
`--discover-threads` (or `--no-discover-threads`) applies to each Slack top
level that doesn't set its own, `--quiet-after` applies to each GitHub source,
and each Slack thread, that doesn't set its own, so a top level that
discovers threads is never reported quiet unless it sets its own, and default
exclude rules apply ahead of each source's own. As with `add`, the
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
and the doorbell, if any, then each source with the poll interval it runs at,
how long it reports edits, whether it discovers threads and after how long
it's reported quiet, its type's defaults applied, and, given the state, how
far it has got, with a discovering source's count of recorded threads, since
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
    "github": {"poll_interval": null, "exclude": [], "quiet_after": null}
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

A source's `config` is as it runs, so its `exclude` leads with its type's
default rules; don't repeat those in `add --exclude`. `state` is `null` for a
source with no saved state, or when no `--state` is given. A Slack state's
`reported` lists the messages it's still watching for edits, `threads` a
discovering source's records, the newest `ts` in each unwatched thread that
the caller has been told about, and `unchecked` the seeded threads whose
check is pending; each is left out when empty. `active` is when the source
was last active, `at`, and when it was last reported quiet, `reported`, left
out until it is, or `null` until a run has saved the source's activity.
`buffered` counts the events awaiting acknowledgement, and `oldest_buffered`
is the oldest, or `null`, with `"replayed": true` once a run that replayed it
has ended normally.
