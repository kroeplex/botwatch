# Keeping the docs current

The user guide and the reference are the Markdown files in this directory. GitHub
shows them as they are, and [mdBook](https://rust-lang.github.io/mdBook/) builds
the same files into the site.

```console
$ brew install mdbook lychee
$ scripts/docs serve     # live preview at http://localhost:3000
$ scripts/docs           # build the site and check every link
```

## When you change botwatch

1. **Update the one page that owns the fact.**

   | What changed | Its home |
   | --- | --- |
   | A config key, its default or its limits | [`config.md`](config.md) |
   | An event, a field, or what a record means | [`events.md`](events.md) |
   | A command, a flag or an environment variable | [`cli.md`](cli.md) |
   | How soon each source notices something | [`runs.md`](guide/runs.md#how-soon-you-hear-about-something) |
   | How it works inside | [`design.md`](design.md) |
   | What's worth knowing, or changing, when you upgrade | The changelog's [release notes](#release-notes) |

2. **Look for what leans on it.** Search by its name and by its old value, and for
   something new, by the name of its nearest sibling:

   ```console
   $ grep -rnE --exclude-dir=issues 'poll_interval|\b30 ?s' README.md docs
   ```

   The diagrams in `images/` turn up too. Leave `issues/` alone: those record what was
   decided at the time.

If a change makes a guide page wrong and you can't rewrite it well right now,
delete what's wrong. A short page is better than a misleading one.

The guide says when and why to use something, and leaves names and numbers to the
reference. Keep it that way, and most changes won't reach it.

## Release notes

People read the
[changelog](https://github.com/kroeplex/botwatch/blob/HEAD/CHANGELOG.md) when they
upgrade, to see what they could use and what they have to change. A release lists its
pull requests' titles under `### Changes` by itself. For a new feature, or a change that
people will notice, add the rest by hand under `## [Unreleased]`, in the same pull
request:

- **`### What's new`** says what someone can do now that they couldn't before, and when
  it's worth using. Two or three sentences do, with a link to the guide for how. Don't
  repeat the guide.
- **`### Deployment notes`** says what to change in an existing setup, and what will behave
  differently if nothing is changed. Show the old way and the new one here, since the guide
  only describes the current version.

Give each feature or step a `####` heading of its own. Link with paths from the top of the
repository, such as `docs/guide/runs.md`: a release links to the changelog at its own tag,
and from there they open that release's docs. A fix or an internal change needs a
deployment note only if there's something to do, or if a working setup will behave
differently.

## What's checked for you

- **Links** between these pages and to this repository's files, with their anchors, by
  `scripts/docs`, and those in the README and the changelog. It doesn't follow links to other sites. A file outside this directory,
  or in `issues/`, isn't on the site, so link to it by its full GitHub address.
- **Every config,** by the conformance suite, which fails if botwatch refuses a `yaml`
  block. So show a key inside its source, or under `defaults`.
- **Every flag:** the same suite fails if `cli.md` and `--help` name different ones.

  ```console
  $ cargo build -p botwatch-cli
  $ BOTWATCH_BIN=target/debug/botwatch cargo test -p botwatch-conformance --test docs \
      -- --include-ignored
  ```

Console sessions and scripts aren't checked. Run them, and paste what they print.

## Adding a page or a diagram

- Don't link one page to another directory's `README.md`: on the site, that file is called
  `index.html`, and the link check fails.
- A page needs a line in [`SUMMARY.md`](SUMMARY.md), which is the site's sidebar.
- A diagram is an SVG file in `images/`, written by hand. Copy one, and keep its
  `<style>` block: it's what makes the diagram follow the reader's light or dark
  theme. Keep its `viewBox` 480 wide and its text at 14px or more, so that it reads
  on a phone, with `width="620"` and a height in proportion. Put what it says in the
  image's alt text.
- `<div class="cards">` around a list makes a grid of cards on the site, and
  stays a list on GitHub. `<div data-widget="…">` is an interactive figure from
  `theme/widgets.js`, which GitHub doesn't show, so the text around it has to
  stand without it.
- Examples use invented names: `octo-org/octo-repo`, `C0123456789`,
  `example.com`.

## Publishing

The site describes the latest full release, so a change to these pages goes live with the
next one. `scripts/release` moves the `latest` branch to each full release, and names it in
the [install guide](guide/install.md)'s commands. Pushing `latest` publishes the site, so do
that once the release has its files.

[`docs.yml`](../.github/workflows/docs.yml) replaces the `gh-pages` branch, which GitHub
Pages serves at <https://kroeplex.github.io/botwatch/>.
