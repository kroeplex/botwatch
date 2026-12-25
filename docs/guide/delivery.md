# State, acks and replays

Your agent can crash, lose its memory or be switched off for a day, and still
hear about what happened. botwatch saves each event before it prints it, and
prints it again on every run until the agent says it's done with it.

It keeps two things in its **state file**:

- **A bookmark for each source.** How far botwatch has read there, so that the
  next run carries on from the same place.
- **A tray of events.** Everything it has printed that your agent hasn't
  acknowledged.

![Three runs in a row. The first prints an event, which goes into the tray, and the agent crashes before acting on it. The second run prints it again, and the agent acts. The third run starts with --ack, which takes the event out of the tray.](../images/delivery.svg)

`botwatch show` tells you what's in both. Here, botwatch has read a Slack
channel up to 16:02:03, and the message it found there is still in the tray:

```console
$ botwatch show --config watch.yaml --state state.yaml
quiet_timeout 55m, linger 5s, ack explicit
  slack:C0123456789  every 30s, 10s while active, edits within 15m  after 2026-08-01 16:02:03 UTC, quiet since 2026-08-01 16:02:05 UTC
1 event awaiting acknowledgement, the oldest seq 1785600200041: slack.message_posted from slack:C0123456789 at 2026-08-01 16:02:03 UTC
```

## Give every run the same state file

