# Changelog

<!--
  Do NOT hand-write `### Changes` - the release tooling generates it from merged
  PR titles. Other subsections like `### Deployment notes` are hand-written. Anything
  written under `## [Unreleased]` will be included in the next release.
  See https://github.com/kroeplex/dev-docs/blob/main/docs/changelog-convention.md
-->

## [Unreleased]

## <span id="0-6-0" /> [0.6.0](https://github.com/kroeplex/botwatch/compare/0.5.2...0.6.0) - 2026-12-03

### Changes

* Reserve RFC 0018 - Wake a Slack source as soon as its conversation changes, through a doorbell
* RFC 0018: Wake a Slack source as soon as its conversation changes, through a doorbell ([#46](https://github.com/kroeplex/botwatch/pull/46))
* Wake a Slack source as soon as its conversation changes, through a doorbell ([#47](https://github.com/kroeplex/botwatch/pull/47))

### Upgrade notes

Nothing changes without a `doorbell` in the config. With one:
- **The extra.** botwatch needs its `pubsub` extra, `botwatch[pubsub]`, and
  Application Default Credentials. Without the extra, a run exits 2.
- **A new event type.** A run may write `botwatch.doorbell_failed`, under the
  source key `botwatch:doorbell`, so a reader that validates records strictly
  needs to accept it.
- **`show --json`** now carries a `doorbell` key, `null` without one.

## <span id="0-5-2" /> [0.5.2](https://github.com/kroeplex/botwatch/compare/0.5.1...0.5.2) - 2026-12-03

### Changes

* Track turbopipes' latest release rather than a pinned tag ([#45](https://github.com/kroeplex/botwatch/pull/45))

## <span id="0-5-1" /> [0.5.1](https://github.com/kroeplex/botwatch/compare/0.5.0...0.5.1) - 2026-12-03

### Changes

* Drop preemptive upper bounds from the dependencies ([#44](https://github.com/kroeplex/botwatch/pull/44))

## <span id="0-5-0" /> [0.5.0](https://github.com/kroeplex/botwatch/compare/0.4.0...0.5.0) - 2026-12-03

### Changes

* Make scripts/ci fail when a step fails ([#42](https://github.com/kroeplex/botwatch/pull/42))
* Let a GitHub exclude rule match the event type ([#43](https://github.com/kroeplex/botwatch/pull/43))

## <span id="0-4-0" /> [0.4.0](https://github.com/kroeplex/botwatch/compare/0.3.3...0.4.0) - 2026-12-03

### Changes

* Poll a Slack conversation faster while it's active ([#41](https://github.com/kroeplex/botwatch/pull/41))

### Upgrade notes

A Slack source now polls every `active_poll_interval` (10s by default) for
`active_window` (10m) after any message in its conversation, and every
`poll_interval` otherwise. A conversation in use therefore costs about three
times as many `conversations.history` calls while it stays active. A watch set
already near Slack's rate limit should raise `poll_interval` or shorten
`active_window`. `active_window: 0s` keeps the old pace.

`botwatch show` prints such a source as `every 30s, 10s while active`, and its
`--json` output carries the new settings.

## <span id="0-3-3" /> [0.3.3](https://github.com/kroeplex/botwatch/compare/0.3.2...0.3.3) - 2026-12-03

### Changes

* Retry a GitHub 401 a few times before failing the source ([#40](https://github.com/kroeplex/botwatch/pull/40))

## <span id="0-3-2" /> [0.3.2](https://github.com/kroeplex/botwatch/compare/0.3.1...0.3.2) - 2026-12-02

### Changes

* Reserve RFC 0017 - Acknowledge delivery, and keep printed events until it is acknowledged
* Read a new pull request's head instead of failing the source ([#39](https://github.com/kroeplex/botwatch/pull/39))

## <span id="0-3-1" /> [0.3.1](https://github.com/kroeplex/botwatch/compare/0.3.0...0.3.1) - 2026-11-23

### Changes

* Report checks that concluded since a new source's start position ([#37](https://github.com/kroeplex/botwatch/pull/37))

## <span id="0-3-0" /> [0.3.0](https://github.com/kroeplex/botwatch/compare/0.2.1...0.3.0) - 2026-11-23

### Changes

* Wake when a watched pull request's checks conclude ([#36](https://github.com/kroeplex/botwatch/pull/36))

### Upgrade notes

A GitHub source now also reads its head commit's checks and commit statuses. A
fine-grained token or GitHub App needs read access to checks and commit
statuses as well as pull requests, or the source fails on every run.

## <span id="0-2-1" /> [0.2.1](https://github.com/kroeplex/botwatch/compare/0.2.0...0.2.1) - 2026-11-23

### Changes

* Print the installed version with `botwatch --version` ([#35](https://github.com/kroeplex/botwatch/pull/35))

## <span id="0-2-0" /> [0.2.0](https://github.com/kroeplex/botwatch/compare/0.1.0...0.2.0) - 2026-11-23

### Changes

* Keep pyproject's quoting when a release sets the version ([#33](https://github.com/kroeplex/botwatch/pull/33))
* Wake on pushes and state changes to a watched pull request ([#34](https://github.com/kroeplex/botwatch/pull/34))

## <span id="0-1-0" /> [0.1.0](https://github.com/kroeplex/botwatch/releases/tag/0.1.0) - 2026-11-23

The first release of botwatch: one command an AI agent runs instead of
polling. It waits on every source at once, exits when something happens, and
prints the new events as JSON lines, so the agent idles for free and wakes only
when there's something to read.

- **Sources:** Slack conversations and threads, and GitHub pull requests'
  comments and reviews.
- **Memory between runs:** a state file, written atomically, with which a run
  that ends early, or crashes, may repeat events but never skips one.
- **A watch set the agent manages itself:** `botwatch add`, `remove`,
  `defaults` and `show`, so it never has to edit the YAML.

See the [README](README.md) to get started.

### Changes

* Scaffold the repo: Kroeplex boilerplate and the issue tracker ([#1](https://github.com/kroeplex/botwatch/pull/1))
* Add the botwatch design RFC ([#2](https://github.com/kroeplex/botwatch/pull/2))
* Decompose the design RFC into eleven per-component implementation issues ([#3](https://github.com/kroeplex/botwatch/pull/3))
* Track the boilerplate resync this repo needs before it is published ([#4](https://github.com/kroeplex/botwatch/pull/4))
* Stand up the Python project: package, tooling, and CI ([#5](https://github.com/kroeplex/botwatch/pull/5))
* Replace the design RFC with a short proposal built on sources ([#15](https://github.com/kroeplex/botwatch/pull/15))
* Watch a Slack conversation or thread as an async generator ([#16](https://github.com/kroeplex/botwatch/pull/16))
* Select over many sources at once, departing on a quiet timeout and a linger ([#17](https://github.com/kroeplex/botwatch/pull/17))
* Add the botwatch command: config in, JSON lines out ([#18](https://github.com/kroeplex/botwatch/pull/18))
* Keep each source's place between runs in an optional state file ([#19](https://github.com/kroeplex/botwatch/pull/19))
* Skip messages that match caller-configured exclude rules ([#20](https://github.com/kroeplex/botwatch/pull/20))
* Resync the vendored boilerplate ahead of publishing ([#21](https://github.com/kroeplex/botwatch/pull/21))
* Depend on turbopipes 0.4.0 by its tag ([#24](https://github.com/kroeplex/botwatch/pull/24))
* Write the README and the design, CLI and API docs ([#23](https://github.com/kroeplex/botwatch/pull/23))
* Add scripts for cutting releases ([#25](https://github.com/kroeplex/botwatch/pull/25))
* Reserve Enhancement 0016 - Retire sources that have gone quiet, with a heads-up one run ahead
* Share one history call among a conversation's sources, so idle threads cost nothing ([#26](https://github.com/kroeplex/botwatch/pull/26))
* Add commands to edit and inspect the watch set ([#27](https://github.com/kroeplex/botwatch/pull/27))
* Watch GitHub pull requests' comments and reviews ([#29](https://github.com/kroeplex/botwatch/pull/29))
* License botwatch under Apache-2.0 ([#22](https://github.com/kroeplex/botwatch/pull/22))
* Keep the agents' git identity out of the repository ([#30](https://github.com/kroeplex/botwatch/pull/30))
* Set defaults for every source of a type ([#31](https://github.com/kroeplex/botwatch/pull/31))
* Let a new source start after a position the caller names ([#32](https://github.com/kroeplex/botwatch/pull/32))
