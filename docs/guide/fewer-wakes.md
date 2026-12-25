# Keeping wakes few and useful

Waiting is free, and waking isn't: every wake is a turn over your agent's whole
context. Here's how to make each one worth it, in the order to try. Start by counting, since that tells you
which of the rest you need.

## See what woke you

Have [your loop](agent-loop.md) save each run's output in a file of its own:

```bash
mkdir -p wakes
botwatch --config watch.yaml --state state.yaml --ack "$ack" \
  > "wakes/$(date +%s).jsonl"
```

A day later, count how many wakes each source and type of event had a part in:

```console
$ jq -r 'select(.wake) | "\(input_filename)\t\(.source)\t\(.event.type)"' \
    wakes/*.jsonl | sort -u | cut -f 2- | sort | uniq -c | sort -rn
      8 slack:C0123456789	slack.message_posted
      2 github:octo-org/octo-repo#26	github.comment_posted
      2 github:octo-org/octo-repo#26	github.checks_concluded
      1 github:octo-org/octo-repo#26	github.review_submitted
      1 github:octo-org/octo-repo#26	github.head_changed
```

To see who was behind them, put `.event.username // .event.user` in place of
`.event.type`. Here, that shows a deploy bot behind six of the eight Slack
wakes.

An empty file is a run that ended quietly. `find wakes -type f -empty | wc -l`
counts those.

Take the top line and ask what the agent did about it. If the answer is nothing,
skip those events. If it's something that could have waited, batch them.

## Skip what you'd ignore

Slack and GitHub sources take `exclude`, rules for what to drop. Files, Pub/Sub
subscriptions and [commands that print JSON](sources/command.md) take `include`,
rules for what to keep.

```yaml
defaults:
  slack:
    exclude:
      - {bot_id: B0123BOT}                     # the agent itself
      - {username: deploy-bot, text: staging}  # only production deploys matter
  github:
    exclude:
      - {user: 'octo-coverage[bot]'}
      - {type: github.head_changed}
```

To match a rule, an event must match every field in it, and one matching rule is
enough. So the second Slack rule drops the deploy bot's posts about staging, but
not its posts about production, nor a colleague's question about staging.

`include` combines the same way. This keeps an agent's finished turns, and any
error:

```yaml
include:
  - {type: assistant, message.stop_reason: end_turn}
  - {type: error}
```

Patterns are regular expressions, and the two kinds of rule match differently:

- `text` in an `exclude` rule matches **anywhere**. `text: deploy` also drops
  "The redeployed build is broken".
- An `include` pattern must match the **whole** value. `type: assist` doesn't
  match `assistant`.

Patterns have no lookaheads, so a rule can't say "everything except", such as only
the messages that mention you.

### Try a rule on the past

Put the rule in a scratch config, with a `start_after` from before the events
you want to test it on, and run it without `--state`. It prints everything the
rule lets through, and saves nothing.

```yaml
quiet_timeout: 5s
linger: 0s
sources:
  - type: slack
    conversation: C0123456789
    start_after: '1785600000.000000'
    exclude:
      - {bot_id: B0123BOT}
      - {username: deploy-bot, text: staging}
```

```console
$ botwatch --config try.yaml \
    | jq -r '"\(.event.username // .event.user): \(.event.text)"'
U0456ABC: Has 2.4.2 been deployed to staging?
deploy-bot: Deployed 2.4.2 to production
U0456ABC: Thanks!
```

For a pull request, `start_after` is a time. For a file, `0` is its beginning.

**When not to.** Nothing tells you what a rule dropped, so one that's too wide
looks like a quiet day. Skip bots and event types rather than people. Take most
care with Pub/Sub, where a message that no rule matches is acknowledged, and
gone.

## Read less per wake

Some records are far bigger than what your agent needs from them. One line of a
transcript can hold a whole test log. `fields` cuts each record down to the paths
you name:

```yaml
fields: [uuid, type, message.stop_reason]
```

```console
$ botwatch --config watch.yaml --state state.yaml | jq -c .event.record
{"uuid":"a2","type":"assistant","message":{"stop_reason":"end_turn"}}
{"uuid":"e1","type":"error"}
```

