# botwatch design

How botwatch works, for someone who has never seen it. This document
describes the code, and the code wins any disagreement; a PR that changes what
is described here updates it. For the reasoning that led here, see the design
proposal, [0015](https://github.com/kroeplex/botwatch/blob/HEAD/docs/issues/0015.md), and the Rust implementation's,
[0026](https://github.com/kroeplex/botwatch/blob/HEAD/docs/issues/0026.md).

## The problem

An agent that reacts to outside activity has to notice it. Polling costs a full
agent turn per tick whether or not anything happened, and it delays every event
by up to a whole interval. botwatch turns the poll into a block. One process
waits on every source at once, prints what happened, and exits. The caller acts
on that output and runs it again.

Three properties shape everything below:
- **One-shot.** There is no daemon. All memory between runs is a state file
  the caller holds.
- **Cheap to wait, prompt to wake.** An idle run costs one blocked process. A
  burst of events costs one wake, not one per event.
- **Nothing lost.** However a run ends, and whatever its reader does with the
  output, no event is skipped, and an event the caller hasn't acknowledged is
  printed again.

## Sources, updates and events

A **source** watches one thing, such as one Slack conversation's top level,
one Slack thread, one GitHub pull request, one JSON-lines file, one ref of a
local git repository, one Pub/Sub subscription, one Google Cloud
resource's IAM policy, or the output of one command of the caller's own. In
code, a source is a value with the methods of the `Source` trait
(`source.rs`): `next`, a future that resolves to the source's next step;
`changes`, which says what the update `next` last delivered does to the
sources beside it; `saved`, which tells it the run has saved that update; and
`follow`, which asks it to say when it works again. A sketch:

```rust
// A sketch of source.rs.
pub enum Step<S, E> {
    Update(Update<S, E>), // the events and the state after them
    Down(Fault),          // gone down, and still trying
    Failing(Fault),       // a read failed, and it's still trying
    Up,                   // followed, and it works
    Done,                 // a one-pass source has made its look
}

pub struct Update<S, E> {
    pub events: Vec<E>, // zero or more, in source order
    pub state: S,       // the source's full state after these events
}

pub trait Source: Send {
    type State: Serialize + DeserializeOwned + Send;
    type Event: Serialize + Send;

    fn next(&mut self) -> impl Future<Output = Result<Step<Self::State, Self::Event>, SourceError>> + Send;
    fn changes(&mut self) -> Changes<Self::State>; // none, unless it says
    fn saved(&mut self);
    fn follow(&mut self);
}
```

- **Creation.** A source is built from its previous state, or from none to
  start from now. Its first update is always a *checkpoint*: no events, just
  its starting state. A fresh source that has to look at what it watches to
  find its start, such as where a file ends, looks in its first `next`.
- **Lifetime.** A source steps for as long as the run asks. The run stops it
  by dropping it, which can happen at any `.await`, a pending `next`
  included, so a source cleans up synchronously as it's dropped, and leaves
  what has to be awaited, such as handing back what Pub/Sub leased, to the
  [service](#source-types-and-services) it's on. It fails by resolving `next`
  with a `SourceError`, or by panicking, in `next` or in `saved`.
- **Saved.** The run calls `saved` right after the save that holds an update
  lands, before it writes the update's records or awaits anything, and calls
  `next` again only after that, so a source knows which of its updates are
  saved. One dropped
  before it's told treats its last update as unsaved. A source acknowledges
  what it reported to where it came from in `saved`, such as Pub/Sub messages
  and answered rings, and what it drops unreported in `next`, such as a
  Pub/Sub message that matches no rule, since no saved state accounts for it.
- **Changes.** With an update, a source can start other sources and end some it
  started: `changes` gives the key and first state of each it starts, with the
  source itself, and the keys of those that are over. The run takes them in with
  the update, so one save holds it, the state each started source starts from,
  and the removal of each ended one's state and activity, and no kill can come
  between them. It then asks each started source for its first step. A source
  that's over ends itself, with `Done`, and its buffered events stay buffered.
  Only a Slack top level that [follows threads](#following-threads) does any of
  this.
- **Failing.** The source says each read that fails: `Failing`, unless that's
  `Down` or fails the source. A `Fault` holds the error, how far the read got
  on the network, and whether it's an outage that another source reports.
- **Followed.** A read that succeeds and finds nothing is silent, unless the run
  follows the source: `follow` asks it to say `Up` for the first read that
  succeeds from a given time on. While part of the source is still unread, it
  says `Reached` instead: its service answered, which ends no outage. The run
  asks at once of a source that's broken, as far as it knows, and every few
  minutes of one that uses the network
  ([when a failure is news](#when-a-failure-is-news)). Being asked makes no
  source read any sooner.
- **One pass.** Built for a [peek](#peek), a source makes its opening poll
  from its state, delivers an update if the poll found anything, and is then
  done.
- **State.** A source's state is a type of its own that only the source
  interprets, which the state file keeps as the source serializes it, tagged
  with its type. Whoever consumes the updates handles each one whole: the run
  saves its state together with its events, then writes the events. The state
  always accounts for exactly the events written, each either acknowledged or
  still buffered, so no separate step can get them out of step.

**Pollers.** Most sources only poll. A **poller** (`Poller`, `driver.rs`)
implements the poll: what's new since the state last delivered, the state to
save with it, and when the source was last active. The **driver** (`Driver`)
turns a poller into a source, and owns what every polling source shares:
pacing, by activity for a Slack source, prompts to poll at once, such as a
doorbell's ring, the [capped delay](#the-capped-delay), one-pass mode,
counting failed polls into `botwatch.source_down`, and saying which polls
fail, and that one succeeded, if the run follows the source.
- **A failed poll** returns a `PollError` that says what it means:
  `Transient`, counted, and reported down at the third in a row
  (`DOWN_AFTER`); `Down`, an outage of an API, or of the
  [command that prints its token](#tokens-from-a-command), reported at once
  ([outages](#slack-and-github-outages)); `SharedDown`, an outage another
  source reports; or `Refused` or `Fatal`, which fail the source, `Refused`
  when its service was reached and answered with an error.
- **A poll that succeeds** may still leave part of the source unread, as a Slack
  top level's leaves the [threads it follows](#following-threads). The poller's
  `condition` says so: `Working`; `Unknown`, while a part hasn't been read yet
  in the run; or `Down`, with the outage of a part. The driver delivers what the
  poll found either way. It ends an outage, or says `Up`, only at `Working`. At
  `Unknown`, it says `Reached` in its place. At `Down`, it reports as after a
  failed poll that reached its service, since this one did, however far the
  part's own read got.
- **Progress** a poll makes without events, such as past records no rule
  matches, is saved as a checkpoint at once, or for a file, at most once a
  minute (`checkpoint_interval`). A poll that changes nothing delivers
  nothing.
- **A fresh start** that needs a look at what's watched is found as the
  source first starts (`Deferred`), and for Slack and GitHub, tried again
  through an outage.

A Pub/Sub source and a command stream implement `Source` themselves, since
what they hold is leased from Pub/Sub or read from a running command.

An **event** is a JSON object with a `type` namespaced by its source type
(`slack.message_posted`), or by `botwatch` for events the run emits itself
(`botwatch.source_failed`, `botwatch.source_down`, `botwatch.source_quiet`),
or a peek does (`botwatch.source_unchecked`). Every event has an `id`,
unique within its source and stable across replays, and a `time`. Each source
type's events are a Rust type of its own, tagged by `type`, so the set of
event types is closed: the CLI's are those of the types it registers.

A source's **key** is derived from what it watches: `slack:C0123456789`, or
`slack:C0123456789/1785600000.000200` for a thread, `github:octo-org/octo-repo#26`,
`file:/home/me/session.jsonl`, `git:/home/me/repo#refs/heads/main`,
`pubsub:projects/my-project/subscriptions/alerts`,
`gcp_iam:buckets/my-bucket#user:alice@example.com`, or `command:app-log`,
from the name a command source is given. A source can therefore
never inherit another source's state, and the state file needs no migration
when sources are added or removed.

## Source types and services

The run doesn't match a closed set of sources: it runs **source types**,
registered by their config's `type` in a `Registry` (`registry.rs`), and the
CLI registers its seven (`types.rs`). A type can't be a factory per source,
since Slack's thread discovery spans a conversation's sources, so each type:
- reads its sources' settings and its defaults, as a `SourceSettings`, which
  gives each source's key and `quiet_after`, checks what serde can't, and
  [resolves](#editing-the-watch-set) the type's defaults;
- says whether its sources read a token, which a config can name [a
  command](#tokens-from-a-command) for;
- declares the services its sources need, such as the Pub/Sub engine;
- builds all of its sources at once, for a run or a peek (`Policy`), from
  their settings as they run, every stored state of the type, configured or
  not, and the services: one source for each config, under its key, and the
  stored states of sources no longer configured that it still needs kept,
  each with the source that needs it (`Built`);
- says whether it can read a stored state, for [`wait
  --check`](#a-new-version-of-itself).

A type implements `TypedSourceType`, with its settings and its state typed, which a blanket
impl runs as the registry's erased `SourceType`. That derives each source's
key and quiet time, and checks that the type built one source for each
config, under its key. A built source is a `BoxSource`: its state and events
are JSON values, behind a boxed future, and that's all the engine sees, so a
Rust program can run the engine with source types of its own.

**The config** is YAML 1.2, or JSON for a path ending in `.json`, with its
merge keys applied (`yaml.rs`), so `yes`, `off` and `1_000` are strings: an
`include` pattern of `no` is the text `no`, and `discover_threads: yes` fails
the config. A setting reads only a value of its own type, with no coercion
between types, such as of `"26"` or `26.0` to an integer; one that takes more
than one type, as an `include` pattern takes any scalar, says so. Patterns
use the `regex` crate's syntax, and one with a lookaround or a backreference
fails the config, saying so (`pattern.rs`). The config keeps each source's
settings as written, tagged with its `type`, and each type's defaults as
written, which only their type reads. The registry checks a config through
the types: a source of a type not registered, or watched twice, fails it, as
does a token command for a type that reads no token, and a type checks what
it reads beyond its sources, as the Pub/Sub type checks that no source is on
the doorbell's subscription.

**Services** are the per-run resources that sources share (`service.rs`):
the Pub/Sub engine, `pubsub`; the doorbell, `doorbell`, which runs on it;
and the [process supervisor](#stopping-commands), `supervisor`, which
command sources need, and any type whose token a command prints.
- **Starting.** Each `ServiceType` is registered by name, and declares the
  services it needs. A run starts those the types need, and those the config
  sets, whether or not a type needs them, as a doorbell is, each once and
  after those it needs, before any source is built. If one fails to start,
  or a source can't be built, those started are closed again.
- **Opening.** A service can open once the buffer is replayed, before any
  source starts, as the doorbell's subscription does.
- **Reports.** A service reports what goes wrong, such as a subscription gone
  down, through a stream that the run drains beside the select, writing each
  report as it comes.
- **Closing.** The run closes the services once every source is dropped, in
  the reverse of the order they started, so the doorbell closes before the
  engine it's on. A dropped source can't await, so what it leaves to finish,
  such as handing back what it leased or stopping its command, the service
  finishes as it closes.

## The run

`botwatch [run] --config watch.yaml [--state state.yaml] [--ack SEQ]`:

1. **Load.** It loads and validates the config. Given a state file, it takes
   its [lock](#the-lock), and then loads it, keeping the text it read, having
   [migrated](#migrating-from-0x) a file 0.x wrote. Any of these failing
   exits 2 before anything starts. So does a state file in a
   directory botwatch can't write to, `--ack` without `--state`, a token a
   source reads that's not set and that no command prints, a stored state
   its source's type can't read, and a Pub/Sub source without `--state`,
   since it consumes what it reports and needs a durable record of it. It
   applies `--ack`, dropping the buffered events up to its `seq`
   ([acknowledgement](#acknowledgement)).
2. **Start.** It starts the services the config needs: the
   [Pub/Sub engine](#the-pubsub-engine), if the config has a Pub/Sub source
   or a doorbell, and then the [doorbell](#the-doorbell), if it has one, and
   the [process supervisor](#stopping-commands), if it has a command source,
   or one whose token a command prints.
   Then each source type builds its sources from their stored states. A Slack
   top level that discovers threads is also told which of its conversation's
   threads have sources of their own, and given the positions of those just
   removed ([thread discovery](#thread-discovery)). One that follows threads is
   given the states of those it goes on following, and starts them with its
   starting checkpoint ([following threads](#following-threads)). A source
   starts only once the select asks it for a step.
3. **Replay.** It writes the buffer, in order, before anything new.
4. **Select.** It opens the services, such as the doorbell's subscription,
   within 10s, and then waits on every source at once. Each source's pending
   `next` is a future that owns its source, in a `FuturesUnordered`, so the
   run needs no task or channel per source. For each update, it adds the
   events to the buffer, and once a save of the state file that holds them
   has landed, tells the source with `saved`, then hands the records to the
   writer and asks the source for its next step, and those the update started
   for their first. Saves go one at a time,
   beside the select, which goes on with every other source meanwhile.
   Beside the sources, it writes what the services report.
5. **Depart.** The select waits up to `quiet_timeout` for something that
   wakes the caller: an update with events, or a source's failure that's
   [news](#when-a-failure-is-news). Then it waits exactly `linger` more,
   counted from that. Then it
   saves and writes what it has taken in, and drops every source, which
   hands the commands still running to the process supervisor, which sends
   each SIGTERM ([stopping commands](#stopping-commands)). Then it closes the
   services:
   the supervisor, which gives those commands their grace and kills what's
   left, the doorbell, and then the Pub/Sub engine, which hands back what's
   leased and drains its acknowledgements.
   - If the buffer holds an event that still wakes the caller, the linger
     starts with the select instead. Replays riding along, quiet reports, and
     reports of [threads dropped](#following-threads) never start it.
   - Checkpoints, failures that aren't news and the doorbell's never start
     the linger, nor move the quiet timeout.
   - Both are timed on the runtime's monotonic clock, which stops while the
     machine sleeps, so a run that spans a sleep lasts that much longer by
     the wall clock.
   - A [wait](#the-wait) can cut a round short, which departs as the quiet
     timeout does. It has no effect once the linger has started.
   - If every source has failed and none of that is news, the run still lasts
     the quiet timeout, so a loop around botwatch is paced rather than
     spinning. Once the linger has started, the last source failing departs at
     once.
6. **Report.** If it has written a record that wakes the caller, new or
   replayed, it reports each source that has gone quiet
   ([quiet sources](#quiet-sources)).
7. **Save.** Once the writer has written everything, it saves the state file
   once more: under `ack: exit`, with the buffer emptied, and each failure it
   told the caller of acknowledged; otherwise, with each event it replayed
   marked `replayed`. The saved state holds each configured source's state
   from its last update, its activity, and its failures, if it's broken.

**Records.** Each line of output is a `Record` (`record.rs`): `seq`, `replay`,
`wake`, `source` and `event`. `replay` is true for an event from the buffer, and
for a source's failure that the caller has been told of and hasn't acknowledged.
`wake` is true for a new event, for a replay that hasn't woken the caller
before, and for a source's failure that's [news](#when-a-failure-is-news). It's
false for a replay riding along, for any other failure, for a quiet report and
for a `slack.threads_dropped`, so a caller can tell a run that printed nothing new.

**The engine** (`engine.rs`) runs the replay, the select, the departure, the
report and the final save as a library with no process assumptions: it takes
the sources and their services, the loaded state and its store, the writer
and a stop token, and returns how the run ended. Exit codes, stdout, signals
and the lock belong to the CLI.

**Saving.** The engine's ledger is the run's only saver, through the state
file's `StateStore` (`state.rs`). It takes in what's to be saved into the
state it holds: during the select, a source's update, the `seq` of an event
the run emits, or a change in whether a source is broken, and after it, the
run's quiet reports. The services report
going down through the stream the select drains beside the sources, and only
a source's own update moves its saved state.
- **One at a time.** A save runs on a blocking thread, beside the select, and
  saves the state as it stands when it starts. What's taken in while one is
  in flight rides the next, together, so a slow save, such as a sync on a
  busy disk, holds up only what waits for it: every other source goes on
  being polled, and what they deliver meanwhile costs one more save, not one
  each.
- **What waits.** A source whose update is taken in waits for the save that
  holds it, and is told and asked for its next step once it lands, so it has
  at most one update unsaved. A save's records are written once it lands, in
  `seq` order, so saves landing in order keep print order.
- **What it writes.** Each save writes the whole state file atomically,
  through a temporary file and a rename: the source states, each source's
  activity, the failures of those that are broken, the buffer, `next_seq`,
  and a fresh random `generation`. That comes last, so a state file without a
  whole one has been emptied or cut short since, and is refused. A file from 0.x
  is refused only for part of one, since 0.x wrote none before 0.9. Only a
  missing file is a new one. The
  directory's sync after the rename makes the save durable; the file's own
  sync before it only keeps the rename from landing without its data. On
  macOS, where a full sync (`F_FULLFSYNC`) flushes the drive's whole cache,
  the file's is a barrier (`F_BARRIERFSYNC`), so a save flushes the drive
  once; elsewhere, it syncs the file's data.
- **What a later version may add.** A run ignores a field that it doesn't know,
  at the top or in what a source keeps, and its next save drops it. So a user
  can go back to an earlier version, which costs only what the field was for. A
  later version raises the file's `version`, in the files that need it, if it
  adds a field whose loss could cost an event, or if it leaves out a known field,
  writes it in another way, or gives it a new value. Its deployment notes say so,
  since nobody can go back from it with the same file. Two checks hold it to this:
  a unit test that it writes each of 1.0.0's fields as 1.0.0 did, and
  `scripts/test_going_back`, which runs 1.0.0's conformance tests on both versions
  in turns. Neither notices a field or a value that's new, so look out for those
  in review. A run refuses a `version` it doesn't know. A 0.x file has no
  `version`, and nothing adds to its format, so any unknown field at the top of
  one is refused: the file could be anything, and a run would replace it.

Before each save, the store checks that the file still holds, byte for byte,
what it last read or wrote, which holds the generation. If it doesn't, the
file has changed under the run, as when another run has saved it or it has
been edited, and the run exits 2 before any further save or acknowledgement.
The check and the rename aren't atomic, so two saves moments apart can both
pass, and the loser is caught at its next save. The [lock](#the-lock) keeps
two runs from saving at all; the check stays for filesystems where `flock`
doesn't hold. A save drops the state, activity and failures of sources no
longer configured, except the state and activity a source type keeps: a
removed or followed thread's are kept until the top level that discovers or
follows its conversation's threads, which it seeds or which goes on following
it, has saved its starting checkpoint. Those of a source that another
started stay until it's over. A save that fails exits 2.

**The writer** (`writer.rs`) drains records to stdout from a thread of its
own, flushing each line, so a reader that stops draining a pipe holds up only
the run's exit, never its sources. Its file descriptor is a duplicate of
stdout's, and the process exits without waiting for it, so that a write
stuck on such a reader doesn't hold up exiting either. A run whose writer
fails, because its reader has gone, doesn't end normally: it skips the final
save, and exits 2.

**Signals.** SIGINT and SIGTERM cancel the run's stop token, a
`CancellationToken`, and exit 130 and 143. The run stops on the token, never
by being dropped, since dropping can't await its services' close: the select
ends once a save in flight has landed and its records are written, the
sources are dropped, those with an update taken in since unsaved, and the
services close in full. Everything the run wrote is already saved, so it
skips the quiet reports, the final save and the wait for the writer; under
`ack: exit`, a final save would acknowledge output the caller may never read.
A newer run on the same state file ends one this way ([the lock](#the-lock)).

**Failures.** A source whose `next` fails, or that panics, in `next` or in
`saved`, is reported as a `botwatch.source_failed` event with a fresh id, and
is dropped for the rest of the run. Each pending `next` catches a panic, so a
panic fails only its source. The source keeps the state from its last update
before the failure. Errors that are only transient
never get this far: a Pub/Sub source's engine reports a subscription that's
down as `botwatch.source_down` and recovers within the run, a command source
counts failed runs and reports the third in a row likewise, and a Slack,
GitHub or `gcp_iam` source reports its API down once a call's retries run out
([outages](#slack-and-github-outages)). A failure, like a `botwatch.doorbell_failed` or
a `botwatch.source_down`, carries a `seq`, saved before it's written, but is
never buffered: it describes the run it happened in, and the next run retries.
Whether it wakes the caller depends on whether it's
[news](#when-a-failure-is-news).

### The lock

A run with a state file holds an `flock` on a sidecar beside it,
`<state>.lock`, for as long as it runs, and a [wait](#the-wait) for all its
rounds, so that only one run at a time reads and saves it, which a source whose reads can't be repeated needs
([RFC 0022](https://github.com/kroeplex/botwatch/blob/HEAD/docs/issues/0022.md)). The logic is `Lock::take`, in `state.rs`.
- **Taken first,** before the state file is loaded, and released as the
  process ends. The descriptor isn't inherited, so a child process can't keep
  it.
- **The newest run wins.** A run first tries the lock without waiting. If
  another holds it, it reads the PID that run wrote in the sidecar's first
  line, ignoring one that's empty, unparsable, from another host or its own,
  sends that PID SIGTERM, and waits up to 10s for the lock, which covers a
  closing run's acknowledgements. It reads the sidecar again on each try, since
  a holder that has just taken the lock may not have written its own yet, and
  signals a new PID it names when that holder is a [peek](#peek) or a wait,
  which may take the lock just as the old holder releases it. A newer run that
  takes the lock meanwhile isn't signalled, so the newest run still wins. A run ended
  this way exits 143, as on any SIGTERM, and doesn't save again; whatever it
  pulled from Pub/Sub and didn't acknowledge is delivered again. If the lock
  still isn't free, the new run exits 2.
- **The sidecar.** A run that takes the lock truncates the sidecar and writes
  its host and PID as its first line, such as `laptop 4242`, and truncates it
  again as it releases the lock, so a PID left there names a run that holds
  it. Until the run starts, SIGTERM ends it with 143 too. A
  [peek](#peek) holding the lock writes the same first line, so a newer run
  signals it like any holder, and a second line, `peek`. A wait writes `wait`
  there, and then a line of JSON that names itself and its
  [owner](#one-wait-at-a-time), each by its PID, start time and name. A
  botwatch without `wait` reads only the first line, and whether the second is
  `peek`, so it takes a wait for a run, and stops it as one.
- **Never unlinked.** Removing a held lock's file would let a third run lock a
  fresh one.
- **Every config.** The lock applies whatever the sources. A run without a
  state file takes none.

### The buffer

The state file holds a **buffer**: every event written and not yet
acknowledged, quiet reports included, in the order written, each with its
source key and its `seq`.
`next_seq` is the `seq` the next record takes. `seq`s increase in print order
and are never issued twice: each is saved before it's written, and a new state
file starts `next_seq` from the clock, in milliseconds, so a `seq` from a
deleted file can't come round again.

The buffer and the source states move only together:
- An update's events join the buffer in the same save that records its state.
- An acknowledgement only removes events from the buffer.
- A replay writes what's in the buffer, and never asks a source.

A removed source's buffered events stay until acknowledged, and are replayed
like any other, since removing a source means to stop watching it, not to
forget what it reported.

### Acknowledgement

A config's `ack` chooses what acknowledges a run's output:
- **`explicit`**, the default: only the caller does, by naming the last record
  it handled when it starts its next run, as `--ack SEQ`. That drops every
  buffered event up to and including `SEQ`, and never fails the run: `0`
  acknowledges nothing, a `SEQ` issued but no longer buffered drops nothing
  more, and one never issued acknowledges nothing, with a warning on stderr.
- **`exit`**: a run that ends normally acknowledges everything it wrote, in
  its final save. The buffer then holds only the events of runs that didn't.

Every run writes the whole buffer before anything new, so a caller that
acknowledges the last `seq` it read acknowledges exactly what it read. A stale
`SEQ` acknowledges less, never more.

A wait also takes `--ack last`, which acknowledges [what the last wait printed
to the same owner](#acknowledging-the-last-wait).

**Replays wake once.** A replayed record has `replay: true`. Its `wake` is true
until a run that replayed it has ended normally, which marks it `replayed` in
the buffer; after that it only rides along with later wakes, with `wake:
false`, until acknowledged. So a caller that never acknowledges isn't woken
again and again by the same events. A quiet report or a `slack.threads_dropped`
never wakes, new or replayed, so a buffered one never starts the linger.

**Delivery** is at-least-once, with acknowledgement. Every run writes the
unacknowledged events again, first, until they are acknowledged. A replayed
event keeps its `seq` and `id`, and callers dedupe on `(source, id)`.

### Migrating from 0.x

A state file starts with `version: 1`, its format's. One without a `version`
is 0.x's, which a run migrates as it loads it, under its lock:
- It reads the file by YAML 1.1's rules, as 0.x's PyYAML wrote it, so that a
  scalar 0.x writes plain, such as a command id `2e5`, reads as the text it
  was. Everything else botwatch reads is YAML 1.2.
- It carries every stored state, configured or not, so a thread removed
  before the upgrade still seeds its top level; when each source was last
  active; and the buffer, each event with its `seq`, `id` and `replayed`
  mark, and `next_seq`, so an `--ack` from 0.x's output acknowledges the
  same events.
- It keeps the 0.x file beside the new one, as `state.yaml.0x`, for 0.x to
  pick up from where it left off, and saves the state in 1.0's form.

A peek, or `show`, reads a 0.x file the same way and leaves it as it is. A
state file of another `version` fails to load.

### Quiet sources

A caller that adds a source for every thread it joins rarely removes any, and
the sources that have gone quiet for good keep costing calls. botwatch keeps
the record the caller would need to prune them, and reports a source that has
been quiet for its `quiet_after`, and again after every further `quiet_after`
it stays quiet. Removing it stays the caller's call: a run never edits the
config. [RFC 0016](https://github.com/kroeplex/botwatch/blob/HEAD/docs/issues/0016.md) has the reasoning. The logic is in
`quiet.rs` and the engine (`engine.rs`).

- **Activity.** The state file's `active` holds, for each source, an
  `Activity`: `at`, when it was last active, by the local clock to the
  millisecond, and `reported`, when its last report was made, if ever. Activity
  is an update a source delivers in the run with an event in it that wakes the
  caller, after its exclude rules, and is saved with that update. A replay isn't
  activity, nor is an update whose events were all excluded, which reaches the
  run as a checkpoint. What a source that another
  [started](#sources-updates-and-events) delivers is the other's activity, since
  the two are one entry in the config.
- **Starting.** A configured source with no entry, such as a new one, or every
  source in a state file without `active`, starts its quiet time at the run's
  start. Nothing is backfilled from its own state.
- **Dropping.** An entry is kept and dropped by the same rule as its source's
  state, so a source removed and added again starts afresh.
- **When a report is due.** The first `quiet_after` after `at`, and each later
  one `quiet_after` after `reported`, when that's no earlier than `at`. A
  report made before the latest activity belongs to an earlier stretch, so
  activity needs no reset. A report that falls due between runs is made by
  the next run that wakes, however late, so a long gap yields one report.
- **The report.** `botwatch.source_quiet` carries `quiet_since`, the source's
  `at`, and `due`, when it fell due. Its `id` and `time` are `due`, under the
  source's own key. `due` follows from saved state alone, so a report written
  again after a crash is identical.
- **Only with a wake.** A run reports once its select has departed, and only
  if it has written a record that wakes the caller, new or replayed, so a
  report always rides along with output the caller reads. Under `ack: exit`,
  a run that timed out would otherwise acknowledge a report nobody looked at.
- **Saving.** The reports go through the same save-then-write as every record,
  in one save that also records each source's `reported` as the time they
  were made, before the run's final save. They're buffered and acknowledged
  like events.

### When a failure is news

A source's failure wakes the caller when it's news, so that a broken source's
silence isn't taken for a quiet day, and only then, so that a loop around
botwatch doesn't spin on a source that stays broken.
[0028](https://github.com/kroeplex/botwatch/blob/HEAD/docs/issues/0028.md)
has the reasoning. The logic is in `health.rs`, which keeps a `Health` for
each source, and the engine (`engine.rs`). It needs a state file. Without
one, nothing says what was broken before, so no failure wakes the caller, and
nor does one in a peek, whose exit status covers it.

- **What's kept.** The state file's `failures` holds, for each source that's
  broken, a `Failure`: `told`, what the caller has been told, `down` or
  `failed`; `unacknowledged`, the `seq` of the last record that told it;
  `owed`, how it's to be told again, with a `wake` or as a `replay` only;
  `down_for`, how long an outage has lasted
  that it hasn't been told of, and `awake_for`, how long that is by the time
  awake; `unconnected`, whether the source failed to connect at its last try;
  `woke_at`, when the source last woke the caller for being broken; and the
  `start_after` its config had. A source that works has
  no entry, but for its `woke_at` until that's an hour old. `failures` is left
  out while it's empty, so a 1.0 from before it still reads the state file
  then. The format's `version` is the same, since a file without `failures`
  reads the same in both.
- **A failure is news** if the source worked before, or if the caller has only
  been `told` that it's down, since a source that has failed isn't tried again
  until the next run. A new source counts as working. The record has
  `wake: true`, and the save it waits for marks the source `told`. From then
  on, until the source works, its failures and outages have `wake: false`,
  whatever their errors say.
- **An outage is news** once it has lasted 30 minutes (`OUTAGE`). The run then
  writes `botwatch.source_down` again, with `wake: true` and the error of the
  read that has just failed.
  - **It starts with the first read that fails,** before the source counts as
    down, and goes on until one succeeds. So a command that each run gets to
    try only once still adds up. A source that hears of a
    [shared page's outage](#slack-and-github-outages) from another starts none.
  - **The time** goes by the runtime's monotonic clock. It leaves out what the
    machine spent asleep, the time between runs and the time offline. A later
    run counts from its start, on top of `down_for`. It's saved with everything
    else, and at least once a minute (`CHECK_EVERY`), so a killed run loses no
    more than that.
  - **It's told only as a read fails,** so a run never says that a source is
    down on the word of an earlier one. A source says each read that fails,
    `Failing` or `Down`, and a Pub/Sub engine each call. If the machine still
    looked offline then, and another source shows within a minute that it's
    online, the outage is told at once, unless the read couldn't connect.
    Otherwise a command that each run tries only once, as it starts, would fail
    each time before any service has answered.
- **Offline.** While the machine looks offline (`network.rs`), an outage's 30
  minutes don't run, a command's included, since it may need the network too.
  - **It looks offline** while a source that uses the network failed to connect
    at its last try, and none reached its service at its own in the last 15
    minutes (`REACHED_FOR`). Slack, GitHub, Pub/Sub and `gcp_iam` sources use
    it.
  - **What a try shows** is its `Reach`. A failure to look up a name or to
    connect is `Unconnected`. A 5xx, a timeout once connected or an error answer
    is `Reached`, and shows that the machine is online. It counts for only 15
    minutes, since a source that's seldom read, or that its service has refused,
    would otherwise go on showing that once the network has gone. A
    [token command](#tokens-from-a-command) that fails is `Unknown`, and shows
    neither, even if it needs the network.
  - **An outage whose last try couldn't connect** isn't told, however long the
    machine looks offline. The cost is that a service that's the only one a run
    watches, and that can't be connected to, never wakes the caller. Each run
    still reports it, with `wake: false`.
  - **Any other outage** is told once it has lasted 12 hours awake
    (`OUTAGE_OFFLINE`), since it may have a cause of its own, such as an expired
    login beside a service that's gone. That time, `awake_for`, starts again at
    each try that couldn't connect, so that an outage of the network doesn't
    count once it's over. If the caller is owed being told again, that takes as
    long once more, or until the machine is online.
  - **With only commands, files and git,** nothing shows it, so all the time
    awake counts towards the 30 minutes.
  - **To hear of reads that succeed,** a run
    [follows](#sources-updates-and-events) each source that uses the network:
    until it has reached its service, and then again from 5 minutes after each
    such read, so that a source that goes on working goes on showing it. A
    source that's only partly read shows it too, with `Reached` or with the
    outage of a part, though it doesn't count as working.
  - **A client gives up on connecting** after 10s (`http.rs`), sooner than on an
    answer. Otherwise a network that drops every packet would look like a service
    that doesn't answer.
- **Outages told together.** When an outage wakes the caller, the run also
  tells it of each other that it has seen in this run and that would be news
  within 5 minutes (`JOINS_EARLY`). One cause can so take several sources
  down a few minutes apart, and wake the caller once.
- **Working again** clears the entry, but for `woke_at`. The run hears of it by
  following the source, and saves it at once, the only save that a read with
  nothing new costs. If that save is lost, the next run still has the source
  as broken, and follows it again. A source works:
  - for a poller, when a poll succeeds, or the look that finds its start, if
    that's its first poll;
  - for a Pub/Sub source, when a pull does, even an empty one. A subscription
    that opens may still refuse to be pulled from;
  - for a stream, when it prints a record, exits 0, or stays up for 5m.
- **Told again, until acknowledged.** If a run finds a source broken that an
  earlier run told the caller of, and the caller hasn't acknowledged it, the
  run says so again, with `replay: true`. One failed read shows that the source
  is still broken. The first time, that's news, with `wake: true`. After that,
  or while an outage can't be news since the machine looks offline, it has
  `wake: false`. So a caller that isn't there twice in a row still hears of it,
  as it does of an event.
- **Acknowledging it.** An `--ack` of the `seq` of the last such record, or of a
  later one, acknowledges it, and so does the normal end of the run that wrote
  it, under `ack: exit`. That `--ack` is the one the next run starts with: a run
  that starts with the failure still unacknowledged marks it `owed`, and saves
  that before it writes anything. Then only a record of the failure that comes
  later can be acknowledged. So acknowledging an event from a later run doesn't
  stand for a failure that nobody saw.
- **At most once an hour** (`WAKE_EVERY`). A source that works and then breaks
  again, or whose outage turns into a failure, wakes the caller no sooner than
  an hour after `woke_at`. A sooner failure is held, and written as soon as the
  hour is up. The run has dropped its source by then, so it's told even if the
  source has been fixed. The hour goes by the local clock, unlike an
  outage's 30 minutes, so that it takes in the time between runs and the time
  the machine is asleep. That clock can jump, so a run that holds a failure
  reads it at least once a minute, and a `woke_at` ahead of it counts as now. A
  run that departs first writes what it holds with `wake: false`, so every run
  says what's broken, and the next run takes the failure for news again. An
  outage that's news within the hour waits for the first read that fails after
  it. Telling the caller again doesn't wait for the hour.
- **A new start.** A source whose config gives a `start_after` other than its
  entry's is a new source, so its next failure is news. It keeps `woke_at`, so
  a caller that adds it anew before each run isn't woken each time.
- **Several sources** each have news of their own. What breaks during the
  linger goes out in the same run.

A `botwatch.doorbell_failed` is never news, since Slack sources go on polling
without a doorbell.

### Slack and GitHub outages

A Slack or GitHub source reports `botwatch.source_down` when its API fails,
rather than retrying in silence, and so does a
[`gcp_iam` source](#the-gcp_iam-source). The calls' budget is in `http.rs`,
and the reporting in the driver (`driver.rs`), as for a command poll.
- **A failed poll** is one with a call whose retries run out. A call retries
  server errors, network errors and timeouts after 1s, 2s, 4s, 8s and 16s,
  its `Budget`, and then fails with `HttpError::OutOfRetries`, which the
  poller returns as `PollError::Down`. An `ok: false` answer with one of
  Slack's own codes for failing, `service_unavailable`, `internal_error` or
  `fatal_error`, is a server error whatever its status, and one with
  `ratelimited` is rate limiting. The source logs it and polls again at
  its pace. A fresh source's start, such as Slack's newest message or GitHub's
  clock and head, is tried again likewise (`Deferred::retrying`).
- **Rate limiting never fails a poll.** A call waits it out, honouring
  `Retry-After` or GitHub's reset however long they are, and those waits
  spend none of its retries, nor lengthen their waits: the API is up, and
  says when to come back.
- **The report** is a `botwatch.source_down` under the source's key, with the
  error, once per run of failed polls, which a successful poll ends, and once
  more if the outage lasts long enough to be
  [news](#when-a-failure-is-news).
- **A shared Slack page** that can't be fetched is one outage for every
  source on its conversation that reads it, reported once, under the key of
  the source whose poll found it. The client records the outage on the page
  until a fetch succeeds: the fetch that finds it fails with its own error,
  and every caller after it, including one whose own fetch fails again, with
  `SlackError::SharedOutage`, which its poller returns as
  `PollError::SharedDown`, logged and never reported. A failed fetch is
  shared as a page is, with the callers asking within half their poll
  interval of when it began. If different sources find the page down in
  different runs, each counts how long its outage lasts, and each can wake the
  caller for it. A thread's own `conversations.replies` calls,
  and a top level's own `conversations.history` calls past the page, are its
  own, except that a [followed thread](#following-threads) leaves reporting to
  its top level.
- **Errors that aren't transient**, such as any other Slack error response or
  a GitHub 401 that outlasts its three retries, still fail the source, unless
  a command prints [another token](#tokens-from-a-command).
- **With a doorbell up**, a failed poll paces the next from its end, as one
  that succeeds does, and counts as beginning then too, so the doorbell's
  coming up during it prompts no poll straight after it.
- **In a peek**, a failed poll isn't a finished look ([peek](#peek)).

### Tokens from a command

A Slack or GitHub client calls with a fixed token, the environment's, or with
the one that a command prints, as the config's
[`tokens`](config.md#tokens) names it. The type's client holds either as
`Tokens` (`token.rs`), which sends each call.
- **One token for a type.** The command first runs at the first call that
  needs the token. A lock is held while it runs, so calls that need a token
  meanwhile wait, and share what it prints.
- **A refused token** is one that GitHub answers with a 401, or that Slack
  answers with `invalid_auth`, `not_authed`, `token_expired`, `token_revoked`
  or `account_inactive`. The call asks for another at once. If the command
  has printed one since the refused token, the call takes that. Otherwise the
  command runs again. So when it has a new one, the sources share that run,
  and each makes one refused call at most. That matters to GitHub, which
  turns away valid calls too after several with a bad token.
- **Giving up.** A call stops asking once the command prints the same token
  again, or the service also refuses one printed since the call's first
  refusal. Such a token is as new as the command has. The same token printed
  before that refusal, for another call, doesn't count, since the command may
  have a new one by now.
- **A brief refusal.** GitHub now and then refuses a valid token for a moment.
  So once a call has stopped asking, it's made again, with the three retries
  that a 401 gets. A refusal that lasts fails the source, as Slack's does
  without them.
- **A command that fails**, exiting non-zero, printing no usable token, or
  still running after 30s, is an outage, `PollError::Down`, since it often
  needs the network too: a laptop that wakes before its Wi-Fi does shouldn't
  lose its sources. Each source reports it, as each reports its API down.
  Calls share the failure until the shortest interval that any of the type's
  sources polls at has passed since, and the next one after that runs the
  command again. A command that can't be started fails the source, as a
  command source's does, since that takes an edit to put right.
- **What it prints** is sent to the service and goes nowhere else. An error
  names the config's key, the program, what went wrong and the last line of
  stderr. It calls a program that's the whole command "the command", since a
  list of one item may be a token, pasted where its command belongs. A config
  whose command isn't a list of strings is refused without quoting it, for
  the same reason. Only one line of printable ASCII without spaces is taken
  as a token, so a message that a program prints to stdout by mistake isn't
  sent to the service either.
- **How it runs.** As a [command source's poll](#the-command-source) does
  (`run_command`), under the process supervisor.

## The wait

`botwatch wait --config CONFIG --state STATE [--ack SEQ|last] [--owner PID]
[--replace] [--heartbeat DURATION [--heartbeat-by DURATION]] [--check]` runs botwatch
again and again, in one process, until a run leaves its caller something to
read. Each of those runs is a **round**: an ordinary [run](#the-run), through
`engine::run_round`, with a registry, services and sources of its own, so that
nothing of one, such as a token, reaches the next. The state file alone joins
them, as it joins any two runs, so a wait adds nothing to delivery. The rounds
are in `botwatch-cli`'s `wait.rs`, and what a round knows of its wait is the
library's `Wait`.
[0027](https://github.com/kroeplex/botwatch/blob/HEAD/docs/issues/0027.md) and
[0032](https://github.com/kroeplex/botwatch/blob/HEAD/docs/issues/0032.md) have
the reasoning.

**What ends it** is the first round that prints something for the caller to
read. That's any record but a source's failure with neither `wake` nor
`replay`, which the caller knows of or which may pass. It's what a caller's own
loop has to hand its agent. A record that doesn't wake leaves the round to its
quiet timeout, and the wait ends then: a replay that has woken the caller
before, or a `slack.threads_dropped`. So an agent whose turns fail is given
what it missed once per quiet timeout, until it acknowledges it. A quiet
report only comes along with a wake.

**A failure that isn't news is printed once in a wait,** the first for each
source and type, since every round would say it again. That goes for a
`botwatch.doorbell_failed` too, which is never news. One with `wake` or
`replay` is always printed.

**A round can be cut short** (`Wait::cut`), which acts as its quiet timeout
does: what it has taken in is saved and written, and the final save made. Once
something has woken the caller, a cut does nothing, and the round ends after
its linger. A wait looks out for four things every second, and cuts the round
for the first three:

- **The quiet timeout, by the wall clock.** The round's own timer stands still
  while the machine sleeps, and the wall clock doesn't.
- **The heartbeat,** if `--heartbeat` asks for one, by the wall clock too. If the
  round leaves nothing to read, the wait exits 124, as `timeout` does. A caller
  could run a wait under `timeout`, but that stands still as the machine sleeps,
  so a laptop's heartbeat would come after the prompt cache that it's to keep
  warm has expired. By then it's worse than none, as it has the whole prompt read
  afresh. So `--heartbeat-by` says when it's too late, and it's left out from
  then on.
- **A changed config.** The file is read and compared with what the round was
  started from, so it doesn't matter how it was changed: replaced, written to or
  linked elsewhere. A change that loads counts once two looks in a row have found the
  same. One that doesn't load, or a missing file, is given 5s (`BROKEN_FOR`),
  and then the wait exits 2.
- **An owner that has ended.** The wait stops as on a signal, and exits 4.

**A change that takes a place away counts only after 30s** (`GONE_FOR`), for which
the same places have to be gone. Other edits don't start that time again. The next
round drops the state of every source that isn't in its config, and it's gone for
good. But a file that's being written can load with sources missing, for as long as
whatever writes it pauses, and one that `remove` has written may be about to get the
source back from `add`. So the places are compared: the sources' keys, and whether
each Slack source finds threads, since the threads that it follows or has told of
are dropped along with that setting. A round goes on with the old config meanwhile,
and misses nothing from the sources there.

**Changes cut rounds 30s apart** (`CUTS_APART`), and one may come early. A round
polls every source as it starts, so this keeps a config that changes all the time
from calling Slack more than twice as often as one long run does. The early one
is for a file that was read half written, and is complete a moment later.

**A disk that hangs holds nothing up.** The config is read off the event loop, one
read at a time, and a read that takes longer than `BROKEN_FOR` counts as one that
failed. The state file is often on the same disk, and a round can't end before its
last save. So once a round has to end, for a signal, its owner, a config that
can't be read or a heartbeat, it's given 9s (`ENDS_WITHIN`), and in the last two
cases its linger as well. Then the wait exits without it, which is as safe as a kill. The 9s are longer
than the round's commands and Pub/Sub take to close, and shorter than the 10s that
the next wait waits for the lock.

### One wait at a time

A wait has an **owner** (`process.rs`): the agent's process, which the wait's
exit is meant to wake. It decides what a wait does that finds another holding
the [lock](#the-lock):

- **The same owner:** it exits 3, and the other isn't disturbed. So an agent
  that isn't sure whether it's waiting can start a wait and be told.
- **Another owner, or none for either:** it takes over. So a session always gets its
  events, whatever an earlier one has left running. It sends the holder SIGUSR1
  rather than SIGTERM, and the holder exits 3, so that an agent behind it knows
  not to start another. The holder has handled that signal since before it took
  the lock.
- **A run or a peek:** it sends SIGTERM, as a newer run does. A run that finds
  a wait does the same, whoever the owner is, and the wait exits 143.

A wait that's told to end clears its sidecar at once (`Lock::disown`), so that
one started meanwhile waits for the lock, rather than leave it to a wait that's
ending. The sidecar names the wait by its start time as well as its PID, so it's
known even once a laptop's host name has changed with its network, and one that
was killed isn't mistaken for a later process.

**Finding the owner.** A wait's parent won't do, since a harness starts each
command in a shell of its own. So it's the nearest ancestor that's neither a
shell nor a program that only runs another and stays until that ends, such as
`timeout`, `sudo` or `make`. `env`, `nohup` and `nice` leave no process behind
to skip. `--owner` names it instead.

If that ancestor is what runs people's shells and services, no agent was
found, and the wait has no owner: a terminal, a multiplexer, `sshd`, `cron`,
`launchd`, `systemd`, or what keeps a container up. The same goes for one that
can't be read, and for a wait whose parent has already ended, which
`launchd` or `systemd` has taken in. An agent that's PID 1 in a container is
its owner like any other.

The rule is made to err one way. Taking one agent for two costs a wake or a
replay. Taking two for one could have `--ack last` drop an event that nobody
read: a loop in a script, restarted by a service or run again in the same
terminal, isn't the loop that was given it. That's why a terminal is no
owner, and why such a script has to name itself, with `--owner $$`. The terminals
and service managers are a list of names (`HOSTS`), so one that's missing from it,
such as a terminal built into an editor, is taken for an agent. A helper
that isn't a shell and is started for each wait, such as `npx`, looks like an
agent, so there each wait has an owner of its own, and the agent's has to be
named.

A process is known by its PID and when it started. macOS says both through
`sysctl`, which also answers for other users' processes, and from a sandbox,
where `proc_pidinfo` doesn't. On Linux, they're in `/proc/PID/stat`, whose time
counts from the boot, so the boot's ID goes with it. There, a script's name is
its own, so its command line is read as well, which starts with its shell's. A zombie counts as
gone.

### A new version of itself

A wait can last for days, so between two rounds it looks for a new version of itself
(`program.rs`), and goes on as that one. Nothing but the state file joins two rounds, so the
next can as well be another version's.
[0034](https://github.com/kroeplex/botwatch/blob/HEAD/docs/issues/0034.md) has the reasoning.

- **What counts as new.** The wait looks up the name that it was started by: on `PATH`, or
  through a path's symlinks. It's another program if the file's device, inode, size or
  modification time differ from those of the file that's running. A process can be started by
  any name (`exec -a`), so a wait whose own name doesn't find it as it starts never looks.
  macOS tells a process its program's path, and not which file it was. So a wait whose program is
  replaced in the moment that it starts takes the new file for its own, and moves only with the
  next one.
- **It's tried first,** with the arguments that it's to have and `--check`, for up to 10s. It
  has to exit 0, and to print its name and version. On macOS, an empty file, such as one that's
  still being copied, runs as a shell script that succeeds. One that fails is tried again after
  the next round, and stderr is told why once for each file. A version without `--check` refuses
  it, so a wait never moves to one that couldn't move on.
- **`--check` reads each source's place** as its type does, those of threads that are followed
  too. Every run and peek does that as it starts, and exits 2 if it can't read one. So without
  this, the wait would move, and then wake its agent to say so.
- **`exec` keeps the process,** its PID and its start time. So a harness goes on waiting for it,
  its owner is still its ancestor, and the lock's sidecar still names it. The new version is
  started by the same name.
- **It gets what's left of the wait:** the config, the state file, the owner that was found, and
  the rest of the heartbeat's time. `--ack` and `--replace` have done their work. What's lost is
  which failures that aren't news were printed, so each can be printed once more.
- **The lock goes with the old program,** as its descriptor closes on `exec`. If `exec` fails,
  the wait still holds it. The sidecar is cleared first, so that nobody signals the new program
  before it listens, and then the wait looks once more for a signal of its own. Another run or wait can take the lock before the new one does, and that one
  then finds it held as it starts, with the owner's rule to go by.
- **Not while the config is changing.** The new program goes by the file as it is, and would
  drop a source that's only missing for a moment. So the wait moves only if the file still holds
  what the next round is to go by. A config that has ended the wait, since it doesn't load, is
  the exception: the new version may read it.

What `--check` prints, and the options of `wait`, are a contract between versions: an old wait
starts a new version by them.

### Acknowledging the last wait

A wait that ends with something to read, for a known owner, adds `waited` to
the state file in its final save: the last `seq` it printed, and its owner.
`--ack last` acknowledges up to that `seq` if the owner is the same process,
and otherwise nothing, and says why on stderr.

- **Printed means written.** The final save comes after the writer has
  drained, so `waited` never names a record that isn't out. A wait that's
  stopped, killed or taken over leaves it as it was.
- **A session that's closed before it reads a wait's output** is followed by
  another process, to which nothing is acknowledged, so it's given the events
  again.
- **It stays once it's acknowledged,** and plain runs carry it along, so
  `last` can be given again after a wait that was stopped.

## Peek

`botwatch peek --config CONFIG --state STATE [--idle D] [--timeout D]`
(`peek.rs`) makes one bounded look at a watch set and prints what a run
would report, changing nothing a run relies on. A supervisor can thus tell a
caller that has stopped while something waits for it, which only a run could
otherwise show, and a run would consume it. [0023](https://github.com/kroeplex/botwatch/blob/HEAD/docs/issues/0023.md) has the
reasoning. It runs as the caller's user on the caller's host, since it needs
the caller's credentials, and its lock has to be the caller's.

- **Who else is running.** It takes the state file's
  [lock](#the-lock) without waiting, through `Lock::take_for_peek`, which
  never signals the holder.
  - A run or a wait holding it: the peek prints nothing and exits 3.
  - Another peek holding it, one whose sidecar's second line is `peek`: it
    exits 2.
  - An empty sidecar, as a holder that has just taken the lock leaves it, is
    read again for up to 1s (`HOLDER_WAIT`), and if still empty counts as a
    run's.
  - Holding the lock, it writes its host and PID as the first line and
    `peek` as the second. With `--idle D`, it then exits 3 if the state file
    was written less than D ago. A run saves as it goes and last as it ends,
    and a peek never saves, so the file's age is how long the caller has gone
    without a run, which tells a stalled caller from one still acting on its
    last output, whose buffered records would otherwise look pending.
- **A newer run** reads the peek's PID and signals it, as it does any
  holder. A peek signalled before its look starts exits 3 at once. Once the
  look is under way, the signal cancels the peek's stop token, which ends the
  look and only the look: the sources are dropped, and the services still
  close in full, the Pub/Sub engine handing back what it leased within its 5s
  drain, however late the signal comes. The peek then stops waiting for its
  output's reader, leaving
  the rest to the writer's thread, so a reader that has stopped reading
  never holds the lock, and exits 3, having printed only what it already
  had. It holds the lock until the engine has closed, so the hand-back has
  landed before the run's 10s wait for the lock runs out, however long the
  peek's `--timeout`.
- **Replay.** It writes the buffer as a run replays it, marking nothing
  replayed. A replay that would wake the caller settles it there, before any
  source starts.
- **The look.** Otherwise each source type builds its sources from their
  stored states for a peek (`Policy::Peek`): in one-pass mode, holding
  nothing back under a `delay`, since a peek saves nothing for a delay to
  protect. It runs its own select over them (`peek.rs`), rather than the
  run's, which waits out its quiet timeout even once every source has ended.
  It ends at the first update with events, once every source is done, or
  after `--timeout`, 10s by default (`TIMEOUT`), which covers a credentials
  token, a subscription's lookup and a pull taking seconds each. The timeout
  needs no cap: a newer run never waits for it.
  - It never calls a source's `saved` or `follow`, so a Pub/Sub source never
    acknowledges
    what it reported, and it drops a source once it has delivered events.
    Checkpoints are ignored.
  - It starts no doorbell, since that would lease its rings, so it can't see
    what only a ring shows: an edit to a message that has scrolled out of
    the shared page, or a reply in an unwatched thread that's off it. It
    makes no quiet reports.
  - It takes in the sources that a source starts, and looks at each before it's
    done, so it reads the threads that a top level follows, and those it finds
    a reply in. It drops none to keep to `follow_threads.limit`.
- **A one-pass Pub/Sub source** reads its subscription without creating it
  (`Feed::look_up`), trying again after transient errors until the peek's
  `--timeout`. A missing one fails it (`PubSubError::MissingSubscription`),
  and so does one with a `deadLetterPolicy`, under which a hand-back counts
  as a delivery attempt, without being pulled
  (`PubSubError::DeadLetterPolicy`). Its feed never creates the
  subscription, even reopening after going down (`may_create`). Then it
  pulls, with `returnImmediately`, so Pub/Sub answers at once rather than
  holding an empty pull open until a message arrives, taking the first pull
  that succeeds, even an empty one.
  - It acknowledges what a run would drop, as a run would: messages
    published before `started`, already in `seen`, or matching no `include`
    rule. After a pull of only those, it pulls again.
  - It delivers the first pull with anything to report, and is done after an
    empty one, which is Pub/Sub's best answer, not proof that nothing is
    pending.
  - It never acknowledges what it reports: dropping its feed hands that back,
    with a deadline of 0, so the next run gets it at once. A pull request
    still in flight as it's dropped is abandoned, which the engine notes for
    the peek (`Engine::is_cut_off`), and its messages come back only after
    the subscription's own deadline.
- **A one-pass Slack, GitHub or `gcp_iam` source** whose poll fails as its API
  is down, or as the command that prints its token fails, hasn't finished its
  look. It's printed `botwatch.source_down`, as a run prints it, and tries
  again at its pace until the peek's `--timeout`, when it's reported
  `botwatch.source_unchecked` (`timeout`), so exit 1 still means every source
  looked and found nothing.
- **A one-pass command source** runs a poll's command once, within the
  peek's `--timeout`, which cuts a longer `timeout` short. A stream's command
  is started with `BOTWATCH_ONCE=1`; one that honours it prints what's
  pending and exits, a complete look, and one that doesn't is reported
  `timeout`, unless it printed a record first. A command that fails, exiting
  non-zero, is reported failed at once, rather than counted.
- **Never saving.** Nothing a source carries in its state, such as
  positions, `seen`, `reported` or thread records, outlives a peek. Only a
  Pub/Sub subscription changes, as above.
- **Records.** Each line is a `PeekRecord`: a run's [record](#the-run), with
  a `seq` only on a replay, since a peek issues none. A source that fails is
  printed as `botwatch.source_failed`, as a run prints it, without a `seq`.
  One not fully looked at gets `botwatch.source_unchecked`, with a `reason`:
  `dead_letter_policy`, `missing_subscription`, `cut_off` for a Pub/Sub
  pull request in flight at the timeout, or `timeout` for any other source
  still looking then, such as one waiting to try a failed pull or poll again.
  Neither wakes the caller. A peek that has printed a record that would wake
  the caller ends without reporting the sources still looking.
- **Exit status.** 0 if it printed a record that would wake the caller; 1 if
  every source finished its look and found nothing; 4 if a source failed or
  was unchecked; 3 for a live or recent run; 2 for an error, including
  another peek holding the lock.
- **Cost.** Each source's opening poll: for
  a Slack conversation, one `conversations.history` call, plus one
  `conversations.replies` call per thread off the shared page, watched or
  followed; for a GitHub pull request, eight calls, or more for a new review or a moved head,
  against the caller's own token, of which only those for what has changed since the last run or peek
  [count](#the-github-cache); for a file
  or git source, a local read; for a Pub/Sub source, one pull, or more
  past drops; and for a command source, one run of its command, which a
  peek runs as a run does, so a watched command is best read-only.

## Editing the watch set

`botwatch add`, `botwatch defaults` and `botwatch remove` load the config,
change it through the registry (`Registry::with_source`, which replaces the
source with the same key in place or else appends it, `Registry::without`,
or `Config::with_defaults`, with the defaults read as their type reads
them), validate it as it will be read back, exiting 2 on a config that
wouldn't load, and write it back atomically, keeping just the settings it
gives (`Registry::save`), all under a lock on the config's directory that
each command takes before it loads the config (`files::lock_directory`).
They never touch the state file: since keys derive from what a source
watches, an added
source has no entry until a run saves one, and a removed source's entry is
dropped by the next run's first save, or for a removed thread, once its
conversation's discovering top level has saved its starting checkpoint, along
with its activity. Its buffered events are kept until acknowledged. That run
still loads the entry, which is how a removed thread's position reaches a top
level that discovers threads. `botwatch show` reads both files and changes
neither, and reports each source's quiet time and last report, the threads each
Slack source follows, how many events the buffer holds, and its oldest.

**Defaults.** A config's `defaults` hold settings for every source of a
type, which the type reads as its own `Defaults`, refusing any it doesn't
take. Its `SourceSettings::resolve` applies them to a source as it runs: for
Slack and GitHub, the default exclude rules ahead of the source's own, and
each other default, such as the poll interval, unless the source sets its
own. [The reference](config.md#defaults) lists which settings each type's
defaults take. None take `include` rules: they're OR'd, so a default rule
would widen each source rather than narrow it. Slack's `discover_threads`
applies to top levels only, and its `quiet_after` to threads only, so a
discovering top level, which brings a removed thread back, is never reported
quiet unless it sets its own. A default `discover_threads` also leaves out a
top level with `follow_threads`, which has no default itself. Defaults never
change a source's key, and the config keeps them apart from the sources, so
editing one never rewrites the other. Pub/Sub defaults never apply to the
doorbell ([the doorbell](#the-doorbell)).

**Durations** (`Span`, `duration.rs`) are written as `500ms`, `5s`, `55m`,
`1h` or `3d`, or with a fraction that comes to whole milliseconds, such as
`1.5m`. botwatch writes one in the largest unit up to hours that it's a whole
number of, so a config rewritten by a command never gains a `d` that an older
botwatch would reject.

## The Slack source

A `slack` source (`slack.rs`), set by its `conversation`, and a `thread_ts`
for a thread, with `poll_interval`, `active_poll_interval`, `active_window`,
`edit_window`, `exclude`, `discover_threads`, `follow_threads` and
`quiet_after`, watches a conversation's top level through
`conversations.history`, or one thread through `conversations.replies`. Its
type builds every Slack source in a run together, on one client, each a poller
the driver runs (`slack/poller.rs`).
It polls because only the Web API covers the gaps between runs: Slack keeps the
backlog, while the Events API and Socket Mode drop whatever arrives when no run
is listening.

- **State.** The state is a position, `after`: the source reports only
  messages after this `ts`. A Slack `ts` is fixed-width, so string order is
  time order. It also holds `reported`: each message the source has reported,
  by `ts`, with the `edited.ts` it was last read at, if any, while the message
  is young enough to be edited within `edit_window` (15m by default; `0s`
  records none).
  - An entry is dropped once the source applies a poll that compared it
    against data fetched, by the local clock, more than a minute after the
    message's `ts` plus `edit_window`: for the top level, the shared page,
    which can be older than the poll; for a thread, its last replies call,
    which the poll can skip. So whether a late edit is reported depends on
    Slack's clock, not on when polls happen, and a little skew costs nothing.
  - It's bounded by how many messages a conversation gets in `edit_window`,
    and left out of the state file while empty.
  - A top level that discovers or follows threads also holds `threads`, a
    record per thread, and `unchecked`, the seeded threads whose check is still
    pending ([thread discovery](#thread-discovery)), each likewise left out
    while empty. A source that does neither drops both.
- **Starting.** A fresh source starts just after the newest message already
  there. That position comes from Slack rather than the local clock, so clock
  skew can't skip or repeat a message. An empty conversation starts at the
  beginning.
- **Polling.** Each poll gets the messages after `after`, and those in
  `reported` that it reads, and a pure step, `fold` (`slack/state.rs`), turns
  them into events and the next state. A poll that changes nothing delivers
  nothing, and one that only drops or records entries in `reported` delivers
  a checkpoint, so the state file never keeps entries past their window.
- **Edits.** A message in `reported` whose `edited.ts` is newer than the one
  recorded has been edited, whoever edited it. The edit is recorded, and
  reported if it was made within `edit_window` of the message's posting.
  - An update's edits follow its posts, oldest edit first. Edits that one poll
    sees together fold into one, for the newer.
  - An edit made before a message is reported is in the text that reports
    it, and is never reported again.
  - Unfurls, a parent's reply metadata and the tombstone that replaces a
    deleted parent leave `edited` alone, so they aren't edits.
  - The top level compares the shared page below on every poll. A message
    that has scrolled out of it is noticed only through its doorbell.
  - A thread can't use the page, since its parent shows when it gained a
    reply but not when one changed. While it has a `reported` entry, it reads
    `conversations.replies` from its oldest entry, inclusively: whenever it
    calls it anyway, and otherwise on a poll at least `poll_interval` after
    its last call, so on each safety-net poll while the doorbell is up. A
    reported reply therefore costs about 30 calls over the default window
    without a doorbell, and 2 or 3 with one.
- **Pacing.** A source polls every `active_poll_interval` (10s by default)
  while its conversation is active, and every `poll_interval` (30s) while it's
  quiet, so a conversation in use is noticed quickly while the many quiet ones
  cost little. Active means that the newest message the source can see without
  a call of its own was posted within `active_window` (10m): any message or
  reply in the shared page below, excluded ones included, or for a thread whose
  first message is older than the page, only its own newest reply, since each
  of its polls costs a call. The window is measured by the local clock, so
  clock skew shifts only when the pace changes, never which messages are
  reported, and a message posted after the local now counts as just posted.
- **Sharing a conversation.** Every source on one conversation reads the same
  `conversations.history` page, the conversation's newest 200 top-level
  messages. A caller gets any page fetched up to half its current poll
  interval before it asked. The top level and the threads in the page see the
  same activity, so they poll in step and share one call, even a slow one, and
  one outage of it ([outages](#slack-and-github-outages)).
  - **A thread** looks up its first message in that page. Slack marks it with
    `latest_reply`, and when that isn't after the thread's `after`, the thread
    has nothing new and makes no call. Otherwise it calls
    `conversations.replies`. Once an incomplete page that shows any messages
    has shown the first message to be older than all of them, the thread
    stops reading the page for the rest of the run, since the message only
    ever scrolls further
    out, and calls `conversations.replies` on every poll. Slack can return a
    short page while more remain, which can mislead it, at the cost of a call
    per poll until the next run. A stale page can delay a reply by up to its
    age, but never skip one, since a thread only advances on its own
    `conversations.replies` result.
  - **The top level** reads the page directly whenever the page reaches back to
    `after`, and otherwise calls `conversations.history` from `after`,
    following pagination.

  Idle threads, the common case, therefore cost nothing beyond the shared
  call, once their reported replies have aged out of `edit_window`. All of
  this stays inside the client and the poller (`slack/poller.rs`): each source
  is still its own poller, driven on its own.
- **The client** (`slack/api.rs`, over `slack/web.rs`) parses Slack's
  responses into types of its own. A call times out after 30s without
  connecting, or without a byte of its response. It waits
  out rate limiting, honouring `Retry-After`, and retries server errors,
  Slack's own codes for failing, network errors and timeouts within its
  budget ([outages](#slack-and-github-outages)), through `http.rs`, logging
  each retry to stderr. It calls again when it can get [another
  token](#tokens-from-a-command) for one that Slack refuses. Any other Slack
  error response is a `SlackError` that fails the source.
- **Events** are botwatch's own (`slack/events.rs`). `slack.message_posted`
  carries `conversation`, `ts`, `thread_ts`, `user`, `bot_id`, `username`,
  `subtype`, `text` and `also_has`, which names what the message has that
  `text` may not show. That's only a pointer: a caller that needs a file or a
  table reads it with tools of its own. Naming what most messages have would
  make it worthless, so beside a text it leaves out `rich_text`, which repeats
  what a person typed, and `context`, which holds small print. An app's `text`
  can say less than its `rich_text`, and that goes unnoticed. Links' previews,
  dividers and deleted files are never named: there's nothing to read. A block
  of any other type is, so that a new one is never left out silently.
  `slack.message_edited` carries the same, with the message's current text,
  plus `edited_ts`, the edit's own `ts`; its `id` is `<ts>@<edited_ts>`, so
  each edit is its own event, and its `time` is `edited_ts`'s.
  `slack.thread_active` is a discovering top level's announcement ([thread
  discovery](#thread-discovery)). Slack's own response objects never leave the
  Slack source.

The top level and threads are separate sources because Slack's history of a
conversation doesn't include thread replies.

### Thread discovery

A thread is watched only if the caller added a source for it, so a reply in any
other thread would go unseen, including in one the caller stopped watching.
A top-level source with `discover_threads` announces such a reply as
`slack.thread_active`, and the caller decides what to do, typically adding a
thread source. botwatch never edits the config itself. [RFC
0020](https://github.com/kroeplex/botwatch/blob/HEAD/docs/issues/0020.md) has the reasoning. The logic is in `slack/threads.rs`,
and the handling of its rings in the poller.

- **The announcement.** `slack.thread_active` carries `conversation`,
  `thread_ts`, `since`, `latest_reply` (the newest reply's `ts` as the source
  saw it), and the thread's first message's `user`, `bot_id`, `username`,
  `text` and `also_has`. `since` is a position to pass as a new thread source's
  `start_after`: every reply after it is one the caller hasn't been told
  about. Its `id` is `<thread_ts>/<latest_reply>`, and its `time` is
  `latest_reply`'s. Exclude rules describe messages, and never apply to it.
- **Which threads are watched.** The Slack type, building a run's Slack
  sources together, gives each discovering top level the `thread_ts` of every
  thread source on its conversation (`Discovery`), fixed for the run.
- **The record.** `threads` holds, for each top-level message no source
  watches, the newest `ts` in its thread the caller has been told about: the
  `latest_reply` last announced or recorded, or the message's own `ts` while
  it has no replies. Every first message on the shared page is recorded; a
  reply also sent to the channel isn't one. Records are kept until 200 newer
  ones exist, by `thread_ts`, and for a thread in `unchecked`, until it's been
  checked. One the page doesn't show is otherwise left
  alone, so a short page costs nothing. A record is dropped once its thread
  has a source. A poll that changes only `threads` delivers a checkpoint.
- **On the page.** Each poll compares each record the page shows against
  the page, at no extra cost, along with any message newer than its starting
  `after` that it read further back because the page didn't reach `after`.
  A message newer than the poll's starting `after`, whether or not the poll
  reports it, is first recorded at its own `ts`, so one that arrives with
  replies is announced from its own `ts`. A
  message whose `latest_reply` is newer than its record is announced from the
  record, which moves to it. An unrecorded message older than that is
  recorded silently at its newest `ts`, which is how a fresh source, or one
  turning discovery on, starts from now. A fresh source records them from the
  page that gives its position, so that a reply posted before its first poll is
  announced, even if that poll reads a newer page or comes in a later run.
  Announcements follow a poll's posts
  and edits, oldest `latest_reply` first.
- **Seeds.** The first run without a thread source still loads its state,
  which the Slack type keeps ([saving](#the-run)), and hands its `after` to
  the conversation's discovering source as the thread's record, merged into
  the state the source starts from. A reply posted while
  the caller was removing the thread is thus announced from just after the
  last reply its source reported. Each seed is also listed in `unchecked`
  until a page that shows messages has found its thread on or off it, and a
  seeded thread off the page is then checked once, with one
  `conversations.replies` call from the seed. The pending check is saved with
  the starting state, so a run that ends before its first poll, or whose
  first page is empty, leaves it to the next poll or run.
- **Checks** go on beside the polls (`slack/checks.rs`), three at a time, so that
  the top level's own messages never wait for them: many threads can wait for a
  check at once, and Slack allows an app about 50 `conversations.replies` calls a
  minute. A poll starts them: first those of the threads that outages have failed
  the fewest checks of in the run, so that a few that can't be read don't keep
  the rest waiting, and among these, the rung threads'. If it found messages, they
  make no call until those are saved. If it found nothing, it waits up to 5s for
  those it started. One that ends later prompts a poll, which takes in what it
  showed and drops the thread from `unchecked`, so a run that ends early keeps
  what it got done. If that poll can't read the page, the next to do so takes it
  in, at the source's pace. In a peek, a poll makes every check itself.
- **A check that fails** other than by an outage leaves its thread in
  `unchecked`, and its rings unacknowledged, for the next run, with a line on
  stderr. It doesn't fail the source, since an error that's the whole
  conversation's fails the next read of its page too.
- **Off the page** means older than the oldest message of an incomplete page.
  Missing from the page isn't enough, since a new message and its first reply
  can ring before the message is readable. Without a doorbell, a thread off
  the page isn't discovered.
- **Rings.** The doorbell routes a new reply's ring for a thread with no
  source of its own to the discovering top level, which keeps it apart from
  its own rings ([the doorbell](#the-doorbell)). It prompts a poll, under the
  same floor as any ring. A ring at or before its thread's record is
  answered at once. A ring for a thread on the page, or not yet on it, is
  answered once the record reaches it, and retried with the poll's retries.
  For a thread off the page, each try makes one `conversations.replies` call,
  returning the first message, from the thread's record, or else from one
  microsecond before the oldest `ts` rung for it, which is safe since
  `start_after` is exclusive and a `ts` is unique within a conversation. A
  call that shows a reply after that announces the thread, answers every ring
  for it heard before the try, and moves a record it has to the newest reply
  it returned. Rings the retries never answer are given up and logged.
- **Costs.** Nothing while nothing happens. Off the page, one call per burst
  of rings, plus retries while the Web API trails, and one call, once, per
  removed thread. An on-page ring prompts a top-level poll at the active
  floor, so a conversation busy only in its unwatched threads pays
  `conversations.history` at the active pace.

### Following threads

A top-level source with `follow_threads` goes one step further than discovery:
where it would announce a thread, it starts a source for it, and it drops the
thread once it's been quiet for long enough. The caller edits nothing. [RFC
0027](https://github.com/kroeplex/botwatch/blob/HEAD/docs/issues/0027.md) has the reasoning, and [0031](https://github.com/kroeplex/botwatch/blob/HEAD/docs/issues/0031.md) the
choices made in building it. Threads are found by the records, seeds and rings of
[thread discovery](#thread-discovery), and the rest is in `slack/follow.rs` and
the poller.

- **A followed thread** is a stored thread state that the config doesn't name,
  whose conversation's top level has `follow_threads`. That's all the state file
  says of it, so nothing has to be converted as a thread is added to the config,
  taken out of it, or no longer followed. Its source is a thread source like
  any other, under the thread's key, with the top level's pace, `edit_window`
  and `exclude` rules. It makes no quiet reports.
- **Starting.** A poll that finds a thread, in place of an announcement, starts
  its source ([changes](#sources-updates-and-events)) from the `since` the
  announcement would have had. A run killed before the save finds the thread
  again. One killed after it goes on from that position.
- **Between runs.** The Slack type hands the top level each stored thread state
  the config doesn't name, and the top level starts those not yet quiet with its
  starting checkpoint. A thread whose newest message is older than
  `quiet_after` is dropped instead, as a run starts and never during one.
- **Dropping** makes the thread a seed: its position becomes its record, listed
  in `unchecked`, in the same save that removes its state. So a reply posted as
  the thread is dropped, even one off the page, is found by the seed's one
  check, and starts it again. Later ones are found as discovery finds them,
  which off the page takes a ring.
- **The limit** counts only the followed threads that are
  [off the page](#thread-discovery), since each costs a `conversations.replies`
  call per poll, while the others share the page. Past it, those whose newest
  message is oldest are dropped, in the save that starts the new one. That save
  also holds a `slack.threads_dropped` on the top level's key, one for the threads
  a poll drops together, since the caller may be waiting on one of them. It never
  wakes the caller, and it isn't activity. Stderr says it once a run. One not yet
  read in the run ranks by the position it's read from, and is dropped only once
  it has been read, since a newer message could keep it. So a run can be over the
  limit until it has read the quietest. The top level polls again a second after
  some of those have been, so that a short run gets some of them dropped.
- **What the limit doesn't cap.** A thread on the page costs calls too while its
  last reply is within `edit_window`, since the page doesn't show an edit to a
  reply. Dropping it would save them only until the next reply, which starts it
  again.
- **Threads to leave alone.** `follow_threads.exclude` is matched against a
  thread's first message as it's found, and any rings heard for the thread are
  acknowledged. A followed thread's source checks it again at each poll that
  sees its first message, so a rule added later ends it too, before it reports
  anything more.
- **Rings.** A thread's listener takes over the rings its top level has heard for
  it, and hands back those it hasn't acknowledged when the thread is dropped.
- **Failures.** Nobody chose the thread, so its source never fails in the
  output. One whose thread is gone (`thread_not_found`) ends, with its state
  removed. After any other lasting error, it does nothing more in the run and
  keeps its state for the next. Each leaves a line on stderr.
- **Outages.** While Slack is down for the threads' own `conversations.replies`
  calls, or for the checks, the top level reports it, once, as an outage of its
  own ([outages](#slack-and-github-outages)), and delivers what its page shows
  meanwhile. Its `condition` is `Down` while the last read of any thread it
  follows, or the last check, met an outage. It's `Unknown` until each has been
  read in the run, so a run too short to read them doesn't end an outage that an
  earlier one found. Either way, each time the page is read shows that the
  [machine is online](#when-a-failure-is-news), even if the threads' own calls
  can't connect. A thread that's dropped takes its outage with it.

## The doorbell

A doorbell wakes a Slack source as soon as its conversation changes, so that
its poll interval can be a long safety net. [RFC 0018](https://github.com/kroeplex/botwatch/blob/HEAD/docs/issues/0018.md) has the
reasoning, and [RFC 0019](https://github.com/kroeplex/botwatch/blob/HEAD/docs/issues/0019.md) adds edits. Whoever runs the Slack
app publishes a Pub/Sub message for each new message and each edit, with
attributes only: `botwatch`, `type`, `conversation`, `thread_ts` for a reply,
`ts`, and `edited`, the `message.edited.ts`, for an edit. A
`message_changed` rings only when its message's `edited.ts` differs from its
previous message's, or it has no previous message. A reply also sent to the
channel rings both views, edited or new. botwatch itself never publishes, and
only parses rings (`Ring::parse`). [The doorbell contract](doorbell.md)
specifies what a publisher sends, mapping Events API events to rings, with
test vectors that botwatch's tests read too.

- **A ring source.** The doorbell is a Pub/Sub subscription that rings rather
  than reports, set by the config's top-level `doorbell` key:
  `doorbell.pubsub` gives its `topic` and `subscription`, both required, and
  `doorbell.poll_interval` its safety net, its sources' poll interval while
  it's up, 5m by default. It's a service, `doorbell`, on the
  [Pub/Sub engine](#the-pubsub-engine) rather than a source in the select,
  which a run starts whenever the config sets one, and a peek never does: it
  has no key, state, activity or quiet reports, `defaults.pubsub` doesn't
  apply to it, a run needs no `--state` for it, and `botwatch show` gives it
  a line of its own. A `pubsub` entry in
  `sources` is always a Pub/Sub source, and a config has at most one
  doorbell, since a Slack source takes one. The doorbell and a Pub/Sub source
  can't share a subscription, since they'd split its messages. The ring
  contract is Slack's alone.
- **The subscription.** Once the buffer is replayed, before any source
  starts, the run opens the subscription, through the engine, within 10s,
  creating it on `topic` if it's missing, with no filter, an acknowledgement
  deadline of 60s, 3 days' retention, and expiry after 4 days without use.
  The retention spans a weekend with the caller's machine asleep, since a
  run's opening poll covers most of what happened meanwhile, but not a reply
  in a thread found only through its ring. botwatch never changes an existing
  subscription. The ring source (`RingSource`, `pubsub/rings.rs`) then pulls
  continuously, on the engine, rather than on demand as a source's feed does,
  setting each batch's lease to 60s once, long enough for a ring's poll and
  its retries.
- **Listening.** Each Slack source gets a `Listener` for its view: the top
  level hears doorbells without a `thread_ts`, and a thread those with its
  own. A listener keeps each ring until the source's `after` reaches its `ts`,
  or its poll's retries run out, and the source acknowledges it once the run
  has saved an update that accounts for it: in the poller's `saved`, which
  the driver passes on, or as its next poll starts. A ring held past its
  lease is delivered again, and answered then. As the run departs, the
  engine hands back every ring not yet acknowledged, as it does a source's
  messages, so a source dropped before its update is saved leaves its rings
  to the next run, where they only prompt its poll. A doorbell for a view no
  source watches, short of the unwatched threads below, or of a version or
  type botwatch doesn't know, is acknowledged at once.
- **Unwatched threads.** A new reply's ring for a thread with no listener of
  its own goes to its conversation's top-level listener when that source
  discovers or follows threads, and is otherwise acknowledged at once, as is an edit's
  ring for such a thread. The top-level listener keeps these rings apart from
  its own, so they can't hold back a poll, or hide a missed ring, at the top
  level. The source answers them by its records
  ([thread discovery](#thread-discovery)).
- **Edit rings.** A listener keeps an edit's ring apart from a new message's,
  by its message's `ts` and its `edited`.
  - A ring for an edit to a message in `reported` is acknowledged once a poll
    shows the message at that edit or later, or its poll's retries run out,
    never by `after`.
  - A ring for an edit to a message after `after` counts as a ring for that
    message, which catches the message if its own ring was lost.
  - Any other edit ring is acknowledged at once.
  - The contract version is `1`, edits included, since a botwatch that
    ignores `edited` reads an edit ring as a ring for its message:
    acknowledged at once if it's already reported, and a harmless poll if
    not.
- **Pacing.** While the doorbell is up, a source polls when a ring is pending,
  a new message's, an edit's to a message in `reported`, or an unwatched
  thread's past its record, at once but no sooner than `active_poll_interval`
  after its last poll finished, and otherwise every `doorbell.poll_interval`,
  reading a page fetched after the doorbell came up. Down or absent, it paces
  itself as without one. Every run still opens with a poll of each source,
  which covers whatever happened between runs, and when the doorbell comes
  up mid-run, every source whose last poll began before then polls once,
  since nothing rang for what came before.
- **Polling on a ring.** A thread calls `conversations.replies` straight away;
  the top level reads a shared page fetched after the ring arrived, and each
  rung edit's message that has scrolled out of it on its own, through
  `conversations.history` with `latest` and `inclusive`. The Web API can trail
  the event that rang, and may make messages readable out of order, so a poll
  that shows a message after an announced `ts` without that message is
  applied only up to it, which never puts it behind `after`. Every try checks
  all the rings pending then, so one heard during the retries is checked too.
  Polls retry after 1s, 2s and 4s until `after` reaches every `ts` announced
  when they began and `reported` shows every edit rung by then, or the retries
  run out, when the last is applied in full and the miss logged, unless it
  skips a ring heard since the first try. A poll that fails is no such try, and
  they start over, no sooner than `active_poll_interval` after it. A ring that
  arrives during a poll, and isn't reached by it, prompts a poll of its own.
- **Going down.** The doorbell goes down, and comes back, as the engine's
  feeds do: when it can't open its subscription within 10s, trying again
  meanwhile, or when pulls have failed for 30s in a row, reopening with a
  backoff that doubles up to a minute. Pub/Sub documents no bound on how long
  it holds a pull, so a hung one shows only at the client's 120s read
  timeout. An error the engine counts as lasting, such as a subscription on
  another topic, keeps it down for the rest of the run. Each time it goes
  down, and when it gives up for the run, even if it's already down, the run
  writes a `botwatch.doorbell_failed` under the reserved key
  `botwatch:doorbell`, rather than a `botwatch.source_down`. It never starts
  the linger, however long it lasts. Should its runner ever die, it
  goes down too, rather than staying up and deaf.
- **Missed rings.** A safety-net poll that finds a message posted after the
  doorbell came up, more than 30s ago, and newer than any ring, logs a warning:
  a broken publisher, an app missing from the conversation, or a subscription
  two callers share.

## The GitHub source

A `github` source (`github.rs`), set by its `repo` and `pull`, with
`poll_interval`, `exclude` and `quiet_after`, watches one pull request
through the REST API, as a poller the driver runs. Every GitHub source in a run
has a client of its own, which shares its connections, its token and its cache
file with the others'.

- **What it reports.**
  - `github.comment_posted` for each conversation comment.
  - `github.review_submitted` for each review once submitted, carrying the
    review's comments on the diff. Every diff comment belongs to a review, even
    a lone reply, so reviews cover them all.
  - `github.head_changed` when the head moves to another commit, with the
    SHAs before and after, and the new head commit's committer as `user` and
    message as `message`.
  - `github.state_changed` for each merge, close, reopen, and switch between
    draft and ready for review, from the pull request's issue events. The
    `closed` that comes with a merge is left out.
  - `github.checks_concluded` when the head's checks reach a conclusion other
    than the last one reported or recorded for that head: `failure` as soon as
    a check run or commit status fails, and otherwise, once all have finished,
    `cancelled` or `success`. Only each check's newest run counts, as a
    workflow can run again for the same commit. A check suite not yet
    completed holds back a success, since jobs that wait on others, or a
    workflow waiting on its concurrency group, have no check run yet; a queued
    suite with no runs counts only for a minute after its last update, as some
    apps create suites that never run. The update matters for a re-run, which
    empties the workflow's old suite and lists no jobs for some ten seconds. A
    completed suite with no runs counts as failed if it failed to start, and as
    running while it awaits approval.
  - A re-run that turns a failure into a success is reported too. So is the same
    conclusion again, if a GitHub Actions job already reported has failed or
    been cancelled again, or if none of the failures already reported is left:
    something else failed. One more failure beside those isn't reported. A job
    has run again if it started after the reported one finished. Its ID can't
    tell, as a new attempt gives even the jobs it copies new ones. Nor can a
    later finish: two workflows can have a job of the same name. Other apps'
    checks and statuses don't count as run again, since some report the same
    failure over and over, such as at each comment.
- **State.** The state is a time, `after`, by GitHub's clock, plus `seen`, the
  IDs of the events from then on already reported, each with its time, and
  `head`, the head commit when last polled, with `head_changes`, a count that
  numbers each head change so no ID repeats, and `checks`, the last checks
  conclusion and its head, with what the reports of it named as `failed` or
  cancelled, and when each job ran, and its own count, `checks_reports`. A
  review is placed by when it was submitted rather than by its ID, which it takes
  while still pending. A push has no time of its own to
  place it by, so it's found by comparing the head with `head`, which a source
  without one records as it starts, and timed by the poll that found it. A
  source without `checks` records the conclusion as it starts too, unless it
  was reached at or after `after`, such as since its `start_after`: that
  conclusion is left for the first poll to report. A failure is reached when
  its first failing check finished; any other conclusion, when the last check
  did.
- **Settling.** GitHub's timestamps don't follow the order in which events
  become visible, and a poll lists events in several calls. So `after` trails
  the newest event reported, by up to ten seconds before the poll began, and
  `seen` keeps the next poll from reporting again what it lists twice.
- **Starting.** A fresh source starts from now by GitHub's clock: the `Date`
  of a call that doesn't count against the rate limit. Each poll starts the
  same way. `start_after` gives a time to start from instead, from the start
  of its second, since GitHub's times are whole seconds.
- **Polling.** Every `poll_interval` (1m by default), a poll reads the
  head's SHA, whose `ETag` changes only when the head does, and lists the
  comments since `after`, every review and the
  issue events, and the head's check runs, check suites and statuses. When a
  review is new, it lists every diff comment, grouped into its review, and
  when the head has moved, it reads the new head commit. A pure
  step, `apply_poll`, keeps the events not yet reported, oldest first, and
  advances the state.
- **The client** (`github/api.rs`) counts a list's pages, since a 304 carries
  no `Link` header, and keeps each page's `ETag` to ask again conditionally.
  An unchanged poll is then answered with 304s, which GitHub doesn't count
  against the rate limit. It keeps them [across runs](#the-github-cache) too.
  It waits out rate limiting, honouring `Retry-After`, the rate limit's reset,
  or a minute for a secondary limit, and retries server errors, network errors
  and timeouts within its budget ([outages](#slack-and-github-outages)). It
  retries a 401, since GitHub now and then briefly rejects a valid token, but
  only three times, so a bad or revoked token still fails. A command that
  prints the token is asked for [another one](#tokens-from-a-command) first.
  It follows redirects. Any other error is a `GitHubError` that fails the
  source, with one exception. GitHub answers 422 for a pull request's head ref
  until it has created the ref, a few seconds after the pull request opens,
  and also when no pull request has that number. So on a 422 the client reads
  the pull request itself, which fails with a 404 for a missing one and gives
  a new one's head. A source added as its pull request opens would otherwise
  fail as it starts.

### The GitHub cache

A run or a peek with a state file keeps what its GitHub sources last read in
`<state>.github.json`, beside it, so that the next one's first poll asks only
for what has changed ([RFC 0033](https://github.com/kroeplex/botwatch/blob/HEAD/docs/issues/0033.md)).
The logic is in `github/cache.rs`.

- **What it holds.** Each source's pages, by URL: the `ETag`, and the fields
  that the client reads, of every item. A page's URL holds what was asked,
  such as `since`, which moves only when an event is reported. An `ETag` holds
  only for the token it was got with, so a new token costs one full read.
- **What a poll keeps.** As a poll succeeds, the pages it used replace the
  source's others, so an old head's checks go by themselves. They're saved if
  they differ, before the poll hands over its events, which can end the run.
- **A source that's no longer in the config** goes from the file as the next run
  loads it. A run without a GitHub source deletes the file.
- **It never decides what's reported.** A 304 gives the poll the same page as a
  full answer would, and the state alone says what's new. So the file may be
  newer than the state, as after a kill, or older, or gone.
- **Its version** is botwatch's own. A file that another version wrote is
  ignored, since a page in it may lack a field that this one reads.
- **Failing to read or write it** is a warning on stderr, once, and costs full
  reads: never a record or a failed source. It's written to a temporary name and
  renamed, but not synced, so a power cut can leave it cut short, which reads as
  damaged.
- **One writer.** The run or the peek holds the state file's [lock](#the-lock).

## The capped delay

A busy source, such as an agent's transcript, changes many times a minute,
and reporting each change would wake the caller as often. File, git,
Pub/Sub and command sources take `delay`, a duration, `0s` by default, which
turns it off. A source with a delay holds the events it finds, and reports
them `delay` after it found the first, including whatever it finds
meanwhile. [RFC 0021](https://github.com/kroeplex/botwatch/blob/HEAD/docs/issues/0021.md) has the reasoning; the timing is in
`delay.rs`.

- **Capped, not a debounce.** New events never move the deadline, so a source
  that keeps changing still reports `delay` after its first change, however
  busy it is, and the next event after a report starts a new deadline.
- **In the driver.** For a polling source, the driver holds. The state it
  delivers carries only the position last reported, apart from what the
  poller has read, and it tells the poller `saved` only once an update that
  holds nothing is saved, so the poller keeps what it read meanwhile. A
  poller with a cheaper look, as git's is, answers a poll that would only
  hold with whether there's anything new (`Poller::detect`). A Pub/Sub source
  and a command stream hold for themselves, to the same timing.
- **`held_since`.** The source's state holds the time it first found the
  events it holds. It's saved by a checkpoint as holding starts, so that the
  deadline outlives the run: a run that departs first, beside a busier source
  or after its linger, doesn't reset it. That's the only checkpoint while it
  holds, but for a command stream whose command starts again: that one saves
  its cursor past the records that `include` doesn't match before what it
  held, and keeps `held_since`.
- **The deadline.** While holding, the source polls at its pace, and once more
  at `held_since + delay`, so what was appended since its last poll is
  included. Then it reports, clearing `held_since` in the same update. If
  what it held is gone by then, such as after a truncation or a reset, it
  clears `held_since` with a checkpoint. If that poll fails, the source tries
  again at its pace.
- **Resuming.** A source that starts with `held_since` set reads again from
  its reported position, and reports at `held_since + delay`, or at its
  first poll if that has passed. It reads again, rather than trusting a run
  to have kept what it held, since only the reported position is saved. A
  Pub/Sub source has no position to read again from: the previous run handed
  back what it held, and Pub/Sub delivers it again
  ([the Pub/Sub source](#the-pubsub-source)). A command poll holds a
  baseline, not a position, and compares its next poll with it. A Pub/Sub
  source or a command stream may take a while to get back what was held. If
  the deadline has passed, a Pub/Sub source reports as the first of it comes.
  A command may print it line by line, so a stream waits 1s more
  (`REST_WAIT`), or its delay if that's shorter, for the rest.

## The file source

A `file` source (`file.rs`), set by its `path`, with `include`, `fields`,
`max_line`, `poll_interval`, `delay` and `quiet_after`, reports the records
appended to a JSON-lines file, as a poller the driver runs. Its config's
`path` is absolute and normalized, without resolving symlinks, and polling
follows a symlinked one.

- **Records.** Each line is one JSON value, read only once it ends in a
  newline, so a line still being written is never read half-way. A line that
  isn't a JSON object, or that's longer than `max_line` (1 MiB by default,
  without its newline), is skipped with a warning on stderr. That includes a
  line serde_json can't read, such as one that isn't UTF-8, is nested more
  than 128 levels deep, or holds a lone surrogate escape.
- **Opening.** The source opens the file without blocking, so a FIFO can't
  hang it, and fails (`FileError::NotRegularFile`) on anything but a regular
  file, such as a directory or a FIFO, as it does on an error reading it.
- **Include rules** (`filter.rs`, shared with the Pub/Sub and command
  sources). A rule maps field paths to patterns, and can have an `unless`
  ([filtering](#filtering)). Paths match a record when each exists in it and its
  value matches the pattern in full, as a regular expression in the `regex`
  crate's syntax.
  - A path is dotted object keys, such as `message.stop_reason`. It doesn't go
    into arrays, and a key that contains `.` can't be addressed.
  - A string value is matched as it is, and a number, boolean or null as its
    JSON text, such as `false` or `3`. An object or array never matches.
  - A pattern may be written as any YAML scalar, and a non-string one is taken
    as its JSON text, so `isSidechain: false` works. The config keeps it as
    written, and `botwatch add`, rewriting the source, writes it as the
    string `'false'`.
- **Fields.** Each path in `fields` keeps its value, nested as it was, so
  `message.role` gives `{"message": {"role": …}}`. A path that's missing, or
  that runs through an array or a scalar, is left out. Without `fields`, the
  whole record is kept.
- **State.** `offset`, the byte after the last line reported or skipped; the
  file's `device` and `inode`; `start_hash` and `end_hash`, hashes of up to 64
  bytes at the file's start and before `offset`, both up to `offset`;
  `rewinds`, the rewinds found; `pending_rewind`, the `reason` and `time` of
  one not yet reported; and `held_since`. Those unset are left out of the
  state file; `offset` and `rewinds` are always written.
- **Starting.** A fresh source starts at the end of the file, or, on a missing
  file, at its beginning once it appears. `start_after` names a byte offset.
  An offset inside a line, as either can be, moves to the next line: the
  source checks the byte before it, and skips the rest of that line without a
  warning.
- **Polling.** Every `poll_interval` (1s by default), the source opens the
  file, on a blocking thread, and checks it, then reads on from its offset, at
  most 8 MiB per poll, so a large backlog takes several. It keeps a line with
  no newline yet in memory, up to `max_line`, and how far it has read it, so
  the next poll reads on from there rather than scanning it again.
- **Rewinds.** A file is `replaced` when its device or inode differs, or when
  it has gone, having been seen, and `truncated` when it's shorter than the
  offset or its hashed bytes differ, which catches a file truncated and
  regrown past the offset between two looks. A file not yet seen, such as
  from a `start_after`, is only checked for being shorter than the offset.
  The source reads a rewound file from its beginning, and counts the rewind
  as it finds it: the next checkpoint or update that moves past it saves
  `rewinds` and `pending_rewind`, so a record after the rewind never reuses
  an `id` from before it. Records held from before a rewind are lost with it.
- **Checkpoints.** Progress past records that don't match stays in memory,
  with a checkpoint at most once a minute, so a busy file with a narrow
  `include` doesn't save the state file on every poll. A held record is never
  checkpointed past ([the capped delay](#the-capped-delay)).
- **Events.**
  - `file.record_appended`, with `offset`, where its line starts, and
    `record`, the object cut to `fields`. Its `id` is `<rewinds>:<offset>`,
    and its `time` is when the source read it. The `id` is unique only while
    the source's state lasts: a source removed and added again, or run
    without a state file, counts `rewinds` from 0 again.
  - `file.rewound`, with `reason`, from `pending_rewind`. It goes out just
    before the next record reported, in the same update, which clears
    `pending_rewind`, so a rotation with nothing that matches never wakes the
    caller or counts as activity. Its `id` is `rewound:<rewinds>`, and its
    `time` is when the source found the rewind. Two rewinds before a record
    is reported are reported as one, the later.

## The git source

A `git` source (`git.rs`), set by its `repo` and `ref`, with
`poll_interval`, `delay` and `quiet_after`, reports each commit that lands on
a ref of a local repository, as a poller the driver runs. botwatch never
fetches; it watches the repository as it is.

- **The ref** is a full name, such as `refs/heads/main` or `refs/tags/v1`, so
  it can't be read as a branch, a tag or a path. `botwatch add` turns a short
  name into the full one with `git rev-parse --symbolic-full-name`, and keeps
  a full name as given, so a ref that doesn't exist yet can be watched. Its
  config's `repo` is absolute and normalized.
- **Running git** (`git.rs`). The source runs git as a child process, with
  stdin from `/dev/null`, as `git -C <repo> --no-pager`, with
  `GIT_OPTIONAL_LOCKS=0`, so it never takes a lock a commit needs,
  `GIT_TERMINAL_PROMPT=0` and `LC_ALL=C`. It drops `GIT_DIR`, `GIT_WORK_TREE`,
  `GIT_COMMON_DIR` and `GIT_NAMESPACE` from the environment it inherits, and
  sets `GIT_CEILING_DIRECTORIES` to the directory above `repo`, so a
  directory inside another repository isn't taken for one. `log` runs with
  `--no-show-signature`, since a user's `log.showSignature` would break its
  format. Output is decoded as UTF-8 with replacement, since commit messages
  aren't always UTF-8. A call that's dropped kills its process
  (`kill_on_drop`), which the runtime reaps in the background. A git command
  that fails, such as on a `repo` that's missing or isn't a repository, or
  that git refuses as another user's, fails the source with git's message
  (`GitError`).
- **Polling.** Every `poll_interval` (5s by default), the source resolves the
  ref with `rev-parse --verify --quiet <ref>^{commit}`, which also peels an
  annotated tag. When it differs from the cursor, the source reports each
  commit in the new commit's history and not in the cursor's, oldest first,
  in the order `git log --reverse --topo-order cursor..new` lists them, so
  every commit comes after its parents.
  - **A forced move,** where the cursor isn't an ancestor of the new commit,
    is reported first as `git.ref_forced`, then the new commits as usual. A
    cursor that no longer exists counts as a forced move, and the new commit's
    whole history as new.
  - **More than 100 new commits** are reported as the newest 100, preceded by
    `git.commits_skipped` with how many were left out. The log is limited to
    101 commits, and only a range over the cap is counted, with `rev-list
    --count`.
  - The cap and the forced check apply to each report, from the cursor to the
    ref as it is when the source reports, not to each move it saw.
  - **A missing ref** is waited for. A fresh source on one starts at the first
    commit it sees there, with a checkpoint and no events. A ref that's
    deleted reports nothing until it's back.
- **State.** `cursor`, the commit last reported, or null until the ref is
  first seen; `moves`, the forced moves and skips reported; and `held_since`.
  A fresh source starts at the ref's current commit, and `start_after` names
  a commit by its full SHA.
- **Events.**
  - `git.commit_landed`, with `sha`, `subject`, `author`, the author's name,
    and `email`. Its `id` is `sha`, so a commit is the same event however runs
    end, and its `time` is the commit's committer time.
  - `git.ref_forced`, with `before`, the cursor, and `after`, the new commit;
    and `git.commits_skipped`, with `count` and the range's `before` and
    `after`. Their `id` is `ref_forced:<moves>` or `commits_skipped:<moves>`,
    counting each in turn, and their `time` is when the source found them.

## The Pub/Sub source

A `pubsub` source (`pubsub.rs`), set by its `subscription`, with `topic`,
`include`, `fields`, `max_message`, `delay` and `quiet_after`, reports each
message on a Pub/Sub subscription, through the
[Pub/Sub engine](#the-pubsub-engine). Many systems already publish what a
caller would want to wake on to Pub/Sub, such as monitoring alerts, budgets
and security findings. [RFC 0022](https://github.com/kroeplex/botwatch/blob/HEAD/docs/issues/0022.md) has the reasoning. Its
reads can't be repeated: once botwatch acknowledges a message, it's gone. So
it implements `Source` itself, rather than as a poller, and a run with one
needs `--state`.

- **The subscription** is a full name, `projects/<p>/subscriptions/<s>`, and
  the caller's own, since callers sharing one split its messages. A config
  rejects a Pub/Sub source on the doorbell's subscription for the same
  reason ([the doorbell](#the-doorbell)). With `topic`, a missing
  subscription is created on it, and an existing one must be attached to it
  ([the engine](#the-pubsub-engine)). Without `topic`, a missing subscription
  fails the source.
- **The view.** `include` and `fields`, with the file source's semantics
  ([the file source](#the-file-source)), see each message as
  `{"attributes": {...}, "data": <payload>}`. `data` is the payload decoded
  as UTF-8 JSON, or as a string if it isn't JSON, so `123` decodes to a
  number and an empty payload to `""`. An attribute key containing `.` can't
  be addressed; a subscription's own filter can select on it instead.
- **A payload that can't be reported** is over `max_message` (1 MiB by
  default), isn't UTF-8, or is JSON that serde_json can't hold: nested more
  than 128 levels deep, with a number out of range, such as `1e400`, or with
  a lone surrogate escape, such as `"\udc00"`. It's reported with
  `data: null` and an `error` saying why, whatever `include` says, so a
  malformed message is never dropped
  silently. `fields` still cuts its attributes.
- **Filtering consumes.** A message that matches no `include` rule is
  acknowledged and dropped at once, since a subscription can't hand it to
  anyone else.
- **State.** `started`, when the source started, by Pub/Sub's clock;
  `held_since`; and `seen`, each message ID it has reported, with when it
  reported it, at most 10,000, the newest kept. The subscription is the
  cursor. An entry is kept while it was reported, or the run opened the
  subscription, within the last 10 minutes, since a redelivery comes back
  only while a run is pulling: one reported just before a long gap between
  runs still catches the redelivery the next run gets. `seen` is pruned as
  part of the source's next update, never by a checkpoint of its own, and
  `held_since` and `seen` are left out of the state file while empty.
- **Starting.** A fresh source opens its subscription first, and starts from
  the `Date` of the opening call, Pub/Sub's clock, so the local clock's skew
  doesn't matter, or from the local clock if the answer has no `Date`.
  `start_after` takes a time instead, to start earlier, but
  reaches back only to what the subscription still holds. Every run, not only
  the first, acknowledges and drops the messages published before `started`,
  so a backlog a first run didn't get through isn't reported by the next.
- **Acknowledgement.** The source holds each message it reports until its
  update is saved. Told so by `saved`, which the run calls before it awaits
  anything, it hands the update's ack IDs to the engine, which acknowledges
  them in the background, so the handoff survives a run that departs at
  once, as with `linger: 0s`; the engine drains it as it closes. A source
  dropped before it's told treats the update as unsaved, and its feed hands
  its messages back. A run that's killed first leaves them leased, and
  Pub/Sub delivers them again once the lease lapses.
  From there, an event is buffered and acknowledged to botwatch like any
  other.
- **Redeliveries.** Pub/Sub delivers at least once. A message in `seen` is
  acknowledged and dropped rather than reported again, so a redelivery never
  wakes the caller; leases are short and closing hands messages back, so one
  comes back well within the window. A second delivery of a message the source
  is holding is kept with it, and acknowledged with it. Callers still dedupe
  on `(source, id)` for whatever falls outside the window.
- **Holding.** With a `delay`, the source holds what it pulls, under the
  capped delay ([the capped delay](#the-capped-delay)), with each message
  leased and its lease renewed. A hold that fills the engine's cap of leased
  messages reports at once, so a busy subscription keeps up. As a run departs,
  what's held is handed back, and `held_since` is kept: a source that resumes
  with it set and nothing held keeps it, even past due, until a message
  arrives, which the hand-back makes immediate, and then reports at
  `held_since + delay`, or at once if that has passed.
- **Events.** `pubsub.message_received`, with `attributes` and `data`, cut to
  `fields`, and `error` when set, left out otherwise. Its `id` is the message
  ID, and its `time` its publish time.

## The Pub/Sub engine

The Pub/Sub engine (`Engine`, `pubsub/engine.rs`) is the `pubsub`
[service](#source-types-and-services), which serves every Pub/Sub source in
a run, and the doorbell, through one REST client (`pubsub/client.rs`), with
credentials from Application Default Credentials (`adc.rs`). Each source
takes a feed (`Feed`) of its own, and so does the doorbell, a service on the
engine whose feed is in ring mode ([the doorbell](#the-doorbell)), which
differs only where this section says.

- **Opening.** A feed reads its subscription, and with a `topic` creates a
  missing one with no filter, an acknowledgement deadline of 60s, 7 days'
  retention, so a feed that's quiet for a week loses nothing, and expiry after
  31 days without use; in ring mode, with the doorbell's 3 days' retention and
  4 days' expiry. botwatch never changes an existing subscription.
- **Pulling on demand.** A feed pulls only when its source asks for more, and
  holds at most 100 messages leased, so a run never leases what it won't
  report. A source that stops waiting leaves the pull in flight, and its
  messages come with the next request, rather than lapsing. In ring mode, the
  doorbell pulls continuously, up to 100 messages at a time, however many
  rings it holds.
- **Leases.** Each batch pulled has its acknowledgement deadline set to 60s
  with `modifyAckDeadline`, whatever the subscription's own, and every lease
  held is renewed every 30s, so a killed run's leases lapse within a minute.
  In ring mode, a lease is set once and never renewed.
- **Closing.** A feed closes as its source is dropped, and the engine, as it
  closes, stops the doorbell's pulling and closes every feed left. Closing a
  feed hands back every message leased and not acknowledged, rings included,
  with a deadline of 0, once any call leasing or renewing it has landed, so
  none lands after the hand-back. A pull answered as its feed closes, before
  it has leased what it got, hands that back itself. The engine waits for its
  pulls to end, and up to 5s for the hand-backs and the acknowledgements in
  flight. The next run gets the handed-back messages at once. A pull request
  still in flight is abandoned, and its messages lapse with the subscription's
  own deadline.
- **Down isn't failed.** A feed is down when it can't open within 10s, or
  when pulls have failed for 30s in a row. A pull the client's own timeout
  ends had hung, so it was failing from when it began; one whose connection
  the OS times out, as after the machine sleeps, is failing only from then,
  like any other transport error. Until then, a failed call is tried again
  after 1s. It reopens with a backoff that doubles from 1s up to a minute,
  reset once a pull succeeds, and recovers within the run. Each time it goes
  down, the run writes `botwatch.source_down` under the source's key, or for
  the doorbell, `botwatch.doorbell_failed`, as it happens, never buffered, so a
  broken subscription is never silent. A source's outage that lasts is
  [news](#when-a-failure-is-news).
- **Up again.** A feed that has gone down, or whose source the run
  [follows](#sources-updates-and-events), tells its source of the next pull
  that succeeds (`Feed::take_up`), from the time the run asked for. That pull is
  answered at once, even with nothing.
- **Lasting errors** fail the source, as `botwatch.source_failed`, or keep
  the doorbell down for the run: a missing
  subscription without `topic`; one attached to another topic, which only
  `topic` can show; HTTP 400, 403 or 404; a third 401 or missing credentials
  in a row; and a request that can't be sent at all, such as to a malformed
  URL.
- **Transient errors** are tried again: any other HTTP status, such as 408,
  429, 409 from a subscription another run has just created, and 5xx,
  transport errors, an answer that can't be read, and failed credential
  refreshes. After a 401, the client refreshes the credentials before its
  next call, and after missing credentials, ADC looks for them again, so
  either counts as lasting only on the third in a row. `PubSubError::Status`
  carries the HTTP status, and `PubSubError::MissingCredentials` marks the
  missing credentials.
- **These classes apply to opening and pulling.** A failed acknowledgement or
  `modifyAckDeadline` is logged, and left to redelivery and `seen`; an expired
  ack ID can even answer 400.

## The gcp_iam source

A `gcp_iam` source (`gcp_iam.rs`), set by its `resource`, and a `member` if
it watches one, with `poll_interval` and `quiet_after`, reports each binding
that appears in or disappears from a Google Cloud resource's IAM policy, such
as an access request's grants landing, and later being removed, as a poller
the driver runs. [0024](https://github.com/kroeplex/botwatch/blob/HEAD/docs/issues/0024.md) has the reasoning.

- **The resource** is `projects/<project-id>`, read through Resource
  Manager v3's `projects.getIamPolicy`, or `buckets/<bucket>`, read through
  the Cloud Storage JSON API's `buckets.getIamPolicy`. Another collection
  would add an endpoint and a naming rule.
- **The member,** if set, is a principal as the policy writes it, such as
  `user:alice@example.com` or `allUsers`, matched exactly, and the source
  watches only its bindings. It's part of the key,
  `gcp_iam:<resource>#<member>`, so two sources can watch one resource for
  different principals.
- **Polling.** Every `poll_interval` (1m by default), one getIamPolicy call,
  with `requestedPolicyVersion` 3, so conditional bindings come back whole.
  Only `bindings` and `etag` are read. In its one-pass mode, the source makes
  that one call.
- **Credentials** come from Application Default Credentials, found on first
  use and refreshed as they expire, with the `cloud-platform` scope; the
  caller's IAM permissions, not the scope, limit what it reads. It needs
  `resourcemanager.projects.getIamPolicy` on a project, or
  `storage.buckets.getIamPolicy` on a bucket.
- **Triples.** A poll compares the policy's triples, each (role, member,
  condition expression), with the state's. A changed expression is a
  removal and an addition; a retitle alone isn't a change, and the state
  takes the new title with the next update that has changes. A time
  condition that lapses leaves the policy as it was, so it isn't reported.
- **State.** `bindings`, the triples last reported or baselined, each with
  its condition's title, sorted by role and member, only the member's when
  it's set; and `changes`, the number of polls that have found a change. A
  fresh source's first poll is a silent baseline, saved as its opening
  checkpoint; one that fails saves nothing. `start_after` is a list of
  bindings, `{role, member, condition}`, the condition `{title, expression}`
  or `null`, to start from instead, entries for other principals ignored, so
  `[]` reports every binding present at the first poll. A policy written
  without changing a watched triple delivers nothing, and the state stays as
  it was.
- **Events.** `gcp_iam.binding_removed` for each triple gone, then
  `gcp_iam.binding_added` for each new one, each sorted by role and member,
  with `resource`, `role`, `member`, `condition`, its `title` and
  `expression` or `null`, and `etag`, the policy's at that poll, for
  information. The `id` is `<added|removed>:<n>:<digest>`, `n` being the
  poll's number among those that found a change, and the digest the first
  16 hex digits of the SHA-256 of the triple as compact JSON,
  `[role,member,expression]`, with each character outside printable ASCII
  escaped, so a binding removed and granted again gets a new id, and a replay
  keeps its own. The `time` is when the poll was answered, by the response's
  `Date` header, or by the local clock without one.
- **Errors.** HTTP 408 and 5xx, and transport errors, a refresh's included,
  are retried five times, as [Slack's and GitHub's
  are](#slack-and-github-outages), each retry logged. Then the source reports
  its outage, and polls again at its pace. A 429 is waited out. After a 401
  the credentials are refreshed before the next try; a 401, missing
  credentials and a rejected refresh each count towards three in a row within
  a poll, the third of which fails the source. Any other error status fails
  it, 403 and 404 included, as does an answer it can't read; Resource Manager
  answers 403 for a project that doesn't exist.

## The command source

A `command` source (`command.rs`), set by its `name`, `argv` and `mode`, runs
a command of the caller's own, either every `poll_interval`, reporting when
its output changes, as a poller the driver runs, or as one long-running
process printing JSON records, resumed from a cursor, as a source of its
own. It covers whatever a command can check, such as a user's permission on
a repository, a CI run's state or a service's log, without a source type of
its own. [0025](https://github.com/kroeplex/botwatch/blob/HEAD/docs/issues/0025.md) has the reasoning.

- **The command.** `argv` runs without a shell, so an argument built from
  untrusted text stays one argument; `[sh, -c, '…']` opts into one. It runs
  in `cwd`, or else the config file's directory, with botwatch's own
  environment and `env` merged over it, and stdin from `/dev/null`. stdout
  is read as UTF-8 with replacement. stderr is logged to botwatch's, line by
  line, as warnings prefixed with the source's key, and a line over 64 KiB
  as its length.
- **The key** is `command:<name>`, from the source's `name`, so editing its
  command keeps its key. The state's `command` is a digest of what decides
  how its output reads: `mode`, `format`, `argv`, the directory it runs in,
  and `id_field`; not `env`, `include` or `fields`. A source whose saved
  digest differs starts afresh, with a silent baseline or no cursor, keeping
  `changes`, so a poll's ids never repeat ones already issued under its key.
- **Records.** A `json` poll and a stream read each line as a JSON object
  with an id at `id_field` (`id` by default), a non-empty string without NUL
  or an integer, which is kept as its JSON text. `include` and `fields` work
  as for the file source. A line that isn't a JSON object, or has no such
  id, is skipped with a warning.
- **Security.** `argv`, `cwd` and `env` come only from the config, never
  from the state file or a command's output. Output reaches a command only
  as `BOTWATCH_CURSOR`, an id it printed, which a `sh -c` command quotes.
  botwatch alone sets it and `BOTWATCH_ONCE`, dropping both from the
  environment the command inherits and from `env`. A config others can write
  is code execution as the caller.

**Poll mode.** Every `poll_interval` (1m by default), counted from the end
of the last, the source runs its command to completion, never two at once,
and at once as it starts. A run that exits 0 within `timeout` (30s), printing
at most `max_output` bytes (64 KiB), is a poll.
- `text`, the default, keeps a digest of the output, with trailing newlines
  removed, and reports a poll whose output differs as `command.changed`,
  with the whole `output`, under `changed:<n>`.
- `json` keeps the sorted ids of the records `include` matched, the first of
  each id in one poll, and reports each matching record whose id wasn't in
  the last poll's as `command.record`, with `record`, under `<n>:<id>`. A
  record that leaves and comes back gets a new id. Ids that leave alone are
  saved as a checkpoint.
- `n` is `changes`, the number of polls that have reported a change. The
  `time` is when the poll finished. A fresh source's first poll is a silent
  baseline, unless `start_after` gives the output or ids the caller knows
  of, so `''` or `[]` reports what the first poll finds.
- With a `delay`, the first poll that finds a change starts a hold, and the
  poll as the delay falls due reports what differs from the saved baseline
  then, nothing if the change was undone.

**Stream mode.** The source starts its command as it starts, and reads each
line once it ends in a newline, up to `max_line` (1 MiB); a longer one is
skipped with a warning, and a last line with no newline is dropped as the
command exits. Lines read together go out in one update.
- **The cursor** is the id of the last record read and saved past. It moves
  past records `include` doesn't match by the file source's checkpoint rule,
  at most once a minute, never past a held record. The command is started
  with `BOTWATCH_CURSOR` set to it, and its first line is dropped if it's at
  the cursor, for a command that resumes inclusively. `start_after` sets the
  first cursor; without one, the command starts wherever it does.
- **Events.** Each record as `command.record`, under its own id, at the time
  it was read.
- **Restarts.** A command that exits is started again, from the cursor, after
  1s, doubling with each start up to 1m, and back to 1s once a start has
  stayed up for 5m (`STAYED_UP`).

**Failures.** A failed run is a poll that exits non-zero, outlasts `timeout`
or prints more than `max_output`, or a stream start that exits non-zero
before staying up for 5m. Exiting 0 isn't one, and neither is a command
the supervisor stops once its source is dropped. Each is logged, and tried
again at the next poll or start; the third in a row is reported as
`botwatch.source_down` under the source's key: for a poll, by the driver,
with the status and stderr's last line, and for a stream, by the source, with
the status. It's reported once per run of failures, which a success ends: for
a poll, one that prints its output and exits 0, and for a stream, a record,
an exit with 0 or 5m up. A command that can't be started, such as a missing
`argv[0]`, fails the source.

### Stopping commands

Each command runs in a process group of its own, so stopping it stops what
it started too.
- **What it leaves.** Once a command has exited, or been stopped, what it
  left in its group is sent SIGKILL.
- **Stopping one.** A command is stopped with SIGTERM to its group, then
  SIGKILL to what's left of it once a grace of 3s (`GRACE`) from that
  SIGTERM is up, and a reap. Its group is sent SIGTERM once: a later stop,
  such as the supervisor's, keeps the first SIGTERM's grace. Its stdout is
  read and discarded meanwhile, so a command that writes as it stops can't
  block on a full pipe.
- **Past its limits.** A poll past its `timeout`, or printing more than
  `max_output`, is stopped.
- **Dropped.** A source dropped while its command runs, or the command that
  prints its token, as the run drops every source as it departs or stops, or
  as one fails, hands the command to the process supervisor (`Supervisor`,
  `command/supervisor.rs`), which sends its group SIGTERM at once. The
  command's stdout and the forwarding of its stderr stay open, so a command
  that writes as it stops isn't ended by a closed pipe.
- **Closing.** As the run closes its services, the supervisor stops every
  command it holds, waiting out their graces together, and waits for their
  stderr only until each one's grace is up. It closes first, so a closing
  run's commands take at most 3s, before the Pub/Sub engine's 5s drain,
  within a newer run's 10s wait for the lock.
- **The backstop.** A supervisor dropped without closing, as in a panic,
  sends each group it holds SIGKILL at once, and the command too
  (`kill_on_drop`), which the runtime reaps in the background.
- **A botwatch that dies.** On Linux, each command's parent-death signal is
  SIGTERM, set before it runs, so the kernel sends it once the thread that
  started it ends. The run and the peek poll their sources in their own
  select, not as tasks, so that's the thread polling the run: in the CLI,
  the main thread, inside `block_on`, which lasts until botwatch exits. A
  command whose botwatch has already gone by then doesn't run.
  The signal reaches only that process, not what it starts, which runs on
  until it exits or next writes to a closed pipe. A command also runs on if
  the kernel refuses to set the signal, as a sandbox may, or clears it, as it
  does for a set-user-ID, set-group-ID or file-capability program such as
  `sudo`. Elsewhere, a botwatch that dies leaves its commands running.
- **stderr.** A poll's stderr is read until it closes, up to 3s after its
  group is sent SIGKILL, as something it started outside its group may hold
  it open, and a stream's in the background until it closes. Once the
  supervisor holds a command, its stderr is read only until the grace is up.

## Filtering

A source filters its own events, in its poll, or for a Pub/Sub source or a
command stream, as it reads, through shared rules: `include` rules select
what's reported, and `exclude` rules skip what they match. Skipped events
still move the source along: the poll returns the state past them, so one
whose events are all skipped delivers a checkpoint of its progress
([pollers](#sources-updates-and-events)). An event is reported when it
matches any `include` rule, or always without any, and skipped when it
matches any `exclude` rule.
- **A rule** (`rule.rs`) matches when every field set in it matches and none of
  the exceptions in its `unless` does. An exception sets the same fields, and
  matches when every one of them does; one with an `unless` of its own fails
  the config. A rule can be only an `unless`. In an `exclude` rule with one, a
  field that's null or empty text fails the config, in the rule or an
  exception. A null reads as no field at all, so the rule would match everyone,
  or the exception keep them. In an `include` rule, both are patterns that a
  value can match. An `unless` serializes as it was given, a mapping or a
  list, so that a command that edits the config writes it back. Its errors
  quote the rule, since a config's other errors don't say which rule they're
  in.
- **`include`** (`filter.rs`), for file, Pub/Sub and command sources, is over
  a record's fields ([the file source](#the-file-source)). A record has
  whatever fields its writer gave it, so a path that's missing doesn't match,
  in an `unless` or outside it, and the key `unless` at the top of a rule is
  never a path. Where a rule shapes the state, the source applies it there: a
  `json` command poll's baseline is the ids its rules matched, and a Pub/Sub
  source acknowledges a message no rule matches at once, since a subscription
  can't hand it to anyone else.
- **Slack's `exclude`** (`slack/exclude.rs`) is over `user`, `bot_id`,
  `username` and a `text` regex, searched for anywhere in a message's raw
  text, and applies to an edit as to a post. The poller folds a poll into the
  state before it skips anything, so an excluded edit is still recorded in
  `reported`, and an edit to a message whose post was excluded is reported
  unless it's excluded too. Every message has all four fields as far as rules
  go, so an app's post without a `user` doesn't match an exception for one, and
  is skipped. A fifth, `top_level`, is the source's rather than the message's:
  whether it watches the conversation or a thread, configured or followed. So a
  reply that's also sent to the conversation matches `top_level: true` from the
  one and `false` from the other. An announcement is never skipped.
- **GitHub's `exclude`** (`github/exclude.rs`) is over the event `type`,
  `user`, the login, matched whatever its case, and a `text` regex, searched
  for in a comment's or review's body or a new head commit's message. A
  review holds several texts, and is matched whichever way leans towards
  reporting it: a rule's `text` matches one with no body, such as a lone reply
  on the diff, when every one of its comments does, and an exception's when its
  body or any of its comments does. A rule matches no event whose type lacks a
  field that it names, or that an exception without a `type` does: "unless it
  mentions me" can't be judged of a merge, which has no text, so the merge is
  reported. Nor can it be judged of a review with no body and no comments, such
  as a bare approval, though a rule's own `text` is matched against its empty
  body. An exception with a `type` is judged only of events of that type, and
  matches no other, so it never keeps the rule from applying to the rest:
  whoever names a type has said which events are the exception. Each in a list
  is taken on its own. Which fields a type has is one exhaustive match,
  `fields_of`, so a new type doesn't compile until it's decided.
- A rule or an exception with no field set, or for GitHub, with one that its
  `type` lacks, or for an exception, its rule's `type`, fails the config, as
  does an exception for another `type` than its rule's, which could never
  match. Git and `gcp_iam` sources take no rules.

## Code map

The workspace has three crates under `crates/`. The library, `botwatch`, holds
everything a run does, in `crates/botwatch/src/`:

| Module | What it holds |
| --- | --- |
| `source.rs` | The source contract, `Source`, with `next`, `changes`, `saved` and `follow`, its `Update`, and the type-erased form the engine selects over |
| `token.rs` | The token that the Slack or GitHub client calls with, fixed or printed by a command, and the config's `tokens` |
| `driver.rs` | The source driver, which turns a `Poller` into a source: pacing, prompts to poll at once, the capped delay, one-pass mode, `botwatch.source_down` after `DOWN_AFTER` failed polls in a row or at an outage, whether a source the run follows works, and where a fresh source starts, tried again through an outage |
| `registry.rs` | Source types, registered by their config's `type`: each reads its sources' settings and defaults, declares the services they need, and builds them |
| `service.rs` | Services, the per-run resources sources share, such as the Pub/Sub engine: started before any source, after the services they need, and closed after every source |
| `network.rs` | `Network`, how each source's last try got on, which says whether the machine looks offline, how long the run has been online, and when it's next to hear that a source works |
| `engine.rs` | The engine, under a run's policy, and the plan of a run, its sources started with their services: the replay, the select, saving each update before writing it, through its ledger, one save at a time beside the select, the departure, for an event or a failure that's news, quiet reports and the final save |
| `wait.rs` | `Wait`, what joins the rounds of a wait: whether one has left something to read, and which failures it has printed |
| `process.rs` | `Process`, one on this machine, told from a later one with its PID, and which of a wait's ancestors is its owner |
| `peek.rs` | The peek policy, its `PeekRecord`, and `botwatch.source_unchecked` |
| `config.rs` | The config: its sources, the run's two clocks and `ack`, kept as written, so that a config a command edits is written back as it was |
| `settings.rs` | What source configs share: local paths, the local types' defaults, and the checks serde can't express |
| `yaml.rs` | YAML 1.2, as the config and the state file are read and written, through `serde_norway`, with a config's merge keys applied |
| `duration.rs` | Durations as a config writes them |
| `time.rs` | Times to the millisecond, written in RFC 3339 |
| `state.rs`, `state/` | `StateFile`, with each source's activity and failures, the buffer and what the last wait printed, under its format's `version`, `StateStore`, which saves it once the file is unchanged since the run last read or wrote it, and its `Lock`, for a run, a wait and a peek; and the migration from 0.x, with its YAML 1.1 reader (`migration.rs`) |
| `quiet.rs` | `Activity`, when a source was last active and reported, and the quiet report |
| `health.rs` | `Health`, which decides whether a source's failure is news, and `Failure`, what the state file keeps of it |
| `record.rs` | The output `Record`, and the events a run writes itself |
| `writer.rs` | The output's writer thread |
| `delay.rs` | The capped delay's timing, shared by the file, git, Pub/Sub and command sources |
| `pattern.rs` | A config's regular expressions, in the `regex` crate's syntax, refusing a lookaround or a backreference by name |
| `rule.rs` | What every rule shares: its fields, its `unless`, the checks on both, and how they're written back |
| `filter.rs` | Include rules and fields, for the file, Pub/Sub and command sources |
| `files.rs` | The atomic file write, the lock on a config's directory, and random names |
| `http.rs` | HTTP calls for the API clients, retried by each service's rules: rate limiting waited out, and the API failing retried within a `Budget` |
| `gcp.rs` | What the Google Cloud clients share: their authorization, its errors, `MAX_AUTH_FAILURES`, and reading Google's responses and the `Date` header |
| `adc.rs` | Tokens from Application Default Credentials |
| `slack.rs`, `slack/` | The Slack source type; its client (`api.rs`, over `web.rs`), timestamps (`ts.rs`), events, the pure step that folds a poll into the state (`state.rs`), the poller, its pacing, thread discovery (`threads.rs`), the checks of threads off the page (`checks.rs`), following threads (`follow.rs`) and exclude rules |
| `github.rs`, `github/` | The GitHub source; its client (`api.rs`), what it keeps across runs (`cache.rs`), events, the head's checks, and exclude rules |
| `file.rs` | The file source |
| `git.rs` | Running git, and the git source |
| `pubsub.rs`, `pubsub/` | The Pub/Sub source; the REST API and its client, the engine, and the doorbell's service and ring source, `RingSource`, with each Slack source's `Listener` (`rings.rs`) |
| `gcp_iam.rs`, `gcp_iam/` | The `gcp_iam` source, and the IAM policy API and its client |
| `command.rs`, `command/` | The command source, in poll and stream mode, each command run in a process group of its own, and the process supervisor, which stops the commands that sources leave running |

`github/fake.rs`, `pubsub/testing.rs` and `slack/testing.rs` are in-memory
fakes of those APIs, for the library's tests. `health/testing.rs` runs the
engine again and again in virtual time, on scripted sources that break and are
mended. `spec.rs` and `spec/` hold the design specs' property tests, with a
fake of the IAM API of their own.

The binary, `botwatch-cli`, is the `botwatch` command, in
`crates/botwatch-cli/src/`:

| Module | What it holds |
| --- | --- |
| `main.rs` | The command line, with `run` the default command, and the exit status |
| `run.rs` | `botwatch run`, with the state file's lock and the signals that end a run |
| `wait.rs` | `botwatch wait`: its rounds, and the config, owner and clock it watches meanwhile |
| `program.rs` | The program that a wait runs, and the new version that it goes on as |
| `peek.rs` | `botwatch peek` |
| `edit.rs` | `botwatch add` and `botwatch remove` |
| `defaults.rs` | `botwatch defaults` |
| `show.rs` | `botwatch show` |
| `types.rs` | The source types it registers, with the tokens they read, and each source read as its type reads it |
| `clients.rs` | The Google Cloud API clients, authorized through Application Default Credentials |

`botwatch-conformance` is the black-box suite: it runs the binary that
`BOTWATCH_BIN` names against real files, git repositories and commands, and
fakes of the APIs it calls ([test settings](cli.md#test-settings)).

Adding a source type means adding:
- a source, usually a `Poller` that the driver runs;
- its settings, a `SourceSettings` with its `key`, `quiet_after`, checks and
  `Defaults`, and its state and events, serialized as the state file and the
  output write them;
- its type, a `TypedSourceType` that builds its sources, and declares any
  service they need, such as the Pub/Sub engine; if they read a token, it
  says so (`reads_token`), and its client calls through `Tokens`;
- its registration in `botwatch-cli`'s `types.rs`, with the token it reads,
  if any, and its client, if it needs one, with the base URL its API's
  `BOTWATCH_*_API_URL` variable gives, a [test setting](cli.md#test-settings)
  for pointing it at a fake; for a Google Cloud API, through `gcp.rs`, whose
  lasting auth failures fail the source at `MAX_AUTH_FAILURES` in a row;
- its arguments to `botwatch add`, and its lines in `botwatch show`;
- its conformance tests.

## Design specs

Properties the code is held to for as long as botwatch exists, and a change to
one is a deliberate decision. Each is checked by a property test.

### Where a run ends never changes what is emitted

For every source whose state has been saved, or that has a `start_after`, and
given the same activity at that source, the events successive runs emit for it
form the same sequence however each run ends, a crash included, and however
much of each run's output the caller acknowledges, once repeats are dropped by
`(source, id)` and `botwatch.*` events are ignored. Every later run emits an
event again until it is acknowledged, and those repeats come first, in their
original order. Only unacknowledged events are repeated, and no event is ever
skipped. A GitHub source is held to the same set of events but
not to one order, since GitHub can reveal events out of time order, and its
whole-second times don't order the events within one second. Until a state
with its `head` is first saved, it measures pushes from the head at each run's
start.

A Slack source's edits are held to it too, in this form: each reported
message's newest edit within `edit_window` is reported once, wherever runs
end, while the message is in the shared page, or for a reply in its thread's
replies, or reached by its edit rings.
Which earlier edits also surface depends on when polls happen, as with a
slower poll: edits between two polls fold into the later one. A message's
reported text is as it read when it was reported, and a repeat carries the
same text.

A discovering source's announcements are held to it in this form: every reply
that no thread source has reported, posted after the discovering source first
started, is covered by at least one announcement whose `since` is before it,
wherever runs end. For a source that first started from a `start_after`, or that
turned discovery on later, that's after its first poll with discovery. It holds
while the thread's first message is among the conversation's newest 200
top-level messages, or, once that has scrolled out, while the reply's ring is
heard. Which announcement an earlier reply folds into depends on when polls
happen. A fresh source starts from its first page: if that page is short, a
thread it doesn't show is recorded silently when a later page first shows it,
past any reply posted in between.

A source with `follow_threads` is held to it in a form of its own
([below](#following-threads-loses-and-repeats-nothing)).

A file source is held to it as one sequence of `file.record_appended` events,
while the file is only appended to. A truncation or a replacement can lose
records that were held or not yet read, depending on when botwatch sees it. A
git source is held to the same set of `git.commit_landed` events, each after
its parents, rather than to one sequence, since a merge can be listed in
different topological orders depending on what a run sees. That holds for
every commit except one that a forced move drops from the ref before it's
reported, or one the cap skips. `file.rewound`, `git.ref_forced` and
`git.commits_skipped` depend on when botwatch looks, so they're left out, as
`botwatch.*` events are. A delay changes when events are reported. It changes
which only by widening the window in which a rewind or a forced move can drop
them.

A Pub/Sub source is held to it as a set: every message published after the
source started and matching `include` is reported, each under its message
ID, in no guaranteed order. That holds while the subscription retains the
message, since a message is acknowledged in Pub/Sub only after it's saved.

A `gcp_iam` source is held to it in the form Slack edits are: each change to
a watched triple that's still in place at a poll is reported once, wherever
runs end. A binding granted and revoked between two polls is never seen, as
with a slower poll.

A command source in poll mode is held to it in the form a `gcp_iam` source
is: each change still in place at a poll is reported once, wherever runs
end, and one undone between two polls is never seen. A stream is held to one
sequence of `command.record` events, given a command that, started with a
cursor, prints the same records after it.

Without either, a new source's state is first saved as soon as the source
delivers its first update. Until then, each run starts it from that run's own
now. The gap between runs observes nothing, so
several changes made inside it can surface as one, just as they would with a
slower poll.

Checked by `crates/botwatch/src/spec.rs`, which runs the engine in-process
again and again, as a caller does, from a saved state in some cases and from
each source's `start_after` in the others. Its cases acknowledge none, all, or
a prefix of each run's output, or acknowledge by `ack: exit`, and some kill
every other run before it departs. The first two kills come as SIGKILL does, at
a Pub/Sub source's update: as it's handed over, its save lost, and as its save
lands, before the source is told. The rest come once the run has written
something: as SIGKILL does, a save in flight landing, or lost just after a
write; or as SIGTERM does, through the stop token. The kills follow a fixed
rotation, so that a failure reproduces. Each run's replays are checked against
what the caller acknowledged, by its own account. Its thread and pull request
have a `quiet_after`, so quiet reports ride along, and it checks they are
delivered like events without ever waking the caller. Its file, git and Pub/Sub
sources have a delay, so holds are saved, and resumed, across runs that end and
runs that are killed, and its git history has a merge. Its subscription holds a
message published before the source started, which is never reported, and
delivers what's leased again twice along the way; what a run killed hard
leased lapses before the next run. Its IAM source watches one member on a
bucket whose bindings are granted, revoked, retitled and changed for that
member and another. Its command sources
poll a status file's text, with a delay, and a file of jobs as JSON lines,
which come and go, one of them coming back, and stream a JSON-lines file
through `tail`, with a delay, from a cursor it resumes inclusively, each step
ending on a record it reports. Its Slack sources have a doorbell, rung for each
post and edit, on the engine the Pub/Sub source uses. Where the spec's form
rests on a saved state, the activity waits for a run to leave it, as no later
kill can undo: a top-level post that scrolls a message out of the shared page
waits until the message is read at its last edit, and the push waits until the
pull request's head is saved.

### A broken source is told, and wakes the agent four times at most

Over any sequence of runs with a state file, however each run ends and
whatever the caller acknowledges, a source that goes from working to broken
wakes the caller at most four times: once to tell it of the outage, once of the
failure that it turns into, and once more for each if a run finds that the
caller hasn't acknowledged that. Each comes an hour or more after the
source's last record with `wake: true`, unless the caller hadn't acknowledged
that one. A run that writes nothing with `wake: true` lasts its quiet timeout.
So a source that stays broken, or keeps breaking, can't spin a loop around
botwatch.

The other way round, a source that breaks and stays broken wakes the caller
while runs wait. One that a run has seen work, and that then fails, does so
within an hour. One that's down does so at the first read to fail once the
outage has lasted 30 minutes with the machine looking online, or up to a minute
later if the machine turns out to be online only then, or an hour after
the source last woke the caller, if that's later. That holds whatever the runs'
lengths, even if each reads the source once, and if some are killed, each losing
up to a minute of the outage's time. But a run has to last long enough for a
read to fail, which can take three and a half minutes when a service accepts
calls and never answers.

Once the caller has been told, each run that sees a read of the source fail says
so again with `replay: true`, until the caller acknowledges it. So an agent
whose turns fail, any number of times and whichever runs are killed, hears of
the source in the first turn that succeeds after such a run.

While the machine looks offline, an outage whose source can't connect doesn't
wake the caller. Any other does so once it has lasted 12 hours awake, and no
sooner.

Checked by `crates/botwatch/src/spec/failures.rs`, which runs the engine
in-process in virtual time. Its sources, two services and a command, are each
read at a pace of their own, from once a minute to once a run, and each read
takes time. They go down, can't be reached or fail, change how they're broken
and are mended, at random moments between and during runs. Each run has a quiet
timeout, linger and `ack` of its own, acknowledges what was read or doesn't,
and may be killed: at a random moment, as a save lands, before its records are
written, or just after. Then one source is broken for good, with the machine
online or offline, until the caller hears of it, and then until it deals with
it: it runs botwatch as the guide's scripts do, and up to five of its turns fail.
Each case follows from its seed, so that a failure reproduces.

### A wait prints what a caller's loop would

Given the same activity, a wait prints what the same rounds would print as runs
in a caller's loop, which goes on until a run has something for its agent, and
acknowledges what the runs before it left that didn't. The one difference is
that a wait leaves out each record that says again, without news, that a source
is broken. That holds wherever either is killed, and wherever a round is cut
short.

And an agent that reads each wait's output before it starts the next with
`--ack last` misses no event, though its session may end before it reads one, and
another go on in its place.

Checked by `crates/botwatch/src/spec/waits.rs`, in virtual time, on the sources
of the spec above. Each case puts a wait and a loop through the same events,
failures, cuts and kills, at random moments, and compares every record. An agent
reads most waits' output, and its session ends before it has read the rest. Once
everything is mended, it must have read every event.

### Following threads loses and repeats nothing

With `follow_threads`, every reply in a followed thread, posted after the top
level first started and matching no `exclude` rule, is emitted under the thread's
key, and always with the same `seq`, however runs end, as threads are dropped
and followed again, and as the caller adds them to the config and takes them
out. It holds for a reply that comes while the thread is followed, or while its
first message is on the conversation's newest page, or whose ring is heard. For
a top level that first started from a `start_after`, or that turned
`follow_threads` on later, it holds for replies after its first poll with it. A
thread that `follow_threads.exclude` matches is never followed.

Checked by `crates/botwatch/src/spec/following.rs`, which runs the engine
in-process in virtual time. A channel is posted to at random, during runs and
between them, and some runs are killed: at a random moment, as a save is lost,
or as one lands, before its records are written. In some cases the newest page
holds the whole channel. In others it's tiny, so that threads scroll off it
and pass the limit, with a doorbell and without one. In the rest, many threads
leave it at once, while Slack limits how fast they can be read. Meanwhile Slack
goes down for a while, or for replies alone, or refuses a thread's, or a thread is
deleted, after which its replies needn't be emitted. Some of the runs are rounds of
a wait, and many of those are cut short, as by a changed config. No run may poll
over and over without a pause. Each case follows from its seed, so that a failure
reproduces.

The same file counts the calls that ten quiet threads cost, all off the newest
page. A wait's rounds make as many as plain runs of the same length, and rounds
that are cut as often as they may be, no more than twice as many as one long run.

### A channel's messages don't wait for its threads

With `follow_threads` or `discover_threads`, a message to the channel is written
within two polls of being posted, however many threads wait to be read or
checked, and however long Slack keeps those calls waiting. And however short the
runs are, as long as each lasts for a call or two, every reply comes in the end.

Checked by the same file, with a hundred threads that leave the page at once, and
with 150 that wait for a check while no run lasts longer than 40 seconds, at 50
calls a minute. It also checks that the ten liveliest of a hundred followed
threads stay followed, whichever Slack answers first, and that an outage of the
threads' calls alone is reported as any source's is, while the channel's messages
come: once a run, and once as news.
