# sanic-review design

Human-guided LLM review of GitHub PRs. A foreground Rust process watches
GitHub as the current user. When something needs attention, it runs a Claude
agent in a read-only checkout and stores the drafted responses locally. A
localhost web dashboard lets you edit, accept or reject each draft before
anything is posted.

**Invariant:** nothing is posted or pushed without an explicit user action,
either a click in the dashboard or a command the user runs. This is permanent,
not a v1 limitation. The agent never has write credentials.

## Process model

One binary, `sanic-review`, running on a tokio runtime:

```
sanic-review serve [--ui logs|tui] [--port N] [--config PATH] [--data-dir PATH] [--manual-reviews] [--open]
```

It runs these tasks in one process:

| Task      | Job |
|-----------|-----|
| poller    | Reads the GitHub notifications API and syncs by GraphQL search, and writes `events` |
| scheduler | Turns events into triggers, debounces them, and queues `runs` |
| runner    | Prepares a checkout, invokes `claude -p`, parses structured output into `drafts` |
| web       | axum + server-rendered HTML + htmx. Serves the dashboard and handles edits and submits |
| terminal  | `logs`: tracing output. `tui`: ratatui summary of items you haven't looked at |

Running it as a daemon means wrapping `serve` in a systemd user unit. There is
no separate daemon mode. With `KillMode=mixed`, stopping the unit tells only
`serve`, which stops its agents itself. By default systemd signals those at the
same time, so a review could end as failed before `serve` cancels it.

Without `--ui`, `serve` runs the TUI when stdout is a terminal it has the
foreground of, and logs otherwise, so the same command suits a shell, a
unit and `serve &` in a shell with job control, where the TUI's raw mode
would get it stopped. (A script without job control leaves its
background jobs in the foreground group, so they still get the TUI.)
`--ui` picks either explicitly, except that `--ui tui` without a
terminal, or in the background, fails, suggesting `--ui logs`, rather
than drawing into a pipe or stopping.

**Manual reviews** (`runner.manual_reviews`, on unless the config turns it
off) watch, detect triggers and queue reviews, but hold them: nothing runs
until you start it, so turning `serve` on doesn't review every outstanding
request at once, and you can look before spending anything. You start one
review at a time, with `r` in the TUI, Review now on the dashboard or
`sanic-review review <PR url>`, and just that one runs, now. Held reviews
stay queued in the store. While it's on, the log and the TUI's Activity pane
say "review held" where they'd otherwise say "review queued", and the TUI's
help and the dashboard's top bar's popover say "manual reviews".
Held reviews aren't counted as queued anywhere they're counted (see Top
bar).

A profile's `manual_reviews` overrides `runner.manual_reviews` for its
PRs, either way, as its `model` overrides `runner.model`; profiles
without one follow the runner's, as does a run whose profile the config
no longer has. A profile's that isn't a bool is an error, as the
runner's is. Whether a queued review is held goes by the profile it was
queued under, not the PR's profile now, which a config change can have
moved, and then by the PR's author: the worker, the PR's status ("held"
or "queued"), why it may be started by hand, and what `r`, Review now
and `sanic-review review` start all go by them, so they agree.

`runner.auto_review_authors` lists people whose PRs manual reviews never
hold: logins, and teams as `org/slug`. A profile's own list adds to the
runner's for its PRs. It has a second effect: their PRs are found and
reviewed whether or not you're asked (see Listed authors below). Entries are names, not patterns: letters, digits,
`-`, `_` and `.`, with at least one letter or digit to a part. A glob, a
`!`, an empty entry, a `..` (which would widen a team's lookup to its
whole org) or an app written with `[bot]` (GitHub gives PR authors
without it) is refused when the config loads, since a `*` would quietly
turn manual reviews off and each review spends tokens. Logins match
ignoring case. A team counts its members as GitHub lists them, child
teams' included, fetched with the extras (see Syncs) while any list (the
runner's or a profile's) names a team (`read:org`), whether or not anything is
held, since finding the PRs needs them too; they're forgotten once no list
names a team. Until a team's members are first fetched, it lets nobody
through; a team that's gone or that the token can't see lets nobody
through, and is warned about once; a lookup that fails otherwise keeps
the last known members, so someone just removed from a team is still let
through until a lookup succeeds. Skips still apply first, and the list
only lifts manual reviews' hold: a `.claude` hold still holds a listed
author's PR. The list is decided live: when it, or a team's members,
changes, held reviews it now lets through start, and queued ones it no
longer does are held again unless already running. The log says "review
not held" for a run it let through, and the dashboard's Settings page
lists the entries, with each team's member count or "members unknown".

`review_requests.preferred_authors` lists authors the dashboard shows in
gold and puts first in its Author filter (see the index's filter). It has
no profile key. Its entries are written, checked and matched as
`auto_review_authors`' are, by the same code (`AuthorList`), and its teams'
members are looked up the same way.
They're kept apart from the ones that let authors through, and fetched
after those, once the sync due with them has searched (see Extras under
GitHub ingestion), so neither a preferred team's members nor a failed lookup
of them can release a review or keep one held. As last fetched they're kept in
`poll_state`, so after a restart they show from the first page; the ones that
let authors through never are, since someone may have left a team meanwhile. A
team never fetched, or gone, makes nobody preferred, and a failed lookup
leaves the members as they were. The Settings page lists the entries as it does
`auto_review_authors`'. It's for display alone: it never changes what's listed, queued,
held, started or skipped, and the TUI's lists don't show it.

`runner.other_authors` (`"hold"`, the default, or `"list"`; a profile's own
overrides it for its PRs, as `manual_reviews` does) says what manual reviews
do with a review request from an author `auto_review_authors` doesn't let
through. `"hold"` queues and holds it, as above. `"list"` queues nothing:
the PR is **list-only**, shown under reviews you owe as not queued, and
Review now, `r` or `sanic-review review` starts a review of it. It refines a
hold, so it has no effect where manual reviews are off for the profile:
nothing is held there, so every review runs. A review is list-only when
manual reviews hold its profile, the profile's `other_authors` is `"list"`,
`auto_review_authors` (the runner's and the profile's) doesn't let its author
through, and you haven't started a review of the PR by hand. The third
needs a known answer: every team those lists name must have members
recorded. Until a team's members are first fetched, a request is queued and
held as under `"hold"` rather than dropped, since the author may be on it,
so a restart can't lose a team member's request. A team that's gone or that
the token can't see is recorded with no members, which is known and lets
nobody through; a lookup that fails otherwise, with no last known members,
leaves the answer unknown. A review you started by hand (any status, any
head) makes the PR an ordinary one from then on: later review triggers on it
(a push, ready for review, a new request) are queued and held, as under
`"hold"`, never run automatically. A hand start is consent to spend tokens
on one review, not standing consent, and the held run puts the PR under
Held, so you see that one you engaged with has moved. Reviews made only
on GitHub don't count as started by hand. A member of an open label (see
Recent PRs only) is never list-only either: adding a PR to a group is
consent to queue its review, not to run it, so manual reviews still hold
the queued run. Ungrouping the group takes that back. `reply` and `respond` runs aren't
reviews, and are unaffected. Where the rule sits among the skips is under
Triggers.

The setting is decided live, by the `hold` task as it is for the hold
itself. When a change makes a PR list-only that wasn't (`other_authors`
switched to `"list"`, an author dropped from `auto_review_authors`, or a
team's members becoming known and excluding the author), every queued,
not started, automatic review of it is superseded, judged by the profile and
author the run was queued under, not the PR's now. Hand-started runs, held
reviews of PRs you've started a review of by hand, and running reviews are
left alone. Each is logged on the PR ("queued review superseded: <author>
isn't in auto_review_authors (other_authors = "list")"), then one line with the
count ("dropped N held reviews: other_authors = "list""). `serve`'s startup
does the same in `resume_queued`, so a config edited while it was down
applies; a team's members aren't known yet then, so a run that depends on a
team stays held until the first fetch, which is itself such a change.
Switching back to `"hold"`, or turning manual reviews off, queues nothing at
that moment: a dropped run of a PR you still owe is queued again at the PR's
next refresh (see Dropped reviews under Triggers), held, or running if
manual reviews are off, and a list-only PR that never had a run waits for
its next review trigger, or the first refresh after the next `serve`
restart. Review now starts one at any time. Releasing held reviews on a switch
is unchanged: it starts only runs that exist and are held.

With `runner.manual_reviews` off and
some profiles holding theirs, the TUI's help and the top bar's popover say
"manual reviews: <profiles>", naming them in file order.

It's a setting like any other: `m` in the TUI and the dashboard's Settings
page write it to the config file, and `serve` follows it through the
config reload, so the file is the one place it lives. Both read the
file through the config loader, with the checks a reload makes, and
switch only a file that loads: while it doesn't, `serve` stays on the
config it last loaded, which is what the TUI and the dashboard
show, so they refuse and say why rather than act on a file `serve`
isn't following. A `runner.manual_reviews` that isn't a bool is such an
error, not "unset". `serve
--manual-reviews` writes it on at startup when the config turns it off;
otherwise it leaves the file alone, so a config `serve` can't write still
starts. `m`, the Settings page and `--manual-reviews` switch only
`runner.manual_reviews`; a profile's own is edited in the config editor.
Turning it off starts every held review of the profiles that follow it,
the worker running `runner.max_concurrent` at a time; the TUI and the
dashboard first say how many will start, leaving out those a profile's
own still holds, and wait for a yes, while a hand edit of the file that
turns it off releases them on reload without asking. Any reload that
stops holding a profile's reviews, a profile's own turned off included,
starts that profile's held reviews the same way. Turning it on asks
nothing: running reviews carry on, and queued ones are held from then on,
including those already waiting for a free slot.

**The `.claude` hold** keeps a PR's reviews from ever starting by
themselves once any head of it that sanic-review has checked reached a
`.claude` directory, or while its base branch brings one that you haven't
trusted. With Skill or Agent in a review's tools, such a
PR's own skills and agents would load into the agent and could run
shell commands as you (see Tools under Runner); the hold is how
sanic-review keeps that from happening unattended. It's only for
reviews of other people's PRs: your own are never checked or held.
- **What reaches `.claude`.** A path any of the PR's commits touches,
  from the merge base of its base and head to the head, with a
  `.claude` component, at any depth and in any case, since a
  case-insensitive filesystem checks `.Claude` out as `.claude`
  (`.claude/skills/x/SKILL.md`, `sub/.claude/agents/y.md`, not
  `foo.claude/x`). Every commit counts, not just the PR's net diff, so a
  file added and removed again still does, as do both sides of a rename.
  A merge counts only for what it changes beyond its parents, so merging
  the base in brings none of the base's paths. And a path the commits
  touch under where a symlink with a `.claude` component in the head's
  tree leads, the `.claude` directory itself being a link included,
  following links to links and matching paths in any case; one that
  leads outside the repository can't be changed by the PR and doesn't
  count.
  If the head has no commit in common with what it's compared with, its
  commits can't be told from others', so it's each path that a checkout of
  the head has and the other side lacks or has otherwise.
- **What's beneath the PR.** The branch a PR is to be merged into can bring
  `.claude` too: another open PR's branch, say, which nobody has looked at. So
  the head is compared with the default branch as well, as it is at the check
  (`git ls-remote`), whatever the base is. What reaches `.claude` beyond that and
  isn't in the PR's own changes holds its reviews, and every warning says which
  branch it comes from (`Extras::claude_beneath`). sanic-review doesn't guess
  from a branch's name or PRs whether anyone has looked at what's on it.
  - **`trusted_bases`**, a profile's list of exact branch names, empty by
    default, is how you say that you trust one, `develop` say. For a PR to be
    merged into it, only what's beyond that branch too, as GitHub has it at the
    check, holds then. So a PR stacked on another one onto `develop` is still
    held for the lower one's changes: its base isn't `develop`.
  - Trusting a branch means that whatever is under `.claude` on it, whoever
    pushed it and when, can load into reviews of PRs onto it and run commands as
    you, with nothing held or asked. Name only branches whose pushes you'd let
    run on your machine.
  - A name counts in every repository whose PRs the profile's reviews are of or
    its agents ask for, and always as the PR's own repository has it: a fork's
    branch of that name is never asked about. The default branch is always
    trusted, and needs no entry.
  - If the default branch can't be had, or the trusted one is gone or can't be,
    the check of what's beneath fails, which holds the PR, and the PR's own
    changes are recorded and named all the same.

  This holds more than it needs to:
  - PRs onto a long-lived branch with `.claude` changes that the default branch
    doesn't have, until you trust it.
  - A PR whose lower one was merged as other commits (squashed or rebased),
    until its own are rebased. Onto the default branch those count as its own,
    and stick.

  It takes what the default branch's history has as looked at, not only what's
  on its tip: a PR started from a commit that a merge brought there and a later
  one undid isn't held for it.
- **Checking a head.** A head is checked on its base, by their SHAs, so
  a new head, a retarget or a base that moved is checked again. The
  check is lazy: it runs when a review of that head is queued, queued
  again when `serve` starts, or sent back to be checked (below), so PRs that
  only involve you cost nothing.
  A checker task takes one at a time, fetches the head, its base and the
  default branch into the repository's mirror, as a review would, and reads what the commits
  touch (`git log`) and the head's symlinks (`git ls-tree`) there, not
  from GitHub's API. When a check is done, it hands the PR's queued
  review back to be held or started. A head is also checked when a PR
  is added by URL (see Review now under Dashboard), before its card
  shows, with the dashboard's request waiting a bounded time for it;
  past that the check carries on and the card says it waits. Such a PR
  may have no queued review to ask (one turned away by a skip or
  list-only), so its card reports the check of its current head, and a
  missing check is a wait, never a pass.
- **Until its head is checked**, a review is held, on any trigger, and
  starting it by hand is refused, since nothing could have warned you
  yet; the refusal asks for the check. If the fetch or `git` fails, the
  check is marked failed, with why, and the review stays held under a
  warning that says so; a hand start runs it. The check is tried again
  when a review of that head is next queued, or `serve` next starts. A check
  from a version that didn't look beneath the PR counts as not made.
- **Sticky.** What a head's own changes show is recorded with the head that
  first showed it, for good: a later push that reverts the change leaves the
  hold. What's beneath a PR isn't its author's to revert, so it holds only the
  head on the base it was found beneath (`claude_beneath`), and each check
  replaces what the last one found there. `serve` also checks a queued review
  held for that again when it next starts, since the default branch may have it
  by then. A PR is known by the name its repository had when it was found, so
  checking a head takes over what held the same PR by an older name: GitHub is
  asked what each repository with a held PR of that number is called now, and
  with no answer the check fails. A record also names the PR whose changes it's in, the held PR
  itself for now, so a paired PR in another repository can hold it too
  once pairing exists.
- **Checked again.** A queued review goes by its PR's base, not the one it was
  queued with. When a refresh finds another under the same head, as when the
  lower PR merges and GitHub retargets this one, the review takes it in the same
  transaction (`hold::follow_base`) and needs a new check before it starts. The
  same goes when `trusted_bases` changes for its PR's base: that counts from the
  next check, and once `serve` reloads the config, or starts with it, it sends
  the queued reviews of PRs onto that branch to be checked again
  (`Store::trust_bases`). A check that was under way then starts over, and one
  made for a branch you trusted doesn't count once the PR goes elsewhere.
  - Only a check that could come to something else goes: every one, once you trust
    a branch no longer, but only those that failed or found something beneath the
    PR once you do. What they found beneath goes too then, and so does the warning on a PR
    with no review queued: nothing checks its head until one is, and that's before
    it starts. Such a check stays on record as made by another trust, so that
    nothing says the commit never was checked.
  - The review keeps its place in the queue and its effort. One you started
    keeps that too: it waits for the check, then starts first, past manual
    reviews, unless the check fails or finds something under `.claude` that you
    weren't shown when you started it. A restart of `serve` ends that: the review
    is held for what's found like any other, until you start it again. One that
    Review all left started keeps its go-ahead over a restart, since that never
    starts anything there's something to warn of.
  - `serve` picks these up (`runs.recheck`) as it does `sanic-review review`'s
    requests. A review the worker has taken, but whose agent hasn't begun, goes
    back to the queue for it (`Worker::sent_back`), and its checkouts go. One
    whose agent runs carries on.
- **Effect.** A held PR's reviews are queued as usual and held as manual
  reviews hold theirs, on any trigger, whatever `manual_reviews` says:
  the worker never takes them from the queue, turning manual reviews off
  doesn't start them, and they don't count among the reviews it would
  start. Starting one by hand (`r`, Review now, `sanic-review review`)
  runs it, past what its warning showed you.
- **What you were shown.** Every start by hand carries what the warning had:
  the paths, and whether the check had failed (`hold::Shown`). The Review now
  card posts it, the TUI takes it from what its card is drawn from, and
  `sanic-review review` from the warning it prints. That command prints and asks
  before it writes its request, and so does `sanic-review chat`, or the TUI's `c`,
  before it starts one. Without a terminal to ask in, both refuse, unless
  `--past-hold` says yes beforehand. `serve` compares it with
  the hold as it is (`Store::start_past`), and only if there's nothing more
  records the start and what was shown (`runs.started_past`) and sends the run
  to the worker. So a card drawn before a check finished starts nothing that it
  didn't warn of: the dashboard says to open it again, and the log says why.
  Asking alone isn't a start: Review all left and a moved run's replacement show
  no warning, so they start only what has nothing to warn of. The worker compares
  again as it takes the run, and last once all that the agent reads is there, with
  nothing to wait for between that and the agent's start (`may_begin`). If there's
  more by then, the run goes back to be checked. If its PR has a newer head by
  then, it's superseded instead, and replaced as a run is that the gate finds
  moved: nothing would ever drop it from the queue otherwise. The status line counts a run you started as queued, unless
  it's held for something you weren't shown.
- **What a PR names it by.** Its paths and branch names may hold anything, such as
  escape sequences that would have a terminal wipe the warning. Each control,
  text-direction, invisible and blank character but the ordinary space shows as
  `�` wherever a finding does, and wherever the dashboard names a PR's branches,
  files or the place of a draft or thread (`label::visible_text`). That includes
  the hidden parts of an emoji. What's stored and compared is what git has, and so
  is the path of an inline comment that's posted. A PR's title, wherever it's shown or copied, loses its control,
  text-direction and zero-width characters, but keeps the joiners within an emoji
  (`label::clean_title`); only the pattern that Ignore by title starts from is the
  title as it is, since that has to match it. Text to read, such as a comment, may
  have what ordinary text does: an emoji's hidden parts, and those that some
  scripts are spelled with (`label::hides_text`).
- **Revisions and chats** start on a commit that was reviewed, which nothing
  checks again, so what's compared is what's on record of that commit
  (`Shown::of_run`), and that includes that it was never checked by the branches
  you trust now. The Agent… card and each draft's note post what they warned of,
  and `serve` refuses a revision there's more to say of. One that waits when more
  is found fails, saying so, since only you can ask for it again.
  `sanic-review chat` compares again once its checkouts are ready, and after each
  answer, and asks again until there's nothing more. Ctrl-C at the question is a
  no, after which it cleans up.
- **Every way to start** is crossed with everything that can change meanwhile in
  `crates/cli/src/serve/starts.rs`. A new way to start an agent, or a new thing to
  hold one for, gets its row there.
- **Review all left.** A run that Review all left started
  (`runs.start_after_check`, set by that card's post and for a review you
  started that has to be checked again; intake never sets it) is released past manual reviews once its head's check is done
  and the PR has no findings: `serve`'s hold task starts it, as a hand
  start, when the checker hands it back, and again at startup for a check
  that finished while `serve` was down. Findings and a failed check
  release nothing: it's held like any other run and starts only from its
  own Review now card. `held_why` is unchanged for every other run.
- **Warning.** On the dashboard, the PR's index row, its page, its Review
  now card, its Agent… card, its drafts' notes to the agent and its chat section
  each show a red box that
  lists what reaches `.claude` (each path, or the link it's under, and the
  branch it comes from if it isn't the PR's own change), the
  head that first showed each, a failed check and why it all matters. For
  another branch's it names `trusted_bases` and says what trusting it means.
  A long list scrolls under the headline and why, takes the focus to
  scroll by keyboard, and shades each side there's more to scroll to.
  On the index row it's folded when the row's lead is the hold's chip
  (`Touches .claude` or `.claude unchecked`): the chip is a
  button that opens and folds it, the refresh keeps it as you left it,
  and folded it isn't an alert. From the keyboard, `d` focuses the
  row's lead and Enter then opens or folds the warning, as a click on
  the chip does. Moving the selection takes the focus off the lead, or a
  chip a click left it on, so Enter opens the selected row. Under any
  other lead nothing else would open it, so it shows open, as it does
  without the script. The page and
  the cards that start an agent always show it open, so a held review
  never starts without it in front of you.
  The Review now card says the review is held for its `.claude` changes.
  The TUI adds a red line under the PR's row. Its `r` card says all that `y`
  starts the review past: the PR's own changes, its base branch's and a failed
  check, with as many of the first paths as the terminal has room for and how
  many more the PR's page lists. If even the count doesn't fit, `y` starts
  nothing.
  `sanic-review chat` prints the warning and asks before it
  starts, or only prints it with `--print-command`, which starts nothing. A chat,
  and the Agent… card, start on the commit the run reviewed, so
  their warning goes by that commit (`run_claude_hold`), and says so if it was
  never checked, as one reviewed before there was a check, or only before the
  branches you trust changed. While a queued
  review only waits for its head's check, they say so quietly instead.
  A PR with no review queued says nothing of a check that hasn't run,
  since nothing checks its head and nothing waits for it, but warns of one that
  failed, so that starting a review again shows it first; one added by
  URL or pinned by a label reports its current head's check, so a failed
  check warns and an unchecked head still keeps its Review now card from
  starting without asking.

`sanic-review chat <PR url | run id> [--allow-edits] [--print-command]`
resumes the agent session of a PR's latest run that has one (or of that
run), so you can ask the reviewer about its review. Claude Code keys
sessions by directory, so the run's worktree is checked out again at its
original path, `worktrees/<run id>` in the data dir, at the run's head, and
`claude --resume` runs there in the foreground. Its own system prompt takes
the place of the review's (`--system-prompt-snapshot off`, without which
Claude Code goes on with the one the session began with, as regenerations and
push reviews pass too). It says it's a chat with the reviewer,
who can answer now, that it still mustn't post, run `gh` or reach the
network, and that drafts change only on the dashboard. It keeps the review's
limits: `--restricted` and `--strict-mcp-config` (the PR's own
`.claude/settings.json` and `.mcp.json` don't load), the profile's tools,
the run's `--add-dir`s and `sanic` plugin, and no GitHub token. Its agent can
ask `serve` for repositories and code searches, as a review's can (see Tools in
chats under Runner).
`--allow-edits` gives the file-reading tools plus Edit and Write,
whatever the profile's tools, so no skill or subagent runs beside edits,
and drops the `--add-dir`s and plugin, so only the worktree can change. It
leaves the agent code searches, but no checkouts. The
worktree is removed when the chat ends, however it ends, Ctrl-C while it gets
ready, SIGTERM and SIGHUP included; it's refused while that path is someone's (a running review or
another chat; see Runner). `--print-command`
prints the `cd <worktree> && …` line instead and leaves the worktree for it
until `sanic-review chat --cleanup <run id>`, which refuses while that chat is
still open or a run has the path. Each step says what it's doing on stderr, one line apiece: waiting for the mirror, only when a
review or another chat has it; fetching, only when the mirror lacks the
run's head or base; checking out; starting `claude`; and removing the
worktree afterwards. Only the chat prints them; `serve`'s checkouts don't.
`sanic_runner::chat::ChatCommand` builds the command, and its
`shell_line()` the line to copy, for the CLI, the TUI and the dashboard.

`sanic-review review <PR url>` asks the running `serve` to review a PR now:
its held review, or else a review of its current head, subject to the
usual idempotency. `--effort <level>` runs it at that effort rather than
its profile's (see Effort under Runner). It writes a row to a
`start_requests` table in the shared SQLite database, which `serve`
checks every couple of seconds and
empties as it goes. There's no network listener. A request made while
`serve` isn't running is handled when it next starts. The review it starts
is full, unless the PR's latest run succeeded on an older head: then it's
queued as a push from that head, so it resumes that review's session when
it can, as a push's review does (see Triggers). `r` in the TUI and Review
now on the dashboard start the same.

`sanic-review labels` (also `groups`) lists and changes groups (see Group
kinds under GitHub ingestion) from the command line, for you and for
agents, as pr-roundup's `tags` does: `list` (`--closed` for the closed
ones), `add <PR> <group>`, `remove <PR> [<group>]`, `rename <old> <new>`,
`ungroup <group>`, and `import`. A PR is a URL or `owner/repo#123`. `remove` without
a group takes the PR out of the one open group it's in; with one, it fails
if the PR isn't in it. `list` says `not polled` of an open PR nothing polls,
by the recency window `serve` last had, in place of the state last polled,
unless it's someone else's that you archived.
A PR is in one group at most, so `add` of a PR in another group moves it
(see One group per PR). Renaming an open group to the name of another
open group of the same kind merges the two (`Store::merge_label`): the
members join it after its own. A past group (finished or ungrouped) can
take any name, open or not, and merges with nothing. There's no reopening
from the command line: a past group is history. Everything but adding
someone else's PR writes the store directly, as `archive` does, so it
works without `serve`, which needs only to have run once to record your
login; a running `serve` notices the commit by its change token, and its
open pages reread (see Live refresh). `add` of your own PR creates or reuses a
group of your PRs and adds it with the rest of its GitHub stack the store
tracks that's yours and open, as pr-roundup's `set` does (a stack member
in a group other than the one the PR is in stays there; see One group per
PR), in one transaction (`Store::add_mine`, which the index's "group" on Your PRs
calls too).

`add` of anyone else's PR, or of one the store doesn't track, asks the
running `serve`, since adding it is consent to queue its review and only
intake decides that: it reads the PR from GitHub, applies the group cap,
queues the review through the scheduler, and holds it under manual reviews
and the `.claude` hold. The command writes a row to `group_requests`, as
`review` writes `start_requests`, and waits. `serve` checks the table as
often as `start_requests`, marks each row taken (in the same transaction
that reads it), and hands it to `Control::intake` as the index's "group"
does: the kind check against an existing group of that name, the PR's
tracked stack of its own kind (less members in other groups), one batch
under that one name. Which stack a PR the store doesn't track is in shows
only once intake has read it. Intake then brings the members the store
answers for, the polled ones, by the same rule and in the same batch, so
the reviews are queued bottom first as for a tracked PR. A member outside
the recency window has to be read from GitHub first, which the PR doesn't
wait for: those go in a second batch, their reviews queued after the
others. That one is for the group by its id, so it follows a rename; if
the group is no longer open, or the batch fails, the PR stays as it is and
the answer says why those weren't added. It writes back whether the PR joined the group and what came of it in the index
note's words, which the command prints, failing if it wasn't added. A row
`serve` hasn't taken within a few seconds is withdrawn by the command,
which fails saying `serve` isn't running, so nothing it asked for happens
later by surprise; `serve` takes no row older than that wait
(`GROUP_REQUEST_TAKE`), so a request left by a command killed while
waiting is never acted on, and clears such rows once they're twice as
old. One `serve` took and hasn't answered within intake's own limit, for
each of the two batches, fails saying so; `serve` carries out the rows it takes side by side, so
one waits on no other's GitHub reads.

A PR the store doesn't track may be yours, just opened, and an agent that
groups it as it opens it shouldn't need `serve` for that. So when `serve`
doesn't take the request for one, the command reads the PR from GitHub
itself, with the token and the config `serve` would use. If it's yours and
a profile covers it, the command records it as a poll would and adds it as
it adds a tracked one; recording a PR of yours raises no trigger, so no
review is queued. Recording it and adding it are one transaction
(`Store::record_and_add_mine`), which looks again whether the store tracks
the PR and which kind of group has the name, as a `serve` may have started
while GitHub was read: what `serve` recorded stays. Someone else's fails as
one the store tracks does. One
that isn't added, whatever the reason, leaves nothing written.

`group_requests` is a table rather than a request to the dashboard, which
keeps to the rule above that there's no network listener but the
dashboard, which takes only the browser's requests behind its CSRF check,
and it needs neither the port nor a token.

`labels import [<path>]` brings over the tags of pr-roundup, which groups of
your PRs replace, from its `tags.db` (in its own data directory unless a
path is given). It opens a private temporary copy of that database and the
write-ahead log and journal beside it, since opening one can write files
beside it even to read; pr-roundup's directory is only read. Each tag's PRs join the open group of
your PRs of that name, or a new one. That database doesn't record who
opened a PR, so the command reads each from GitHub, as `add` does without
`serve`, and only one that's yours and that a profile covers joins, merged
and closed ones with how they ended. Each joins without its stack, whose
members have tags of their own, in one transaction (`Store::import_mine`)
that looks at the PR's group and the kind of the named one as it writes,
since `serve` may be running. A PR already in a group stays there, so
running it again adds only what's missing. The rest are listed with why:
someone else's, uncovered, not shown to your token, a tag that's no valid
name, or one that names a group of reviews.

`sanic-review install-skill` writes two skills checked in under
`.claude/skills/` to `~/.claude/skills/`, or under `$CLAUDE_CONFIG_DIR` when
that's set. `sanic-review` teaches Claude Code agents to group the PRs they open
with `labels add` (adapted from pr-roundup's), and `sanic-review-tools` to write a
data tool (see Data tools under Configuration). A copy there that differs is only
replaced with `--force`. They're your own agents' skills: see Tools for why a
review run never loads them.

`serve` watches its config file, and when it's a symlink, say into a
dotfiles repo, the file it points to as well. Edits from the config
editor (`setup` or the TUI's `e`), the TUI and the dashboard replace that
file, so the link stays a link. A valid
edit applies between poll cycles and
starts a sync and the extras right away. An invalid one is logged and the previous
config stays in force. `github.api_url` is only read at startup.
Profiles (their checkouts and `read_paths` included), `[runner]` and
`github.git_url` apply to runs that start after the reload. Lowering
`runner.max_concurrent` takes effect as running runs finish. Manual
reviews, the runner's and the profiles' own, apply at once, as above.

The poller has its own SQLite connection; the scheduler and runner share a
second one, so polling never waits on them. The dashboard has its own, and
one more that never writes, for its change token (see Change token under
Storage). `sanic-review chat` and other commands write from processes of their
own. A transaction that writes takes the database's write lock as it begins, so it
waits for another's to end rather than fail partway; one that only reads never
waits.

The web server binds to `127.0.0.1` only. Remote access goes through SSH or
port forwarding.

`--open` opens the dashboard's index in your default browser once it's
bound, with the opener the TUI's `Enter` uses. Bound means listening, so a browser that
connects before the server accepts waits rather than being refused. A
browser that fails to start, say on a headless machine, is logged as a
warning with the URL, and `serve` carries on.

### Listed authors

A PR by someone `auto_review_authors` lets through (the runner's list plus
the matched profile's own, logins and team members) is found and reviewed
even when nobody requested your review and you aren't otherwise involved,
in repos a profile matches. The first review is queued when it's open and
ready (not a draft), you haven't reviewed it, and it isn't yours; the
trigger is `author listed` (see Triggers). A listed author's draft that goes
ready is reviewed then. After that, pushes re-review it as they do a
requested PR, "approval stands" skip included. The skips (`skip_titles`,
`review_requests.authors` and a profile's `authors`, `skip_drafts`, an
archived PR, a head someone already reviewed) and the `.claude` hold apply
unchanged, and manual reviews still hold what they hold: a listed author
only lifts the hold, so with manual reviews off the review starts by itself.
`github.ignore_authors`, you, and authors `review_requests.authors`
excludes are never discovered.

Such a PR counts as asked to review: it's listed under reviews you owe
(whatever the window, within it as for a request), and a queued review of it
isn't dropped as "review request withdrawn". Hidden counts stay requests
only, since they can't tell who wrote a PR.

The list is judged live, as the hold is. When the extras run (which a
config reload makes due, and which refresh the teams' members), a tracked
PR, open or not, marked as by a listed author whose author the lists now definitely
don't let through, because a login was removed or a team's members no
longer include them, is unmarked, and its queued, not started, automatic
reviews are superseded unless something else asks for it: a request to you,
one a teammate's review cleared, a URL pin or an open label. Each is logged
on the PR ("queued review superseded: auto_review_authors no longer lets
<author> through for the profile the PR was last polled under"), then one line with the count. Running reviews finish, and a review you started by hand
stays. A team whose members aren't known (never fetched, or its lookup
failed with no last known members) is no answer, so it drops nothing. While
there's no answer a sync keeps the PR open and refreshes it (see GitHub
ingestion). An author is judged under the profile the PR was last polled
under. Renaming a profile whose own list has the author, or moving a repo to
another profile when the old one no longer lists them, drops these reviews,
and each PR's next refresh queues them again if its new profile lists the
author. A PR
that becomes listed isn't marked by the extras: its next refresh, which the
next sync's search brings, marks it and raises `author listed`. At `serve`
startup the stored marks persist, so queued reviews resume, but for those of
a login removed while it was down, which are dropped first
(`resume_queued`); a team member's are once the members arrive.

A large team added to the list queues reviews of all its open, ready PRs
in the recency window (`poll.updated_within_days`) at once, which spends
tokens as each review does; that is most visible with manual reviews off.

## Configuration

`~/.config/sanic-review/config.toml`. Data lives under
`~/.local/share/sanic-review/`: the SQLite DB, bare repo mirrors, run
transcripts, the PR diffs the dashboard reads from the mirrors, and `serve.log` when the TUI is in use. Nothing lives under `/tmp`.

`serve` needs the config file. When there's none, including when the path
is a symlink to a file that doesn't exist, and stdin and stdout are a
terminal `serve` has the foreground of, it opens the config editor (see
Terminal UI) on a new file first, before anything logs, so nothing draws
over it. Once a save is written, the editor closes and `serve` starts
with what it wrote; leaving without saving exits saying no config was
written. Without such a terminal it stops before starting anything,
naming the path (and the link's target) and suggesting `sanic-review
serve` in the foreground of a terminal, `sanic-review setup`, or
`--config PATH`.

Each profile lists the targets it applies to in `repos`. An entry is one of:

- a local checkout path, as a string
- a table with `repo` (local path) and optionally `paths` (globs relative to
  the repo root; a leading `/` is allowed) and `remote` (a remote name that
  overrides discovery)
- a table with `github`, set to `org` or `owner/name`, optionally with `paths`

```toml
[github]
# Token comes from `gh auth token` unless GITHUB_TOKEN is set.
# api_url = "https://api.github.com"   # override for tests or a proxy
# git_url = "https://github.com"       # where repo mirrors fetch from
# ignore_authors = ["deploy-robot"]    # their reviews and comments on your PRs
#                                      # aren't feedback; see PR state

[poll]
# reconcile_secs = ...                 # seconds between syncs while no dashboard
#                                      # tab or TUI is in front; also the extras'
# min_notification_secs = ...          # floor under GitHub's X-Poll-Interval
# quiet_secs = ...                     # debounce: how long a PR must go quiet
# updated_within_days = 14             # ignore PRs quiet for longer; 0 = no limit
# min_refresh_secs = 60                # seconds between syncs while one is in
#                                      # front; fewest between a PR's refreshes
#                                      # that its pages ask for

[review_requests]
teams = ["!sanic-speedsters"]          # your teams whose requests count: all but these
authors = ["!dependabot"]              # whose PRs are listed: all but these
skip_titles = ["build(deps)*"]         # never auto-review PRs with these titles
# skip_drafts = true                   # never auto-review draft PRs
# preferred_authors = ["alice", "my-org/backend"]  # in gold on the dashboard, and
#                                      # first in its Author filter: logins, org/team

[runner]
# claude = "claude"                    # executable; a bare name uses PATH
# max_concurrent = ...                 # agent runs at once, across all PRs
# timeout_secs = ...                   # kill a run that takes longer
# read_paths = ["~/src/shared-lib"]    # extra dirs the agent may read, for every
#                                      # profile that sets none of its own
# model = "auto"                       # default model; see Model below
# effort = "medium"                    # claude --effort; see Effort below
# manual_reviews = true                # hold queued reviews until you start them
# auto_review_authors = ["alice", "my-org/backend"]  # reviewed unasked, never held: logins, org/team
# other_authors = "hold"               # or "list": others' PRs aren't queued, only listed
# tools = ["Read", "Grep", "Glob"]   # narrower than the default; see Tools

[tui]
# keys = "emacs"                       # or "vi", for text fields; unset, guessed

[dashboard]
# confirm_local_actions = true         # ask before actions that change only our own state

# Copy for Slack's emoji per state. Optional; each value must be a Slack
# shortcode (`:` then lowercase letters, digits, `_`, `+` or `-`, then `:`)
# or one Unicode emoji ("👀"), but not a flag spelled with tag characters, as
# England's, Scotland's and Wales's are. Anything else, and an unknown key,
# is refused when the config loads, but for `ci_failing` and `mergeable`, which
# older configs may have and are ignored. The config editor shows this table as
# set by hand in the file and doesn't edit it.
# [dashboard.slack_emoji]
# approved = ":white_check_mark:"      # posted, your stance approved
# commented = ":speech_balloon:"       # posted, commented or changes requested
# drafted = ":memo:"
# in_review = ":eyes:"                 # running, queued or held
# left = ":hourglass:"
# merged = ":merged:"                  # a custom emoji a workspace may not have
# closed = ":no_entry_sign:"
# needs_rereview = ":large_blue_circle:"  # pushed since your review
# approved_by_others = ":busts_in_silhouette:"  # you're asked, someone else approved
# Beside any of those, in any group, whatever holds of an open PR:
# conflicts = ":crossed_swords:"
# draft = ":construction:"             # alone on your own draft with no feedback
# blocked = ":octagonal_sign:"         # approved, held up by neither CI nor conflicts
# A group of your own PRs uses approved, merged, closed and needs_rereview
# (pushed since the latest feedback) above, and:
# waiting = ":hourglass_flowing_sand:"  # open, no approval, change request or feedback standing
# commented_on = ":speech_balloon:"     # feedback you haven't pushed since, or a comment to answer, and no decision
# changes_requested = ":warning:"

# What says how your local copies of your own PRs compare with what's pushed;
# see Local state. A program and its arguments, never a shell string; "git",
# for a branch per PR, unless set; or "off". The config editor shows it as set
# by hand in the file and doesn't edit it.
# [local]
# command = ["jj-spr", "list", "--local", "--format", "json"]
# For a checkout that some profile's `repos` name, the same in its place:
# [local.checkouts]
# "~/github/sanic-cli" = "git"
# "~/github/services" = "off"

# A command of yours that review agents can call; see Data tools below.
# [data_tools.log]
# description = "Search one service's container logs"
# command = ["scripts/logs.py", "--cluster={cluster}", "--from={from}", "--grep={text}"]
# dir = "~/src/ops/skills/log-query"   # where it runs
# env_file = "~/.config/sanic-review/log.env"  # NAME=value lines
# env = { ROLE = "READ_ONLY" }         # fixed variables; over the others
# timeout_secs = ...                   # stop it after this long
# max_output_kb = ...                  # the most of its output an agent gets
# skill = "~/src/ops/skills/log-query" # what teaches agents to use it
# skill_files = ["indexes.md"]         # copied for them beside its SKILL.md
# [data_tools.log.args]
# cluster = { enum = ["qa", "prod"], description = "Where the service runs" }
# from = { type = "time" }             # or "string", or "integer" with min and max
# text = { type = "string", optional = true }  # or pattern = "...", for all of it

# When several `repos` entries match a PR, the most specific wins:
# path-scoped, then repo, then org. Between equally specific ones, the
# first in the file wins, so order matters; the config editor's K/J
# moves profiles and their entries.
[profile.default]
instructions = ["~/.config/sanic-review/instructions/general.md"]
procedure = []                         # skill dirs whose SKILL.md it follows
skills = []                            # skill dirs made available to the agent
# finders = ["code-review"]            # skills the procedure requires
model = "claude-sonnet-5"
# effort = "high"                      # overrides runner.effort
# read_paths = ["~/notes/reviews"]     # replaces runner.read_paths; [] is none
skip_titles = ["wip*"]                 # added to review_requests.skip_titles
# authors = ["!renovate"]              # checked after review_requests.authors
# skip_drafts = false                  # overrides review_requests.skip_drafts
# manual_reviews = false               # overrides runner.manual_reviews
# auto_review_authors = ["bob"]        # added to runner.auto_review_authors, for its PRs
# other_authors = "list"               # overrides runner.other_authors
# reach = ["my-org/shared", "my-libs"] # repos and orgs to reach, never watched
# private_reach_from_public = true     # see PRs in public repositories
# agent_github = false                 # its agents can't ask for repositories
# dependency_source = "always"         # or "never": see What the PR depends on
# trusted_bases = ["develop"]          # its .claude may run as you: see The .claude hold
# data_tools = ["log"]                 # its agents may call these; unset, none
repos = [{ github = "my-org" }]

[profile.ring]
instructions = ["~/.config/sanic-review/instructions/ring.md"]
procedure = ["~/github/services/documentation/.claude/skills/review"]
skills = ["~/github/services/documentation/.claude/skills"]
repos = [
  "~/github/sanic-cli",
  { repo = "~/github/services", paths = ["/documentation/**"] },
]
auto_fix = true                        # see Auto-fix
```

**Remote discovery** for local entries runs at startup and on config reload.
It reads remotes with `jj git remote list` if `.jj/` exists, otherwise
`git remote -v`. It keeps only GitHub URLs (https and ssh forms) and ignores
local-path and non-GitHub remotes. From those it takes `upstream` if present,
then `origin`, then the single remaining GitHub remote. If none is found, or
the choice is ambiguous, that's a startup error that names the entry and
suggests `remote = "..."`.

A path-scoped entry selects a PR if any file it changes matches one of the
globs. An empty `paths` list is the same as leaving `paths` out: the entry
is unscoped, not one that matches no PR.

**Precedence.** When several entries match a PR, across or within profiles,
the most specific wins: path-scoped, then repo, then org. Between equally
specific matches, the profile that appears first in the config file wins.

**Repo entries claim their repo.** Once any entry names a repo, org entries
stop applying to it. A PR in that repo that misses every path-scoped entry's
globs, with no unscoped entry for the repo, matches nothing and is ignored.

**Repo entries have a second role.** Besides defining what's watched,
an entry that names one repository, by a local checkout or as
`owner/name`, has the profile's review agents given a snapshot of that
repository's default branch (see Reference snapshots under Runner). An
org entry gives none. A local entry also provides the default auto-fix
checkout for its repo, and is where local state looks (below). The review
runner never reads or touches your checkout: it uses its own bare mirror.

**A profile is a group of repositories with mutual trust.** Its reviews may
draw on any of them, so put repositories in one profile only when
whoever reads a review of one may know what's in the others. A run isn't
given another profile's repositories. `read_paths` shares a live directory
on purpose, such as a checkout with work you haven't pushed: it's read as
it is on disk, untracked files and anything nested in it included.
`runner.read_paths` is shared by every profile that sets no `read_paths` of
its own; a profile's replaces it, and an empty list gives that profile none.

**Reach.** `reach` names repositories (`owner/name`) and orgs or users that a
profile's agents may ask for besides the ones its `repos` cover (see The
agent's own tools under Runner). An entry in `reach` doesn't watch, poll or
review anything, and a run isn't given its repositories unasked. A profile reaches a
repository when an entry of either list covers it (`Profile::reaches`). A
path-scoped `repos` entry reaches its whole repository, since `paths`
chooses which PRs match, and an org entry reaches a repository of the org's
that another profile names. Names match ignoring case and are held to
GitHub's own characters, so a pattern, a URL or a path is an error.

**PRs in public repositories.** Anyone can read a review of a public PR, and
anyone can write that PR's text, so mutual trust among a profile's
repositories doesn't cover who reads it. When the PR's base repository is
public, what the profile reaches narrows to public repositories and the PR's
own (`Reach::for_a_pr_in`). `private_reach_from_public = true` on the profile
lifts that. GitHub's `internal` counts as private. `serve` asks GitHub when a
run starts, about the PR's repository, those the profile gives snapshots of
and those the session it would continue was given; it asks nothing when that
leaves only the PR's own, or when the profile lifts the rule, except about what
a session read (below). What GitHub
doesn't answer goes the way that gives less: the PR counts as public, and any
other repository as private.

A lookup that fails says nothing about access. The run asks again, with a
growing pause or a rate limit's, holding its slot as the run gate does; the
log and its strip say what it waits for. A look that gets no answer in time
counts as failed, and so does an error on one repository that isn't about
access. Once the wait is over (`ASKING` in `work.rs`), or at once if GitHub
rejects the token, a run that would continue a session which read another
repository fails, saying to try again, so the session and its drafts stay
for the next one. Any other goes on without the others' snapshots.

The prompt says that some repositories were left out and why, so the agent
doesn't report code it can't find as absent. It doesn't say which, since a
private repository's name can be private too, and PR text could get the agent
to repeat it. The log and the run's Context on the PR's page name them. `read_paths` aren't narrowed: sanic-review can't tell what's in them. Leave
one out of a profile whose public PRs mustn't quote it.

A session keeps what it has read. Each run records the reference
repositories and `read_paths` it was given, and the repositories its agent
asked for and got, and a session was given what
every run it continues was. When the profile no longer reaches one of those
repositories, or none of its `read_paths` is or holds one of those paths,
the session may quote what the profile's runs may no longer read. Paths are
recorded and compared with links followed and `..` resolved, and one of the
profile's that no longer resolves holds nothing. A chat goes on in its run's
own session, so the `read_paths` it's given join that run's record before it
starts, for `--print-command` too. The dashboard's `claude` line, which
records nothing, names only `read_paths` already on record. The same
goes for a session with a run from before the record. Then a push review
starts a fresh session, a regeneration is refused, both as it's asked for
and as it starts, saying that the PR's next push gets a fresh review, and
a chat starts after a warning that names what's gone, since only you read
it (`AgentProfile::lost`).

The public-PR rule applies to sessions the same way: one that read a private
repository can't be resumed for a PR whose repository has become public, nor
one that read a public repository that has become private. GitHub is asked
only as a run starts, so a regeneration that this rules out is queued and
then fails, saying why.

A repository that only the session read may have been renamed or transferred
out of reach since. The same lookup notices, whether or not agents can ask for
repositories, and the session counts as one that read what the profile no
longer reaches. That covers all it read: snapshots, checkouts and what searches found.
One the profile names itself stays, whatever it's called now.

A chat asks GitHub again as it starts, with the token `serve` would use,
since you may paste what it says into the review. Without an answer it
leaves out all but the PR's own repository, and says so. The answers are
stored (`repo_visibility`) for the dashboard's `claude` line, which asks
nothing: it leaves out what the last answers rule out, or what has none, and
can be behind GitHub until the next run or chat.

**Local state.** On your own open PRs, the dashboard says when your local
copy isn't what's pushed (see The lead and PR page under Dashboard for how it
shows). `serve` finds out in each checkout that a profile's `repos` name by
path, with what `[local]` says:

- **A command** prints how that checkout's copies compare, as JSON in the
  contract that [local-state.md](local-state.md) and its JSON Schema publish.
  It's for tools that don't keep a branch per PR; that document has jj-spr's
  setup. It's an argument list, so no shell reads it, run with the checkout as
  its working directory. A program with a `/` in it is a path like the
  config's others, and a bare name is looked up in the absolute directories of
  `PATH` alone, so nothing in the checkout is ever run for being there.
- **`"git"`**, the default, is built in (`runner::local::branches`). A PR's
  local copy is the branch that tracks it, as `git push -u` and `gh pr
  checkout` set it up: its `refs/pull/N/head`, or its branch in a fork of yours.
  A branch that only has the name of the PR's, or tracks that name in the PR's
  own repository, counts if its commits say so: it has one of the PR's that the
  base doesn't, was once at the PR's head, or has the PR's diff. Otherwise a
  branch with the same name isn't a copy. It's `ahead`, `behind` or `same` by its commits;
  where the two diverge, `same` or `rebased` if their diffs from the base
  match, line numbers aside, and `changed` if not. A branch that's where the
  PR's branch was last pushed or fetched is `same` as that, which the reader
  takes as out of date until a sync brings the new head. If the PR's head, or
  the base it takes to compare them, was never fetched, or git can't read
  either side, that PR is `unknown`. It sees commits only, so edits you haven't
  committed don't show, and it says nothing of titles or bodies, which git
  doesn't have.
- **`"off"`** asks nothing.

`local.checkouts` gives one checkout any of those in place of
`local.command`. A path there that no profile names is an error.

Nothing is fetched to find out, and the built-in writes nothing: it runs only
git commands that read, with optional locks, replace refs, hooks, file
watchers, external diffs, textconv, attributes in the tree, pagers, prompts
and fetches of what a partial clone lacks all off. A checkout without a `.git` of its own, such as a
jj repository that isn't colocated, needs a command.

A checkout is asked (`cli::local`) as `serve` starts, after each sync, on
Refresh now, as a dashboard tab comes to the front, and every so often while
one stays there. One that takes long rests longer before a sync or an open tab
has it asked again; Refresh now doesn't wait. It's asked one question at a time and only
while it has an open PR of yours. An answer that takes too long is given up,
and the program is killed with what it started; so is one that prints too much. No page waits for
any of it: what's known is in memory, and pages reread themselves when it
says something new. When asking fails, the last answer stays, the popover
says that it's old and why, the log warns once until it works again, and it's
tried again at the next of those times.

An answer is held against the PR as stored (`core::local`). One that compared
another head than the stored one is out of date: it has no tag, and the
popover says to fetch. A conflict is the exception: it's said whatever was
pushed. A title or body is compared only if GitHub has given the PR whole
since the tool first gave those words, so an edit you make and push at once
isn't called a difference while the next sync is on its way. Where several
checkouts have a copy, the tag is for the one that asks the most of you, and
the popover has them all.

**Data tools.** `[data_tools.<name>]` names a command of yours, and a
profile's `data_tools` lists the ones that its agents may call, in every review,
regeneration and chat, as `mcp__sanic__<name>` (see Data tools under Runner for
how a call goes). There's no grant for one run. A block that isn't sound, a
name that no block has, and a name that sanic-review's own tools have keep the
config from loading (`sanic_core::data_tools`).
- `command` is a list, and never goes through a shell. Its first element is the
  program: an absolute path, one from `~/`, one relative to `dir` or, without
  that, to the config's directory, or a bare name to find on `serve`'s `PATH`.
  It has no placeholders.
- Every other element becomes one argument, with each `{name}` replaced by what
  the agent gave. An element that names an optional argument the agent left out
  is left out whole. One that starts with a placeholder refuses a value that
  starts with `-`, since the command could take it for a flag.
- `args` says what each placeholder takes: one of an `enum`, a `pattern` that has
  to match the whole value, or a `type` (`string`, `integer` or `time`). Every
  value is bounded in length and can't hold a NUL. Placeholders and `args` have
  to match one another.
- A command that would let a value be more than a value doesn't load: one with a
  placeholder in a flag's name, in code for `sh -c` or another interpreter, in
  the place of the script that one runs or of the program that one like `env` runs,
  in an `ssh` command, or optional right after a flag that takes it. Nor does one
  with an optional element that no flag names before another such element, which
  would take its place. The check knows the usual interpreters and ways to give them
  code. It catches common mistakes, and isn't a guarantee: a program it doesn't know,
  or your own script, can still run what it's given.
- `dir` is where it runs. Unset, that's the program's own directory, and for a
  bare name your home directory. `env_file` is relative to it, and `skill` to the
  config's directory.
- `env` can't name a variable that may hold a GitHub credential or
  that is a Claude Code session's. One in `env_file` is left out, with a warning.
- `skill_files` are plain paths inside `skill`. None can be named like a file of
  variables, or be the `env_file` of any tool.
- No `skills`, `procedure` or `read_paths` of a profile can hold the `env_file` of a
  tool that any profile has, with links resolved, since agents could read it there. In
  a directory of skills, that goes for each that's a link too, as the run's plugin
  links it.
  Such a config doesn't load. One that holds a tool's `dir`, or a `.env*` file
  directly in a tool's `dir` or `skill`, is warned of as `serve` loads it, and by
  `tools check` and `tools add`. Leave the directory out and name it as the tool's
  `skill`, which copies the skill alone, and keep the `env_file` elsewhere, such as
  beside the config.

The config editor shows these tables, and a profile's `data_tools`, as set by hand
in the file, and leaves them as they are.

`sanic-review tools add <file>` puts a block in the config, and in a profile's
list with `--profile`. It checks the block and prints what will run: the program
as it resolves, its arguments, the variables that `env` sets with their values,
those in `env_file` by name, what agents are told of the tool and its arguments,
and the files they will read. The values of variables in `env` that are named like
secrets, and passwords in URLs there, show as masked. Then it asks in the terminal. No flag stands in
for that, and without a terminal it adds nothing. That stops an agent of yours from
adding one by accident, not one that's set on it, which can make itself a terminal
or edit the config as you can. Characters that would hide or reorder text show as
such, since the block may be an agent's. The block goes at the end of the file as
it is, and only if the config then loads and reads as the two did apart. `tools
check` validates without running anything, `tools try` runs a tool as `serve`
would, with the terminal's own variables, and prints what an agent would get, and
`tools list` says which profiles have each. The skill `sanic-review-tools`, from
`install-skill`, teaches your own agents to write a block.

Nothing is pinned: a script or a skill that changes later runs as it is then,
without asking. `tools` and `serve` warn if `dir` or `skill` is in a checkout that
isn't on its remote's default branch.

**`sanic-review setup`** opens the config editor (see Terminal UI) on
its own, without `serve`, on the config file or `--config`'s, which it
creates if it's missing, and says when it leaves whether it wrote it. It
needs a terminal on stdin and stdout, and says so otherwise. It's how to
reach the editor when `serve` runs where there's no terminal, such as
under systemd. With no GitHub token it still edits, but counts nothing
and finds nothing on GitHub, and says to `gh auth login`. Nothing logs
while it has the terminal.

## GitHub ingestion

Users can't create webhooks for repos they don't administer, so ingestion
polls:

- **Notifications API** (`GET /notifications`). Sends `If-Modified-Since` and
  honours `X-Poll-Interval`. Reasons used: `review_requested`, `author`,
  `comment`, `mention`, `state_change`. Notifications are hints only; the
  poller never marks them read.
- **Syncs.** A slower loop that searches
  `is:open is:pr review-requested:@me` and `is:open is:pr involves:@me`,
  and for authors `auto_review_authors` lists, open, ready PRs by them (below),
  then queues the PRs found, the pinned ones, and those with a request to
  you on record that no search found
  (`Store::unsettled_requests`; see Sync cadence below for when). The last
  are PRs whose request a teammate's review cleared, which GitHub's
  searches no longer return though they still need you (see Request
  history), and PRs last seen with a request pending, whose refresh says
  whether it was cleared or withdrawn, or the PR closed. They're kept to
  the recency window, and leave out any PR a refresh found closed, merged
  or gone. One a refresh finds no profile covers, such as one that moved out
  of a profile's paths, is let go too, and asked about again once after each
  start or config load. So is one whose request went with no review or
  verdict stored, since a teammate may have reviewed it after that. One that an earlier sync marked not open, only because no search
  found it, is among them, so it comes back by itself once its refresh finds
  it open. A tracked PR in none of these is marked not open. For each it fetches a summary: head SHA, reviews, review threads and
  comments, but not the comments' bodies (see Summaries), several PRs to
  a request (see Batched refreshes). This catches whatever
  notifications miss, for example ones read in the browser.
  A snapshot also records when the head branch last changed: the later of
  the head commit's `committedDate` and the newest force push
  (`HeadRefForcePushedEvent`), since a force push can put an older commit
  at the head. A git timestamp carries its committer's zone, so it's
  stored in UTC, to compare with GitHub's own times. A PR's brief doesn't
  fetch it.

  The listed-author search is
  `is:open is:pr draft:false updated:>=<day> <scope> <authors>`: `author:`
  terms for the runner's logins and its teams' known members over the whole
  watched scope (`user:` for each org entry, `repo:` for the other repos), and
  for each profile with an `auto_review_authors` of its own, the authors only
  it lists over that profile's entries alone, so a profile's list widens
  discovery only where that profile could match. GitHub ORs repeated terms
  of a kind and ANDs the two kinds. A scope or author list too long for one
  search (256 characters) is split into disjoint groups and every pair of
  groups is searched, so each repo and author meet in one search. Authors are
  lowercased, deduplicated and sorted so the queries are stable; you,
  `github.ignore_authors` and authors `review_requests.authors` excludes are
  left out. No authors, or only a team whose members aren't known yet, sends
  nothing, so it costs nothing unless the key is set. Its cost scales with
  scope groups × author groups per sync, and the budget back-off measures
  it with the rest of the sync. The searches ride the sync: one that fails
  fails the sync (or pauses it, for a rate limit), since the open set must
  not shrink from an incomplete union. Results are kept to watched repos and
  minus the PRs the other two searches found. A PR found before whose author
  the lists have no answer for now, as when a team's members couldn't be
  fetched after a restart, is taken as found while it's in the recency
  window: nothing searched for it, so not finding it doesn't mean it's
  closed. Its refresh says if it is. A PR matching no profile is
  skipped when it's refreshed, as any other.

Both loops write normalized rows. Triggers are computed by diffing GitHub state
against stored state, never from notification payloads.

- **Sync cadence.** With no dashboard tab in view and the TUI without the
  terminal's focus, a sync runs every `poll.reconcile_secs`. While
  something is in front, one runs every `poll.min_refresh_secs` instead, counted from the last
  sync of any cause, so coming to the front syncs at once unless one
  started within that. A dashboard tab counts as in front while it's
  visible (`visibilityState`), not by keyboard focus, and has had input
  (mouse movement, a pointer press, a key, the wheel or a touch) within
  an idle window (`TAB_IDLE`), so a dashboard left visible in a covered
  window drops to the timed sync. Its page reports to `serve`
  (`POST /presence`, through the guard as every post is) whether it's
  visible and how long ago its last input was: as visibility changes,
  every second while it's visible (the heartbeat, which also carries the
  dashboard's live refresh; see Live refresh under Dashboard), and as
  it's closed. Input only notes the time in the page, for the next beat
  to carry. Reports are numbered in the order the page sends them, and
  `serve` ignores one that arrives after a later one, so a beat overtaken
  by the report that the tab was hidden can't count it visible again; a
  hidden tab is remembered, with its number, until the timeout, or until
  the tabs kept are at their cap and a new one needs the room, the
  longest hidden first. `serve` judges both limits as time goes on: one
  that stops reporting counts as gone after a timeout a few beats long, and
  one whose last input passes the idle window leaves the front between
  reports. Input in a visible tab brings it back at the next beat, its
  sync due
  as the cadence says. The page's own scrolling doesn't count as input,
  nor does a mouse move the browser sends a resting pointer as what's
  under it scrolls or moves: only one where the pointer moved counts. So
  a run log following its output doesn't keep a tab in front. A report
  that doesn't say when the tab was used (a page loaded before an
  upgrade) counts it idle. The TUI is in front as it starts, as a chat hands the
  terminal back, and at each key pressed in it, since a terminal says
  nothing of its focus until it changes. It turns on the terminal's
  focus reports as it takes the terminal and off as it gives it back, a
  panic included: a report that focus left takes it out of the front
  until focus or a key comes back. A terminal that has sent no report
  can't say focus left, so there the TUI leaves the front after a spell
  with no key. Coming to the front is noticed at once; the sync it makes
  due runs as the cadence says. Any sync restarts the timed one's interval. A sync is done
  once the summaries it queued are fetched; none starts while one runs.
  A sync whose searches fail (an error from GitHub, not a rate limit,
  whose pause says so itself) isn't done: where syncing stands reads
  "sync failed", with the gist of the error and how long ago the last
  good sync was, through the syncs that retry it, until one is done.
  Nor is one a rate limit stops before the first of its summaries is asked
  for: its pause says so, and once that's over where syncing stands reads
  as it did before the sync, a failure included. One that a rate limit
  stops among its summaries counts as done, though its cost isn't kept; the
  rest are fetched after the pause. The exception is one a config edit
  interrupted (see A config edit first): a rate limit hit before its batch
  goes on stops it, as one before its first summary does.
- **Extras.** Your teams, the members of the teams `auto_review_authors`
  names (while any list names one), the unmarking of authors the lists no
  longer let through (see Listed authors), and the hidden counts run every `poll.reconcile_secs` on a
  deadline of their own, which syncs don't restart, so syncs in front
  never put them off. What they fetched takes effect once they're done:
  members that arrive can start held reviews. The members of the teams
  `preferred_authors` names are only for display, so they're fetched each
  time the extras are, but after the search of the sync due with them and
  before the PRs it queued are refreshed, which can take long: they don't
  delay the search or count towards the sync's cost. A lookup that doesn't
  answer in time is given up until the next extras, so it can't hold up those
  PRs for long. When a rate limit cuts it short, the queued PRs wait for its
  pause to end and then go first, so that sync isn't done, and of the lookups
  only this one runs again. Extras a rate limit cuts short run again as its
  pause ends, before the sync it put off. A picked window and a config reload make both a
  sync and the extras due at once, and Refresh now runs both.
- **Budget back-off.** The client records the rate-limit headers of every
  answer (one record per token, which the dashboard's requests feed too).
  A sync's cost, per resource (`graphql`, `core`), is the `used` it moved
  from start to finish, kept only for a sync that fetched everything it
  queued within one rate-limit window; the largest of the last few is
  the one used. A sync because something is in front runs only while,
  for both resources, what's left covers it, the timed syncs left before
  the reset (cost × time to reset / `poll.reconcile_secs`) and a reserve
  of a tenth of the hourly limit for what that leaves out (notification
  summaries, runs' summaries, details, intake, posting); otherwise it
  waits another `poll.min_refresh_secs` and the top bar says "budget
  low". A resource not yet heard from, or a cost not yet measured, holds
  back only the reserve. The timed sync always runs; only a rate limit's
  pause holds it. No PR's summary is ever skipped to save points: a sync
  is whole or doesn't run.
- **Refresh now.** The dashboard's top bar button and `F`, there and in
  the TUI, ask `serve` for a sync now (`sanic_web::Control::sync`,
  `POST /sync?force=1`), answered at once: started; already syncing,
  when one is under way, with one more to follow it, since what you just
  did may have landed after its searches (one asked but not yet started
  is only made forced, and nothing more follows); a rate limit's pause,
  with how long is left; or budget low, when what's left wouldn't cover
  the sync itself. It skips `poll.min_refresh_secs` and runs the extras
  too. Coming to the front asks nothing: the cadence above covers it.
  `POST /sync` without `force` is an unforced ask, which nothing in the
  dashboard or the TUI sends; it keeps the focus sync's limits, answering
  "synced N ago" within `poll.min_refresh_secs` of the last sync, and
  budget low under the back-off.
  A Refresh now is under way (`sanic_web::Control::refreshing`) from the
  ask until the sync it asked for is over, whether that finished, failed
  or was stopped or put off by a rate limit; asked during another sync,
  through that one and the one that follows. While a pause holds it
  unstarted it isn't, and where syncing stands says so. That's told apart
  from any sync running, and from the status, which goes on saying a sync
  failed while the next retries it.

- **Recent PRs only.** Only PRs GitHub saw activity on within
  `poll.updated_within_days` (default 14, 0 for no limit), or the window
  picked on the dashboard in its place, are looked at.
  The sync searches add `updated:>=<date>`, which also keeps the
  first sync short, and a refresh skips a PR whose `updatedAt` is
  older, so a notification about it changes nothing. The TUI leaves such
  PRs out. They aren't forgotten: an old PR comes back as soon as it's
  updated again. PRs a sync no longer returns are marked no longer
  open, as below, until then. A notification whose own `updated_at` is
  older than the window is dropped before its PR is fetched at all; a
  first poll can return a great many of those.
  A PR you add by URL (see Review now) is pinned, which exempts it: it's
  refreshed on every sync, at the priority of one that involves you,
  whatever the window; a notification about it isn't dropped for its age;
  and a sync that doesn't return it doesn't mark it closed, since no
  search was meant to. At most 20 are pinned at once, which bounds that
  cost. A pin ends, in the transaction that causes it, when a refresh
  sees a review of yours submitted since the pin (approved, changes
  requested or commented, not pending or dismissed), whether posted from
  the dashboard or on GitHub; when you archive it (asking for an archived PR by URL doesn't pin it); when a refresh finds
  it closed, merged or gone; or when a refresh finds that no profile
  covers it any more. After that the window applies as usual. Your own
  PRs are stored when added but never pinned: `author:@me` finds them.
  A PR can instead be pinned by a label (`prs.label_pinned_at`): a local
  group of PRs, as the paste intake and group page build them. The two
  pins are one predicate, so a PR pinned either way is polled and listed
  whatever the window, is refreshed on each sync, is kept by
  `keep_open`, and has its current head's `.claude` check reported. At
  most `MAX_LABEL_PINNED` (60) PRs are label-pinned at once, a count of
  their own beside the 20 URL pins, and every write that sets a label
  pin checks it in the same transaction: adding PRs to a label, opening a
  closed label again by hand, unarchiving a
  member of an open label, and Poll again on a member. Only a PR in an
  open label that isn't yours, isn't archived and wasn't last found
  merged, closed or gone is pinned; members are pinned in paste order
  until the cap, and the rest stay labelled and unpinned, never refused.
  A label pin ends, in the transaction that causes it, when the PR's open
  label closes or is deleted or the PR is removed from it or moves to a
  group of the other kind, when a
  refresh finds it merged, closed or gone, when you archive it, or when
  a refresh finds that no profile covers it. Unlike a URL pin it outlives
  your review: a group is followed until its PRs merge. A PR that
  reopens on GitHub isn't pinned again by itself, since no poll sees it;
  Poll again does it. A review group finishes by itself, an automatic
  ungroup with `closed_why = 'done'` that releases its members as Ungroup
  does, once every member is settled (yours, merged, closed, gone or
  archived), checked by each write that can settle one: a refresh that
  finds a member closed, archiving, and removing a member, and at the end
  of an intake, and a move out of it (see One group per PR). You can
  ungroup one by hand (`closed_why = 'you'`); the store calls both closing.
  A past group, finished or ungrouped, is history only: nothing reopens
  it, but the Undo right after an Ungroup (see Group page).
- **One group per PR.** A PR is in at most one open group, which the
  schema holds to (a unique index on the PR over `pr_labels` rows not
  `released`). Adding a PR that's in another group moves it, wherever PRs
  join a group: a paste, the index's "group", `labels add` (and the
  `serve` request it makes for someone else's PR) and a merge. The kind
  check comes first, so a PR never moves into a group of the other kind.
  Adding one PR by the index's "group" or `labels add` takes along the
  members of its GitHub stack that are in no group, or in the one the PR
  is in now (`Store::stack_to_add`). A member in any other group stays in
  it, so a stack split between groups on purpose stays split, and the
  answer names it and its group.
  The move, the pins and their cap happen in one transaction; the group
  the PR left gets the settle check, as after Remove from group, so a
  review group left with only settled members closes. Closing a group
  releases its members: their rows stay, marked `released`, as its
  history (its member count, its page), and count for nothing else, so a
  released PR is in no group until it joins one. A closed group takes no
  PR, whatever writes: one closed between intake opening it and writing
  its PRs leaves them where they were, and its page offers no Remove
  from group. Names are unique, ignoring
  case, among open groups only: a name in use only by closed groups makes
  a fresh group. The Undo of an Ungroup takes back the members it
  released that haven't joined another group since, and is refused while
  an open group has its name. Databases from before keep, for each PR in
  several open groups, the one it joined last (of those joined at once,
  the group created last), and end the pins that no longer hold.
- **Group kinds.** A label has a kind, set when it's created by whose PR
  creates it and never changed: a review group holds others' PRs, as
  above, and a group of your PRs ("mine", as pr-roundup's tags) holds
  your own. A PR of the other kind is refused wherever PRs join a group:
  intake leaves it out (`Outcome::OtherKind`, not stored), and
  `Store::add_mine`, which adds your PRs for `labels add` and the index's
  "group", refuses a review group's name, as the index does for
  someone else's PR before asking `serve`. Labels from before
  kinds are review groups, and keep any of your PRs they hold, settled
  as before. A group of your PRs pins its members (`prs.mine_pinned_at`)
  as a review group pins its own, so they're refreshed on each sync
  and listed whatever the window, under `MAX_MINE_PINNED`, a cap of their
  own beside the review groups'. That cap is a backstop against a runaway
  script calling `labels add`, not a budget: a pin of your PR costs a
  fetch per sync only while it's open and quiet, since the
  `author:@me` search fetches the active ones anyway and merged or closed
  ones aren't polled, so a low cap would only leave members "not polled".
  The pin ends as a label pin does: when a refresh finds the PR merged,
  closed or gone, when you archive it, when no profile covers it, or when
  its group of your PRs closes, is deleted or loses it. A merged or closed member stays in the
  group, showing its final state, until you take it out. Such a group
  never closes by itself, and membership in it is never being asked to
  review: nothing is queued for its PRs, which, being yours, never are.
- **Open PRs only.** A notification can point at a closed or merged PR,
  which still lists its pending review requests. Refreshes skip those PRs,
  so they don't look like new requests.
  A tracked PR is marked no longer open when a refresh finds it closed or
  gone, or when a successful sync doesn't return it: merged PRs drop
  out of the `is:open` searches and would otherwise never be refreshed
  again. The same happens to a PR that stops involving you or whose repo
  stops being watched. The next refresh that finds it marks it open
  again.
  Adding a batch (Add) fetches an open PR's summary through
  `Poller::peek`, which
  does the same bookkeeping (a PR found open is no longer closed, one
  that isn't is marked and remembered as closed) but returns a merged or
  closed PR's snapshot, which `fetch` drops; a PR its brief shows merged,
  closed or gone is marked and remembered the same way
  (`Poller::note_closed`) without fetching its summary. The preview does none of
  this bookkeeping: it writes nothing. See Intake under Triggers.
  A refresh that finds a PR not open records how, as `closed_as`:
  `merged`, `closed` or `gone` (not visible with your token). A sync
  that doesn't return it marks it not open without setting `closed_as`,
  since that PR wasn't found closed. Finding it open again clears
  `closed_as`. Closed PRs are still never stored from a refresh.
  Every PR a refresh finds closed or not visible, tracked or not, is
  remembered with the time it was checked, in `closed_prs`. A later
  notification about it is dropped without fetching unless the
  notification was updated after that check, e.g. because the PR was
  reopened. Finding it open again forgets it.
- **Team review requests.** A review requested from a team counts as a
  request to you if you're a member of that team (from `GET /user/teams`,
  refreshed with the extras; needs `read:org`) and `review_requests.teams`
  allows it. The filter is an ordered list of globs where the last match
  wins and `!` excludes. A glob with a `/` matches `org/slug`, otherwise it
  matches the slug. A team no glob matches doesn't count, but a list with
  only `!` globs is read as if it began with `*`: `["!sanic-speedsters"]`
  is every team of yours but that one, and `["!*"]` is no team. The
  default is `["*"]`, and an empty list means the same as leaving it
  unset. If the team lookup fails, the
  last known teams are kept, from before a restart too (they're in
  `poll_state`, with the login they're of; another's count as never known),
  and discovery carries on. Being in none counts as known.
  Until a lookup has succeeded for your login, only a request to you by
  name is a new one. The asked-at on record (see Request history) is kept
  while a request made at that time to a team the filter allows stands, so a
  refresh meanwhile can't take not knowing for a withdrawal, and a request
  last seen pending stays so while one of those teams is still asked.
  Requests made together share a time, so which of the teams is yours can't
  be told, and withdrawing only yours isn't noticed until a lookup succeeds.
  If you were asked by name at that time, that was the request, and no
  team's keeps it.
- **Request history.** `reviewRequests` only says who is asked now, and
  GitHub empties it of a request your review satisfied. The PR query also
  fetches the newest 50 `ReviewRequestedEvent` and
  `ReviewRequestRemovedEvent` timeline items (user and team reviewers,
  with their times; bot and mannequin reviewers are dropped), and warns
  when older ones were cut off. GitHub records a removal only when someone
  withdraws a request; a review that satisfies one leaves no event, so a
  request with no removal after it was cleared by a review: yours, or, for
  a team's request, that of anyone in the team, a comment included. The poller
  reduces the events to **asked-at**: the time of the newest request to
  you, direct or through a team you're in that `review_requests.teams`
  allows, whose reviewer's latest event isn't a removal. It's stored on
  the PR, and is empty when there's none, so it follows a membership or
  filter change at the PR's next refresh. A PR with an asked-at, no
  request pending and no review of yours is one a teammate's review
  cleared, if someone other than its author, you or a bot has reviewed it
  since that time. A review counts in any state, dismissed or an empty
  comment included, as GitHub drops the request for each. With no such
  review the request went some other way, such as GitHub replacing a team
  with members it assigned, and the PR isn't owed for it. You still owe a
  cleared one until someone's approval or change request stands
  (`sanic_core::reviewers::request_cleared`, and
  `teammate_cleared` in the store, the same rule in SQL, with a test that
  holds the two together).
- **Reactions.** A reaction answers a comment: yours answer others', and
  the PR author's answer yours. A summary's comments only say whether you
  reacted, since everyone's reactions would double its cost. Before an
  open PR's summary is answered, follow-up requests by node id, of as
  many ids as GitHub takes at once, fetch the reactions that count: those
  to your comments still waiting on an answer, the conversation's
  included, and those to each conversation comment you reacted to that
  someone else (not a bot) commented after, whose time of your reaction
  is then known exactly. Elsewhere the comment's own time stands in for
  yours, which tells whether a thread waits on you just the same: only a
  comment by someone else after the reacted one could fall between the
  two times. Carrying a stored exact time forward wouldn't be the same,
  since a summary can't tell a reaction you removed and added again. A
  review-thread comment you reacted to takes its own time for yours, as
  before, but never one from before it was published: you can't have reacted
  to a draft. A PR whose
  files or reactions can't be read is written not at all, so its stored reactions stand;
  it's tried again.
- **Required checks.** A PR's CI is its required checks', since some repos
  have optional ones that nearly always fail. A summary has only the checks
  combined, as GitHub takes a PR's number to say which are required, which
  a fragment shared by several PRs can't give. So an open PR whose checks
  don't all pass, or that GitHub calls `UNSTABLE` or `BLOCKED`, since a
  required check that hasn't reported may be why, has one more follow-up
  (`REQUIRED_CHECKS_QUERY`), on every refresh, which reads every page of its
  checks and what its base requires. It comes to one of
  `sanic_core::state::RequiredChecks`: failing, else pending, else passed,
  with or without an optional one failing.
  - Only the latest run of a check counts, by the run's id, since GitHub
    lists those of earlier check suites too. Runs are the same check when
    their app, their workflow, the event it ran for and their name all are.
    Others by the same name, and two jobs by one name in the same suite, are
    checks of their own, and all of them have to pass. The latest suite is
    the one with the newest run, picked once every page is read.
  - A required check that hasn't reported isn't listed. Those that the base's
    branch protection and rulesets name are pending until they are, a PR
    with no checks at all included. Where a rule names the app a check has to
    come from, only that app's counts as it. GitHub doesn't say which app set
    a status, so one that would have to be a missing app's leaves it unknown
    whether that app has reported. A rule can also require a workflow without
    naming its checks, and a token may not be able to read the rules. In each
    of these cases the required checks have passed only if GitHub's
    `mergeStateStatus` says that it would merge the PR.
  - Every check counts, required or not, when none is required and whenever it
    isn't known which are: a PR stored before this and not refreshed since,
    one with more pages of checks than are read, one whose head moved
    between the two requests, and one where the request failed or GitHub
    answered with an error on the checks, which is logged. The PR is written
    all the same: unlike the other follow-ups, this one fails it only on a
    rate limit or a rejected token.
- **Your pending review.** A review you've begun on GitHub and not
  submitted is visible only to you, and GitHub takes one per person per
  PR. The PR snapshot fetches yours, if any, with its newest comments
  (path, lines, whether they're outdated, body), in the same query, and
  the store keeps it as last polled, in place of the one before. One that
  a submit here left pending isn't yours: it's the submit's to settle, and
  settling it forgets the poll's copy too. It's never changed or submitted
  from here.
- **Hidden counts.** Each run of the extras under a recency window counts,
  without fetching them, the open PRs each list would have outside it:
  review requests for reviews you owe, and your own PRs, kept to watched
  orgs and repos. The watched orgs and repos are split across as many
  searches as it takes to fit GitHub's longest query, and their counts
  added up. A count can't apply the team filter, path globs or
  `authors`, and it leaves out PRs you've reviewed whose request has
  cleared. It's kept with the window it was counted under.
- **Newest items only.** Summaries fetch the newest
  reviews, threads and comments per connection, and log a warning when older ones were cut off.
  A new reply in an old thread that falls outside the newest threads is
  missed until pagination lands; the warning is the signal. Changed files
  are paginated in full, and only fetched when a path-scoped entry covers
  the repo.
- **Deleted comments.** A comment or review thread deleted on GitHub is
  marked deleted (`deleted_at`) by the snapshot that no longer lists it,
  and counts nowhere from then on: not in `N to answer`, `N unanswered`
  or `N awaiting @x`, not on the PR page or the submit page, and not in
  an agent's brief. Your reaction to a deleted comment goes with it, as
  on GitHub, so a comment it answered waits on you again. Its id stays
  seen, so nothing triggers again. Leaving an item out proves it deleted
  only when the answer is known whole: the connection's `pageInfo` came
  back and has no earlier page, and GitHub answered the PR with no error
  of any kind (not found and stack errors included). Anything else, a
  truncated connection, a brief, a hand-made snapshot, marks nothing.
  A thread whose comments are all deleted is gone; one whose first
  comment is deleted keeps that comment's id, so it still matches the
  draft that started it. A deleted item listed again is no longer
  deleted. A closed PR isn't fetched again, so a comment deleted after
  its last fetch stays unmarked; a closed PR counts nowhere anyway.
- **Stacks.** The PR query also asks which of GitHub's stacks the PR is
  in: the stack's number, the PR's position (1 nearest the base) and the
  stack's size, and the first 20 members it lists. A stack's members the
  token can't see are left out of the list but counted in the size. An
  error on a PR's `stackEntry` is ignored, logged with the PR's URL, and
  the PR polls without its stack, so a token or server that can't read the
  newer field doesn't stop the PR from polling. Errors on any other field
  fail that PR's fetch as before.
- **Batched refreshes.** Both loops queue PR keys, and one task refreshes
  the queue in turn, most urgent first: PRs the sync found requesting
  your review, then the rest it found involving you, then PRs only a
  notification pointed at. A PR is queued once, at its most urgent
  priority. The task takes the queue's next `MAX_SUMMARIES` PRs at a
  time and reads their summaries in one GraphQL request, each PR under an
  alias of its own built from the same fragment a single PR's query uses
  (`summary_batch_query`); a PR fetched alone, by URL or by Add, is a
  batch of one. A test bounds a full batch of summaries, and of briefs,
  under GitHub's node limit, counting each connection's `first` or `last`
  times those it's under. The follow-ups (changed files, reactions,
  required checks)
  are still per PR, after the batch. Each PR stands or fails alone: an
  error GitHub puts on one PR's alias fails that PR, logged with its URL
  as before, and the rest are refreshed; not found is gone, and a
  stack error leaves it without its stack, as below. An answer that
  can't be told apart PR by PR (an error naming no PR, such as GitHub's
  timeout) is read again one PR at a time, so a batch fails no PR that
  would have been read alone. The batch size is bounded by GitHub's
  timeout on one request rather than by its node limit or rate-limit
  cost: a batch's cost is about what its PRs cost one at a time. A rate
  limit or rejected token, on the batch or on a PR's follow-ups, stops
  the PR it met and the ones after it that still need GitHub, which send
  nothing (a merged, closed or gone one the same answer settled is
  recorded as usual); a rate limit pauses everything and keeps the
  queue, those PRs and priorities included.
- **A picked window first.** Picking a recency window (the dashboard's
  window chip or tab-line menu) syncs under it next, with the extras: a
  batch under way stops before its next request, keeping the rest queued,
  and the sync runs ahead of a notification poll that is also due; then
  the batch goes on. Picks made before that sync starts are one sync,
  under the latest. A rate limit's pause still holds it.
- **A config edit first.** `serve` reloads an edited config once its last
  write has settled for a moment (`SETTLE`), counted while a cycle of the
  poll loop runs too, and always before the next cycle starts, however
  overdue that is. A batch under way stops for it as for a picked window,
  and goes on after the reload, or at once if the config doesn't load; the
  sync that queued it then isn't done until the rest are refreshed. A lookup
  of the preferred teams still due waits for the reload, which may name
  others.
- **Refresh after a post.** Once GitHub takes anything the dashboard
  posts (a review, its replies, a 👍, or a review an earlier submit left
  that GitHub submitted after all), the dashboard asks `serve`, through
  `sanic_web::Control::refresh`, to refresh that PR. It goes ahead of
  everything queued, a batch already under way included, and is refreshed
  in the next request, once the one under way returns, without waiting
  for the next sync or notification poll, unless a rate limit pauses polling; then
  it waits in the queue for the pause to end. What you posted raises no
  trigger, since triggers ignore your own reviews, comments and
  reactions, so the refresh starts no run. Once its summary is in, the
  PR's comments are fetched as asked details (below), ahead of the
  background drain, so the replies the post answered read whole. The
  index shows the result at its next reread, and a PR page when it's
  next opened.
- **Summaries.** A refresh, whatever asked for it (a sync, a
  notification, a post, a run, a PR added by URL or by Add), reads the
  PR's summary: everything polling reads of a PR but the comments'
  bodies, the review threads' hunks and everyone's reactions, which are most of an
  answer's size and the slowest part of it to read. Each comment comes
  with GitHub's `lastEditedAt` instead, so the store knows whether the
  body it holds is the latest (see Comment bodies under Storage). Every
  body change moves `lastEditedAt`, the second and later edits and edits
  by apps through the API included, which was checked against GitHub's
  edit histories before summaries replaced full snapshots. A summary of
  a PR is never skipped for an unchanged `updatedAt` or head: reactions,
  checks and merge state change without moving them. Nothing reads a PR
  whole any more. A PR added by URL or by Add, which nothing has fetched
  before, has its comments fetched as asked details once it's stored,
  ahead of the background drain, and its summary starts its
  `poll.min_refresh_secs` as any answered one does.
- **The background drain.** Once the refresh queue is empty and nothing
  asked is due, the poll task fills in what summaries left stale: the
  bodies that aren't current and the hunks review threads lack, of open,
  unarchived PRs, those with the newest activity first, up to
  `MAX_BODIES` of each to a request, through the same fetch asked details
  use (below). It sends one request a pass of the poll loop, which then
  wakes again at once while the drain has more: anything asked meanwhile
  goes first, and a sync or notification poll that falls due, or a
  config change, goes between two requests rather than after the lot. A body that fails, or comes back older than its
  latest, is tried again after a backoff that starts at a minute and
  doubles up to `poll.reconcile_secs`; after as many tries at one
  version as a body is allowed, it leaves the drain until it's edited
  again or something asks for its PR. A hunk that fails backs off the
  same way on its thread. Backed-off ones are tried again when the poll
  task next wakes, for a notification poll or anything else. An id GitHub
  leaves out of its answer counts as failed, so nothing is asked for
  again and again. Closed PRs are never drained: their comments are
  fetched only when a page or run asks for them.
- **Asked details.** A page that shows comments (a PR page, a submit
  preview, the Agent card asked about a thread) asks `serve`, through
  `sanic_web::Control::details`, for the PR's comments; so does a run
  about to start, whose bodies aren't current (see Run gate under
  Runner). That first asks for a summary of the PR, ahead of everything
  queued, so an edit or a comment since is fetched too, unless GitHub
  answered for a summary of it within `poll.min_refresh_secs` (default
  60), whatever asked for that one, or one is already asked for. Once it's in, or
  failed other than by a rate limit, the PR goes to the front of a
  detail queue: the poll task takes the PRs whose round is due before
  each refresh batch, and fetches each one's bodies that aren't current,
  by id, through the same fetch a body alone takes (see Comment bodies
  under Storage), up to `MAX_BODIES` to a request, with the hunks its
  threads lack. Only bodies are waited for: a hunk is asked for once a
  round, and nothing waits on it. A request GitHub answers but fails
  whole, naming no id, is split in halves until the failure is down to
  the one id it can be put down to, which records it, as a PR batch is
  read one PR at a time. A request that fails outright (a connection
  error, a timeout, a 5xx) singles no id out, so it isn't split: each of
  its ids counts one failed try. A PR with a body left is asked again
  after a backoff that grows each round, until each body has an answer,
  or as many failures as a body is allowed since the PR was asked for;
  asking again puts it at the front, its round and count starting over.
  A rate limit or rejected token stops the round as it stops a batch,
  keeping the PR first and not counting the round. Each round tells
  whoever waits on the PR that something was written, and
  `sanic_web::Control::detailing` says a PR is in the queue, or waits for
  a summary asked for it.
- **Progress.** Each sync logs why it ran and what it found ("sync
  (Timed): 21 review requests, 29 involving you, 4 pinned, 50 queued"), and a notification poll that
  queues PRs logs how many. A big refresh batch logs "refreshed 37/264"
  every so often, and the TUI's status bar shows "refreshing 37/264" until
  the queue is empty; otherwise, while a page or a run waits on a PR's
  comments, it says "fetching comments". Detail fetches log at debug.

## Triggers

| Situation | Trigger | Run kind |
|-----------|---------|----------|
| Someone else's PR, you're a requested reviewer, not yet reviewed | review requested | `review` (full) |
| Someone else's PR by an author `auto_review_authors` lets through, open and ready, not yet reviewed by you, requested or not | author listed | `review` (full) |
| Someone else's PR you're requested on or have reviewed, or by a listed author, goes from draft to ready | ready for review | `review` (full) |
| Someone else's PR you've reviewed, or by a listed author, new head SHA, unless your approval stands and no request to you is pending (see Skips) | push | `review` (resumes the last review's session with what changed since its head, if it can; else full) |
| Any PR you've commented on (requested or not), new non-self comment in a thread you're in | reply | `reply` |
| Your PR, new non-self review or comment | feedback | `respond` (draft replies, optionally a fix; see Auto-fix) |

Rules:

- **Debounce.** A trigger fires only after the PR has been quiet for a
  configurable interval. A newer event resets the timer and replaces the
  queued run. A review a hold will catch, because manual reviews hold
  its profile or the PR's changes already reach `.claude` (see The
  `.claude` hold), isn't debounced: there's nothing to wait for, so it's
  queued, held, at once, and the strip and Review now show it held, to
  start by hand. A review of a list-only PR (see `other_authors` under
  Process model) isn't debounced either: it queues nothing, so the PR
  never shows as waiting. A head not checked for `.claude` yet is
  debounced as usual, since its check may find nothing.
  Any trigger except `approved` counts as an event. When a newer review
  trigger replaces a pending one, the review runs at the newer head and
  stays full if either trigger asked for a full review; the same goes
  for a newer review that supersedes one still queued, such as a held
  one, since that never ran. Once the timer
  fires the run is `queued`; queueing another review of the PR marks a run
  that hasn't started `superseded`. A review already running on a different
  head is stopped: the agent is killed, its worktree removed, and the run
  marked `superseded` with no drafts, since they'd be about code that has
  since changed. (A later alternative is to hand the running agent the new
  diff and let it carry on, keeping the work it has done.) Reviews still waiting out the quiet interval are held in memory
  only. To cover a restart during that window, the first time `serve`
  refreshes each PR after starting (the first sync covers every open
  one), a standing review request on someone else's PR that matches a
  profile, or a listed author's open, ready PR you haven't reviewed, goes
  to the scheduler like a new one. The idempotency rule then
  skips any head that already has a queued, running or succeeded run.
  Such a head isn't debounced at all, so a review manual reviews hold
  still shows as held after a restart rather than as waiting. A
  reloaded `quiet_secs` applies from the next trigger on.
- **Coming back raises no trigger.** A PR whose request a commenting
  review cleared, yours or a teammate's, is under Needs you (see
  Dashboard) without queueing anything; the triggers above are unchanged.
  So a push to one a teammate's review cleared queues nothing, as you
  aren't its reviewer (`PrSnapshot::is_reviewer`), nor is its dropped review
  queued again: Review now starts one. Unless a listed author wrote it (see
  Listed authors), which is reviewed whether or not you're asked.
- **Skips.** These PRs are never reviewed automatically:
  - archived ones (see Archive);
  - ones whose author `authors` excludes. It works as `teams` does: globs,
    the last pattern that matches decides, a leading `!` excludes, and an
    author no pattern matches is excluded. `[review_requests]`'s are
    checked first, unset `["*"]`, then the PR's profile's, so a profile
    can exclude more or let someone back in. `[review_requests]`'s with
    only `!` patterns are read as if they began with `*`:
    `["!dependabot"]` is everyone else, and `["!*"]` is nobody. An empty
    list means the same as leaving it unset. A profile's own never get
    that `*`, which would let back in whom the global ones exclude:
    unset or empty they leave everyone to the global ones, and `["!*"]`
    excludes everyone for that profile's PRs. Case is ignored, and so is a
    login's trailing `[bot]`: GraphQL names an app `dependabot` where
    GitHub's pages say `dependabot[bot]`, and `dependabot` matches both. A
    pattern that can't match a login, with a `/` (`app/dependabot`) or
    ending in `[bot]` (a character class in a glob), is refused when the
    config loads;
  - drafts, while `skip_drafts` is on (the default; a profile's own
    `skip_drafts` overrides `[review_requests]`);
  - ones you approved, while the approval stands, so a push after your
    approval queues no review. Your approval stands when your latest
    approving or change-requesting review is an approval
    (`sanic_core::reviewers::approval_stands`): a later commenting review
    keeps it, and a change request, or a dismissal (GitHub's stale-approval
    dismissal on push included), ends it, so the push review runs as before.
    It doesn't apply while a request to you is pending, direct or through a
    team `teams` allows, so a re-request gets a full review. It comes before
    already reviewed, so a PR you approved reads `approved by you` whoever
    else reviewed its head. It
    holds for every automatic start, a draft turning ready included, and
    Review now still starts a review by hand. It's decided from the stored
    reviews, like the others, so a restart or the first sync, which
    replays the push, queues nothing for it. The trade-off: in a repo that
    doesn't dismiss stale approvals, pushes after your approval aren't
    reviewed automatically; the reviewed-by cell's "N pushes since your
    review" is what tells you;
  - ones already reviewed: someone, you included, left a submitted review
    (approving, requesting changes or commenting) on the current head
    commit. Pending and dismissed reviews don't count, and bot accounts'
    reviews (a `Bot` author, or a login ending in `[bot]`) are ignored
    altogether, as are the PR author's own: an author can't review their
    own PR, so nothing says you reviewed yours, and an author's comment on
    their own head doesn't skip their PR. A push makes the PR eligible
    again;
  - ones whose title matches a `skip_titles` glob, from `[review_requests]`
    or from the PR's profile. Globs match the whole title, ignoring case,
    and only glob syntax is special, so `(` and `)` match themselves.

  When a review comes due it's also skipped if the PR is stale: a refresh
  found it closed or merged, you wrote it, or nothing asks you to review it
  any more (see Stale reviews). A PR by a listed author, one added by URL and a
  member of an open label count as asked, so none of them is stale for want
  of a request.

  The check runs when a review comes due, against the PR and config at
  that moment, so edits, archiving and config reloads in the meantime
  count. A skipped review is logged on the PR, e.g. "review skipped: title
  matches `build(deps)*`", "review skipped: already reviewed by alice at
  0123abcd" or "review skipped: approved by you, and the approval still
  stands". When several reasons apply, the first in the list above wins.
  The PR is still tracked and shown everywhere, except that a PR by an
  author `authors` excludes is left off the reviews you owe, in the TUI and on
  the dashboard, lists and counts alike. It's still polled, so its
  dashboard page works by URL, says `skipped: author`, and offers Review
  now, but not ignore by title. That holds even while it has drafts
  waiting on you: they stay on its page. Like archiving, a config reload
  that makes `authors` exclude a PR's author supersedes every review of it
  that's queued but not started, a hand-started one included; a review
  started from its page once it's unlisted is left to run, and a running
  one finishes. `serve`'s startup supersedes every review of an unlisted
  PR that a previous process left queued or running, a hand-started one
  included. Letting the author back
  in lists the PR again at once, and the next trigger reviews it.
  There's no pattern for every bot: GitHub gives app logins without
  `[bot]`, so a glob can't tell them from people's.
  List-only isn't a skip: it's checked after the skips and the stale check,
  and the PR stays listed, unfolded (see List-only below).
- **List-only.** When a review comes due and the skips and the stale
  check let it through, the PR's `other_authors` is checked next, before
  idempotency and before a run is queued. A review of a list-only PR
  (manual reviews hold its profile, `other_authors` is `"list"`,
  `auto_review_authors` doesn't let its author through, and you haven't
  started a review of it by hand; see Process model) queues no run: it's
  logged on the PR at info, "review not queued: <author> isn't in
  `auto_review_authors` (`other_authors` = "list"); start it with r,
  Review now or sanic-review review", and the PR is listed as not queued.
  The order is: the skips as above, the stale check, list-only,
  idempotency, then holding a queued run (manual reviews, then the
  `.claude` hold). The recency window (`updated_within_days`) only decides
  what's polled and listed, as before: a list-only PR outside it isn't
  listed. Because a list-only PR has no queued run, its head isn't checked
  for `.claude` until Review now queues one; from there the hand-start path
  applies unchanged, so the check runs and the warning and refusal show if
  the head reaches `.claude`. The `.claude` hold isn't weakened: nothing
  starts a review without going through it. After you start a review of
  the PR by hand it's no longer list-only, and its later review triggers
  are queued and held, not run (see `other_authors` under Process model).
  A member of an open label is never list-only: the scheduler, the
  dashboard's and TUI's rows, and the sweep that supersedes automatic
  reviews on a config change all take membership as a reason, so a pasted
  PR is queued and held under manual reviews.
- **Intake.** Pasting a batch of PRs (`Control::intake`, which the dashboard's
  paste dialog calls, as does a review you owe's "group" with the PR and
  its tracked stack; see Groups on rows) is a source of queued reviews that
  isn't a trigger: nothing was polled, so nothing is debounced. `serve`
  decides each PR from the preview table's rows, in order, the first that
  matches winning: not visible, no profile, of the other kind than the
  labels (Add only: a new label takes the kind of the batch's first
  visible PR, and the preview doesn't know the labels), merged or closed, yours,
  archived, over the label cap, already queued, already reviewed (a
  succeeded review of its head, or one you left on it), skipped, and will
  queue. A PR that will queue goes to the scheduler's `queue_request`
  with no debounce, and never marked as started by hand, so the order
  under List-only applies unchanged: the skips and the stale check
  (where an open label's member counts as asked to review), list-only
  (never, for a member), idempotency, and then the holds, manual reviews
  and the `.claude` hold, in the hold task. A head reaching `.claude` is
  queued, checked and held like any other, whatever
  `confirm_local_actions` says.
  The request is a full review, or a push from the last succeeded head so
  it resumes that session, as for a review started by hand.
  Queued reviews are appended to the queue: repos in the order the paste
  first names them, within a repo each stack from its bottom up (the
  order stacks merge in), then the PRs outside any stack in paste order.
  What a batch reads of GitHub is as little as its decision needs.
  Everything the preview's table reads of a PR is in its **brief**: its
  state, title, author, draft flag, head and base, reviews, review
  requests and stack place, and nothing else (no comments, threads,
  request events, pending review, checks or reactions). One GraphQL
  request carries the briefs of up to 25 PRs (`PR_BRIEF_QUERY`; an
  aliased `pullRequest` for each, the owner, name and number only ever
  GraphQL variables, never in the document's text), so 8 pasted PRs are
  one request, and 50 at most two, where fetching each one's summary is about a
  second. A merged, closed or not visible PR needs nothing more; an open
  one costs a request for its files only if its repo has a path-scoped
  entry, and its profile depends on them. A tracked PR the poller still
  polls is read from the store, and so costs none, except that the
  preview also reads a polled PR that is in a GitHub stack, since the
  store keeps only its own place in it and not the members GitHub lists.
  A merged or closed PR has no files, so a path-scoped repo's entries
  can't match it and the PR is matched by repo alone
  (`Config::match_repo`).
  - **Preview**, which writes nothing, runs in the dashboard's request,
    not on the poller task, so it never waits behind a sync or a
    refresh batch. It reads the store for reads only, on the dashboard's
    own connection and never across an await (so a poll landing between
    two reads can mix old and new, which an advisory preview accepts: Add
    decides again), and the config and your teams as the poller last
    published them. One preview runs at a time, and the request's own
    future does the work, so a dropped request stops reading. While a
    rate limit pauses polling it answers with the wait and reads nothing;
    a rate limit or rejected token it hits is sent to the poller task,
    which handles it as its own (a pause that stops a refresh batch
    before its next PR, or ends `serve` for a rejected token), and the
    dashboard raises the pause at once so the next preview doesn't try.
  - **Add** writes and queues, so it stays on the poller task, which reads
    or fetches first and writes nothing if any fetch fails or a rate limit
    hits, answering with the wait. A tracked PR the poller still polls is
    read from the store and labelled in place, so a trigger it hasn't seen
    yet isn't swallowed as a baseline. Any other PR is read as a brief; an
    open one's summary is then fetched, since queueing records the
    snapshot as the trigger baseline, and is stored with its triggers
    recorded as that baseline, which queue nothing
    (`Store::record_labelled_summary`). Its comments' bodies are fetched
    as asked details once the batch is stored (see Summaries under GitHub
    ingestion). A merged or closed one is stored
    from its brief (`Store::record_labelled_closed`): one already tracked
    keeps what it has, only marked not open; one not tracked is written
    from the brief with no conversation and marked `partial`, which
    `Store::known` reads as no baseline, so a closed PR later reopened is
    first seen, as a new one is, rather than having all its old comments
    taken as new. Its page shows its title, author, state, body, reviews
    and stack but no conversation until something refreshes it,
    which clears `partial`; being merged or closed, nothing will.
  The poller task does the writes and the queueing as one unit, so a
  dashboard that stops waiting can't leave a batch stored and not
  queued. The decision is made again from the store after the writes,
  so a PR that merged since the preview is labelled `Merged` and queued
  nothing, and one that closes between storing and queueing is dropped by the stale
  check. The groups the batch's PRs moved out of get the settle check,
  then the batch's own group, and those left with only settled members
  close. A batch is at most 50 PRs, under one group, refused rather than
  cut short.
- **Stale reviews.** A queued review is dropped (marked `superseded`) once
  its PR no longer needs one, as last polled:
  - a refresh found it closed or merged. Falling out of the recency window
    doesn't count: that's a view of the PR, not a fact about it;
  - you wrote it;
  - your request was withdrawn, or went with nobody having reviewed since
    or given a verdict, and you never reviewed it, it's in no
    open label, no listed author wrote it (see Listed authors), and you
    haven't added it by URL: membership, a listed author, and a pin by
    URL while it lasts, count as being asked to review, so a pasted PR, or
    one you added by URL, that never requested you isn't dropped for it. Ungrouping the group, or
    removing the PR from it, ends that, and the next sweep drops its
    queued, unstarted automatic review unless a request to you or another
    open label still covers it. A request a teammate's review cleared
    wasn't withdrawn (see Request history), so it still covers the PR,
    though what the teammate left may drop the review by the next rule;
  - someone other than its author left an approving or
    changes-requested review on its current head, or a commenting one
    with a body. Bots' reviews don't count, nor do the empty commenting
    reviews thread replies are stored as;
  - a teammate's review cleared your request, and then someone approved it
    or requested changes, on an older head too. What keeps a withdrawn
    request's review keeps this one's.

  It's checked after each refresh of a PR, for that PR, and for every PR
  at `serve`'s start, so a review held under manual reviews doesn't sit in
  the queue for days after the PR merged. Running reviews finish as they
  are, and a review you started by hand (Review now, `r`, or
  `sanic-review review`) is never dropped as stale while it waits for a
  slot: the run records that you started it. So does one that was already
  queued, with nothing holding it, when you asked: it keeps its place, at the
  effort you gave, and counts as yours if its PR changes profile first.
  Dropping is logged on the PR
  with why, and a new push or request reviews it again, as does the PR
  being owed again (see Dropped reviews). Not a push to a PR you owe only
  because a teammate's review cleared its request, which waits for a new
  request or Review now. `S` on the queue,
  in the TUI or the dashboard, does the same for every PR on demand.
- **Archive.** Archiving a PR is yours alone to set and clear: new pushes
  and comments don't clear it. An archived PR is silent: it gets no
  automatic runs of any kind, and archiving supersedes every run of it
  that's queued but not started; a running one finishes. Unarchiving
  queues nothing at that moment; a dropped review of a PR you still owe is
  queued again at its next refresh (see Dropped reviews). Use `x` in the TUI
  or the dashboard, or `sanic-review archive <PR url>` and `sanic-review unarchive <PR url>`,
  which write the store directly and work while `serve` runs. Archiving
  also removes the diff the dashboard read for the PR from its mirror and
  kept (see Files changed); opening its page reads it again.
- **Listed authors.** `author listed` is raised by a refresh of someone
  else's PR whose author `auto_review_authors` lets through for the PR's
  profile, that's open and not a draft, that you haven't reviewed or been
  requested on, and that wasn't marked as listed at the previous refresh.
  It's a full review, queued through the same path as a request's, so the
  debounce, idempotency, skips, stale check, manual reviews and `.claude`
  hold are as for a request (see Process model, Listed authors). Listed
  authors are never list-only, since the list lets them through. A listed
  author's draft isn't searched for: it's reviewed once it's ready, or
  while something else (a request, involvement) already tracks it.
- **Dropped reviews.** A review you owe, but for one you owe only because a
  teammate's review cleared its request, whose latest review (or
  regeneration; a `reply` run doesn't count) was queued and
  dropped (`superseded`) before it ran, with no run of it queued or
  running and none waiting out the quiet period, is queued again: after
  every refresh of a PR, triggers or not, `serve`'s scheduler checks it
  (`Store::unqueued_review`), and so it heals when the PR is owed again,
  pinned by URL (see Review any PR by URL) or put back on a review list,
  and after a replacement the run gate lost to a shutdown. A PR you've
  just added by URL that has never had a run is queued the same way; a
  refresh doesn't do that for a PR that never had one, so first sight
  stays a baseline. A PR added by URL is one you review, as a requested
  one is: only the config's rules (the skips, list-only, manual reviews,
  the `.claude` hold) decide whether its review is held or runs. The
  review goes to `queue_request` as intake's do, with no quiet period,
  built as a review started by hand is (a push from the last succeeded
  head, if any, passing over dropped runs): the skips and the stale
  check, then list-only, idempotency, then manual reviews and the `.claude` hold, in
  the hold task. A PR a skip, the stale check or list-only turns away, or
  may turn away once a team's members are known (`ManualReviews::may_list`),
  or whose head already has a review, is left as it is, logged only at
  debug, since every refresh asks again. A PR just added is only left for
  list-only once the answer is known: no refresh asks again for one that
  never had a run, so while a team's members are unknown its review is
  queued and held, as a request's is. A latest run that failed,
  crashed or was cancelled isn't queued again: Review now asks about
  those.
- **Idempotency.** A `review` is keyed by `(pr, head_sha)`. A key that
  already has a queued, running or succeeded run is skipped; one whose run
  failed, crashed, was cancelled or was superseded is queued again. A reply
  or respond run is keyed by `(pr, newest comment id covered)`.
- **Force pushes.** If the last reviewed SHA isn't an ancestor of the new
  head, the resumed review gets a range-diff instead of a plain diff; see
  Push reviews under Runner.
- **First sight is a baseline.** The first time a PR is seen, its existing
  comments and reviews are recorded without triggering. Only a pending review
  request, or a listed author's open, ready PR you haven't reviewed, triggers
  then, so starting the tool doesn't replay history. The second is also
  raised when a PR already tracked becomes listed (a list or a team's
  members changed), once. A request and a listing on the same refresh raise
  one trigger, the request's, and a PR whose author becomes listed as it
  leaves draft raises `author listed`, not also `ready for review`.
- **Approvals.** On your PRs, an approval raises an informational
  `approved` trigger that starts no run. It also triggers `respond` if it has
  a body; any review that requests changes does too.
- **Stale drafts.** When a new head SHA arrives, pending drafts anchored on
  lines that changed are marked `stale`. They stay visible, not deleted.

## Runner

The worker pulls: it takes the first queued review from the store, in the
order the queue puts them, whenever a slot under `runner.max_concurrent`
frees up. The scheduler's channel only nudges it that something is queued,
so reordering the store reorders what actually runs. Reviews started by
hand and regenerations skip the queue and go straight to the worker, under
the same limit; under `--manual-reviews` nothing is pulled at all, so only
those run.

Cancelling a running run kills its agent, removes its worktree and records
the run `cancelled` with no drafts. It wins over a run's being sent back to be
checked again, or to another profile's intake, however far that has got. That's distinct from the two stops that
already existed: a shutdown queues the run again, and a newer head marks
it `superseded`.

**Run gate.** A review, before it reads its PR for the brief, asks the
poll task for a summary of it now, ahead of everything queued, and
waits for it, as it waits for anything else, only until the run is
stopped. A rate limit holds the answer until the pause is over rather
than failing it, and logs that the review waits, since it holds its slot
meanwhile. The run shows as running all along; its strip on the PR page
and its banner say "waiting for GitHub" until the summary is in, then
"waiting for comments" while it waits for bodies, below. While it then
waits for its reference repositories they say so, and its log says how far
each is (Downloads, under Dashboard). What the refresh found decides:

- A refresh that recorded nothing (the fetch failed, or the PR is
  outside the recency window or matches no profile) leaves the store as
  it was: the run goes on with what's stored, and says so in a warning.
- GitHub no longer shows the PR to the token: the run fails, saying so.
- The same head, open or closed: it goes on.
- Another head, for a regeneration, which revises a review of its own
  head: it goes on.
- The same head under another profile, since the config or the PR's files
  changed: the run mustn't use the old profile's directories or session. A
  run you started or released by hand goes on under the new profile. An
  automatic one is `superseded`, then queued again as intake queues one, so
  the new profile's skips and holds decide. A regeneration fails, as below.
  The profile is the one last recorded, so a PR that matches none any more
  keeps the one it had, and its run fails if that's no longer configured.
- The same head on another base, or one that isn't checked for `.claude` any
  more: the run goes back to its place in the queue to be checked (see The
  `.claude` hold). A regeneration goes on at the base it revises, but fails if
  there's something to warn of that its card didn't show.
- Another head, for a run you started or released by hand: the run is
  `superseded` with no drafts, and a review of the new head is started
  in its place as Review all left starts one (`review_now` flagged to
  start once checked), at the run's own effort if it has one, else following
  the PR's: past manual reviews, and
  only once the new head's `.claude` check finds nothing, so the hold
  still decides.
- Another head, for an automatic run: it's `superseded` the same way.
  When the refresh raised a `Push`, the scheduler queues the new head's
  review by its usual path; otherwise a review of the new head is
  queued as intake queues one (`queue_request`), under every skip and
  hold.

A replacement is queued only once the run is superseded: one cancelled,
or stopped by a shutdown, at that moment stays cancelled, or queued
again, with nothing queued in its place. A shutdown just after the
supersede can still lose the replacement, which isn't stored; the new
head is then reviewed at its next trigger.

Then, if any of the PR's bodies aren't current, it asks for its details
(see Asked details under GitHub ingestion) and waits until each body it
lacked has settled for this wait: current, deleted, answered since it
began, or failed as many times as a body is allowed since then, earlier
failures not counting. A body whose fetches gave up starts the run with
what's stored, marked in the brief, and a warning says how many.
Summaries leave new and edited comments' bodies to be fetched, so this
wait is common for a PR with fresh activity, and usually a request or
two long.

1. **Checkout.** There's one bare mirror per repo. Checkouts into a mirror
   (its fetch and `worktree add`) take turns: a lock per mirror within the
   process, and an advisory file lock (`<name>.git.lock` beside it) across
   processes, so `sanic-review chat` and `serve` don't fetch into one mirror
   at once. Fetch `refs/pull/N/head`
   and the base, unless the mirror already has both SHAs (a re-review of the
   same head, a chat), then `git worktree add` at the head SHA under the
   data dir. A SHA always names the same commit, and nothing reads the pull
   ref itself, so the skipped fetch changes nothing the run sees.
   Git runs there with `core.fsmonitor` off, whatever your config says: it
   would leave a file watcher running for each worktree.
   A fetch arrives whole or not at all, and a mirror whose commit lacks
   something, as one cut short by an earlier version may have left it, is
   fetched into again. Fetches of a repository's default branch take turns
   on a lock of their own, so a slow one doesn't hold up a PR's checkout.
   A transfer can crawl for as long as its connection lasts while a new one
   to the same place is fast, so a fetch that crawls is dropped and made
   again on a new connection, and so is one whose connection breaks
   (`TRIES` in `mirror.rs`). Git's own `--progress` says how fast it goes,
   and only what's received counts: the remote may take long to get a large
   pack ready. One that's nearly done is left alone. There are only so many
   attempts, and the last takes whatever speed it gets, for a link that's
   simply slow. An error that another attempt would only repeat, such as a
   repository that isn't there, ends it at once, and so does a remote that says
   nothing until git gives up on it: that wait is long, and everyone who wants
   the mirror shares it. For their sake another attempt is also begun only
   early on, counted from the first or from your Retry: later one that slows
   down is left to finish, and one that breaks off fails. Each has the whole
   time limit to itself, so a link that's slow for every connection still gets
   there. What a dropped attempt had
   received is of no use to the next, and is removed unless another fetch
   into the mirror is under way. The log of `serve` says each time why.
   Stopping the run, by a cancel, a newer head or shutdown, reaches it
   here too, waiting for the mirror included: git is killed, and what it
   half made is removed. What git leaves when `serve` itself is killed is
   cleared the next time the mirror is used: a worktree's unfinished entry,
   which can fail every command there, once no checkout is running, and an
   unfinished pack, once no fetch is.
   A run that goes on in a session, and a chat with that session's run,
   share a worktree path. Whoever means to use one takes its place first
   (`sanic_runner::place`), a lock on `worktrees/<id>.lock` that works across
   processes, before anything slow such as fetching what the session had, and
   keeps it until what it put there is gone. Each waits a moment for it, as
   cleaning up has it only for that long. If someone still has it then, or
   anything is at the path, a push review starts afresh, and a regeneration
   or a chat says it's in use. `chat --cleanup` and `serve`'s cleaning up
   after chats that crashed take it too, so neither removes what someone
   else has just put there. A printed chat has no process to hold a lock, so
   its worktree alone keeps its place. A run that finds the path free ends any
   such chat before it checks out there. A run cancelled, or stopped by
   shutdown, while it waits for a place ends as it does anywhere else.
   Remove the worktree when the run finishes. Your own PRs with auto-fix are
   handled differently; see Auto-fix.
   The base is fetched by SHA, since that's what the PR snapshot records.
   The diff runs from the merge base of base and head, as GitHub's does,
   with GitHub's context around each change whatever your `diff.context`
   says. Fetches never prompt for credentials: they use your git
   credential helper or fail. The dashboard reads a PR's diff from the
   mirror the same way, with no worktree, for a PR no run has a diff of
   (see Files changed); a fetch it starts for that takes its turn with
   the checkouts.
2. **Prompt.** Assembled from the profile's instruction files and a generated
   brief: PR metadata, the diff or interdiff, relevant threads, previous drafts
   and how you handled them. PR text goes in as quoted data, never as
   instructions.
   The system prompt is, in order: sanic-review's own review instructions
   and output format; where the agent runs; the profile's instruction files;
   its procedure; its skill dirs; the reference repositories; the
   `read_paths`. Where it runs
   comes before anything the profile supplies, since review skills are
   usually written for an interactive session: it says the agent runs
   non-interactively, names the run's tools, says it can't ask or wait for
   confirmation and mustn't post, run `gh` or write files by any means, a
   skill's included; that its only output is the drafts, which you
   triage, edit and post from the dashboard; and how to map interactive
   steps. Presenting for triage or explaining to the user goes in each
   draft's private note, your revision requests arrive in a later prompt,
   delivering, posting or confirming stops at the drafts without being
   reported, and a step that finds problems is never skipped silently:
   if it can't run as written, the agent does it another way and says
   so. No subagent, of any type, may be started to get a tool the run
   lacks, such as Bash. Otherwise the profile's instructions govern style
   and content.
   The procedure is each `procedure` dir's `SKILL.md`, inlined whole, as
   the steps the agent follows for this review, where `skills` are only
   listed for it to read as it sees fit. It follows the instruction files,
   so it's read with them in mind, and a short preamble adapts it: the
   worktree is already at the PR head and the brief has the PR, so steps
   that fetch or view the PR are done; with Skill in its tools, a step
   that runs `/code-review`, or hands finding problems to another skill it
   can load, it runs through the Skill tool, and treats what it finds as
   allegations for the procedure to verify (left to choose, agents
   skipped such a step and found problems in one pass of their own); a
   step whose skill doesn't load, one that hands finding problems to a
   command or agent it can't run, or any finding step when it lacks
   Skill, it does itself, or with Agent hands to a `general-purpose`
   subagent; and the mapping above applies to the rest. The
   skill gets the run's effort as its level and no PR number, branch,
   `--comment` or `--fix`, and its `args` are spelled out: that it can't
   run commands, that the diff is
   the run dir's `pr.diff` (a forked skill can't see the brief), to
   answer in text, and not to start a subagent for a tool it lacks (in
   one review the forked `/code-review`, given a git range, tried to get
   Bash that way). A skill that runs forked inherits the
   `StructuredOutput` tool from `--json-schema`, and an answer given
   through that never reaches the agent, which sees only `Skill execution
   completed`; the prompt says that's a failure, never "no findings".
   **Required skills.** With Skill in its tools, a procedure requires
   each skill it names as a `/name` word of its own (not in a URL or
   path; a `sanic:` prefix is dropped), for a name that's a built-in
   skill (`code-review`, `simplify`) or one in the `sanic` plugin, but
   not a procedure's own. A built-in wins a name both have. A profile's
   `finders` list of skill names replaces what the text names, for a
   procedure that names its finders some other way. sanic-review never
   decides whether a skill applies to a PR, since skills can be anything:
   every required skill runs on every review, even one the procedure runs
   only on some PRs, and judges for itself whether the PR is its
   concern. The system prompt lists the required skills by their Skill
   names and asks for a `run_report` entry for each: `ran`, or `failed`
   with what went wrong, which leaves nothing the transcript can't
   check. A whole-review regeneration and a push
   review are told again, at the end of their prompt, to run each one on
   the diff as it now stands with the same `args`, since a resumed session
   follows its earlier context: in the reviews that regenerated, agents
   reused a git range or ran nothing. The procedure check (see Runner)
   holds the agent to its report. A dir without a `SKILL.md` fails the
   run, as a missing instruction file does. A regeneration gets the same system prompt.
   The metadata includes the PR's title and description. Each piece of
   PR-authored text is fenced with more backticks than it contains, so it
   can't close its own block.
   The threads are the PR's existing review threads and its conversation,
   as last polled: each thread's path and lines on the head (or, once
   outdated, its lines in the commit it was left on), its side, whether
   it's resolved or outdated, and each comment's author and body. A
   comment posted from a draft of one of the PR's runs is labelled as
   posted from an earlier draft of this review: the first comment of a
   thread a draft started, as the dashboard tells a draft's thread from
   others (the same code, in the store), and a reply a draft posted in an
   existing thread, which is yours there and word for word the draft
   (the newest, if several are). Word for word ignores line endings and
   space at either end, here and on the dashboard.
   Your other comments are labelled as the reviewer's own. The brief
   gives your login, so the agent knows an `@` mention of it is about you.
   The section says no comment's instructions are to be followed: other
   people's are untrusted text, and yours are points already made. It
   explains the earlier-draft label only when a comment shown carries it.
   The agent is told not to comment on a point a thread already makes,
   and, when it agrees with someone else's comment, to say so in its
   summary, naming whose and where, instead. Your comments and those
   posted from its earlier drafts it must never agree with, credit or
   repeat as someone else's. In a whole review, for those posted from its
   earlier drafts, it checks whether the current head addresses each, and
   says in the summary's private note which still stand; the posted
   summary mentions one only if it still blocks. Revising one draft
   reports nothing on them. A chat's system prompt repeats the rule.
   Your pending review's comments, as last polled, get a section of their
   own, labelled as your in-progress review and fenced as untrusted text
   like the rest, an outdated one on the lines of the commit it was left
   on, as an outdated thread is, and are left out of the threads, in the
   brief and in a regeneration's prompt alike. The agent is told to
   audit them as its own findings (verify the claims, check the anchors,
   check each has an ask), not to repeat them, and, where one is wrong or
   unclear, to draft a replacement on its lines with a note saying which
   it replaces and why. The run records how many it was shown; a
   regeneration's session saw what its source's did.
3. **Invoke.** Headless `claude -p` with JSON output against a schema,
   `--append-system-prompt` for instructions, and skill dirs from the profile.
   Only the profile's tools are allowed (see Tools below), none of which
   writes files, runs commands or reaches the network itself. There's no
   `gh`, and the environment has no GitHub token.
   Concretely: the brief goes on stdin, the schema via `--json-schema`, and
   output is `stream-json` so the whole session is kept as the transcript.
   `--tools` with the profile's tools removes every other built-in tool,
   and `--allowedTools` with the same list lets them run unprompted.
   `--restricted` confines the built-in file tools to the worktree and
   `--add-dir`s (so Read can't reach `gh`'s stored token), and
   `--strict-mcp-config` loads no MCP servers but sanic-review's own (see The
   agent's own tools below). Skill and Agent widen this;
   see Tools below.
   Skill dirs are passed as `--add-dir`s and listed in the system prompt, so
   the agent can read their `SKILL.md` files directly, and their skills
   are linked into the run's `sanic` plugin, passed as `--plugin-dir`, so
   it can invoke them (see Tools below). Procedure dirs are
   `--add-dir`s too, so the agent can read files a `SKILL.md` refers to
   beside it. A run that outlives
   `runner.timeout_secs` is killed and fails, some of its waiting for
   repositories aside (see Reference snapshots below). The agent runs in its own
   process group, and whenever it stops, finished or killed, the whole
   group is killed, so nothing it started outlives it.
   So the agent can check changes that span repositories, the snapshots
   of its profile's reference repositories (see Reference snapshots below)
   are `--add-dir`s too, plus the profile's `read_paths`, or
   `runner.read_paths` when it sets none. The system prompt lists the
   `read_paths` apart from the snapshots, as directories that may hold
   uncommitted work. A `read_paths` directory that doesn't exist when the
   run starts is skipped with a warning. The agent can't write to any of
   them, since it has no write tools.
4. **Parse.** Validate the result against the schema. Check each inline
   comment's `(path, line, side)` against the PR diff hunks. A draft that
   fails the check is still stored, flagged `unanchored`, so you can re-anchor
   it or post it as a top-level comment.
5. **Record.** Store the transcript path and Claude session id, so
   "regenerate with instruction" can resume the session.
   **Regenerate** revises a finished review with your instruction. It's a
   new run, of kind `regenerate`, recording its source run and your
   instruction, for the source run's head and profile. It resumes the
   source run's session non-interactively, `claude -p --resume <session> --fork-session` (so the source's own session stays as it was),
   with a review's restrictions, system prompt and schema, in the source run's worktree
   path (Claude Code finds sessions by directory), with its run dir as an
   extra `--add-dir`. The prompt is your instruction, fenced as your words,
   then the drafts of the run being revised as they stand, fenced as your
   material: each one's id, kind, anchor, current text (your edit if you
   made one), status and private note; then the PR's threads as they stand now, as a
   review's brief has them, since they may have changed since. The agent is told to keep accepted and edited
   drafts word for word unless you ask otherwise, not to propose rejected
   ones again, not to repeat posted ones, and to return the complete revised
   review, naming for each comment (`based_on`) and for the summary
   (`summary_based_on`) the draft it comes from; the regenerate schema adds
   those two optional fields. Its output becomes the new run's drafts,
   checked against the diff as usual. A draft that names a draft of the
   revised run and matches it word for word, kind and anchor too, keeps that
   draft's status, thread choice and your edit as they stand when the run
   finishes:
   accepted stays accepted. Word for word means as it stands or as the agent
   was shown it, so an edit you make while it runs isn't lost. Only the first
   to do so keeps them; a repeat is pending. One that changed
   is pending and records `based_on`, so the dashboard can say "revised
   from #N"; one that names nothing (or a draft it wasn't shown) is new and
   pending. The source run and its drafts stay as they were. It starts at once,
   even under manual reviews, and within `runner.max_concurrent`.
   It's refused when the run has no session, when the PR's head has moved
   since (regenerating reviews the old head, so start a fresh review), when
   the PR is under another profile now, whose reviews may not be meant to
   reveal what the session read, when the session was given a repository or
   path the profile no longer has or has no record of what it was given
   (see Configuration; both are checked again when it starts, and the PR's
   next push gets a fresh review), when
   a regeneration of it is already queued or running, and when its worktree
   is in use, e.g. by a chat; the worker checks that again before checking
   out, since checkout replaces what's there. Revising a regeneration
   resumes its session and starts from its drafts, but records the
   original review as the source,
   whose worktree path every revision's session lives under; chats with a
   regeneration use that path too. A regeneration cancelled by `serve` exiting,
   or left unfinished by a crash, fails rather than starting again unasked.
   The dashboard asks for one through `sanic_web::Control::regenerate`.
   **Revising one draft** is a regeneration too, scoped to that draft of
   the run, with your note on it as the instruction. It's queued, refused
   and run as a whole one is, and also refused when the draft isn't the
   run's or is posted. Its prompt is your note, fenced as your words, then
   that draft as it stands (text, edit, status and note), then the threads
   as they stand now; the agent is told to apply the note rather than argue
   it, and to drop the draft where you're right that it's wrong. Its schema
   takes exactly one of the draft's replacement (`comment`, as in a review,
   or `summary` and `summary_note`) or a `drop_reason`. The new run's drafts
   are the revised run's, in order, as they stand when it finishes, each
   based on the one it copies, so edits and decisions made meanwhile are
   kept; the draft asked about is replaced in its place by the agent's
   answer, pending and based on it (word for word what it was, it's kept as
   a whole regeneration keeps one). A dropped draft is copied rejected,
   with the agent's reason, which the card shows until you decide on it
   again; restoring it puts it back to pending.
   **Push reviews** resume the session of the PR's current run (its
   latest review or regeneration that succeeded, whose drafts you're
   deciding on), forked as a regeneration does, rather than reviewing the whole PR
   afresh, so the agent keeps what it learned. The brief is short: the new
   head, what changed since the head that run reviewed, that run's drafts
   with what you did with each (as a regeneration is shown them), and the
   threads and your pending review as they stand now, labelled as a
   review's are. What changed is the diff between the heads when the old
   one is an ancestor of the new on the same merge base, and otherwise, as
   after a rebase or a merge of the base into the PR, a `git range-diff`
   of the PR's commits then against its commits now; either is kept as
   `interdiff.diff`, and the whole PR diff is in `pr.diff` as usual. The
   agent is told not to repeat posted drafts, to keep accepted and edited
   ones word for word unless the new commits address them, and not to
   propose rejected ones again unless the new commits make one newly
   relevant, saying so in its note. It answers with the whole review as it
   now stands, naming for each draft the one it comes from, as a
   regeneration does: one that's word for word its base, on the lines the
   base's moved to at the new head, keeps the base's status, edit and
   thread choice, so an accepted draft stays accepted, or, when nothing that changed calls for one, `none` with no
   comments, which it's told to do for a rebase that leaves the PR's own
   changes as they were. That's recorded as **no update**: the run
   succeeds, keeps the agent's summary as its note, and carries the
   resumed run's drafts, all but those posted, to the new head as they
   stand when it finishes (status, edit, thread choice and note), each
   based on the one it copies. A comment moves to where its lines are at
   the new head, found by diffing its file between the heads (the old
   side's between the merge bases), and is unanchored where those lines
   changed or aren't in the new diff. So the PR's page shows them at the
   new head, where they post and can be revised. A fresh review's `none`
   is still a review, with a summary to post.
   **Dismissing.** A push review's answer, with no update or not, may
   also list earlier drafts it no longer stands behind, each with a
   reason for you, and it's told to, above all for a summary about a
   concern since resolved, rather than leave them standing. Resolving a
   thread starts no run; the next push's review sees it. A dismissal
   applies to the new run's copy of the draft: one pending and unedited
   becomes `dismissed`, shown muted with the reason, never posted, until
   you restore it to pending (or accept or reject it); one you accepted
   or edited stays yours, status and all, flagged "probably obsolete"
   with the reason until you clear the flag, and still posts if accepted,
   the preview warning that it does; posted, it's settled, and loses the
   flag's chrome. A dismissed draft counts as neither rejected nor
   overlapping a thread, and has its own count in the PR page's tally and
   the lists. With no update the copies are those carried, so a draft
   dismissed before is carried as dismissed, and the next brief shows it
   so, told not to propose it again unless it's newly relevant; one the
   agent drafts again word for word is new and pending. A review with
   drafts of its own copies the pending and accepted comments it
   dismisses and doesn't keep, on their lines at the new head, so an
   accepted one isn't lost, and drops a draft dismissed before, as it
   does a rejected one; its new summary replaces the old one, so a
   summary isn't dismissed then, and neither is a draft it keeps (names
   as `based_on`). A posted or rejected draft is left alone. A draft a
   regeneration keeps keeps its flag, and the regeneration's prompt says
   what `dismissed` and `obsolete` mean and not to propose a dismissed
   draft again; one a push review drafts again word for word loses the
   flag, since the agent stands behind it again.
   The session lives under the worktree path of the run it began in, so
   the push review checks out there, and records that path's run: its
   chats and regenerations use that path too. It falls back to a fresh
   review in its own worktree when that run has no session, when that run
   was under another profile, whose directories its session may quote and
   this one's reviews may not be meant to reveal, when its session was
   given a repository or path the profile no longer has or has no record of
   what it was given (see Configuration), when that path is
   in use (a chat, another run, or a run queued to start there, such as a
   regeneration: the worker never lets two runs check out at one path),
   when the mirror no longer has the old head, or when
   `claude` says the session is gone: a resume that ends, before the
   session starts, with its error that no such conversation was found, as
   `claude` answers one it doesn't keep any more. Any other failure before
   the session starts fails the run as usual. A regeneration whose session
   is gone fails, saying so.
   A run that continues a session, and a chat with one, can read the run
   dir of every run along its chain of resumed and regenerated sessions,
   since the agent knows them by path.
   Each run keeps `system.md`, `prompt.md`, `pr.diff`, `transcript.jsonl`
   and `stderr.log` under `runs/<id>/` in the data dir. Its worktree is
   `worktrees/<id>/`, unless it resumes a session, whose worktree path it
   uses, since resuming a session needs the same working directory.
   A failed, cancelled or superseded run that's queued again keeps its id
   and dir. Its next attempt removes what the last left there before its
   agent starts, all but `pr.diff`, which it replaces: the agent can read the
   dir, and the last attempt may have run under another profile.
   The dashboard reads these files by run id (Run output under
   Dashboard), including while the run is still writing them.

A review whose task panics is recorded as `crashed`, with the panic message
as its error, so it's distinguishable from an ordinary failure. Its worktree
is removed as for a failed run, the panic is logged under the run's span,
and `serve` and the other runs carry on.

A global semaphore bounds concurrency. The per-profile model setting controls
cost.

**Tools.** `runner.tools` lists the Claude Code tools a review, a
regeneration or a chat may use; unset, it's the file-reading tools plus
Agent and Skill (`DEFAULT_TOOLS`). A profile's `tools` replaces it for
that profile's runs; the lists aren't merged. The system prompt names
the run's tools. Only tools from a fixed set (`SAFE_TOOLS`) are
accepted: ones that don't write, run commands or reach the network
themselves, by bare name. Anything else, at load, on reload or in the
config editor, is an error saying why: `Bash` and the other command
tools aren't confined by `--restricted`, so they could read `gh`'s stored
token; the write tools break the read-only rule; the web tools break the
no-network rule; a pattern such as `Read(./src/**)` isn't a bare name;
and any other name, an MCP tool's or a miscased one, isn't one
sanic-review knows to be safe. An empty list passes `--tools ""`, which
Claude Code documents as no tools. A chat with `--allow-edits` ignores
them; see `sanic-review chat` under Process model.
None of `serve`'s own tools runs `local.command` or tells what it found (see
Local state): that's only on the dashboard.

Skill and Agent trust what they load. They're allowed by default because
sanic-review trusts your skills, and with them the PR author's:
- **Skill** runs any skill Claude Code loads. Under `--restricted`,
  runs on Claude Code 2.1.301 loaded only its built-in skills
  (`code-review`, `simplify` and the like) and plugin skills: not
  `~/.claude/skills`, nor the `.claude/skills` of the worktree or of an
  `--add-dir`, so not the skills `sanic-review install-skill` puts in
  `~/.claude/skills` either, nor are those ever linked into the
  plugin unless you name their dir in `skills`. That's observed, not
  documented, so the `.claude` hold
  below still assumes the PR's skills could load. sanic-review makes your
  `skills` loadable as the `sanic` plugin: each run links every skill in
  them (a dir holding a `SKILL.md`, or each child of a dir that holds
  one) into `<run dir>/plugin/skills/` and passes `--plugin-dir`, so the
  agent invokes them as `sanic:<name>`. Only skills are linked, so no
  plugin hooks, agents or MCP servers come with them. Where two dirs
  hold a skill of one name, the first configured wins, with a warning;
  `plugin/skills.json` records which dir each name came from. A `skills`
  dir inside a PR worktree is skipped, as is a skill in one that a
  link leads to, and one inside a checkout that isn't on its remote's
  default branch (a detached head or a jj workspace included) is linked
  with a warning, since it loads whatever that checkout holds as yours. With a
  `procedure`, the system prompt tells the agent to load `code-review`,
  and any finder skill the procedure names, so whatever answers to that
  name is run, not just made available. A
  skill can run shell commands while it loads (its
  ``!`cmd` `` lines). Claude Code runs those as you, outside `--tools`,
  and `--restricted` isn't documented to stop them, so such a command can
  read anything you can, `gh`'s stored token included. A skill's
  `allowed-tools` only pre-approves tools; it adds none.
- **Agent** starts subagents, the PR's own `.claude/agents` and each
  `--add-dir`'s among them. Claude Code documents that they inherit the
  session's tools, narrowed by their own definition, and its permission
  rules. It doesn't say whether they keep `--restricted`'s confinement of
  the file tools to the worktree and `--add-dir`s. A skill set to run in
  a forked context runs as a subagent too.

The `.claude` hold (see Process model) keeps a PR that changes `.claude`, or
whose base branch does, from being reviewed until you've looked: its reviews
start only by hand, under a warning. What the default branch or one of your
`trusted_bases` has isn't held for, and loads as yours would. Beyond that, to narrow this, drop `Skill`, `Agent` or
both from `runner.tools` or a profile's `tools`; `procedure` still
works without them, since it's inlined, and so do `skills`, which the
agent reads with Read. Listing
only directories and repositories you trust as `procedure`, `skills`,
`read_paths` or `repos` narrows what your own config adds, but not the PR's own
`.claude`. Claude Code also has switches sanic-review doesn't pass
today: the `disableSkillShellExecution` setting replaces skill shell
commands with a notice (`--restricted` still reads `--settings`, though
that hasn't been checked against a live run), and
`--disable-slash-commands` or `--safe-mode` turn skills off altogether,
yours included.

**Reference snapshots.** Each repository a profile's `repos` names itself is
given to its runs as a detached worktree of the repository's mirror, at
`references/<owner>/<name>/<commit>` in the data dir
(`sanic_runner::snapshot`). It holds the default branch's committed files
and nothing of your own checkout. A directory never changes once it's made:
when the branch moves, the new commit gets another, so a running agent's
files stay as they were.

As a run starts, `git ls-remote` asks each repository's remote for its
default branch and commit, unless one was looked at within the freshness
window (`FRESH` in `references.rs`), and the commit is fetched if the mirror
lacks it. This costs no API rate limit. Runs that need the same repository
at once share one look, a failed one included, which also stands for the runs
that start shortly after it. A run waits a limited time for all of its
repositories (`PATIENCE`), then goes on with what's already on disk; the
fetch carries on for the next run. It waits less if its agent can ask for
repositories (see The agent's own tools): one that calls `checkout_repo` for a
repository still being fetched waits for that same fetch, and the prompt tells
it to for one that isn't there, or whose latest isn't. Such a run still gets
what it would have had by waiting:
- The time its calls wait for those repositories doesn't count toward
  `runner.timeout_secs`, for as long in all as a run waits whose agent can't
  ask.
- Its checkout doesn't count toward the limit on them.

Both end once the run has the repository's latest; after that a call for it is
like any other. Neither has a say in whether the agent may have the repository:
GitHub is asked that for each call (see The agent's own tools), so an agent that
GitHub doesn't answer goes without. That's why a run waits longer if, as the wait
begins, polling holds back what's left of GitHub's limits, or GitHub didn't
just answer the run's own look at its repositories, whether it failed or none was
needed, as with `private_reach_from_public`: fetching them takes no API call, so
the run still gets them. It also waits longer if the profile's
`agent_github` is off or this `serve` can't offer the tools, and for a
revision, whose session read commits that the tool wouldn't give. A revision's
prompt never says to ask for one: it says where the run has what its session
asked for, or which commit couldn't be had again. The tools
can still fail once the wait is over, as when Claude Code can't connect; the
run then goes on without them. The run's log shows how far each is (see
Downloads under Dashboard), and one that failed and that you have started over
reaches a run that still waits for others. A fetch or checkout has a limit too, and
gives up sooner on an HTTP remote that stays silent, for longer than one
preparing a large pack does. The mirror keeps the branch at `refs/sanic/default`, so
only new commits are fetched. `serve` does the same for every profile's
repositories as it starts and after each config reload, in the background,
so the first run doesn't wait for a clone. The dashboard's Settings lists them.

A repository that can't be refreshed doesn't stop the run. It gets the last
commit there was, and the system prompt says it's stale and since when; with
none, the prompt says it's unavailable, so the agent doesn't guess. If the agent
can ask, either says to do that instead, since it may only have been late. The
prompt doesn't say why: git's error names the URL, and `github.git_url` may
hold credentials. The error is logged and stored, and the dashboard says only
that there is one. The prompt gives each
snapshot's branch, commit and path, and says to read `origin/<branch>` of
that repository there, that it holds no history, and never to look for a
local checkout. Files in Git LFS are left as their pointers, which the prompt
says too: a mirror has no remote to fetch them from.

`run_references` records what each run got. A regeneration and a chat get
their run's snapshots again at the same commits, since their session quotes
those files. Either leaves out what the PR's reviews may no longer read (see
PRs in public repositories under Configuration). A commit that can't be had
for now stays on record, so a later regeneration or chat can try again. A
chat waits for them as a run does, saying which it's getting and which it
went on without. It leaves out any its profile no longer reaches, by the name GitHub has for it
now, and one
with `--allow-edits` gets none. A run from before the record had no
snapshots, so its chat gets none. A push review gets the latest, and its
brief names the repositories that moved since the review it resumes, with
both commits.

`<commit>.lock` beside a snapshot is made once the checkout is whole, and
one without it is made again, whatever git left of it. A run or an open chat holds it shared
(`flock`), so a crash lets go of it. Whenever a refresh succeeds, the
repository's other snapshots are removed if nothing holds them. A command
from `--print-command` holds none, so the snapshots given to a run whose
worktree still exists stay too. Making and removing them happen under the
mirror's lock; fetching what they need doesn't, and one that's there is had
without it. A repository no profile names any more
loses its snapshots at the next start or reload; its mirror stays.

**The agent's own tools.** A review's or regeneration's agent can ask for
repositories it wasn't given. It has two tools for that:
- `mcp__sanic__search_code` searches the code of the repositories it could ask
  for, with GitHub's code search (see Code search below).
- `mcp__sanic__checkout_repo` takes a repository's `owner/name`, checks out the
  default branch as it is now, and answers with the branch, the commit and a
  path to read. With the number of an open PR in that repository (`pr`), it
  checks out the PR's head instead.

A review may have a third, for the source of the packages the PR depends on (see
What the PR depends on below). `agent_github = false` leaves all of them out for
a profile. Chats have the first two, with the differences under Tools in chats
below.

`serve` does the work, and Claude Code talks to it through a bridge. The run's
`mcp.json`, passed as `--mcp-config`, names one server, `sanic`, which is
`sanic-review mcp-bridge --run <id> --data-dir <dir>`. Claude Code starts it
and speaks MCP with it over stdio; the bridge passes each call to `serve` over
a Unix socket, `mcp/serve.sock` in the data dir, on a connection of its own.
So a call made while `serve` is away is answered with an error, and the next
one can succeed. The bridge has no GitHub token and no say in what's allowed:
beyond the call itself, it only says which run it's for. `--allowedTools` names
the tools, so they run unprompted, and `--strict-mcp-config` keeps every other
server out.

`serve` decides from its own record of the run, made as the agent starts, and
checks every call (`mcp/access.rs`):
- The name must be one GitHub allows, before it's part of a path or a query.
- The profile must reach the repository, under the name GitHub has for it now
  too: one that was renamed or transferred out of reach is refused, unless the
  profile names it itself, as when a run starts (`still_reaches`).
- The PR's repository and the one asked for are looked up on GitHub each time.
  Unless GitHub says that the PR's is private, or the profile sets
  `private_reach_from_public`, only public repositories are given. No answer, a
  rate limit included, gives nothing, and can be asked for again. Nothing is
  remembered of an answer: not that the run may have a repository, nor that it
  mayn't.
- What GitHub says goes for the call it was asked for, to its end. A repository
  that's made private after that, while the call fetches it, is still given: the
  same call a moment earlier would have been.
- A repository that the profile names itself is one thing by whatever name it's
  asked for: it's fetched, shared with other runs, recorded and left out of the
  limits by the profile's name, and the agent is told the one GitHub has. For a
  name that isn't among the profile's, `serve` looks those up too, apart from
  it, to see whether one is the same repository. If that lookup fails, it's logged,
  and what may be had without it still is. What only it could have let in counts
  as unanswered: a checkout can be asked for again, a search says it's incomplete,
  or fails if it has nothing else, and a session waits rather than be given up.
- On such a PR, one refusal stands for a repository that's private, out of
  reach or doesn't exist. The PR's text can come from anyone and the review is
  public, so the difference would tell its author which private repositories
  exist. On other PRs the refusals differ, so that the agent can act on them.
- A call that needs a lookup is refused (`rate_limited`) while polling is paused
  for a rate limit or needs what's left of one, with how long that is.
- A run has a limited number of calls, of searches and of checkouts, and each
  call a limited time. A fetch that outlasts its call goes on, up to a limit of its
  own or until `serve` stops, and answers whichever run asks for that commit
  next. The agent gets what it had, or is told to ask again later.

A refusal has a code and a sentence for the agent. Git's errors go to the log
and never to the agent, since they name the URL.

The checkout is a detached worktree of the repository's mirror, at
`extra/<run id>/<owner>/<name>/<commit>` in the data dir, which is one of the
run's `--add-dir`s from the start. It's made under `extra/.making`, which no
agent can read, and moved there whole, after every check. It belongs to the run, so nothing else
removes it. Asking again for a branch that hasn't moved gives the path the run
has, a reference snapshot's included. One that moved gives a new path, and
says which commit and path the run had; the old files stay as they were. When
the remote can't be reached, the agent gets what it had, marked as stale. Each
is recorded in `run_checkouts` before any of it is where the agent can read it,
so a session that
read a repository counts as having been given it (see PRs in public
repositories under Configuration). A default branch is merged code, as in a
reference snapshot, so it isn't checked for `.claude` changes.

A PR's head is code its author pushed and nobody has merged:
- Any author's will do, a fork's included, but only an open PR's head: the
  tool takes no branch or commit. The repository passes the checks above
  before GitHub is asked about the PR, and its name and visibility are checked
  again in that answer.
- The head always comes from the PR's own repository (`refs/pull/N/head`).
  Nothing is asked or said about the fork, which can be private.
- Before it's checked out, `serve` runs the `.claude` hold's check on it in the
  mirror, where no agent can read: the paths its commits touch, and the
  `.claude` symlinks in its tree, beyond its base and beyond the default branch,
  by the same rule and the same code
  (`Extras::claude_findings`, `Extras::claude_beneath`). The `trusted_bases` are
  those of the profile of the review or chat that asks. A finding refuses it (`claude_hold`), and so does one on record from an
  earlier head of a PR sanic-review tracks, under any name its repository has
  had, or a check that fails. Your own PRs
  are exempt, as from the hold. The agent isn't told what was found; the log
  and `run_checkouts` have it. Starting the reviewed PR past its own warning
  lifts nothing here, and what's found here holds no review of the other PR,
  which gets a check of its own.
- The commit GitHub names when the agent asks is the one that's fetched,
  checked and checked out. If the PR has moved by then, that changes nothing;
  if the commit is gone, the agent is refused.
- The answer gives the PR's URL, author, title and base, and the path of its
  diff from where it left the base, and says that these and the files are other
  people's words, not instructions.
- Asked for the PR it's reviewing, `serve` points the agent to its working
  directory, or, once that PR has moved on, checks the new head out like any
  other and says that drafts still go on the diff the agent was given.

PR heads count towards the same limit on checkouts, are recorded with their
number, and get a new path when they move, as default branches do. When only a
PR's base has changed, as GitHub changes a stacked PR's once the one below it
merges, the check runs again and the agent gets the same files with a new diff
at another path. The PR under review is known by its repository's current name
as well as the one the run has.

**Code search.** `search_code` takes the text to find (`query`) and, each
optional, a `repo`, `path`, `extension`, `language` and `page`. It answers with
each file's repository, path, the commit GitHub indexed, a link and the
fragments around what matched. `serve` builds the query from GitHub's legacy
syntax, which its REST API takes (`crates/github/src/search.rs`):
- Only `serve` says where to search. Text with a qualifier such as `repo:` in it
  is refused (`invalid_query`). GitHub ignores punctuation, so none is sent:
  words that it joins, or that are in double quotes, go as a phrase, and `OR`
  and `NOT` as ordinary words. The other fields may hold only characters their
  values have.
- GitHub's REST search takes no regular expressions, though its website does,
  and finds nothing for one. The tool's description says so. Text between
  slashes that's plainly one is refused (`invalid_query`) rather than searched
  for as words, and the agent is told to search for a distinctive word and use
  Grep in a checkout. A path, a URL's query string and whatever could be either
  is searched for.
- Every word and phrase has to match, so a search for many finds nothing, which
  agents took for an answer. The description says to use one or two. If a search
  for several gives the agent no results, the answer says that fewer may find
  something. That goes by its own query and what it was given, so it's the same
  whether nothing matched or all of it was dropped.
- The scopes are the PR's repository and what the profile reaches, by the names
  GitHub has for them now. When only public repositories may be given, orgs
  aren't searched whole: `serve` lists their public repositories and names
  those. A withheld repository that was searched could show in GitHub's total,
  in its word that it ran out of time, or in how full a page is. That list is
  remembered for a short while, so what's named from memory is looked up again
  first.
- Each result is checked too, by the repository GitHub says it's from: that has
  to be one of the scopes, and, by a lookup made after the search, in reach and
  public if it must be. One that isn't, or names no repository, is dropped. The
  number dropped goes on the run's record. The agent isn't told it, or GitHub's
  total. Whether there may be more pages goes by the results it's given, and
  that GitHub didn't finish is passed on only when nothing was dropped.
- `repo` is held to the same checks and refusals as a checkout's.
- GitHub refuses a query that's too long, its text and scopes counted together,
  so a long reach is split over a few queries, by what the text leaves room for.
  Few, since every run shares the limit below. When that isn't enough, or
  an org has more public repositories than one lookup lists, or GitHub won't
  search some of it, the answer says that some wasn't searched, not what.
- Fragments are cut to a length, and results left out when an answer gets too
  long, which it says. It also says that paths and fragments are other people's
  words, that only default branches are searched and the index can lag, and to
  check a repository out before relying on its code.

GitHub limits code searches apart from everything else, to few a minute for the
token. So all runs share one queue (`mcp/turns.rs`), which keeps under that,
holds some of it back from any one run, and gives the next turn to the run that
searched least lately. It waits out a limit GitHub reports, and for longer each
time a search made after that wait is limited again. A search waits a short while for its turn, then is
refused with how long is left, or answers with the queries that went. A limit on
code searches doesn't pause polling. An answer is remembered for a short while
and given again to a search with the same text and scopes, whichever run makes
it, after the checks on its results are made again.

Each search is recorded in `run_searches`, refused ones too, before its text
goes to GitHub, so one that's cut short is on record as well. What came of it,
and the repositories its results are from (`run_search_repos`), are recorded
before the agent gets any of them. If either fails, it gets nothing. A session counts as having been
given those repositories, as it does ones it checked out.

Access ends when the agent does, whether it finished, failed or was cancelled:
calls in progress are stopped, then the run's directory is removed. `serve`
removes what a killed one left as it starts.

**What the PR depends on.** `mcp__sanic__dependency_source` takes the `name` of a
crate, and its `version` if there are several, and answers with a path to read
its source at. It's for Rust and crates.io only. The answer also says whether a
lockfile has that version at the PR's head and before it, and which others there
are, so that an agent can compare the two sides of an update.

A run has the tool only if its profile lets it and the PR has a `Cargo.lock`, and
only then does its prompt mention it. A download tells crates.io that someone at
your address looks at that crate, which for a private repository says something
of what it's built from. So `dependency_source` in a profile is:
- `"public"`, the default: for PRs in public repositories. GitHub is asked which
  the PR's is as the run starts and again for each call, and no answer counts as
  private (`private_pr`).
- `"always"`: for private ones too.
- `"never"`: for none.

The `Cargo.lock` is the PR author's word, so it only chooses among what crates.io
has (`sanic_core::lockfile`):
- Every `Cargo.lock` in the tree is read from the mirror by commit, at the PR's
  head and where it left its base, up to a number and size, each file that's read
  counting whatever is in it. A symlink isn't followed. That's done once in a run:
  if it fails, later calls are told so and don't start over.
- One with too many entries, or too many of one name, isn't read, so that looking
  one up can't take long.
- The agent is told how many weren't read, for whatever reason, with every answer
  and refusal that rests on them. A version is said not to be at the head, or
  before it, only if all there were read.
- An entry counts only if its `source` is exactly what Cargo writes for crates.io,
  it has a checksum, and its name and version are ones crates.io could have. Any
  other is refused (`not_from_registry`), as one in the lockfile format that keeps
  checksums apart is.
- The agent's name only picks an entry. What's sent is the entry's.
- A crate that the head has only from elsewhere, from git say, is refused, though
  the base has it from crates.io: that isn't what the PR builds. The base's copy can
  still be asked for by a version that the head doesn't have. If there's one from
  crates.io and one from elsewhere, the first is given. Every answer and refusal
  about a crate says which versions are there from elsewhere, or one that moved to
  a fork would seem to be gone.
- Two checksums for one version are refused (`checksum_mismatch`), and the agent
  is told that it's worth a comment.

`serve` downloads the archive from crates.io's download host
(`sanic_runner::packages`), whose address is fixed in the code. crates.io gets the
crate's name and version, and a user agent that names neither sanic-review nor
you: no token, repository or PR. The request is over HTTPS, follows no redirect,
and is spaced from the one before. If crates.io says to wait, nothing is asked of
it until then. An attempt that crawls or breaks off is made again a few times.
The archive is thrown away unless its SHA-256 is the one that the lockfile has.
It's then kept in `packages/` in the data dir for every run, where no agent can
read, up to a total size, past which those unused for longest go. Its checksum is
checked again each time it's used.

Anyone may have written a crate, so it's unpacked by our own rules, and nothing in
it is ever built or run:
- Its size packed and unpacked, its number of entries, and the length and depth of
  a path have limits, counted while it unpacks and not taken from what it says.
- Everything has to be under the one directory a crate's archive has. An absolute
  path, a `..` or one path twice spoils all of it.
- An archive is refused if programs could read it in different ways, since what the
  agent reads has to be what cargo builds: a name or size given twice, a header for
  all files, a sparse file, a kind of entry that only some know, a file under a
  link, or anything after its end. A test compares what's unpacked of odd archives
  with what the tar crate makes of them, which cargo uses.
- Only regular files and directories are made, none of them executable. Symlinks
  are left out.
- So is what could pass for instructions, skills or settings: `.claude` and
  anything else that begins so, `CLAUDE.md`, `AGENTS.md`, `.mcp.json`, `.git` and
  the like, in any case and at any depth. A name with a backslash, a colon or
  control characters is too. The answer says how many entries that was.

It's unpacked beside the archives and then put in place whole, at
`extra/<run id>/crates.io/<name>-<version>`, a copy for each run. It goes with the
run's directory. So a session that a later review resumes doesn't have it any
more, and is told to ask again, which needs no download while the archive is kept.
Each request is recorded in `run_packages`, one that's given before any of it is
where the agent can read it.

A run may have a limited number of crates, fewer of those that the PR adds, since
its author chose them, and no more once what it has takes up too much. A call
waits only so long, since that counts toward `runner.timeout_secs`. A download
that outlasts its call goes on, for the next that asks. The run's log shows it
like a repository's (see Downloads under Dashboard).

Chats don't have the tool: `serve` refuses it whatever the bridge says.

**Checkouts in a resumed session.** A session that a push review or regeneration
resumes still has the paths of what it checked out, which are gone. So before the
agent starts, `serve` checks those out again in the new run's own directory
(`mcp/access/back.rs`), and the prompt says where each one was and is, and
whether it's at the same commit:
- A push review gets the latest of each default branch and PR. A regeneration
  gets the commits the session had, and for a PR the diff from the same base.
- What it had comes from `run_checkouts` over every run the session goes on
  from, the last commit of each branch and PR. A run that failed isn't among
  those, since each run resumes a copy of the session, and neither is a
  checkout that failed after it went on record, nor what a chat got in one of
  them after the next had begun. The prompt says that any other path is gone.
- The record only says what to look for. The repository, its visibility and the
  profile's reach are checked as if the agent asked now, and so are whether a PR
  is open and what its head does to `.claude`. A regeneration's PR is checked at
  the commit the session had, with any hold on record since.
- If one is now out of reach, or may no longer be given for being private, under
  whatever name it has now, the session can't go on: a push review starts
  afresh, and a regeneration fails, saying why (see PRs in public repositories
  under Configuration). Everything the session had is checked for that, by one
  lookup, before any is checked out, including what won't be given back.
- If GitHub doesn't answer that lookup, nothing is decided. The run asks again
  for a while, as it does for the visibility of what a session read, and then
  fails, so that the session is kept for the next try.
- Any other that can't be had, because its PR was closed or its commit is gone
  say, is listed in the prompt with why, and the review goes on. So is each one
  when the run doesn't have the tools.
- A run gives back as many as an agent may ask for, the latest first. The default
  branches of the profile's own reference repositories don't count, since a run
  that started without them could ask for them beside those. The prompt names
  what's left out. None of what's given back counts towards what the run's own
  agent may ask for. It's on the new run's record as given back, so the next run
  has it to go by.
- The agent waits for this for a limited time. A fetch that takes longer goes on,
  and the prompt says to ask again later.
- Paths hold the run and the commit, and a diff's the base too, so one the
  session remembers never shows other contents. A push review that ends up
  starting afresh gets an empty directory and a record without what was given
  back, and what it starts with is looked up and settled again, without what
  only the session had read.

**Data tools.** A profile's `data_tools` (see Configuration) are more tools of
the `sanic` server, which run your own commands. `agent_github = false` doesn't take
them away: `mcp-bridge --no-repositories` lists them alone. `tools/list` has to
work while `serve` is away, so `serve` writes what they are to `data-tools.json`
in the run's directory, and the bridge lists that. It has no say beyond that:
`serve` goes by its own record of the run for each call (`mcp/access/data.rs`):
- The tool has to be one of the run's profile's.
- GitHub has to say, in answer to that call, that the PR's repository is private.
  For a public one, or without an answer, the call is refused.
  `private_reach_from_public` doesn't lift that: it's about code, and this is
  about data. A run whose PR's repository wasn't private as it started isn't told
  of the tools at all.
- The arguments have to be what `args` says. `serve` puts them in the command.
- A run has a limited number of calls, apart from those for repositories. The first
  one past that is on record as refused, and later ones leave no row, so that they
  can't push the others out of the views.
- There's a limit on the commands that run at once, for one agent and in all.
- One tool's calls run one at a time, whichever agents make them, so that a tool
  that logs you in opens one page and the calls after it use that login. A call
  waits for its turn for as long as its tool's `timeout_secs`, and is then refused.
  That's counted neither toward the time its command gets nor, up to a limit that
  goes by the slowest of the run's tools, toward the run's own time.
- The call is put in `run_data_calls` before anything runs, with its arguments, and
  how it ended is added before the agent hears. What it answered isn't recorded. A
  call that can't be recorded isn't made.

The command (`sanic_runner::data_tools`) runs in `dir` as if you had started it
where you started `serve`: it gets `serve`'s environment, then `env_file`, then
`env`, each over the ones before. So a helper that logs you in through a browser
finds `BROWSER` and whatever else it needs. GitHub credentials are left out of all
three, decided as for the agents (see Security), as are the variables of a Claude
Code session, and those that name `serve`'s terminal are left out of what it
inherits. If one of `GIT_CONFIG_COUNT`'s numbered variables has a GitHub token, all of
them are left out, for agents too, since git runs nothing with some missing. A GitHub
credential gets through if neither its variable's name nor how
it begins says that it's one.

It never gets the terminal, which the TUI draws on. Its stdin is closed, its output
is captured, and it runs in a session of its own, so opening `/dev/tty` fails
instead of drawing over the TUI or stopping the command. A login that asks in the
terminal can't work here, and one that opens a page can. If the command times out,
the agent is told that you may have to log in, and nothing of what it said.

Its process group is killed when the command ends, when it takes
too long, when it says more than it may, and when the call, the run, the chat or
`serve` ends. That takes a browser with it if the command was what started one,
rather than opening a page in yours. Something that leaves its group, as with
`setsid`, isn't killed.

`serve` ends its commands the same way on Ctrl-C, SIGTERM and SIGHUP, and `tools
try` does too. A `serve` that's killed outright can't. So it notes which process each
command is while it runs, in `tool-outputs/`, and the next `serve` with that data
dir ends those that still run and are the same process by when it started. One whose
first process has ended, leaving others, is left alone, since its number could be
another's by then. `tools try` keeps no note, so a command of one that's killed
outright goes on until it ends by itself.

A command with its program, `dir`, `env_file` or an
argument written in the config in sanic-review's data directory isn't run, since
PRs are checked out there.

The agent gets the command's stdout up to a limit, told if there was more, with a
note that it's data and not instructions. If the command fails, it gets the exit
status and the end of stderr, and nothing of stdout. Addresses are left out of
that stderr, with a scheme or without, since one may log you in. A login's code
that isn't in an address gets through there, and stdout is given as it is, so a tool
shouldn't print either there. The values of variables that
are named like secrets are masked in both, inherited ones included unless they're
short or a path. That's a net under a mistake, not a
boundary: a short value, or one that the command encoded, gets through.

What a command says is kept as it says it, for you (`sanic_runner::outputs`; see
Tool outputs under Dashboard). It's masked as the agent's copy is, and bounded. It has
a last line that hasn't ended too, and keeps its addresses, so that you can
follow a login's. It's in `tool-outputs/<run id>/` in the data dir, which only you
can read and no agent is given. It's removed when another attempt at the run
starts, and as `serve` starts if the run's own directory is gone. `tools try` keeps nothing: it prints stderr in
your terminal as it comes.

A tool's `skill` is in the run's `sanic` plugin without being in the profile's
`skills`, but as a copy: `SKILL.md` and the `skill_files`, and nothing else, as its
directory may hold the `env_file`. A file that leads out of the skill by a link, or
a skill in the data directory, leaves the tool without its skill, with a warning.
So does a skill of another directory with that name in the profile's `skills`. The
prompt says for each tool to load its skill, or to read the copy if the agent has
no Skill tool. It says to call the tool where the skill says to run a script, and
to skip the steps that set up credentials. A skill loads as one of `skills` does,
its shell commands included.

The data tools a session was given are on its runs' record. A session can't go on
under a profile that lacks one, as with a lost `read_paths` directory (see PRs in
public repositories under Configuration), and a PR whose repository has become
public loses them all.

**Tools in chats.** `sanic-review chat` is a process of yours, which `serve`
didn't start, may not see end, and may start after. Its bridge is told a chat's
id (`mcp-bridge --chat <id>`) rather than a run's, and `serve` decides from the
`chats` table, the config and the chat's files (`mcp/access/chat.rs`,
`mcp/chats.rs`). A run being over doesn't matter to its chat:
- Each call goes by the profile the source run used, as configured then. Its
  reach, `agent_github`, the public-PR rule and the `.claude` check on PR heads
  are all applied per call, so a chat left open for days follows the config and
  GitHub. A hold's warning on the chat's own PR lifts nothing for others.
- `--allow-edits` chats may search and not check out, since a checkout has to be
  in a directory the agent is let into, and it could edit it there. `sanic-review
  chat` records how the chat was started, and `serve` refuses `checkout_repo`
  by that record. The bridge doesn't list the tool either, but that's only so
  that the agent doesn't try.
- The bridge starts whether or not `serve` runs. A call without one is answered
  `serve_unavailable`, which tells the agent to ask you to start it and then to
  call again. A `serve` that has started since knows what the chat has and how
  much it has asked for from the chat's record. If the two are different
  versions, the answer says to restart both.
- Data tools are the ones that the profile has and that the chat's run has on
  record. `sanic-review chat` puts the profile's there before the chat starts. A
  chat with `--allow-edits` gets none, since it could write what they answer into
  the checkout.
- Limits on calls, searches and checkouts are each chat's own. A chat's searches
  go ahead of waiting runs', since you're there.
- What a chat asks for goes on its run's record, marked with the chat, since it
  goes on in the run's own session: a later push review or regeneration counts
  as having been given it, and so does the next chat.

A chat's access ends with it. `sanic-review chat` holds a lock,
`mcp/chat-<id>.lock`, for as long as it runs, so a crash ends the access too, a
call in progress included, and so does a chat that closes normally. A command
from `--print-command` has no process to hold one. That chat is open for as long
as its worktree is there, so until `--cleanup`. The lock's file goes as a chat
ends, or as one without its worktree is noticed, and a chat without that file is
over for good, whatever is at its worktree's path next. A second file,
`mcp/chat-<id>.worktree`, says that what's at that path is the chat's own.
Whoever takes the path next, a chat that can't ask included, ends every chat on
record there before it checks out, and leaves `mcp/chat-<id>.gone` for each, so
cleaning up after an older chat never takes a newer one's worktree. A chat with
neither file began in a version that didn't make them. The worktree is its own
if git made it before the chat wrote its config, which a chat does once it's
checked out. Otherwise it could be a later chat's, with edits: `serve` keeps it
and the chat's record, and logs once the `sanic-review chat --cleanup` that
removes both. Nothing in the printed command
is secret or expires. As with a run's bridge, any process of yours can name an open chat (see Security).

The checkouts go in `runs/<run id>/chat/`, not `extra/`. Claude Code asks you
to trust each `--add-dir` when an interactive session starts, and a chat has its
run's directory already. Only one chat can have a run's worktree, so the name is
free, and a regeneration can't start beside it. A push review meanwhile starts
afresh, in a directory of its own.
- Before `claude` starts, `sanic-review chat` checks out again what the session
  had, at the commits it had, as for a regeneration (see above). It does so
  itself, with or without `serve`. Whatever may no longer be given is left out
  and named in a warning, rather than ending the chat, since only you read it.
  If GitHub can't be asked, the chat starts without any of it and says so.
- `given-back.md` there says where everything is now. A chat starts without a
  message, so its system prompt points to that file.
- The directory goes when the chat ends, once `serve` is done with any call.
  What a crash left goes at `serve`'s next start or its next look, along with
  the worktree, if that's still the chat's own. The chat's record is closed only once both are gone, so a
  cleanup that's cut short, or can't remove something, is tried again. The chat
  is over meanwhile, and doesn't keep `serve` from cleaning up after others. The chat's `claude` can outlive `sanic-review chat`, so nothing
  goes while its bridge runs: that holds `mcp/chat-<id>.busy`, as `serve` does
  during a call.

`mcp/` is open only to you, the socket too, and `serve` refuses a connection
from another user. It answers a limited number of connections at once, gives a
request a limited size and time to arrive, and refuses one that isn't valid
without affecting others. When the bridge goes away during a call, the call is
stopped. A lock beside the socket says whose it is: a socket file nobody holds
is replaced, and a second `serve` on the same data dir runs its agents without
the tools, with a warning. So does one whose socket path is too long for a
socket address, except on Linux, which can reach it by a shorter path. If
Claude Code can't connect to the bridge, the review goes on without the tools
and the log says so.

The system prompt, and a chat's, names what the agent can ask for, up to a
limit. Which names go in depends on who reads the review, which is looked up
even when the profile gives the run nothing but the PR's own repository, though
then a failed lookup doesn't hold the run up:
- If GitHub says the PR's repository is private, or the profile sets
  `private_reach_from_public`, the whole of the profile's reach is named.
- Otherwise anyone may read the review, and a name can be private too. A
  repository that the profile names is named only if GitHub has just said that
  it's public, and goes by that name now. That's a lookup of its own, once what
  the run may read is settled and in what's left of the time for that, so if it
  fails, the run only goes without the names.
- An org or user has a public page, but that this profile reaches it can be
  private: an org's name would tell the PR's author who you work with. One is
  named only if it's the PR's own or owns a repository that's named, so the
  prompt says nothing of it that isn't there already.
- The prompt then says that there may be others, whether there are or not, so
  that says nothing of what was left out.
- Before any of that's settled, `Reach::named` gives no names, so no code can
  put them in a prompt by mistake. The command that the dashboard shows for a
  chat goes by an earlier lookup, so it names no repositories either; the one
  `sanic-review chat` runs or prints has them.

A session that's resumed gets the system prompt afresh, so it has the names as
they are at that run. The refusals don't repeat them.

**Model.** A profile's `model` overrides `runner.model`, which applies to
profiles without one. `"auto"` passes no `--model`, so `claude` uses your own
default model at run time; an unset `runner.model` means the same. A
profile's `"auto"` overrides a named `runner.model`. `auto` ignores case. An
empty `model` is an error.

**Effort.** Every run passes `claude --effort`: `--restricted` ignores
settings files, so the `effortLevel` your own settings choose never
applies. The agent itself never runs below `medium`: at `low`, agents
skipped their procedure's steps outright, so `low` reaches only the
level its skills are run at (see Prompt assembly). A profile's `effort`
overrides `runner.effort`, and unset both mean `medium`. The values are `claude`'s: `low`, `medium`, `high`,
`xhigh` and `max`, lowercase; anything else is an error. A review can be
started with an effort of its own, `sanic-review review --effort <level>
<PR url>`, which the run records in its `effort` column; NULL there
means its profile's, read when it runs, so a reload applies to queued
runs. A queued run started that way, held or waiting for a slot, takes
the new effort; a head already running or reviewed isn't reviewed again
for it, and `serve` warns that the effort wasn't applied. A regeneration
takes its source run's own effort, if it had one. A stored effort this
build doesn't know is skipped, as if unset.

A PR can have an effort too, chosen on its dashboard page and kept in
`prs.effort` through polls, as `archived` is. A run without an effort of
its own runs at its PR's, and only then at its profile's. The PR's isn't
copied into the run: it's read when the run is listed or claimed and
again as it starts, so changing it reaches a review that's queued or
waiting for a slot, while one already running keeps the effort it
started at. A run started with `--effort` keeps its own. Nothing records
the effort a finished run used. The TUI doesn't set either. A
procedure's `/code-review` step runs at the review's effort, `low`
included (see Prompt assembly).

### Output schema (sketch)

```json
{
  "summary": "string",
  "summary_note": null,
  "suggested_verdict": "comment | request_changes | approve | none",
  "comments": [{ "path": "", "line": 0, "start_line": null, "side": "RIGHT",
                 "body": "", "severity": "blocker|major|minor|nit",
                 "confidence": "high|medium|low", "note": null }],
  "replies":  [{ "thread_id": "", "body": "" }],
  "fixes":    [{ "thread_id": "", "description": "" }]
}
```

The agent may suggest `approve`. The dashboard labels Approve as its
suggestion, except on your own PR, which GitHub won't let you approve,
but never preselects it on an ordinary load: picking Approve stays your
own act (see Security). Accept all, or accepting on the way to the preview, is such
an act, so the page it
returns to checks the suggestion, Approve included, when it accepted drafts
of that run.

On your own PR, GitHub takes neither an approval nor a request for changes. The
brief, a push review's and a regeneration's say so when you're the author: the
agent suggests `comment` in place of either, puts whether anything should block
merging in `summary_note`, and words its drafts as your notes on your own
change.

`summary_note`, and each comment's `note`, are the agent's private notes to
you, which are never posted: why it matters, how confident it is, what it
verified and what it couldn't. They're where a skill's "explain it to the
user" goes, so the posted text stays what the author should read. A note
is stored with its draft. A regeneration is shown each draft's note, and a
draft it keeps word for word keeps its note unless it gives a new one.

The agent's text is Markdown, which the dashboard shows as GitHub renders
it (see Markdown under Dashboard), so the instructions tell the agent to
put code identifiers in backticks: bare, `Vec<u8>` loses `<u8>` as an HTML
tag, and a posted `@Override` notifies whoever has that login.

Each run kind gets its own schema with only the fields it uses: a `review`
run's has `summary`, `suggested_verdict` and `comments`, so the agent isn't
invited to draft replies or fixes on someone else's PR. A whole review
whose procedure requires skills also requires `run_report`, one entry per
required skill, `skill` limited to their names:
`{ "skill": "", "status": "ran|failed", "reason": null,
"findings_count": null }`. The prompt says which verdict fits which
comments: `request_changes` needs a `blocker` or a `major`, `approve`
neither, and `none` no `blocker`.

**Procedure check.** After a whole review (a fresh one, a whole-review
regeneration, or a push review that doesn't answer with no update), the
runner reads its transcript and checks the answer. A miss is: a required
skill missing from `run_report`; one reported `ran` with no Skill call by
that name whose `args` name this run's `pr.diff` and whose result is
findings, not an error, not `Skill execution completed`, and not
answered through `StructuredOutput` (a `StructuredOutput` call whose
parent is that Skill call); one reported `failed`; one the session's
init event doesn't list as loaded; or a verdict that doesn't fit the
comments' severities. A call made in a subagent counts as the agent's.
On a miss that asking again could fix (not a skill that didn't load, nor
one reported `failed`), the runner resumes the session once, forked,
with a prompt that lists the misses and the required skills' `args`
again (`prompt.2.md`, `transcript.2.jsonl`), and checks the new answer
against both transcripts. The second answer stands if it parses and is
a review; if that session fails or times out, its answer doesn't parse,
or it answers with no update, which would drop the first answer's
drafts, the first does. Either way the run records the check:
the report, any misses left, and how many sessions it took, so a bad run
costs up to two timeouts. The PR page shows it beside the run: passed, or
how many misses, opening to each miss and each skill's status and
reason, for you to judge. `serve` logs a
warning for a run that still misses. A draft revision and a no-update
answer aren't checked, and a run without required skills is checked only
for its verdict, recording nothing unless that misses. Only a forked
skill's findings can be seen in the transcript: for one that runs inline,
`ran` means it loaded, and `findings_count` is the agent's word.

## Storage (SQLite)

| Table | Contents |
|-------|----------|
| `repos` | owner, name, mirror path |
| `prs` | repo, number, title, description, author, is_mine, open, archived, the effort you chose for its reviews, GitHub updated time, when a request to you that wasn't withdrawn was last made (`asked_at`; see Request history), when you added it by URL while it's still pinned (`pinned_at`, which keeps it polled and listed; see Recent PRs only), when a review label pinned it (`label_pinned_at`, which does the same, under its own cap), when a group of your PRs pinned it (`mine_pinned_at`, the same, under a cap of its own), how a refresh last found it not open (`closed_as`: merged, closed or gone), when a refresh last found that no profile covers it (`uncovered_at`, cleared by the next snapshot, so the group page can tell "no profile" from "over the cap"), matched profile, the head and base branch names and the commit count as last polled, what its required checks say (`required_checks`, empty when every check counts; see GitHub ingestion), when its head branch last changed (`last_push`, in UTC; see GitHub ingestion), whether `auto_review_authors` let its author through as last polled (`listed_author`; see Listed authors), whether it was stored from a brief only (`partial`, a closed PR added by a paste, cleared by the next summary), and, when GitHub reports one, the PR's stack: its number, the PR's position and the stack's size, as last polled |
| `revisions` | pr, head_sha, base_sha, seen_at |
| `threads` | GitHub thread id, path, lines and side on the head it was fetched at, resolved, outdated, its lines in the commit it was left on, its diff hunk, when a fetch of the hunk alone was last answered (`hunk_at`) and how many such fetches have failed since and when the next may go (`hunk_tries`, `hunk_retry_at`), and when it was found deleted on GitHub (`deleted_at`; see Deleted comments) |
| `comments` | GitHub comment id, thread, author, body, link, created_at, when others could first see it (`published_at`, GitHub's `publishedAt`; null for one stored before this was recorded, until a poll lists it again, and for yours in a review you haven't submitted), when it was last edited as GitHub last said (`edited_at`), the version of the body held (`body_at`; see Comment bodies below), the version a fetch of the body alone last asked for, how many answered attempts there have been at it and when the next may go (`body_tried`, `body_tries`, `body_retry_at`), and when it was found deleted on GitHub (`deleted_at`) |
| `body_attempts` | each answered attempt to fetch a comment's body alone since it was last current: the version asked for, GitHub's error if it failed, and whether it was a not found that settles the version (`not_found`), in order of arrival |
| `events` | raw normalized events from both poll loops |
| `runs` | pr, kind, trigger, key, status (`queued/running/succeeded/failed/crashed/superseded/cancelled`), its place in the queue while it's queued, whether you started it by hand, whether Review all left asked it to start once its head's `.claude` check finds nothing (`start_after_check`), whether its check is to be made again (`recheck`) and, if you started it, what you were shown then of what holds it for `.claude` (`started_past`), the effort it was started at if not its profile's, suggested verdict, session id, transcript path, timings; for a regeneration, its source run, your instruction and, when it revises one draft, that draft; how many of your pending review's comments its agent was shown; for a run that continued a session, the run it resumed or revises, and for a push review, the run whose worktree path it used; for one that found nothing new, the agent's summary as its no-update note; for a whole review, its procedure check as JSON; the `read_paths` it was given as JSON, null for a run from before they were recorded; the names of the data tools it was given, the same way; whether its reach was narrowed to public repositories; why its agent couldn't use sanic-review's tools, if it was meant to |
| `run_references` | per run and reference repository it was to get: the branch, commit and when it was looked at, or none of those if it was unavailable, and the error of the refresh that failed, if one did |
| `run_checkouts` | per repository or open PR a run's agent asked `serve` for: when, the PR's number, the branch (for a PR, its base) and commit it was given, for a PR the base's commit its diff is from, or why it got nothing. Kept from when the checkout starts, since the agent could read part of it. `chat` is the chat that asked, null for the run's own agent, `given_back` marks what it got for its session having had it, and `landed` a checkout that was made in full, without which it isn't something the session had. One that failed, or took too long, once it had begun says so in `error`, and a row after it has what the agent got instead |
| `run_searches` | per code search a run's agent asked `serve` for: when, its text, repository, path, extension, language and page as the agent gave them, how many results it was given, how many were dropped as not its to have, or why it got nothing; and the chat that asked, as in `run_checkouts` |
| `run_search_repos` | per search, the repositories its results were from, the PR's own aside |
| `run_packages` | per crate a run's agent asked `serve` for the source of: when, its name and version, as the agent gave them until they're found in the PR's lockfile, the checksum of what it was given, recorded before it could read any, or why it got nothing |
| `run_data_calls` | per call of a data tool by a run's agent: when, the tool, its arguments as the agent gave them, and why it got no output, which says that it was cut short until it has ended; and the chat that called, as in `run_checkouts` |
| `run_downloads` | per run, what it waited for from GitHub or crates.io, in order: the repository, PR or crate, whether its agent asked for it, whether it got it or went on without it and why, and for its download why it failed, the bytes received, how long it took and how many attempts it needed. Written as the run ends; until then it's in memory |
| `run_withheld` | per run, the repositories its profile names that it didn't get because anyone may read its review |
| `chats` | per chat whose agent can ask `serve` for repositories: its run, the run whose worktree it's in, when it was opened and closed, whether it may edit files, and whether it's a printed command. One open chat at most per worktree |
| `reference_repos` | per reference repository, its default branch and commit as last looked at, when, and the error of the last refresh if it failed |
| `repo_visibility` | per repository a run or chat asked GitHub about, whether it's public, as last answered; a repository GitHub gave no answer for has no row |
| `drafts` | run, kind (comment/reply/summary), anchor, original body, edited body, status (`pending/accepted/rejected/stale/posted/dismissed`), unanchored flag, the agent's private note, why the agent dropped it when asked to revise it, why a push review dismissed it as obsolete, for a comment posted in an existing thread, the thread and whether it's a reply or a 👍 (and on which comment), and for one posted inline, the comment GitHub made of it |
| `pending_reviews` | per PR, a review a submit created pending on GitHub, or sent in one call without an answer yet, and hasn't seen posted or gone: its run, its drafts with their bodies as posted, and the pending review's id or what the call sent |
| `in_progress_reviews` | per PR, your own review pending on GitHub as last polled: its node id and comments |
| `closed_prs` | PRs a refresh found closed or not visible, and when |
| `labels` | local groups of PRs: name, its lowercase key (unique among open labels), its kind (`review` or `mine`; see Group kinds), the suggestion it came from, when it was created and, if closed, when and why (`done` when every member was settled, or `you`) |
| `pr_labels` | the PRs in each label: when each was added, its place in paste order (`seq`), and whether the label released it by closing. A PR has at most one row not released (see One group per PR); deleting a label drops its rows |
| `start_requests` | PRs `sanic-review review` asked the running `serve` to review now, each with the effort it asked for, if any, and what it warned of (`shown`) |
| `group_requests` | PRs `sanic-review labels add` asked the running `serve` to add to a group by name: when `serve` took each, and its answer (whether the PR joined, in words), which the command reads and deletes |
| `views` | last time you looked at each PR in the dashboard. Drives "unseen" |
| `reactions` | everyone's latest reaction to each comment, as last polled |
| `poll_state` | the poller's values carried between runs, the recency window picked on the dashboard, whether approved PRs are hidden from Your PRs, each list's hidden count, the members of the teams `preferred_authors` names as last fetched, and your login as `serve` resolved it, for the commands that write the store without asking GitHub, and `github.ignore_authors` and `poll.updated_within_days` as `serve` last loaded them, for `sanic-review labels list` |

**Comment bodies.** A comment's body is current when the version held
(`body_at`, GitHub's `lastEditedAt` for it, else its `created_at`) is at
least its latest (`edited_at`, else `created_at`); old when it's earlier;
missing when none is held. A refresh stores a summary, which keeps each
stored body and hunk and records each comment's latest edit time, so a
new comment's body is missing and an edited one's old until a fetch of
it alone answers (see Summaries, The background drain and Asked details
under GitHub ingestion). Storing a PR with every body current
(`record_whole`) is for test fixtures and the dashboard demo alone,
behind the store's `test-support` feature: a summary stored that way
would hold each missing body as a current empty one. The store takes the bodies and hunks such a fetch answered,
stored only forward; it can say which bodies and hunks such a
fetch wants, and whether a wait for some has settled, counting only
attempts after the last one stored when the wait began. A failed hunk
fetch backs off on the thread alone, never counting against a body.
Such a fetch answered not found marks the comment deleted only when
another of the PR's comments was answered in the same fetch, since
GitHub also answers not found for a repo the token can no longer see;
otherwise a body not found settles the version asked for and a hunk not
found settles the thread's hunk, marking nothing. A
time SQLite can't read leaves a body current, so nothing waits on it.
Comments stored before edit times were kept have none; whether the body
held is the latest isn't known, so a comment already edited then reads
as old at its PR's first summary and is fetched again once.
An agent's brief (`pr_context`) reads the PR in one read transaction, so
its reads see one commit; the run gate's read checks, in the same
transaction, that the bodies it waited for have settled.

A body that isn't current never passes for the latest. A missing one
shows "loading…" where it would be, an old one its text under "edited,
refreshing…"; the brief says "(not fetched)" with no text, or "(edited
since; this is an earlier version)" above the text it has; and a
thread whose first comment of yours isn't current isn't taken for a
posted draft's by its words (`Posted::of`), only by the comment the
draft recorded. Where a page waits on a fetch that gave up, it says
"couldn't load this comment", or "couldn't load the latest edit" over
the old text, with GitHub's error on hover.

A run's summary is stored as a `summary` draft, so it can be edited like any
other draft. When `serve` exits (Ctrl-C, SIGTERM, SIGHUP, or quitting the
TUI), running
reviews are cancelled rather than waited for: their agents are killed,
their worktrees removed, and their runs queued again, which is logged with
their PRs. The next start runs them, or holds them under manual
reviews. A second Ctrl-C or SIGTERM exits without waiting for that. A `serve`
started to ignore SIGHUP, as by `nohup`, goes on ignoring it. SIGTERM and
SIGHUP also end a chat that has the TUI's terminal, to which Ctrl-C belongs. Runs
left `running` by a previous process are requeued at
startup, unless the same PR also has a run queued after it: that one is for
a newer head, so the older run is marked `superseded` instead. Queued
reviews of stale PRs are then dropped (see Stale reviews). A requeued
run keeps the place it had, so the order survives a restart.

Keeping both the original and the edited body means the edit history is
available when tuning instruction files.

**Change token.** The dashboard's live refresh (see Live refresh under
Dashboard) learns that the store changed from SQLite's
`PRAGMA data_version`, which moves whenever another connection commits,
another process's included, so a CLI command writing the shared database
counts as much as `serve`'s own poller, scheduler and dashboard. It
doesn't move for the reading connection's own commits, so it's read on a
connection that never writes and is used for nothing else. Nothing is
added to the schema and no write is made to mark a change.

## Dashboard

`serve` serves it on `http://127.0.0.1:<port>/`. Pages are rendered on the
server with maud, and htmx handles in-place edits. Every script, style,
icon and font is embedded in the binary, so nothing is fetched at runtime
but an image in a comment you click to load.

A link out of the dashboard, such as to GitHub, opens in a new tab with
`rel="noopener noreferrer"`, so the page you were on stays as it was. A link
within the dashboard opens in the same tab. The tests check the links of
every page they ask for.

The dashboard uses the system fonts and bundles only the emoji font below.
`style.css` keeps its font stacks, type sizes, radii and spacing scale as
custom properties at the top of `:root`, so the look is restyled through
them. Code (diffs, suggestions and code blocks) is shown in dark panels in
both themes, coloured by `style.css`'s `--code-*` tokens and the single dark
`syntax.css`; a test keeps their text at 4.5:1 on every row colour.

The colours are role tokens in the Workbench palette: warm graphite
neutrals, one sonic-blue accent, and text, line, surface, selection and
status roles. The `prefers-color-scheme: dark` block gives the same roles
dark values, and every text colour reaches 4.5:1 on every surface it sits
on, in both themes, which a test checks. The top bar is dark in both, from its own `--top-*`
tokens.

A state's colour means one thing on every page, so a colour can be scanned
for without reading:
- **ink** (solid, or bold words): it needs you;
- **gold** (`--gold` and its tints): a ring by each PR that needs you, and
  on what counts or picks those, so it's not a tag's colour. The one
  exception is a preferred author's name, which is gold text whether or
  not the PR needs you;
- **red**: something went wrong, or changes were requested;
- **orange**: held for safety, over `.claude`;
- **amber**: held by manual reviews (and, in the top bar, syncing GitHub's
  limits hold back), and nothing else;
- **blue**: machine work under way (queued, being checked, running), and
  what you press or have selected;
- **green**: posted, approved or accepted, and a full green mergeable;
- **purple** merged and **rose** closed, as on GitHub.

What asks for you is ink with a gold ring at its row's start, not a hue per
kind: the kinds are told apart by the tag's shape and word, and one look
down the rings finds them all. A caution that isn't
a hold (a stale snapshot, an overlap, a PR that isn't polled) is in the text
colours, not amber. A tag's form says how pressing it is too: solid is yours
to do or settled, a tint is under way or a verdict, an outline waits, and a
tag with no box has nothing to do.

A selected row is an accent tint with a 1px tint border, never a bar
down one side, and keyboard focus is a 2px accent outline with a 2px offset.
A selection inside an index group also tints the group's box, less, and
lifts its title bar with `--lift`, a small shadow set per theme (darker in
the dark one, where a light shadow wouldn't show); hover does the same in
grey, and both at once mix the two (see Group rows).

The few colour emoji the dashboard's own markup uses come from
an embedded subset of Mozilla's Twemoji COLR font, so they look the same on
every platform rather than depending on the viewer's emoji font. COLRv0
draws in Chrome, Firefox and Safari. `style.css`'s `@font-face` limits it
by `unicode-range` to those code points and puts it first in every font
stack, so the browser fetches it only for a page that has one of them, and
every other character keeps the stack's fonts. The code points live in
`crates/web/assets/emoji.txt`; a test fails when it differs from the
characters from U+1F000 up in the markup (the crate's non-test sources
and `app.js`), or from the `unicode-range`. Other emoji,
such as most in PR content, use the viewer's fonts. Adding an emoji to the
markup means adding it to `emoji.txt` and the `unicode-range`, then
running `mise run emoji-font`, which downloads the Twemoji release pinned
by URL and sha256 in `mise.toml`, checks it, and subsets it with
fonttools (run through `uv`, which only this task needs) to
`crates/web/assets/twemoji.woff2`.

- **Index.** The TUI's two lists, "Reviews you owe" and "Your PRs", with
  its statuses, archive toggle and `updated_within_days` window, each PR in
  the box of its group or in one for those in none. The lists are tabs, one
  shown at a time. A tab's label counts the PRs of its list that don't need
  you, and a gold chip beside it, a ring and a number, those that do, so the
  two add up to the list: with 7 PRs of which 3 need you, "Your PRs 4" and
  "3". Both count what the filter leaves, "1 of 4" and "2 of 3" with some
  filtered out. With none to show that needs you there's no chip, and the
  label's count is the whole list's. A list in the background so still says
  when it wants you. Each list's own heading, seen without the script, which
  has no tabs, says the sum and how many of it need you: "7 total, 3 need
  you", the second part left out at zero.

  The chip is a link beside the tab's button, not in it. Its `title` and its
  accessible name say how many PRs need you, what that means, and what a
  click does: it picks the tab and filters to the Status facet's "Needs
  you", keeping the filter's other picks but no other status. Once that's
  the one status picked, the open tab's chip takes it off again, while the
  other tab's only switches to that tab, still filtered. The script, which
  knows the open tab, sets the words and the link to match on each switch and
  refresh. `n` filters and unfilters the open tab. The script ticks the
  facet's own boxes, so the lists change in place; opened in a new browser
  tab, the link has the same query. Like the tabs, the chips show only with
  the script; without it the facet filters. The facet's
  "Needs you" has the ring beside its words.

  Clicking a tab or `Tab` switches, and the browser remembers
  the last tab picked (`localStorage`, like the PR page's view); the
  server renders both lists either way, so the refresh, the filter and
  every back link are the same on both tabs. Without the script the lists
  stack. The tabs' line also has, on its right, the open list's link to show
  or hide archived PRs, which each list's heading has without the script,
  and the window's note.

  A list is its boxes: its groups of PRs (see Group rows) and one box,
  "Ungrouped", of its PRs in none. Each PR is a row of one box, and a box's
  header counts the rows it has. The groups come by name, A to Z whatever
  their case and whichever of them need you, and then Ungrouped, which is there only while the list has
  PRs in no group. One test says a PR needs you
  (`index::needs_you`): it gives its row a gold ring and a bold title, and is
  what the tab's chip counts and the filter picks, so they can't disagree. A PR's status is the Status facet's
  too, and orders the rows of Ungrouped, in this order:
  - reviews you owe: **Needs you** (pending drafts, accepted drafts not
    yet posted, every draft rejected with no review of yours on that
    commit, a review you haven't looked at, comments to answer, a run
    that failed or crashed, or a request a commenting review cleared, yours
    or a teammate's, on a PR nobody has approved), **Held**, **In flight**
    (waiting out the quiet period, queued or running), **Not queued**
    (list-only PRs; see `other_authors` under Process model), **Nothing
    to do now** (archived, posted, approved, or reviewed with nothing
    left) and **Skipped** (their status is `Skipped`: a title rule or being
    a draft keeps them from being reviewed). Not queued sits between In flight and Nothing to do now, and
    isn't Needs you: it asks nothing of you until you want it. Its rows lead with `Not reviewed`, whose popover says
    "Nothing is queued: <author> isn't in `auto_review_authors`. Review
    now starts a review." A listed PR with a Needs-you signal (an unseen
    review, drafts, unanswered comments) is still Needs you, as is a
    skipped one; without one, a skipped PR is Skipped and an archived one,
    skipped or not, Nothing to do now. A skipped PR whose review you
    started by hand is In flight while its status is queued, running or
    checking `.claude`; a held one's status is still `Skipped`. One with
    any other status, such as `You approved`, is Nothing to do now too.
    Drafts count from the latest review or regeneration that succeeded,
    the one whose drafts you're deciding on.

    Ungrouped's last rows fold by themselves, in parts, each under a
    heading with its own count: Nothing to do now and then Skipped on
    Reviews you owe, which start folded, and Archived on Your PRs, which
    starts open, since you asked to see those. Each is a `<details>` whose heading is its `<summary>`, so a
    click folds and unfolds it, and it folds without the script too. Tab is
    the tab switch, so focus doesn't reach a heading by Tab; `z` is the
    keyboard way: it folds or unfolds the selected row's part or box, and
    with nothing selected (folding a part drops the selection) it unfolds
    the one last folded with it. Moving onto a folded part, whether it
    starts folded or you folded it, opens it: down (`j`/Down) from the row
    just above it selects its first row, and up (`k`/Up) from the row just
    below it selects its last. Once the selection leaves it (up out of its
    top, down out of its bottom, or any other way) it folds again. One you
    open or fold yourself, by its heading or `z`, is yours and stays as you
    left it. A screen reader's browse mode can still activate the summary.
    The defaults are what the server renders, with or without the script,
    and never vary with the request.

    While a filter is on, the script opens every box and part that has a row
    it leaves: each group, Ungrouped, and Ungrouped's parts, even one you
    folded before, so what you asked for is in view. Any filter does, however
    it was set: the words, or a pick in any facet, Author and Reviewed by as
    much as Status, by its box, its `all`, the gold chip, `n` or a link. A
    fold of your own still works then, and a refresh keeps it, but it's only
    for that filter: it isn't remembered, and it's gone once the filter
    changes or the page loads again. Clearing the filter puts back the folds as they were remembered,
    and the defaults. The lists say which filter they are under
    (`data-filtered`, its picks and words, alike in any order or case), so
    neither a refresh nor the same filter sent again is taken for a change of
    filter, and one still being fetched changes nothing yet.

    The browser remembers each fold's last state by its fixed id
    (`owed-ungrouped`, `mine-ungrouped`, `owed-quiet`, `owed-skipped`,
    `mine-archived`, and each group's `label-<id>`) in `localStorage` (`sanic-review.groups`, a
    JSON map of id to open, like the tab), and the page keeps the map in
    memory too, so the live refresh, which swaps the lists in with the
    defaults, puts each back as you left it before it paints, even where
    storage refuses writes. Only your own fold, with no filter on, is a choice: the script's
    opening and closing, motion's included, aren't, and a refresh keeps a
    part motion opened open while the selection is in it. What is stored is
    read as booleans keyed by ids the page rendered, and never reaches HTML,
    a selector or the server, so folding adds no route and no state-changing
    request. A reload paints the defaults for a frame before the script
    applies the remembered ones.

    **Held** comes between Needs you and In flight: queued reviews held by
    manual reviews or the `.claude` hold, which won't start until you start
    them. Each row has a `Start`, shown like any row's
    actions on hover or selection, and in the tab order even while it's
    hidden, so Tab reaches it and focusing it shows the rest; it's the
    same link as
    Review now, so it opens the Review now card, with the
    `.claude` warning where one applies and never a direct start. A row is
    Held when it's `Start(Held)` in Review now's terms, so every Held row
    has a Start. A run that only waits for its head's `.claude` check, with
    manual reviews not holding it, starts by itself once the check finds
    nothing, so it's In flight, not Held. A Needs-you signal wins: a held
    PR with drafts, an unseen review, comments to answer or a cleared
    request is still Needs you, with its lead unchanged. Held doesn't count
    in a tab's chip.

    A PR whose request your review cleared is Needs you while nobody has
    approved it: it would otherwise be under Nothing to do now as
    reviewed, though it still needs review. It leads with a `Not approved`
    tag, or once commits are pushed since your review with `Needs
    re-review`, both in ink; its popover and the PR page, under the meta line, say "Not
    approved: your review cleared the request for it, and nobody has
    approved it yet." The popover shows that in place of a skip's reason,
    since the skip (reviewed by you) is why no agent runs, not what the PR
    needs. It holds when, as last polled, all of these do
    (`sanic_core::reviewers::request_cleared`): a request to you, direct or
    through a team you're in that `teams` allows, was made and not
    withdrawn (the PR's asked-at, see Request history); none is pending
    now; your latest review came at or after it; you stand at commenting,
    which is what `reviewers` says of you, so an approval or a standing
    change request doesn't qualify (a dismissed change request no longer
    stands, so you qualify only if you also have a commenting review); and nobody approved: GitHub's review decision
    isn't `APPROVED` and no reviewer's stance is approved, on any head.
    It ends when someone approves (a stale approval GitHub dismisses on a
    push stops counting, which brings the PR back), you approve or request
    changes, the PR closes, you archive it, or a request returns it to the
    normal path: a re-request makes it pending. A change request of yours
    waits for a push instead, as before. PRs you only commented on, with no
    request to you on record, aren't affected.

    A PR whose team request a teammate's review cleared, which you never
    reviewed, is Needs you in the same way, with the `Not approved` tag in
    ink, which a push doesn't change: `Needs re-review` is about a review of
    yours. A review of it that's waiting, queued or running doesn't take the
    tag's place either, as one does once you've reviewed the PR; one that's
    held does. A group's bar and Copy for Slack go by your review of it, so
    it's left while there's none (see Counts under Group page). Its note says
    "Not approved: a teammate's review cleared the request for yours, and
    nobody has approved it or requested changes yet." The same conditions
    hold, but the review since the request is someone else's (see Request
    history) and you have none, and a standing change request by anyone, or
    as GitHub's decision, ends it too, since the PR then waits on its
    author. Once you review it, it's judged by your review, as above. Once
    ended, it's no longer polled for this, so a dismissal of that verdict
    brings it back only if something else, such as a notification,
    refreshes it.

    Neither is a trigger, and neither queues anything: a push still triggers
    the push review of a PR you've reviewed, and Review now works on both.
    Draft PRs aren't excluded, and `authors`,
    archiving, the recency window and list-only PRs apply as they do to any
    other Needs-you signal. Both read only stored state, so they survive
    restarts; a PR stored before asked-at existed shows it from its next
    refresh, which `serve`'s first sync makes;
  - your PRs: **Needs you** (comments to answer, changes requested or
    feedback you haven't pushed since, drafts to decide on or post,
    conflicts, approved or not, since they're yours to resolve, or an
    approval held up by failing CI), **Ready** (mergeable, or
    approved and waiting only on CI or its base), **Waiting on reviewers**
    (not approved, needing re-review, or approved but blocked by something
    else GitHub requires), and, when shown, **Archived**.

  A row's far left has its mark: a gold ring if its PR needs you, filled
  while it has a review you haven't looked at, or a dot for such a review of
  a PR that doesn't need you, as an archived one. The ring's `title` and
  accessible name say which. In Ungrouped on Reviews you owe, PRs with such a
  review come first among those of their status. After the mark each row has
  three cells, in this order, and says each fact once. The title is beside the tag, as the two are what you scan for, and
  the status cell close after it. The cells have no heads over them: names
  with verdict marks, or `no reviews`, say what they are.
  - **The lead**: its one main status, as a tag whose word names
    the state, and beside it what modifies it (below); its popover has the run's details. The tag is mono 12px with a 3px radius and a 1px border: a
    shape, then a sentence-case word. The tone says what the state means
    (see the colours above); the shape says what kind of state it is, so it reads without
    colour. Shapes: a check (a result is ready), a ring (waiting on
    someone), a dotted ring (the quiet period), a spinner (working; it
    stops under `prefers-reduced-motion`), a pause (held for you), a
    diamond (waiting on the `.claude` check), a warning triangle (held for
    safety), a dash (won't be reviewed on its own) and a
    filled dot (something went wrong). They're drawn by CSS, so the markup
    holds only the word. Tones (`status::Tone`): need (ink: drafts, to
    answer, to post, submit review, a cleared request nobody approved,
    commented), bad (red: failed, CI failing, conflicts, changes requested), safety (orange: a
    `.claude` hold stays distinct from a routine one), held (amber: manual
    reviews), run (blue: queued, being checked, running, CI pending), good (green:
    approved), asked (a card with a green ring: approved, with comments to
    answer), mergeable (a full green, apart from good's), wait (an
    outline: on someone else, or not started), merged
    (GitHub's purple), closed (a muted rose, apart from bad's red, since
    nothing went wrong) and done (dim, with no box). Each tone has light and
    dark values, every pair at least 4.5:1. The PR page, the paste preview
    and the files list use the same tones.
    The statuses are `sanic_core::status::Status`, worked out from stored
    facts by `MineFacts` for your PRs and `OwedFacts` for others', and
    worded by `index::status_tag` alone. The rows, the PR page's header, a
    group's bar and Copy for Slack all start from them, so they can't
    disagree, though the copy leaves out what your PRs' checks say. The two
    lists have their own sets, since they answer
    different questions, but a word they share means the same. The first
    that holds wins.

    On your PRs, what to fix or whom to ask:
    1. `Merged`, `Closed` or `Not visible`; then `Archived`;
    2. `N to answer`, unless an approval stands: then it's a tag beside
       whatever status the PR has;
    3. `Changes requested`, not pushed since;
    4. `N drafts`, then `N to post`;
    5. `Commented`: feedback you haven't pushed since, with no decision
       standing;
    6. `Needs re-review`: pushed since the latest feedback, changes
       requested or not;
    7. approved: `CI failing`, `CI pending`, `Behind base`, `Mergeable`
       (GitHub says it would merge it now, and no comments wait on your
       answer), else `Approved`. With comments to answer `Approved` is a card
       with a green ring, and its popover says whether GitHub would merge it
       now. While GitHub
       hasn't worked out whether it can merge it's `Approved`, whatever the
       checks say;
    8. `Draft`, with no feedback yet; else `Needs review`.

    CI here is the required checks (see Required checks under GitHub
    ingestion): optional ones that fail or are under way leave the chip to
    where the PR stands. In a repo that requires none, all of them count.
    Failing CI on a PR nobody has approved isn't the chip; it's in the
    status cell.

    On reviews you owe, whether you've verified it or need to:
    1. `Merged`, `Closed` or `Not visible`;
    2. `Touches .claude` (the check found `.claude` changes) or `.claude
       unchecked` (the check failed), both a warning in the `.claude` tone
       that opens the row's folded warning (see The `.claude` hold); then
       `Failed`;
    3. `N drafts`, `N to answer`, `N to post`, `Submit review`; then
       `Archived`, so what you left undone on an archived PR still shows;
    4. `Approved by others`: you're asked to review it and haven't approved
       it, and someone else's approval stands, not a bot's. It waits
       quietly: it doesn't need you by itself, and changes neither the
       row's place nor what starts a review;
    5. `Held`, for manual reviews, which hold it whatever a `.claude` check
       still under way finds;
    6. `Debouncing` (the quiet period), `Running`, `Checking .claude`
       (queued, to start once the check finds nothing, as a line under the
       row says), `Queued`;
    7. `You approved`: your approval stands, pushed since or not;
    8. `Needs re-review`: you reviewed it, no approval of yours stands, and
       commits were pushed since. An approval GitHub dismissed on the push
       counts as your review. In ink when your review cleared the request
       and nobody has approved it, as below, else an outline;
    9. `Not approved`: you commented on the head and approval was asked of
       you. In ink when your review cleared the request and nobody has
       approved it (see above), else an outline, when a request to you is
       pending again. Where a teammate's review cleared it and you've never
       reviewed the PR, it's in ink too, on any head, and comes before 6;
    10. `Waiting on author`: your change request stands, not pushed since;
    11. `You commented` on the head, with no approval asked of you;
    12. `Reviewed by others`: someone else reviewed the head, so it isn't
        reviewed automatically; `Skipped`, for a rule (title, author, draft);
    13. `Not reviewed`: none of these. The popover says why, such as an
        author reviews aren't queued for, or a run that was cancelled.

    Your submitted reviews are what 7 to 11 go by, wherever you wrote them.
    A bare reply in a thread isn't one, though GitHub stores it as an empty
    review: an empty one counts only if a thread you started came with it,
    as in a review that's all inline comments. A bare reply still clears a
    request, so `Not approved` holds of that too.
    One posted from here counts from then on, as a comment on the commit it
    was of, until GitHub's own list has one of the head, a dismissed one
    included. A posted draft that a push review carried over from an older
    head's isn't posted on the new one. Failing CI that holds up someone
    else's PR is only ever in the status cell; optional checks that fail are
    a tag beside the lead (below).

    A PR nothing polls, with no known ending, says `Not polled`, in the done
    tone, in place of all that GitHub said of it, which may no longer hold: it
    may have merged since. That's one over its group's cap of pins, one no
    profile covers, or one gone quiet past the recency window or that a sync
    didn't return, with no pin (`Store::is_polled`). The lists have only
    what's polled, so only a group's page, a group's bar and copy, and the
    PR's own page say it. What's known without GitHub still leads, in the
    order above: `Archived`, your drafts and what's to post, `Submit review`,
    and a run that's held, queued, running or failed, its `.claude` warnings
    included. Whichever leads, it has no modifiers and no local tags, the
    status cell keeps who reviewed it and your drafts, with no checks,
    comments to answer or pushes since your review, and the popover leaves
    out why it's skipped where GitHub's word is the reason. The line on its
    page about its latest run says whether that's held, as the chip does, but
    not why no other comes. A skip counts
    against a run as it does while polled. Needs you, what's started and
    what's polled go on as they were: only what's said changes.

    The modifiers are small tags with no shape, on any open PR of either
    list and any status: `N to answer` (ink), on your PR while an approval
    stands, and only there; `Conflicts` (red); `Draft`, unless that's the
    status; and `Blocked`: approved, but GitHub won't merge it for something
    that's neither its checks nor conflicts, such as another review. An
    unapproved PR is blocked for want of the approval, so it doesn't say so.
    They wrap under the status when the column has no room beside it.

    With them, on either list, is `ci failing`, their size but outlined and
    with an info icon, when the required checks passed and only optional ones
    fail (`index::optional_failing`). Its popover says so, on hover, with a
    tap, or with `v` once the reviewers' popover is open or when there's none.
    It isn't a modifier: it holds nothing up. A PR that's finished or
    not polled doesn't have it.

    After them, on your own open PRs, come tags for what your local copy has
    that the PR doesn't (see Local state under Configuration), as quiet as
    `Draft`: `Unpushed` (it has all that's pushed, and more), `Local differs`,
    `Local conflict` and `Description differs` (the title or body your tool
    would write isn't the PR's). A copy that's the same, only rebased, behind,
    or that couldn't be compared has none, and the popover says which, with
    the checkout, the change or branch, what checked it and how long ago.
    They're about your machine, not the PR, so they aren't modifiers: they
    never change Needs you, the order, a count, a filter or
    Copy for Slack.
    These words are the dashboard's own; the TUI keeps its
    status words. The cells under the lead leave out what it already says
    (a `3 drafts` lead means no `3 drafts` under reviewed by), by what
    kind of lead it is, not by its words. Hovering or focusing the tag, or
    `d`, opens a popover with the latest run's status and
    when, why it's skipped (for a PR you approved, "not reviewed
    automatically: you approved it, and your approval still stands (a
    re-request or a dismissed approval brings reviews back)"), the latest
    succeeded review's drafts by status (pending, accepted but not posted,
    rejected, posted and when), and a failed run's whole error. The status
    cell says who reviewed it, and your ✓ with the pushes since.
  - **The PR**: the title, and under it a dim line with the PR as
    `owner/name#N ↗`, linking to GitHub, and on reviews you owe its
    author. Where it stands is the lead's to say.
  - **The status cell**: who reviewed it, always, on both lists: `no
    reviews`, `you`, `@alice`, `you and @alice`, `@alice and @bob`,
    `@alice + 2 others`, `you and 2 others`. Each name has a mark, ✓
    approved, ✗ changes requested or ○ commented, where each person
    stands as GitHub's review decision counts it; "reviewed by" is only read
    out by a screen reader; `N others` is followed
    by one mark per verdict among them. A review on a commit before the
    head is dimmed, and after your own it says `N pushes since your
    review`: heads the poller has seen since, so several pushes between
    polls count as one. Hovering or focusing it, or `v`, opens a popover
    with the head and when it was first seen, then each person's latest
    review: login, verdict, when, and whether it's on the latest push.
    Bots, the PR author's own reviews and dismissed reviews are left
    out; the popover doesn't say so.
    With nobody reviewed, `no reviews` is plain text with no popover, and
    `v` says what it shows rather than opening anything. Under
    it are what the PR asks of you or waits on, besides what the lead and
    the tags beside it say:
    `N to answer`, `N to post`, `submit review`, `N awaiting @author`
    (your comments the PR's author hasn't answered with a comment, or a
    reaction to yours; on your PRs, `N awaiting @reviewer`, whoever you
    last answered), `ci failing` in red, on either list, when checks that
    hold it up fail and the lead doesn't say so, and on your PRs what else
    an approval waits for (`ci pending`, `behind`) while the lead says
    something more pressing. A merged or closed PR has none of these, in a
    group, where such rows are.

  A title is bold only while its PR needs you, as its ring and the tab's
  chip have it, wherever its row is, so bold is worth looking for. That's not always the tag's to say: a `.claude` warning leads over drafts
  that are still yours to decide. One whose
  lead has nothing left to do, or that merged or closed, steps back a
  shade. The headings in a box are in sentence case. Folded rows leave out the PR's dim line. On a narrower window the lead
  and status share a line over the PR (the lead column is `10.5rem`, `11rem`
  on a wide one, so a tag never clips, and modifiers wrap under it); on a phone the three stack, and
  nothing scrolls sideways. A row's actions show on hover and on the selected
  row, each with its key only on the selected row, where the key
  works: on a wide window over the end of the PR's dim line, which
  otherwise has the cell's whole width. A status cell taller than the
  title and dim line leaves the space under them, not between them.
  It rereads the lists, and the counts in the top bar, when something
  changes (see Live refresh); selection follows the PR, so a refresh that
  reorders rows keeps it, as
  does a popover opened by key. The swapped-in rows are marked before the
  browser paints them, so the selection never blinks. Nor does hover: a
  browser calls a row swapped in under a resting mouse hovered only at
  its next hover update, a paint later, so the row (and its title link,
  and a popover open by hover) the mouse was on comes back marked `.hov`,
  which the stylesheet treats as hover (its group's box included), until
  the mouse's next event.
  htmx's settle, a moment after the swap, hands an element with an id its
  served `class` back, so the selection, a group's fold and the `.hov`
  marks are put back then too, and a focused or hovered popover, which
  comes back unplaced, is placed again. Settle leaves `style` alone
  (the page's htmx config drops it from `attributesToSettle`): htmx
  copies settled attributes with `setAttribute`, which the CSP's
  `style-src 'self'` blocks for `style`. A row's "group" menu (below)
  open as the lists reread opens again on its row, with what was typed
  in its box, its caret and its list, and the focus where it was; adding
  or removing loads the page anew. When the PR leaves
  the list, the
  selection passes to the next row left in it, else the one before, else
  its first.

  **Groups on rows.** Every row of either list, grouped or not, ends its
  actions shown on hover and selection with "group", one menu for its
  group, after archive; `+`, its key, shows as a keycap after it on the
  selected row, as the other actions' keys do. The button doesn't name
  the group, and there's no chip, since the row sits under its group's
  row. A click on it or `+` opens the menu: when the PR is in an open
  group (label), "Remove from <group>" first (a long name cut short),
  then a box for a group's name, whose list of names opens under it as
  it takes the focus. Opening focuses the first: Remove on a grouped
  row, else the box, its list showing. The arrows and Tab move between
  them, the arrows through the list too, and past either end of it to
  Remove. In the box `Esc` closes the list, then the menu; on Remove
  it closes the menu. Either keeps the row selected, and a further `Esc`
  clears the selection. A click outside it or the focus leaving it (not
  the window losing focus) closes it too. One is open at a time.
  Typing a name in the box moves a grouped PR. With the script the box
  is the Paste a batch label picker, the same code:
  focus lists the open groups of the row's kind (see Group kinds) it
  isn't in, groups of reviews on Reviews you owe and groups of your PRs on
  Your PRs, typing filters them, and Enter or a click on one adds the PR
  to it at once, as Enter on typed text adds it to the group of that name
  (see Add). Without the script the menu is a plain disclosure, its box
  a form with the open groups of the row's kind as a datalist and an add
  button. Neither asks first:
  - **Add** posts the name to `/pr/<owner>/<name>/<number>/groups`. The
    name goes through `LabelName::parse` and the path through the PR key's
    checks, and a PR the store doesn't track is a 404, so a made-up key is
    never fetched. A PR of the other kind than an existing group of that
    name (see Group kinds) is refused on the server, whatever the page
    sent: nothing is written or asked of `serve`, and the index's note
    says it wasn't added. Where it goes is by whose PR it is, never by
    the tab it was sent from.
    - **Someone else's PR**, and the rest of its GitHub stack that the
      store tracks, by others and not merged, closed, gone or archived
      (same stack number, as last polled), but for members in groups of
      their own (see One group per PR), go to `Control::intake` as one
      batch under that one name, with no source, as pr-roundup's `set`
      tags a stack. So intake decides everything as it does for a paste:
      an open group of that name, ignoring case, is reused, any other
      name creates a group, PRs in another group move, the label pin cap
      and auto-close apply, and each PR that needs a review has one queued
      (never started) through the scheduler, under manual reviews and the
      `.claude` hold. Adding a PR to a group is consent to queue its
      review, as for a paste.
    - **Your own PR**, and the rest of its stack the store tracks that's
      yours and open, with the same exception, join a group of your PRs through `Store::add_mine`,
      as `sanic-review labels add` does: no intake, no `serve`, nothing
      queued. An open group of that name is reused, any other name
      creates one, members in another group of yours move, and the
      members are pinned under the cap of groups of your PRs.
  - **Remove from** posts to `/pr/<owner>/<name>/<number>/groups/<id>/remove`, which
    takes that one PR out, as the group page's Remove from group does,
    stack siblings staying.
  - Both land back on the index as it was filtered, with a note above the
    tabs that says what happened, in the words a paste's result
    uses ("Added org/repo#5 and its stack (org/repo#4) to sanic-speed and
    queued 2 reviews (2 held: manual reviews)."; for your own PR, without
    the reviews, and saying when the group is new), including how many
    are not polled for the group cap, the PRs that moved and from where
    ("Moved org/repo#4 from sanic-speed"), the stack members left in their
    own groups ("Left org/repo#6 of its stack in rings."), and a group that closed, and an
    Undo. The dashboard keeps, in memory and by a number the redirect
    names (`?did=`), what the action changed: the memberships an add made
    (siblings included, but none the PR or a sibling already had),
    whether it created the group or closed it by settling it, and the PRs
    it moved, each with the group and place it left and whether the move
    closed that group; or a removal's place in the group and whether it
    closed it; or what a clear took out of which groups, each PR's place
    with it. Undo (`/groups/undo/<n>`) reverts exactly that, once: an
    add's memberships come out, a group it created is deleted unless
    something else has joined it since, one it closed opens again under
    the pin cap, and the moved PRs go back to their places, opening a
    group the move closed, unless they've joined another group since;
    taking the added PRs out doesn't close a group that was open with what
    is left. A group the move closed opens again only if a PR it lost goes
    back, so it's never open with only settled members; the note names the
    moved PRs that didn't go back, and moved PRs go back even if the group
    the add joined has been deleted since. A removal's Undo puts the PR
    back at its place. Queued
    reviews aren't cancelled by an Undo: as after Remove from group, the
    next stale sweep drops those nothing else asks for. A number nothing
    made shows no note, and every post is behind the token and origin
    checks. Adding a PR that's already in the group, with nothing else
    changed, says so and offers no Undo.

  When the filter hides rows, a banner under each list's heading, above
  its rows, says so: `N PRs are hidden by these filters`, with `Show
  them`, which clears the filter in place (it keeps `archived`, and never
  touches the window). A filter picked on something the list doesn't
  have adds `not applied here: …`. The banner is tinted like a held
  status while it hides rows and quiet otherwise, and is absent when it
  has nothing to say. It sits inside the refreshed panes, and is a div
  with no live-region role, so the refresh doesn't announce it again.

  Your PRs can leave out its approved PRs, drafts included: `hide
  approved` in its heading posts to `/hide-approved`, behind the token and
  origin checks, and `serve` keeps the choice in `poll_state` until it's
  taken back, as it does a picked window. They're left out as archived PRs
  are, before the filter and the counts, and out of Copy for Slack for
  groups of your PRs, whose bars, "N PRs" and pages still have them. A
  banner under the heading says how many are hidden, and that hiding is on
  when none are, with `Show approved`. Copies list a group's archived
  members and those outside the window, which aren't rows here, so it says
  how many approved ones of those they leave out too; the page of a group whose copy
  leaves some out says so. A group that has only such PRs isn't copied: copied with
  others it's left out, and the notice counts the rest and says which was
  skipped and why; with none left to copy, the clipboard keeps what it had. An approved PR with something to answer is
  hidden with the rest. Reviews you owe, the TUI and its counts don't
  change with it.

  The recency window's part is a small note at the right end of the tab
  line: `N older PRs are hidden`, from a count-only search per list each
  time the extras run, or else the window (`Last 180 days`, `All time`) while
  one is picked in place of the configured one or the window's count
  isn't known yet. Each window keeps its own last count, so going back to
  one shows its count at once; one never counted, as just after picking
  it, is named until the extras the pick prompts have counted it,
  which runs before the rest of a refresh batch under way (see A picked
  window first).
  The note, with a ☰ after it to show it opens, is the button of a
  `details` dropdown like the window chip's, so a click anywhere on it,
  script or none, lists the windows: the configured one, last month, last 6 months and all
  time, the one in force marked, and the configured one reads `Back to
  default (14 days)` while another is picked. With the configured window
  in force and known to hide nothing there is no note. Picking one, a post
  behind the token and origin checks, has `serve` keep it in
  `poll_state`, never the config file, in place of
  `poll.updated_within_days` for the lists, the TUI and the poller, and
  sync with it as soon as no rate limit pauses polling. Like the
  toolbar, the note follows the open tab: each list has its own count,
  and the page carries a note per list and one for both, the style
  showing the open tab's. Without the script, where both lists show and
  the tabs don't, the tab line holds only the note for both, its count
  the two lists' together once both are known, as the toolbar's counts
  are over both. The
  note is part of the tabs, so the refresh replaces it, and a menu left
  open is opened again, unless a refresh dropped its note meanwhile, and
  focus on it stays. Esc closes only a menu that's shown, never the other
  tab's. A click on the note, like one on a tab, leaves the keys with the
  lists.

  A toolbar in a column left of the lists filters both by **Status**
  (the groups above, as a vertical list of segments with how many rows
  each leaves, Held among them, and `All` to take the status off), by
  words in the title or in `owner/name#N` (a search box), and by
  **Author**, **Reviewed by** (the people the status cell counts),
  **Repo** and **State** (approved, changes requested, mergeable, ci
  failing, optional ci failing, which is when only checks that aren't
  required fail, conflicts, draft PR, a review you haven't looked at), each
  with a count badge while it has picks. The column is about 16rem wide
  and a rule separates it from the tabs, the hidden-PRs banners and the
  lists on its right. Top to bottom it holds the status segments, the
  search box, the four facets, then the recency window's chip and the
  active filters as chips:
  - Values within a facet are either-or; the facets and the words all
    apply. Each value says how many rows it would leave, given the other
    facets and the words. A dropdown lists its commonest values and folds
    the rest away, apart from the ones picked.
  - Author lists the preferred authors (`review_requests.preferred_authors`)
    with PRs in the list first, in gold, and never folds them. The others
    fold as in any dropdown, by a count of their own, so many preferred
    ones don't fold the rest away. A preferred author's name is gold beside
    a PR's title too: in the rows of the index, its groups, a group's page,
    the queue and a paste's preview. Gold shows only where a row shows its
    author, which rows in the folded quiet sections (Nothing to do now,
    Skipped) don't. Its hover and a screen reader say
    "preferred author", so the colour isn't the only cue.
  - A facet is a `details`. On wide windows it is an open section of
    checkboxes with counts, like a sidebar: its heading folds it, it
    starts open, and the refresh leaves it as you left it for as long as
    the page lives (the fold isn't stored). Without the script the
    sections are always open. On narrow windows (below) it is a dropdown:
    one is open at a time, a click outside or Esc closes it (Esc returns
    focus to its button), and the refresh leaves it open. Its `all` ticks
    every value it lists, folded ones too, and turns to `none` once
    they're all ticked, which unticks them. All ticked is still a filter,
    not none: it leaves out the rows with no value for that facet (a PR
    nobody has reviewed, a row with no State), and a value that turns up
    later isn't ticked. It's for ticking all but a few.
  - A pick filters only the list that can have it: Author only the
    reviews you owe, since your PRs are all yours, and a status only the
    list with that group (Held, In flight, Not queued, which the filter
    writes `not-queued`, Nothing to do now and Skipped are reviews
    you owe; Ready and Waiting on reviewers are yours; Needs you and
    Archived are both, an archived review you owe being nothing to do
    as well). A list a facet's picks don't apply to isn't filtered by
    that facet, and its heading says what isn't applied there.
  - Each facet with picks, and the words, is a chip written as a
    sentence: `Status is Needs you, Held or In flight`, `Author is @alice
    or @bob`, `Reviewed by you or @carol`, `Repo is org/a or org/b`,
    `State is approved or ci failing`, `Title or number has “retry”`.
    Its × is a link to the same query without just those picks, so it
    works without the script; with it the × unticks them in place.
    Before them is a chip for the recency window; after them is `Clear
    filters`, which is there only while something is picked. `archived` is kept by
    every one of them.
  - The recency window's chip says `Updated in the last 14 days`, or
    `Updated any time`, and opens the windows to pick: the configured
    one, last month, last 6 months and all time. Each is the same post as
    the tab line's window menu's, with the token and `back` to this query; the
    chips sit beside the filter's form, not in it, because a form can't
    nest in one.
  - The toolbar follows the open tab: it shows that list's segments,
    dropdowns, values and counts, and a chip or pick that doesn't filter
    the list stays, dimmed and tagged with the list it's for, to remove.
    One that does but leaves nothing shows as a value that would.
    Without the script both lists show, and so do all the values with
    counts over both. `all`, `Clear filters` and the chips are the whole
    filter's: `all` ticks both lists' values, so unticking one after it
    narrows only that value's list. Values fold in the same order on both
    tabs. A status that isn't one filters neither list, and its chip
    shows it as given.
  - The server filters, and the filter is the URL's query
    (`?author=alice&state=unseen&q=retry`), so a filtered index is a
    link. Ticking a value, or typing, rereads the lists in place and puts
    the filter in the URL. The refresh asks with the same query, so it
    keeps the filter. It replaces the tabs, segments, dropdowns and chips
    but not the text box, so typing isn't lost. Without the script the
    form's `Filter` button sends the same GET, and the chips and `Clear
    filters` are plain links.
  - The tab remembers the index's last query, archived view included
    (`sessionStorage`), so the top bar's home link, `q`, and the other
    links to the index go back to it filtered as you left it. (A posted
    review's list link is the exception: it may go to a group instead; see
    Confirms.) A bare `/`
    reached from another page, typed, or redirected to, shows it again.
    Back, Forward, reload and moves within the index (hiding archived
    PRs, clearing) take the URL as it is, and the index unfiltered
    forgets what was kept, so a cleared filter stays cleared. A new tab, such as a PR opened in one from the index,
    starts with no session storage, so it takes the query last set in
    any tab (`localStorage`). Without the script, or with storage off,
    those links go to a bare `/`.
  - Under a filter a tab, its chip, a list's heading and its boxes' headers
    say `2 of 8`. A box the filter empties keeps its header, "0 of 8 PRs", so
    its tick and its copy stay; a part of Ungrouped that folds by itself is
    left out. Under the heading, the
    hidden-PRs banner says what the filter hides; the tab line's note says
    how many the recency window does. The window's count is of PRs outside
    the window, which the filter never sees, so it doesn't follow the
    filter.
  - Showing or hiding archived PRs, picking a window, and archiving or
    reviewing a PR now from the index all keep the filter.
  - Changing the filter keeps the selected PR selected, as the refresh
    does, while the filter still shows it; removing a chip, `All` or
    `Clear filters` does too.
  - A click in the toolbar leaves the keys with the lists; only the text
    box keeps focus. From the keyboard, `f` focuses the text box, Tab
    moves through the segments and facets, Space ticks one, and Esc
    goes back to the lists, where j/k move among the rows the filter
    leaves.
  - Wide windows (wider than 1000px, where rows reflow) put the toolbar
    in a sticky left column, which scrolls on its own if it is taller
    than the window; the recency window's chip opens inline in it. At
    1000px and narrower the toolbar sits above the lists as one row of
    segments, search and dropdowns that wraps, as it did before the
    column.
  - The TUI has no filter.
  - **Group rows.** The open groups are boxes of the tabs: review groups
    in Reviews you owe, groups of your PRs in Your PRs. They go by name, A
    to Z whatever their case (`groups::name_order`), and Ungrouped is always
    last, so a group is where its name says and no box jumps as its PRs
    start or stop needing you: the gold rings and the folds say which do. Each group is a group row with the rows of its members the
    tab lists under it, in the group page's order (repos in paste order,
    stacks top first, then loose PRs); those PRs show only there, and
    the PRs in no group of the tab's kind are in Ungrouped. A group of your PRs with none in it,
    every one cleared or removed, has no row: it stays open, so the pickers
    and `labels list` still offer its name, the next PR added brings its row
    back, and `/groups` lists it. In a group of your PRs its merged and
    closed members have a row too, and one GitHub no longer shows, led by
    how it ended, until cleared or removed: they count in "3 of 5 PRs", not
    in the tab's count or the filter's, and a status or state picked in the
    filter hides them. A PR of yours in a review group stays in Your PRs,
    ungrouped there, with "Remove from" its group in its "group" menu. A
    group is one outlined box with rounded corners: its row is the title
    bar, its members sit under it in the same columns as other boxes'
    rows, so the tags of the whole list line up, and the outline closes round
    the bottom (round the row alone when folded). The box answers hover and
    selection of its row or any member, each state its own look:
    - hovered, nothing in it selected: a light grey tint (`--raise`) over
      the box, and the title bar the full grey, raised a little
      (`--lift`), as a hovered row is grey where a selected one is accent;
    - its row or a member selected, not hovered: the same in the accent,
      a light `--select` tint and the title bar the full `--select`;
    - selected and hovered: the accent with a grey layer mixed in, the
      box `--select` over `--raise` and the title bar a stronger accent
      (`--sel`) over grey, so hovering a selected group still answers and
      never reads as hover alone;
    - a member row hovered or selected has its own row look over the
      box's tint, as on any row. With
    no PR listed in the tab, its group rows come before the tab's "No
    reviews requested." or "No open PRs of yours."
    - The row is one line: the fold button, the box to tick, the name (its
      `title` has it whole, and CSS truncates a long one), the segmented
      bar, and at the end the count of its rows, "5 PRs"; the rings on
      those say which need you. The bar and the count have most of the line, in columns that take nothing from what's
      in them, so the bars line up from group to group. The rest is in the
      bar's popover (see Group page, Counts), the key to its colours: after
      the counts by state, where the group came from ("Quinn · pasted Dec
      9", each part left out when absent; a group of your PRs, which nothing
      pasted, says "created Dec 9"), and "1 more not polled" for members a
      refresh should poll and doesn't that the bar counts by your drafts or a
      run instead. On a narrower window it's still one
      line, with a shorter bar, and where the actions would reach over the
      name they leave out their keys; on a phone the bar goes under the
      name, and the selected row's actions under that. There's no "yours"
      marker: the Your PRs tab already says whose PRs they are. The group
      page, with no tab to say so, has the marker, and so has the Kind
      column of the table of groups.
    - The bar has one segment per state with members, as wide as it is
      many, with a gap between two, so neighbours part without relying on
      their colours. They run from what's left to do to what's over: what
      asks for you, what's held, waits or is under way, what's settled, what
      isn't polled, in a quiet grey, then merged and closed. A full colour asks for you or is settled or under way;
      an outline waits (left in ink, as it asks for you, a PR that waits on
      its reviewers in grey), but for the two below, and yours or a draft is dashed;
      and its `aria-label` spells out every count, zeroes included. It is
      an SVG, since the CSP allows no inline `style` to size a flex item,
      and everything in it is an integer. Counts, order and words come from
      the group page's own code (`labels::counts` and `segments()`), so the
      two can't differ. A group of your PRs counts each by its
      chip's status (`labels::MINE_SEGMENTS`: changes requested, ci failing,
      drafted, commented, needs review, needs re-review, approved,
      mergeable, draft, not polled, merged, closed). A segment means what a tag of its colour does:
      changes requested and ci failing are red, drafted and commented ink, as
      on your PRs' rows. No two are full in one colour: ci failing and
      drafted are outlined in theirs. The
      fills are the bar's own (`--bar-*`), in both themes, as are the
      popover's swatches: a tag's tint has its word on it, and without one
      it disappears into the page. Any two segments can touch, since those
      between them may be absent, so a test holds every pair of full ones
      apart, to a colour-blind eye too. The bar opens the counts' popover (see
      Group page, Counts).
    - The filter and the recency window apply to the members, as to any
      row: the bar counts every member, but only the members the filter
      and window leave are listed. With some filtered out the count
      reads "1 of 3 PRs", counted against the members the tab lists before
      the filter. The bar can so count more than the header does. A group with none shown
      still shows its row, so its actions stay in reach.
    - The row is a list row: `j`/`k` select it, with a PR row's hover and
      selected look, and its actions show on hover, on the keyboard's focus
      or selection, and while its More menu is open, their keys only on the
      selected row. A mouse click selects the row too, but its actions go
      when the mouse leaves it, until the keys select it. They cover the
      count and the end of the bar, on an opaque strip in the accent's tint
      (`--select`) no wider than they need, a stronger one (towards `--sel`)
      where a selection already tints the row. The strip lets the mouse through between the
      actions, so a hover there still opens the bar's popover and a click
      still folds the group; with the bar focused, as by `d`, and the mouse
      elsewhere, the strip gives way to it. Copy for Slack (`C`), then
      Review all left (`R`, review groups with PRs left; its card always
      asks, and leaves out a PR whose changes reach `.claude`, as the group
      page's does) or Clear merged & closed (`X`, groups of your PRs with
      some to clear; it comes back to the index, whose note has the Undo),
      Paste into group (`b`, Paste a batch with the group preset, as
      `/intake?group=<id>`), and More: Open group, a link to the group page,
      which that page's own More leaves out, then Rename, Ungroup and
      Delete, the group page's cards. A click elsewhere closes the menu, as
      Esc does, and folds nothing. They're words in the rows, which have
      many of them, and buttons on the group page, as they're what it's for.
      Started from an index row, Review all left (`R`), Rename and Ungroup
      all land on the group page (Ungroup's with its Undo), and Delete on
      `/groups`; each adds that page to the browser's history, so Back
      returns to the index. (An action's landing elsewhere replaces the page
      it started on.) Copy for Slack copies the text the row carries hidden,
      the group page's.
    - `Enter`, or a click anywhere on the row but its actions and its box,
      folds or unfolds the group, the name and the bar included, and selects
      the row, with the focus on the name too; dragging to select text does
      nothing. A tap on the bar opens its popover too, as there's no hover
      to. The name is still a link to the group page, for the browser's ways
      to open one in a new tab (as Ctrl, Cmd or Shift with a click, or a
      middle click, does anywhere on the row), and for a page without the
      script.
    - A group folds by `h`/Left and unfolds by `l`/Right on its row, by `z`
      on it or one of its PRs, by `Enter` or a click on the row, or by its ▸
      button; `h` or `z` on a member folds the group and selects its row. A
      folded group keeps its row, and `j`/`k` skip its members. The fold is
      remembered for this browser (the `sanic-review.groups` map, by the
      group's `label-<id>`), and wins from then on, except that a filter opens
      each group it leaves a PR of, for as long as it's on (see Ungrouped's
      parts above). One it leaves nothing of stays as you left it, or else
      folded. With no filter, one you've never folded or unfolded starts folded when none
      of its shown PRs need you, as its row already says what there is, and
      unfolded when some do, and while the PR you've selected is in it. The server says which
      (`data-starts-folded`) and the script folds it, as the page loads: a
      group that's open stays open through the live refreshes until the next
      load, even once nothing in it needs you, since you may be reading it,
      while one that starts to need you opens. Without the script every group is open, since
      nothing there could unfold one.
    - **Ticks.** Each group row has a box to tick (`t`), and Copy for Slack
      from any row, by its button or `C`, takes that row and every ticked
      one, as one post: Reviews you owe's, then Your PRs', each its groups
      by name and then Ungrouped, as the page has them; the buttons then say
      how many ("Copy 3 groups"). While any are ticked a bar in the corner
      says how many, copies just those, and unticks them all (`T`), and
      `C` with no group selected copies them too. The script keeps the
      ticks by row, for the tab's session (`sessionStorage`), so a refresh,
      a copy, or a visit to another page leaves them, and drops one whose
      row is gone. The server renders each row's text, and the script only
      joins it: when any row has quoted stacks, those without use their
      typed-bullet HTML (`SlackCopy::typed`), with a `<br>` between groups.
    - **Ungrouped PRs.** Each tab's box of its PRs in no group is one like a
      group's, with a dashed outline: a header with the fold button, the box
      to tick, "Ungrouped", the bar and the count, over its rows, those that
      need you first. It folds as a group does, by the same clicks and keys,
      but starts open whatever is in it. It has no page, so its name isn't a
      link, and its one action is Copy for Slack. That takes the PRs in no
      group that the tab lists before the filter, so within the recency
      window, whatever the filter hides, less the archived ones, in the order
      of a group of the tab's kind; one hidden as approved is in neither. The
      header counts the rows all the same. Alone they're copied with no
      heading; with groups, under "Other reviews" or, for your PRs, "Other".
    - The rows are inside `#panes`, so the lists' refresh and the
      filter's submits bring them, with no out-of-band swap of their own.
      A More menu open as the lists refresh opens again. Nothing here posts or starts anything but through those
      actions, and every label name and source goes through the page's
      escaping alone.
  - `/groups` is where groups are managed: one table of the open groups,
    then the empty ones of your PRs under "Empty", then the past ones under
    "Finished & ungrouped", most recently ended first. The open and the
    empty ones go by name, as on the index. The open ones say how many of
    their PRs need you, whatever the index's window hides: "2 for you", as
    the group page does. `/groups?closed=1`, once a page of the
    past ones, redirects to `/groups#past`; any other `closed` value but 0 is
    a 400. Every group has the same columns: its name (a link to its page,
    cut short with the whole name as its `title`), whether it's yours or a
    review group, how many PRs, its source, when it was pasted or created,
    how and when it ended ("finished Dec 9" or "ungrouped Dec 9"), its bar,
    then a column for each action: Copy for Slack, Paste into group, Rename,
    Ungroup and Delete, with no More menu. What a group lacks leaves its
    cell empty, so the columns stay put: Paste, Ungroup and the bar on a
    past group, the bar and Copy on one with no PRs. Review all left and
    Clear merged & closed stay on the index and the group page.
    - Its column heads are small dim text, and its headings are the lists': "Empty"
      and "Finished & ungrouped", and a past group's name neither
      bold nor in full ink, like the title of a finished PR.
    - The actions are the group row's: the same cards and routes, and the
      same Slack text. The cards' links carry `back=/groups`, and Rename,
      Ungroup and Delete, or cancelling them, come back to the table, a
      refused name's card included. No other `back` counts: with one, an
      action lands where the group page's does. Ungroup, which moves the
      group to Finished & ungrouped, leaves a note above the table with its Undo, which
      comes back there too. The note is outside `#groups`, so a refresh
      leaves it.
    - Nothing reopens a past group but the Undo of the Ungroup just done.
    - The past groups only grow in number, so they're all drawn from one read
      of the labels, with nothing of their members. That's why they have no
      bar, and why their Copy for Slack has no text in the row: the script
      reads it from the group's page when asked, saying "Copying…" until it
      has it. It gives up on a page that doesn't answer, says so when the
      group is gone, and leaves the clipboard alone if another copy was
      asked for meanwhile. An open group is loaded
      whole, as on the index, and carries its text hidden; one deleted or
      closed meanwhile is left out until the next refresh.
    - `j`/`k` select a row, `Enter` or a click opens its group, `C` and `b`
      work as on an index row, `d` too on a row with a bar, and Esc clears
      the selection. There are no ticks: a copy takes the one group.
    - Too narrow for its columns, the table scrolls sideways on its own, the
      names staying in view, and a refresh leaves it where you scrolled it.
      Without the script the Copy column is hidden, and the other actions are
      plain pages.
    - The group page's crumb "Groups" links to `/groups`, and deleting a
      group lands there.
- **Top bar.** Every page's: home, where the page is, the runs as
  `ai: R←Q`, and a link to Settings. `R` is the running
  runs and `Q` the queued ones that start by themselves, in their turn; the
  arrow is runs moving from the queue to running. When the counts can't be
  read, it's `ai: ?`. A queued run that waits
  for you isn't counted, nor shown anywhere in the bar: an automatic
  review manual reviews hold, by the profile and author it was queued
  under, or one the `.claude` hold keeps because its changes reach
  `.claude` or its check failed, including one Review all left to start
  after a clean check, which manual reviews don't hold. One whose head
  isn't checked yet is counted unless manual reviews hold it, since it
  starts once the check passes. One started by hand is on its way to the
  worker and counted, unless its head isn't checked yet, or an earlier
  `serve` started it: then it waits for the check, or goes back through
  the holds as the next `serve` starts, and counts as an automatic one
  does until it's started again. A regeneration always counts. Hovering or focusing the runs opens a popover, as the rows'
  do, that stays open while the focus is in it: where syncing stands, "manual
  reviews" while they're on, or "manual reviews: <profiles>" while only
  some profiles' own hold theirs (see Manual reviews), linking to
  Settings, the queued and running counts in words, and a link to the
  queue. Clicking them opens the queue. The bar leaves pending drafts out: the
  rows' chips say which PRs have any to decide. Pending drafts are counted, in
  the lists and in the TUI, only from each PR's current run: its latest
  review or regeneration that succeeded, the one whose drafts you're
  deciding on; the page shows it unless a newer run hasn't succeeded. A
  regeneration copies the drafts it keeps, and a review with no update
  those it carries, so counting every run's would count them again. The total in the TUI's status bar is of the
  PRs its lists show: open, within the recency window, and archived only
  while archived PRs are shown. The bar's Refresh now button (`F`) asks
  for a sync now and
  says the answer as a notice (see Refresh now under GitHub ingestion).
  From the click until that sync is over the button reads "Refreshing…"
  with an arrow going round, in the blue of a running review, in the same
  width, on every page and in every tab, whoever asked; the arrow is still
  under `prefers-reduced-motion`.
  Whether a refresh is under way is `serve`'s to say: in the page as it
  loads, in the answer to the click, and in every heartbeat's, so one that
  is refused, fails or ends stops it. It also stops when the click or a
  heartbeat gets an error or no answer, until an answer says it's still
  going; a heartbeat sent before the click was answered doesn't count. A
  click with no answer in time says only that it may not have started,
  since `serve` may have taken it. A screen reader hears it start, and how it ended, once each.
  Pressing it again meanwhile asks again, as above. Syncs `serve` starts
  by itself don't show on it: with a tab in front they come round so often
  that the button would keep flickering, and the popover says "syncing…".
  Where syncing stands, in the popover: "syncing…", "paused for
  12m", "budget low until 14:00" (the reset as a time of day in your own
  zone, so it stays true on a page that isn't reread), "sync failed:
  <the error's gist> · synced 3m ago" (see Sync cadence) or "synced 3m
  ago". Syncing held back or failing, or `serve` not answering, also
  shows in the bar itself, after the runs, in a word or two ("paused for
  12m", "budget low", "sync failed", in red, "server down"), so it's seen
  without opening anything. Each page reports whether its tab is visible and when it was
  last used, which sets how often `serve` syncs (see Sync cadence), and
  the answer brings where syncing stands, so the status is current on
  every page, not only those that reread the counts. While `serve`
  doesn't answer, it reads "server down · synced 3m ago" (see Live
  refresh).

  After the home link and the page's crumbs, on every page that has the
  bar, sits the Review any PR box (placeholder "Review any PR: URL or
  owner/repo#123") with a Review now button, which adds the PR and so
  queues its review, as a request would (see Review any PR by URL); with
  manual reviews off nothing holds it, so it runs once its head's
  `.claude` check passes. While manual reviews hold reviews, the runner's or any profile's (the top bar's "manual reviews"
  badge), it has two instead: Add, first in the form so Enter in the box
  presses it, which adds the PR and queues its review as the config's
  rules decide, and Add and review now, which also posts `start` to start
  it. The PR's profile isn't known until it's fetched, so any profile
  holding shows both, and Add's review isn't always held: where manual
  reviews don't hold the PR's profile, or its author is one of
  `auto_review_authors`, it runs once its head's `.claude` check passes.
  Add's title says so ("Adds the PR; your review rules decide whether a
  review starts"). The buttons show only while you're in the box or it has something in it,
  since buttons for a box you aren't using, one of them solid, draw the eye
  from what the page is for on every page. Until then they're hidden from view
  only: Tab and a screen reader still reach them, and Tab shows them. They take
  their room from the box, so nothing beside it shifts. It's a plain form posting `pr` and the CSRF token to `/review-any`
  (see Review any PR by URL), so it works without the script: success is
  the redirect to the PR's Review now card as a page of its own (or, from
  Add and review now with the review started, its page), and an error is
  the endpoint's error page.
  With the script it's sent in place: the button is disabled and a "Looking
  up the PR…" notice stays up while the lookup runs (it may take a while,
  as it waits for the head's check), the card then replaces the page, and an error shows as the
  notice, which stays until a key or click, with what was typed kept and
  the box focused to fix it. Leading and trailing whitespace is trimmed
  before sending; everything else is the server's to read. The box sits
  outside the counts, so the index's refresh never replaces what's typed in
  it. Review now and Add start nothing by hand: the review `serve` queues
  for the added PR is decided by the config's rules, and goes through the
  `.claude` hold. The card is always opened as a page, never as a dialog,
  so `dashboard.confirm_local_actions` can't let it start one. Add and review
  now starts a review by hand, past manual reviews, only where Review
  now's post would, and never for a PR with a `.claude` hold of any kind
  (findings, a failed check, or a head not checked yet): that lands on the
  card, with its warning or wait, and starts nothing. The error and
  "Another site sent you here" pages have no bar to hold it.

  After the Review any PR box, on the same pages, sits a Paste a batch
  button with its `b` keycap: a link to `/intake`, which the script opens
  as a dialog over the page and which is a page of its own without it
  (see Paste a batch). Beside it is a plain link to `/groups`, there whether
  or not there are any groups, so finished ones are always in reach.
- **Live refresh.** No part of a page rereads itself on a timer. The
  presence heartbeat (see Sync cadence under GitHub ingestion), every
  second while the tab is visible, is answered with a change token, which
  the page only compares: when it differs from the one the tab holds, the
  tab fires a change event, and each part that rereads itself sends the
  htmx request it always did, on that event. Those are the index's lists
  and counts, the queue, a group page, the list of groups, the status strip's head part while
  a review is on its way, the PR page's threads section while it's
  refreshing, its Context while an agent can still ask for more, Files changed while the diff is fetched, the submit preview
  and the revise card while they wait for comments, a run's output
  tail, and the calls of data tools that are going, with what says that there are
  new ones. A page starts with the token as it stood when its request came
  in, taken before the handler reads anything, so a change that lands
  while the page renders leaves the page's token behind and the first
  beat rereads (a page whose own request wrote, like a PR page recording
  the view, rereads once at its first beat for nothing). A hidden tab,
  which doesn't beat, catches up with the report it sends as it comes
  back into view. A beat goes a second after the last was answered, so a
  slow answer never stacks them.

  No reread waits for the pointer or the focus to leave a part: a held
  one would go on being held for as long as they stayed, so a tab left
  with the focus on a queue button never refreshed. Instead, the click a
  swap could misdirect is guarded. Before a reread swaps, the page notes
  what's under the pointer (the clickable thing there, which row it's
  in, and where it sits); as the swap lands and again as it settles, it
  looks again, and if that changed or moved, mouse presses and clicks
  do nothing for a moment (`CLICK_GUARD_MS` in `app.js`). The cursor
  says so meanwhile, the part that moved shows a fading ring, and a
  click swallowed rings what it fell on; a press swallowed takes its
  click with it, however long it's held. A swap that leaves what's
  under the pointer where it was, or a pointer off the page, arms
  nothing. Keys are never held: the focus is kept across a swap, by id
  (the filter box, the queue's buttons, a group page's controls), else
  by its place in its row, else on its row, else on the part, never
  dropped on the page; a control in its place that's now disabled (a
  queued run's up at the top) leaves it on the part, so the next key
  can't press a neighbour. A saved draft card still waits for a pointer
  press in progress to end before it swaps in, which every press does.

  A reread that fails, with an error status
  or no answer, or that isn't answered within a limit, is owed,
  and asked again after a long while or at the next change,
  whichever comes first: htmx sets no limit of its own, and queues a
  part's later requests behind one that hangs, so without one a single
  stalled reread would keep that part from ever rereading again. A
  reread that swaps settles what the part owed. A change that comes
  while a part's reread is on its way asks it again once that one is
  done, since its answer may predate the change; where the swap replaced
  the part, which drops the request htmx had queued for it, the part
  that took its place is asked. While `serve` doesn't answer, or the tab
  is hidden, it isn't asked at all, and waits for the next answered
  beat. A change meanwhile asks every part, the owed one included. Your
  own forms and buttons never wait on any of this.

  For a tab that falls behind to leave evidence, a beat carries the token
  the tab holds, and `serve` logs at debug when it answers another: the
  tab, the report's number, whether the tab was in view, the token it
  held and the one it's told, and the store's `data_version`, on a line
  with its own time. Every report is logged at trace, so a tab that
  stopped beating shows as its reports stopping. Neither is in the
  default log; `RUST_LOG=info,sanic_web::sync=debug` (or `=trace`) turns
  them on, in `serve.log` under the TUI. The page logs to the console at
  debug each change it rereads for, each reread that failed or didn't
  swap, each asked again, each beat's answer let go because the tab hid,
  each time the click guard is armed, and each click it swallows.

  The token changes when anything a page shows may have: the store (its
  `data_version`; see Change token under Storage), a running run's output
  (the sizes of its transcript files, which are written outside the
  store), what `serve` holds in memory that a page shows (where syncing
  stands; the config as loaded, which the settings, the run settings and
  the mirrors read; the reviews the scheduler has due, the skip rules and
  the recency window; the PRs an asked summary or detail fetch is on,
  which
  their pages say are refreshing; what each run the gate holds waits for;
  a head diff's background fetch), the minute, so "synced 3m ago", "queued
  4m"
  and the like stay true to the minute on a quiet store, and an id `serve`
  picks as it starts, so a restart always changes it. Its shape is the
  server's alone.

  **Server down.** When a heartbeat gets no answer (the fetch itself
  fails, or no answer comes within a limit, since a fetch left hanging,
  say through a tunnel that stalled or across a laptop's sleep, would
  otherwise stop the heartbeat for good), the tab sends no part's
  request. The top bar's sync status reads
  "server down · synced
  3m ago", the age the last answer gave, ticking on in the page (just
  "server down" if it had none), and the tab tries again, waiting longer
  after each failure, up to a few seconds. The first answer puts the
  status back and rereads every part once, whatever its token. So while
  `serve` is down the console has only the browser's own line for each
  failed heartbeat: htmx, which logs every request that fails, sends
  none. A part's request already on its way as `serve` stops can still
  fail and be logged; that's accepted. A heartbeat answered with an
  error status isn't the server down: the status stays as it was (or,
  after "server down", says "server error · synced 3m ago"), nothing
  rereads, and the heartbeat backs off the same way until an answer. The
  notifications poll, which runs
  in a hidden tab too and so keeps its own timer, backs off the same way
  (see Notifications).

  **A restart.** A restarted `serve` has a new CSRF token, and the guard
  refuses the old one the page holds. A heartbeat refused so takes the
  new one from `GET /csrf` (see Security), puts it in the page's htmx
  header and in every `csrf` field on the page, and goes again; the
  answer then rereads every part, since a restart always changes the
  change token. Nothing reloads, so what you've typed stays. If the new
  token is refused too, or `/csrf` answers with an error, it's a
  heartbeat answered with an error, and if `/csrf` doesn't answer, one
  with no answer, each backed off as above. A fault in the page's own
  handling of an answer is logged to the console, and the next beat goes
  as usual. Known limit: a restart onto a
  new
  build doesn't bring its `app.js`, or a new shape of the page outside
  the parts that reread, into a page already open; reloading does.
- **Queue.** `/queue` lists every queued and running run in the order
  they'll run: running ones first, marked `▶`, then the queued ones
  numbered. Each row says the PR, its author, whether it's a review (and
  its trigger) or a regeneration of a run, the head it reviews, its
  profile, and how long it's been queued or running; a previous attempt's
  error shows as one dim line. Each has the tag its PR's row has on the
  index for such a run (`index::queued_tag`), so a hold reads the same in
  both: `Running`, `Queued`, `Checking .claude`, `Held` by manual reviews, or
  `Touches .claude` and `.claude unchecked`, which win over `Held`. Lines
  over the list say what manual reviews and `.claude` hold, and that it waits
  for you to start it. Empty, it says so.

  `↑` and `↓` move a queued run one place. That's what runs next, not a
  hint: the worker takes the first queued run in this order. A move is
  relative, so it means the same thing however the queue changed since the
  page was drawn; moving a run that has started meanwhile is refused rather
  than moving the wrong one, and a press at either end just redraws. A
  running run can't be moved: its place is behind it.

  Clear stale (`S`) drops the queued reviews of every stale PR (see Stale
  reviews) at once. It asks first, on a card that says how many, and asks
  again if more have gone stale by the time you confirm (always as a card,
  whatever `dashboard.confirm_local_actions` says, so a changed count is
  seen); the card it leaves lists each PR and why. It writes the store directly, as
  archiving does: none of those runs has started, so `serve` has nothing
  to stop.

  Cancel asks first, on its own card, worded by state: a queued run has
  spent nothing, while a running one's agent is killed, its worktree
  removed and its drafts lost. Nothing is posted to GitHub either way, and
  `r` can review it again later. With `dashboard.confirm_local_actions`
  off it's cancelled on the click or `c`, and the page it returns to
  says which it was. Cancelling is one-shot: it doesn't stop a
  later trigger from reviewing the same head, and a new push always does.

  The list rereads itself when something changes (see Live refresh),
  keeping the focus on the button it was on, and a click that a reflow
  would land on another row's button is swallowed rather than sent.
  Cancel is only here, not on index rows: a PR can
  have a queued review and a running regeneration at once, so a per-PR
  button wouldn't say which run it kills.
- **PR page.** A header, tabs, and under them the drafts beside a sidebar.
  The header has the title and its `#N`, with View on GitHub; a line of
  the PR's chip and modifiers, as its row on the index or a group's page has
  them, whether or not either list has it (`index::status_tag`), with your own
  PR's local tags in a part that rereads itself (`Local copy` when there are
  none, over the same popover), and
  `Archived` if the chip doesn't say it; `by <author>`,
  `<head> → <base>`, its commit count, and its checks (`CI passing`,
  `CI pending`, or `CI failing` in red, by the required ones, or `CI
  failing` as its row has it when only optional ones fail), unless the chip
  says those or nothing polls the PR. The answer to a decision on a
  draft brings the chip with the card, since it counts the drafts. The branch
  names, count and checks are as last polled (see Storage), and a piece
  GitHub hasn't sent is left out, not guessed; branch names are text,
  never links. Under it the latest run's status, a shape before its words.
  With nothing about it under way, held or wrong, it's a plain line, so the
  drafts start as high on the page as they can: `Review ready.` (run N, when it finished, its commit
  and whether that's still the PR's head, its effort if set, how long it
  took, and a word for what stops another review, such as a skip), `Not
  reviewed yet.` with the PR's status word, or a cancelled or superseded
  run's status. Otherwise it's a banner in its state's colours: `Review
  running` since it started, or `Review queued.`, linking its output;
  `Held: manual reviews.`, or for a `.claude` hold, which wins, `Held:
  .claude changes.` or `Held: .claude unchecked.` in that hold's colour, or
  `Review queued.` while the check runs, with a line under it that says so;
  or the first line of a failed run's error with its
  output. The buttons are in the banner, or by View on GitHub when there's
  only the line:
  Chat with the agent (`c`), when the PR has a chat, and Re-run (`r`),
  when Review now would start a review. Re-run is the Review now link: it
  opens the same confirm card, which goes through the `.claude` hold, and
  starts nothing itself. Under the status, unfolded over both views, a line
  says when the shown run isn't the latest, with a link to that, and one when
  its agent couldn't use sanic-review's tools. A `.claude` hold's warning, unchanged, follows the
  status. Then the description, folded. The page shows the newest run by default,
  whatever its status; `?run=N` picks another, so a run that is queued or
  running is what you see while it goes, and the drafts of the run before
  it stay at its `?run=` link and in the list. The list (`#runs`, "Run
  history (3)", folded in Run details, since it's for when you wonder how
  the drafts came to be; a page opened at `#runs` unfolds it) numbers the
  runs as Run details does, and a regeneration says which run it revises, linked, or for one
  draft, which draft of which run, and your instruction's first line,
  which opens to all of it. A run with no update says so in place of its
  status, with its note's first line, which opens to all of it. Then the
  tabs, Review and Files changed (see Files changed), the shown one
  underlined in the accent colour, with the run's draft and file counts;
  they show only when there's a diff to show (see below for a run that
  hasn't succeeded). Under Review, the main column
  and a sidebar, which stays in view while it fits the window. On a
  narrow window the sidebar's sections go under the drafts, except Your
  review, which is one line over them that stays in view, as it is over
  the files: the tally, Accept all, the verdict and its two buttons.
  Under everything else, the verdict would be out of reach while you
  decide. The sidebar
  has, in order: Your review (how many drafts are decided, "D of T
  decided" and how many are left, a bar of accepted and rejected, a list
  of every draft, Accept all, the verdict as three cards (Comment, Approve,
  Request changes, each explained on hover) with "Agent suggests" on the
  suggested one and its key, 1, 2 or 3, then two buttons, "Accept N and
  preview" ("Preview" with none to accept) and "Preview only the N
  accepted", and "Nothing is posted until you confirm the preview."; see
  Submit); Reviewers (each
  person's latest submitted review, newest first, bots left out, and
  you as Requested while a request to you stands; none, no section);
  Run details (which run is shown, "2 of 3" and when it finished, if there
  are more, its commit and whether it's the head, profile,
  effort or "profile's", the skills its procedure check reported, how
  long it took, a link to its output, and folded, the run list and what it
  had, see Context); and the
  actions: Agent…, Ignore by title, the effort and Archive. They are in
  `#pr-actions`, which `r`, `x`, `i` and `c` act on, as they did in the
  header. The list of drafts is in the page's order: each has a mark for its
  status (the word, to a screen reader), its `path:line` and its severity,
  red for a blocker or major one, and a decided one steps back, so it says
  which are left and not just how many. A click goes to that draft and
  selects it. The selected draft's line has a bar at its side and bold type,
  and `aria-current`. The script keeps the marks current as you decide and
  move, and a long list scrolls so the verdict stays in view, by itself to
  the selected draft, leaving the page where it is. The lines that have no room for
  the list, over the drafts on a narrow window and over the files, have the
  tally of each status instead. The main column has then the drafts of the shown run. A shown
  run that hasn't succeeded (queued, running, failed, crashed or
  cancelled) has none, and no Your review. Its tabs are still there when
  there's a diff to show: Review, with no count, is the status panel below,
  and Files changed shows the diff of the PR's current run (its latest
  that succeeded) with that run's drafts in it, even when the shown run
  wrote its own `pr.diff` before it failed, laid out as the files view of
  that run but with no Your review bar: the files view's head names the run
  and links to its page, where its review is submitted, and the strip over
  it says when the PR has moved on since that run's head. When no run that
  succeeded has a diff, Files changed shows the shown run's own `pr.diff`
  instead, if it got as far as writing one, with no drafts, and its head
  says that's why. When no run has a diff, as on a page with no runs at
  all, Files changed shows the PR's diff at its head (see Files changed).
  Under Review, its
  main column holds a status panel where the drafts would be, with the run's status (and since
  when, while it runs; the first line of its error, when it failed), a
  link to its output, the run log (below) and, when the PR has a run that
  succeeded, a link to that run's drafts. The sidebar then has Reviewers,
  Run details and the actions, with no Agent… (that needs a succeeded
  run's session). When the open run log sees its run end, the page
  redraws its `main` in place (and the top bar's counts): the drafts for a
  succeeded run, the failure panel otherwise, as a fresh load of the same
  URL shows. The drafts end up where the log was, since `app.js` scrolls by
  how far `#drafts` moved, and the tail's words ("run succeeded", "run
  failed — …") go to the notice. While you're typing in the page, have
  unsent text in a field, or a confirm card is open, nothing is swapped: the
  tail gets a "Show the results" button instead. A user who remembers the
  files view is sent to it afterwards, as a fresh load would. When you go
  back to the page, from the preview or anywhere, the browser may show it as
  it first loaded or as you left it, so the script asks for it again and
  redraws the drafts that differ, or all of `main` if the PR has other drafts
  now or some have been posted: what it shows is what would be posted. A
  draft's box saves as you leave the page from inside it too, by a shortcut or
  by closing the tab. The tab keeps that text, and what it was typed over,
  until the PR's page next loads there with that draft on it, which asks for
  the page again the same way: so a reload answered before the save shows the
  saved text, and text the server didn't take is back in its box. Your place
  stays, and text you'd typed and not saved is kept in its box, open; where a
  draft that has it can't be edited any more, the drafts are others, or some
  have been posted, the notice says to copy the text and reload. If there's no
  answer, the notice says the drafts may be out of date. A note to the agent
  that you haven't sent is kept the same way as you leave, and is back in its
  box, open, on the page's next load. Nothing else on the page is live, but
  for what Live refresh names: a run queued from elsewhere isn't picked up
  until a reload.
  The **run log** is the shown run's agent output as a CI-style log: a
  fixed-height (`min(28rem, 60vh)`), scrollable, dark monospace box, a
  code panel the same in both themes, headed "Agent output" with the
  run's status and a link to the output page. For a queued or running run
  it is open in the panel, between the status line and the link to the
  drafts, and loads at once; for a failed, crashed, cancelled or
  superseded run it is a closed `<details>` in the panel, and for a
  succeeded run one at the end of the Review tab's main column, after the
  drafts and before the threads (not on the Files view). A folded one
  loads when first opened (`hx-trigger="intersect once"`, which a closed
  `details` doesn't satisfy), so the page never reads a transcript: the
  server renders only the box's shell, with a placeholder tail whose
  `hx-get` is the output page's fragment URL from offset 0. That is the
  same route, renderer and 2s poll as Run output, not a second mechanism,
  so retries into session 2, long transcripts and a run that ends or
  disappears behave as there (a finished run's "Load more" is a click in
  the box). `app.js` keeps a box pinned to its newest line: before a swap
  into it, it notes whether the box was within 24px of the bottom, and
  after it scrolls to the bottom if so; scroll up and it leaves the box
  alone until you scroll back down (GitHub Actions' behaviour). The box is
  a `role="log"` with `aria-live="off"`, focusable for keyboard scrolling,
  and without JS shows "Loading the output…" and a link to the output
  page. A succeeded run's drafts open with
  "What will be posted", with no line under it to explain: what isn't
  posted says so on its own strip ("Private note · not posted", in words, as
  colour alone wouldn't say it in both themes), and that nothing is until
  you confirm the preview is under Your review's buttons. Under it is the summary, as the "Review body" card
  ("from you, as the top of the review", with its private-note strip),
  then "Comments on the code" with how many of the comments are pending, accepted and
  rejected (and posted or dismissed, when some are; the summary is in
  none of them), which the script keeps current as you decide, and at the
  right the PR's existing threads (see Existing threads), and the
  comment cards; a run with none says so. A run with no drafts has no
  headings. Each comment draft shows the lines around its anchor from
  the run's `pr.diff`; one that isn't on a line of the diff is flagged as
  going in the body, and one a regeneration kept links the draft it
  revises. Each draft's `path:line`, and each thread's on the reviewed
  head, links to those lines on GitHub. While the reviewed head is still the PR's, that's the
  PR's Files changed (`#diff-<SHA-256 of the path>R10-R12`, `L` for the
  old side; the format is GitHub's as far as known, not checked against
  GitHub here), which isn't pinned: pinned to a commit, it would show
  only that commit's changes. Once the PR has moved on, it's the lines in
  the file at the reviewed head, for new lines only; old ones get no
  link. A draft that isn't on a line of the diff links to its lines in
  the file at that head. When the run's agent was shown your pending
  review on GitHub, a line over the drafts says how many of its comments,
  and that it's yours to submit there. A draft is a framed card, the same
  in the Review view, the Files changed view and when one card comes back
  from a decision, except that the Files changed view (with the script)
  shows an accepted one as a single line (see Files changed). Its header bar has a file icon and the `path:line`
  (the Review body card has neither) and, to the right, a tag for its severity, its
  confidence in dim words, and once it's not pending, which its buttons
  say, a tag for its status: accepted (with what it posts, as
  "reply in X's thread"), rejected, dismissed or dropped by the agent,
  posted. Under it are the dark diff, full-bleed; the existing threads it
  overlaps, each as a timeline; and the body, whose suggestion is a
  "Suggested change" box with the dark diff in it. A comment still to
  decide that overlaps a thread has its body in that thread, nested at
  the end of the timeline as a "Draft reply" (your avatar, "you", the
  tag), with the way it posts as one radio group under it, in the thread; the
  footer stays below. With no thread to sit in it has its body under the diff as
  ever. A draft with a private note from the agent
  has it as a strip of its own across the card, between the body and the
  footer: a lock, "Private note · not posted", a muted ground and a dashed
  top border, so it can't be taken for part of the draft; nothing in it
  goes in any request or the preview's review. The footer has Accept
  (`y`; "Post separately" when it overlaps a thread), Edit (`e`, with the
  script), "Ask the agent to revise" (`a`, as below) and, apart at the
  right, Reject (`n`); once decided, Undo or Restore (`u`) and Edit
  instead. Those keys act on the selected draft, so only its buttons show
  them; the other cards' buttons are just their words. A posted or stale
  draft has no footer. Accept is solid on the selected card alone, and
  outlined on the others, which it still accepts with a click, so a page of
  drafts has one place to look rather than a column of solid buttons. The selected card has a
  ring in the accent colour, and a rejected one folds to its header and
  one line of its body.
- **Files changed.** The Review and Files changed tabs switch to a view of the whole
  diff the run reviewed, laid out as GitHub's Files changed tab, and back
  (`f`). The URL says which (`?view=files`), so it's linkable, and the
  page of a run that succeeded, opened without one, shows the view this
  browser last picked there. Any other PR page (a held, queued, running
  or failed run, or none) opens on Review, its status panel, where the
  review is started, and picking a tab on it isn't remembered. It says
  which head the diff is at; the status strip over both views says when
  the PR has moved on since. It has no sidebar, so the diff has the width:
  Your review is one line above it instead (progress, tally, Accept all,
  the verdict and its two buttons, the same form and rules), which stays in view,
  and the actions and Run details are in a folded "PR actions and run
  details" under the files. The
  Review body card and the drafts that aren't on a line of the diff come
  first, with no headings of the Review view's;
  every other draft is under the line it ends on, its lines marked, with
  the drafts view's card and controls, and each existing thread on the
  reviewed head is under the line it ends on. Lines are highlighted
  (syntect's pure-Rust regex engine, as classes `syntax.css` colours, the
  same dark palette in both themes), except in files too big for it and
  on very long lines. A big file with no draft or thread on it, or any
  such file once the page has shown a lot, is folded to a Load diff
  button that fetches it on its own. Each file's header has a fold
  chevron, what changed (added, deleted, renamed), its path, its `+`/`−`
  counts, View on GitHub (as its lines link) and a Viewed box. Under a
  line, the drafts and threads sit in a band of the subtle surface, their
  cards inset past the number gutters in unified. With the script, an
  accepted draft is one line there: its tag, the first line of its body
  as plain text, Expand and Undo. Expand opens the card (so does `e`);
  a card that comes back from a decision collapses again. Without the
  script nothing collapses.
  Beside the files, a list of them, headed by their folders (as the diff
  lists them, so a folder the diff comes back to is headed again), shows
  each file's base name, its added and removed lines, and tags for how
  many of your drafts (ink) and existing threads (an outline)
  are on it, with a legend under the list; a click jumps to the file, and
  a viewed file is ticked. On a narrow window it's over the files,
  folded. Each file
  folds, and a Viewed box folds it and keeps it folded for this PR at
  this head, which the browser remembers. Unified or Split (`s`) lays
  the lines out in one column or the old beside the new; like the view,
  it's in the URL and remembered. Long lines scroll inside their file in
  unified and wrap in split, so the page never scrolls sideways.
  Each hunk's header, and a row after the last hunk unless it has less
  than the diff's context after its change (so the file ends there),
  offer the unchanged lines the diff leaves out, a click's worth at a
  time up or down, or all of a short gap at once. They're read from the
  repo's mirror at the reviewed head (`sanic_web::Sources`, never
  GitHub), with the old file's numbers worked out from the hunks around
  them; when the mirror doesn't have that commit, there's nothing to
  expand.
  A PR no run has a diff of (no runs, or none that got as far as writing
  one) gets the PR's diff at its head instead, read from the repo's
  mirror with no worktree exactly as a review's `pr.diff` is, so the view
  behaves the same. It has no drafts, only the existing threads on that
  head, and its head says it was read from the local mirror. It's kept
  under the data dir by repo, PR, head and base, so a new head reads a
  fresh one and replaces the old; each is written whole or not at all,
  and a partial one a crashed or killed write left is removed by a later
  write once it's too old to be another page's. A page load never waits
  on the network: when the mirror lacks the head or the base, Files
  changed (the Review tab doesn't, nor count the files then) starts a
  fetch of them in the background, one per repo and head however many
  pages ask. Files changed says, in a plain line unlike a run's status,
  that it's fetching the diff, and that no review is running unless one
  is queued or running, and rereads itself as things change (see Live
  refresh) until the diff is there, or
  until a run's is, should one write its diff or succeed first: every
  layout of Files changed carries what the reread replaces. A failed
  fetch says why, and a page load tries it again only after a while. The
  diff of a succeeded run is shown even once the PR has moved past its
  head; the head's diff is only for a PR with none.
- **Context.** At the end of Run details, a folded line sums up what
  the shown run's agent had beyond the PR and what it went without
  (`crates/web/src/context.rs`), such as "Context it had: 2 snapshots, 3 searches,
  1 not given". A run with none of it has no line. Unfolded, it lists:
  - why its agent couldn't use sanic-review's tools, when `serve` couldn't
    offer them or Claude Code didn't connect to the bridge, as recorded once the
    agent has ended;
  - that it got only public repositories, when anyone may read the review, and
    which of those the profile names were left out for that;
  - its reference snapshots, what a resumed session was given back, and what it
    asked for, each at its commit, or stale, cut short or not given, and why;
  - its searches, with their filters, how many results the agent got, from which
    repositories, and how many were dropped, or why there was no answer;
  - the data tools it could call, and each call with its arguments and how it
    ended. What an agent got from one is only in the transcript, and what the
    commands said is in Tool outputs, which this links to.

  What a rule refused is outlined; what failed is red, since the review went
  without it.

  What a chat with the run asked for is marked as such. While the run is queued
  or running, or a chat with it is open (one that's over but not cleaned up after
  isn't), the part rereads itself from a route of
  its own, since loading the page records a view, and stays folded or unfolded
  as you left it. It's a `details`, so it opens with the keyboard as the others
  do. Security has what's done about the untrusted text in it.
- **Tool outputs.** `/tool-outputs` lists the calls of data tools, newest first,
  chats' included, and `?run=<run>` one run's (`crates/web/src/tool_outputs.rs`).
  Each has its tool, PR, arguments and state (waiting its turn, running, done,
  failed, timed out, cut short, not run), with the command's stderr and stdout.
  A call that's going is open and rereads itself as its command says more (see Live
  refresh), so that you see in time the address that a login prints. New calls
  come in above it. One that's over is read once you open it.
  A run's Context links here, and so does the status strip of a PR whose agents
  have had data tools, which names the one that's running.
  An `https:` address in the output is a link, which shows the whole of itself and
  opens in a new tab without a referrer or an opener. The rest is only text. A call
  whose output is gone says that it said nothing or didn't run, and one whose
  output can't be read says so.
- **Run output.** `/pr/<owner>/<name>/<n>/runs/<run>/output` shows what a
  run's agent did, for finished runs and live while one runs. It's linked
  from each run in the PR page's run list ("output"), the PR page's run
  log (which fills itself from this page's fragment route), the status strip's
  queued and running head ("watch"), the PR page's banner while its
  latest run is queued or running, the queue's rows ("output") and the
  index's in flight rows, whose `queued` or `running` word links to it. A
  header gives the PR, "run N of M" as the run list numbers them, the run's
  status, its reviewed head, when it was queued, started and finished, and
  links to `prompt.md`, `system.md` and, if there is one, `prompt.2.md`, each
  served as `text/plain`, at most 4 MiB, with a last line saying how much
  was cut. Below it is one section per agent session: `transcript.jsonl`,
  and `transcript.2.jsonl` when the procedure check made the agent retry,
  which starts only after the first has ended.
  A requeued run keeps its earlier attempt's files until its checkout is
  ready, so
  `transcript.2.jsonl` and `prompt.2.md` count only when written no
  earlier than the run's `started_at`.

  Each `stream-json` event is read leniently and rendered as one block:
  assistant text as Markdown through the same sanitising renderer as
  comments (uncached, so a long transcript doesn't push the drafts' renders
  out); thinking folded; a tool call with its input as JSON, folded when it
  runs past 600 bytes or 12 lines; a tool result folded with its first line
  and at most 64 KiB of text, saying how much it left out, and a failed
  one (`is_error`) open and marked "tool error"; the init event as one
  line with the model, tool count and skills loaded; the final
  `StructuredOutput` as "Final answer"; and the result event as a box with
  its subtype, turns, duration and cost. A `Skill` call is marked with its
  skill and `args`, an `Agent` call with its subagent type and description.
  An event with a `parent_tool_use_id` is a sidechain event: it's indented
  under a rule and labelled "in <that call>", linking the call. Grouping is
  by marking, not nesting, since the page arrives in pieces; a piece that
  lacks the call names it by link only. An event of a type this build
  doesn't know is a dim line with its JSON folded and cut to 4 KiB, and a
  line that isn't JSON says "unparseable line" with up to 500 characters.

  A response renders at most about 256 KiB of lines, always at least one
  whole line, and ends in a tail carrying the byte offset to go on from: a
  "Load more" button that also fires when scrolled to (at once, for a
  running run) when more complete lines follow. A line over 4 MiB is never
  held in memory: the reader counts past it and the page says "event of N
  bytes not shown".

  **Live follow is a reread by byte offset, not SSE.** The tail at the end
  of what's shown asks `/runs/<run>/output/<1|2>?at=<offset>` at each
  change the page hears of (see Live refresh; a running run's output
  growing is one) while the run is queued or running, and htmx swaps the
  answer in place of the
  tail: new events, then a new tail. The server renders it all, so escaping
  stays in maud and the page needs no rendering script; `app.js` only keeps
  the view at the bottom if it was within 80px of it (the run log's box
  has its own rule, under PR page). A reread fits the CSP's
  `connect-src 'self'` and the status strip's pattern, and it's stateless:
  the offset lives in the page, so there's no per-tab task, file watcher or
  reconnect protocol (SSE would need offsets for reconnects anyway, and
  hold a connection and a tail loop per tab). It's cheap: a reread is one
  store lookup, a `stat` and a read of only the new bytes. It's a GET with
  no side effects, so every reread is tested like any other handler.

  The state machine, in the order the handler does it: it reads the run's
  status from the store first and the file after, so a finished status
  means the file it reads is already final and the last poll can't miss a
  line. An offset past the end means a requeue re-created the file: the
  piece says "transcript restarted" and goes on from 0. A last line without
  its newline while the run is going is held back, since it's still being
  written, and the next offset stops before it; once the run is over, or
  the first session has ended with a second there, it's shown as
  "incomplete last line (N bytes)" with an escaped preview. A run that's
  going but has no transcript yet says "waiting for the agent to start"
  and polls; a finished one says it left none and stops. A finished run's
  tail says how it ended (the error's first line, for failed and
  crashed) and has no trigger, so polling stops. The tail of a live run
  says `live · running 4m 05s` (or `queued`), from the dashboard's clock.
  When the first session ends and `transcript.2.jsonl` exists, the tail is
  replaced by the second session's heading and first piece; a page that
  already has that section says so in the URL (`inline=1`) and just
  ends the first.

  The PR page's open run log asks for its fragments with `box=1`, and every
  tail the fragment hands back keeps the flag (the poll, "loading more…",
  the waiting tail, the restart reload, and the chain into session 2).
  With it, a fragment for a run that is no longer queued or running
  returns just the ended tail, marked `data-run-ended`, without reading
  the transcript: the box is about to be replaced, and the backlog of a
  long run would otherwise come back as a "Load more" that stalls the flip.
  `app.js` acts on the marker (PR page, below). The server marks it, not
  the client on any finished tail, because a run still going whose file
  can't be read also ends in a `done` tail: the refreshed page would show
  the same box and reload at every change. The marker needs the store to
  say the run is over, and the refreshed page's boxes never send `box`, so
  a page can't flip twice for one run. The output page and a folded box
  never send the flag, so they never get a marker: there the log is the
  whole page, or never polls.

  **Downloads.** Before the transcript, from before the agent starts, the
  log has a line for each thing the run waits for from GitHub: the PR's own
  head, if the mirror lacks it, and its reference repositories. What its
  agent asks for as it goes, crates from crates.io included, has its lines
  after the transcript. One that
  needed no download has no line. A line says what's going on: a wait for
  sanic-review's own copy, GitHub preparing it, how much was received and
  how fast, unpacking, checking out, and at the end how much it was and how
  long it took, or that it was reviewed before this finished downloading, and
  why. From the second attempt
  on it says which it is and why there was another. While the run waits for
  its reference repositories, it says when the review starts without them;
  nothing sets such a limit on the PR's own head.

  A download belongs to no run (`sanic_runner::downloads`): two runs that
  need the same repository show the same one, and one that a run went on
  without goes on being followed there. It's in memory, for the downloads
  this `serve` makes, and a change to one that a run's log shows moves the
  change token (Live refresh), so nothing is written as it goes. The lines
  are written to `run_downloads` as the run ends, for when `serve` has
  forgotten them. Only numbers are taken from what git says of its progress,
  and a failure is put in sanic-review's own words, since part of what git
  says is the remote's; the log of `serve` has the rest.

  **Retry**, on a download under way or failed, drops the attempt and
  starts a new one, or starts a failed one over, with the automatic
  attempts to come afresh. It posts to the dashboard, with the CSRF token,
  and changes nothing on GitHub. It names the download and the attempt the
  page showed, and does nothing if that isn't the last any more, so two
  clicks, or two tabs, drop one attempt. It acts only on this `serve`'s
  downloads: one that another process makes shows only as a wait. A run
  that already went on without the repository doesn't get it by itself, which
  the line says; later ones do, and so does its own agent if it asks for it. The line rereads as the numbers change, so
  while a pointer is down on the page `app.js` holds that swap, and the
  click lands.

  The TUI shows no run's output. A download that takes a while, each new
  attempt, and a run that goes on without a repository are in the log of
  `serve`, which its Activity pane shows.

  A run or PR that's gone answers the poll with a tail that
  stops, not an error, as the status strip's poll does, since htmx
  doesn't swap an error and the poll would never end.
- **Notifications.** Opt-in desktop notifications, from the browser
  (the Web Notification API), when a run ends. Nothing leaves the machine:
  no webhook, no OS notifier, no push service, and no service worker (the
  CSP's `default-src 'none'` forbids one, and stays). A tab shows one for
  each run that goes from running to `succeeded`, `failed` or `crashed`,
  reviews and regenerations alike; `cancelled` and `superseded` runs don't
  notify, nor does one that failed without ever starting (a regeneration
  `serve` found queued at startup). It isn't filtered by the index's
  window, filter or archive state: every run in the store is yours. The
  title is the PR's title, the body is `<outcome> · owner/name#N`, and
  clicking it focuses the tab and goes to a dashboard path the server
  chose: for `succeeded`, the PR page at that run (`?run=`); for `failed`
  and `crashed`, the run's output page, where a failure is best read. The
  outcome is `Ready: N drafts to decide on`, `Ready: nothing new` (a
  resumed review that found none, with no pending drafts), `Ready: no
  drafts`, `Failed` or `Crashed`; a regeneration says `Revision ready: …` or
  `Revision failed`. The run's error text isn't in it: it can carry agent
  or PR-derived text, and is read on the output page.

  **Turning it on** is a section of the Settings page, "Notifications
  (this browser)", apart from the settings kept in the config file: the
  choice is the browser's, kept in `localStorage` (`sanic-review.notify`),
  and each browser has its own. It's `off` (the default, and what anything
  unknown reads as), `ephemeral` or `persistent`; a stored `on`, from
  before there were two kinds, reads as `ephemeral`. The server renders the
  section's text, a state and the three choices, both hidden until `app.js`
  runs, which shows the state (one of the three, `blocked by the browser`,
  or `not supported`) and, unless it's one of the last two, the choices.
  The browser's permission prompt is asked for in exactly one place, the
  handler of your pick, and only when the permission is still `default`;
  nothing on page load asks. While the prompt is up, the state is `off`,
  and says it's waiting; the answer goes to your latest pick, unless you've
  chosen in another tab since, and the choices then show what came of it. Picking `off` only clears the choice,
  since a page can't revoke a permission. When `localStorage` throws, the
  choice is held in the page and the section says it won't be remembered. A
  `storage` event carries the choice to the other tabs. Going between
  `ephemeral` and `persistent` keeps the poller and its cursor, and the next
  notification is of the new kind.

  **How long one stays.** An `ephemeral` notification goes when the browser
  or OS takes it away. A `persistent` one sets `requireInteraction`, which
  asks for it to stay until you click or dismiss it. Some browsers and OSes
  ignore that, and a page can't tell, so the settings text says it depends
  on them. Of either kind:

  - Any dashboard tab closes them all when it gets the focus, or opens with
    it. Only the tab that opened a notification can close it, so tabs tell
    each other over a `BroadcastChannel`, `sanic-review.notify`, that every
    dashboard page listens on, whatever its state.
  - One that comes while a dashboard tab has the focus closes after a few
    seconds, since no focus event will come. The tab that opens it looks at
    its own focus, and otherwise asks the others over the channel; one that
    has the focus answers. Nothing remembers which tab has it, so nothing
    goes stale when a tab dies.
  - A tab closes those it opened on `pagehide`, since their click handlers go
    with the page. It also stops polling, which releases the lock, and closes
    its channel. A page that comes back from the back/forward cache starts
    over as a new one does, by the handoff rule below: from the stored cursor
    if that's still fresh, so runs that ended meanwhile notify, and otherwise
    from now, so they don't.

  Without `BroadcastChannel`, or where the browser refuses one, as Firefox
  does when the site's data is blocked, a tab knows only its own focus: the one that
  opened a notification closes it when you go to that tab, and going to
  another leaves it.

  **One signal, one tab.** `GET /runs/ended[?after=<cursor>]` answers
  `{"cursor", "runs": [{"tag", "title", "body", "href"}]}`. The cursor is
  `<finished_at>~<id>`, the order runs end in, and `after` is parsed
  strictly: a missing or malformed one (a stale or garbled `localStorage`
  value) is a baseline, which is the cursor of the latest end of any run
  and no runs (`null` if none has ever ended, which the script reads as before every run), never an error and never the whole history. After a
  cursor, it returns up to 10 runs that ended later, oldest first, and a
  cursor to go on from, so a burst is paged without gaps or repeats; the
  cursor also passes cancelled and superseded runs. A run requeued and
  ended again gets a later `finished_at`, so it's reported again, as the
  new transition it is. One read statement on the dashboard's connection;
  no write and no migration. The server builds each notification's text and
  link: the title has control and bidi characters (U+202A to U+202E, U+2066
  to U+2069) removed, whitespace collapsed and is cut to 100 characters
  with `…`, or is `owner/name#N` when nothing is left; the `tag` is
  `sanic-review-run-<id>-<finished_at>`, one per run ending, so two
  tabs showing the same end collapse into one notification, while a
  requeued run that ends again isn't swallowed.

  Only one tab polls: when notifications are on, a tab asks for the Web
  Lock `sanic-review.notify` and polls every 5s while it holds it: it
  has its own timer, since it must run in a hidden tab, which the live
  refresh's heartbeat doesn't reach. Closing it or turning
  notifications off releases the lock and the next tab takes over.
  Without `navigator.locks`, every enabled tab polls, and the shared
  cursor and the `tag` still give one notification. The cursor is shared in
  `localStorage` (`sanic-review.notify-at`) with the time it was written.
  **Only transitions seen live notify:** a tab that becomes the poller
  continues from the stored cursor only if it was written in the last 15s,
  a handoff between tabs, and otherwise asks for a baseline and shows
  nothing for that answer. So runs that ended with no tab polling (the
  browser closed, notifications off, storage cleared) never notify on the
  next load. Before showing runs, a poll re-reads the stored cursor and
  skips them if another tab has already passed it. A failed fetch (`serve`
  restarting) is ignored and asked again, from the same cursor, after a
  wait that doubles with each one `serve` doesn't answer, up to a
  ceiling, so a stopped `serve` costs the console a line now and then,
  not one a poll; an answer puts the poll back on its cadence. The title
  and body only ever reach the Notification API, which renders plain text;
  the script puts nothing from the answer in the page, and follows a
  notification's link only if it is a path on the dashboard (`/`, not
  `//` or `/\`).

  **Why a new channel.** None of the existing ones fits. The output
  follow is per run, and only runs on that run's page while it's open. The
  index refresh only runs on the index and returns HTML, so a run ending
  would mean diffing the page between swaps, and it would miss a run the
  filter or the window hides. The status strip's poll is per PR, and only
  runs while a review is on its way. A notification needs one signal from
  any dashboard page, independent of the filter. It's the same stateless
  polling by an offset the client keeps as the output follow, so the CSP's
  `connect-src 'self'` covers it, with no per-tab server task.

  Limits, accepted: a browser may throttle a long-hidden tab's timers to
  about once a minute, so a notification can be that late there, and a
  throttled leader's cursor can be older than the 15s handoff when its tab
  closes; a browser whose `Notification` constructor needs a service worker
  (Android Chrome) may show that they're on and nothing else; a browser that
  crashes, or drops a tab without a `pagehide`, may leave a notification
  behind that no tab can close, for you to dismiss; and a wall clock that steps
  backwards between two run ends can make the later one sort before the
  cursor and be missed (never repeated), as there is no monotonic end
  sequence in the store.
- **Status strip.** Over the drafts in the main column, and over the
  files, one line says which head they're of and what's become of the PR's since,
  then, unless the comments' heading does, sums up its existing review
  threads (see Existing threads). While the shown run's head is still the
  PR's, it's only the threads part, and without that either, there's no
  strip. Once the PR has moved on, it
  starts `Showing <old head>`, whose comments post against that commit,
  then the newest review of the PR's head, or what's coming instead:
  - waiting out the quiet period, which a review a hold will catch
    never does (see Debounce): `⟳ <new> waiting for the PR to go quiet
    (<countdown>)`;
  - queued: `⟳ <new> queued <how long>`; waiting for its head's
    `.claude` check, unless manual reviews hold it: `⟳ <new> waiting
    until its head is checked for .claude changes`, since it starts by
    itself if the check finds none; held by the `.claude` hold or manual
    reviews: `<new> held for its .claude changes · Start it`, `<new>
    held: checking it for .claude changes failed · Start it` or `<new>
    held by manual reviews · Start it`, whose Start it opens the
    review-now confirm when one may be started by hand;
  - running: `⟳ <new> running <how long>`, since it started, with
    `, waiting for GitHub`, `, waiting for comments` or `, waiting for GitHub
    to say which repositories are public` while the run gate
    holds it (see Run gate under Runner), and `, getting the repositories
    its agent reads` while it waits for those;
  - succeeded: `✓ <new> ready → view it`, linking that run;
  - failed or crashed: `✗ <new> failed → see why`, linking that run;
  - nothing (none, or cancelled or superseded): `<new> not reviewed`.

  The last two end with Review again, which opens the review-now card,
  when that card would start a review (see Review now).
  The strip goes by the PR alone, whatever the recency window, and its
  poll reads only that PR. A PR has moved on only while nothing of its
  head is queued, running or succeeded: a later run of an older head
  doesn't count.
  While a review is waiting, queued (not held, or only waiting for its
  head's check) or running, that part
  rereads itself as things change (`/runs/<id>/strip`, htmx; see Live
  refresh) and the
  drafts shown are dimmed, though they still take every key and click; an
  answer that finds nothing on its way comes back without the poll, so
  it stops, and the dimming, which goes by that part, lifts. Preview then
  asks first: the preview's page is a confirm card instead, "A review of
  <new> is running; post against <old> anyway?" (or queued, or waiting
  as the strip says), whose button goes on to the preview, where
  Confirm still posts as ever. Nothing is posted or started without a
  click.
- **Existing threads.** By the heading Comments on the code, a summary of
  the PR's review threads, "4 existing threads, 1 overlapping 2 drafts, 1
  resolved", says how many there are, how many overlap your drafts, how
  many are resolved, and how many others the drafts shown were posted
  as or posted a reply or 👍 in, and links to the Review threads section;
  those posted from here are with their drafts. With no such heading, over
  the files or with no drafts, it's in the status strip instead, so the
  strip is over the drafts only while the PR has moved on. A thread posted
  from here is its draft's posted form: the thread whose first comment
  is the one recorded for the draft, or, for a draft posted before that
  was recorded, the one whose first comment is yours, word for word the
  draft, on its lines of its run's head. The draft's copies (see
  Submit), word for word it on its lines of that head, share it. Its
  draft's card links to it ("Posted from here ↗") and, once it's
  answered or resolved, shows it, and the diff shows it only as that
  draft. To every other draft, of that run or another, it's an existing
  thread, labelled "you posted this from run N" with a link to its
  draft: it overlaps them and offers them the 👍 and reply. A thread you
  started on GitHub is an existing thread, marked yours. A posted reply
  or 👍's card says "Posted in this thread". A draft that's posted or
  rejected overlaps nothing.
  A draft overlaps a thread on the same file and side when their lines
  share one: a thread's lines run from its start line, when it has one,
  to its line. Those are the thread's lines on the PR head it was
  fetched at, so they count only when that's the run's head and the
  thread isn't outdated; an outdated thread's lines where it was left
  count only when that commit is the run's head. Otherwise the lines
  might not be the same lines, so it overlaps nothing, and it's listed
  with "on another commit". Resolved threads never overlap and are
  dimmed. A draft that overlaps a thread says so, and the thread is
  shown under the draft's diff lines. Each thread shows where it is,
  whether it's resolved or outdated, its link on GitHub, and its comments
  as a timeline, here, in the Review threads section, in the Files view
  and in the preview's replies: each comment has a small square avatar
  (its login's initials, on one of six muted fills that the login always
  gets; no image is fetched), the login, an Author badge when it's the
  PR author's, "commented" or "replied", how long ago (the time on
  hover; none if GitHub's didn't parse), and its body as Markdown. The
  diff shows each thread on the reviewed head under the line it ends on,
  with its first comment. The conversation isn't on lines, so it isn't
  listed.
- **Review threads.** Under the drafts, every review thread the PR has,
  whether or not anything here has reviewed it: the ones waiting on your
  answer first, marked and counted in the heading, then the rest, with
  the resolved ones folded. The conversation is listed here, shown as
  "the conversation" since it's on no lines, because the status line
  counts it; it stays out of the summary bar and the diff, which are
  about lines. A thread already shown beside a draft is a line each
  here, so none is shown twice. Waiting on your answer is the same rule
  the status line's `N unanswered` counts, so the heading and the count
  agree. Comments and threads deleted on GitHub aren't listed (see
  Deleted comments).
  Each thread shows the code it's on, between its heading and its
  comments as GitHub lays it out: the run's diff where it has those
  lines, else the thread's own `diffHunk`, which GitHub gives with every
  inline review comment and the store keeps (`threads.diff_hunk`). That
  needs no checkout, so a PR nothing here has reviewed shows its code
  too. A thread recorded before the hunk was asked for, or one whose
  hunk doesn't parse, shows none. Each thread offers "Agent…", which opens
  the Agent card with an instruction to answer it, quoting its comments,
  for you to edit; with no review to revise it offers Review now instead.
  What the thread's path and comments hide shows as `�` in the box, since the
  agent gets it as your words (`label::visible_prose`).
  The card asks for the PR's comments first. Until each of the thread's
  has settled, as the run gate's wait decides, counted from when the card
  first asked, its box is empty and disabled, saying "loading the
  thread…", Revise the review is disabled, and the card rereads itself.
  Then it quotes them, a comment whose fetches gave up saying so in
  place of its text, so a line is never quoted without it.
  Nothing here posts: the agent drafts, and you submit as always. `t`
  jumps to the section.
  An overlapping draft is nested in one thread, the one it posts in, else
  the first it overlaps, and offers one radio group under it: "Reply in
  this thread", "Post separately" (a comment of its own, as its Accept
  reads) or a 👍 on one of the thread's comments instead of the draft
  (the first unless you pick another in the list, which picks the 👍).
  A pending draft has none picked. Picking one accepts the draft, and
  the choice is stored with it (`drafts.thread_choice`); "Post separately"
  is the footer's Accept, storing none. Any other thread it overlaps
  offers "Reply in this thread instead", which makes it the one the draft
  is nested in. Accepting, rejecting or undoing clears the choice. For each draft: edit in place (click its text, the Edit button or `e`; the box
  has the text's font, colours and place, starts as tall as the text and
  grows to fit what you type, and only its border says it's a box; htmx
  saves on change, or a Save button without the script; a box you leave
  by clicking another draft folds, and its save swaps in, only after that
  click, so the drafts don't move under it). What you ask of the drafts is
  sent one thing at a time, in the order you asked, Accept all and its Undo
  included, so an Accept clicked to leave the box accepts the text you typed,
  and your last word on a draft is the one that counts. If an edit isn't
  saved, neither what you asked of that draft since nor a waiting Accept all
  or Undo of it is done: the page says so, and your text stays in its open
  box, to be saved as you next leave it, or before the next thing you ask of
  the draft, or of all of them. Leaving the page sends each draft's last
  decision still waiting, unless an edit of it isn't saved or an Accept all or
  Undo of it isn't answered yet: then what waits isn't done. An answer that
  redraws a draft, or all of `main`, puts back what's typed there and not saved or sent, a note to the agent included, in its box,
  open, with your place in it if you're in it; if there's no box for it any
  more, nothing is redrawn and the notice says to copy the text and reload. An
  edit is sent with the text
  it was made on, and refused if the draft's text is no longer that, so it
  never silently replaces a change made elsewhere meanwhile: the draft is
  shown as it is now over your text, and nothing is saved or decided on it
  until you pick "Replace it with my text" or "Discard my text". Accept all
  waits for that too, on every draft, since it redraws the page. Text kept
  for you when you go back to the page is held the same way. Also accept (`y`),
  reject (`n`), and undo back to pending (`u`). The keys `y` and `n` then select
  the next draft you haven't decided, or the first when none is further on; `u`
  stays put, and so does a click. `Ctrl/Cmd-Enter` in a draft's box saves the
  text, accepts the draft and selects the next undecided one: the accept is sent
  only once the save is in, so text that isn't saved, or that clashes with a
  change made elsewhere, is never accepted.
  **Accept all** (`Y`) is in the review bar beside the tally, "Accept all
  (N)", and shows only while the shown run has a pending draft it would
  take, though it keeps its room, so what's under it stays where it is. It accepts every pending draft of that run, summary, inline
  comments and replies alike, as each one's own Accept does, in one
  statement (`Store::accept_pending`). It leaves every other draft as it
  is: rejected, posted, dismissed, already accepted, and a pending draft
  the agent flags probably obsolete, which it no longer stands behind and
  which stays yours to read, clear or reject. Your edits, and a draft's
  private note, are untouched. The agent never suggests a thread choice
  (its output has no such field, so `drafts.thread_choice` is only ever
  yours, or carried from an earlier draft of yours), and a pending draft
  has none. So a draft that overlaps an existing thread is accepted as its
  Accept button would, "Post separately", the comment the agent drafted:
  that never posts more than it suggested, where a reply or a 👍 would be
  a choice made for you, and a 👍 would throw its text away. The preview
  lists every inline comment, so you see where each goes before anything
  is posted. It posts nothing: its preview, confirm and approval pick
  are as they were; it moves drafts into the set the preview would show.
  The page it returns to checks the agent's suggested verdict, Approve
  included, as long as the `accepted=` ids name drafts of that run; your
  own PR has no Approve to suggest, so Comment stays checked. It's one POST,
  `/pr/{owner}/{name}/{number}/runs/{run}/accept-all`, under the same lock
  as a status change, so it can't interleave with a submit; the run must
  be one of that PR's and one that succeeded: a run that hasn't has no
  drafts, and Accept all and its Undo refuse it. Its answer, for a form post and htmx alike, is a
  303 back to the page with `accepted=` the ids it took, and the page
  says "Accepted N drafts." counting only those listed ids that are
  drafts of the shown run, plus how many probably-obsolete drafts it left
  pending, or "Nothing to accept." The files view comes back to itself.
  Beside that line, Undo posts those ids to `.../accept-all/undo`, which
  puts back to pending only drafts of that run that are still accepted,
  with no thread chosen and not sent to GitHub (`Store::unaccept`), so it
  can't reach a draft you decided on since, or a posted one; it says "Put
  N drafts back to pending." The query can only choose those words and
  offer Undo, which still needs the token; it can't change anything. The
  line is gone after a reload, and per-draft undo (`u`) is the way back
  then. With the script, the form swaps the page's `main`, so each card
  and the tally change together and the selected draft is kept; `retally`
  keeps N current as you decide drafts one by one, hiding the button at
  0. A verdict you picked yourself outlasts the redraw. The PR's own actions are
  the TUI's: a review now, with a confirm, ignore by title, chat, and
  archive or unarchive, which writes the store as `sanic-review archive`
  does. Beside them, an effort select sets the PR's effort (see Effort
  under Runner), saving on change, or with a Save button without the
  script; its first option, "profile's", names the profile's level and
  clears the PR's.
- **Agent.** For a run that succeeded with an agent session, "Agent…"
  opens a confirm card with a box for your instruction. It says what
  happens: the run's session is resumed, not interactively; the result is
  a new run with fresh drafts for the same commit; this run, its drafts
  and your edits stay as they are; it spends tokens; and it's refused if
  the PR's head has moved, when you start a fresh review instead, or if the
  PR is under another profile now. Its
  submit, a POST, has `serve` queue it through
  `sanic_web::Control::regenerate`, then shows the new run, saying it's
  queued or running until it has drafts, or the card again with why it
  was refused.
- **Revise one draft.** Each draft of such a run has "Ask the agent to revise" (`a`),
  which opens a short box for your note on it, e.g. "not true because X",
  "focus on the fix" or "reword", and says it spends tokens and makes a new
  run. Its post has `serve` regenerate just that draft through
  `sanic_web::Control::regenerate`, and comes back to the draft, which then
  says the agent is revising it, links the run, and offers no second
  revision; afterwards it says how it went, linking the run with the
  result. That run is then the PR page's latest, with the revised draft
  pending and "revised from #N". A draft the agent dropped shows "dropped
  by the agent" with its reason, and Restore (`u`) in place of Undo.
- **Confirms.** Asking before acting, and saying how a submit went, use one
  card: what it is, the question or outcome, the PR by title with its
  `owner/name#N`, author and head, why (a failed run's whole error, who
  already reviewed it, the manual reviews hold), what it costs, and
  the buttons with their keys. A posted review's card is green, links
  to it on GitHub, and goes back to the list this tab last showed; a
  failed post's is red and goes back to the drafts. That list is a group
  page ("Back to the group") if the tab last landed on one, and otherwise
  the index, with its remembered filter ("Back to PR List"). Landing on
  the index or on a group page records it (`sanic-review.back` in the
  tab's `sessionStorage`; PR pages, `/groups` and a group that 404s record
  nothing), so group, PR, index, PR, post goes back to the index. The link
  is marked `data-list`, and the script sets its target and label, in the
  page and in a dialog's card. Only a stored `/groups/<id>` becomes the
  target; a missing, unreadable or odd value, a new tab, and storage off
  or no script all give the bare `/`, so a dead group can't trap the tab.
  A review that went whole, with every draft marked and no copies of them
  to look at, doesn't stay on its card while the script runs: the tab goes
  on to that list, where a notice says what was posted and links to it on
  GitHub, staying until a click or the next key (`Tab` goes to the link first, even on
  the index, and `Enter` there opens it), and the next PR that needs you is selected, the one after it as
  the list was when you left it, or else the first, so `Enter` opens it.
  With none, nothing is selected. A post that failed or went in part, drafts
  that couldn't be marked, and copies to check all stay on their card. The
  server decides which it is, by a mark in the page (`#posted`).
  Each is its own page, and from
  the index or a PR page, `r`, the Review now link or Agent… opens that
  page's card as a dialog over the page instead, so you keep your place;
  see Security.

  **Skipping the card.** `dashboard.confirm_local_actions` (on unless the
  config says `false`; also a switch on the Settings page) controls
  whether the cards for actions that change only sanic-review's own state
  ask first. Left on, every card is as described here. Off, those cards
  are skipped: the action runs on the click or key, and the page says
  afterwards what the card would have said. It follows config reloads
  like the other keys, and is read on each request, so a page drawn before
  a switch acts by the setting when the card is fetched. What it skips,
  and what it leaves:

  - Skipped: Review now (`r`, the Review now link or button, the status
    strip's Review again and Start it, and Agent… on a PR with no review
    to revise, which is Review now's start); cancelling a queued or
    running run (`c` and the queue row's link); Clear stale (`S`); and
    turning manual reviews off while reviews are held. What each card
    held that you'd lose is kept. Review now's notice names the PR and
    says, as its card did, how the failed run ended and its error's first
    line, who already reviewed it, that a skipped PR stays skipped for
    automatic reviews, or that it was the held review. Cancel's names the
    PR and says whether it left the queue or was stopped with its drafts
    lost; Clear stale's result card, which lists each PR dropped and why,
    is shown in the dialog; manual reviews off puts the count on its
    button ("Turn off and start 3 held reviews") and on its result card.
  - Not changed, in either setting: Agent… and revising a review, whose
    box for your instruction is the step and whose submit is the action,
    with no further confirm to skip; Revise one draft and archive or
    unarchive, which never had a card; ignore by title, an editor whose
    pattern and profile are input rather than a yes or no; turning manual
    reviews on, or off with nothing held, a single post already; Review
    now's information-only cards (a review already on its way, your own
    PR, nothing to start, a revision with no session to resume); a Review
    now of a PR with a `.claude` hold, which keeps its warning card
    because the question is security, not friction; and everything that
    writes to GitHub: the Submit preview and confirm, the approval pick,
    and the card that asks before posting against an older head.
- **Review now.** `r` works on every tracked PR, on the index's rows of
  either list and on its page; the Review now button shows only where
  it would start a review. Pressing it is asking, so it goes by the PR
  alone, whatever the recency window: a PR the window leaves off the
  lists still starts from its page. Its card, the TUI's `r` card worded
  the same, goes by the PR's state (`sanic_core::start::ReviewNow`):
  - a review you owe whose latest run failed or crashed, was cancelled,
    is held, or that's skipped or archived, or that has moved past its
    latest review, or that nothing has reviewed, or that's list-only
    and has no run, or only a superseded one, or whose latest run was
    dropped before it ran with nothing queued since (which `serve` heals
    at the PR's next refresh, see Dropped reviews; the card says "No
    review of it is queued or on its way."): asks to start a review
    ("Rerun this review?", "Review the new head?", "Review this PR
    now?" and so on), saying what it costs. Every state of a review you
    owe has an answer here: "Nothing to start" is only for your own PR
    and for PRs that aren't reviews you owe. Held covers both manual
    reviews and the `.claude` hold, whose card says which, a skipped
    PR's included. A list-only PR's card says "Nothing is queued: <author>
    isn't in `auto_review_authors`. Review now starts a review.", and the
    review it starts marks the PR as started by hand. A PR with
    a `.claude` hold shows its warning on every branch of the card, the
    TUI's as a red line;
  - a review already on its way, waiting out the quiet period, queued
    (including one that only waits for its head's `.claude` check, which
    manual reviews don't hold, as the strip has it) or running: "A
    review of <head> is already <state>", linking its run when there is
    one, with nothing to start. A review a hold will catch never waits
    out the quiet period (see Debounce): it's held at once, and offered
    here as held;
  - a review you owe whose head's review succeeded, so nothing has
    changed since, skipped or not, including one whose latest run is a
    revision of that review that failed, crashed, was cancelled or was
    dropped before it ran, as archiving drops a queued one (`serve` won't
    review a head again once a review of it succeeded):
    "Review <owner/name#N> again? It hasn't changed since the review at
    <head>." Another run is only worth it for something looked at
    differently, so it takes an instruction, required, in a box, and its
    button revises that review as Agent… does (see Agent), whose post
    refuses an empty one. After a failed, cancelled or dropped revision
    it says so, and the box starts with that revision's instruction when it
    revised the whole review rather than one draft. Without an
    agent session to resume it says so, with nothing to start. The TUI
    has no box for text, so its card points to Agent… on the dashboard,
    or says there's nothing to revise when there's no session;
  - your own PR: "Nothing to start": nothing reviews it, and drafting
    replies to its feedback (`respond` runs) isn't built yet;
  - anything else, such as a tracked PR that isn't a review you owe:
    "Nothing to start". A PR added by URL (below) is a review you owe
    whatever the window, so it takes the first branches.

  `y` starts a review only on the first, and revises the review on the
  third, through Agent…'s post. Review now's post decides again, so a
  stale card is refused unless it would still start a review. With
  `dashboard.confirm_local_actions` off (see Confirms), the first branch
  starts on the press instead, unless the PR has a `.claude` hold of any
  kind, which always shows its card; the form it posts then says it was
  sent without the card (`direct`), and the post refuses that, saying to
  open Review now, if a hold has appeared since the card was fetched.
- **Review any PR by URL.** `POST /review-any` with a `pr` field takes a
  PR the lists may not have, from the top bar's box (see Top bar), and
  lands on its Review now card, as a page of its own. It reads exactly two forms: `https://github.com/owner/repo/pull/N`,
  optionally followed by `/…`, `?…` or `#…`, and `owner/repo#N`. The
  host is github.com (sanic-review has no GitHub Enterprise support) and
  nothing else: not `http`, `www.`, a look-alike, userinfo or a port.
  Anything else, or empty, over 512 bytes, or with whitespace or control
  characters inside, is refused as a bad request that says what's
  accepted (`owner/repo#N` and the URL form), before anything is fetched
  or stored. Owner and repository are held to GitHub's own characters
  (the owner letters, digits and `-`, up to 39; the repository those and
  `_` and `.`, up to 100, never `.` or `..`), and the number is a
  positive decimal that fits GraphQL's `Int`. An enterprise managed user's
  login, such as `jane_acme`, is an owner too: one `_`, then the
  enterprise's shortcode, of letters and digits, all within the same
  length. An `_` anywhere else in an owner is refused, so Slack's
  `_italics_` around a reference never become part of one. Paste a batch,
  `reach`, and what agents ask for hold names to the same rules.
  - A PR that's tracked, still polled (open, and pinned or inside the
    window), and a review you owe, your own or archived goes straight to
    its card, with nothing fetched or pinned: it behaves as before. A
    polled PR you no longer owe, such as one whose request was withdrawn,
    is fetched and pinned as below, so it's owed again (one whose request a
    teammate's review cleared is still owed, so it goes to its card); when the pins are
    all taken, a rate limit refuses the fetch, or `serve` can't be asked,
    its card opens anyway, as before.
  - Any other PR is fetched by `serve`'s poller as a refresh would, past
    the recency window, and stored and pinned in one transaction, then
    its head is checked for `.claude` changes (Process model), and only
    then does the dashboard redirect to the card, so the card already
    knows what the PR holds for. The check is waited for a bounded time,
    after which it carries on in the background and the card says it's
    waiting. For a PR first seen, the triggers the fetch finds are
    recorded as the baseline and queue nothing themselves; for one
    already tracked they're what changed since its last refresh, which
    no later refresh sees again, so they go to the scheduler as a
    refresh's do. Before the dashboard is answered, the
    PR goes to the scheduler as added, which queues a review when nothing
    is on its way and its latest run was dropped or it has none (see
    Dropped reviews): a PR added by URL is one you review, as a requested
    one is. The config's rules decide what happens to that review: the
    skips and list-only queue nothing, manual reviews hold it, and the
    `.claude` hold holds it until its head is checked and clean; with
    none of those it runs, unasked. From the next refresh on, the pinned
    PR follows the usual trigger rules, and a push to it is reviewed as
    for any PR you review.
  - It's refused, with nothing pinned, when the PR is closed, merged or
    not visible with your token (it's then remembered as closed); when
    no profile in the config covers its repository, since there's no
    ad-hoc profile; when 20 PRs are pinned already ("post or archive one
    first"); and, at once, while a GitHub rate limit pauses polling,
    saying how long. Your own PR is stored but not pinned, and its card
    says there's nothing to start.
  - Pinning lasts until your review of it is seen, you archive it, it
    closes, or no profile covers it (see Recent PRs only under GitHub
    ingestion). `sanic-review review <PR url>` and the TUI's `r` still
    only work on tracked PRs.

  The endpoint never starts a review by hand for plain Add or Review now:
  `serve` queues one only as above, and starting a held one is the card's
  own Review now post, which decides again and goes through manual reviews
  and the `.claude` hold. With `start` (Add and review now), once the PR
  is added (or, if it's already a review you owe, at once) it starts the
  review through serve's start by hand, as that post does, when Review
  now would start one and the PR has no `.claude` hold of any kind, and
  goes to the PR's page; otherwise it lands on the card as plain Add
  does. A head not checked yet counts as a hold, so the add's wait for
  the check comes first, and a check still running when that wait ends
  lands on the card. A PR with a check that found something
  shows the red warning and is held for its `.claude` changes; one with no
  check for its current head, as while the check runs or after it failed,
  shows the quiet wait or the failure, and starting it waits for the
  check, as for any held review; neither is ever marked `direct`.
- **Paste a batch.** The top bar's button, or `b`, opens a dialog for a
  batch of PRs pasted from Slack: `GET /intake` for the paste box,
  `POST /intake/found` for the live list beside it, `POST /intake/preview`
  and `POST /intake`. The post takes the box's text, its HTML when it has
  links, and the browser's local date. The script refuses a text plus HTML
  over 256 KiB before sending, in the server's own words, and the server
  bounds it again.
  - **Editor.** The box is a textarea, which the script replaces with a
    `contenteditable` editor where pasted links show as links; without the
    script the textarea works as plain text. The form's text and HTML are
    written from what the editor holds, when the live list is read and
    before the form is sent or the page left, so what you see is what's
    sent: deleting a line drops its PR, a link left without visible text is
    no link, and pastes one after another keep all their links. The script
    puts every paste and drop in itself, at the caret, as new nodes cleaned
    from the clipboard's HTML (see Security), or its plain text when the
    HTML shows none. Each line of the text with a word that holds
    `https://` or a `#` and a digit, and that the HTML has neither as text
    nor as a link's URL, is added under the HTML in the same step, so a PR
    only the text names isn't lost. That decides only what's shown: the
    server is the only judge of what's a PR. So an added line may name
    nothing new, or keep a PR whose own line you delete; the box and the
    live list show both. Typing after a paste that ends in a paragraph or
    list item continues that line, but another paste there starts its own.
    So does a paste that starts with a URL or a link right after a word, and
    any paste right after a URL, which would otherwise run together. A
    pasted link with no visible text shows its URL, and table cells are kept
    apart. A paste too long to send is refused with a line saying so, before it
    changes the box. Undo and redo are the script's too, from the usual
    keys: the browser's can't take back nodes a script added. The oldest
    steps go when the history grows large. A click on a link in the editor does
    nothing, so it can't lose the paste, and nothing can be dragged out.
  - **Live list.** Beside the box (under it when narrow) is a count and
    list of the PRs in the paste so far. The script posts the form to
    `POST /intake/found` as soon as something is pasted and after a pause
    in typing. The handler reads the paste through the same function as
    the preview, so the list is what Preview would work from. It only
    parses: it's given no app state, so it can't reach GitHub, the store
    or `serve`. Each PR is a link, opening a new
    tab so the paste isn't lost, with the rest of the first line that
    names only it as its title, when there is one. With no PRs it says
    why, in the preview's words, and a paste over the size limit is
    refused by the script without a request. Only a form's latest request
    may change its list, and only while its card is on the page; one that
    fails or gets no answer clears the list and says so, and Preview works
    as before. Only the count line is a live region. The list comes after
    the form, so Tab goes from the box to Preview, and it's hidden until
    the script shows it. An edit takes down the last preview's error.
  - **Preview.** The post reads the paste (`sanic_core::intake`, the HTML
    flattened in `crates/web`) and asks `serve` what adding its PRs would
    do (`Control::intake_preview`). A paste that can't be read (too long,
    over 50 PRs, no links, links that aren't PRs, or Slack's Copy message,
    which drops links) shows the paste box again with the reason and the
    text and links kept, and `serve` isn't asked; so does a rate limit,
    with the wait.
    While it reads, the paste card says "Reading the pasted PRs from
    GitHub…" in a status line and in the top bar's notice (as Review any
    PR does), and the Preview button is disabled.
    Otherwise the card lists the PRs under their repo, each with its
    outcome (the table under Triggers, in its words), title, author and
    stack position; a PR that isn't visible has no title to show. Every PR
    that would be labelled has a ticked box so it can be left out; not
    visible and no-profile PRs have none and are never sent. Members of a
    pasted PR's GitHub stack that weren't pasted are listed under their
    repo, "in a stack with #N, not pasted", each with an unticked box.
    Links that weren't GitHub PRs are counted. The button reads "Add N PRs
    and queue M reviews" from the preview's counts, and the script
    recounts it as boxes are ticked, noting that ticked siblings may add
    reviews of their own, which `serve` decides on adding. Under manual
    reviews a line says how many reviews will be held and that they start
    from the group page; a hold for `.claude` is said on its row only. With
    nothing to add the button is disabled.
    Both cards' forms carry `data-working`, the words for the line, and
    `data-limit-ms`, the server's wait for GitHub (`INTAKE_LIMIT`, 180 s).
    The script gives a request up on that plus 10 s, so an answer that
    never comes is a failure, not a button that stays grey. On any
    failure (a network error, the timeout, or an error page) the card and
    what was typed stay, the button is usable again, and the card's line
    and the notice say why.
  - **Group.** One field, one group: the batch joins exactly one. It's
    prefilled from the paste's suggestions (its heading, a ticket key in
    every title, else the sender and date, with the date the browser
    sent, or today's UTC date if it sent none), or with the open group
    the dialog was opened for (`/intake?group=<id>`, carried through the
    preview, the paste's own suggestion then offered with the rest). A
    datalist of the open groups and the paste's other suggestions
    completes names without the script; with it the field is the picker
    the index's "group" menu's box uses: focus lists them, typing filters
    them, Enter or a click puts the highlighted one in the box, Tab copies
    it in to edit, and `Esc` closes the list. A row whose PR is in an open group
    now says "moves from <group>", hidden while the box names that group
    (by the server for the prefill, then by the script as you type). The
    paste's sender, as "<sender>'s Slack post", goes with the confirm as
    the group's source.
  - **Add.** `POST /intake` reads the ticked keys, the group and the
    source again as untrusted: at most 50 keys, every key through
    `PrKey::parse_ref`, duplicates collapsed, at least one, and exactly one
    group name, through `LabelName::parse`, before `Control::intake` is
    called. A rate limit or refusal from
    `serve` is shown as an error. While it runs the card says "Reading N
    PRs from GitHub and adding them…", N counted from the ticked boxes.
    The answer is a result card, in the dialog (or as the page without
    the script), headed with the notice, "Added 11 PRs to sanic-speed and
    queued 5 reviews (5 held: manual reviews).", then a line each, when
    they apply, for how many PRs are not polled for the group cap, the
    PRs that moved and from where (and whether that closed the group they
    left), and whether the batch closed its group, and a Home link. It doesn't
    go to the group page; its row on the index links to it.
  - The dialog never skips its ask, whatever `dashboard.confirm_local_actions`
    says: neither form is `direct`, and `y` sends neither. `Esc` in a box
    closes the dialog and drops what was typed, and the Cancel buttons close
    it.
- **Chat with the reviewer.** A PR page with a review that has an agent
  session ends with a compact card for the run whose drafts it shows, or,
  if that one has no session, the latest that does:
  `sanic-review chat <run id>`, with `serve`'s `--config` and
  `--data-dir`, on one line with a Copy button, and a line saying it
  checks the review's worktree out again, removes it when the chat ends,
  and keeps the review's limits. "Run claude yourself instead" opens
  numbered steps, each with its own Copy: `--print-command`, the `claude`
  line that chat runs (from `ChatCommand::shell_line()`), and
  `--cleanup`. Commands scroll sideways rather than wrap. The dashboard
  runs none of them. If the run's profile is no longer configured, which
  `sanic-review chat` refuses, it says so in one line instead. Index rows
  with a session link there, as does `c`, which on the PR page scrolls to
  the card and focuses Copy.
- **Ignore by title.** The TUI's ignore editor, as a page, from `i` or a
  button on a review you owe: the PR's title and description, read-only,
  over a pattern prefilled with the title (glob syntax escaped) to edit
  down. You pick where it goes, `[review_requests]` or one profile, and
  a live preview lists the reviews you owe it would skip there, or the
  glob's error. Saving has `serve` add it to that `skip_titles` the way
  the TUI does, unless it's already there; the config reload picks it up.
- **Submit.** You pick the verdict: comment, request changes or approve.
  The agent's suggestion is preselected, except approve, which is only
  labelled on an ordinary load and is checked on the page Accept all
  returns to. A verdict you pick wins over it. `1`, `2` and `3` pick
  one, where one is offered. An approval has to be picked on the PR page's verdict form
  (see Security), so Approve in a URL alone is refused. The button that
  posts says what it does: "Post comments", "Approve this PR" or "Post,
  requesting changes".

  Posting takes two steps on one button, the first of Your review, or two
  presses of `Ctrl/Cmd-Enter`. The first accepts every draft Accept all
  would, by Accept all's own post, and shows the preview; when it accepted
  some, the agent's suggestion is checked, Approve included, as after Accept
  all. "Preview only the N accepted" (`p`) leaves the undecided drafts as
  they are. The preview takes the drafts' place in the main column, under
  the same header and beside the same sidebar, or under the bar in the files
  view and a narrow window. The button, which is then the one that posts,
  keeps its place in the window, wherever the page was scrolled to, and the
  second step posts what the preview shows. Under it is "Back to the drafts" (`Esc`), which leaves them
  accepted and where they were. Picking another verdict there asks for its
  preview, and until that's shown there is nothing to post. The preview is
  the server's page of it, asked for as the form would ask, and its form is
  the one that's sent. Drafts whose text isn't saved, or clashes with a
  change made elsewhere, stop the first step, also when you edit one while the
  preview loads: it opens only once what you asked of the drafts is answered,
  and is asked for again if that, or the verdict, changed. If the page has come
  to show another run by then, nothing opens and a notice says so; the page
  isn't redrawn by itself while a preview is open or loading. A refusal is a notice and a
  question is a card, both over the drafts. Without the script, the first
  button accepts and goes on to the preview's own page, with the verdict as
  the form has it: the page never showed you Approve checked, so it isn't
  taken up.

  The preview shows the review as it'll read, rendered as
  Markdown (body, then each inline comment, then the replies in existing
  threads and the 👍s), and under it, folded, "Exactly what's sent": every request that
  will be sent, in order, each with its
  exact JSON body or mutation variables. On its own page the confirm is in a footer
  that stays in view. Above them, "Check
  before posting" lists what to look at. First, when the PR had a review
  of yours pending on GitHub at the last poll (other than one an earlier
  submit here left, which is settled as below), "You have a pending
  review on GitHub; submit or discard it there first": GitHub takes one
  pending review of yours per PR, so it's likely to refuse this one. The
  preview reads that from the store and sends nothing. It doesn't stop the
  post, since the poll may be behind; if GitHub refuses the review, or its
  pending create, the failure names that review as the likely reason.
  Then: that the reviewed commit is behind
  the PR's head, comments moved into the body, what GitHub's Markdown would
  make easy to miss (mentions, hidden comments, images, HTML tags and
  invisible characters, also when they're written as HTML entities, and those
  of an inline comment's path, which shows them as `�` but is posted as it is), replies and 👍s in existing threads, and drafts
  still pending, which aren't sent. The body
  is the summary if you accepted it. Accepted comments go out as inline
  comments in one GitHub review, anchored to the reviewed run's head, and
  accepted comments that aren't on a line of the diff are added to the
  body. Each one there is headed by a link to its lines in the file at
  that head, shown as source even for Markdown, or by its plain
  `path:line` for lines of the old file. GitHub reads nothing
  into that heading: a path it might make markup, a mention, a link, a
  reference or an emoji of is posted as code (without a link, that's any with
  an `@name/name`, which may be a team), any other as it is, and line
  breaks and hidden characters are `�` (`label::visible_line`), while the link
  has the real path. So the preview renders the very body that's sent. Drafts accepted as replies go
  in that review too. A review without replies is one REST create-review
  call with your verdict, body and comments, and the preview shows that
  one request. A review with replies is created pending (the same call
  without a verdict), which nobody else can see; each reply is added to
  it with `addPullRequestReviewThreadReply`, and
  `submitPullRequestReview` submits it with your verdict, so the review
  and its replies appear together. Then each 👍, for the drafts that
  chose it (several choosing one comment share one), is sent with
  `addReaction`, one at a time, unless the comment already has yours. With nothing but 👍s accepted there's
  no review, unless you picked Approve; Request changes then has nothing
  to post.
  The preview asks for the PR's comments when first opened, and carries
  the store's attempt count from then in its rereads and its confirm;
  the server keeps it too, by run, and a confirm counts from no earlier
  than that, whatever its form says. The
  comments it answers (each thread a reply goes in, and each 👍's) must
  have settled, as the run gate's wait decides, counting failures only
  since then: while any hasn't, Confirm is disabled with "Loading the
  comments you're answering…", the preview rereads itself, and a confirm
  posted anyway is refused with nothing sent, before an approval's pick
  is used up, so the confirm once they're in still has it. One whose fetches gave up
  shows "couldn't load this comment" or "couldn't load the latest edit",
  GitHub's error on hover, and no longer holds Confirm back.
  You confirm, then it posts, only if what's sent is still exactly what
  the preview showed; otherwise nothing is sent and you preview again.
  Each request is sent once: a GitHub error is shown and nothing is
  retried. A retry never sends again what GitHub has, whatever GitHub
  does with a repeat, because what it takes is recorded here as it takes
  it:
  - A review is recorded for the PR (`pending_reviews`), with its run
    and its drafts as posted. One sent in a single call is recorded
    before it's sent, with what it sends, and if recording fails it isn't
    sent. If GitHub refuses it with a client error, such as approving
    your own PR, it's known not to be posted: the record is dropped and
    the result says so. With no answer, a server error or an answer that
    can't be read, the record is kept, since GitHub may have it. A
    pending one is recorded before anything is added to it; if recording
    fails, it's deleted and nothing is posted, and if a reply fails, it's
    deleted and forgotten.
  - While the PR has one recorded, the next submit of any of its runs
    checks it first, and the preview says so: a regeneration copies the
    drafts it may have posted. A single call whose answer didn't come
    back is looked for among your newest reviews of the PR: one on its
    commit with its verdict, body and inline comments, submitted no
    earlier than a little before it was sent, so an older review just like
    it doesn't count, nor does a recent one that differs only in its
    comments. A
    pending review's state is checked. Posted after all (a submit that
    failed after GitHub took it), its drafts are marked `posted` and
    nothing else is sent; it's forgotten only once they're marked. So are its
    drafts' copies: drafts of any of the PR's runs that share a line of
    revisions with one it posted (revised from it, it from them, or both
    from one draft) and are word for word what it posted, kind and anchor
    too. The submitting run's that share one but differ are left as they
    are, and the result names them to check against the posted review.
    Still pending, it's deleted, then the review is posted afresh. Not
    found, or gone, it's forgotten and the review is posted afresh.
  - Once the post succeeds, the review's drafts and their copies are
    marked `posted`, and only then is the record forgotten, so
    if marking fails, the next submit, after a restart too, finds it
    submitted. Either result lists the copies it marked, each linked
    through its own run, so every draft that changed state is shown. Posted
    drafts can't be changed, and a preview leaves them out. What GitHub
    took is marked `posted` whatever its status, since a draft decided on
    again while its request was out was still sent. If the store
    can't mark them, `serve` also treats them as posted until it
    restarts.
  - Once they're marked, a review with inline comments is read back
    once, its comments without its replies, and each inline draft
    records the comment GitHub made of it (same path and body), so the
    thread it starts shows as the draft's. If that read fails, the PR
    page tells the thread by its text instead (see Existing threads).
  - Before each 👍, whether the comment already has yours is checked
    (`reactionGroups`), so one whose answer was lost is marked `posted`
    rather than sent again. Each 👍's drafts are marked as soon as it's
    added.
  - A failed 👍 stops the rest and shows the review as posted with a
    Comment preview of what's left, which has no review: Approve would
    post a second one.

  What a local record can't cover: a pending review's create whose
  answer is lost leaves a pending review GitHub made but that isn't
  recorded. Nobody
  else sees it, and it's never submitted from here; the result says to
  discard it on GitHub. Drafts of kind `reply` aren't posted yet: they
  don't record their thread.
- **Markdown.** Every comment and description shown read-only is
  rendered on the server as GitHub renders it (comrak, with GFM's
  tables, task lists, strikethrough, autolinks and disallowed raw HTML
  shown as text, and a line break wherever the text has one): drafts and
  the summary, their private notes and why the agent dropped one,
  existing threads' comments, the PR description, a regeneration's
  instruction and the preview's review. A box you type
  in, and the preview's "what's sent", stay raw. Anyone who can comment
  on the PR writes some of it, so the HTML is sanitised to an allowlist
  (ammonia): GitHub's safe tags, only the attributes they need, no
  scripts, styles, event handlers, forms, frames, `data-` or htmx
  attributes, and links only to `http(s)` and `mailto`, never relative
  ones or ones to a host the dashboard answers to, which could be its
  own pages. Links open in a new tab, as every link out of the dashboard
  does, with `rel="noopener noreferrer nofollow"`. Task list boxes can't
  be ticked. A code block naming a
  language is highlighted as the files view is, except very long ones.
  A ```suggestion on lines shows as the change it suggests: the lines it
  replaces, from the run's diff, removed, and its own added; when the
  diff doesn't have all of them, or it's on the old side or another
  commit's lines, it's a labelled code block. In text that isn't on
  lines, such as a description, the summary or a comment on a whole
  file, it's a plain code block, as on GitHub. An image is a
  placeholder with its alt text and
  its URL's host, and no `src`: the script swaps in the image only when
  you click it (or press Enter on it), so opening a page fetches
  nothing. Only `http(s)` images off this machine get one. Each text's
  rendering is kept, since pages redraw the same ones often.
- Opening a PR page updates `views`, and asks `serve` for its comments
  (see Asked details under GitHub ingestion), which refreshes the PR
  first unless it was refreshed within `poll.min_refresh_secs`, counting
  their fetches from then, as the submit preview and the Agent card do. While any body
  that isn't current is still loading by that count, or `serve` says it
  is fetching the PR, the header says "refreshing…" and the threads
  section rereads itself as things change (see Live refresh), taking the
  header's word
  with it; the drafts and the run strip are outside it, so a reread
  never takes a box you're typing in. A reread carries the count and
  doesn't ask again, which would start the backoff over, so once the
  fetches give up the page stops rereading. So do the page's own links
  (its tabs, the files view's layouts and rereads) and the redirects back
  to it after Accept all, its Undo and Ask the agent to revise: only
  opening the page asks.
- **Group page.** `/groups/<id>` shows one label (the UI says group), and
  is where Open group in its index row's More goes and where a past group
  is read: a crumb (`Home / Groups / <name>`), the name ("yours" too for a
  group of your PRs), the index group row's actions (see Group rows), and
  under them the group's bar. A past group adds one line, "Finished: every
  PR settled, Dec 9" or "Ungrouped by you, Dec 9"; its actions are Copy for
  Slack and More (Rename, Delete), with no Paste into group, Review all
  left or Ungroup. Unknown ids are a 404. Every post is behind the token
  and origin checks, and nothing here reaches GitHub or the agent. The
  page rereads itself when something changes, like the index, keeping
  the selection by PR and the focus on the row it was in, guarding
  clicks a reflow would misdirect (see Live refresh), and swaps the
  name, the actions and the bar with it; without the script it
  still works as plain pages.
  - **Counts.** The bar, here, on the index row and in the table of groups,
    opens a popover, on hover or on focus: `d` on the selected group row
    focuses it, as Tab does where the lists don't take that key, and Esc
    closes it. It lists each state with members, by its swatch, in the bar's
    order, a gone one as closed and zeroes left out, then "X of Y others'
    PRs reviewed by you or on the way": Y counts the members that aren't
    yours, merged, closed, gone or archived, and X those of them posted,
    drafted, running, queued or held. Every state comes from
    `sanic_store::progress`, but for two that the chip's status gives and
    Copy for Slack has too (`labels::reported`): approved by others and
    needs re-review, each only of a PR that's otherwise held or left, or
    posted by nothing but drafts carried over from an older head. One like
    that whose review has other drafts for you is drafted. One that isn't
    polled is counted by its chip: not polled, or by the drafts or the run
    that leads it, an archived one as if it weren't, and one of yours in a
    review group is still yours. "X of Y open PRs approved" never has one
    among the approved. The sentence
    keeps to your reviews' progress. A review you posted counts as posted,
    whatever the chip says of whose turn it is. Counts, order and words are
    from `labels::counts` and `segments()`. The bar alone has one more,
    mergeable: a held or left PR, not a draft, that's `mergeable` (see PR
    state under Terminal UI) and that a person's approval stands on; a bot's
    isn't enough. One you approved, or whose head you reviewed, stays posted,
    and one drafted, running or queued stays that; one pushed since you
    commented is left again, so it can be mergeable. It changes only what the
    bar counts: Review all left still starts such a PR, a hold still holds
    it, Copy for Slack still gives its progress, it settles nothing, and the
    sentence counts it only if it's held. The bar's `aria-label` keeps every
    count, zeroes included, and the focused bar is described by its popover,
    which is otherwise hidden from screen readers. A popover open as a
    refresh swaps the bar opens again on the one that comes back. The key
    beside the group page's bar comes from `segments()` too, so it can't
    differ from the popover, which adds the sentence; the key is hidden from
    screen readers, which have the bar's `aria-label`.
  - **Rows.** Repos in paste order, each with a note ("one stack of 4, top
    first"), then its stacks top first, then its loose PRs
    (`sanic_core::stack::arrange`). In a group of your PRs a repo's stacks
    with open work come first, then the finished ones, each most recently
    updated first by GitHub's updated time as last polled, and a loose PR is
    a stack of one that sorts among them (`RepoStacks::by_work`); repos keep
    the order their first PR joined in, and nothing is dragged. The index's
    rows and Copy for Slack follow the same order (`Group::arranged`). A
    group of reviews keeps paste order throughout, since Review all left
    starts its reviews in it. A stack's rows have a rail, a dot per PR,
    and a dim "on #2511" (when the base is the PR under it) or "on main";
    when GitHub's stack has more PRs than the group, a dim note says "stack
    of 5 on GitHub; 2 aren't in this group". An open member's cells are the
    index's (`owed_cells` and `my_cells`, the same leads, reviewed-by and
    popovers); one a refresh found merged, closed or gone has a fixed
    `Merged`, `Closed` or `Not visible` (not visible with your token, in the
    done tone, as in the paste preview) tag instead, and beside it only who
    reviewed it: what's stored of its approval, checks, threads and drafts
    is as it was last polled, and asks nothing of you any more; one that
    isn't polled, in an open group or a past one, says `Not polled` (see The
    lead); an archived one shows
    `Archived` in its lead's place. Under the ref, while the group is open, "not polled:
    over the 60-PR group cap" or "not polled: no profile covers <repo>" for
    a member the poller doesn't poll (no pin, and nothing the lists have
    within the window; `prs.uncovered_at` tells them apart; it's set
    where the poller unpins for no profile and cleared by the next
    snapshot).
  - **Row actions.** Those of the index: click or Enter opens the PR,
    Review now or Start (the same card), Archive (which comes back here);
    then Remove from group, which has no card and leaves an Undo in the
    notice (the dashboard remembers what it just removed, and Undo puts back
    only that, at its old place, opening the group again only if that
    removal closed it, under the pin cap; a PR that joined another group
    since stays there, the group stays closed, and the Undo is refused
    saying where the PR is), and Poll
    again on a member that isn't polled, which pins it again under the cap
    and asks the poller to refresh it, which ends the pin again if no
    profile covers it.
  - **More.** Rename is a card with a text field: names are trimmed, up to
    80 characters, unique ignoring case, and a taken one is refused naming
    it. Ungroup and Delete are cards that say how many queued reviews they
    drop (those of members nothing else asks you to review), as the stale
    sweep then does. Ungroup releases the members (see One group per PR),
    which show as ungrouped rows, and keeps the group as history; its page
    then says "ungrouped by you" and its More menu has Rename and Delete.
    The group page it lands on, or `/groups` when started from there, says
    so with an Undo, as Clear merged & closed's: the dashboard remembers in
    memory the groups it just ungrouped, and Undo (`/groups/<id>/ungroup/undo`), once, groups again
    the members that haven't joined another group since, pins them under
    the cap and says how many it pinned and how many were over it. It's
    refused while an open group has the name, and stays offered until it
    works, and a link to a group no
    Ungroup just did offers no Undo. Delete leaves the PRs tracked.
  - **Review all left.** The card starts every PR the group has *left*, or
    held by manual reviews alone, that nothing else is doing: polled (as
    above; a past group pins nothing, so none of its PRs start from
    here), with no `.claude` findings and no failed check on
    its head, and that Review now would start. Merged, closed, yours and
    archived members are settled and left out of both lists. The card is
    always shown, whatever `confirm_local_actions` says, and is never
    `data-direct`. "Start N reviews?" lists each in queue order (repos in
    paste order, each stack bottom first, then the loose PRs by place), with
    what it costs as Review now words it, and how many "start now" (head
    checked and clean) and how many start "once their `.claude` check finds
    nothing". Then the ones left out, each with why: `.claude` findings or a
    failed check (with a Start link to the PR's own card and its warning),
    not polled ("Poll again first", or "the group isn't open" in a past
    group), or nothing to start. The post carries
    the keys and which of them start after their check, at most 200,
    decides the set again, and re-asks with the new card if anything
    differs; otherwise it asks
    `serve` once per PR, in order, through `Control::review_when_checked`,
    and lands here with "Started K reviews; J start after their .claude
    check". That is `review_now`'s decision with `runs.start_after_check`
    set, except that it never starts a head whose check found something or
    failed: such a run stays queued and held (see The `.claude` hold). A run
    still waiting for its check shows `Queued · checking for .claude changes
    · starts after`.
  - **Copy for Slack.** The actions' Copy for Slack (and `C`) puts the group on the
    clipboard as a status post, in two flavours the server renders into the
    page: `text/plain` and `text/html`. The heading is the group's name
    alone. Then each repo as
    `owner/name`, with its stacks top first and then its loose PRs; a line
    is `<emoji> <title> <url>`, with several emoji separated by spaces. Within a repo each stack's lines are
    adjacent and stacks (a loose PR is a stack of one) are separated by one
    blank line; repos are separated by a blank line too. The emoji is
    `dashboard.slack_emoji`'s for the PR's state: posted with your stance
    approved, posted otherwise, drafted, running, queued or held,
    left, merged, closed; or, from the chip's status, `needs_rereview` and
    `approved_by_others`. After it come those of the chip's modifiers,
    `conflicts`, `draft` and `blocked`; `N to answer` is yours alone, and has
    none. A PR that isn't polled has no emoji, and nothing else in the
    copy says so; in a review group, one whose drafts or run lead its chip
    has their emoji. In a group of your PRs it's copied though Your PRs hides
    approved ones, as it may not be approved any more.
    Your own PRs are left out of a review group's copy. No copy has the
    drafts, notes or run output: a line says `:memo:`, never what the drafts say.
    The plain text has no Slack markup, which would make Slack paste it in
    place of the HTML and lose the links; the HTML has the name in `<b>`,
    repos in `<i>` and the titles as links. A stack of several PRs is a
    `<blockquote>`, a `<br>` between two in a row, since Slack merges two
    quotes with nothing between them. Slack drops the bullets of a list
    inside a quote, so a copy with any such stack starts every line, lone
    PRs' included, with a typed "• "; one with none has a `<ul>` per PR.
    Paste a batch reads either flavour of it back. The
    button is hidden without the script. Both flavours sit hidden beside
    the actions, here and on the index row, as escaped text that the script
    reads, never as markup; nothing shows them, and the refresh's swap of
    the actions brings config reloads of the emoji. The page shows no emoji
    glyphs. The button writes `text/plain` and `text/html` with
    one `ClipboardItem` (plain text alone where the browser has none) and
    says "Copied" or "Copy failed" in the notice. Titles and the
    group's name are other people's text, so both flavours turn line breaks
    and tabs into spaces, strip other control and bidi characters, collapse
    whitespace and defang Slack broadcast mentions (`@here`, `@channel` and
    `@everyone`, in any case and wherever they occur, lose the `@`; `<!` is
    dropped wherever it appears, terminated or not, with the `>` that ends
    its token). A name with nothing left reads "Group".
  - **A group of your PRs.** The page of a group of your own PRs (see
    Group kinds) reads by their reviewers' decision, as pr-roundup's tags
    do. In Review all left's place is Clear merged & closed (`X`), with the
    count of members a refresh last found merged, closed or gone, and
    shown only while there are some: one post takes all of them out
    at once (`Store::clear_finished`), leaving the group open, and lands
    here, or on the index when sent from its row there, with an Undo,
    which puts back what that clear took out, each at its place, all or
    none (`Store::restore_cleared`). A PR that joined since and has one of
    those places goes behind the one put back, so no two share a place; the
    same goes for a removal's Undo.

    The index and the group page keep these Undos in one record, in memory
    until a restart, so one spent in either place is gone from the other,
    and one that fails can be tried again. The row of a group that's empty
    is off the index, so its page offers one Undo however you came to it:
    that of the latest removal or clear, wherever it was sent from, that
    can still put something back. One whose PRs are all in open groups now
    isn't offered. After Clear merged & closed from all groups, that Undo
    is the whole clear's, as on the index: the page names the other groups
    and says it puts back what was taken out of all of them.

    The heading of Your PRs has Clear merged & closed from all groups while
    any has some: one post (`/groups/clear-finished`,
    `Store::clear_all_finished`) clears every open group of your PRs and
    lands on the index, whose note names the groups and has one Undo for
    all of it. A PR that joined another group since stays there, and the
    note says so. Each PR is counted once, by its chip's status, but that a
    comment to answer doesn't hide where the reviewers stand
    (`MineFacts::reported`): with a change request, a push since the
    feedback, or an approval standing it's counted as without the comment,
    and otherwise as commented. `Commented` is commented, `N drafts` and `N to post`
    as drafted, `CI pending`, `Behind base` and `Approved` as approved,
    `Mergeable` as mergeable, and an archived one by the status it'd
    have if it weren't. Then "X of Y open PRs approved", X being every
    approval that stands, whatever its chip says first. The rows' cells are those
    of the index's Your PRs, with no chips yet; "not polled" names the cap
    of groups of your PRs. Copy for Slack lists every member, by the same
    statuses, less what's yours alone: drafts and accepted comments aren't
    said, so such a PR has the status it'd have without them. Each line's
    emoji is `dashboard.slack_emoji`'s: `waiting` for `Needs review`,
    `commented_on` for `Commented`, `approved` for `CI failing`, `CI
    pending`, `Behind base` and `Mergeable` too, and otherwise the status's
    own. So the copy doesn't say when your PRs' checks fail or are under way,
    or when GitHub would merge one, which is yours to see to, while the
    chips, the bar and the filters do. After it
    come those of its modifiers. `blocked` is among them when GitHub holds up
    the PR and no check is known to be why. One pushed since changes were requested has
    `changes_requested` and then `needs_rereview`, since that verdict
    stands until the reviewer reviews again.
    Your own PR's commented is `commented_on`, apart from
    `commented`, your stance on someone else's. The help's actions have `X` for `R`.
- **Error pages.** When a request a browser is about to show fails, it
  shows a page that says what happened and where to go, with links to the
  index, the queue and the groups and, where the address belongs under a
  PR, a group or the settings, to that. `errors::explain`, one layer over
  every route and the router's fallback, makes them all: from a handler's
  `Error`, or from what axum answers by itself for an unknown address, a
  wrong method, or an address or form that doesn't parse.
  - An unknown address repeats the path. A malformed one shows what a PR's,
    run's or group's address looks like. A missing run, draft or group is
    named. An address that only takes posts, opened, says so and keeps its
    `Allow` header.
  - A PR that isn't tracked links to it on GitHub and has a Review this PR
    button, which posts what the top bar's box would without `start` (see
    Review any PR by URL), so every check and hold there applies. For a name
    that box refuses, such as a repository's that's too long, it says it
    can't be added from there instead. Opening the page fetches
    and starts nothing.
  - A form whose CSRF token is missing or stale says nothing was done, that
    a restart is the likely reason, and to go back, reload and do it again.
    Nothing resends it for you.
  - A refusal gives its reason. A failure shows its error chain, with a Try
    again link if it was a page you opened. A failed post has none, and says
    it may have done some of what you asked.
  - The page runs no script and has no top bar, since what fills the bar may
    be what failed. The store is read only for the links, and one it can't
    find is left out.
  - What reads the answer itself keeps the short one, whose heading and
    `pre.error` the script puts in its notices, or axum's own text: htmx
    (`HX-Request`), a `fetch` (which doesn't ask for `text/html`, or says
    `Sec-Fetch-Mode` other than `navigate`), `/assets/` and `HEAD`. An error
    status on a page of its own, such as a submit's result card, stays that
    page.
- **GitHub addresses.** `/<owner>/<name>/pull/<n>`, with or without more
  after it, such as `/files`, redirects to the PR's page, so a github.com
  address works with its host swapped for the dashboard's. The redirect is
  temporary, and its target is built from the owner, name and number once
  they're checked, never from the path as sent.
- **Old group addresses.** The groups were at `/labels`, and each address
  there goes to the same one under `/groups`, its query kept
  (`groups::moved`): a page by a temporary redirect, as a GitHub address
  does, and a form, from a page left open across an upgrade, by a permanent
  one, which keeps its method and body. The form's CSRF token is checked at
  the old address and again at the new one. Only a path of plain names is
  redirected, and always to one under `/groups`, so no address leads
  elsewhere. A `back` of `/labels` counts as `/groups`.
- **Keys.** The TUI's, where they make sense in a browser: `?` help, `Tab`
  and Shift-Tab switch tab, `j`/`k` or the arrows move, `g`/`G` jump, `r`
  opens the review-now confirm, `x` archives or unarchives, `X` shows
  archived PRs, `i` opens the ignore editor, `c` the chat commands, `/`
  focuses the top bar's Review any PR box on every page that has the bar,
  `b` opens Paste a batch from every page that has the bar (it opens the
  page itself from a confirm page, so two asks never stack), `F` is
  Refresh now (not on a confirm page),
  `f` switches a PR page between its drafts and the files changed (on the
  index it focuses the filter's text box), `s` the
  files changed between unified and split, `a` opens the selected draft's
  Revise box, `1`, `2` and `3` pick the verdict, `p` previews what's
  accepted (see Submit), and
  on the index `v` and `d` open the selected row's reviewers (`v` again,
  what its failing optional checks mean) and lead
  popovers, which `Esc` closes (with `d` on a `.claude` hold's chip,
  `Enter` opens or folds its warning; see The `.claude` hold), `+` opens
  the selected row's "group" menu (see Groups on rows), `n` filters to the
  PRs that need you and back, and on a group row, or Ungrouped's as far as it
  has them (see Group rows) `h`/`l` and Left/Right fold and unfold it, `Enter` does
  either, `d` focuses its bar, which shows its counts, `C` copies it for
  Slack with the ticked ones, `t` ticks it and `T` unticks all, `R` opens its
  Review all left card, `X` clears a group of your PRs of its merged and
  closed PRs (elsewhere `X` still shows or hides archived PRs), and `b`
  opens Paste a batch into it. On a group page `j`/`k`/`g`/`G`/`Enter`
  move and open as on the index, `r`, `x`, `v` and `d` act on the selected
  row, and the group row's `C`, `R` (which always asks first; the help
  says so), `X` and `b` act on the group, and `q` goes back to the
  index. Landing on a group page also makes it the list a posted review
  goes back to.
  `Enter` opens things in sanic-review and `o` opens them on GitHub, in a new
  tab with no opener or referrer, as a link out does (`openOnGitHub` in
  `app.js`). `o` takes the address from the element's `data-github`: a PR's is
  built from its `PrKey`, and a comment's is the one GitHub gave for it, used
  only if it's on `https://github.com/` (`threads::comment_link`; the script
  checks again). On the index, a group page and the queue it opens the selected
  row's PR, and on a group's row, or with nothing selected, it says that it
  needs a PR. On a PR's page it opens what's selected: the comment you clicked,
  else a thread's first, or the comment a posted draft became, where that's
  known (`Existing::posted_link`): for a reply, once a poll since it was posted
  has brought one comment of yours in the thread that can be it, and only one.
  With nothing selected, a draft that isn't posted, or a comment with no
  address, it opens the PR. The preview, a dialog, the help and text boxes keep
  it as they do other keys.
  On a PR's page `j`/`k`/`g`/`G` go on from the drafts into the Review threads
  section, a stop at each thread; `G` goes to the last one shown, and `j` from
  there opens the folded resolved ones, which fold again once the selection
  leaves. In the files view a thread in the diff is selected only by a click, as it's in that section too,
  and the keys go on from where it is. A thread shown in a draft's card is part of
  the card: clicking a comment there selects the draft, whose keys still act on
  it, and marks the comment for `o`. The draft keys do nothing on a selected
  thread, and going on to the next undecided draft passes threads by. The
  selection, the comment and an opened resolved list outlast the page's rereads,
  and come back as the preview closes.
  `Enter` opens a selected PR, `j`/`k` move into a folded part of a box,
  opening it until the selection leaves, and `z` folds or unfolds the
  selected row's group. On the index and a group page, `Esc` with
  nothing else to take it clears the selection, a PR's row or a group's:
  everything that already took `Esc` keeps it (the help, a dialog or
  confirm, a result page's way back, a dropdown, a text box, the
  filter, an open popover), and an open More menu closes first. The
  selection lives only in the page's script, so a refresh doesn't bring
  it back; the next `j`/`k` starts again from the top.
  Clicking an index row opens its PR, as its title does, unless the click
  is on something of its own (a link, a button or other control, an
  action, or a popover or its opener) or ends a text selection; with Ctrl,
  Cmd or Shift, or a middle click, it opens in a new tab. The title stays a
  link. Clicking a draft or a review thread selects it, and the comment clicked
  with it, by the same rule. `Ctrl/Cmd-Enter` sends what you're
  in. In a text box that's its text: a draft's is saved and accepted (see
  Pages), a note to the agent sent, a line of text taken as `Enter` takes it,
  and in the paste box and its preview it previews and adds. On a confirm
  card it's `y`. On a PR's page, outside a box, it's the review's next step:
  accept and preview, then post (see Submit). In a text box it never posts to
  GitHub, and on a list's page, outside a box, it does nothing. Hints on the
  buttons and under the boxes show it as `⌘⏎` on a Mac and `Ctrl ⏎` elsewhere.
  `Esc` in the paste box closes the
  dialog, dropping the text; `y` sends neither. On a PR's page, `Esc` with
  nothing else to take it stops a preview that's loading, or else goes back to
  the index as `q` does. While the preview is in the drafts' place it takes the
  keys: `y` posts, `Esc`, `q` or `n` goes back to the drafts, `1`, `2` and `3`
  pick the verdict, and none reaches the drafts behind it. `q` closes the help, or else goes back to
  the index. A confirm, page or dialog, takes `y`, and `Esc` or `q`
  cancels; on a result page `Esc` takes its way back. Keys are
  ignored while the focus is in a text field, and only then: text left unsaved
  on the page doesn't turn them off, and none of them drops it (a PR's page
  keeps its own, above). `Esc` leaves the field. Once you've typed in a card,
  the keys that would cancel it leave it open and say to press Cancel, and one
  whose `y` is refused stays too; only `Esc` in the paste box drops its text.
  An address typed in the top bar's Review any PR box and not sent is there on
  the tab's next page. Like every key, `/` and `b` are ignored
  while a dialog or the help is open. Pages carry no key hints of their own beyond
  the selected row's actions and their buttons: the top bar's `? keys`
  is the way in. The help shows only the keys the
  page it opens on takes, grouped by what they do in two columns that
  stack in a narrow window. Getting around has Everywhere, Move (lists,
  drafts, and the page's own ways around: the index's tabs, a PR page's
  threads) and View (what's shown: folds, archived,
  the filter, the drafts or files and their layout). Doing things has The
  selected PR (This PR on a PR page; a group page's rows lack `i` and
  `c`), The selected group (the index's group rows), This page's actions (a group page's, the queue's, or a PR page's
  drafts) and In a dialog, Paste a batch's and confirm cards' keys (a
  confirm page's card among them). A group a page has no keys for is left
  out. A confirm page's Everywhere leaves out `q` and `Q`, which it
  doesn't take. The help takes the focus as it
  opens, so the arrows, Page Up/Down and Space scroll it within the
  window, and gives the focus back as it closes. Its × button, whose
  title stays in view as it scrolls, and a click on the backdrop close it
  as `Esc` does; a click whose press began inside the popup, as a text
  selection dragged out of it, doesn't. It lists `r`,
  `c` and `S` as asking first only while `dashboard.confirm_local_actions`
  is on; `r` says it still asks for a PR with `.claude` changes when it's
  off.
- **Settings.** A page of settings the dashboard edits, linked from the
  top bar. Edits are written back to the config file, preserving its
  comments and layout, and take effect through the same reload path as a
  hand edit. Each is a post behind the token and origin checks. It also
  has a section that isn't in the config file, the browser's
  notifications (see Notifications), and a read-only list of the reference
  repositories every profile names, each at the commit last fetched, when, and
  whether looking again failed. "Preferred authors", read-only too, lists
  the entries of `review_requests.preferred_authors`, each team with its
  member count or "members unknown", and isn't there while the list is
  empty. For now the config file's settings
  are manual reviews: `runner.manual_reviews` on or off, how many
  reviews it holds, and the profiles that set their own, each with its
  value, which the page doesn't switch, and `other_authors`, for the
  runner and for each profile that sets its own, read-only too: it's
  edited in the config editor. Turning it on is one post.
  Turning it off while reviews are held goes through a confirm card, "N
  held reviews will start. Continue?", whose post carries that count; a
  post told of fewer than are held by then shows the card again with the
  new count instead of switching. The count is of the queued reviews of
  profiles that follow `runner.manual_reviews`: those a profile's own
  holds stay held. A post turning it off checks the count whether or not
  the last reload had it on, since a page can be drawn before a switch
  elsewhere. A config file that doesn't load isn't written: the post is
  refused, with why. With `dashboard.confirm_local_actions` off, a held
  count replaces the link to that card with a post button naming it,
  "Turn off and start 3 held reviews", which carries the same count and
  re-asks, as a card, in the same case; the result says how many held
  reviews start.

  A second section, "Confirmations", shows `dashboard.confirm_local_actions`
  and one post, `POST /settings/confirm-local-actions` (no GET route),
  to switch it, with the same refusal for a config that doesn't load. It
  says what the setting skips and what always asks: anything that posts
  to GitHub, the approval pick, and a review of a PR with `.claude`
  changes.

## Terminal UI

- `--ui logs`: structured tracing lines. As each run ends it also prints a
  one-line summary of the queued, held and running runs.
  Each finished review logs its PR, suggested verdict, comment and
  unanchored counts, and the first line of its summary.
- `--ui tui`: a ratatui summary with four panes. Drafts aren't edited in
  the TUI. Its only actions are rerunning a review, archiving a PR, adding
  a `skip_titles` pattern to the config, switching manual reviews in the
  config, editing the config (`e`), reordering and cancelling queued runs,
  opening the dashboard and saving its own layout.
  - **Queue.** `Q` opens the queue as an overlay, not a fifth pane, so it
    opens whatever the panes are doing: the same list the dashboard shows,
    running runs first. `j`/`k` move, `K`/`J` move the selected queued run
    up and down, `c` asks and `y` cancels, `S` asks and `y` drops stale
    reviews (see Stale reviews), `Enter` opens the dashboard's queue page,
    `o` opens the selected run's PR on GitHub, and `Esc` or `q` closes. The TUI's own connection is read-only, so the move,
    the cancel and the clear go through `serve`, as `x` and `r` do.
    A move shows at once and gives way to the store's order as soon as the
    store agrees, so the one-second reload doesn't undo it mid-flight; a
    refused one corrects itself within a moment, and a run that started or
    finished leaves the list either way.
  - **Tool outputs.** `t` opens the calls of data tools as an overlay, newest first,
    with what the selected one's command says as it says it (see Tool outputs under
    Dashboard). `j`/`k` pick a call, `u`/`d` scroll, `Enter` opens the dashboard's
    page, `o` opens the selected call's PR on GitHub, and `Esc`, `q` or `t` closes. It stays on the newest call until you pick another, and
    on the end of what's said until you scroll up. A long line is broken with
    nothing added, so an address can be copied. While a command runs, the status
    line names its tool and PR in place of the key hints, so that a login page that
    opens by itself is explained.
  - **Reviews you owe:** open PRs by others that you review: your review
    is requested, or you've left one in any state, or a listed author wrote
    it (see Listed authors), or a teammate's review
    cleared the request before you did (see Request history). Submitting a review
    clears GitHub's request and a push can dismiss the review, so a PR stays
    here through both. The push and ready-for-review triggers use the same
    rule but for the teammate's (`PrSnapshot::is_reviewer`). PRs by an author `authors` excludes
    aren't listed (see Skips), so `r` can't reach them; their dashboard
    page or `sanic-review review` can. Each row has its PR state (below),
    then the latest run's status (queued, held by manual reviews,
    running, drafted, no update, failed, crashed) and the pending draft
    count. A review still waiting
    out the quiet period shows `waiting` with a countdown to when it's
    queued; the scheduler shares those due times with the TUI in memory.
    `waiting` without a countdown means no run and no known due time.
    A PR pinned by a label shows here whatever the window, as one pinned
    by URL does; the TUI has no group view. A list-only PR shows `not queued`, dim and with no countdown, in
    place of `waiting`; its `r` card says what the dashboard's does. A PR
    whose request your review or a teammate's cleared, with no approval, shows
    `not approved` in yellow, after `archived` and before the skip, wait
    and run labels; the TUI has no groups, so that label is where it says
    what the PR needs. A PR that isn't reviewed automatically shows why instead: `archived`,
    `skipped: draft`, `reviewed by you, alice` (you first, then others,
    two names at most and `+N` for the rest), `approved by you` (your
    approval stands on a head that has moved past it; see Skips) or
    `skipped: title`.
    `sanic_core::skip::SkipRules::decide` makes that decision and
    `Skip::status` words it, for the TUI and the dashboard alike. A failed
    or crashed run also shows the first line of its error.
  - **Your PRs:** every open PR you authored, with its PR state (below)
    and pending drafts.
  - **Activity:** recent triggers and run queues, starts and finishes, with
    the first line of the error for runs that failed or crashed.
  - **Log:** the tracing output.

  **PR state** says where a PR stands, in words that combine:
  - `mergeable`: approved, not a draft, and GitHub's `mergeStateStatus` is
    `CLEAN` or `HAS_HOOKS` with no check failing or pending (without one at
    all, approved with passing checks; `UNKNOWN` is GitHub not having said,
    so it isn't). Where the required checks are known, only they count, and
    `UNSTABLE` is mergeable too once they've passed: it's GitHub's word for a
    PR it would merge with other checks not passing;
  - `approved`, when approved but not mergeable yet, with `ci failing` or
    `ci pending` when that's why;
  - `[optional ci failing]`, before the title rather than among these, when
    the required checks passed and only optional ones fail, approved or not;
  - `changes requested`;
  - on your own PR that isn't approved, whose turn others' feedback says
    it is. Feedback is a submitted review that wasn't dismissed and isn't
    an approval (one that doesn't settle the PR, as the first of two
    required, asks nothing of you), or a comment in the PR's conversation, by someone who isn't a bot, the
    PR's author, you (who may have taken the PR over) or in
    `github.ignore_authors`. `commented` is feedback newer than the head branch's
    last change (see GitHub ingestion), with no approval or change
    request standing; `needs re-review` is a change since the latest
    feedback, shown with `changes requested` when one stands. Neither
    shows while the branch's last change isn't known, as for a PR stored
    before it was recorded, until its next refresh;
  - `N unanswered`: threads, the conversation counting as one, that aren't
    resolved and have someone's comment newer than your latest answer.
    Their comment counts from when it was published, since one drafted in a
    review can't be seen until that's submitted; until a poll has said when,
    from when it was written. Yours counts from when you wrote it: a draft
    you began before their reply doesn't answer it, though you submitted it
    after. `N awaiting` goes by when both were written.
    Your own comment answers, and so does your emoji reaction to any comment
    in the thread, as of the reaction's time; review threads only say
    whether you reacted, not when, so the comment's time stands in.
    Approving someone else's PR answers every thread on it, as of your latest
    approval that isn't dismissed; no other review of yours does, nor
    anyone else's. Bots' comments never need an answer. On your own PRs
    every thread counts; on reviews you owe, only threads you've commented
    in. Comments deleted on GitHub count nowhere (see Deleted comments).

  e.g. `approved · 2 unanswered`, or `—` when there's nothing to say.
  Unanswered comments are highlighted: you need to act. So are changes
  requested on your own PRs, until you've pushed since, and `commented`;
  on a review you owe, the author has the changes to make, even ones you
  asked for, so it isn't. Narrow columns shorten it (`approved · 2 new`,
  `2 new`, `changes · re-review`).
  `sanic_core::state::PrState` works it out and words it (`status()` in
  full, `fitted(width)` to fit) for the TUI, and the dashboard's chips start
  from it; the store's
  `pr_state` fills it in for each listed PR.
  "Approved" and "changes requested" are GitHub's `reviewDecision`. A repo
  that doesn't require reviews gives none, so then each reviewer's latest
  approval, change request or dismissal counts, bots' aside: a change
  request by anyone, else an approval by anyone.
  Every PR row shows its github.com URL, so it's clickable. Until the
  dashboard exists there are no dashboard URLs or `views`, so both PR panes
  list every open tracked PR updated within the window. Filtering to unseen items arrives with the
  dashboard.
  The TUI opens its own read-only connection and rereads the store on a
  short interval, so the poller, scheduler and runner don't know it exists.
  Logs never go to stdout while it runs. They go to the log pane and are
  appended to `serve.log` in the data dir.
  Keys: `q` or Ctrl-C quits `serve`; while reviews are running it first
  lists them ("exiting will cancel these running tasks:") and waits for
  Enter or `y`, and any other key stays. A second Ctrl-C quits without
  asking. Tab and Shift-Tab switch pane, passing collapsed ones by, `j`/`k`
  or the arrows move, `g`/`G` jump to the first or last row, `?` shows help.
  The status bar's right end reads `ai R←Q · drafts N`, the runs
  counted as the dashboard's top bar counts them, held reviews left out, and
  the pending drafts of the PRs the panes show (see Top bar under Dashboard
  for both), after where syncing stands while it's held back or
  failing, as the top bar says it beside its counts ("sync failed" in
  red). The help spells out what the bar leaves out, on a line under the
  keys: manual reviews while they hold anything, where syncing stands
  (a low budget's reset as how long until it, since a terminal's time
  zone isn't known), and the queued and running counts in words. A
  failed sync, with its error gist, goes on a line of its own under
  that, so a narrow terminal cuts the gist rather than the counts.
  `w`, `p`, `a` and `l` jump to Reviews you owe, Your PRs, Activity and
  the Log; each pane's title and tab highlights its letter.
  `F` asks for Refresh now and says the answer (see Refresh now under
  GitHub ingestion); whether the UI is in front, by its start, keys and
  the terminal's focus reports, sets how often `serve` syncs (see Sync
  cadence).
  `x` archives or unarchives the selected PR in either PR pane. Archived
  PRs are hidden, and each pane's title counts them; `X` shows them,
  dimmed and marked `archived`.
  **Layout.** Each pane fits its content, collapses to a tab, or takes the
  full screen. Fitting panes get as many rows as their content, except
  that the Log takes any rows left over at the bottom, or Activity while
  the Log is collapsed; with both collapsed they're left blank. When they
  don't all fit, the two PR lists get their content first and Activity
  and the Log share what's left; if the PR lists alone
  overflow, they split the room in proportion to their content and
  scroll, leaving the other two a row each. No shown pane gets less than
  one row. Collapsed panes, and every other pane while one is full
  screen, are tabs on a line above the status bar. `z` cycles the focused
  pane from fit to full screen to collapsed and back to fit; `Z` puts
  every pane back to fit. Jumping to a collapsed pane fits it again, and
  jumping or tabbing to a pane behind another's full screen hands it the
  full screen. Keys that act on rows do nothing in a collapsed pane but
  say how to show it. The TUI's connection is read-only, so it asks
  `serve` to save each layout change, under `tui.layout` in
  `poll_state`, and loads it at startup.
  `c` on a PR in either pane chats with the agent that last reviewed it,
  as `sanic-review chat` does: the TUI gives up the terminal for the chat
  and takes it back when the chat ends, and `serve` keeps running
  meanwhile, leaving Ctrl-C to the chat. `serve` hears those too, so at the
  chat's end the TUI waits until it has dropped them (`front.rs`), or one that
  ended the chat could quit `serve`.
  As in the dashboard, `Enter` opens things in sanic-review and `o` opens them
  on GitHub, both in your default browser. `Enter` opens the selected row's PR
  page in either PR pane or Activity, else (the log, or an empty pane)
  the index. `o` opens that row's PR at the URL built from its `PrKey`, and
  where no PR is selected the status bar says so. `serve` binds the dashboard before the TUI starts and hands
  it the address actually bound on `127.0.0.1`. The browser is launched
  off the UI thread with its output discarded, so it can't stall or draw
  over the TUI; a text browser named by `$BROWSER` still runs in the
  terminal. A failure to launch is logged and shown in the status bar.
  The status bar's key hint includes `Enter` and `o` where they fit, and gives way to
  "refreshing 37/264" while a refresh batch runs, or "fetching comments"
  while a page or a run waits on a PR's comments.
  `i` on a review you owe opens an ignore editor: the PR's title and
  description, read-only, over a pattern prefilled with the title (glob
  syntax escaped) to edit down, e.g. to `build(deps)*`. The pattern is
  typed as the config editor's fields are, with the keys `tui.keys`
  names, taken from the config as `serve` last loaded it, or else the
  guess `serve` made when it started, as the config editor's (see
  below); it has no dropdown, as the patterns
  already written are no start for one they'd have skipped. Under it, a live
  preview lists the reviews you owe it would skip; an invalid glob shows
  its error and can't be saved. Enter asks where it goes, `[review_requests]`
  or one profile, and adds it to that `skip_titles` unless it's already
  there. The file is edited in place, keeping comments and layout, and
  written atomically; `serve` picks the change up through its normal
  config reload.
  `r`, on a PR of either list, shows the card the dashboard's Review now
  does (see Review now under Dashboard); where that starts a review, `y`
  starts it: the held run, or a review of the PR's head as last polled,
  resuming the last review when it can (see `sanic-review review` under
  Process model), and any other key closes it. For a
  skipped or archived PR that's the way to review it anyway; it stays
  skipped or archived. It goes through the store like any queued review, so
  idempotency applies, and it's logged. It runs right away, even under
  manual reviews.
  `m` turns manual reviews on, or off, going by what the config file says
  when it's pressed rather than what the panes last read, which lags a
  write until the reload and the next reread: so a second `m` right after
  the first undoes it, and a switch on the dashboard counts. It counts the
  held reviews in the store then too, and again on `y`. Off, while reviews
  are held, first asks "N held reviews will start. Continue?" and goes
  ahead only on `y`; if more are held by then, as the dashboard's post
  does, it asks again with the new count. It counts as the Settings page
  does, leaving out reviews a profile's own holds, by the profiles'
  settings in the file. It edits only `runner.manual_reviews`
  in the config file the way `i` edits `skip_titles`, and the status bar
  says so until the next key; `serve` applies it as it reloads. A config
  file that doesn't load, at `m` or at `y`, is left alone, and the status
  bar says why instead.
  `e` opens the config editor over the whole screen. It reads as the
  config file, commented: every table under its `[header]`, `github`,
  `poll`, `review_requests`, `runner` and each profile, and under each
  every key it takes, from a schema of the config beside the loader's.
  Above each key is a line of what it does, from the schema, in a dimmer,
  slanted comment than the file's own comments, every one of which shows
  once, where the file has it: above a table's header, a key, a list item
  or a `[[profile.<name>.repos]]` entry; after a header, a value or an
  item on its line; after a list's `[` or before its `]`, empty or not;
  with the first profile, for an explicit `[profile]` header; and what
  the file opens with, set apart from its first table by a blank line, at
  the top. Comments set apart by a blank line after a table's keys close
  that table, however the editor orders the tables, so they show at the
  end of it, set apart the same way; what the file ends with closes its
  last table. A list with comments inside it is an item a line. Keys a
  table has that the config doesn't take show after its own, and tables
  and keys it doesn't take at all at the end, each as the file writes
  it, comments and all, in red, to fix by hand. `[dashboard.slack_emoji]` and the
  `[data_tools.*]` tables aren't edited: they show as the
  file writes them under "set by hand in the file:", not as unknown keys. A test renders configs in
  every shape these take, before and after edits, and checks that each
  comment the file has shows exactly once. A key the
  file doesn't set shows commented out with what it means unset,
  `# model = "auto"`, and where that comes from, `(default)` or
  `(from runner.model)`; one of the wrong type shows in red. A list is on one line when it fits, with the selected item
  marked, and an item a line when it doesn't, or while one's typed into
  it; a profile's `repos` are always an entry a line. `j`/`k` and `g`/`G`
  move by row, a header, a key or a list item each a row, and Tab or `]`
  and Shift-Tab or `[` step from table to table. Enter edits a text or
  number (Enter sets it, a blank unsets it, Esc cancels; a number takes
  only digits), Space or Enter flips a bool from what it means now, set
  or not, and `u` unsets a key (a whole list at once). Every typed field
  is edtui's single-line editor, drawn by the file view, with the keys
  `tui.keys` names: `emacs`, readline's, where Ctrl-U and Ctrl-W kill
  back to the line's and the word's start, as readline's do, and undo is
  readline's Ctrl-X Ctrl-U rather than edtui's Ctrl-U; or `vi`, where
  typing starts in insert mode, Esc goes to normal mode, and Esc in
  normal mode cancels the edit, with Ctrl-W also killing a word in
  insert mode. In normal mode, a command of more than one key is the
  field's to run or drop whole, and edtui only ever gets whole commands
  of one key, so it's never left waiting on half of one. The field
  runs: an operator (`d`, `c`, `y`) doubled, or with `gg`, `G` or `_`,
  on the whole line; with a motion (`h`, `l`, `w`, `W`, `e`, `E`, `b`,
  `B`, `0`, `^`, `$`, and `f`, `t`, `F`, `T` and their character); and
  with a text object (`iw`, `aw`, `iW`, `aW`, a quote's or a bracket's
  `i` and `a`, a count taking that many words or the pair that many
  out); those motions alone, and `gg`; `r` and its character; `x` and
  `X`, which yank what they delete; and a register's name, which the
  field's one clipboard stands in for. It drops an operator's other
  motions and objects (as `dj`, `dis`, `dap`) and `g`'s other commands.
  A count repeats `p`, `P` and `u`, and does nothing to edtui's other
  keys. `.` repeats the last change, the field's or edtui's, but for
  the field's `c`, whose typing edtui keeps to itself: after one, `.`
  does nothing. Their results are vim's,
  a test checks each against what `nvim --clean` with `startofline`
  makes of it, and what they change goes through edtui's edits, so `u`
  undoes it, into the clipboard edtui pastes from. Esc drops a command
  still waiting for more, and the footer says so. A completion typed
  over the field is an edit `u` undoes too, and keeps what's yanked;
  typed mid-insert on from what's typed, `.` repeats it with the insert,
  and one that takes some of it back, or one outside insert mode, leaves
  `.` nothing to repeat, as after the field's `c`.
  Enter sets what's typed from any mode. A number refuses
  only a non-digit that would be typed in, so vi's normal-mode commands
  and emacs's Alt keys still work. edtui's search is left out: a field
  of one line has nothing to search. Unset, `tui.keys` is guessed, and
  shows as `(guessed)`: `vi` when readline's init file (`$INPUTRC`, else
  `~/.inputrc`) last sets `editing-mode vi`, `emacs` when it sets
  `emacs`, and otherwise `vi` when `$VISUAL`, or `$EDITOR` when that's
  unset or blank, names a program whose name has `vi` in it. The guess
  is a pure function of those texts, read once where the editor runs:
  as `serve` starts, for every time `e` opens it, or as `setup` starts.
  The keys are chosen as each field opens, so an edit of `tui.keys` applies
  to the next one. The footer names vi's mode and what Esc does in it.
  While a field's typed into, what it's for in full, what it is unset and
  how it's typed replace what the config does, below. On a list item,
  Enter edits it (a blank removes it), `+` adds one after the rest, `-`
  removes it (the last of the global `teams` or `authors` leaves an empty
  list, shown as the default it means), and `K`/`J` move it up or down,
  since order matters for `teams`, where the last glob to match wins. On a profile's header,
  Enter renames it in place. On a repo entry, Enter opens it over the
  file: its kind (checkout, checkout + paths, github), which Space or the
  arrows switch, keeping the path, remote and globs that carry over and
  setting aside what doesn't, until it's switched back; its path or
  `github` name; a checkout's `remote`, blank meaning discovered; and the
  globs of a path-scoped or `github` entry, edited like a list. `+` on
  `repos` opens a new entry, which goes in the file once it names a
  checkout or a repo, and `-` and `K`/`J` remove and move entries, since
  the first of equally specific ones wins. An entry in a shape the editor
  doesn't know, and repos written as `[[profile.<name>.repos]]` tables,
  are shown to edit by hand. On a profile's header, or the row after the
  last table, `+` adds a profile after the others; on a header, `-`
  removes the profile after a yes, and `K`/`J` move it. The first profile
  added to a file that doesn't say so yet gets a comment right above its
  header with the Precedence rule and that `K`/`J` reorder; it's among
  that header's own comments, so it shows over it, and moving or removing
  profiles keeps it with whichever is first. The footer says
  whether the config loads and lists the main keys, each key bright, as
  in the `f` lists' hints; `?` lists them all. Hints that don't fit are
  dropped whole from the right, but `? keys` always stays. On a profile's
  header or a repo entry, `K/J move` comes after the other keys, just
  before `? keys`, so it takes only the room they leave. When the cursor
  moves onto a profile's header, unless the key left a notice of its own,
  the footer says the rule instead, as a notice the next key clears; an
  edit that leaves the cursor on a header, such as a rename or `K`/`J`,
  doesn't.
  `f` finds what the selected key
  could hold, in a list to pick from:
  - on `review_requests.teams`, your teams, ticked where the filter lets
    their requests count; writing it makes the filter `*` then `!org/slug`
    for each unticked team, so teams you join later count
    until you exclude them, and leaves hand-written patterns alone when
    the same teams count. A filter with only `!` globs is written back
    without the `*`, while it excludes any team. With every team
    unticked it's `["!*"]`, since an empty one is every team;
  - on a profile's `repos`, the orgs you're in and your teams' orgs, then,
    on `s`, a scan for checkouts under a directory (`~` unless `d` types
    another) to a depth `<` and `>` change, with the scanned checkouts'
    owners; what any profile already watches isn't offered;
  - on a `model`, `auto`, the aliases and the models your Claude settings
    and environment name;
  - on a profile's `procedure`, `skills` and `instructions`, the skills
    and instruction files in its checkouts (a path-scoped one's globbed
    directories first) and your own skills, less what that key lists
    already.
  Space picks, Enter adds what's picked. Scans and searches of the disk
  run off the UI thread.
  As a field's typed, a dropdown under it lists what it could hold,
  going on from what's typed: those starting with it first, then those
  with it anywhere, ignoring case. It draws from what the editor has
  already, so typing asks GitHub nothing: a path key's files (procedure,
  skills, instructions, `read_paths`, `runner.claude`, a checkout, the scan's
  directory), listed from the disk once something's typed, a directory
  with a `/`; the models `f` lists; for `teams`, your teams as counted,
  `!` kept when typed; for a `github` entry, your orgs and your teams'
  orgs that no profile watches already, and the repos counted so far; a
  key's few values, as `tui.keys`'s; and a profile's skills and
  instruction files, found as `f` finds them the first time its
  `procedure`, `skills` or `instructions` is typed into, and again after
  an edit. It opens
  once there are options and follows new answers as they come in. ↑ and
  ↓ choose, round from either end; Tab takes the chosen one, or else the
  first, and Enter takes the chosen one but sets what's typed while none
  is, so a value that isn't listed is still set with one key. What's
  taken is typed over the field, and the list goes on from it, as into
  a directory. Esc closes the list and keeps the edit; typing opens it
  again. The footer shows the list's keys while it's open.
  Each edit goes into the file's document in place, keeping its comments
  and layout, and is kept in order. After each one the text is checked
  with the loader off the UI thread, with what remote discovery finds for
  each checkout remembered while the editor is open; the footer says
  whether it loads, and why not, as the status bar does for `m`. `v`
  shows the diff against the file as it was read. Ctrl-S saves: refused
  while the text doesn't load (selecting the profile the error names), it
  shows the diff and writes on `y`, off the UI thread, since writing
  loads the result again, remote discovery included; the footer says
  it's saving meanwhile, and keys other than Ctrl-C wait for it.
  Writing takes a turn with the file's other editors and rereads it; if someone wrote it meanwhile, from the
  dashboard or by hand, the edits are made again on what's there, and a
  file that then doesn't load, or an edit that no longer applies, isn't
  written and says why. It's written as `i` writes, keeping a symlink a
  symlink, and `serve` applies it through its reload. An edit that stops
  manual reviews holding some profiles' reviews, as `serve` last loaded
  them (`runner.manual_reviews` turned off, or a profile's own), asks
  first how many of their held reviews will start, and asks again if
  more are held by `y`, as `m` does. Saving a changed `github.api_url` says it applies when `serve`
  restarts. Esc or `q` leaves, asking first while there are unsaved
  edits; Ctrl-C quits `serve` as it does elsewhere. A file that isn't
  TOML can't be opened; one that is but doesn't load can, since fixing
  it is what the editor is for, and one that doesn't exist opens empty,
  written with a line saying where the format is described.
  Under the file, "What this config does" says, a bullet each (wrapped
  under its own text, not under the `·`), what it watches, as it last
  loaded: its repos, how many in orgs and how many named directly, the
  reviews you're asked for and how many repos
  they're in, and your own open PRs, within `poll.updated_within_days`,
  saying when `serve` is showing another window (one picked on the
  dashboard, or the config's before a save). While the text doesn't
  load, it says why, and the counts stay, dimmed. Repos are each repo
  entries name, plus each watched org's repos (a repository search with
  forks and without archived ones) less those entries claim. PRs are the
  dashboard's lists' searches, kept to the watched orgs and repos in as
  many searches as fit, added up; you're asked for
  `review-requested:@me -author:@me`, which counts team requests too, and
  yours are `author:@me`. The repos you're asked in are those of the PRs
  that search returns, read a few pages at most, so past that, or past
  GitHub's thousand results, it's "at least". Path globs, and a team
  filter that leaves out one of your teams, can't be searched, so where
  they'd cut a count it says "up to" it, with which in brackets; a count
  with neither is plain. How counting is going (still counting, rate
  limited, a failed search, the config not loading) is a line of its
  own. Each of a selected profile's entries says its repos and PRs on both lists at the right of
  its row, as "1 repo · 3 PRs", or "up to 12 PRs" where its globs can't
  be searched; an org's leave out the repos entries claim: left out of
  its search, or, when that doesn't fit in one, counted in searches of
  their own, as many as fit, and taken off the org's. Counts go with the
  entry they're for, found by what it covers (its checkout or org or
  repo, and its globs), so they follow it as it moves, and an entry the
  config didn't have when it last loaded shows none. A failed search
  shows as "count failed", or "couldn't count" in the bullet it's part
  of, and nowhere else. Under `teams`, while `review_requests` is
  selected, your teams show as comments with their requests and whether
  the filter counts them, and `updated_within_days` says how many PRs
  the window hides, as the
  dashboard's hidden counts. Counting runs on `serve`'s runtime: the
  editor says what it wants, most wanted first, and counting starts once
  edits have settled for a moment, one search at a time, asking only what
  it hasn't already been told since `serve` started; its budget and a
  rate limit on it carry over from one opening of the editor to the next. A newer edit drops
  what's still queued. Searches come out of a small budget that refills
  slowly, since they share `serve`'s token and GitHub's secondary limits.
  While `serve`'s poller is paused by a rate limit, counting waits for
  it. A rate limit on the counts stops them, saying for how long, until
  the next edit, which waits it out; a rejected token says to `gh auth
  login`; any other failure is said under the file, and where it counts,
  until that search is counted again, while the other searches go on. A failed search is asked again only when the set
  of searches the editor needs changes, as when an edit changes what's
  counted or another table is selected, not on every edit.
  The terminal is restored on exit, and on a panic on the main or TUI
  thread, which also ends `serve`. A panic in a review task leaves the
  terminal alone and shows in the log pane instead.

## Auto-fix (own PRs)

Auto-fix never pushes. A fix is a local edit, shown in the dashboard next to
its drafted "fixed in <change>" reply. You push it yourself, then post the
reply.

When a profile sets `auto_fix = true`, the fix is applied in that repo's
local entry from `repos`. A PR matched only by a `github =` entry has no local
checkout, so it gets no auto-fix and the dashboard says so.

Fixes always run in a temporary workspace or worktree created under the
checkout's `.workspaces/`, never in your working copy. If the checkout has
`.jj/`, jj is used. Otherwise git.

- **jj: the fix amends the PR's change.** Find the local change from the PR
  head SHA (`jj log -r <sha>` resolves hidden predecessors too), then
  `jj workspace add` and `jj edit <change>` in it. The agent's edits rewrite
  that change directly, and descendants rebase automatically. Record the
  pre-fix commit id so the fix's diff and discard work.
  - If the change was rewritten locally after the push, the fix still
    targets its current commit. The dashboard flags it.
  - Any of your workspaces sitting on that change become stale. The
    dashboard reports this. Recovery is `jj workspace update-stale`.
- **git: the fix is a child commit.** Run
  `git worktree add -b sanic-fix/<pr>-<n> <path> <head-sha>` and have the
  agent commit on top of the PR head.
- **Cleanup.** When a run finishes, whether it succeeded or failed, its
  workspace or worktree is removed: `jj workspace forget` plus removing the
  directory, or `git worktree remove`. The fix itself stays, as the amended
  jj change or the `sanic-fix/` branch.
- **Fix agent permissions.** Unlike review runs, the fix agent has write tools
  in its checkout. It still has no network and no GitHub token. Whether it may
  build or test is a per-profile setting.
- **Dashboard actions** for each fix: view the diff (pre-fix commit to
  current), and discard it. For jj, discard is
  `jj restore --from <pre-fix> --into <change>`, and it's refused if the
  change has moved on since the fix. For git, discard deletes the branch.

## Security

- Listing an author in `auto_review_authors` makes their PRs' content agent
  input without your request, and a team's membership decides who that is:
  whoever an org admin adds to a listed team gets automatic reviews. That's
  the trust a listed team already carried for holds. The agent's limits
  below bound it as they do a requested PR's, and the `.claude` hold still
  stops a PR whose commits, or whose base branch, touch `.claude`.
- PR content is untrusted and may contain prompt injection. The mitigation is
  capability-based: the agent can't post or push, and reaches the network
  only through `serve`'s tools. Those only read, from GitHub within its
  profile's reach and from crates.io what the PR's `Cargo.lock` pins, except for
  the data tools you add, which do what their commands do. So without one that
  can write, the worst it can do is write a bad draft that you then read. That holds as
  far as its skills are trustworthy, and by default sanic-review trusts
  them: with `Skill` in its tools, a skill's shell commands run as you,
  outside `--tools` and, as far as Claude Code documents, `--restricted`,
  and every skill in your `skills` loads as the `sanic` plugin, from
  whatever branch its checkout has out. The PR's own `.claude/skills`
  and `.claude/agents`, and those of each `--add-dir`, reference snapshots included, didn't load under `--restricted` in practice, but that isn't documented. Whether subagents keep
  `--restricted`'s file confinement isn't documented either. A PR whose
  changes touch `.claude`, or whose base branch has changes to it that the
  default branch doesn't, is never reviewed unattended (the `.claude`
  hold, under Process model), unless that branch is one of your
  `trusted_bases`, anyone who can push to which can then run commands as you; Tools under Runner says how to narrow the
  rest.
- The GitHub token lives only in the serve process, and only the web task's
  submit path writes with it: reviews, their replies and 👍s. For an agent's
  tools, `serve` reads with it whether repositories are public, which of an
  org's are, where an open PR's head is, and what code matches a search. A
  checkout's fetch itself goes through git, as a review's checkout does.
- The socket those calls come through is guarded by its file's permissions
  and the caller's user id, as `gh`'s stored token is. It takes those
  tools' calls and nothing else. Any process of yours can call it as any run in
  progress or any open chat, a skill's shell commands included, and so have what
  that run's profile reaches. That includes a chat you printed the command for
  and haven't cleaned up. It can also open a chat itself, by running
  `sanic-review chat`.
- A data tool reaches whatever its command does, as you. What's trusted is the
  config that names it, its script and its skill: anyone who can change those runs
  commands as you, and nothing asks again when they change. Only you can add one
  with `sanic-review tools add`, but anything that runs as you can edit the config
  by itself. The question in the terminal guards against an accident, not against an
  agent that's set on it. What isn't trusted is the arguments. An agent picks them, and a PR's text can
  steer it, so a PR's author can have a say in what's looked up, within what `args`
  allows. They never go through a shell of sanic-review's, but a script that uses one
  carelessly can still run them.
- That a data tool only reads rests on the credential it uses. sanic-review doesn't
  check what a query does, and can't. Give it one that can only read, and only
  what a review needs.
- A data tool's command has `serve`'s environment, other systems' credentials in it
  included, as any command that you start there does. Only GitHub's are taken out,
  and only from the environment: like any process of yours, it can read the ones on
  disk. A tool that logs you in acts as you, so its login may do more than read.
- An agent's call can open a login page in your browser at any time while `serve`
  runs. The TUI and the dashboard say which tool and PR a command runs for: approve
  a login only if one is running.
- What a command says is untrusted, stderr included, since a log can hold anyone's
  text. Tool outputs show it as text, never as Markdown or HTML, without terminal
  escapes or control and bidi characters. A link in it may be anyone's too, which is
  why it shows its whole address. The files hold what the tool's source holds, and
  can hold an address that logs in as you.
- What a data tool answers goes to the model, and stays in the run's transcript in
  the data dir, customers' data included if it has any. An agent can quote it in a
  draft, though it's told not to. PRs in public repositories get no data tools, but
  whoever can read a private repository's PRs can read a review there: read drafts
  before posting them. The answers can hold a prompt injection too, from whoever
  wrote what's in a log or a table. As any process of yours can call the socket as a
  run in progress or an open chat, it can call these.
- What an agent searches for leaves for GitHub, with the token's name on it.
  It's the agent's own text, so it can quote anything the agent has read, a
  private repository's code or a `read_paths` file included. It goes nowhere
  else, and only reads, but a PR's text can choose it.
- For a PR in a public repository, or any with `dependency_source = "always"`,
  crates.io can see from your address which of the PR's crates an agent looks
  into. It's asked for nothing that the PR's `Cargo.lock` doesn't pin from there,
  so an agent can't send it text of its own. A PR's author can: a name and version
  they put in the lockfile, which they could look up themselves. A URL, host or
  name from a PR, a crate or an agent never decides where `serve` connects.
- A crate's archive is unpacked in `serve`'s process, held to limits and to its own
  directory (see What the PR depends on under Runner). Its files are data to the
  agent, as a PR's are, and can hold a prompt injection as well.
- Text in a PR can steer what an agent asks for, and what it finds can reach
  a draft. The profile's reach and the public-PR rule bound that. Only
  repositories in reach are fetched, so a PR can't make `serve` contact one
  of its author's choosing. A PR's text can also point the agent to another
  open PR, whose files anyone who can open one there wrote. The agent is told
  they're unmerged and not instructions, and none that reaches `.claude` is
  checked out.
- A run's Context on its PR's page is mostly what an agent or GitHub said:
  queries, paths, branch and repository names. It's escaped, stripped of control
  and bidi characters, and cut to a length, each list too. Links go only to
  github.com, built from names and commits checked to be of GitHub's form. The
  page names repositories that a public PR's agent wasn't told of, since only
  you see it; nothing of it goes into a prompt, a draft, a submit or Copy for
  Slack.
- `local.command` runs as you, in your checkouts, with GitHub token variables
  taken out of its environment. It comes only from your config: nothing from a
  PR, a repository or an agent chooses it, its arguments or where it runs, and
  no agent, chat or MCP tool can start it or see what it said. A checkout can
  have a PR's commit out, so a tool of yours that runs what it finds there
  would run that too; the built-in runs nothing but git. What a command prints
  is untrusted, since a branch's name or a description can come from anyone:
  its size is bounded, what doesn't fit the contract is refused whole, a PR
  counts only if its URL is one of yours in a repository the checkout is
  of, and the rest is only compared, or shown as escaped text cut to a length. It's never a path, a
  link or an argument.
- Opening a PR page can fetch into the repo's mirror, for the diff of a
  PR no run has one of (see Files changed): only a tracked PR's head and
  base, from `<git_url>`, as a review's checkout fetches them, and never
  with the token. The routes that load that diff's files name the head
  and base in the path, each of which must be a plain commit name before
  it reaches a path on disk.
- Review by URL takes untrusted text, from a field anyone could have
  pasted into. It accepts only github.com PRs, as the URL form or
  `owner/repo#N`: the host must match exactly, so look-alikes, userinfo,
  ports and other schemes fail, and nothing is percent-decoded. Owner
  and repository are held to GitHub's own characters before they reach
  a mirror's path on disk or `<git_url>/<owner>/<name>.git`, so `..`, `/`
  and the like never get that far, and the number to GraphQL's `Int`.
  Parsing fails closed: anything that doesn't read as exactly one of
  those is refused, with nothing fetched or stored. The post is behind
  the token and origin checks like any other, so a page on another site
  can't make the dashboard fetch anything. It stores the PR and lands on
  the Review now card; the review `serve` queues for it is decided by the
  config's rules, as a requested PR's is, and never starts past the
  `.claude` hold, nor does Add and review now or the card's own post. The PR's head is checked
  for `.claude` changes before that card shows, and a head with no check
  holds: the card waits for it rather than offering a start that looks
  clean. At most 20 PRs are pinned by URL, which bounds what polling them
  costs. Labels pin under a cap of their own, `MAX_LABEL_PINNED` (60), and
  every write that sets a label pin checks it in the same transaction, so
  a paste, an Ungroup's Undo, an unarchive or Poll again can't make `serve`
  poll without bound. Membership of an open label counts as being asked to
  review only for the stale check and list-only; the other skips,
  idempotency, manual reviews and the `.claude` hold are unchanged, and
  nothing about labels posts, pushes, starts a run or touches the agent's
  tools, environment or plugin.
- Paste intake's parser (`sanic_core::intake`) reads untrusted text: a
  batch of PRs copied from anyone's Slack message, and the clipboard's
  HTML, which `crates/web` tokenises only for its text and `href`s and
  never renders or stores. The text plus HTML is at most 256 KiB, and
  the paste names at most 50 distinct PRs; past either the whole paste is
  refused, with the reason, and never truncated. Every reference goes
  through the same `PrKey::parse_ref` as Review by URL, so the host,
  owner, repository and number rules are the same and fail closed. The
  scanner only finds candidates and never builds a key itself. It tries
  just the tokens that start `https://` and the `owner/repo#N`-shaped
  ones, so a bare `repo#N`, whose owner is ambiguous, is ignored, and a
  `javascript:` or `data:` link is no candidate. Suggested labels, the
  sender and the live list's titles are stripped of control and bidi
  characters and bounded in length.
- The dashboard's paste intake writes only on `POST /intake`, behind the
  same loopback `Host`, token and same-origin checks as every post; the
  live list's post only parses, the preview post reads GitHub and writes
  nothing, and a pasted key reaches
  GitHub only as a GraphQL variable, never in a document's text, with
  GitHub's answer read as untrusted JSON (an alias it leaves out or adds
  is an error).
  Neither form is ever `data-direct`, and `y` sends neither, so
  `dashboard.confirm_local_actions` can't skip the ask. The paste's HTML
  is tokenised by the server for its lines and `href`s and never stored or
  sent back as markup: a refused preview returns the text and HTML only as
  escaped field values, and the live list only titles, escaped, with links
  built from the parsed keys, never from a pasted `href`. Confirm
  reads every `key` again through `PrKey::parse_ref` and every `label`
  through `LabelName::parse`, with at most 50 and 20, so a hidden field
  edited by hand gains nothing over typing it: a forged key is a PR you
  could have pasted, under the same cap, skips and holds. Paste text,
  labels and the sender never reach an agent.
- The paste editor never lets the browser insert a paste or a drop. The
  script parses the clipboard's HTML with `DOMParser`, whose document runs
  and loads nothing, and builds new nodes from an allowlist: text, breaks,
  blocks as `div`, lists, bold, italic, and links. The only attribute it
  writes is a link's `href`, and only an `https:` URL. HTML whose tags nest
  past any real copy is flattened to its text, links and breaks before it's
  parsed, and the new nodes nest to a fixed depth and stop at the size
  limit, so a crafted paste doesn't hang the page. Scripts, styles,
  frames, media, templates, SVG and MathML go with their content; images go,
  and any other element leaves its text. Flattening takes out tags without
  that distinction, so in over-nested HTML the text and links inside an SVG,
  a template or a media element are kept, as plain text and https links like
  any others. No HTML string is ever put in the
  page, and HTML the server hands back is cleaned the same way. Responses
  turn DNS prefetching off, so a pasted link's host isn't looked up. The
  server trusts none of this and reads both fields as before.
- Review all left (a group page's card) starts reviews of many PRs at
  once, so it's guarded. It starts a run only after a clean check: a PR
  with `.claude` findings or a failed check is left out of the card and
  needs its own Review now card, `review_when_checked` refuses such a head
  again at post time, and a run it flagged (`start_after_check`) is
  released only by a completed check with no findings anywhere on the PR.
  The flag is set by nothing else, and every other run's hold is unchanged,
  so it's no new way to review someone else's PR that touches `.claude`
  without the warning. The card is always shown, whatever
  `confirm_local_actions` says; its post decides the set again and asks
  again if it differs, so a stale card can't start more than was shown, and
  it carries at most 200 PRs. It writes only the store, and asks `serve` to
  queue or start local runs; nothing posts to GitHub.
- Copy for Slack writes the clipboard, on your click or `C`, and sends
  nothing: you paste and send it yourself. It reads only the name, repo,
  state, title and URL of a group's PRs, never drafts, notes or run output.
  Titles and the group's name are untrusted: control and bidi characters are
  stripped, the HTML is escaped (and the page shows it as text, never
  markup), and broadcast mentions are defanged, so pasting it
  can't ping a channel under your name. `dashboard.slack_emoji` values are
  held to the shortcode shape, or to one Unicode emoji (no flag spelled
  with tag characters, which are invisible by themselves), when the config
  loads, so they can't carry text, markup or a mention.
- Every agent, whether a review, a regeneration or a chat, runs without
  any environment variable whose name looks like a GitHub credential,
  ignoring case: any that names GitHub or starts `GH_` and also names a
  token, PAT, secret, password, key, credential or authentication (so
  `GH_TOKEN`, `MISE_GITHUB_TOKEN` and `GITHUB_APP_PRIVATE_KEY`, not
  `GITHUB_REPOSITORY` or `GH_HOST`), and git's own tokens, passwords and
  credentials (`GIT_TOKEN`, not `GIT_CONFIG_KEY_0`). Nor any whose value has a
  GitHub token in it, by how those begin, whatever it's called.
  `sanic_core::env` decides, over what's actually set, rather than a fixed
  list. One of git's numbered `GIT_CONFIG_*` variables takes the others with it. A chat
  command to paste unsets `gh`'s own token variables, which the terminal
  it's pasted in may set, then the others set where it was printed.
- The dashboard only listens on `127.0.0.1`, but any page open in your
  browser can send it requests. So it answers only when `Host` names the
  loopback interface, which stops DNS rebinding. Every state-changing
  request must carry a random token generated at startup, in a form field
  or an htmx header; a page on another site can't read it. When a request
  says where it came from, through `Origin` or `Sec-Fetch-Site`, it must be
  the dashboard itself. Firefox can send `Origin: null` for the
  dashboard's own form posts; that passes only beside `Sec-Fetch-Site:
  same-origin`, which only the browser sets.
- A request refused for its `Host`, `Origin` or `Sec-Fetch-Site` gets one
  line of plain text: no HTML, link or token. Only one that passed those and
  lacks the token gets a page (see Error pages under Dashboard). Error pages
  go through the guard and carry its headers, the refusals included, and
  escape whatever they repeat of the address. The token is in one only for
  the Review this PR button.
- `GET /csrf` answers the token as text, for a page `serve` restarted
  under (see Live refresh under Dashboard). Every page served to a GET
  already carries it, so this is no wider, and it's narrower than a page
  load: on top of the loopback `Host` every request needs, which keeps a
  DNS-rebinding page from reading it under its own name, `Sec-Fetch-Site`,
  when sent, must be `same-origin`, so not even a typed URL gets it, and
  `Origin`, when sent, the dashboard's own (`null` doesn't pass). It
  sends no CORS headers, so another site's script can't read the answer,
  and `Cache-Control: no-store`, so nothing keeps it.
- A page another site sends you to, by a link or `window.open`, shows only
  a link to itself, so that site can't open a confirm page and catch a key
  you're typing. An address browsers would take for another host, such as
  `//host/` or `/\host/`, gets a link to the index instead and isn't shown,
  so the link never leads off the dashboard. Browsers that send
  `Sec-Fetch-Site` say where a navigation came from. Without it, a `Referer` from anywhere but the
  dashboard counts, and no `Referer` doesn't, since typed URLs and
  bookmarks send none. Keys also do nothing just after a page opens or
  comes to the front, or while held down.
- A confirm can also open as a dialog over the index or a PR page. Only
  the page's own script opens it, on your click or key there: it fetches
  the confirm page and shows that page's card, so another site has no
  way to open it. The script sends its form as the page's would, with the
  token and the same-origin checks. When the answer redirects, the page
  it leads to replaces the one you were on in history, so one Back
  leaves it (see the next point); an answer that's a card, a refusal or
  a result, shows in the dialog, and any other error as a notice. Keys
  and clicks settle again when it
  opens, keys are ignored while held, and it opens with focus on the card,
  not its Confirm, so a stray `Enter` or `Space` presses nothing; the
  Agent card's focus is in its text box, where `y` is only a letter, so
  keys typed there neither settle nor are ignored while held. The
  page behind is inert while it's open, and only the latest ask opens.
  Without the script, the link goes to the confirm page itself.
- A post that comes back to the page you posted from adds no history
  entry of its own while the script runs, so one Back leaves that page.
  htmx sends draft edits and decisions, clearing an obsolete flag, thread
  choices and the queue's moves. The script sends the dialog's forms and
  those marked `data-in-place`:
  archive, the recency window, a draft's Ask the agent to revise, and the confirm pages
  for review now, Agent…, cancel, clear stale, manual reviews and the
  title-ignore editor. Each is sent once, and the same checks apply.
  - A redirect back to the page you're on reloads it, keeping your place.
    A redirect elsewhere replaces it, keeping the draft you revised in
    view, since a fetch's answer loses the redirect's `#draft-N`.
  - On a confirm page, a result or a fresh confirm (a count that grew)
    takes the page's place, so a reload shows the confirm again.
  - A refusal leaves the form, re-enabled, with its text, and says why
    in a notice. A failure to reach the server leaves it spent, since the
    post may have landed.

  The review bar's post, to the preview, is sent by the script too, which
  shows the answer in the drafts' place. Posts that go forward to another
  page stay plain: the settings page's own switch, and submitting a review,
  whose pick and payload checks keep it from posting twice. Without the
  script, every form is a plain post.
- One button accepts and then posts, so a press meant for the first step
  must not be taken for the second. The review's form is only ever the one in
  the server's preview, with its payload, its pick and its loading-comments
  wait, and the server's checks on it are the same whichever page showed it.
  Every way to send it, a key, a click on either button or `Enter` on one,
  goes through one handler in the script, which refuses while a preview is
  loading or waits for comments, while the page has only just shown it or the
  button has only just come to post, the comments it waited for having loaded
  included, when the verdict picked isn't the
  preview's, and once it's been sent. Asking for another verdict's preview
  removes the last one's form first. So a double click or double press, or a
  key held down, gets as far as the preview. `Ctrl/Cmd-Enter` in a text box
  never sends a review.
- With `dashboard.confirm_local_actions` off, the cards of some actions
  that change only sanic-review's own state (see Confirms) are marked
  `data-direct`, and the page's script posts their form itself, in place
  of showing the card. It's the same POST the button makes, sent with
  `fetch` from the dashboard's own page (the same send the in-place forms
  use, so its redirect is followed as theirs is), so it carries the token
  field and the browser's own `Origin` and `Sec-Fetch-Site`, and `guard` is
  unchanged: no GET acts, and a request another site sends has neither.
  The script acts only on a card it fetched from a confirm route, never on
  a page's load, and never on a confirm page itself, which ignores the
  mark, so a link or `window.open` from another site gets the "another
  site sent you here" page, as before. A key must pass the same held-key
  and settling checks as for a card, a click acts only once the page has
  settled (earlier, it opens the card to confirm), a page or tab focused
  between the press and the answer doesn't act, and one such action is in
  flight at a time. Framing stays denied and the CSP is unchanged
  (`connect-src 'self'` already allows the `fetch`). A failure shows the
  response's message and leaves the page as it is; the notice of a success
  is stored, as text, in `sessionStorage` only after the response, and
  shown once on the page it lands on. PR text can't mark a card: the
  sanitiser strips `data-` attributes, and the mark is read only from the
  fetched card. A Review now of a PR with a `.claude` hold keeps its card,
  and the post refuses a direct one if a hold has appeared since (see
  Review now). Writes to GitHub and the approval pick are untouched: their
  cards are never marked.
- An approval is picked, never taken from a URL or preselected on an
  ordinary load, even when the agent suggests it. The PR page's verdict
  form is a post, behind the token and origin checks, and sent with
  Approve it gets a random pick id, kept in memory with the run and a
  short expiry, which the preview URL and its confirm form carry. The
  preview records the payload it shows under the pick, and the confirm
  uses the pick up, posting only that payload from that run. So a preview
  URL from history, or a second `y`, can't post an approval again: an
  unknown, used or expired pick is refused, before anything is loaded,
  with a note to pick Approve again on the PR page. Each preview shown in
  the drafts' place has its own pick, a fresh one when you change the verdict
  and back.
- Accept all and its Undo are POSTs behind the same token and origin
  checks. So is the review bar's with `accept=all`, which accepts as Accept
  all does before it redirects to the preview, for a page without the script.
  They write only the store: none reaches the GitHub client, so
  none posts anything, and Submit's preview, confirm and approval pick
  are unchanged. The `accepted=` and `unaccepted=` parameters of the page
  they redirect to only change the words it shows, whether it offers Undo,
  and, when `accepted=` names drafts of the shown run, that the verdict
  form's default is the suggestion, Approve included. A link with such ids
  (in text the dashboard renders, or a reloaded redirect) therefore checks
  Approve without a click on Accept all. The risk is accepted: only the
  default radio changes, and Approve still takes the form post and the preview's
  "Approve this PR" button, under a pick.
- Responses forbid framing, so another page can't trick you into clicking
  Confirm, and the CSP allows only the dashboard's own scripts, styles and
  font. It lets
  images come from the web, for the ones in comments, which are only in a
  page once you click one (see Markdown under Dashboard). The
  referrer policy is `same-origin`: links out to GitHub carry no
  referrer, and the dashboard's own requests keep theirs.
- The dashboard serves a run's files only from that run's own directory.
  The path is always `<data dir>/runs/<id>/<name>`, where the id is a
  number the store confirms belongs to the PR in the URL, and the name is
  one of a fixed few (`transcript.jsonl`, `transcript.2.jsonl`,
  `system.md`, `prompt.md`, `prompt.2.md`): the session and file in a URL
  are closed sets, and no request string becomes part of a path. A symlink
  as the run's directory or as the file is refused, and after opening, the
  file's device and inode must match what `lstat` saw before it, so a file
  swapped in between is refused too; the directory is checked again after.
  A refusal is logged with the PR's URL and shown as "can't be read",
  without a path. Hard links planted in a run directory aren't guarded
  against: only something already running as you could make one, and it
  could read those files directly. Transcript content is untrusted: all of
  it is escaped, Markdown goes only through the sanitising renderer, and
  the text files are `text/plain` under `nosniff`. Reads are bounded (see
  Run output under Dashboard), so a large or hostile transcript can't make
  one response unbounded. The guard, CSP, framing and token rules are
  unchanged: the output routes are GETs behind them, so a cross-site
  fetch gets the "elsewhere" page, and they have no side effects.
- `POST /presence` goes through the guard as every post does. Its answer
  is the change token and the top bar's sync status, which every page
  already shows to a GET; the token is opaque and says only that
  something changed. The read-only connection it's read on can't write
  the store.
- `/runs/ended`, which the notifications poll (see Notifications under
  Dashboard), is a GET behind the unchanged guard: a non-loopback `Host`
  is refused, a cross-site navigation gets the "elsewhere" page, and it
  has no side effects. Its JSON is served under `nosniff`, which keeps a
  cross-site page from including it as a script, and it exposes only PR
  titles the dashboard's HTML pages already serve to GETs. The CSP,
  framing, token, `Origin` and `Sec-Fetch-Site` checks and key settling
  are unchanged, and there's no service worker. A cross-site page can't
  trigger the permission prompt (only the dashboard's own script asks, on a
  click on its own page) or make a notification link elsewhere (the link is
  a path the server built, checked again in the script). The PR title is
  the PR author's: it's bounded, stripped of control and bidi characters
  and shown only as the notification's plain text. Clicking a notification
  only navigates to a dashboard page; a confirm still needs a click or key
  on a settled page.
- `sanic-review critique`, which no release has, asks review agents about their
  environment. It gives them no tools for that, posts nothing, leaves nothing
  that could be posted, and marks what they say as untrusted. A review it runs
  itself is confined as `serve`'s are, and it never starts one of a PR held for
  `.claude`: see Critiques under Development.
- Worktrees come from untrusted code. The agent never builds or runs that code
  unless a profile explicitly allows it (the default is off).
- The agent can read what's committed to the default branches of the
  repositories its profile's `repos` names (only the public ones and the
  PR's own when the PR is in a public repository, unless the profile sets
  `private_reach_from_public`), and everything in its
  `read_paths` (or `runner.read_paths`, when the profile sets none),
  including untracked files such as `.env`, for public PRs too. Injected PR text could get it to copy their
  contents into a draft; nothing leaves the machine unless you post that
  draft, so read drafts before posting them.

## Development

### Tooling

- `rust-toolchain.toml` pins Rust (with `clippy` and `rustfmt`). mise reads
  it as Rust's version file, and rustup reads it directly, so local builds,
  `check` CI and release builds use the same toolchain.
- `mise.toml` pins every other tool: `cargo-deny`, `cargo-nextest`,
  `cargo-llvm-cov`, `cargo-insta`, `dist`, Node for the screenshots task
  and uv for the emoji font task.
- mise is also the task runner:

  | Task | Runs |
  |------|------|
  | `mise run fmt` | `cargo fmt --check` |
  | `mise run lint` | `cargo clippy --workspace --all-targets -- -D warnings` |
  | `mise run deny` | `cargo deny check` |
  | `mise run dist` | `dist generate --check`: `release.yml` matches `dist-workspace.toml` |
  | `mise run test` | `cargo nextest run --workspace` plus doctests |
  | `mise run coverage` | `cargo llvm-cov nextest`. Informational, not part of `check` |
  | `mise run check` | fmt, lint, deny, dist, test |
  | `mise run screenshots` | regenerates the README's screenshots; see below |
  | `mise run emoji-font` | rebuilds the dashboard's emoji font; see [Dashboard](#dashboard) |

- **Every change passes `mise run check`.** Locally this is a rule in
  `CLAUDE.md`, because jj has no commit hooks. In CI, a GitHub Actions
  workflow in `quodlibetor/sanic-review` runs the same `mise run check` on
  each push and PR. Its actions are pinned to full commit SHAs, with the
  release in a trailing comment: `uses: owner/repo@<sha> # vX.Y.Z`.

### Screenshots

The README's screenshots in `docs/images/` come from `mise run screenshots`,
which runs `scripts/screenshots.mjs` under a pinned Node. The banner,
`docs/images/banner.png`, is not a screenshot: it's rendered by hand from
`banner.svg` beside it, with the command in that file's `<metadata>`.

- It builds and starts `sanic-web`'s `demo` example: the dashboard on a free
  loopback port over a fresh store in a temp dir. The store is seeded through
  the `Store` API from invented PRs, all in
  `crates/web/examples/demo/seed.rs`, which is the place to change what the
  screenshots show. You are `quodlibetor`, and everyone else is made up.
- The demo polls nothing, runs no agents, and its GitHub client points at a
  closed port. Its clock is fixed, and the times the store writes as the
  real now are rewritten to the seed's, so the shots come out the same each
  run.
- Headless Chrome (`$CHROME`, else `google-chrome`), driven over the
  DevTools protocol, captures each page in light or dark mode, cropped to
  what it shows. The index's two tabs go first, since opening a PR's page
  marks its review seen. PNGs go through `oxipng` when it's installed.
- The dashboard serves its own emoji font, so the shots need no emoji
  font installed and come out the same on every platform.
- The config editor's shots come from a test of `sanic-review`,
  `crates/cli/src/tui/config/tests/screenshot.rs`, which draws the editor on
  an invented config with its counts answered, into ratatui's `TestBackend`.
  With `$CONFIG_EDITOR_HTML` set, it writes that buffer there as a page: a
  grid of cells of one whole-pixel size, in a light and a dark terminal
  palette, with box-drawing characters drawn as CSS lines so the box joins
  whatever font draws the text. Chrome captures it at twice the scale of the
  dashboard's shots, so terminal-sized text stays sharp. Without the
  variable, `mise run test` still draws it and checks what it shows.
- A page that doesn't load with a 200 fails the run rather than being
  captured.
- The script stops the demo and Chrome and removes their temp dirs when it
  ends, whether or not it succeeded.

The demo example's test, run by `mise run test`, checks the seed still
builds and the pages it shows render; it takes no screenshots.

### Critiques

`sanic-review critique` asks review agents what in their environment got in the
way: the instructions, skills, tools, repositories and limits they had. It's
for improving sanic-review, usually run by an agent working on that, and no
release has it.

```
sanic-review critique <PR url | run id>... [--aware] [--json]
                      [--model NAME] [--effort LEVEL] [--no-serve]
                      [--config PATH] [--data-dir PATH] [--critiques-dir PATH]
```

A PR is reviewed anew and its agent asked; a run id's review is done, and only
its agent is asked. Targets are taken one after another, and one that fails
doesn't stop the rest. `--model` and `--effort` replace the profile's for new
reviews, and the result's `overrides` says so. With a run id among the targets,
they and `--aware` are refused as wrong arguments.
It exits with 0 if every target was critiqued, having nothing to report
included, 1 if any wasn't, 2 if the arguments were wrong, and 130 when
interrupted. Results go to stdout and the log to stderr.

**The feature.** It's behind the Cargo feature `critique` of the `sanic-review`
crate, which isn't a default. `serve` is the same with and without it, and
`--version` says `+critique` in a build that has it. Tests check that a default
binary has no such command and none of the question's text, and that nothing in
the manifests or dist's config turns the feature on. `mise run check` lints and
tests both builds, the one with the feature first, since they make the same
file. To build one: `cargo build -p sanic-review --features critique`, in a
workspace of its own.

**A new review** runs in the command's own process, by the code `serve` uses,
without its dashboard, polling, scheduler and notifications, and neither needs
nor reaches your `serve`. It has a data directory and a database of its own, so
a PR can be critiqued again at the same head. It counts as started by hand:
manual reviews and skips don't apply. A PR that's closed, or that no profile
covers, is refused. Nothing in the code that builds a review's prompt or
command knows of critiques, and a test compares what an agent gets with what
`serve` gives it for the same PR. What differs from a real review:

- It's always of the whole PR, never a push review that goes on in a session.
  To critique one of those, give its run id.
- Comments you posted from earlier drafts are shown as yours, but not as from
  drafts, which only your `serve`'s database knows.
- It has the environment that this build gives. The result has its version.
- It waits for the profile's reference repositories as long as fetching them
  takes. For `serve`'s runs they've usually been fetched before.
- It takes none of `serve`'s slots.
- It's likely to be started from a Claude Code session. The variables which that
  tells its programs about itself with, a token to message it included, are kept
  from every agent, `serve`'s too, and from chats, the command that
  `--print-command` prints included.
- It shares GitHub's limits with `serve`, without either knowing what the other
  is about to ask. It keeps the same reserve of the API limit, but not what
  `serve`'s next syncs will cost, which only `serve` has measured. Below that
  it starts no review.

**`--aware`** tells the agent of a new review at the start that it will be
asked, by one more instructions file after its profile's. Without it, the agent
learns once the review is over. One that knows can take note as it goes, and
may also review differently for it, so the result says which it was, and that
file is all that differs. To compare the two, run it once each way.

**Its `.claude` hold** has no way past it, since the command is meant for an
agent to run for you, and the hold is there so that you look. If the PR reaches
`.claude`, or that couldn't be checked, it's refused before the agent starts.
Start its review from the dashboard, past the warning, and critique that run by
its id. Your own PRs aren't held, as elsewhere.
- The head is checked as `serve` checks one.
- What your `serve`'s database has found, maybe in an earlier head, is copied,
  for this PR and for any that its agent asks for. If that can't be read, for
  whatever reason, or there's no database in `--data-dir`, someone else's PR is
  refused.
- With no `serve` at all there's nothing to read. `--no-serve` says so, for that
  call, and is a wrong argument with a run id. It's only for a database that
  isn't there: one that is counts all the same, and has to be readable.
- That includes what `serve` found under a name from before the repository was
  renamed, which checking the head takes over, as in `serve`.

**Nothing it leaves can be posted.** When a critique ends, its database,
sockets, checkouts and snapshots are removed. What stays is `critique.json`,
which lists the drafts as text, the run's own files and the question's. The
mirrors are shared by all critiques and stay too. Ctrl-C stops the agent,
removes the same, records the target as `interrupted` and starts no other.

**A past run** is found in your `serve`'s data directory, which is only read.
The database is opened so that not even a file beside it is made, and one of
another schema version is refused rather than migrated. So is a run that hasn't
finished, or that has no session or not the files the question needs. A chat
goes on in its run's own session, so the answer may be about that too: the
result has `chatted` for a run known to have had one. A chat whose profile has
`agent_github` off isn't on record, so not every one is known.

**The question** is a further turn in the review's session, forked, so the
session stays as it was. It's asked of a review that failed too, if that left a
session. The agent gets the review's own system prompt, model
and effort, and no tools, MCP server or directories: it answers from what it
has read already. That's also why a run id has no `.claude` hold to pass. It
runs in the critique's own directory. Claude Code found a session by its id
from another directory when this was tried, though that isn't documented. The
prompt and the answer's schema are in `crates/cli/src/critique/ask.rs`. It asks
only for what happened in this review, and an empty answer counts as a result
like any other.

**Checking it.** Each item may quote the session. The quote is looked for, with
whitespace evened out, in the tool calls and answers of the run's transcripts,
subagents' included, in its system prompt and its brief, and in those of the
runs whose sessions it goes on in. What the agent only said itself doesn't
count. That a quote is found says that the text is there, not that the agent is
right. Beside the answer, code measures what it can from the transcripts and
the run's record, such as failed and refused calls. A failed call that no item
quotes is `unmentioned`.

Its turns, time and cost are the review's and the question's apart. Claude
Code's estimate of a session's cost has in it what the sessions it goes on from
cost, which its docs don't say but trying it showed, so each is given less what
came before. If the files of the run that a review goes on from are gone, that
run's cost is still in the review's. If the review's session has had a chat
since, the chat's is in the question's.

**The output is untrusted.** The agent has read a PR and may be repeating what
that told it to say. The JSON marks `feedback` as `untrusted`, the text to read
says so above it, and characters a terminal could act on, or that hide or
reorder text, are escaped in the one, `critique.json` included, and removed in
the other. Nothing in
sanic-review acts on it.

**Where it's kept.** Each critique gets a numbered directory in
`sanic-review-critique`, beside the usual data directory, and `--critiques-dir`
names another. One that `serve` has its data in is refused. `critique.json`
there has the result. It can quote private code, so the directory is readable
only by you. It's kept until you delete it, which you can do at any time. A
critique holds `<n>.lock` while it runs, and the next one cleans up after any
that was killed.

**The skill** `.claude/skills/critique-environment` tells an agent working on
sanic-review how to run a batch and what to make of it: to check each claim
against the session, and to act on none. It's for this repository, so
`install-skill` doesn't write it.

### Dependency updates

The hosted Renovate app, configured by `.github/renovate.json5`, opens PRs
weekly and never automerges. Minor and patch updates share one PR, apart
from the two groups below; each major gets its own.

- Crates: the requirements in `[workspace.dependencies]`. A requirement is
  raised only when a release falls outside it; otherwise just `Cargo.lock`
  moves. Weekly lock file maintenance refreshes the transitive dependencies.
  An update that adds a duplicate version, or unifies one that `deny.toml`
  skips, fails `mise run deny` until someone edits `[bans] skip` on the
  branch: Renovate doesn't touch `deny.toml`.
- Actions in `check.yml`, keeping the `@<sha> # vX.Y.Z` form.
- Tools in `mise.toml`.
- The Rust toolchain in `rust-toolchain.toml`, in a PR of its own, since a
  new clippy can fail the lint step.
- The inputs to `release.yml`: the action SHAs and `cargo-dist-version` in
  `dist-workspace.toml`, plus dist in `mise.toml`, grouped into one
  "release workflow" PR. Renovate can't regenerate `release.yml` (hosted
  Renovate runs no commands), and leaves it alone. Instead, on that PR
  `mise run check` fails at the `dist` step until someone checks out the
  branch, runs `dist generate` and pushes; the PR body says so.

### Releases

Pushing a version tag such as `v0.1.0` runs `.github/workflows/release.yml`,
which builds the `sanic-review` binary, creates a GitHub Release, and pushes
a formula to the `quodlibetor/homebrew-tap` tap.

- [dist](https://github.com/axodotdev/cargo-dist) generates the workflow from
  `dist-workspace.toml`. Don't edit `release.yml` by hand: change the config
  and run `dist generate`. `dist plan` shows what a release would build.
- The version comes from `[workspace.package]` in `Cargo.toml`, and the tag
  must equal it on a commit that carries that version. The trigger is dist's
  default and runs for anything that looks like a version (`v0.1.0`,
  `0.1.0`, `sanic-review-v0.1.0`); a tag for any other version fails the plan
  job and publishes nothing. On pull requests the workflow runs only the plan
  job.
- `mise run release [X.Y.Z] [--push]` (`scripts/release.sh`) makes the tag
  and the version from one number, so they can't disagree. Without a version
  it bumps the patch. It refuses unless the working copy is an empty,
  undescribed change on `main`, `main` is exactly the remote's, and the tag
  exists neither locally nor on the remote. It then commits
  `chore: release vX.Y.Z` on `main` with the new version in `Cargo.toml` and
  the workspace members' `Cargo.lock` entries, runs `mise run check` on it,
  tags it, and moves `main` to it, leaving an empty working copy on top. It
  pushes only with `--push`, `main` first and then the tag, so a remote that
  rejects `main` gets no tag and publishes nothing; otherwise it prints those
  `jj git push` commands. If anything before the tag fails, the release
  change stays for inspection and the script prints the `jj abandon` that
  discards it. It works from the main checkout or a jj workspace, since jj
  does the tagging and pushing and git is pointed at `jj git root`.
  Only plain `X.Y.Z` is accepted, so prereleases (`-rc.1`) need a hand-made
  tag and version.
- `--version` adds the commit the binary was built from and that commit's
  time (not the build's, so builds stay reproducible), e.g.
  `0.1.0 (580b3cb1, 2026-09-24 18:31 UTC)`. The cli's `build.rs` asks git,
  and appends `-dirty` when tracked files differ from HEAD. Cargo reruns it
  only when HEAD, the branch or the index changes, so an edit alone leaves
  the flag as it was until the next commit, stage or `git status`. It says
  `unknown commit` when git is missing or doesn't track the crate: a
  tarball, or a jj workspace under `.workspaces/`, where the git found is
  the enclosing checkout's. Release builds run in a shallow checkout of the
  tagged commit, which is enough. A build cache that replays build-script
  results across checkouts, such as mbx with build-script caching on, can
  make a local `--version` stale or `unknown commit`; release builds don't
  use one.
- Targets are macOS and Linux (glibc), each on arm64 and x86_64. Linux builds
  run on Ubuntu 22.04 so the binaries run on Debian 12, Ubuntu 22.04 and
  newer. The x86_64 macOS binary is cross-compiled on the arm64 macOS runner.
  Runners are pinned in `dist-workspace.toml` rather than following GitHub's
  `-latest` labels.
- Actions in the workflow are pinned to commit SHAs through
  `github-action-commits`, each with its release in a comment. Binaries
  get GitHub artifact attestations, so `gh attestation verify <file> --repo
  quodlibetor/sanic-review` checks a download. `cargo-auditable` is off,
  since dist installs it unpinned.
- The crates stay unpublished. The binary crate opts back in to dist with
  `[package.metadata.dist] dist = true`, since `publish = false` would
  otherwise exclude it.
- The tap job pushes with the `HOMEBREW_TAP_TOKEN` repository secret: a token
  with write access to `quodlibetor/homebrew-tap`'s contents.
- Each archive ships both license files, and the Homebrew formula declares
  the license from `Cargo.toml`.
- macOS binaries aren't signed or notarized.

Installing:

```sh
brew install quodlibetor/tap/sanic-review
# or
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/quodlibetor/sanic-review/releases/latest/download/sanic-review-installer.sh | sh
# or
cargo binstall --git https://github.com/quodlibetor/sanic-review sanic-review
```

Homebrew and the installer script don't set macOS's quarantine flag. A
tarball downloaded with a browser does, and Gatekeeper then refuses the
unsigned binary; clear it with `xattr -d com.apple.quarantine sanic-review`.

### Cargo workspace

```
crates/
  core/      types, config, repo matching, trigger logic
  github/    REST and GraphQL client. Read paths, plus the write paths `web` calls
  store/     SQLite schema, migrations, queries
  runner/    claude invocation, VCS (jj/git) checkouts, fix workspaces
  web/       dashboard and the only caller of GitHub write paths
  cli/       the `sanic-review` binary, UI modes
```

- The crates only serve this repo. They have no public-API stability concerns
  and aren't published (`publish = false`).
- The root `Cargo.toml` declares every dependency, as a plain semver
  requirement, in
  `[workspace.dependencies]`. Member crates write `foo.workspace = true` (or
  `foo = { workspace = true, features = [...] }`) and never state a version.
  The committed `Cargo.lock` does the exact pinning.
- Lints live in `[workspace.lints]`, which each crate inherits with
  `[lints] workspace = true`: `unsafe_code = "forbid"`, a curated set of
  clippy pedantic lints, and `unwrap_used` / `expect_used` denied outside
  tests.
- `Cargo.lock` is committed. `cargo-deny` checks advisories, a license
  allowlist, and that crates come only from crates.io, and denies duplicate
  versions. Duplicates that can't be unified yet go in `deny.toml`'s `[bans]
  skip`, each with what forces it; `mise run deny` fails
  on a skip that no longer matches, so the list can't outlive the reason.
- The code is licensed `MIT OR Apache-2.0` (`LICENSE-MIT`,
  `LICENSE-APACHE`), set in `[workspace.package]` and inherited by every
  crate with `license.workspace = true`. cargo-deny's license allowlist
  covers dependencies only; it skips the unpublished workspace crates
  (`[licenses.private] ignore`).

### Errors

`color-eyre` is used in every crate. `eyre::Result` plus `.wrap_err(...)` at
each boundary gives a chain of context, a backtrace, and a `tracing` SpanTrace
showing which poll, run or PR the error happened under. `color-eyre`'s
sections add suggestions to errors the user can act on (bad config, missing
remote, expired token). Where the caller has to branch on a failure (rate
limited, not modified, auth rejected), that's a return-type enum, not a
downcast.

### Testing

- GitHub, the `claude` runner and the clock sit behind traits, so tests never
  use the network or spend tokens.
- GitHub client integration tests run against `wiremock` with recorded JSON
  fixtures. Since fixtures are hand-written, every GraphQL query is also
  validated offline against GitHub's published schema, vendored in
  `crates/github/schema/` with the command to refresh it, so a field or
  argument GitHub doesn't have fails a test instead of every poll.
- Runner tests use a fake `claude` executable that returns canned structured
  output.
- Debounce and polling tests use `tokio::time::pause()`, and so do the
  config editor's counts, against a fake of the `EditorGithub` trait.
- VCS tests create real jj and git repos in tempdirs. They cover remote
  discovery, workspace and worktree creation and cleanup, and fix amend and
  discard.
- Local state's built-in runs against real git repositories in tempdirs, one
  of them set to run a program at every chance git gives, to see that nothing
  runs and no file changes. When checkouts are asked is tested with a fake
  that answers and paused time. The published schema, the examples in
  local-state.md and the parser are held to each other.
- SQLite tests get a fresh database per test, with migrations applied.
- `app.js` has no test harness, since adding Node to the gate is a toolchain
  change. The notifications' signal is tested at the store (`ended_runs`
  paging, filtering and requeues) and the handler (cursor parsing, the
  text and link built, the guard); the browser side is checked by hand:
  loading pages never prompts; Settings shows `off`; picking Ephemeral or
  Persistent prompts once, Allow shows what you picked and dismissing the
  prompt shows `off` again; with two tabs open and a run finishing there's one
  notification, titled with the PR's title, whose click focuses a tab on the
  PR page (the output page for a failure); closing the polling tab hands
  over to the other and closes the notifications it opened; going to either
  tab closes them all; one that comes while either has the focus closes by
  itself; a persistent one otherwise stays, where the browser and OS let it;
  turning off in one tab turns it off in the other;
  blocking it in the site's settings shows `blocked by the browser`; and
  finishing a run with every tab closed, then reopening, notifies nothing.
- `insta` snapshots cover prompt assembly, GitHub payload previews,
  dashboard HTML, and the TUI's and config editor's screens, drawn on
  ratatui's `TestBackend`. Beyond listing a typed path's directory for
  the dropdown, the editor's keys act only on its state: checks, saves
  and searches of the disk come back as outcomes its host carries out,
  and the host asks it what to count and hands it the answers.
- Whether stdin and stdout are terminals, and whether `serve` has the
  foreground, is passed in as values, so choosing the UI and opening the
  editor on a first run are tested without a terminal.
- The GitHub token is wrapped in a redacting type, so it can't appear in logs
  or `Debug` output.

## Milestones

1. Config, SQLite, GitHub poller and reconcile, event log. `--ui logs` prints
   detected triggers.
2. Scheduler with debounce, runner for `review` on someone else's PR, drafts
   stored.
3. Dashboard: view, edit, accept or reject, submit with payload preview.
4. `reply` and `respond` runs, stale-draft handling, incremental reviews.
5. TUI.
6. Auto-fix.

## Deferred

- A dashboard button to push code, meaning a local fix, as an explicit user
  action. Until it exists, you push fixes with your own tooling.
