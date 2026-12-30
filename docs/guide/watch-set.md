# Managing the watch set

What an agent cares about changes as it works. It joins a Slack thread, opens a
pull request, finishes with both. Its **watch set**, the `sources` in the config,
should follow, and the agent can look after that itself with a few commands. They
check each change before saving it, so a typo can't break the config. The
[instructions for Claude Code](agent-loop.md#claude-code) tell it when to use them.

## Add, remove, show

```console
$ botwatch add --config watch.yaml slack C0123456789
added slack:C0123456789
$ botwatch add --config watch.yaml github \
    https://github.com/octo-org/octo-repo/pull/26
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
  slack:C0123456789                    every 30s, 10s while active, edits within 15m  after 2026-08-05 20:00:00 UTC, quiet since 2026-08-05 20:00:07 UTC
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

A new source reports only what happens after the first run that can read it. To hear
about anything that arrives before then, say where the agent has read up to:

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

You can't list a Slack channel's threads in advance. With `follow_threads`, you don't
have to. When someone replies in a thread, botwatch starts watching it, and once the
thread has been quiet for a week, it stops:

```yaml
sources:
  - type: slack
    conversation: C0123456789
    follow_threads: {}
```

`botwatch add --config watch.yaml slack C0123456789 --follow-threads` writes that for you.

Your agent hears each reply, and has nothing to look after. Its own replies don't wake
it, as long as it [excludes them](sources/slack.md#dont-wake-yourself). botwatch doesn't
change the config. To see which threads it's following, use `show` with `--state`:

```console
$ botwatch show --config watch.yaml --state state.yaml
quiet_timeout 55m, linger 5s, ack explicit
  slack:C0123456789                    every 30s, 10s while active, edits within 15m, follows threads  after 2026-08-05 20:00:00 UTC, quiet since 2026-08-05 20:00:07 UTC
  slack:C0123456789/1785600000.000200  followed  after 2026-08-01 16:02:03 UTC
no events awaiting acknowledgement
```

Three settings are worth a thought:

- **`quiet_after`,** a week by default. A reply brings a dropped thread back, but only while
  the thread's first message is among the channel's newest 200, unless you have a
  [doorbell](sources/slack.md#the-doorbell). In a busy channel, make it longer than the
  longest silence you'd want to hear the end of.
- **`exclude`,** for threads to leave alone, such as a daily standup's, or
  [another agent's](many-agents.md#give-each-conversation-one-owner). It looks at a
  thread's first message.
- **`limit`,** if the channel is busy. A thread whose first message is no longer among the
  channel's newest 200 costs Slack calls of its own, so botwatch follows only so many of
  those at once. Past the limit, the one that's been quiet for longest makes room.

A thread that makes room might be one your agent is still waiting on. So botwatch says which
it was, and that ends the agent's wait, by the next
[`quiet_timeout`](runs.md#when-nothing-happens) at the latest. Tell your agent what to do
about it:

```text
- `slack.threads_dropped`: botwatch no longer watches these threads. If you're
  waiting for an answer in one, add it, and start it after its `since`.
```

[The reference](../config.md#follow_threads) has the rest. A thread that must never be
dropped can have a source of its own, as above.

**When not to.** Your agent is woken for every thread in the channel. If most of them
aren't its business, let it choose, or follow only [its own](#hear-replies-to-your-own-posts).

### Hear replies to your own posts

An agent that posts updates in a shared channel wants the answers to them, and not the rest of
the channel. Skip whatever the channel itself reports, and follow only the threads that
the agent opened:

```yaml
sources:
  - type: slack
    conversation: C0123456789
    exclude:
      - top_level: true
      - text: '^\[op k4m2p\]'
    follow_threads:
      exclude:
        - unless: {text: '^\[op k4m2p\]'}
```

Here, the agent starts whatever it posts with `[op k4m2p]`, and the second rule keeps its own
replies from waking it. If it has a Slack account of its own, use `user: U0123BOT` in both
places instead. There's nothing to add after a post, and nothing to remove once its thread
is done. Since most updates never get an answer, that beats giving each post a source of its
own.

**A late answer can be missed.** Without a [doorbell](sources/slack.md#the-doorbell), once a
post has left the channel's newest 200 messages, the agent doesn't hear the first reply to
it, nor one after its thread has been quiet for a week. In a busy channel, that can be
within a day or two. So give a post its own source if its answer may come late, or make
[`quiet_after`](../config.md#follow_threads) longer if threads there pause for long.

To hear posts that mention the agent too, and the replies to them, make an exception for them
in both places. The first rule becomes `{top_level: true, unless: {text: '<@U0123BOT>'}}`, and
the last `{unless: [{text: '^\[op k4m2p\]'}, {text: '<@U0123BOT>'}]}`.

Posts that are skipped still make the channel active, so it's polled every 10 seconds while
others talk. If many agents share a token, set `active_window: 0s`, or [add a
doorbell](sources/slack.md#the-doorbell).

### Choose which threads to join

With `discover_threads` on the channel and `quiet_after` in the defaults, botwatch says
when a thread comes alive and when it has gone quiet. The agent decides what to do, and
changes the config itself.

![A thread goes round between two states. While it isn't watched, a reply prints slack.thread_active, and the agent runs botwatch add. While it's watched, three days with no reply prints botwatch.source_quiet, and the agent runs botwatch remove.](../images/thread-life.svg)

**1. Someone replies** in a thread that isn't watched. The channel's source
announces it. This is the `event`, cut down to the fields that matter here:

```json
{
  "type": "slack.thread_active",
  "conversation": "C0123456789",
  "thread_ts": "1785600000.000200",
  "since": "1785600000.000200"
}
```

**2. The agent adds the thread,** with `since` as its `--start-after`. Its wait then
prints the reply itself.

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

**To set this up,** turn both on, and tell your agent what to do:

```console
$ botwatch add --config watch.yaml slack C0123456789 --discover-threads
updated slack:C0123456789
$ botwatch defaults --config watch.yaml slack --quiet-after 3d
updated defaults for slack
```

```text
- `slack.thread_active`: someone wrote in a thread you don't watch. The `user`,
  `text` and `also_has` are from its first message, not the new one. Unless it
  can't concern you, add the thread, and start it after the event's `since`. If
  a thread is announced twice, use the earlier `since`.
- `botwatch.source_quiet`: remove that thread, unless you're waiting for an
  answer.
```

While the channel is watched with `discover_threads`, a reply brings a thread back,
so removing one is safe, with
[a limit for very old
threads](sources/slack.md#replies-in-threads-you-dont-watch). Pull requests have
no such announcement: remove one when it's
[merged or closed](../events.md#githubstate_changed), not because it's quiet.

## When a change takes effect

[`botwatch wait`](agent-loop.md#the-command-that-waits) looks at the config every second.
When it changes, the wait goes on with the new one, without waking the agent. If it has
just seen an event, it finishes with that first, and the agent's next wait has the change.
So the agent can change what it watches at any time.

- **What you add counts within seconds,** or within 30 if you've just taken something out.
  If you keep making changes, they're taken together every 30 seconds. Each time, the wait looks at every source afresh, and Slack
  allows only so many calls. To miss nothing meanwhile, [say where a new source
  starts](#tell-a-new-source-where-to-start).
- **What you take out goes on for 30 seconds.** Letting go of a source means forgetting how
  far it got. So a source that's back by then, such as one you remove and add again to
  change it, goes on as if nothing had happened.
- **It doesn't matter who makes the change:** `botwatch add`, an editor, or a script of
  yours. But a script that generates the config should write another file and rename it, as
  `botwatch add` does:

  ```bash
  ./make-config.sh > watch.yaml.new && mv watch.yaml.new watch.yaml
  ```

  Written straight into `watch.yaml`, a config can be read half finished.
- **If the config is broken or gone,** and stays so for 5 seconds, the wait exits 2 and
  says why. It would be watching something else than you think. The same goes if the disk
  it's on stops answering.
- **While the agent is awake,** this order wastes nothing: read the output, change the
  watch set, start the next wait, and then act.

**A plain `botwatch` run** reads its config once, as it starts. To apply a change, start
another with the same `--config` and `--state`. The newest run replaces the older one,
which exits with status 143, and [nothing is lost](delivery.md#one-run-at-a-time).

Removing a source doesn't take back what it already reported. Those events are
printed again until you [acknowledge](delivery.md#acknowledge-what-youve-handled)
them.
