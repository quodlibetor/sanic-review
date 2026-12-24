# sanic-review

<img src="docs/images/banner.png" alt="A crudely drawn blue hedgehog-ish lump running fast and holding up a magnifying glass, beside the words sanic review.">

Review things really really fast, if you consider AI reviewing things review.

sanic-review watches GitHub as you: review requests, pushes, replies,
approvals. When someone requests your review, pushes to a PR you've reviewed,
or marks a draft ready, it checks the PR out and runs a read-only `claude -p`
agent over it. The agent drafts review comments. You
read them, edit them, accept or reject them, and then, if you click the
button, they're posted as a normal GitHub review under your name. Each
run's agent output, its transcript, can be read on the dashboard, live
while the run runs, and the dashboard can show a desktop notification when
a run finishes, if you turn that on in its settings.

Nothing is posted until you click.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/index-dark.png">
  <img src="docs/images/index.png" alt="The dashboard index: filters beside the reviews you owe, with your PRs in a second tab. The reviews are in sections: needs you, groups of related PRs, held, in flight and nothing to do now. Each row leads with a status chip, such as 4 drafts, 3 to post, 1 to answer, Failed, Held, Running or You approved, then the PR's title, and ends with who has reviewed it. A group is a box whose header is one line: its name, a bar with a coloured segment for each state its PRs are in, how many need you and how many it has.">
</picture>

## What it isn't

- **It isn't a substitute for reading the code.** It's a way to start a
  review with a pile of opinions already written down. Some of them will be
  wrong, confidently. You're the one posting them.
- **It isn't free.** Every review spends your Claude tokens, and polling
  spends your GitHub rate limit. So out of the box it holds every review
  until you start it (manual reviews); turn that off, with `m` in the TUI or
  the dashboard's settings, once you'd rather it just reviewed, or set it
  per profile in the config editor. With `auto_review_authors` set,
  `other_authors = "list"` goes further: requests from anyone else aren't
  queued at all, just listed as not queued, and Review now starts one.
  `auto_review_authors` also queues reviews of every open, ready PR by the
  people and teams it lists, in the repos your profiles cover, whether or
  not anyone asked you; a big team's PRs can be a lot of reviews at once.
- **It only drafts reviews of other people's PRs, for now.** Replies in
  threads you're in, and comments on your own PRs, show up as things to
  answer, but it doesn't draft answers or fixes for them yet.

## Safety model

As implemented, not as hoped:

- **Nothing is posted or pushed without an explicit action from you**: a
  click in the dashboard, or a command you run. The only code that writes to
  GitHub is the dashboard's submit path, and it shows you every request it
  will send, with its exact body, before you confirm.
- **Agents get read-only tools and no GitHub credentials.** Reviews run
  `claude -p` with only the file-reading tools plus Agent and Skill
  (`runner.tools` narrows that; tools that write, run commands or reach
  the network are refused), `--restricted` to the checkout and the directories you
  configure, and no MCP servers but sanic-review's own. Environment variables that look like
  GitHub tokens are removed before it starts. PR text is fenced as data in
  the prompt, but prompt injection is still possible; the mitigation is
  that the worst the agent can do is write a bad draft, which you then
  read.
