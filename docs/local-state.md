# Local state

sanic-review says on your own PRs when your local copy isn't what's pushed.
For checkouts used the standard way, with a git branch per PR, it finds that
out itself. For any other tool, `local.command` in the config names a program
that does, and this is what the program prints. [DESIGN.md](DESIGN.md) says how
the answer is used, under Local state.

This is version 1. [local-state.schema.json](local-state.schema.json) is the
same as a JSON Schema.

## Running

- The program runs with its working directory in a checkout, once for each
  checkout that profiles' `repos` name, unless `local.checkouts` gives that one
  something else.
- It prints one JSON object on stdout. Exit status 0 means the output is whole;
  with any other, stdout is ignored, the last answer stays and the program is
  asked again later. The end of its stderr is shown as why.
- It's asked often, while you're looking at the dashboard, so it should only
  read, and it shouldn't need the network. It gets no stdin and no GitHub token,
  and is stopped, with whatever it started, if it takes too long or prints too
  much.

## Output

```json
{
  "version": 1,
  "generated_sections": [["<!-- rings -->", "<!-- /rings -->"]],
  "pull_requests": [
    {
      "url": "https://github.com/sanic-hq/services/pull/12",
      "local": {
        "code": "changed",
        "pushed_head": "57935f007c1c2c0f6b8d5a4e0b3a1f9e8d7c6b5a",
        "commit": "7657936e1b7b43cdd9653377c40f33b6a1eeaff7",
        "change": "npsmskrwzryo",
        "title": "feat: Spin before the loop",
        "body": "Charges the spin dash on the way in."
      }
    }
  ]
}
```

- **`version`** is 1. It goes up only for a change that a reader has to know of.
  Fields that aren't here are ignored, at every level, so a tool can print more.
- **`pull_requests`** has one entry per PR. A tool that can't see GitHub may
  list PRs that have since closed. Only your open PRs in the repository that the
  checkout is of are looked at.
  - **`url`** is the PR's page. Required.
  - **`local`** is the local copy. Absent, or null, when there is none.
- **`local.code`** says how the local copy compares with what's pushed, by the
  diff alone. Required.
  - `same`: the local diff and its base are what's pushed.
  - `rebased`: the same diff on another base.
  - `ahead`: local has everything that's pushed, and more.
  - `behind`: what's pushed has everything that local has, and more.
  - `changed`: they differ, and the tool can't say, or doesn't, which is newer.
  - `conflict`: the local copy has unresolved conflicts. That's worth saying
    whatever was pushed, so it wins over `unknown`.
  - `unknown`: there's a local copy that couldn't be compared, for example
    because the pushed head isn't fetched.
- **`local.pushed_head`** is the PR's head that the local copy was compared
  with, a full SHA. A reader that knows of another head takes `code` as out of
  date, unless it's `conflict`. Required unless `code` is `unknown` or `conflict`.
- **`local.title`** and **`local.body`** are what the tool would write to the
  PR, without anything it generates itself, such as a list of the stack. The
  reader finds an edited title or body by comparing them. Absent means not
  compared.
- **`local.commit`** (a full SHA) and **`local.change`** name the local copy, to
  show.
- **`local.copies`** is how many local copies there are, when a tool finds
  several and picks one. Absent means one.
- **`local.reason`** says in a few words why `code` is `unknown`, to show.
- **`generated_sections`** is a list of the first and last line of each section
  that the tool adds to a PR's body.

A field that's there has the type it has here; only `local` may be null. An
answer that breaks any of this is refused whole.

### Comparing a body

Before `local.body` is compared with the PR's, the reader

1. turns CRLF into LF in both, and drops the spaces at the end of each line;
2. takes out of the PR's the last complete section of each pair in
   `generated_sections`: the end line that comes last, the nearest start line
   above it, each alone on its line, and all between them. What's before and
   after is left a paragraph apart;
3. trims both ends of both.

### Nothing to say, and nothing to compare

A PR with no local copy, one whose head isn't fetched, and one in conflict:

```json
{
  "version": 1,
  "pull_requests": [
    { "url": "https://github.com/sanic-hq/services/pull/12", "local": null },
    {
      "url": "https://github.com/sanic-hq/services/pull/13",
      "local": { "code": "unknown", "reason": "its head isn't fetched" }
    },
    {
      "url": "https://github.com/sanic-hq/services/pull/14",
      "local": { "code": "conflict", "change": "kkmpptxz", "copies": 2 }
    }
  ]
}
```

With no PRs at all:

```json
{ "version": 1, "pull_requests": [] }
```

## Example: jj-spr

[jj-spr](https://github.com/quodlibetor/jj-spr) keeps each PR as a jj change
rather than a branch. `jj-spr list --local --format json` prints this from the
repository alone:

```toml
[local]
command = ["jj-spr", "list", "--local", "--format", "json"]
```

It exits nonzero while jj's operation log is forked, until the next `jj` command
joins it. Run `jj-spr list` once by hand for PRs opened on another machine, so
that it records which branch each has.
