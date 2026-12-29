# sanic-review

Human-guided LLM review of GitHub PRs. The design lives in `docs/DESIGN.md`;
read it before changing behaviour, and update it when behaviour changes.

## Invariant

Nothing is posted to GitHub or pushed on the user's behalf except through an
explicit user action (a dashboard click or a command they run). sanic-review
never hands an agent GitHub credentials: it strips token variables from the
agent's environment, and its tools can't write, run commands or reach the
network, except through `serve`'s own MCP tools, in a chat too, which never hand
over the token. They only read: from GitHub, only within the reach of the run's
profile, and from the package registries fixed in the code, only packages that
the PR's lockfile pins there, checked against its checksum and never run. A URL,
host or name from a PR, a package or an agent never decides where `serve`
connects, and a name goes to a registry only if the lockfile says that it came
from there. The one exception is a data tool: a command in the user's config
that `serve` runs for an agent, as the user, wherever it reaches. The config,
the script and its skill are trusted, and what an agent passes isn't: `serve`
checks each argument against the config and never puts one in a shell. The
config's check for one in code for an interpreter catches common mistakes and
isn't a guarantee. A data tool is never handed a GitHub credential in its
environment, by what the variable is named or by how a GitHub token begins, though
as the user's own process it can read one on disk. Only a profile that names it
has it, and only while GitHub's answer to that call says that the PR's repository is
private, which no setting lifts. sanic-review adds one to the config only on the
user's yes in a terminal, and no flag stands in for that: this stops an accident,
not an agent that runs as the user and edits the config itself. A config where
agents could read a data tool's `env_file` by themselves doesn't load. Never run a command,
or load a skill, from a PR checkout or the data dir. Every new tool there
checks reach in `serve`, on results as well as requests, by GitHub's own
answer to that call: without one it gives nothing but the PR's own repository,
and no answer lets another call have anything. Skills
and subagents are trusted: with Skill or Agent in an agent's tools, the
skills and agents Claude Code loads (your `skills`, linked into each run's
`sanic` plugin, and possibly the PR's own `.claude/` and those of each
`--add-dir` checkout) run as the user and could reach credentials stored
on disk. Never link a PR checkout's skills into the plugin. `local.command` runs
as the user in their own checkouts, without GitHub token variables: it, its
arguments and where it runs come only from the user's config, its output is
untrusted and only compared or shown, and no agent, chat or MCP tool can start
it or see what it said. Don't add code paths that weaken the rest of
this, and keep the trust boundary documented in `docs/DESIGN.md` (Tools,
Security) when it changes. A review of someone else's PR whose head has a
`.claude` path, or a path a `.claude` symlink leads to, from its own commits or
its base branch's that the default branch doesn't have, never starts unless
the user starts it past the warning, and then only past what that warning
showed: asking for a review isn't being shown one. Only the user's word that a base branch is
trusted (`trusted_bases`) lifts that, for what's on that branch; never infer it.
Printing the warning isn't enough: a command asks, or is told `--past-hold`.
A check counts only for the base and the trust it was made with, except that
one that found nothing still does under more trust, and every new way of
starting a review, revision or chat goes through that hold, compares what you
were shown right before its agent begins, and gets its row in
`crates/cli/src/serve/starts.rs`. An open PR's head that an agent asks for
gets the same check before it's anywhere the agent can read, and nothing lets
one past it but being the user's own.

## Gate

Every change must pass `mise run check` (fmt, clippy with `-D warnings`,
cargo-deny, `release.yml` freshness, nextest + doctests) before it is
described as done. CI runs the same task. `mise run coverage` is
informational.

## Conventions

- Dependency versions live only in the root `Cargo.toml`
  `[workspace.dependencies]`, as plain semver requirements. Member crates use
  `foo.workspace = true`. `Cargo.lock` is committed.
- Every crate inherits `[lints] workspace = true`. No `unwrap`/`expect`
  outside tests.
- Errors: `color_eyre::eyre::Result` with `.wrap_err(...)` at boundaries.
  Failures a caller branches on are return-type enums, not downcasts.
- Logs and error messages identify a PR only by its URL (`PrKey::url()`),
  never `owner/name#N`, so it's clickable. Warnings and errors always carry
  `url` themselves, since a filter can disable the span; info/debug events
  may rely on the span when one covers the work.
- Tests never touch the network or spend tokens: GitHub, `claude` and the
  clock go behind traits with fakes.
- Every GraphQL document is a `*_QUERY` (or `*_MUTATION`) const listed in
  `QUERIES` in `crates/github/src/graphql.rs`, so the tests check it
  against GitHub's vendored schema (`crates/github/schema/`).

## Releases

`.github/workflows/release.yml` is generated by dist from
`dist-workspace.toml`. Change the config and run `dist generate`; never edit
the workflow by hand. dist writes to the git root, which from a jj workspace
is the main checkout; run it from the workspace root as
`GIT_CEILING_DIRECTORIES="$(realpath ../..)" dist generate` so it writes
there instead. `mise run check` fails while `release.yml` is stale.

Releases are cut with `mise run release`, which sets the version and the tag
together; don't tag by hand, except for the prereleases it doesn't cut (see
`docs/DESIGN.md`).

## VCS

This repo uses jj. Work in a workspace under `.workspaces/`, and run
`jj st` after edits so they are snapshotted.
