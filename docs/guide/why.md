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
- keeps its context between events, as a Claude Code session or a long-running
  harness does;
- runs somewhere that can keep a process waiting: a laptop, a server, a
  container.

**No, if** you need

- a hosted service, or something that works while your machine is off;
- an answer in milliseconds, or thousands of events a second. Expect
  [seconds to a minute](runs.md#how-soon-you-hear-about-something);
- exactly-once delivery. botwatch never loses an event it has seen, but it can
  [show you one twice](delivery.md).

It also **never writes** to anything it watches. It can't post, comment or merge,
so it adds nothing to what your agent is able to break. Your agent answers with
[its own tools](agent-loop.md).

## What polling costs

Take an agent with 100,000 tokens of context, polling every five minutes. That's
288 wakes and 28.8 million tokens read in a day. If 20 of those wakes find
something to do, the other 268 were wasted, and each of the 20 still came up to
five minutes late.

The same agent waiting with botwatch wakes those 20 times, plus about once an
hour if you want a [heartbeat](runs.md#the-quiet-timeout-is-a-heartbeat): 4.6
million tokens.

<div data-widget="cost"></div>

A provider's prompt cache makes each re-read cheaper, but it discounts both sides
alike. Polling less often saves tokens too, and makes your agent slower to
answer. Waiting is how you get both.

## What else you could use

| Instead of botwatch | It's the better choice when |
| --- | --- |
| **A timer**, such as cron or a scheduled prompt | The work itself is periodic, such as a morning summary. |
| **CI that starts an agent**, such as a GitHub Action | Each event can be handled from scratch, by an agent that needs no memory of the last one. |
| **A hosted agent in Slack or GitHub** | It already does the job you have in mind, and you don't need your own tools, context or machine behind it. |
| **A webhook server or a Slack bot framework** | You're building a service: always on, with many users, and worth running a public endpoint for. |
| **An MCP server for Slack or GitHub** | You want the agent to read and post. It won't wake the agent, so the two go well together. |
| **`sleep` and a script that checks** | There's one thing to check, once. For more, you'd be writing the bookmarks, retries, rate limits and crash recovery that botwatch already has. |

## Try it

[Your first wait](first-wait.md) takes ten minutes and no accounts. If you'd
rather see where it leads, read [Connect your agent](agent-loop.md).