It works where `include` does. Keep an id, so that the agent can look up the
rest.

**When not to.** If the agent opens the file after every wake to read what you
cut, you've added a step. Keep that field too.

## Batch a busy source: `linger` or `delay`?

![Three timers over the same 31 events. A 5-second linger wakes the agent 10 times. A 30-second delay wakes it twice. A debounce restarts at every event, so it never wakes the agent at all.](../images/linger-delay.svg)

**`linger` belongs to the run.** It gathers a short burst from every source, then
ends the wait. On a source that never pauses, each run ends a few seconds after
it starts.

**`delay` belongs to one source.** That source holds what it finds, and reports
it all once the delay is up, counted from the first event. The other sources wake
the agent as promptly as ever.

```yaml
sources:
  - type: file
    path: /home/me/agent/session.jsonl
    delay: 60s
```

To see the difference, add a line a second to a file for a minute. With the
default linger, that's 13 wakes. With `delay: 60s` as well, it's one.

Neither is a debounce, a timer that every new event restarts. On a source that
never pauses, a debounce never fires.

A busy feed usually wants all three: `include` to keep what matters, `fields` to
trim it, and `delay` to batch it.

```yaml
sources:
  - type: pubsub
    subscription: projects/my-project/subscriptions/helper-findings
    include: [{data.severity: HIGH|CRITICAL}]
    fields: [data.id, data.severity, data.resource]
    delay: 10m
```

**When not to.** A delay holds the urgent event as long as the dull one, so leave
it off anything that needs a prompt answer. Slack and GitHub sources don't take
one. For them, raise the linger to 20 or 30 seconds, knowing that it holds up
every source's events.

## Let the loop handle quiet runs

A run that reaches its `quiet_timeout` prints nothing. If that wakes your agent,
it spends a turn learning that nothing happened. A small script can run botwatch
again instead:

```bash
ack=${1:-0}
while true; do
  out=$(botwatch --config watch.yaml --state state.yaml --ack "$ack") || exit
  [ -z "$out" ] || break
done
printf '%s\n' "$out"
```

If your agent is woken when a background command exits, have it run this script
in place of botwatch. [Connect your agent](agent-loop.md) has complete loops.

**When not to.** Let quiet runs through if the agent has things of its own to
check on now and then, or to keep its prompt cache warm.

## Match `quiet_timeout` to your prompt cache

Many model providers cache the start of a prompt, and charge far less to read it
again than to read it afresh. The cache expires after a while, and each use starts
the time again. So a quiet wake that comes in time costs a little, and keeps the
next real one cheap.

How long the cache lasts depends on your account and settings. Claude Code
[uses an hour](https://code.claude.com/docs/en/prompt-caching#which-ttl-each-request-gets)
on a Claude subscription, and five minutes with an API key unless you ask for more.
At [Anthropic's prices](https://platform.claude.com/docs/en/about-claude/pricing#prompt-caching),
the read you'd save costs as much as 20 or more quiet wakes with an hour's cache,
and 12 or more with a five-minute one.

| Your cache | What to do |
| --- | --- |
| Lasts an hour, and something happens most days | Set `quiet_timeout: 55m`, and let the agent take its quiet wakes. The spare five minutes cover the agent's own turn. |
| Lasts an hour, and days go by in silence | Let the agent take its quiet wakes for some hours after the last event, then let the loop handle them. |
| Lasts five minutes | Let the loop handle every quiet run. Keeping the cache warm would take a wake every four minutes, which pays only if something happens about once an hour. |
| None | Let the loop handle every quiet run. |

## Stop watching what's gone quiet

A quiet source doesn't wake anyone, but it still costs API calls, and a finished
thread can come back with something you've stopped caring about. With
`quiet_after`, botwatch points out the ones to drop:

```yaml
defaults:
  slack: {quiet_after: 3d}
```

The report never wakes the agent. It comes along with the next wake, and the
agent decides whether to run `botwatch remove`.
[Managing the watch set](watch-set.md) has the whole cycle.

**When not to.** Leave it off sources that are meant to be silent, such as
alerts.
