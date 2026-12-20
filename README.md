# botwatch

**Let your AI agent sleep until something actually happens.**

An agent that reacts to the outside world, such as Slack channels and threads,
GitHub pull requests, another agent's transcript, commits landing on a branch,
alerts arriving on a Pub/Sub subscription, access landing on a Google Cloud
resource or anything else a command can check, usually polls: it wakes every
few minutes, checks every source, finds nothing, and goes back to sleep. For an LLM agent each wake
is a full turn over its whole context. Most of the tokens you pay for go on
re-reading that context only to confirm nothing happened, and every real event
still waits for the next tick.

botwatch does the waiting instead. It's one command: it watches all your
sources at once, exits the moment something happens, and prints the new events
as JSON lines. Your agent runs it, idles for free, and wakes only when there's
something to read.

There's no daemon, server or message broker to set up: just a config file, an
optional state file and a process that exits.

```console
$ cat watch.yaml
quiet_timeout: 55m
linger: 5s
sources:
  - type: slack
    conversation: C0123456789              # a channel's top level
  - type: slack
    conversation: C0123456789
    thread_ts: '1785600000.000200'         # one thread in it

$ SLACK_TOKEN=xoxb-… botwatch --config watch.yaml --state state.yaml
{"seq":1785600200041,"replay":false,"wake":true,"source":"slack:C0123456789/1785600000.000200","event":{"type":"slack.message_posted","id":"1785600123.000100","time":"2026-08-01T16:02:03.000Z","conversation":"C0123456789","ts":"1785600123.000100","thread_ts":"1785600000.000200","user":"U0456ABC","bot_id":null,"username":null,"subtype":null,"text":"can you take another look?"}}
```

That run blocked until someone replied in the thread, printed the reply, and
collected for five more seconds in case more arrived, saving each source's
place in `state.yaml` as it went. Then it exited. Run it again with `--ack
1785600200041`, the `seq` of the last line you handled, and it carries on where
it left off.

## Is it for you?

**Yes, if:**
- you run an agent loop, such as a Claude Code session or your own harness,
  that should react to Slack conversations or GitHub pull requests, or to
  local activity: records appended to a JSON-lines file, such as another
  agent's transcript or a log, or commits landing on a git ref; or to Google
  Cloud: messages on a Pub/Sub subscription, or IAM grants landing on a
  project or bucket; or to anything a command of your own can check or
  follow, such as a CI run's state or a service's log;
- you want it idle and cheap between events, rather than polling on a timer;
- you'd rather not stand up infrastructure to make that happen.

**No, if** you need a high-throughput event pipeline, exactly-once delivery, or
a hosted service. botwatch is a small, one-shot command-line tool.

## How it works

- **It polls so your agent doesn't.** Each source calls Slack's Web API every
  `poll_interval` (30s by default), or every `active_poll_interval` (10s) for
  `active_window` (10m) after a message, so an event surfaces within about
  that, plus `linger`. No event subscription or public endpoint is needed.
- **One run, one wait.** botwatch watches every configured source
  concurrently. It waits up to `quiet_timeout` for the first event. After that
  it keeps collecting for `linger`, so a burst of messages costs one wake
  rather than one each. Then it exits. Your loop decides whether to run it
  again.
- **The state file is its memory.** It records how far each source has got,
  and every event printed that you haven't acknowledged. It's written
  atomically as the run goes, each event saved before it's printed, and one
  run at a time holds it: a newer run on the same state file ends the older
  one. Without one, every run starts each source from its `start_after`, or
  else from now.
- **Nothing printed is lost.** Each run prints the events you haven't
  acknowledged again, first, however the last run ended and whatever became of
  its output. Acknowledge by passing the last `seq` you handled as `--ack` to
  the next run. Dedupe on `(source, id)`.
- **Failures don't wake you early.** A source that breaks prints a
  `botwatch.source_failed` line and stays down for that run. A Pub/Sub
  subscription, or Slack or GitHub, that's unreachable for a while prints
  `botwatch.source_down`, and recovers within the run. A run with nothing
  to report always lasts the full quiet timeout, so a loop around botwatch never
  spins.

## Install