- **Skills run as you.** A skill's shell commands run outside those
  limits, and the PR's own `.claude/skills` and `.claude/agents` load
  with yours. A PR that has ever changed anything under a `.claude`
  directory is never reviewed by itself: it's held, with a warning, until
  you start it. So is one whose base branch has `.claude` changes that the
  default branch doesn't, unless you name that branch in the profile's
  `trusted_bases`, which lets whoever can push to it run commands as you. Drop `Skill` and `Agent` from `runner.tools` unless you
  trust every skill the agent can find; see Tools in
  [docs/DESIGN.md](docs/DESIGN.md#runner).
- **The agent can read what you let it read.** It's given the
  latest default branch of each repository the PR's profile names in
  `repos`, as committed, and the directories in `read_paths` as they are on
  disk, untracked files (`.env`, say) and all. Your own checkouts aren't
  given unless `read_paths` covers them, but a skill's shell commands can
  still read them (see above). A poisoned PR could get it to quote a
  file into a draft. Read drafts before posting them.
- **An agent can ask for more repositories, within its profile's reach.**
  It has tools of sanic-review's own. `search_code` has the running `serve`
  search the repositories that the profile's `repos` or `reach` covers, with
  GitHub's code search, so the text it looks for goes to GitHub. `checkout_repo`
  has it fetch the default branch of one, or the head of an open PR there, for
  the agent to read. A PR that changes `.claude` is refused, unless it's yours.
  A push review or regeneration that goes on in an earlier review's session gets
  back what that one checked out, if it could still ask for it. `serve` does the
  searching and fetching, and checks each request and result; the agent never
  gets the token. So put
  repositories in one profile only if whoever reads a review of one may read
  the others. A `sanic-review chat` has the tools too while `serve` runs, but
  with `--allow-edits` it can only search. `agent_github = false` turns the
  tools off for a profile. A skill's shell commands could use them as any
  running review or open chat.
- **An agent can read the crates that a public PR depends on.** With
  `dependency_source`, `serve` downloads one that the PR's `Cargo.lock` pins from
  crates.io, checks it against the lockfile's checksum, and unpacks it for the
  agent to read. Nothing in it is built or run. That tells crates.io which crate
  someone at your address looks at, and nothing of you or the PR. PRs in private
  repositories don't have it unless the profile sets
  `dependency_source = "always"`; `"never"` turns it off for all, and so does
  `agent_github = false`. Chats don't have it.
- **Reviews of public PRs don't get your private repositories.** When the
  PR's repository is public, its agent is given, and can ask for, only the
  profile's public ones, unless the profile sets
  `private_reach_from_public = true`. `read_paths` are given either way.
- **An agent can call commands of yours, if you add them.** A `[data_tools.<name>]`
  in the config is a command, such as a log search, that `serve` runs for the
  agents of the profiles that name it, with arguments it has checked and no shell.
  It runs as you, with the environment you started `serve` in but for GitHub
  credentials, and a PR's text can steer what's asked, so give it a credential
  that can only read. What it says shows in Tool outputs as it runs (`t` in the
  TUI), such as the address that a login waits at. What it answers goes to the model and stays in the run's
  transcript, and could end up in a draft. Keep a tool's `env_file` out of what a
  profile's `skills`, `procedure` and `read_paths` name, or the config doesn't load. No review of a PR in a public repository
  gets any. `sanic-review tools add` shows you what a tool will run before it
  adds it; see Data tools in [docs/DESIGN.md](docs/DESIGN.md#configuration).
- **You can see what an agent had.** The Context line on a PR's page lists the
  repositories the shown run was given, asked for and searched and the data tools
  it called, a chat's requests included, and what it was refused or went without. It names private
  repositories that a public PR's agent wasn't told of, so mind who you show the
  page to.
- **The dashboard is localhost-only.** It binds `127.0.0.1`, checks the
  `Host` header, and requires a token generated at startup on every
  state-changing request. When the browser says where a request came from
  (`Origin`, `Sec-Fetch-Site`), it must be the dashboard itself. Approvals must
  be picked on the PR page, never taken from a URL.

The details are in [docs/DESIGN.md](docs/DESIGN.md#security).

## Install

Releases are built by [dist](https://github.com/axodotdev/cargo-dist) when a
version tag is pushed, for macOS and Linux (glibc) on arm64 and x86_64.

Homebrew:

```sh
brew install quodlibetor/tap/sanic-review
```

Installer script, from the latest GitHub release:

```sh
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/quodlibetor/sanic-review/releases/latest/download/sanic-review-installer.sh | sh
```

Or download a tarball from the
[releases page](https://github.com/quodlibetor/sanic-review/releases). The
macOS binaries aren't signed; a tarball downloaded with a browser gets the
quarantine flag, which you can clear with
`xattr -d com.apple.quarantine sanic-review`.

From source:

```sh
cargo install --locked --git https://github.com/quodlibetor/sanic-review sanic-review
```

## Quick start

You need:

- the `claude` CLI (Claude Code) 2.1.267 or later on your `PATH`, logged in;
- a GitHub token: `GITHUB_TOKEN` if it's set, otherwise whatever
  `gh auth token` prints. Team review requests need the `read:org` scope.
- `git`, and your usual git credential helper for private repos.

Then:

```sh
sanic-review serve
```

With no config yet, this opens the config editor first: every key, with
`f` to suggest your teams, orgs, local checkouts, models and skills, and
live counts of the repos and PRs the config watches. It checks the config
as you go, shows the diff, and writes it only once it loads and you say
yes, keeping the file's comments and layout; `serve` then starts with it.
Later, `e` in the TUI opens the same editor, and `sanic-review setup` opens
it without starting `serve`, say when `serve` runs under systemd.

`serve` runs in the foreground: it polls GitHub, runs reviews and serves the
dashboard, logging its URL on startup (Enter in the TUI opens it). Its options:

```
--ui <logs|tui>        log lines, or a terminal UI (the default in a
                       terminal, unless in the background)
--port <PORT>          dashboard port, bound on 127.0.0.1
--config <CONFIG>      defaults to ~/.config/sanic-review/config.toml
--data-dir <DATA_DIR>  defaults to ~/.local/share/sanic-review
--manual-reviews       turn manual reviews on in the config
```

The first poll records what's already there without reacting to it. Standing
review requests do count, so manual reviews start on: they're queued and
held, and nothing runs until you start one (`r` in the TUI, Review now on
the dashboard, or `sanic-review review`). Turning them off starts the held
ones, after saying how many, a few at a time (`runner.max_concurrent`).

Other commands:

```sh
sanic-review review <PR url>     # ask the running serve to review a PR now
sanic-review archive <PR url>    # stop reviewing it automatically (unarchive undoes it)
sanic-review chat <PR url>       # ask the agent about its review; see --help
sanic-review setup               # the config editor, without starting serve
sanic-review labels add <PR> "<group>"  # group PRs (also: list, remove, rename, ungroup)
sanic-review labels import       # bring over pr-roundup's tags as groups of your PRs
sanic-review tools add <file>    # let review agents call a command of yours (also: check, try, list)
sanic-review install-skill       # teach your Claude Code agents to group PRs and to write data tools
```

## A short tour

**The index** has two tabs, "Reviews you owe" and "Your PRs", each in boxes:
one for each group of PRs, and "Ungrouped" for the rest. A gold ring marks each
PR that needs you, and those lead in Ungrouped. A tab says how many don't need
you, then in gold how many do; click that to see only those. "Groups" in the top
bar, on every page, lists every group, finished and ungrouped ones too. Reviews you owe are **Needs you** (drafts to decide on,
comments to answer, a review you haven't looked at, a failed run, or
a PR nobody has approved whose request was cleared by a comment review, yours or a teammate's,
which leads with `Not approved`, or `Needs re-review` once commits are pushed since your own review),
**Held** (waiting for you to start them), **In flight**, **Nothing to do
now** and **Skipped** (by title, or as a draft). Your PRs are **Needs you**, **Ready** and **Waiting on reviewers**.
Each row leads with one status: what you have to do, such as `4 drafts` or
`1 to answer`, or else on your PRs what they wait for, such as
`Needs review`, `Commented`, `Approved` or `Mergeable`, and on others' where the review
is, such as `Held` or `Running`, or whether you've reviewed them as they are
now, such as `Needs re-review` or `You approved`.
Small tags with it say `Conflicts`, `Draft` or `Blocked`. On a PR of yours
that's approved, one says how many comments wait on your answer, such as
`2 to answer`, and on any of your own, what your local copy has that the PR
doesn't: `Unpushed`, `Local differs`, `Local conflict` or `Description differs`
(see [Configuration](#configuration)).

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/your-prs-dark.png">
  <img src="docs/images/your-prs.png" alt="The Your PRs tab. Under Needs you, a PR is tagged Approved, with 2 to answer and Unpushed under it. A group below holds PRs tagged Draft, Mergeable, Merged, Closed, Needs review, CI failing and 1 to answer. Some have smaller tags under those: Conflicts, Local conflict, Local differs and Description differs. Last, under Waiting on reviewers, is a PR tagged Needs review and Unpushed.">
</picture>

The row ends with who has reviewed the PR and how.
A group of PRs (pasted from Slack, or added from a row's `group` menu or `labels add`)
is a box of its own, under a one-line header: its name, a bar of how far its
PRs have got, and how many it has. Click the header to fold
it, or the name for the group's own page. A PR there that sanic-review isn't
polling, such as one in a repo no profile covers, says `Not polled` rather than
what GitHub last said of it.
Only PRs with recent activity are shown; a line over the list says how many
older ones are hidden and lets you widen the window.

**Drafts.** A PR page shows the latest review's summary and comments, each
with the diff lines around it. Click a draft (or press `e`) to edit it; `y`
accepts, `n` rejects, `u` undoes, and `Y` accepts every pending draft at once
(Undo puts them back; nothing is posted). Pick a verdict (`1`, `2`, `3`), then
press Ctrl/Cmd-Enter twice, or click the same button twice: the first accepts
what's left and previews exactly what will be sent, the second posts it and goes
back to your list. Drafts on lines that aren't in the diff go into the
review body instead of being dropped.

![A PR page: the review's Markdown summary with a code block and a private reviewer note, then drafts on their diff lines, one with a suggested change, and one that overlaps an existing review thread, offering to post it separately, react in the thread or reply there. Beside them, Your review lists every draft and whether it's decided, over the verdict and the button that previews the review.](docs/images/drafts.png)

**Regenerate with instructions.** "Agent…" resumes the review's agent session
with your instruction ("drop the nits", "you misread the locking, look
again") and produces a new run with revised drafts. The agent is told to
keep drafts you accepted or edited word for word unless you ask otherwise,
and not to bring back ones you rejected. The original run is left alone. It's
refused once the PR has new commits; start a fresh review then.

**Existing threads.** When a draft lands on lines someone has already
commented on, the draft says so and shows the thread. Instead of posting a
duplicate, you can 👍 a comment in that thread, post the draft as a reply
there, or post it separately anyway.

**Files changed.** `f` switches a PR page to the whole diff the run reviewed,
laid out like GitHub's Files changed tab, with the drafts and existing
threads inline, syntax highlighting, unified or split (`s`), per-file Viewed
boxes, and expandable context read from the local mirror.

![The files view: the file list beside the diff, with the existing thread and the drafts inline under the lines they're on.](docs/images/files.png)

**Profiles** decide how PRs get reviewed. Each profile matches repos (by
org, `owner/name` or local checkout, optionally narrowed by path globs) and
brings its own instruction files, skill directories and model. The most
specific match wins.

**Archive and ignore.** `x` archives a PR: it gets no more automatic reviews
and is hidden unless you ask to see archived PRs. `i` opens an editor that turns a PR's
title into a `skip_titles` glob (say, `build(deps)*`), previews which reviews
it would skip, and adds it to your config.

**The TUI** (`serve --ui tui`) is a summary of reviews you owe, your PRs,
activity and the log, plus a config editor. Its keys:

| Key | Does |
|-----|------|
| `j`/`k`, `g`/`G`, Tab/Shift-Tab | move, jump to first/last, switch pane |
| `w` `p` `a` `l` | jump to a pane |
| Enter | open the selected PR (or the index) in the dashboard |
| `o` | open the selected PR on GitHub |
| `r` | review the selected PR now, after confirming |
| `x` / `X` | archive or unarchive / show archived |
| `i` | ignore PRs by title |
| `m` | turn manual reviews on or off; off asks first when that starts held reviews |
| `c` | chat with the agent that reviewed the selected PR |
| `e` | edit the config: every key, list, repo entry and profile, checked as you go, saved after showing the diff |
| `z` / `Z` | cycle a pane through fit, full screen and collapsed / reset |
| `?` | help |
| `q` | quit `serve`, after listing any running reviews it would cancel |

The dashboard uses the same keys where they make sense in a browser; `?`
lists them.

The dashboard asks before its Review now, cancel, clear stale and
turning-manual-reviews-off actions, which change only its own state. If
those cards get in the way, set `confirm_local_actions = false` under
`[dashboard]`, or switch it on the Settings page, and they act on the
click or key and say afterwards what the card would have. Anything that
posts to GitHub, and a review of a PR with `.claude` changes, always asks.

**The config editor** (`e`, `setup`, or a first `serve`) reads as the config
file, each key commented with what it does, unset ones commented out with
their default, and says under it what the config does: the repos it
watches, the reviews you're asked for, your open PRs.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/config-editor-dark.png">
  <img src="docs/images/config-editor.png" alt="The config editor in a terminal, on a profile's repo entries: each key under a comment saying what it does, unset ones commented out beside the default or setting they fall back to. The selected entry and the one above it each show the repos and PRs they match, and under the file, what the config does: the repos it watches, the reviews it matches and your open PRs, and the days a PR counts for.">
</picture>

| Key | Does |
|-----|------|
| `j`/`k`, `g`/`G` | move a row, jump to first/last |
| Tab, `]` / Shift-Tab, `[` | the next table / the one before |
| Enter | edit a key, flip a bool, open a repo entry, rename a profile |
| `+` / `-` | add or remove a list item, repo entry, glob or profile |
| `K` / `J` | move one up or down, since order decides what wins |
| `f` | suggest teams, orgs and checkouts, models, procedure, skills or instructions |
| `u` | unset a key, back to its default |
| `v` / Ctrl-S | show the diff / save, after showing it |
| Esc, `q` | back out of an entry, or leave, asking about unsaved edits |

While typing, Enter sets, a blank unsets and Esc cancels. What the field
could hold drops down under it as you type (paths, models, your teams,
orgs and repos, a profile's procedure, skills and instructions, a key's
few values):
↑/↓ choose, Tab takes the chosen one or else the first, Enter takes the
chosen one, and Esc closes the list. Fields take readline's emacs keys
(Ctrl-A/E/B/F/K/U/W, Alt-B/F, the arrows, Home/End), or vi's with
`keys = "vi"` under `[tui]`: typing starts in insert mode, Esc goes to
normal mode, and Esc there drops a half-typed command (`d`, `f`, a
count…) or else cancels. Unset, it's vi if `~/.inputrc` sets
`editing-mode vi`, or else if `$VISUAL` or `$EDITOR` is a vi.

For how any of this actually works, see [docs/DESIGN.md](docs/DESIGN.md).

## Configuration

`~/.config/sanic-review/config.toml`. The config editor writes it, and hand
edits are fine too: `serve` reloads it when it changes and keeps comments and layout
when it edits it. A minimal one:

```toml
[runner]
manual_reviews = false            # run queued reviews by themselves; on unless set
# auto_review_authors = ["alice", "your-org/backend"]  # their PRs are reviewed unasked, never held
# other_authors = "list"          # don't queue the rest, only list them; "hold" unless set

[review_requests]
skip_titles = ["build(deps)*"]    # never auto-review these
authors = ["!dependabot"]         # whose PRs you owe a review: all but these
#                                 # (unset or empty: everyone's; ["!*"]: nobody's)
# preferred_authors = ["alice", "your-org/backend"]  # in gold on the dashboard

# When several `repos` entries match a PR, the most specific wins:
# path-scoped, then repo, then org. Between equally specific ones, the
# first in the file wins, so order matters; the config editor's K/J
# moves profiles and their entries.
[profile.default]
instructions = ["~/.config/sanic-review/instructions/general.md"]
procedure = []                    # SKILL.md dirs the agent follows to review
skills = []                       # directories of SKILL.md skills
model = "auto"                    # your claude default; or name a model
# manual_reviews = true           # overrides [runner]'s, for this profile's PRs
# auto_review_authors = ["bob"]   # added to [runner]'s: reviewed unasked in this profile's repos
# other_authors = "hold"          # overrides [runner]'s, for this profile's PRs
repos = [
  { github = "your-org" },
  { repo = "~/src/your-repo", paths = ["/backend/**"] },
]
```

Your own PRs say when your local copy isn't what's pushed, for checkouts that
`repos` name by path. That works by itself with a git branch per PR. With
another tool, name a command that prints
[this JSON](docs/local-state.md), such as jj-spr's:

```toml
[local]
command = ["jj-spr", "list", "--local", "--format", "json"]

[local.checkouts]                 # a checkout that uses something else
"~/src/your-repo" = "git"         # or "off"
```

Instruction files are appended to the agent's system prompt, so that's where
your house style and pet peeves go. A `procedure` skill's `SKILL.md` is
appended too, as the steps the agent follows, where `skills` are only
there to read. Every option, and how matching and
precedence work, is in [docs/DESIGN.md](docs/DESIGN.md#configuration).

## Development

```sh
mise run check
```

That's the gate: fmt, clippy with `-D warnings`, cargo-deny, the dist
workflow check, and the tests. CI runs the same thing. Tests never touch the
network or spend tokens; GitHub, `claude` and the clock sit behind fakes.

- Read [docs/DESIGN.md](docs/DESIGN.md) before changing behaviour, and
  update it when behaviour changes.
- `mise run screenshots` regenerates the screenshots above from invented
  data. It needs Chrome, and on Linux it downloads a pinned emoji font once.
- [CLAUDE.md](CLAUDE.md) has the conventions (dependencies, errors, logging).
- Nothing may post to GitHub or push except through an explicit user action.
  Don't add code paths that weaken that.

### Releasing

```sh
mise run release            # bump the patch version
mise run release 0.2.0      # or release a version you pick
mise run release --push     # and push main and the tag
```

It commits the version on `main` as `chore: release vX.Y.Z`, runs the gate
on that commit, tags it, and moves `main` to it. Pushing the tag is what
publishes, so without `--push` it stops and prints the push commands. Start
from an empty working copy on a `main` that matches `origin`'s (`jj git
fetch`, `jj new main`). If the gate fails it prints the `jj abandon` that
discards the release change. Details are in
[docs/DESIGN.md](docs/DESIGN.md#releases).

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT), at your option.
