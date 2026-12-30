# Configuration

Every key of the file you pass as `--config`: its type, its default and what it
does.

Source types: [`slack`](#slack), [`github`](#github), [`file`](#file),
[`git`](#git), [`pubsub`](#pubsub), [`gcp_iam`](#gcp_iam),
[`command`](#command).

```yaml
quiet_timeout: 55m
defaults:
  slack:
    exclude: [{bot_id: B0123BOT}]
sources:
  - type: slack
    conversation: C0123456789
    thread_ts: '1785600000.000200'
  - type: github
    repo: octo-org/octo-repo
    pull: 26
  - type: file
    path: /home/me/agent/session.jsonl
    include: [{type: assistant}]
    delay: 60s
```

Check a file, and see the settings each source ends up with, using
[`botwatch show`](cli.md#show).

## The file

A config is YAML 1.2, which JSON is part of. It must hold a mapping: an empty file
fails to load, and `{}` loads as a config with no sources. A key that isn't on this
page fails the config, and so does a duplicate key in YAML. An optional key set to
`null` counts as left out, except for a command's `env` and a type under `tokens` or
`defaults`.

A run reads the config once, as it starts, so an edit takes effect with the next
run. A [wait](cli.md#wait) starts that run itself, once it notices the edit.

### Types

Nothing is converted from one type to another:

| You write | YAML 1.2 reads | So |
| --- | --- | --- |
| `yes`, `no`, `on`, `off` | a string | `discover_threads: yes` fails. Write `true`. |
| `0777`, `1_000` | a string | `max_line: 1_000` fails. Write `1000`. |
| `'26'` | a string | `pull: '26'` fails. Write `26`. |
| `1785600000.000200` | a number | `thread_ts` and Slack's `start_after` need quotes. |

### Durations

A number and one unit: `500ms`, `5s`, `55m`, `1.5h` or `3d`. Units don't combine
(`1h30m` fails), and a bare number fails. When a command writes a duration back,
it uses hours at most, so `3d` becomes `72h`.

### Times

RFC 3339, with any offset: `2026-08-01T16:00:00Z` or
`2026-08-01T09:00:00-07:00`.

### Patterns

Regular expressions in the
[`regex` crate's syntax](https://docs.rs/regex/latest/regex/#syntax), which has
no lookarounds or backreferences. Flags go inline, such as `(?i)`. For "everything
but", give the rule an [`unless`](#unless).

- In [`exclude`](#exclude), a pattern can match **anywhere** in the text.
  `text: deploy` matches `redeployed`. Anchor it with `^` and `$`.
- In [`include`](#include), a pattern must match the **whole** value.
  `type: assist` doesn't match `assistant`. Write `assist.*`.

### Anchors and merge keys

Anchors and `<<` merge keys work, so sources can share settings. A mapping's own
keys win over merged ones, and in `<<: [*a, *b]` the first wins. An unknown key
fails the config, so there's nowhere to keep a template: put the anchor on the
first source that uses it.

```yaml
sources:
  - &thread
    type: slack
    conversation: C0123456789
    thread_ts: '1785600000.000200'
    active_window: 5m
  - <<: *thread
    thread_ts: '1785610000.000100'
```

### When a command rewrites the file

[`add`](cli.md#add), [`defaults`](cli.md#defaults) and
[`remove`](cli.md#remove) write the whole file back, keeping only its settings.
Comments, formatting and anchors are lost, and merge keys are written out in
full. A file whose name ends in `.json` stays JSON. If you want to keep your comments, edit the file by hand.

## Top level

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `quiet_timeout` | duration | `20m` | How long a run waits for something to happen before it exits with nothing. More than zero, and [a few hours at most](guide/runs.md#when-nothing-happens). A [wait](cli.md#wait) then starts another run, and needs [minutes](guide/runs.md#when-nothing-happens). |
| `linger` | duration | `5s` | How much longer a run collects after the first event. `0s` exits at once. A source that's slower to answer then goes unheard for as long as another has something new whenever a run starts. |
| `ack` | `explicit` or `exit` | `explicit` | What acknowledges output, so that it isn't written again: the next run's [`--ack`](cli.md#run), or the run ending normally. |
| `tokens` | mapping | none | The commands that print the tokens for Slack and GitHub. See [`tokens`](#tokens). |
| `defaults` | mapping | none | Settings for every source of a type. See [`defaults`](#defaults). |
| `doorbell` | mapping | none | Wakes Slack sources within seconds. See [`doorbell`](#doorbell). |
| `sources` | list | none | What to watch: one mapping per source, each with a `type`. With none, a run waits out its `quiet_timeout`. |

Each source has a **key**, made from what it watches, such as
`github:octo-org/octo-repo#26`. It names the source in output, in the state file
and on the command line. Two sources with the same key fail the config.

## Shared settings

These mean the same in every source type that takes them.

### `start_after`

Where a source starts while the state file holds nothing for it. Once a run has
saved its position, `start_after` is ignored.

| Type | Takes | Without it, starts |
| --- | --- | --- |
| `slack` | The `ts` of the last message you've read, in quotes. | After the newest message there. |
| `github` | The time you've read up to. Events in that second are reported again. Pushes are reported from the first run on, whatever the time. | From now. |
| `file` | A byte offset. One inside a line moves to the next line. | At the end of the file, or at the beginning of one that doesn't exist yet. |
| `git` | The full SHA of the last commit you've read. | At the ref's current commit. |
| `pubsub` | A time. Reports messages published from then on that the subscription still holds. | From now. Earlier messages are removed from it unread. |
| `gcp_iam` | A list of the bindings you know of, each `{role, member, condition}`, where `condition` is `{title, expression}` or `null`. `[]` reports every binding there. | With the policy as it finds it. |
| `command`, text poll | The output you know of. `''` reports the first output. | With the output as it finds it. |
| `command`, json poll | A list of the ids you know of. `[]` reports every record. | With the records as it finds them. |
| `command`, stream | The first cursor. | Wherever the command starts. |

### `poll_interval`

How long after one poll ends the next begins. More than zero.

| Type | Default |
| --- | --- |
| `slack` | `30s`, or [`active_poll_interval`](#slack) while the conversation is active |
| `github` | `1m` |
| `file` | `1s` |
| `git` | `5s` |
| `gcp_iam` | `1m` |
| `command`, polls | `1m` |

`pubsub` sources and `command` streams don't poll, and don't take it.

### `delay`

For `file`, `git`, `pubsub` and `command`. A duration, `0s` by default.

Batches a busy source into fewer wakes. The source holds what it finds, and
reports it all `delay` after the first event. Later events never push that back.
What has gone from a file, a git ref or a polled command's output by then isn't
reported.
The deadline is saved in the state file, so it holds even if another source ends
the run first.

A `pubsub` source holding 100 messages reports them without waiting any longer.

### `quiet_after`

For every type. A duration, more than zero. Unset, a quiet source is never
reported.

Reports a source that has gone this long without events, as
[`botwatch.source_quiet`](events.md#botwatchsource_quiet), and again after each
further `quiet_after`. A report never ends the wait: it comes with the next run
that something else ends, and reports missed in between arrive as one. Events that
`exclude` skips don't count as activity. Those of a thread that a Slack source
[follows](#follow_threads) count as the source's.

### `include`

For `file`, `pubsub`, and `command` streams and json polls. A list of rules.
Without it, every record is reported.

```yaml
sources:
  - type: file
    path: /home/me/agent/session.jsonl
    include:
      - {type: assistant, message.stop_reason: end_turn}
      - {type: error}
```

- A record is reported if it matches **any** rule. To match a rule, it must match
  **every** field in it, and not its [`unless`](#unless), if it has one.
- A field is a dotted path into the record. Paths don't go into arrays, and can't
  reach a key that has a dot in its name.
- A value is a [pattern](#patterns) for the whole field. Numbers, booleans and
  nulls are matched as JSON writes them, so `isSidechain: false` works. An object
  or an array never matches.

### `fields`

For the same types as `include`. A list of dotted paths. Each record is cut down
to these fields, nested as they were, and a missing one is left out. Without it,
records are reported whole.

```yaml
sources:
  - type: file
    path: /home/me/agent/session.jsonl
    fields: [uuid, message.stop_reason]
```

### `exclude`

For `slack` and `github`. A list of rules for events to skip.

```yaml
sources:
  - type: slack
    conversation: C0123456789
    exclude:
      - {bot_id: B0123BOT, text: '^\[helper\]'}
      - {user: U0456ABC}
```

An event is skipped if it matches **any** rule. To match a rule, it must match
**every** field in it, and not its [`unless`](#unless), if it has one. The fields
depend on the type: see [Slack](#slack) and [GitHub](#github). Rules in
[`defaults`](#defaults) apply too.

### `unless`

In a rule, for `exclude` and `include` alike. The rule's exceptions: it doesn't match
what they match.

```yaml
sources:
  - type: slack
    conversation: C0123456789
    exclude:
      # Skip the CI bot, unless a build failed or it's about production.
      - username: ci-bot
        unless: [{text: (?i)fail}, {text: production}]
  - type: file
    path: /home/me/agent/session.jsonl
    include:
      # Report everything but heartbeats.
      - {unless: {type: heartbeat}}
```

- An exception is a mapping of the same fields that the rule can set, and an event has
  to match **every** field in it. With a list of them, matching **any** one is enough.
- A rule can be only an `unless`. It then matches everything but its exceptions.
- An `unless` limits its own rule and no other, so what one rule leaves alone, another
  can still match.
- A field that an event is missing doesn't match. So `{unless: {user: U0456ABC}}` skips an
  app's post that has no `user`, and the file source above reports a record that has no
  `type`. On GitHub, some types of event never have a `user` or `text`, and [a rule can
  leave those alone](#github).
- An `unless` can't be empty, or hold an `unless` of its own. In an `exclude` rule that has
  one, no field can be left without a value, as in `{username: , unless: …}`, or be `''`.
- An `include` rule can't match a record's own field called `unless`. It can match one
  inside it, such as `unless.reason`.

## slack

Watches the top level of one Slack conversation (a public or private channel, a
DM or a group DM), or one thread in it. Reports
[new messages, edits and live threads](events.md#slack-events).

```yaml
sources:
  - type: slack
    conversation: C0123456789
```

**Key:** `slack:C0123456789`, or `slack:C0123456789/1785600000.000200` for a
thread.

**Needs:** a token, in `SLACK_TOKEN` or from [a command](#tokens), with the scope for
each kind of conversation you watch: `channels:history`, `groups:history`,
`im:history` or `mpim:history`. A bot token reads only the conversations the bot is
in.

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `conversation` | string | required | The conversation's ID. |
| `thread_ts` | string | none | Watch only the thread whose first message has this `ts`. |
| `start_after` | string | newest message | See [`start_after`](#start_after). |
| `poll_interval` | duration | `30s` | How often to poll while the conversation is quiet. |
| `active_poll_interval` | duration | `10s` | How often to poll while it's active, if that's sooner. |
| `active_window` | duration | `10m` | How long a message keeps it active. `0s` never speeds up. |
| `edit_window` | duration | `15m` | How long after a message is posted its edits are reported. `0s` reports none. |
| `follow_threads` | mapping | none | Watch each thread that someone replies in, until it goes quiet. See [`follow_threads`](#follow_threads). Not for a thread source, or beside `discover_threads`. |
| `discover_threads` | boolean | `false` | Report replies in threads that no source watches, as [`slack.thread_active`](events.md#slackthread_active). Not for a thread source. |
| `exclude` | list | none | Messages and edits to skip, by the fields below. See [`exclude`](#exclude). |
| `quiet_after` | duration | never | See [`quiet_after`](#quiet_after). |

**Finding the IDs.** [Both are in a message's link](guide/sources/slack.md#find-the-ids).

**Threads.** A source on the top level doesn't report replies, except those also
sent to the channel. To get them, set [`follow_threads`](#follow_threads), or give
each thread you care about its own source. To choose which threads to watch, set
`discover_threads`, which tells you when one comes alive. A thread whose first message
is older than the conversation's newest 200 is followed or discovered only with a
[doorbell](#doorbell).

An `exclude` rule can set:

| Field | Matches |
| --- | --- |
| `user` | The author's user ID, exactly. |
| `bot_id` | The ID of the app that posted it, exactly. |
| `username` | The display name the app posted under, exactly. |
| `text` | A [pattern](#patterns), found anywhere in the message's raw text, where `&`, `<` and `>` are `&amp;`, `&lt;` and `&gt;`. |
| `top_level` | With `true`, whatever the conversation itself reports, which includes a reply that's also sent to it. With `false`, whatever a thread reports. |

Rules don't apply to `slack.thread_active`. An edit is matched by its new text,
whatever became of the message before. A skipped message still makes its conversation
active.

**Rate limits.** Slack allows an app about 50 calls a minute to each method,
across every process that uses it. Each conversation costs a run about 2 calls a
minute while quiet and 6 while active, however many of its threads it watches. Two
kinds of thread cost more, whether you added them or they're followed:

- One whose first message is older than the conversation's newest 200 costs as much
  as a conversation of its own, by its own activity.
- One with a reply recent enough to be edited costs a call every `poll_interval`
  until its last reply is older than `edit_window`.

To cut calls, raise `poll_interval`, shorten `active_window`, or add a
[doorbell](#doorbell). In a very busy channel, shorten `edit_window` too: 25 threads with
such a reply use up the whole rate limit by themselves.

### `follow_threads`

For a source on a conversation's top level. When someone replies in a thread that no
source watches, botwatch starts watching it in the same run, and stops once it's been
quiet for a while. Your config stays as it is.

```yaml
sources:
  - type: slack
    conversation: C0123456789
    follow_threads:
      quiet_after: 7d
      exclude:
        - {bot_id: B0123BOT, text: '^\[reviewer\]'}
```

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `quiet_after` | duration | `7d` | How long a thread can go without a message before it's dropped. More than zero. |
| `limit` | integer | `10` | How many old threads to follow at once. At least 1. Only a thread whose first message is older than the conversation's newest 200 counts. |
| `exclude` | list | none | Threads to leave alone, by their **first** message. The rules are like the source's own, above, without `top_level`. |

For all the defaults, write `follow_threads: {}`, or have
[`botwatch add … --follow-threads`](cli.md#add-slack) do it. With nothing after it, the config
is refused.

**What you get.** Each message comes under the thread's own [key](#top-level), as if
you had added the thread, starting with the reply that was noticed. Replies from before
the source's first run aren't reported. One that's also sent to the channel comes twice,
once from each source. The source's other settings hold for its threads too, such as
`poll_interval`, `edit_window` and `exclude`. Its own [`quiet_after`](#quiet_after) counts
the channel and its threads as one. You never hear that a followed thread has gone quiet.

**When a thread is dropped.** A run drops the quiet ones as it starts, and says nothing.
A later reply brings a thread back, and nothing in between is missed.

> [!WARNING]
> Without a [doorbell](#doorbell), a reply brings back only a thread whose first message
> is among the conversation's newest 200. In a busy channel, a thread is older than that
> within days. If it has been dropped by then, you never hear of a reply. So make
> `quiet_after` longer than any silence that a thread you care about might have.

**At the limit,** the old thread that's been quiet for longest makes room, and a
[`slack.threads_dropped`](events.md#slackthreads_dropped) says which it was. Only old
threads count, since each costs calls for as long as it's followed: while they're quiet,
ten use less than half of Slack's rate limit. With a doorbell, each costs a call every 5
minutes rather than two a minute, so you can raise the limit a lot. The limit doesn't cap
what newer threads cost while [their replies can be edited](#slack).

**A thread in the config** keeps its own source and settings. If you add a followed
thread to the config, or remove one from it, it carries on from where it was.

**To stop following,** remove `follow_threads`, or run
[`botwatch add … --no-follow-threads`](cli.md#add-slack). The next run drops every followed
thread.
[`botwatch remove`](cli.md#remove) can't drop just one, but a rule in
`follow_threads.exclude` can.

**If a thread can't be read,** stderr says so and no record does. A thread that has been
deleted is dropped. After any other error, the next run tries it again. When Slack is down
for its threads, that's [reported as the conversation's](events.md#botwatchsource_down), and
the conversation's own messages still come if they can be read.

## github

Watches one pull request. Reports its
[comments, reviews, pushes, state changes and checks](events.md#github-events).

```yaml
sources:
  - type: github
    repo: octo-org/octo-repo
    pull: 26
```

**Key:** `github:octo-org/octo-repo#26`

**Needs:** a token, in `GITHUB_TOKEN` or from [a command](#tokens), able to read the
repository's contents, pull requests, checks and commit statuses. For a private
repository, use a classic personal access token with the `repo` scope, or a GitHub
App's token. Don't use a fine-grained personal access token: GitHub doesn't let one
read checks, and the source fails without them.

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `repo` | string | required | `OWNER/NAME`. |
| `pull` | integer | required | The pull request's number. |
| `start_after` | time | now | See [`start_after`](#start_after). |
| `poll_interval` | duration | `1m` | See [`poll_interval`](#poll_interval). |
| `exclude` | list | none | Events to skip, by the fields below. See [`exclude`](#exclude). |
| `quiet_after` | duration | never | See [`quiet_after`](#quiet_after). |

A poll that finds nothing new doesn't count against GitHub's hourly rate limit, a run's
first included. It's still about eight requests, so don't poll every second.

An `exclude` rule can set:

| Field | Matches |
| --- | --- |
| `type` | The event's type, such as `github.head_changed` for a push. |
| `user` | The login of whoever did it, in any case. For a push, the new head commit's committer. |
| `text` | A [pattern](#patterns), found anywhere in a comment's or review's body, or in a new head commit's message. A review with no body matches when all of its comments do. In an [`unless`](#unless), a review matches when its body or any of its comments does. |

A `github.checks_concluded` event has neither user nor text, and a
`github.state_changed` event has no text. A rule that names one of those types with a
field it lacks fails the config.

A rule leaves alone any event whose type lacks a field it names, in its `unless` too. So
`{unless: {text: '(?i)@octo-agent'}}` skips comments, reviews and pushes that don't
mention the agent, and never a merge or a check's result. In an `unless`, a review with no
body and no comments has no `text` either, so this leaves a bare approval alone as well.

An exception that sets a `type` is about that type only, and the rule applies to every
other. So `{unless: {type: github.comment_posted, text: '(?i)@octo-agent'}}` **skips merges
and check results too**, along with everything else but comments that mention the agent. To
keep those, add them to the list:

```yaml
sources:
  - type: github
    repo: octo-org/octo-repo
    pull: 26
    exclude:
      - unless:
          - {type: github.comment_posted, text: '(?i)@octo-agent'}
          - {type: github.state_changed}
          - {type: github.checks_concluded}
```

In a rule that sets a `type` itself, an exception can't set another.

## file

Watches a [JSON-lines](https://jsonlines.org/) file, one JSON object per line,
such as an agent's transcript. Reports
[each record appended](events.md#file-events).

```yaml
sources:
  - type: file
    path: /home/me/agent/session.jsonl
```

**Key:** `file:/home/me/agent/session.jsonl`

**Needs:** read access to the file.

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `path` | string | required | An absolute path. `~` isn't expanded. A symlink is followed. The file needn't exist yet. |
| `include` | list | every record | See [`include`](#include). |
| `fields` | list | whole records | See [`fields`](#fields). |
| `max_line` | integer | `1048576` | The longest line read, in bytes. |
| `start_after` | integer | end of file | See [`start_after`](#start_after). |
| `poll_interval` | duration | `1s` | See [`poll_interval`](#poll_interval). |
| `delay` | duration | `0s` | See [`delay`](#delay). |
| `quiet_after` | duration | never | See [`quiet_after`](#quiet_after). |

A line longer than `max_line`, or that isn't a valid JSON object, is skipped with a
warning on stderr. A line is read once it ends in a newline. A path that isn't a regular file fails the
source.

Everything appended since the last report arrives at once, however much that is.
On a busy file, keep `include` or `fields` narrow.

A file that's truncated or replaced is read again from its beginning, after a
[`file.rewound`](events.md#filerewound).

## git

Watches one ref of a local git repository. Reports
[each commit that lands on it](events.md#git-events).

```yaml
sources:
  - type: git
    repo: /home/me/src/project
    ref: refs/heads/main
```

**Key:** `git:/home/me/src/project#refs/heads/main`

**Needs:** `git` on the `PATH`, and read access to the repository. botwatch never
fetches, so a remote branch moves when something else fetches it.

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `repo` | string | required | The absolute path of a working tree or git directory. |
| `ref` | string | required | A full ref name, such as `refs/heads/main` or `refs/remotes/origin/main`. It needn't exist yet. |
| `start_after` | string | current commit | See [`start_after`](#start_after). |
| `poll_interval` | duration | `5s` | See [`poll_interval`](#poll_interval). |
| `delay` | duration | `0s` | See [`delay`](#delay). |
| `quiet_after` | duration | never | See [`quiet_after`](#quiet_after). |

Of more than 100 new commits, only the newest 100 are reported, after a
[`git.commits_skipped`](events.md#gitcommits_skipped).

## pubsub

Watches a Google Cloud Pub/Sub subscription. Reports
[each message](events.md#pubsub-events).

```yaml
sources:
  - type: pubsub
    subscription: projects/my-project/subscriptions/my-agent-alerts
```

**Key:** `pubsub:projects/my-project/subscriptions/my-agent-alerts`

**Needs:** a run with `--state`,
[Google credentials](cli.md#google-credentials), and these permissions:

| Permission | On | Granted by |
| --- | --- | --- |
| `pubsub.subscriptions.get` | the subscription | Pub/Sub Viewer |
| `pubsub.subscriptions.consume` | the subscription | Pub/Sub Subscriber |
| `pubsub.subscriptions.create`, with `topic` | the subscription's project | Pub/Sub Editor |
| `pubsub.topics.attachSubscription`, with `topic` | the topic | Pub/Sub Subscriber |

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `subscription` | string | required | Its full name, `projects/PROJECT/subscriptions/NAME`. |
| `topic` | string | none | A topic's full name, `projects/PROJECT/topics/NAME`. A missing subscription is created on it, and an existing one must be attached to it. |
| `include` | list | every message | See [`include`](#include). Paths start `attributes.` or `data.`. |
| `fields` | list | whole messages | See [`fields`](#fields). Likewise. |
| `max_message` | integer | `1048576` | The largest payload read, in bytes. |
| `start_after` | time | now | See [`start_after`](#start_after). |
| `delay` | duration | `0s` | See [`delay`](#delay). |
| `quiet_after` | duration | never | See [`quiet_after`](#quiet_after). |

> [!WARNING]
> A `pubsub` source consumes its subscription. Give each agent a subscription of
> its own, or they split its messages. A message that no `include` rule matches
> is removed from it, and gone.

A payload that's larger than `max_message`, isn't UTF-8, or can't be read as JSON
that botwatch can hold is reported with an `error`, whatever `include` says.

Without `topic`, a missing subscription fails the source. The one that `topic`
creates has no filter, a 60-second acknowledgement deadline and 7 days'
retention, and it expires after 31 days without use.

## gcp_iam

Watches the IAM policy of a Google Cloud project or storage bucket. Reports
[each binding that appears or disappears](events.md#google-cloud-iam-events).

```yaml
sources:
  - type: gcp_iam
    resource: buckets/my-bucket
    member: user:alice@example.com
```

**Key:** `gcp_iam:buckets/my-bucket`, or
`gcp_iam:buckets/my-bucket#user:alice@example.com` with a `member`.

**Needs:** [Google credentials](cli.md#google-credentials), and
`resourcemanager.projects.getIamPolicy` on a project or
`storage.buckets.getIamPolicy` on a bucket. The Security Reviewer role has both.

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `resource` | string | required | `projects/PROJECT_ID` or `buckets/BUCKET`. |
| `member` | string | everyone | Watch only this principal's bindings. Write it exactly as the policy does, such as `user:alice@example.com`, `group:…`, `serviceAccount:…` or `allUsers`. |
| `start_after` | list | current policy | See [`start_after`](#start_after). |
| `poll_interval` | duration | `1m` | See [`poll_interval`](#poll_interval). |
| `quiet_after` | duration | never | See [`quiet_after`](#quiet_after). |

It reads the resource's own policy. Access through a group, or inherited from a
folder or organization, isn't in it.

Google answers a project that doesn't exist with the same "permission denied" as
one you can't read. Either fails the source.

## command

Runs a command of yours, and reports [what it prints](events.md#command-events).

```yaml
sources:
  - type: command
    name: deploy-status
    argv: [cat, /home/me/deploy/status.txt]
```

**Key:** `command:deploy-status`

**Needs:** whatever the command needs. It runs as you, with botwatch's
environment, so with any token that's in there. A token that [a command
prints](#tokens) isn't.

> [!WARNING]
> Anyone who can edit the config can run any program as you. Protect it as you
> would a script you run. [`botwatch peek`](cli.md#peek) runs the commands too, so
> watch only commands that change nothing.

There are three ways to watch one:

| `mode` and `format` | The command | Reports |
| --- | --- | --- |
| `poll`, `text` (the default) | Runs every `poll_interval`. | The whole output, whenever it changes. |
| `poll`, `json` | Runs every `poll_interval`, and prints JSON lines. | Each record whose id wasn't in the last poll's output. |
| `stream` | Keeps running, and prints JSON lines. | Each record as it's printed. |

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `name` | string | required | Letters, digits, `.`, `_` and `-`, starting with a letter or digit. |
| `argv` | list of strings | required | The program and its arguments, run without a shell. `[sh, -c, '…']` uses one. |
| `mode` | `poll` or `stream` | `poll` | See above. |
| `format` | `text` or `json` | `text` | Polls only. See above. |
| `cwd` | string | the config's directory | The absolute path of the directory it runs in. |
| `env` | mapping of strings | none | Variables added to botwatch's environment. Quote numbers. |
| `poll_interval` | duration | `1m` | Polls only. See [`poll_interval`](#poll_interval). |
| `timeout` | duration | `30s` | Polls only. How long the command may run before the poll fails. |
| `max_output` | integer | `65536` | Polls only. The most it may print, in bytes, before the poll fails. |
| `max_line` | integer | `1048576` | Streams only. The longest line read, in bytes. A longer one is skipped with a warning. |
| `id_field` | string | `id` | Streams and json polls. The dotted path of a record's id: a non-empty string or an integer. |
| `include` | list | every record | Streams and json polls. See [`include`](#include). |
| `fields` | list | whole records | Streams and json polls. See [`fields`](#fields). |
| `start_after` | depends on the mode | what it finds | See [`start_after`](#start_after). |
| `delay` | duration | `0s` | See [`delay`](#delay). |
| `quiet_after` | duration | never | See [`quiet_after`](#quiet_after). |

A key set for a mode that doesn't take it fails the config. A line that isn't a
JSON object with an id is skipped with a warning.

Changing `argv`, `mode`, `format`, `cwd` or `id_field` makes the source start
afresh.

**Streams.** botwatch remembers the last record's id, and sets `BOTWATCH_CURSOR`
to it when it starts the command, so the command can carry on from there. If the
first line printed is that same record, it's dropped. A command that exits is
started again after 1 second, then 2, doubling up to a minute. In a
[peek](cli.md#peek), `BOTWATCH_ONCE=1` asks the command to print what it has and
exit.

```yaml
sources:
  - type: command
    name: orders
    mode: stream
    argv:
      - sh
      - -c
      - exec ./follow-orders --since "${BOTWATCH_CURSOR:-now}" ${BOTWATCH_ONCE:+--no-follow}
    cwd: /home/me/shop
    id_field: order.id
    include: [{order.state: 'failed|refunded'}]
```

**Failures.** A poll fails if the command exits with a status other than 0, runs
past `timeout` or prints more than `max_output`. A stream fails if it exits with
a status other than 0 within 5 minutes, and a record it prints starts the count of
failures again. botwatch logs a failure and tries again, and reports the third in a
row as [`botwatch.source_down`](events.md#botwatchsource_down). That wakes the agent
only once 30 minutes have passed since the first of them. A command that can't be
started at all fails the source, which wakes the agent at once. If a command's exit
status carries meaning, have it print the status and exit 0.

**Input and output.** The command's stdin is empty. Its stderr goes to
botwatch's, with the source's key in front of each line.

**When the run ends,** the command and everything it started in its process group
get SIGTERM, then SIGKILL after 3 seconds.

## tokens

The command that prints the token for Slack sources, and the one for GitHub sources.

```yaml
tokens:
  github: [gh, auth, token]
  slack: [cat, /home/me/.config/my-agent/slack-token]
```

Each is a list of strings: the program, then its arguments, run without a shell.
You can give one and not the other. Without a command, botwatch reads the token from
[`SLACK_TOKEN` or `GITHUB_TOKEN`](cli.md#environment). With one, it ignores that
variable.

Use a command when a token can expire before a run ends, or to keep the token out of the
environment of whatever starts botwatch.

- **It prints the token,** on one line of stdout, and nothing else there. Spaces and
  newlines around it don't matter. botwatch never repeats what it prints, even in an
  error. It does repeat stderr, so nothing secret belongs there.
- **It runs when a run or a peek first needs the token,** once for all the sources of
  its type. If there are none, it doesn't run.
- **When Slack or GitHub refuses the token,** as one that has expired, the command runs
  again at once, and the run goes on with the new token. That works as often as tokens
  expire. If the command prints the same token again, or the new one is refused too, the
  source [fails](events.md#botwatchsource_failed). GitHub gets a few more tries first,
  since it sometimes refuses a good token for a moment.
- **Have it print the same token until that nearly expires.** GitHub counts a pull request that
  hasn't changed against your rate limit once for each new token, as about seven requests. A
  command that makes a new token each time has every run pay that.
- **If you keep the token in a file,** it's best to renew it before it expires. A source
  that polls in between can fail, and is then read again only in the next run.
- **When the command fails,** its sources are reported
  [`botwatch.source_down`](events.md#botwatchsource_down), and it's tried again when they
  next poll. It fails if it exits with a status other than 0, prints no token or something
  that can't be one, or is still running after 30 seconds. If it can't be started,
  such as when its name is misspelled, its sources fail instead.
- **It runs as [a source's command](#command) does:** as you, in the config's directory,
  with botwatch's environment, and it's stopped when the run ends.

> [!WARNING]
> This doesn't keep the token from an agent that can run the same command, or read the
> same file. [Give it less to misuse](guide/unattended.md#give-it-less-to-misuse) says
> what does. And as with any command here, whoever can edit the config can run any
> program as you.

## defaults

Settings for every source of a type, under the type's name.

```yaml
defaults:
  slack:
    exclude: [{bot_id: B0123BOT}]
    quiet_after: 3d
  github:
    poll_interval: 2m
```

| Type | Keys |
| --- | --- |
| `slack` | `poll_interval`, `active_poll_interval`, `active_window`, `edit_window`, `discover_threads` (top levels only), `quiet_after` (threads only), `exclude` |
| `github` | `poll_interval`, `quiet_after`, `exclude` |
| `file` | `poll_interval`, `delay`, `quiet_after` |
| `git` | `poll_interval`, `delay`, `quiet_after` |
| `pubsub` | `delay`, `max_message`, `quiet_after` |
| `gcp_iam` | `poll_interval`, `quiet_after` |
| `command` | `poll_interval` (polls only), `timeout` (polls only), `delay`, `quiet_after` |

- A source's own setting wins over the default.
- `exclude` adds up instead: the default rules come first, then the source's own.
- `follow_threads` has no default. Set it on each source that should follow threads. One that
  has it ignores a default `discover_threads`.
- Slack's `quiet_after` leaves top levels alone. To hear that a whole Slack
  conversation has gone quiet, set it on that source.
- There's no default for `include`. A record is reported if any rule matches, so a
  shared rule would let more through, not less.
- `pubsub` defaults don't apply to the [doorbell](#doorbell).

## doorbell

Tells Slack sources when to poll, so that they notice a message within seconds and
otherwise poll rarely. Each ring is a small notice on a Pub/Sub topic, saying that a
conversation has changed. Whoever runs the Slack app publishes them, as [the doorbell
contract](doorbell.md) describes, and the app must be in every conversation you watch.

```yaml
doorbell:
  pubsub:
    topic: projects/app-project/topics/slack-doorbells
    subscription: projects/my-project/subscriptions/botwatch-me
```

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `poll_interval` | duration | `5m` | How often Slack sources poll while the doorbell is up, in case it misses something. More than zero. |
| `pubsub.topic` | string | required | The full name of the topic the rings are published to. |
| `pubsub.subscription` | string | required | The full name of a subscription of your own on that topic. The first run creates it. |

**Needs:** [Google credentials](cli.md#google-credentials), and these
permissions:

| Permission | On |
| --- | --- |
| `pubsub.subscriptions.get` and `pubsub.subscriptions.consume` | the subscription's project |
| `pubsub.subscriptions.create`, unless the subscription exists | the subscription's project |
| Pub/Sub Subscriber, unless the subscription exists | the topic |

**The subscription** that botwatch creates has no filter, a 60-second
acknowledgement deadline and 3 days' retention, and it expires after 4 days
without use. botwatch never changes one that exists. Give each agent its own:
agents that share one split its rings. It can't also be a `pubsub` source.

**How soon.** A ring makes its source poll at once, but no sooner than
[`active_poll_interval`](#slack) after its last poll. So by default a message is
noticed within about 10 seconds.

**When it's down,** Slack sources go back to their own poll intervals, so messages
arrive later, and the run reports
[`botwatch.doorbell_failed`](events.md#botwatchdoorbell_failed). Only replies in
[old threads that no source watches](#slack) go unnoticed.

A doorbell isn't a source: it has no key and no saved position, and it doesn't
need `--state`.
