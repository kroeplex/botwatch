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
   tag=1.0.0-beta.4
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

## Upgrade

Read the [changelog](https://github.com/kroeplex/botwatch/blob/v1/CHANGELOG.md)
for deployment notes, then install the new release over the old one, the same
way you installed it. Your config and state file stay as they are.

You don't have to stop your agents first. A run that's waiting carries on with
the old version, and the next run uses the new one.

## Coming from 0.x

0.x is the Python version, on the repository's `main` branch. Your state file
moves to 1.0 by itself. Your config may need a few edits.

**Check your config first.** `show` reads it without starting a run, and names
what it refuses:

```console
$ botwatch show --config watch.yaml
botwatch: bad config watch.yaml: invalid type: string "yes", expected a boolean
```

It stops at the first problem, so repeat it until it lists your sources. These
are the edits you're most likely to need:

- `yes`, `no`, `on` and `off` are plain text. Write `true` or `false`.
- Patterns can't look ahead or behind, so an `exclude` rule with `(?!…)` needs
  rewriting.
- A `pubsub` source with `rings` becomes the top-level `doorbell` key.

The [deployment notes for
1.0](https://github.com/kroeplex/botwatch/blob/v1/CHANGELOG.md#1-0-0-beta-1)
have the rest, with an example of each.

**Then run it.** The first run converts the state file, with every source's
place and everything you haven't acknowledged. It keeps the old one beside it as
`state.yaml.0x`.

> [!WARNING]
> Don't run 0.x and 1.0 on the same state file. Each new run stops the one
> that's waiting, whichever version it is, and 0.x can't read the file once 1.0
> has converted it. Move everything that uses a state file at the same time.

To try 1.0 before you switch, give it copies of both files, and a Pub/Sub
subscription of its own if you use one. To go back to 0.x, stop botwatch and
rename `state.yaml.0x` to `state.yaml`. It carries on from where 0.x left off,
so you'll see some events again.

## Remove it

Delete `~/.local/bin/botwatch`, or run `cargo uninstall botwatch-cli` if you
built it. The only other files are the ones you chose: your config, your state
file, and the `.lock` file beside it.
