# Keeping wakes few and useful

Waiting is free, and waking isn't: every wake is a turn over your agent's whole
context. Here's how to make each one worth it, in the order to try. Start by counting,
since that tells you which of the rest you need.

## See what woke you

Keep a copy of what each wait prints. Save this as `wait.sh`, make it executable, and have
your agent or your loop run it in place of `botwatch wait`, with the same `--ack` and
`--owner`. In Claude Code, allow `Bash(./wait.sh)` and `Bash(./wait.sh --ack last)` as well.

```bash
#!/usr/bin/env bash
# Usage: ./wait.sh [--ack SEQ|last [--owner PID]]
# Waits, and keeps a copy of what it prints.
set -o pipefail
cd "$(dirname "$0")" || exit
mkdir -p wakes
botwatch wait --config watch.yaml --state state.yaml "$@" |
  tee "wakes/$(date +%s).jsonl"
```

The copies hold people's messages, so keep that directory out of any repository.

A day later, count how many wakes each source and type of event had a part in:

```console
$ jq -r '"\(input_filename)\t\(.source)\t\(.event.type)"' \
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

If your Slack source [follows threads](watch-set.md#let-threads-come-and-go), its `exclude`
rules apply to the replies there too. A rule under `follow_threads.exclude` skips whole
threads, by their first message.

`include` combines the same way. This keeps an agent's finished turns, and any
error:

```yaml
sources:
  - type: file
    path: /home/me/agent/session.jsonl
    include:
      - {type: assistant, message.stop_reason: end_turn}
      - {type: error}
```

Patterns are regular expressions, and the two kinds of rule match differently:

- `text` in an `exclude` rule matches **anywhere**. `text: deploy` also drops
  "The redeployed build is broken".
- An `include` pattern must match the **whole** value. `type: assist` doesn't
  match `assistant`.

### Keep the exceptions

Sometimes what matters is easier to describe than what doesn't. A CI bot's posts say
"passed", "started", "retrying" and more, and you want only the failures. Give the rule
an `unless`, and it leaves alone whatever matches that:

```yaml
sources:
  - type: slack
    conversation: C0123456789
    exclude:
      - {username: ci-bot, unless: {text: (?i)fail}}
```

The `(?i)` is for bots that write "Failed". Some post their news as a card, and leave
`text` empty. This rule would then skip everything the bot posts, failures too, so [try it
on the past](#try-a-rule-on-the-past) first.

A rule can be nothing but an `unless`. This wakes the agent for a channel message only
when it's mentioned, or for a keyword, and still for everything in a thread it watches,
which is a source of its own:

```yaml
sources:
  - type: slack
    conversation: C0123456789
    exclude:
      - {unless: {text: '<@U0123BOT>|(?i:checkout)'}}
  - type: slack
    conversation: C0123456789
    thread_ts: '1785600000.000200'
```

It works in `include` too. This reports every record but the heartbeats:

```yaml
sources:
  - type: file
    path: /home/me/agent/session.jsonl
    include:
      - {unless: {type: heartbeat}}
```

If a skipped message is edited so that it matches the `unless`, such as "Build running"
to "Build failed", the agent hears of the edit, but only within the source's
[`edit_window`](../config.md#slack): 15 minutes from the post, unless you raise it. For a
bot that edits its posts as a slow build goes on, set something like `edit_window: 2h`.

[The reference](../config.md#unless) has the details, such as how to list several
exceptions.

**When not to.** An `unless` keeps only what you thought of. If the bot starts to say
"broken" for "failed", you won't hear about it. When a missed message would hurt, name
what to skip instead: a pattern that's too narrow then lets noise through, rather than
hiding news.

### Try a rule on the past

Put one source and its rule in a scratch config, with a `start_after` from before
the events you want to test it on, and run it without `--state`. It prints everything the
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
care with Pub/Sub, where a message that no rule matches is removed from the
subscription.

### Filter what rules can't

Rules can test only [a few fields](../config.md#exclude) of a Slack or GitHub event, and
`jq` can test anything in it. This `wait.sh` wakes the agent when a pull request's checks
fail, but not when they pass:

```bash
#!/usr/bin/env bash
# Usage: ./wait.sh [--ack SEQ|last [--owner PID]]
# Waits for something that passes the filter, and prints it.
cd "$(dirname "$0")" || exit
filter='select(
  .event.type != "github.checks_concluded"
  or .event.conclusion != "success"
)'
# Whether what's left is worth a wake: not if it only says again that a source is broken.
news='any(.wake or .replay or (.event.type | test("^botwatch.*_(failed|down)$") | not))'

