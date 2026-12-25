# Managing the watch set

What an agent cares about changes as it works. It joins a Slack thread, opens a
pull request, finishes with both. Its **watch set**, the `sources` in the config,
should follow, and the agent can look after that itself with a few commands. They
check each change before saving it, so a typo can't break the config.

## Add, remove, show

```console
$ botwatch add --config watch.yaml slack C0123456789 --discover-threads
added slack:C0123456789
$ botwatch add --config watch.yaml github https://github.com/octo-org/octo-repo/pull/26
added github:octo-org/octo-repo#26
$ botwatch remove --config watch.yaml github:octo-org/octo-repo#26
removed github:octo-org/octo-repo#26
```

`add` creates the config if there isn't one, and prints the source's **key**. The
key is the source's name everywhere: `remove` takes it, and each line of output
carries it as `source`. Every type of source has
[its own `add`](../cli.md#add).

To change a setting, `add` the source again with the new value. Its other
settings and its place in the state file stay as they were.

`show` lists what's watched, how far botwatch has read, and when each source last
had something to say:

```console
$ botwatch show --config watch.yaml --state state.yaml
quiet_timeout 55m, linger 5s, ack explicit
  slack:C0123456789                    every 30s, 10s while active, edits within 15m, discovers threads  after 2026-08-05 20:00:00 UTC, 1 thread recorded, quiet since 2026-08-05 20:00:07 UTC
  slack:C0123456789/1785600000.000200  every 30s, 10s while active, edits within 15m  after 2026-08-01 16:02:03 UTC, quiet since 2026-08-01 16:02:05 UTC
  github:octo-org/octo-repo#26         every 1m  after 2026-08-05 18:20:41 UTC, quiet since 2026-08-05 18:20:46 UTC
no events awaiting acknowledgement
```

An agent reads `show --json` more easily. This lists the sources, longest quiet
first:

```console
$ botwatch show --config watch.yaml --state state.yaml --json \
    | jq -r '.sources | sort_by(.active.at)[] | "\(.active.at)  \(.key)"'
2026-08-01T16:02:05.120Z  slack:C0123456789/1785600000.000200
2026-08-05T18:20:46.210Z  github:octo-org/octo-repo#26
2026-08-05T20:00:07.514Z  slack:C0123456789
```

`add`, `remove` and `defaults` write the whole file back, which drops your
comments and formatting. If you want to keep those, edit the file by hand and
check it with `show`.

## Tell a new source where to start

A new source reports only what happens after its first run starts. To hear about
anything that arrives before then, say where the agent has read up to:

```console
$ botwatch add --config watch.yaml slack C0123456789 \
    --thread 1785600000.000200 --start-after 1785600060.000100
added slack:C0123456789/1785600000.000200
```

| The agent has | Pass as `--start-after` |
| --- | --- |
| read a Slack thread | the `ts` of the newest message it read |
| read a pull request | the time it read up to, such as `2026-08-01T16:00:00Z` |
| started a thread, or opened a pull request | that thread's own `ts`, or the time the pull request was created |

> [!WARNING]
> Don't pass the `ts` of the agent's own reply. If someone posted while the agent
> was writing, their message is older than the reply, and the agent never hears
> about it.

The agent's own reply is then reported too, unless you exclude it, as below.

## Set it once for every source

`defaults` applies a setting to every source of a type, including those the agent
adds later:

```console
$ botwatch defaults --config watch.yaml slack \
    --exclude '{bot_id: B0123BOT}' --quiet-after 3d
updated defaults for slack
```

This one skips the agent's own Slack messages, and reports threads that have gone
quiet. A source's own setting wins over a default, except that `exclude` rules
[add up](../config.md#defaults).

## Let threads come and go

A busy Slack channel has more threads than an agent should watch. With
`discover_threads` on the channel and `quiet_after` in the defaults, botwatch says
when to pick a thread up and when to drop it. It never changes the config itself.
The agent does that.

![A thread goes round between two states. While it isn't watched, a reply prints slack.thread_active, and the agent runs botwatch add. While it's watched, three days with no reply prints botwatch.source_quiet, and the agent runs botwatch remove.](../images/thread-life.svg)

**1. Someone replies** in a thread that isn't watched. The channel's source
announces it. This is the `event`, cut down to the fields that matter here:

```json
{"type":"slack.thread_active","conversation":"C0123456789","thread_ts":"1785600000.000200","since":"1785600000.000200"}
```

**2. The agent adds the thread,** with `since` as its `--start-after`, and starts
a new run. That run prints the reply itself.

```console
$ botwatch add --config watch.yaml slack C0123456789 \
    --thread 1785600000.000200 --start-after 1785600000.000200
added slack:C0123456789/1785600000.000200
```

An agent that means to answer in a thread should add it first. Its own reply is
announced like anyone else's, since `exclude` rules don't apply to announcements.

**3. The thread goes quiet.** After three days without a message, botwatch reports
it. The report has `"wake":false`: it waits for a run that something else wakes,
and comes last in its output. This is that line's `source` and `event.type`:

```json
{"source":"slack:C0123456789/1785600000.000200","type":"botwatch.source_quiet"}
```

**4. The agent removes it,** using `source` as the key, or keeps it if it's still
waiting for an answer there. A thread it keeps is reported again after three more
quiet days.

```console
$ botwatch remove --config watch.yaml slack:C0123456789/1785600000.000200
removed slack:C0123456789/1785600000.000200
```

**5. Someone replies after all,** and it starts again from step 1. `since` is then
the last message the agent was shown, so nothing in between is missed.

Because a reply brings a thread back, removing one is safe, with
[a limit for very old
threads](sources/slack.md#replies-in-threads-you-dont-watch). Pull requests have
no such announcement: remove one when it's
[merged or closed](../events.md#githubstate_changed), not because it's quiet.

## When a change takes effect

A run reads its config once, as it starts. An agent that changes its watch set
while it's awake has nothing more to do, since its next run sees the change.

If a run is already waiting, start another with the same `--config` and `--state`.
The newest run replaces the older one, which exits with status 143, and
[nothing is lost](delivery.md#one-run-at-a-time). Without that, the change waits
until the run ends, which can take the whole `quiet_timeout`.

Removing a source doesn't take back what it already reported. Those events are
printed again until you [acknowledge](delivery.md#acknowledge-what-youve-handled)
them.

## Instructions for your agent

Paste this beside [the instructions for the loop](agent-loop.md), with your own
paths:

```markdown
## What you watch

`watch.yaml` lists what wakes you. Keep it current with `botwatch add` and
`botwatch remove`. Don't edit the file.

- When you join a Slack thread, watch it:
  `botwatch add --config watch.yaml slack <conversation> --thread <thread_ts> --start-after <ts>`
  `<ts>` is the newest message you have read there, never your own reply. If you
  started the thread, it's the thread's own ts.
- When you open a pull request, watch it:
  `botwatch add --config watch.yaml github <owner/repo#number> --start-after <time it was created>`
- On `slack.thread_active`, decide whether the thread concerns you. If it does,
  add it, with the event's `since` as `--start-after`.
- On `botwatch.source_quiet`, remove that thread, unless you're still waiting for
  something there: `botwatch remove --config watch.yaml <source>`
- When a pull request is merged or closed, remove it, but not because it's quiet.
- A change takes effect when a run starts. If one is already waiting, start a new
  one. The old one exits with status 143, which you can ignore.
- To see what you watch: `botwatch show --config watch.yaml --state state.yaml --json`
```
