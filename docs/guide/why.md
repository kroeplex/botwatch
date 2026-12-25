# Why wait instead of poll

An agent that should react to the outside world has to find out that something
happened. The usual way is to wake it every few minutes to look. It opens Slack,
opens the pull request, finds nothing, and goes back to sleep.

For a script, that's fine. For an agent it's expensive, because **every wake is a
full turn**: the model reads its whole context again, only to conclude that
there's nothing to do.

botwatch moves the looking out of the agent. A small process checks Slack,
GitHub and the rest, using no tokens at all, and the agent wakes only when there's
something to read.

## Is it for you?

**Yes, if** you run an agent that

- should answer people in Slack, see pull requests through, or react to CI,
  alerts, logs or other agents;
- keeps its context between events, as a Claude Code session does, or starts afresh
  for each one from a script;
- runs somewhere that can keep a process waiting: a laptop, a server, a
  container.

**No, if** you need

- Windows, or GitHub Enterprise Server. botwatch runs on macOS and Linux, and reads
  github.com;
- a hosted service, or something that works while your machine is off;
- an answer in milliseconds, or thousands of events a second. Expect
  [seconds to a minute](runs.md#how-soon-you-hear-about-something);
- exactly-once delivery. botwatch never loses an event it has seen, but it can
  [show you one twice](delivery.md).

## What polling costs

Take an agent with 100,000 tokens of context, polling every five minutes. That's
288 wakes and 28.8 million tokens read in a day. If 20 of those wakes find
something to do, the other 268 were wasted, and each of the 20 still came up to
five minutes late.

The same agent waiting with botwatch wakes those 20 times, plus 26 times for a
[heartbeat](runs.md#the-quiet-timeout-is-a-heartbeat) every 55 minutes, if you
want one: 4.6 million tokens, counting one read per wake.

<div data-widget="cost"></div>

Polling less often saves tokens too, and makes your agent slower to answer. Waiting
is how you get both.

**In money, it depends on your prompt cache,** which makes a re-read cheaper if it
comes soon enough after the last one. If yours lasts an hour, waiting saves about
as large a share of the cost as of the tokens. If it lasts five minutes, an agent
that polls often enough to keep it warm can even cost less than one that waits. [Match `quiet_timeout` to your prompt
cache](fewer-wakes.md#match-quiet_timeout-to-your-prompt-cache) helps you choose.

## What else you could use

| Instead of botwatch | It's the better choice when |
| --- | --- |
| **A timer**, such as cron or a scheduled prompt | The work itself is periodic, such as a morning summary. |
| **CI that starts an agent**, such as a GitHub Action | Each event can be handled from scratch, by an agent that needs no memory of the last one. |
| **A hosted agent in Slack or GitHub** | It already does the job you have in mind, and you don't need your own tools, context or machine behind it. |
| **A Slack bot framework, or a webhook server** | You need an answer within a second, or you're building a service for many users. With Slack's Socket Mode you don't even need a public endpoint. You'd write the queue, the catching up after downtime and the bridge to your agent yourself. |
| **Claude Code's [`/steward`](https://code.claude.com/docs/en/ship-command#start-a-watch-with-%2Fsteward)** | One pull request is all you want followed, until it's merged. |
| **An MCP server for Slack or GitHub** | You want the agent to read and post. Few can wake it, as [Claude Code's channels](https://code.claude.com/docs/en/channels) do, so the two go well together. |
| **`sleep` and a script that checks** | There's one thing to check, once. For more, you'd be writing the bookmarks, retries, rate limits and crash recovery that botwatch already has. |

## Try it

[Your first wait](first-wait.md) takes ten minutes and no accounts. If you'd
rather see where it leads, read [Connect your agent](agent-loop.md).