options=("$@")
while true; do
  all=$(botwatch wait --config watch.yaml --state state.yaml "${options[@]}")
  status=$?
  events=$(jq -c "$filter" <<<"$all") || events=$all  # better too much than nothing
  if ((status)); then break; fi
  jq -se "$news" <<<"$events" >/dev/null
  if (($? != 1)); then break; fi  # 1 is a plain no, and anything else an error
  options=(--ack last "${@:3}")
done
if [[ -n $events ]]; then printf '%s\n' "$events"; fi
exit "$status"
```

To use two filters, join them with `|`. If you change the script, keep it from hiding
output: the agent's next `--ack last` clears whatever botwatch printed, whether or not your
script passed it on.

## Read less per wake

Some records are far bigger than what your agent needs from them. One line of a
transcript can hold a whole test log. `fields` cuts each record down to the paths
you name:

```yaml
sources:
  - type: file
    path: /home/me/agent/session.jsonl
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

![Two timers over the same 31 events. A 5-second linger wakes the agent 10 times. A 30-second delay wakes it twice.](../images/linger-delay.svg)

**`linger` belongs to the run.** It gathers a short burst from every source, then
ends the wait. On a source that never pauses, each run ends a few seconds after
it starts.

**`delay` belongs to one source.** That source holds what it finds, and reports
it all once the delay is up, counted from the first event. The other sources wake
the agent as promptly as ever.

To see the difference, add a line a second to a file for a minute. With the
default linger, that's about a dozen wakes. With `delay: 60s` as well, it's one.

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

## Keep the prompt cache warm

Many model providers cache the start of a prompt, and charge far less to read it
again than to read it afresh. The cache expires after a while, and each use starts
the time again. So a **heartbeat**, a wake with nothing to read that comes in time, costs a
little, and keeps the next real wake cheap.

How long the cache lasts depends on your account and settings. Claude Code
[uses an hour](https://code.claude.com/docs/en/prompt-caching#which-ttl-each-request-gets)
on a Claude subscription, and five minutes with an API key unless you ask for more.

A heartbeat takes about three requests: the agent reads the output, starts the next
wait, and stops. Letting the cache expire costs one full-price read. At [Anthropic's
prices](https://platform.claude.com/docs/en/about-claude/pricing#prompt-caching), that's
as much as at least six heartbeats with an hour's cache, or about four with a
five-minute one. That decides it:

| Your cache lasts | Keep it warm |
| --- | --- |
| An hour | While the next event is likely to come within about six hours, such as during a working day |
| Five minutes | Hardly ever. It pays only if something happens every quarter of an hour |

To have one, ask the wait for it:

```console
$ botwatch wait --config watch.yaml --state state.yaml --ack last \
    --heartbeat 55m --heartbeat-by 1h
```

After 55 minutes with nothing to read, it exits 124. So tell the agent that 124 means "start
the next wait, and end your turn", and allow this command too.

`--heartbeat-by` is how long your cache lasts. If a laptop sleeps past that, the cache has
expired, and a heartbeat would only cost another full-price read. So there won't be one, and
the wait goes on until something happens.

**If your `wait.sh` [filters](#filter-what-rules-cant),** it starts another wait after each
event that it drops, and both options count from the start of a wait. So have it pass on
what's left of them. Add these lines before the one that runs `botwatch wait`, and
`"${heartbeat[@]}"` after `"${options[@]}"` in that one:

```bash
  heartbeat=()
  if ((SECONDS < 3300)); then
    heartbeat=(--heartbeat "$((3300 - SECONDS))s" --heartbeat-by "$((3600 - SECONDS))s")
  fi
```

**Don't use `timeout` for this.** It doesn't count the time that a computer sleeps, so on a
laptop, its heartbeat can come after the cache has expired.

## Stop watching what's gone quiet

A quiet source doesn't wake anyone, but it still costs API calls, and a finished
thread can come back with something you've stopped caring about. Threads that botwatch
[follows by itself](watch-set.md#let-threads-come-and-go) are dropped by themselves too.
For the threads and pull requests in your config, set `quiet_after`, and botwatch points
out the ones to drop:

```yaml
defaults:
  slack: {quiet_after: 3d}
  github: {quiet_after: 3d}
```

The report never ends the wait. It comes along with the next wake, and the
agent decides whether to run `botwatch remove`.
[Managing the watch set](watch-set.md) has the whole cycle.

**When not to.** Leave it off sources that are meant to be silent, such as
alerts.