botwatch is a single binary. Each
[release](https://github.com/kroeplex/botwatch/releases) has one for macOS on
Apple silicon (`aarch64-apple-darwin`) and Linux on x86-64 and ARM64
(`x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`), as
`botwatch-<tag>-<target>.tar.gz`, with a `SHA256SUMS` file to check it
against. With `tag` set to the release's tag and `target` to your platform's:

```console
$ base="https://github.com/kroeplex/botwatch/releases/download/$tag"
$ curl -fsSL --remote-name-all "$base/botwatch-$tag-$target.tar.gz" "$base/SHA256SUMS"
$ sha256sum --check --ignore-missing SHA256SUMS
$ tar -xzf "botwatch-$tag-$target.tar.gz"
$ mkdir -p ~/.local/bin && mv "botwatch-$tag-$target/botwatch" ~/.local/bin/
```

Any directory on your `PATH` does in place of `~/.local/bin`. The Linux
binaries are built against Ubuntu 24.04's glibc, so an older glibc may not run
them.

Elsewhere, build it from source with Rust 1.96 or later. botwatch isn't on
crates.io yet, so Cargo installs the tag from this repository:

```console
$ cargo install --locked --git https://github.com/kroeplex/botwatch --tag "$tag" botwatch-cli
```

That installs `botwatch` into Cargo's bin directory, `~/.cargo/bin` by
default. From a clone, `cargo install --path crates/botwatch-cli` installs the
checkout instead, and `cargo build --release` builds it in place, at
`target/release/botwatch`.

For Slack, set `SLACK_TOKEN` to a bot or user token with the history scope for
each kind of conversation you watch: `channels:history`, `groups:history`,
`im:history` or `mpim:history`. A bot token reads only conversations the bot
has been added to.

For GitHub, set `GITHUB_TOKEN` to a token that can read the repositories'
pull requests and their checks: a fine-grained token or GitHub App needs read
access to pull requests, checks and commit statuses.

File, git and command sources need no token. A git source needs `git` on the
`PATH`, and a command source runs with botwatch's own environment.

Pub/Sub and `gcp_iam` sources, and the Slack doorbell, need Application
Default Credentials, such as from `gcloud auth application-default login` or a
service account.

## Using it from an agent

Run botwatch, hand its output to the agent, and run it again, acknowledging
what the agent handled:

```bash
ack=0
while true; do
  events="$(botwatch --config watch.yaml --state state.yaml --ack "${ack}")" || break
  [ -n "${events}" ] || continue
  my-agent --handle "${events}" || continue    # not acknowledged: printed again
  ack="$(tail -n 1 <<<"${events}" | jq .seq)"
done
```

With Claude Code, run botwatch as a background command: the session is woken
when the command exits, and costs nothing while it waits. The agent reads the
output, acts on it, and starts its next wait with `--ack` set to the last
`seq` it read.

- **Acknowledge what you handled.** Until you do, every run prints it again,
  first, with `"replay": true`. A replay wakes you once: after a run that
  replayed it ends, it only rides along with later wakes, with `"wake":
  false`. So an agent that lost its last `seq`, to a restart or a compaction,
  wakes once to the events it may have missed, and can check whether it
  already acted on them. A wrapper that wakes its agent only for a run with a
  `"wake": true` line keeps looping through runs that printed nothing new.
  To have every run that ends normally acknowledge its own output instead,
  set `ack: exit` in the config.

- **Keep the next wake cheap.** If your model provider caches prompts for an
  hour, a `quiet_timeout` just under that (say `55m`) means the agent wakes at
  least that often and its context stays cached. A run's clock stops while the
  machine sleeps, so a sleep mid-run stretches the run by as long; a wrapper
  that keeps a wall-clock deadline checks it between runs.
- **Don't wake yourself.** If the agent posts to the conversations it watches,
  skip its own messages with an `exclude` rule in `defaults` (below), set once
  with `botwatch defaults`. Otherwise every reply it sends wakes it again.
- **Expect edits.** People fix a Slack message just after sending it. An edit
  made within `edit_window` (15m) of a reported message's posting arrives as
  `slack.message_edited`, with the whole message as edited. Answer a quick
  message at once, and follow up on an edit or ignore it; for a bigger
  request, keep botwatch running while you work, so an edit reaches you
  promptly.
- **Follow threads as they come alive.** With `discover_threads` on a
  conversation's top level, a reply in a thread you don't watch arrives as
  `slack.thread_active`. Add a thread source with `--start-after` set to its
  `since`, and run botwatch again: the new source reports the replies. So
  you can remove a thread once it looks finished, since a reply brings it
  back. A thread announced more than once in a run takes the earliest
  `since`.
- **Prune what has gone quiet.** With `quiet_after`, set once for every
  thread with `botwatch defaults slack --quiet-after 3d`, a source with no
  events for that long arrives as `botwatch.source_quiet`, riding along with
  the next run that wakes you, with `"wake": false`, and again after every
  further `quiet_after` it stays quiet. Remove it, or keep it: botwatch never
  edits the config itself. A thread in a conversation that discovers threads
  is safe to remove, since a reply brings it back, while its first message is
  among the conversation's newest 200, or with a doorbell up.
- **Let it manage its own watch set.** Have the agent run `botwatch add`,
  `remove` and `show --json` rather than edit the YAML: they validate as they
  go. When it adds a source, pass `--start-after` with the newest `ts` (or, for
  GitHub, time) it has *read* there, not that of its own reply, which can land
  after messages it hasn't seen. For a thread or pull request it just created,
  pass the thread's `ts` or the pull request's creation time.

## Configuration

A config is YAML 1.2, so `yes`, `off`, `0777` and `1_000` are strings, and JSON
works too, since JSON is YAML. Anchors and merge keys, `<<: *anchor`, share
settings between mappings, though `add`, `remove` and `defaults` write the config
back with them expanded. A setting reads only a value of its own type, so
`discover_threads: yes` or `pull: '26'` fails the config. Patterns, such as an
exclude rule's `text` and an include rule's, use the
[`regex` crate's syntax](https://docs.rs/regex/latest/regex/#syntax), which has
no lookarounds or backreferences: a pattern with either fails the config.

```yaml
quiet_timeout: 55m   # how long to wait for the first event (default 20m)
linger: 5s           # how much longer to collect after it (default 5s)
ack: explicit        # what acknowledges output: explicit (--ack, the default) or exit
defaults:            # optional: settings for every source of a type
  slack:
    exclude: [{user: U0123BOT}]    # applied ahead of each source's own rules
    quiet_after: 3d                # for thread sources only
  github:
    poll_interval: 2m              # used unless a source sets its own
sources:
  - type: slack
    conversation: C0123456789      # channel, private channel, DM or group DM
    thread_ts: '1785600000.000200' # optional: watch just this thread
    start_after: '1785600000.000300' # optional: where it starts until it has saved state
    poll_interval: 30s             # optional: while quiet; else the type's default, or 30s
    active_poll_interval: 10s      # optional: while active; likewise, or 10s
    active_window: 10m             # optional: how long a message keeps it active, or 10m
    edit_window: 15m               # optional: how long edits are reported after posting, or 15m
    discover_threads: true         # optional, top level only: announce replies in unwatched threads
    quiet_after: 7d                # optional: report it as quiet after this long without events
    exclude:                       # optional: messages to skip
      - user: U0123BOT             # every field in a rule must match
        text: '^\[op 1\]'          # a regex over Slack's raw message text
  - type: github
    repo: octo-org/octo-repo       # a pull request's comments, reviews, pushes and state
    pull: 26
    start_after: '2026-08-01T16:00:00Z' # optional: likewise, a time
    exclude:
      - user: octo-bot             # a login; text works here too
      - type: github.head_changed  # an event type: here, pushes of commits
        user: octo-agent           #   the caller committed under its own account
```

Durations are written as `500ms`, `5s`, `55m`, `1h` or `3d`; botwatch writes
whole days back in hours.

Both IDs are in the link to a thread's first message:
`…/archives/C0123456789/p1785600000000200` is conversation `C0123456789`,
`thread_ts` `1785600000.000200`. Quote `thread_ts` and a Slack `start_after`,
or YAML reads them as numbers.

Each source watches one thing: a conversation's top level, or one thread.
Slack's history of a conversation doesn't include thread replies, so watch each
thread you care about as its own source. A top-level source with
`discover_threads` (or `add --discover-threads`) announces a reply in any of
its conversation's threads that no source watches, as `slack.thread_active`,
so you can watch only the threads that are live, and add one when it comes
back.

Sources on one conversation share a single history call each poll. A thread
makes a call of its own only when it has a new reply, when its first message
is older than the conversation's latest 200 messages, or, to catch edits, once
per `poll_interval` while it has a reply it reported within `edit_window`. A
conversation is polled every `active_poll_interval` for `active_window` after
any message in it, including those `exclude` rules skip, or for such an old
thread, after its own newest reply, and every `poll_interval` otherwise.
Discovering threads reads only that shared call. A thread older than the
latest 200 messages is discovered only through a doorbell (below), at one
replies call per burst of replies.

Slack rate-limits each method to about 50 calls a minute per app, counted
across every process using it. Each run polls for itself, so with the defaults
each conversation it watches costs about 2 history calls a minute while quiet
and 6 while active, and an old thread costs as many replies calls. Several
agents watching one conversation pay that each, and they all speed up when it
gets busy. To stay under the limit, raise `poll_interval`, shorten
`active_window`, prune the watch set, or add a doorbell (below).

### A doorbell, to notice Slack messages within seconds

A doorbell wakes a Slack source as soon as its conversation changes, so its
poll interval becomes a safety net and quiet conversations cost almost
nothing:

```yaml
doorbell:
  poll_interval: 5m   # the safety net while the doorbell is up (default 5m)
  pubsub:
    topic: projects/app-project/topics/slack-doorbells
    subscription: projects/my-project/subscriptions/botwatch-me  # yours alone
```

The doorbell isn't a source itself: it has no key, state or quiet reports,
`defaults.pubsub` doesn't apply to it, and a run needs no `--state` for it. It
can't share its subscription with a Pub/Sub source.

It needs three things:
- **A publisher**, run by whoever runs the Slack app. It takes the app's
  `message.*` events and publishes each one's doorbells to the topic, as
  [the doorbell contract](docs/doorbell.md) has it, with test vectors to check
  it against. RFCs [0018](docs/issues/0018.md) and
  [0019](docs/issues/0019.md) give the reasoning. The app must be in every
  conversation you watch.
- **Application Default Credentials**, such as from
  `gcloud auth application-default login`.
- **Permissions:** `pubsub.subscriptions.get`, `pubsub.subscriptions.create`
  and `pubsub.subscriptions.consume` in the subscription's project, and
  Pub/Sub Subscriber on the topic. The first run creates the subscription. It
  keeps rings for 3 days while no run is listening, and expires after 4 days
  without use. A subscription your infrastructure made needs only
  `pubsub.subscriptions.get` and `pubsub.subscriptions.consume`, with `topic`
  naming the topic it's attached to.

Each caller needs a subscription of its own: callers sharing one split its
doorbells. Polling stays the source of truth, so a doorbell that's down, or
one that misses a message, costs only latency: sources pace themselves as
without one, and the run reports `botwatch.doorbell_failed`.

A GitHub source reports a pull request's conversation comments, each
submitted review with its comments on the diff (a lone reply on the diff is a
review too), each push that moves its head, each merge, close, reopen, and
switch between draft and ready for review, and the head's checks concluding:
as soon as one fails, or once all have finished. Its polls are conditional
requests, so a poll that finds nothing new doesn't count against GitHub's rate
limit.

A source's identity is derived from what it watches, such as
`slack:C0123456789/1785600000.000200`, so the state file needs no migration as
the watch set changes. A source you add starts from the run that first watches
it, or after its `start_after` (a `ts`, or a time for GitHub) when you give
one. A source you remove has its state dropped on the next run, though the
events it printed are kept until you acknowledge them.

### Local sources: a JSON-lines file and a git ref

A file source reports the records appended to a JSON-lines file, such as
another agent's transcript, and a git source the commits that land on a ref
of a local repository:

```yaml
sources:
  - type: file
    path: /home/me/agent/session.jsonl   # absolute; followed if it's a symlink
    include:                             # optional: report a record matching any rule
      - {type: assistant, message.stop_reason: end_turn}   # every field must match, in full
    fields: [uuid, timestamp]            # optional: keep just these, nested as they were
    delay: 60s                           # optional: hold what it finds for up to a minute
  - type: git
    repo: /home/me/src/project           # a local repository; botwatch never fetches
    ref: refs/heads/main                 # a full ref name
    delay: 10s
```

```console
$ botwatch add --config watch.yaml file ~/agent/session.jsonl \
    --include type=assistant --include message.stop_reason=end_turn \
    --field uuid --field timestamp --delay 60s
added file:/home/me/agent/session.jsonl
$ botwatch add --config watch.yaml git ~/src/project --ref main
added git:/home/me/src/project#refs/heads/main
```

- **Include rules** match a record's fields, by dotted paths that don't go
  into arrays, against regular expressions in full: `type: assist` doesn't
  match `assistant`. A number, boolean or null is matched as its JSON text,
  so `isSidechain: false` works; escape a regex's metacharacters, as in
  `v1\.2`. Without rules, every record is reported. A line that isn't a JSON
  object botwatch can read, such as one with a lone surrogate escape, or
  that's longer than `max_line` (1 MiB), is skipped with a warning. A path
  that isn't a regular file fails the source.
- **A delay** batches a busy source into one wake: the source holds what it
  finds, and reports it `delay` after the first, with whatever it found
  meanwhile. New events never push that back, so a file that never goes
  quiet is still reported once a `delay`. The deadline is saved, so it holds
  across runs that end early beside a busier source.
- **Starting.** A new file source starts at the end of the file, or at the
  beginning of one that doesn't exist yet, and a new git source at the ref's
  commit. `--start-after` takes a byte offset, or a commit's full SHA.
- **Backlogs arrive whole.** Whatever was appended since a file source last
  reported, such as while no run was watching, is reported in full, as one
  report with a delay. On a large or busy file, keep `include` or `fields`
  narrow, or one wake can carry far more than an agent wants to read.
- **Rewinds and forced moves.** A file that's truncated or replaced is read
  from its beginning, after a `file.rewound`. A ref that moves to a commit not
  descended from the last one reported, such as after a rebase, arrives as
  `git.ref_forced`, then its new commits. More than 100 new commits arrive as
  the newest 100, after a `git.commits_skipped`.

They poll locally, every second for a file and every 5 seconds for a ref by
default, which costs nothing remote. `add` turns a short ref name into its
full one with git.

### Pub/Sub: alerts and other feeds

Many systems already publish what an agent would want to wake on to Pub/Sub,
such as Cloud Monitoring alerts, billing budgets and Security Command Center
findings. A Pub/Sub source reports each message on a subscription of your
own:

```yaml
sources:
  - type: pubsub
    subscription: projects/my-project/subscriptions/my-agent-alerts   # yours alone
    topic: projects/my-project/topics/monitoring-alerts   # optional: create the subscription on it
    include:                                     # optional: report a message matching any rule
      - {data.incident.state: open}              # paths start attributes. or data.
    fields: [data.incident.summary, data.incident.url]   # optional: keep just these
    delay: 30s                                   # optional: batch a burst into one wake
```

```console
$ botwatch add --config watch.yaml pubsub projects/my-project/subscriptions/my-agent-alerts \
    --topic projects/my-project/topics/monitoring-alerts \
    --include data.incident.state=open --field data.incident.summary
added pubsub:projects/my-project/subscriptions/my-agent-alerts
```

- **Each message** arrives as `pubsub.message_received`, with its
  `attributes`, and its payload as `data`: decoded as JSON, or as a string if
  it isn't JSON. `include` and `fields` work as for a file's records, over
  `{"attributes": …, "data": …}`. A payload that's over `max_message` (1 MiB),
  isn't UTF-8 or is JSON botwatch can't hold, such as a number out of range,
  arrives with `data: null` and an `error`, whatever `include` says.
- **It consumes the subscription.** botwatch acknowledges a message in
  Pub/Sub once it has saved it, so the run needs `--state`, and a message no
  rule matches is acknowledged and dropped. To keep every message, leave out
  `include`, or filter in the subscription. Use a subscription per caller:
  callers sharing one split its messages.
- **Starting.** A new source starts from now, by Pub/Sub's clock, so a
  subscription that's been filling doesn't flood the first wake.
  `--start-after` takes a time to start earlier, as far back as the
  subscription keeps messages.
- **The subscription.** With `topic`, the first run creates a missing one,
  with no filter, a 60s acknowledgement deadline, 7 days' retention and expiry
  after 31 days without use. Without it, a missing subscription fails the
  source, which suits subscriptions your infrastructure owns.
- **Permissions:** `pubsub.subscriptions.get` and `pubsub.subscriptions.consume`
  on the subscription, such as from Pub/Sub Viewer and Pub/Sub Subscriber on
  it. With `topic`, also `pubsub.subscriptions.create` in the subscription's
  project, and `pubsub.topics.attachSubscription` on the topic, which Pub/Sub
  Subscriber on the topic grants.

A message may arrive more than once, as Pub/Sub delivers at least once.
botwatch drops a redelivery it has reported in the last 10 minutes; dedupe on
`(source, id)` as for any source.

### Google Cloud IAM: access landing and leaving

An agent tracking an access request, perhaps one filed for someone else, can
wake as each grant lands on a project or bucket, and again if one is later
removed. A `gcp_iam` source polls the resource's IAM policy and reports each
binding that appears or disappears:

```yaml
sources:
  - type: gcp_iam
    resource: buckets/my-bucket          # or projects/my-project
    member: user:alice@example.com       # optional: only this principal's bindings
    poll_interval: 1m                    # optional: else the type's default, or 1m
    start_after: []                      # optional: the bindings you already know of
```

```console
$ botwatch add --config watch.yaml gcp_iam buckets/my-bucket \
    --member user:alice@example.com --start-after '[]'
added gcp_iam:buckets/my-bucket#user:alice@example.com
```

- **Each change** to a (role, member, condition expression) triple arrives
  as `gcp_iam.binding_removed`, then `gcp_iam.binding_added`, with the
  binding's `role`, `member` and `condition`. A changed condition is a
  removal and an addition; a retitle alone isn't reported. A time condition
  that lapses leaves the policy as it was, so it isn't reported either.
- **Starting.** Without `start_after`, the first poll is a silent baseline.
  `start_after` lists the bindings you already know of, each `{role, member,
  condition}`, so the first poll reports the rest: `[]` reports every binding
  present, closing the gap between filing a request and the first run.
- **It reads the resource's own policy.** A grant through a group, or
  inherited from a folder or organization, isn't in it.
- **Permissions:** `resourcemanager.projects.getIamPolicy` on a project, or
  `storage.buckets.getIamPolicy` on a bucket, such as from the Security
  Reviewer role. botwatch asks for the `cloud-platform` scope; your IAM
  permissions limit what it reads. Resource Manager answers a project that
  doesn't exist as permission denied.

### Commands: anything else a command can check

Anything a command of your own can check, such as a user's permission on a
repository, a CI run's state or a deploy's health, botwatch can watch with a
`command` source. In `poll` mode, the default, it runs the command every
`poll_interval` and reports when its output changes:

```console
$ botwatch add --config watch.yaml command repo-permission --poll-interval 1m -- \
    gh api repos/OWNER/REPO/collaborators/USER/permission --jq .permission
added command:repo-permission
```

```json
{"type": "command.changed", "id": "changed:1", "time": "2026-12-17T16:02:05Z", "output": "write"}
```

In `stream` mode, it runs one long-running command printing JSON lines, each
a record with an id, and resumes it from the last one, as for a service's
log:

```yaml
sources:
  - type: command
    name: app-log                 # the key: command:app-log
    mode: stream                  # or poll, the default
    argv:
      - sh
      - -c
      - |
        if [ -n "$BOTWATCH_CURSOR" ]; then set -- --after-cursor="$BOTWATCH_CURSOR"
        else set -- -n 0; fi                       # no cursor: start from now
        [ -n "$BOTWATCH_ONCE" ] || set -- "$@" -f  # peek: print what is new, exit
        exec journalctl -o json -u app "$@"
    id_field: __CURSOR            # the records' id; `id` by default
    fields: [__CURSOR, MESSAGE, PRIORITY]
    include: [{PRIORITY: '[0-3]'}]
    cwd: /srv/app                 # optional: else the config file's directory
    env: {SYSTEMD_COLORS: '0'}    # optional: merged over botwatch's own
```

- **The command** runs without a shell, so an argument stays one argument;
  `[sh, -c, '…']` opts into one. Its stdin is `/dev/null`, and its stderr is
  forwarded to botwatch's, prefixed with the source's key. `name` makes the
  key, so editing the command keeps it, but a changed `argv`, `mode`,
  `format`, `cwd` or `id_field` starts the source afresh.
- **Polls.** `format: text`, the default, reports the whole output, trailing
  newlines removed, as `command.changed`. `format: json` reads JSON lines,
  and reports each record `include` matches whose id wasn't in the last
  poll's, as `command.record`, which suits lists whose items come and go,
  such as recent CI runs. The first poll is a silent baseline, unless
  `start_after` gives the output, or for `json` the ids, you already know of:
  `''` or `[]` reports what the first poll finds. A poll may take `timeout`
  (30s) and print `max_output` (64 KiB).
- **Streams.** botwatch keeps the last record's id as a cursor, and starts
  the command with `BOTWATCH_CURSOR` set to it; a first line at the cursor is
  dropped, for a command that resumes inclusively. A command that exits is
  started again, after 1s, doubling up to 1m. `start_after` sets the first
  cursor.
- **Failures.** A poll that exits non-zero, outlasts its `timeout` or prints
  too much, or a stream that exits non-zero within a minute, is logged and
  tried again; the third in a row is reported as `botwatch.source_down`. A
  command whose other exit statuses carry meaning can print them instead,
  such as `curl -s -o /dev/null -w '%{http_code}'` for a health check. A
  command that can't be started fails the source.
- **Ending.** As a run ends, each command still running is sent SIGTERM,
  along with whatever it started in its process group, and SIGKILL 3s later
  if any of it is still there.
- **Security.** A command source runs a program as you. Whoever can write
  the config can already choose what botwatch reads with your credentials,
  and can now run anything: guard the config as you would a script you run.
  `botwatch peek` runs the commands too, so watched commands are best
  read-only.

### Growing and pruning the watch set

Long-running agents keep joining new threads, and eventually stop caring about
old ones. `add` and `remove` edit the config, and `show` lists what's watched
and how far each source has got:

```console
$ botwatch add --config watch.yaml slack C0123456789 --thread 1785600000.000200
added slack:C0123456789/1785600000.000200
$ botwatch add --config watch.yaml github https://github.com/octo-org/octo-repo/pull/26
added github:octo-org/octo-repo#26
$ botwatch remove --config watch.yaml slack:C0123456789/1785600000.000200
removed slack:C0123456789/1785600000.000200
$ botwatch show --config watch.yaml --state state.yaml
quiet_timeout 55m, linger 5s
  slack:C0123456789  every 30s, 10s while active, edits within 15m  after 2026-08-01 16:02:03 UTC
```

`add` and `remove` never touch the state file. See the
[CLI reference](docs/cli.md).

To find what to prune, give sources a `quiet_after`, on a source or in a
type's `defaults`, where Slack's applies to thread sources only. The state
file records when each source last had events, after its `exclude` rules, and
a run that wakes reports one that has had none for `quiet_after` as
`botwatch.source_quiet`, and again after each further `quiet_after` since its
last report. A report due between runs comes with the next run that wakes,
however late, as one report. `show` prints each source's quiet time.

### Checking on a caller

A supervisor watching several callers can check whether one that has stopped
running botwatch has something waiting for it, without consuming it:

```console
$ botwatch peek --config watch.yaml --state state.yaml --idle 5m
{"replay":false,"wake":true,"source":"slack:C0123456789","event":{"type":"slack.message_posted",…}}
$ echo $?
0
```

`peek` looks once at each source and prints what a run would report. It
exits 0 if any of it would wake the caller, 1 if nothing would, 4 if it
couldn't look at every source, and 3 if a run holds the state file or saved
it within `--idle`. It never saves the state file, and hands back any Pub/Sub
message it pulled, so the caller's next run still gets everything. Run it as
the caller's user on the caller's host. See the
[CLI reference](docs/cli.md#peek).

## Output

Each record is one JSON line:

```json
{"seq": 1785600200041, "replay": false, "wake": true, "source": "slack:C0123456789", "event": {"type": "slack.message_posted", "id": "…", "time": "…", …}}
```

| Field | Meaning |
| --- | --- |
| `seq` | An integer that increases through the output and is never reused within a state file. Pass the last one you handled as the next run's `--ack`. |
| `replay` | Whether it repeats an event an earlier run printed that you haven't acknowledged. A replay keeps its `seq` and its event's `id`. |
| `wake` | Whether it can end the wait: true for a new event, and for a replay that hasn't woken you before; false for a replay riding along, for a failure or outage, and for a quiet report. |
| `source` | Which source it came from, or `botwatch:doorbell` for the doorbell. |
| `event.type` | What happened: `slack.message_posted`, `slack.message_edited` or `slack.thread_active`; `github.comment_posted`, `github.review_submitted`, `github.head_changed`, `github.state_changed` or `github.checks_concluded`; `file.record_appended` or `file.rewound`; `git.commit_landed`, `git.ref_forced` or `git.commits_skipped`; `pubsub.message_received`; `gcp_iam.binding_added` or `gcp_iam.binding_removed`; `command.changed` or `command.record`; or `botwatch.source_failed`, `botwatch.source_down`, `botwatch.doorbell_failed` or `botwatch.source_quiet`. |
| `event.id` | Unique within its source and stable across runs. Dedupe on `(source, id)`. A file record's `id` is unique only while the source's state lasts: a file source removed and added again, or run without `--state`, numbers its rewinds from 0 again. |
| `event.time` | When it happened at the source; for a Pub/Sub message, when it was published; for an IAM binding, when the poll that found it was answered; for a command, when the poll that found it finished, or when a stream's record was read. |

Replays come first, in their original order, then new events, then quiet
reports. A failure or outage is never printed again; a quiet report is, until
acknowledged, but never wakes you.

Each event type then carries its own fields: for Slack, `conversation`, `ts`,
`thread_ts`, `user`, `bot_id`, `username`, `subtype` and `text`, plus an
edit's `edited_ts`, while an announcement carries `conversation`,
`thread_ts`, `since`, `latest_reply`, and its thread's first message's
`user`, `bot_id`, `username` and `text`; for GitHub, `repo`, `pull` and `url`, and `user` on all
but a checks conclusion; plus a
comment's or review's `body`, a review's `state` and `comments` (each with its
`path` and `line`), a head change's `before` and `after` SHAs and new head
commit's `message` (its `user` is the committer), a state change's `state`
(`merged`, `closed`, `reopened`, `ready_for_review` or `converted_to_draft`),
and a checks conclusion's `head`, `conclusion` (`success`, `failure` or
`cancelled`), and `failed` and `pending` check names; for a file, a record's
`offset`, where its line starts, and `record`, the object kept to `fields`,
with an `id` of `<rewinds>:<offset>`, and a rewind's `reason`, `replaced` or
`truncated`; for git, a commit's `sha`, which is also its `id`, `subject`,
`author`, `email` and committer `time`, a forced move's `before` and `after`,
and a skip's `count`, `before` and `after`; for Pub/Sub, a message's
`attributes` and `data`, kept to `fields`, and `error` when its payload can't
be reported, with the message ID as its `id`; for an IAM binding, `resource`,
`role`, `member`, `condition`, with its `title` and `expression`, or `null`,
and the policy's `etag`, with an `id` of `<added|removed>:<n>:<digest>`, `n`
counting the polls that found a change; for a command, a changed poll's
`output`, with an `id` of `changed:<n>`, or a record's `record`, kept to
`fields`, with an `id` of `<n>:<id>` from a poll, `n` counting the polls that
reported a change, or the record's own id from a stream; for
`botwatch.source_failed`, `error`, why the source failed; for
`botwatch.source_down` and `botwatch.doorbell_failed`, `error`, why it went
down; and for
`botwatch.source_quiet`, `quiet_since`, when the source last had events, or
when a run first saw it, if it has had none since, and `due`, when the report
fell due, which is also its `id` and `time`. Diagnostics go to stderr. The
exit status is 0 after a normal run, 2 for a bad config, state file or
environment, a state file that changed while the run used it, as by another
run's save or an edit, or whose lock another run held on to, or an output
nobody reads any more, and 130 or 143 after SIGINT or SIGTERM, which is how a
newer run on the same state file ends an older one. See the
[CLI reference](docs/cli.md).

## Learn more

- [Design](docs/design.md): how botwatch works and why.
- [CLI reference](docs/cli.md).
- [The doorbell contract](docs/doorbell.md), for publishing doorbells.
- [Issue tracker](docs/issues/README.md), including the
  [design proposal](docs/issues/0015.md) it was built from.

## Status

Early, but working: new messages in Slack conversations and threads, edits
made soon after their posting, and replies in unwatched threads; new
comments, reviews, pushes, state changes and checks on GitHub pull requests;
records appended to JSON-lines files; commits landing on local git refs; and
messages on Pub/Sub subscriptions.
Sources that have gone quiet are reported, for the caller to prune. Deletions
and reactions aren't reported yet.

## License

[Apache License 2.0](LICENSE).
