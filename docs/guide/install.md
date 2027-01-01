# Install and upgrade

botwatch is a single binary for macOS and Linux. There's no service to run and
nothing to sign up for. This page gets you to a working `botwatch --version`,
and covers upgrading and removing it.

## Download a release

Each release has a binary for macOS on Apple silicon and for Linux on x86-64 and
ARM64. On anything else, such as an Intel Mac, [build it from
source](#build-it-from-source).

1. **Download it.** The first line names the release: find the newest on the
   [releases page](https://github.com/kroeplex/botwatch/releases). The rest
   picks the file for your machine and downloads it to a temporary directory.

   ```bash
   tag=1.0.0-rc.1
   case "$(uname -sm)" in
     "Darwin arm64") target=aarch64-apple-darwin ;;
     "Linux x86_64") target=x86_64-unknown-linux-gnu ;;
     "Linux aarch64") target=aarch64-unknown-linux-gnu ;;
     *) echo "No binary for this machine: build it from source" ;;
   esac
   name="botwatch-$tag-$target"
   base="https://github.com/kroeplex/botwatch/releases/download/$tag"
   cd "$(mktemp -d)"
   curl -fsSL -O "$base/$name.tar.gz" -O "$base/SHA256SUMS"
   ```

2. **Check it.** In the same terminal, on macOS:

   ```bash
   shasum -a 256 --check --ignore-missing SHA256SUMS
   ```

   On Linux:

   ```bash
   sha256sum --check --ignore-missing SHA256SUMS
   ```

   Either prints the file's name and `OK`. That rules out a damaged download. Releases
   aren't signed, so it doesn't prove who made it.

3. **Put it on your `PATH`.** Any directory on it will do. This uses
   `~/.local/bin`:

   ```bash
   tar -xzf "$name.tar.gz"
   mkdir -p ~/.local/bin
   mv "$name/botwatch" ~/.local/bin/
   botwatch --version
   ```

The last line prints `botwatch` and the release you chose. Next, see it work:
[Your first wait](first-wait.md) takes about ten minutes and needs no tokens.

## If it doesn't start

**`command not found`.** `~/.local/bin` isn't on your `PATH`, as on a new Mac.
Add it, then open a new terminal. For zsh, the default on macOS:

```bash
echo 'export PATH="$HOME/.local/bin:$PATH"' >> ~/.zshrc
```

For bash, use `~/.bashrc` instead.

**The wrong version.** Another `botwatch` comes first on your `PATH`. `type -a
botwatch` lists them all, in order. Remove the ones you don't want.

**macOS says it can't verify it.** macOS marks files downloaded with a browser,
and blocks a marked program that isn't notarized by Apple, as botwatch isn't.
`curl` doesn't add the mark. If you did use a browser, check the download as
above, then remove the mark:

```bash
xattr -d com.apple.quarantine ~/.local/bin/botwatch
```

**`GLIBC_2.39' not found`.** The Linux binaries need glibc 2.39 or later, the C
library that Ubuntu 24.04, Debian 13 and Fedora 40 have. `ldd --version` prints
yours. On an older system, or on Alpine, which uses a different C library, build
it from source.

## Build it from source

botwatch isn't on crates.io, so `cargo install` needs the repository's address.
You need [Rust](https://rustup.rs) 1.96 or later, and a C compiler. With `tag`
set to a release, as in the first line above:

```bash
cargo install --locked --tag "$tag" \
  --git https://github.com/kroeplex/botwatch botwatch-cli
```

It takes a minute or so, and puts `botwatch` in `~/.cargo/bin`.

## Tokens

Files, git refs and commands need no token. Each of the others has a page that
says what to create and which permissions to give it: [Slack](sources/slack.md),
[GitHub](sources/github.md) and [Google Cloud](sources/google-cloud.md).

botwatch reads the Slack and GitHub tokens from its environment, in `SLACK_TOKEN` and
`GITHUB_TOKEN`. Or the config can name a command that prints each one:

```yaml
tokens:
  github: [gh, auth, token]
  slack: [cat, /home/me/.config/my-agent/slack-token]
```

That's worth doing in two cases:

- **The token expires,** as a GitHub App's does after an hour. When GitHub or Slack
  refuses it, botwatch runs the command again and carries on with the new one. Have the
  command print the same token until that nearly expires, since [each new one
  costs](sources/github.md#what-it-costs).
- **You'd rather not have it in the environment** of whatever starts botwatch, where every
  program started from there can read it.

It doesn't hide the token from an agent that can run the same command. [Keep the tokens
out of its reach](unattended.md#give-it-less-to-misuse) as well. The
[reference](../config.md#tokens) has the details.

## Upgrade

Each [release](https://github.com/kroeplex/botwatch/releases) links to its changelog. Read
the one for the release you're installing, down to your own version. *What's new* says
which features you may want to use, and *Deployment notes* what to change in your setup.
Then install the new release over the old one, the same way you installed it. Your config
and state file stay as they are.

Until 2.0, an upgrade won't break your setup. Each 1.x release reads the config and state
file of the ones before it, and keeps:

- the [commands](../cli.md), with their options and exit statuses;
- the [records and events](../events.md) that they print, and the fields of `show --json`;
- the [environment variables](../cli.md#environment), those that a
  [stream's command](../config.md#command) gets too;
- the [doorbell contract](../doorbell.md).

A release can add to any of these. So have your scripts ignore an event, a field or a value
that they don't know, and take an exit status that they don't know for an error.

What can change at any time is what's meant for people to read: messages on stderr, and
`show` without `--json`. So can what the state file holds, which `show --json` has as
`state`, the [test settings](../cli.md#test-settings), and the Rust crates.

If a release gives you trouble, [go back](../cli.md#a-new-version) to the one before in the same
way, and take any setting that's new in the later one out of your config. The state file can
almost always stay as it is. The exception is a release that saves something there without
which you'd lose events: the one before then refuses the file. That release's deployment
notes say so.

You don't have to stop your agents. A wait that's running [moves to the new
version](../cli.md#a-new-version) by itself, without waking its agent. That takes up to one
`quiet_timeout`, 20 minutes unless you've set another. If the new version can't read your
config, the wait stays on the old one until you've fixed that.

This works for a wait that's started as `botwatch`, or by a path that leads to the new version
once it's installed. One that's started by a path with the version in it stays on that version.

## Coming from 0.x

0.x is the Python version, which ended with
[0.16](https://github.com/kroeplex/botwatch/tree/0.16.0). Your state file moves to 1.0
by itself, on the first run. Each source keeps its place, and what wasn't
acknowledged is kept too. Your config may need a few edits. `show` names what
1.0 refuses, one problem at a time, without starting a run:

```console
$ botwatch show --config watch.yaml
botwatch: bad config watch.yaml: invalid type: string "yes", expected a boolean
```

The [deployment notes for
1.0](https://github.com/kroeplex/botwatch/blob/HEAD/CHANGELOG.md#1-0-0-beta-1) have an
example of each edit, and say how to go back.

> [!WARNING]
> Don't run 0.x and 1.0 on the same state file. Each new run stops the one
> that's waiting, whichever version it is, and 0.x can't read the file once 1.0
> has converted it. Move everything that uses a state file at the same time.

To try 1.0 before you switch, give it copies of both files, and a Pub/Sub
subscription of its own if you use one.

## Remove it

Delete `~/.local/bin/botwatch`, or run `cargo uninstall botwatch-cli` if you
built it. The only other files are the ones you chose, your config and your state
file, and, next to the state file, a `.lock`, a `.github.json` if you watched a pull request,
and a `.0x` if you upgraded from 0.x.
