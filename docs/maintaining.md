# Keeping the docs current

The user guide and the reference are the Markdown files in this directory. GitHub
shows them as they are, and [mdBook](https://rust-lang.github.io/mdBook/) builds
the same files into the site. There's no second copy to update.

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
   | How it works inside | [`design.md`](design.md) |

2. **Look for what leans on it,** by name and by the old value: `grep -rnE
   'poll_interval|\b3[05] ?s' README.md docs`. Diagrams hold values too. The guide
   explains when and why to use something, and links to the reference for the rest, so
   most changes don't reach it.

If a change makes a guide page wrong and you can't rewrite it well right now,
delete what's wrong. A short page is better than a misleading one.

## What's checked for you

- **Links between these pages, and their anchors**, in the Markdown and on the site,
  by `scripts/docs`. It doesn't follow links to other sites.
- **Every config.** The conformance suite loads each `yaml` block, and fails if
  botwatch refuses it. So show a key inside its source, or under `defaults`.

Console sessions aren't checked. Run the commands, and paste what they print.

## Adding a page or a diagram

- A page needs a line in [`SUMMARY.md`](SUMMARY.md), which is the site's sidebar.
- A diagram is an SVG file in `images/`, written by hand. Copy one, and keep its
  `<style>` block: it's what makes the diagram follow the reader's light or dark
  theme. Keep it 480 wide and its text at 13px or more, so that it reads on a
  phone, and put what it says in the image's alt text.
- `<div class="cards">` around a list makes a grid of cards on the site, and
  stays a list on GitHub. `<div data-widget="…">` is an interactive figure from
  `theme/widgets.js`, which GitHub doesn't show, so the text around it has to
  stand without it.
- Examples use invented names: `octo-org/octo-repo`, `C0123456789`,
  `example.com`.

## Publishing

Every push to `v1` or `main` publishes the site, by replacing the `gh-pages`
branch (see [`docs.yml`](../.github/workflows/docs.yml)). GitHub Pages serves that
branch at <https://kroeplex.github.io/botwatch/>. The site is plain files with
relative links, so any static host can serve it, under any path.