Pass `--state state.yaml` each time. botwatch creates the file. Keep it somewhere
that survives a restart, and [don't edit it](../cli.md#files).

Without `--state`, botwatch remembers nothing. Whatever happens between two runs
is missed, and nothing is printed again. That's fine for a single wait, but not
for a loop.

## Acknowledge what you've handled

Every line of output has a `seq`, a number that only goes up. Once your agent has
dealt with the output, it passes the last `seq` to its next run:

```console
$ botwatch --config watch.yaml --state state.yaml --ack 1785600200042
```

That clears the tray up to and including that event, whichever sources the events
came from.

- **Acknowledge an event once it's safe without botwatch**, which won't show it
  again. For an agent that starts afresh at every wake, that's when the work is
  done. For a session that saves its conversation, it's once the output has been
  read, so it can [wait while it works](agent-loop.md#claude-code).
- **Stopped halfway?** Pass the `seq` of the last event you finished. The rest
  come back.
- **Lost the number?** Leave `--ack` out. Nothing is cleared, and you see the
  whole tray.
- **Passing an old number is harmless.** It can't clear anything newer. You get no
  warning either, so if the same events keep coming back, check the number.

## Why you see the same event twice

Because nobody has acknowledged it. Here are three runs in a row without `--ack`:

```console
$ botwatch --config watch.yaml --state state.yaml \
    | jq -c '{seq, replay, wake, text: .event.text}'
{"seq":1785600200041,"replay":false,"wake":true,"text":"Is CI down?"}

$ botwatch --config watch.yaml --state state.yaml \
    | jq -c '{seq, replay, wake, text: .event.text}'
{"seq":1785600200041,"replay":true,"wake":true,"text":"Is CI down?"}

$ botwatch --config watch.yaml --state state.yaml \
    | jq -c '{seq, replay, wake, text: .event.text}'
{"seq":1785600200041,"replay":true,"wake":false,"text":"Is CI down?"}
{"seq":1785600200042,"replay":false,"wake":true,"text":"It's back."}
```

`replay` says that an earlier run printed this event. `wake` says whether it can
end the wait:

- The second run had nothing new, but it still ended after its `linger`, because
  **a replay wakes the agent once**.
- The third run printed the old message at once, then went on waiting until a new
  one arrived. From here on, the old one only rides along. With no new message,
  that run would have lasted the whole `quiet_timeout`.

So a run can print something and still have no news. Look for a line with
`"wake":true`.

One wake suits an agent that has lost its memory, to a restart or a compacted
context. It gets to look at what it may have missed, and isn't woken for it over
and over. Every run still prints it, though, and your agent pays to read
it, so do acknowledge.

## If your agent crashed

Start its loop again, without `--ack`. The first run prints what was still in the
tray, then whatever happened while the agent was down.

If it acknowledges events before it acts on them, as the [Claude Code
loop](agent-loop.md#claude-code) does, the tray may be empty. Those events are in
the saved conversation, so go back to it with `claude --continue`, and have the
agent finish what it was doing.

botwatch can't tell an agent that crashed before acting from one that crashed
right after. So when `replay` is true, have the agent check whether it already
did the work before it posts a reply or starts a deploy a second time.

## If a run was killed, or the laptop slept

**Killed:** nothing is lost, because each event is saved before it's printed.
This run got a `kill -9` right after printing. Another message arrived while
nothing was running, and the next run printed both:

```console
$ botwatch --config watch.yaml --state state.yaml \
    | jq -c '{seq, replay, wake, text: .event.text}'
{"seq":1785600200041,"replay":true,"wake":true,"text":"Is the build stuck?"}
{"seq":1785600200042,"replay":false,"wake":true,"text":"Never mind, it passed."}
```

**Slept:** the run pauses with the machine and carries on afterwards. Its next
poll picks up what happened in the meantime. See
[Running unattended](unattended.md).

## Lost events: what can still slip past

A bookmark helps only while the source can still show what came after it. Each
kind has something it can't show later:

| Source | What you can miss |
| --- | --- |
| [Slack](sources/slack.md) | A message deleted before botwatch read it. An edit made more than 15 minutes after the message, unless you raise [`edit_window`](../config.md#slack). |
| [GitHub](sources/github.md) | Pushes from before the source's first run. Several pushes between two polls arrive as one. |
| [File](sources/file.md) | Lines that were truncated or rotated away before botwatch read them. |
| [Git](sources/git.md) | All but the newest 100, when more commits land at once. botwatch tells you how many it left out. |
| [Command, polled](sources/command.md) and [IAM](sources/google-cloud.md) | A change that was undone before the next poll. |
| [Command, streamed](sources/command.md) | Whatever your command can't print again when it's restarted. |
| [Pub/Sub](sources/google-cloud.md) | Messages older than the subscription keeps. |

What botwatch promises is **at least once**. The same event can come twice, so if
acting twice would hurt, remember the pairs of `source` and `event.id` you've
handled, and skip those. If you ever delete the state file, forget the pairs
too, because [some ids start over](../events.md#duplicates).

## Skip the acks with `ack: exit`

```yaml
ack: exit
```

With this in the config, a run that ends normally clears its own tray, and you
never pass `--ack`. It suits a script that puts the output somewhere safe at once,
such as a queue, and an agent that can afford to miss something.

What you give up is the crash above. If the agent dies after the run has exited
and before it acts, the event is gone. A run that was killed clears nothing, so
its events still come back.

## Where a new source starts

A new source starts from now, meaning the first run that watches it. That leaves
a gap: your agent reads a thread, adds it, starts a run, and never hears about a
reply that arrived in between.

`start_after` closes the gap. Give it the last message the agent has read:

```console
$ botwatch add --config watch.yaml slack C0123456789 \
    --thread 1785600000.000200 --start-after 1785600060.000100
added slack:C0123456789/1785600000.000200
```

The first run then prints every reply after that one.
[Managing the watch set](watch-set.md#tell-a-new-source-where-to-start) says which
position to give, and the
[reference](../config.md#start_after) what each source takes.

Once a source has a bookmark, `start_after` is ignored. It counts again if you
delete the state file, and then you'll see old events a second time.

## One run at a time

A run locks its state file. Start another on the same file and **the newest
wins**: the older run stops with exit status 143 and no message, and the new one
carries on from its bookmarks and tray.

So you can always start a run without checking for an old one, and that's also how
you [apply a config change](watch-set.md#when-a-change-takes-effect). But two
agents that share a state file will keep stopping each other. Give each
[its own](many-agents.md).
