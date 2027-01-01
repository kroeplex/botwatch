# Timing: when a run ends

A **run** is one execution of `botwatch`. It waits for the first event, stays a
moment longer in case more follow, then exits. If nothing happens at all, it
gives up after a while and exits with no output.

Your agent starts [`botwatch wait`](agent-loop.md#the-command-that-waits), which does one
run after another until there's something to read. So it never sees a run that ended with
nothing.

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
do, since whatever comes later ends the next wait. For one source that chatters all
day, such as a log, leave the linger alone and give that source a
[`delay`](fewer-wakes.md#batch-a-busy-source-linger-or-delay) instead.

## When nothing happens

A run that reaches its `quiet_timeout` printed nothing, so there's nothing for the agent
to read. `botwatch wait` starts the next run at once, and the agent sleeps on. So for a
wait, the timeout only says how often botwatch tries [a source that
failed](#when-a-source-breaks) again, and how long your agent may sleep on what isn't worth
a wake at once: something it has been given before and hasn't acknowledged, or [threads that
had to make room](watch-set.md#let-threads-come-and-go). The default, 20 minutes, suits most.
A few hours is fine, but don't set days.

**Don't set seconds for a wait, either.** Each run reads every source afresh, so a short
timeout costs far more API calls, and Slack and GitHub allow only so many. And a run that
ends before a slow command has answered never hears from it, nor does the next. Set
minutes, and longer than your slowest source takes to answer.

Some agents are better off waking now and then all the same, to keep a prompt cache warm
or to check on something that botwatch can't see. That's a
[heartbeat](fewer-wakes.md#keep-the-prompt-cache-warm).

**To look once and carry on,** set `quiet_timeout: 10s` and do a plain run. It prints
everything that's new and exits. [`botwatch peek`](../cli.md#peek) is quicker, but stops at the
first thing it finds.

## How soon you hear about something

botwatch polls most sources, so an event waits for the next poll, and then for
the linger. With the defaults:

| Source | Looks every | So your agent wakes within about |
| --- | --- | --- |
| Slack, in a conversation active in the last 10 minutes | 10s | 15 seconds |
| Slack, in a quiet conversation | 30s | 35 seconds |
| Slack, with a [doorbell](sources/slack.md#the-doorbell) | as it's posted, at most every 10s | 5 to 15 seconds |
| GitHub pull request | 1m | a minute |
| File | 1s | 6 seconds |
| Git ref | 5s | 10 seconds |
| Command, polled | 1m | a minute, plus the command's own time |
| Google Cloud IAM | 1m | a minute |
| Command, streamed, and Pub/Sub | as it arrives | the linger |

Each source's `poll_interval` is [yours to change](../config.md#poll_interval).

## When a source breaks

Silence from a broken source looks like a quiet day. So a source that breaks ends the
wait too, as an event does:

- **A failure**, such as the bot being removed from a Slack channel, ends it at once.
  The run prints `botwatch.source_failed`, and stops watching that source. The next run
  tries it again.
- **An outage**, such as GitHub not answering, usually passes by itself. The run
  prints `botwatch.source_down` with `"wake":false`, keeps trying, and goes on
  waiting. If the source still can't be read after 30 minutes, it prints the record
  again, with `"wake":true`, and that ends the wait. If other sources have been down for
  almost as long, it prints theirs too, so that your agent hears of them all at once.

Each ends the wait once, and an outage that turns into a failure ends it once more. While
the source stays broken, runs go on reporting it, but with `"wake":false`, and they last
their whole quiet timeout. So a loop around botwatch doesn't spin, even if every source is
broken, and `botwatch wait` prints each such record only once. It ends a wait again only
if:

- **your agent didn't [acknowledge](delivery.md#acknowledge-what-youve-handled) the
  record.** It may have missed it, so the next run tells it once more. If it doesn't
  acknowledge that either, later runs don't end sooner for it, but mark what they report
  with `"replay":true`, until it does. `botwatch wait` then hands it over at the
  `quiet_timeout`.
- **the source worked, and then broke again.** Each source ends a wait at most once an
  hour for that, so one that comes and goes can't keep your agent busy.

This takes a [state file](delivery.md). Without `--state`, botwatch can't tell what's
new, and no failure ends the wait.

### While the computer is offline

A laptop without a network can't reach anything, but none of that is news. So the 30
minutes of an outage don't count the time offline, just as they don't count [the time
asleep](unattended.md#laptops-that-sleep). That goes for commands too, since many need
the network.

botwatch takes the computer to be offline while at least one Slack, GitHub, Pub/Sub or
Google Cloud IAM source couldn't connect at its last try, and no other got through at its
own in the last 15 minutes. An error from the service, or no answer once connected, counts
as getting through. While the computer looks offline:

- **A source that can't connect** doesn't wake your agent, however long that lasts.
- **Any other outage** wakes it once it has lasted 12 hours, not counting the time asleep,
  since it may have a cause of its own, such as a login that has expired. So a command
  that needs the network can wake your agent once, after 12 hours offline.

> [!NOTE]
> botwatch can't tell everything apart:
>
> - **A service that can't be connected to at all,** if it's the only one you watch, looks
>   the same as being offline. Runs print its `botwatch.source_down`, but always with
>   `"wake":false`, so your agent isn't woken for it.
> - **A [command that prints a token](install.md#tokens),** if it needs the network, looks
>   the same as one whose login has expired. If all your sources depend on it, nothing
>   shows that the computer is offline, and your agent is woken after 30 minutes.
> - **Commands, files and local git repositories** don't show it either. If you watch
>   nothing else, all the time awake counts.

### Check a fix with peek

After a fix, the next run won't say whether it worked, since a source that's still
failing is no longer news. To find out, stop the wait, and look:

```console
$ botwatch peek --config watch.yaml --state state.yaml
$ echo $?
1
```

[`peek`](../cli.md#peek) tries every source once. Status 1 means that it could read
them all. Status 4 comes with a line for each that still fails. At 0, it found an event
and stopped there, so it may not have got to the source you fixed.

[Troubleshooting](troubleshooting.md) says what to do about each failure.

## How a run can end

| Exit status | What happened | What to do |
| --- | --- | --- |
| 0 | There's something to read. Or, if you started a plain run, its `quiet_timeout` may have passed with nothing | Read the output, and wait again |
| 2 | A bad config, a missing token, or a state file it can't use. The reason is on stderr | Fix it. Running it again unchanged fails the same way |
| 3 | Only from a wait: your agent has one running already, or another agent has taken over the state file | Leave the other one waiting |
| 4 | Only from a wait: the process that it was for has ended | If your agent hasn't, wait again. If [it keeps happening](troubleshooting.md#exit-status-4-from-a-wait), botwatch took another process for your agent |
| 124 | Only from a wait: the [heartbeat](fewer-wakes.md#keep-the-prompt-cache-warm) that you asked for | Wait again |
| 130, 143 | Something stopped it: Ctrl-C, a `kill`, or a newer run on the same state file | If a newer run took over, leave that one waiting. Otherwise, wait again, unless you stopped it yourself |

Whatever the status, read what it printed before you acknowledge it. Nothing that you
haven't acknowledged is lost.

The `linger` doesn't count the time that [the computer is
asleep](unattended.md#laptops-that-sleep), and nor does a plain run's `quiet_timeout`. A
wait's goes by the clock.
