# Timing: when a run ends

A **run** is one execution of `botwatch`. It waits for the first event, stays a
moment longer in case more follow, then exits. If nothing happens at all, it
gives up after a while and exits with no output.

![Two timelines. When something happens, the run waits until the first event, collects for the linger, and exits having printed every event it saw. When nothing does, it waits for the whole quiet timeout and exits, printing nothing.](../images/run.svg)

Two settings at the top of the config decide the timing:

```yaml
quiet_timeout: 55m   # how long to wait for a first event
linger: 5s           # how much longer to collect after it
```

<div data-widget="runs"></div>

## The linger turns a burst into one wake

People send three short messages rather than one long one. CI reports a dozen
checks at once. Without a linger, your agent would wake for the first and find
the rest waiting when it came back.

The linger is counted from the first event, and later events don't extend it. A
busy conversation can't keep a run open: with `linger: 5s`, your agent hears
about the first event five seconds after botwatch sees it, however much follows.

Five seconds, the default, suits people typing. Raise it to 20 or 30 seconds if
your agent keeps waking to half a thought. If it
[starts its next wait before it acts](agent-loop.md#claude-code), one second will
do, since whatever comes later ends that wait instead. For one source that chatters all day,
such as a log, leave the linger alone and give that source a
[`delay`](fewer-wakes.md) instead.

## The quiet timeout is a heartbeat

A run that ends quietly printed nothing, so there's nothing for the agent to
read. The timeout is there for two reasons:

- **It can keep a prompt cache warm.** If your model provider caches a prompt for an
  hour, waking every 55 minutes costs a cheap cached turn, and saves an expensive
  uncached one if something happens [soon
  enough](fewer-wakes.md#match-quiet_timeout-to-your-prompt-cache).
- **It gives the agent a moment to look up.** It can check on what botwatch
  can't see, such as a job it started an hour ago.

If you need neither, have your loop run botwatch again without waking the agent,
as the loops in [Connect your agent](agent-loop.md) do. The default is 20 minutes.
There's no harm in a few hours, but not in days: a run reports a source that has
failed only as it ends, and it goes on using the config and the tokens it started
with.

## How soon you hear about something

botwatch polls most sources, so an event waits for the next poll, and then for
the linger. With the defaults:

| Source | Looks every | So your agent wakes within about |
| --- | --- | --- |
| Slack, in a conversation active in the last 10 minutes | 10s | 15 seconds |
| Slack, in a quiet conversation | 30s | 35 seconds |
| Slack, with a [doorbell](sources/slack.md#the-doorbell) | as it's posted, 10s apart at most | 5 to 15 seconds |
| GitHub pull request | 1m | a minute |
| File | 1s | 6 seconds |
| Git ref | 5s | 10 seconds |
| Command, polled | 1m | a minute, plus the command's own time |
| Command, streamed, and Pub/Sub | as it arrives | the linger |

Each source's `poll_interval` is [yours to change](../config.md#poll_interval).

## What doesn't end the wait

Some things are worth printing, but not worth waking for:

- **A source that breaks**, such as a Slack channel the bot was removed from. It
  prints `botwatch.source_failed`, and the other sources go on being watched.
- **An outage**, such as GitHub not answering. It prints `botwatch.source_down`,
  and the source recovers by itself.
- **Something you excluded.** It isn't printed at all.

If every source breaks, the run still lasts the whole quiet timeout. A loop
around botwatch therefore never spins, however wrong things go.
[Troubleshooting](troubleshooting.md) says what to do about each failure.

## How a run can end

| Exit status | What happened | What to do |
| --- | --- | --- |
| 0 | A normal run, with or without output | Read the output, if any, and run it again |
| 2 | A bad config, a missing token, or a state file it can't use. The reason is on stderr | Fix it. Running it again unchanged fails the same way |
| 130, 143 | Something stopped it: Ctrl-C, a `kill`, or a newer run on the same state file | Nothing is lost. If a newer run took over, leave that one waiting |

Both clocks stop while the computer is asleep. A laptop closed for the night
halfway through a 55-minute wait has the other half left in the morning, and
hears about whatever happened overnight at its first poll. See
[Running unattended](unattended.md) for machines that sleep.
