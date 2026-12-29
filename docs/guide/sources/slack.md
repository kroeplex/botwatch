# Slack

A Slack source wakes your agent when someone posts or edits a message in a
channel, a DM or a single thread. It only reads. To answer, your agent uses
[its own Slack tools](../agent-loop.md).

With a [token](#get-a-token) and a [conversation's ID](#find-the-ids), this is
the whole config:

```yaml
sources:
  - type: slack
    conversation: C0123456789
```

```console
$ botwatch --config watch.yaml --state state.yaml | jq .event
{
  "type": "slack.message_posted",
  "id": "1785600123.000100",
  "time": "2026-08-01T16:02:03.000Z",
  "conversation": "C0123456789",
  "ts": "1785600123.000100",
  "thread_ts": null,
  "user": "U0456ABC",
  "bot_id": null,
  "username": null,
  "subtype": null,
  "text": "<@U0123BOT> can you look at the checkout test?",
  "also_has": [
    "file"
  ]
}
```

The `ts` is Slack's name for the message, and what your agent needs to reply to
it. The `text` is as Slack stores it, so a mention of `U0123BOT` is
`<@U0123BOT>`.

**`also_has` says that there's more than the text**: here a file, perhaps a screenshot. It
can be a `table`, or a card that an app sent, too. botwatch doesn't fetch any of that. So tell
your agent to read the message itself, by `conversation` and `ts`, before it answers one
where `also_has` isn't empty.

## Get a token

botwatch reads Slack through a Slack app that you make for your workspace.

1. Open [Create new app](https://api.slack.com/apps?new_app=1), choose to paste a
   manifest, and pick your workspace.
2. Paste this, check the summary, and create the app:

   ```yaml
   display_information:
     name: botwatch
     description: Reads new messages, so that an agent knows when to wake.
   features:
     bot_user:
       display_name: botwatch
   oauth_config:
     scopes:
       bot:
         - channels:history
         - groups:history
   ```

3. Under **OAuth & Permissions**, choose **Install to Workspace**, then
   **Allow**. In some workspaces, an administrator has to approve the app first.
4. The same page now shows a token that starts with `xoxb-`. Put it in the
   environment that botwatch runs in:

   ```bash
   export SLACK_TOKEN=xoxb-…
   ```

   For an agent, [keep it in a file instead](../agent-loop.md#set-it-up). Or have
   the config name [a command that prints it](../install.md#tokens), which also suits an
   app whose tokens expire.

5. In each channel you want to watch, type `/invite @botwatch`. The bot can't
   read a conversation it isn't in.

Each scope allows one thing. Drop or add them as you need, and reinstall the app
after you add one:

| Scope | Allows |
| --- | --- |
| `channels:history` | Reading public channels the bot is in |
| `groups:history` | Reading private channels the bot is in |
| `mpim:history` | Reading group DMs the bot is in |
| `im:history` | Reading DMs with the bot |
| `chat:write` | Posting. botwatch never does, but your agent can use the same app to answer |

For people to DM the bot, Slack also wants `chat:write`, and this under `features`:

```yaml
app_home:
  messages_tab_enabled: true
  messages_tab_read_only_enabled: false
```

A **user token** (`xoxp-`, from scopes listed under `user` instead of `bot`) reads
everything its owner can, private DMs included. Prefer a bot token unless you need
that.

## Find the IDs

Copy the link to any message in the conversation. It holds two IDs:

```text
https://example.slack.com/archives/C0123456789/p1785600000000200
```

The conversation is `C0123456789`. A DM's ID starts with `D`. The message's `ts` is
`1785600000.000200`: the digits after the `p`, with a dot put back six from the end. To
watch a thread, copy the link to its first message.

A person's ID, such as `U0456ABC`, is in the menu of their Slack profile, as **Copy
member ID**.

Quote a `ts` in YAML. Without quotes it's a number, and the config fails:

```console
$ botwatch show --config watch.yaml
botwatch: bad config watch.yaml: invalid type: floating point `1785600000.0002`, expected a string
```

## A channel and a thread are separate sources

![A channel with two messages. The channel's source hears both. The replies to the first are heard by a source for that thread. The reply to the second has no source, so it isn't heard.](../../images/slack-views.svg)

Slack's history of a channel leaves out the replies in its threads. They have to be
asked for, one thread at a time. So a source watches either a conversation's top
level or one thread, and you list both if you want both:

```yaml
sources:
  - type: slack
    conversation: C0123456789
  - type: slack
    conversation: C0123456789
    thread_ts: '1785600000.000200'
```

A reply that's "also sent to the channel" is in both places, so with this config
it's printed twice, once from each source. Its `subtype` is `thread_broadcast`.

## Don't wake yourself

An agent that posts where it watches wakes to its own message. Exclude its app's
`bot_id`, once for all your Slack sources:

```console
$ botwatch defaults --config watch.yaml slack --exclude '{bot_id: B0123BOT}'
updated defaults for slack
```

Slack tells you the ID that goes with the token your agent posts with:

```console
$ curl -s -H "Authorization: Bearer $SLACK_TOKEN" \
    https://slack.com/api/auth.test | jq -r .bot_id
B0123BOT
```

Every message an app posts carries its `bot_id`. The `user` can be missing, such as
when a post has a name of its own. Here an agent posts, and then a deploy script:

```console
$ botwatch --config watch.yaml --state state.yaml \
    | jq -c '.event | {user, bot_id, username, text}'
{"user":"U0123BOT","bot_id":"B0123BOT","username":null,"text":"On it."}
{"user":null,"bot_id":"B0DEPLOY1","username":"deploy-bot","text":"Deployed 2.4.1"}
```

A message is skipped if it matches any rule, and it matches a rule if it matches
every [field](../../config.md#slack) in it. Edits are skipped by the same rules.

If your agent posts from **your** account, as some Slack connectors do, its messages
carry your `user` and may have no `bot_id`, so no field tells them from yours. Have it
start each message with a mark, and exclude the two together:

```yaml
defaults:
  slack:
    exclude:
      - user: U0456ABC
        text: '^\[agent\]'
```

Several agents on one account need [a mark each](../many-agents.md).

## Edits

If someone fixes a message before botwatch has read it, your agent gets the fixed
text and never knows. If they fix it afterwards, a `slack.message_edited` event
arrives with the same `ts` and the whole new text, if the message is [less than 15
minutes old](../../config.md#slack) and was posted since the source started.

Tell your agent to treat an edit as a correction to a message it already has, not
as a new request. If the edit changes what was asked, it should adjust, and say so
if it has already acted. If it fixes a typo, there's nothing to do.

An edit made more than 15 minutes after the message was posted isn't reported,
unless you raise [`edit_window`](../../config.md#slack). A link preview
appearing isn't reported either. Edits to a thread's first message come from the
channel's source, not the thread's.

## Replies in threads you don't watch

You can't list every thread in advance. Let the channel's source follow them:

```yaml
sources:
  - type: slack
    conversation: C0123456789
    follow_threads: {}
```

When someone replies in a thread that has no source, botwatch starts watching it, in the
same run. The reply arrives as an ordinary `slack.message_posted`, and so do those after
it. Once the thread has been quiet for a week, botwatch drops it. [Let threads come and
go](../watch-set.md#let-threads-come-and-go) says how to set that up for your channel.

> [!NOTE]
> **Old threads stay hidden.** If a thread's first message is no longer among the
> channel's newest 200, a reply doesn't start or restart following it, unless you have a
> [doorbell](#the-doorbell). One that's followed by then stays followed until it's quiet, or
> until there are more such threads than [the limit](../../config.md#follow_threads). Then
> the quietest makes room, and botwatch [says
> which](../../events.md#slackthreads_dropped). Give a long-lived thread a source of its own.

### Hear of a thread before joining it

If only some threads are your agent's business, it can choose. Use `discover_threads`
instead:

```yaml
sources:
  - type: slack
    conversation: C0123456789
    discover_threads: true
```

When someone replies in a thread that has no source, you get this in place of the reply:

```console
$ botwatch --config watch.yaml --state state.yaml | jq .event
{
  "type": "slack.thread_active",
  "id": "1785600000.000200/1785600126.000400",
  "time": "2026-08-01T16:02:06.000Z",
  "conversation": "C0123456789",
  "thread_ts": "1785600000.000200",
  "since": "1785600000.000200",
  "latest_reply": "1785600126.000400",
  "user": "U0789DEF",
  "bot_id": null,
  "username": null,
  "text": "Release 2.4.1 goes out at 3pm. Shout if anything should hold it.",
  "also_has": []
}
```

The `user`, `text` and `also_has` are from the thread's **first** message, so that your agent
can judge whether it cares. To hear the replies, it adds the thread, starting from
`since`. [Choose which threads to join](../watch-set.md#choose-which-threads-to-join)
follows one from here until it goes quiet and is dropped again.

**Your agent's own replies count.** `exclude` doesn't apply to `slack.thread_active`, so
an agent that replies in an unwatched thread wakes itself. Have it add the thread before
it replies. Old threads stay hidden here too.

## How often it polls, and Slack's rate limit

![While a conversation is quiet, botwatch looks every 30 seconds. After a message, it looks every 10 seconds until 10 minutes have passed without another, then every 30 seconds again.](../../images/slack-pacing.svg)

Any message or reply speeds a conversation up, even one you exclude. All of a
run's sources on one conversation share each look, so ten quiet threads cost no more
than one. [Two kinds of thread cost more](../../config.md#slack): one with a reply from
the last 15 minutes, and one that started before the channel's newest 200 messages.
In a busy channel, most threads are soon one or the other. `follow_threads` limits itself
to [ten of the second kind](../../config.md#follow_threads), unless you say otherwise. It
doesn't limit the first kind. If dozens of threads are often busy at once, set a shorter
[`edit_window`](../../config.md#slack).

Slack allows an app about 50 calls a minute to read history in one workspace. That
allowance covers every process that uses the app's token:

| Watching | Calls a minute |
| --- | --- |
| A quiet conversation, with its threads | 2 |
| An active conversation, with its threads | 6 |
| Each quiet thread older than the channel's newest 200 messages | 2 more |
| Each thread with a reply from the last 15 minutes | 2 more |
| The same active conversation, from five agents | 30 |

Going over isn't a failure. Slack says how long to wait, botwatch waits, and
messages arrive later. If it happens often, try these in order:

1. Remove conversations nobody needs.
2. If an agent has a source for each of its own posts, replace them with [one for them
   all](../watch-set.md#hear-replies-to-your-own-posts). In a busy channel, every post is
   soon older than the newest 200 messages, and then each source costs calls of its own.
   This helps if the [`HTTP 429` lines](../troubleshooting.md#http-429-ratelimited) name
   `conversations.replies`, which Slack counts separately. Agents that share a token share
   the relief, so moving most of them can be enough.

   Keep the source of a post whose first answer may still come. Without a
   [doorbell](#the-doorbell), the one source doesn't hear it once the post is that old.
3. Slow the active pace, for every source at once:

   ```yaml
   defaults:
     slack:
       active_poll_interval: 20s
       active_window: 3m
   ```

4. Give some agents a Slack app of their own, with its own allowance.
5. Add a [doorbell](#the-doorbell).

> [!NOTE]
> An app you make for your own workspace gets the full allowance. Slack allows
> [one call a minute, for at most 15 messages](https://docs.slack.dev/changelog/2025/05/29/rate-limit-changes-for-non-marketplace-apps),
> to apps that are distributed commercially outside its Marketplace. If your token
> comes from another company's app, check which kind it is.

## The doorbell

Without a doorbell, botwatch keeps going to look. With one,
someone rings when a message arrives, and botwatch looks then. The ring says only
where the message is. botwatch still reads the message from Slack.

![Slack sends an event to a publisher you run. The publisher puts a ring on a Pub/Sub topic, naming the conversation. The ring reaches botwatch, which reads the message from Slack itself.](../../images/doorbell.svg)

It's worth it if you want messages within seconds, or if many agents together
come close to Slack's rate limit: each conversation is then polled only when it rings, and every
5 minutes to be safe. For one agent on a few channels, it's more machinery than it
saves.

You need three things:

- **A publisher**, a small service that receives your Slack app's message events and
  publishes a ring for each. You write and run it, following
  [the doorbell contract](../../doorbell.md), which comes with test cases. The app
  has to be in every conversation you watch.
- **A Pub/Sub topic** in Google Cloud for the rings.
- **Google credentials** where botwatch runs, with
  [these permissions](../../config.md#doorbell).

Then name the topic, and a subscription for this agent alone. The first run creates
the subscription:

```yaml
doorbell:
  pubsub:
    topic: projects/app-project/topics/slack-doorbells
    subscription: projects/my-project/subscriptions/botwatch-me
sources:
  - type: slack
    conversation: C0123456789
```

A broken doorbell makes messages late, not lost. The one exception is a reply in an
old thread you don't watch, which only a ring reveals.

- **If botwatch can't reach Pub/Sub**, it prints `botwatch.doorbell_failed`, which
  doesn't wake your agent, and goes back to its usual pace.
- **If the publisher stops ringing**, messages wait for the 5-minute poll. When it
  finds one, botwatch warns on stderr that no doorbell announced it.

## What it doesn't report

- **Reactions, pins and deleted messages.**
- **What's in files, tables and cards.** A record carries only a message's text, and says in
  [`also_has`](../../events.md#slackmessage_posted) what else there is. Your agent can fetch
  that with its own Slack tools, by `conversation` and `ts`.

People joining a channel do arrive, as messages with a `subtype` of `channel_join`.
To skip them, exclude `{text: 'has joined the channel$'}`.
