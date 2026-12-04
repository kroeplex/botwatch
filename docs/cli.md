# CLI reference

```console
$ botwatch [run] --config CONFIG [--state STATE]
$ botwatch add --config CONFIG slack CONVERSATION [--thread TS] [--start-after TS] [--[no-]discover-threads] [--poll-interval DURATION] [--active-poll-interval DURATION] [--active-window DURATION] [--edit-window DURATION] [--exclude RULE]…
$ botwatch defaults --config CONFIG TYPE [--reset] [--poll-interval DURATION] [--active-poll-interval DURATION] [--active-window DURATION] [--edit-window DURATION] [--[no-]discover-threads] [--exclude RULE]…
$ botwatch remove --config CONFIG KEY…
$ botwatch show --config CONFIG [--state STATE] [--json]
```

`run` is the default command, so `botwatch --config CONFIG` runs. Every command
takes `-h` for its own help, and `botwatch --version` prints the version.

**Exit status**, for every command:
- **0:** success. For `run`, a normal run, whether or not anything happened.
- **2:** a bad command line, config, state file or source, or a file that
  couldn't be written, reported on stderr.
- **Anything else:** botwatch itself crashed. No file it was writing is left
  half-written.

## `run`

```console
$ botwatch [run] --config CONFIG [--state STATE]
```

Waits until something happens at a configured source, then writes the events to
stdout as JSON lines, saves the state, and exits.

| Option | Meaning |
| --- | --- |
| `--config CONFIG` | A YAML (or JSON) file naming the sources to watch. See [Configuration](../README.md#configuration). |
| `--state STATE` | Where to keep how far each source got between runs. It's created if missing. Without it, every run starts each source from its `start_after`, or else from now. |

| Environment | Meaning |
| --- | --- |
| `SLACK_TOKEN` | The Slack token Slack sources read with. Required when any are configured. |
| `GITHUB_TOKEN` | The GitHub token GitHub sources read with. Required when any are configured. |

The config is read once, as the run starts, so a source added during a run is
first watched by the next one. Without a `start_after`, it starts from that
run's start.

A bad config or state file, a missing token, or a state file in a directory
botwatch can't write to exits 2 before the run. A state file that can't be
saved after it also exits 2, and the next run repeats this one's events. If
botwatch crashes, the state file is left as it was, so the next run repeats
rather than skips.

**Output.** stdout carries only JSON lines, one event each. See
[Output](../README.md#output). Diagnostics and retries are logged to stderr.

## `add`

```console
$ botwatch add --config CONFIG slack CONVERSATION [--thread TS] [--start-after TS] [--[no-]discover-threads] [--poll-interval DURATION] [--active-poll-interval DURATION] [--active-window DURATION] [--edit-window DURATION] [--exclude RULE]…
added slack:C0123456789/1785600000.000200
$ botwatch add --config CONFIG github PULL_REQUEST [--start-after TIME] [--poll-interval DURATION] [--exclude RULE]…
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
level that doesn't set its own, and default exclude rules apply ahead of each
source's own. As with `add`, the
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
stderr and isn't an error. The next run drops their entries from the state file.
A removed thread's position first seeds its conversation's top level, if that
discovers threads, so a reply posted in the meantime is still announced.

`add`, `defaults` and `remove` rewrite the config atomically, keeping just the
settings it gives, so comments and formatting in it are lost. A `.json` config stays JSON.
They hold a lock on its directory, so edits made at the same time all land.

## `show`

```console
$ botwatch show --config CONFIG [--state STATE] [--json]
quiet_timeout 55m, linger 5s
  slack:C0123456789                    every 30s, 10s while active, edits within 15m, discovers threads  after 2026-08-01 16:02:03 UTC, 12 threads recorded
  slack:C0123456789/1785600000.000200  every 15s, 10s while active, edits within 15m  starts from now on its next run
In state.yaml but no longer configured, dropped on the next run:
  slack:C0OLD
```

Validates the config, and the state file if given, and lists the defaults set
and the doorbell, if any, then each source with the poll interval it runs at,
how long it reports edits and whether it discovers threads, its type's
defaults applied, and, given the state, how far it has got, with a
discovering source's count of recorded threads. It also
lists state entries for sources no longer configured. A state file that
doesn't exist yet is noted on stderr.

With `--json` it prints one JSON object instead:

```json
{
  "quiet_timeout": "55m",
  "linger": "5s",
  "defaults": {
    "slack": {"poll_interval": null, "exclude": [{"user": "U0123BOT", "bot_id": null, "username": null, "text": null}], "active_poll_interval": null, "active_window": null, "edit_window": null, "discover_threads": null},
    "github": {"poll_interval": null, "exclude": []}
  },
  "doorbell": null,
  "sources": [
    {
      "key": "slack:C0123456789",
      "config": {"type": "slack", "conversation": "C0123456789", "thread_ts": null, "poll_interval": "30s", "active_poll_interval": "10s", "active_window": "10m", "edit_window": "15m", "exclude": [{"user": "U0123BOT", "bot_id": null, "username": null, "text": null}], "start_after": null, "discover_threads": true},
      "state": {"type": "slack", "after": "1785600123.000100", "reported": {"1785600123.000100": null}, "threads": {"1785600123.000100": "1785600123.000100"}}
    }
  ],
  "unconfigured_state": ["slack:C0OLD"]
}
```

A source's `config` is as it runs, so its `exclude` leads with its type's
default rules; don't repeat those in `add --exclude`. `state` is `null` for a
source with no saved state, or when no `--state` is given. A Slack state's
`reported` lists the messages it's still watching for edits, `threads` a
discovering source's records, the newest `ts` in each unwatched thread that
the caller has been told about, and `unchecked` the seeded threads whose
check is pending; each is left out when empty.
