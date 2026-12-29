---
name: sanic-review-tools
description: Write a sanic-review data tool, a command that sanic-review's review agents can call to look things up in the user's own systems, from a script or a skill that the user has. Use when asked to give review agents access to logs, a database, metrics or another system, or to turn a script or skill into a sanic-review data tool.
---

# Writing a sanic-review data tool

sanic-review's review agents have no shell and no network. A data tool is a
command that the user's config names, which `sanic-review serve` runs for them
with arguments that it has checked. The agent calls it as `mcp__sanic__<name>`
and gets what it prints.

You write the block and test it. The user adds it: `tools add` asks them in
their terminal, and you can't answer for them. Don't edit the config yourself.

## The steps

1. Read the script or skill that does this today. Find the one command an agent
   would need, what varies between calls, which credentials it uses, and what
   has to be set up first.
2. Decide whether it needs a wrapper (below).
3. Write the block to a file.
4. Check it with `sanic-review tools check <file>`, which runs nothing.
5. Try it with `sanic-review tools try <name> '<json>' --file <file>`, which
   runs it and prints what an agent would get. Try the hostile arguments below
   as well as real ones.
6. Give the user the command to run:
   `sanic-review tools add <file> --profile <profile>`. Tell them which
   credential it uses and what that can do.

## The block

```toml
[data_tools.log]
description = "Search one service's container logs"
command = ["scripts/logs.py", "--cluster={cluster}", "--from={from}", "--grep={text}"]
dir = "~/src/ops/skills/log-query"
env_file = "~/.config/sanic-review/log.env"
env = { ROLE = "READ_ONLY" }
skill = "~/src/ops/skills/log-query"
skill_files = ["indexes.md"]

[data_tools.log.args]
cluster = { enum = ["qa", "prod"], description = "Where the service runs" }
from = { type = "time", description = "The start of the search" }
text = { type = "string", optional = true }
```

- `description`: what the agent goes by when it decides to call it. Say what it
  answers, not how.
- `command`: the program, then its arguments. The program is an absolute path,
  one from `~/`, one relative to `dir`, or a name on `PATH`. There's no shell:
  each element is one argument, and `{name}` in it is replaced by the agent's
  value. An element whose optional argument is left out is left out whole.
- Write flags as `--flag={name}` in one element. An element that starts with a
  placeholder refuses values that start with `-`.
- `args`: each placeholder has one entry, with `enum`, `pattern` (a regular
  expression for the whole value) or `type` (`string`, `integer` with optional
  `min` and `max`, or `time`). A `time` is ISO 8601, relative such as `-6h`, or
  `now`. Use the narrowest that works: an `enum` for clusters, tables and
  environments. `description` and `optional` go in any of them.
- `dir`: where it runs. Without it, the program's own directory.
- `env_file` and `env`: variables from a file of `NAME=value` lines, and fixed
  ones. They go over the environment of `serve`, which it gets all of but GitHub
  credentials. Put no secret in `env`: name it in `env_file`. Keep that file out of
  every directory in a profile's `skills`, `procedure` or `read_paths`, where an
  agent could read it: such a config doesn't load.
- `timeout_secs` and `max_output_kb`: lower or raise its limits.
- `skill`: a skill's directory, for the agent to learn what to ask. It gets a
  copy of `SKILL.md` and of the `skill_files`, and nothing else from there. Use
  this and not the profile's `skills` for a directory with more than a skill in it.

Elements that no flag names go by their place, so one that's optional can't have
another after it. An argument never goes in code: `tools check` refuses the usual
ways, such as `["sh", "-c", "grep {text} log"]`, `["python3", "{file}"]` or any in
an `ssh` command, but it can't know what your own script does with one.

## When to write a wrapper

Write a script when the command needs more than arguments:

- Setup, such as a port-forward or a virtual environment. It has no terminal to
  ask on: stdin is closed.
- A login. One in the browser works, since it has what opens the user's. Say
  what it waits for on stderr, with the URL, which the user sees. A call that
  runs out of time tells the agent nothing of what it said, but one that fails
  does, without URLs: don't print a login's code there, and print nothing of a
  login on stdout. Waiting counts toward `timeout_secs`.
- More output than an agent can use. Pick the fields, cut the rows, and print
  the newest or the most telling first, as only the start is kept.
- Several steps, or a query to put together.

Put it in `~/.config/sanic-review/tools/`, make it executable, and say why it
failed on stderr with a non-zero exit, since the agent gets the end of that. It
gets nothing of stdout then. Anything it starts in the background is killed with
it, unless that starts a session of its own, as with `setsid`. Don't: nothing ends
it then.

Quote what it's given. The arguments are the agent's, and what the agent asks can
be steered by the PR it reads:

```sh
#!/bin/sh
set -eu
exec grep -F -e "$1" -- "$HOME/logs/current.log"
```

- Always `"$1"`, never `$1`, and never `eval`, `sh -c "… $1"` or a value pasted
  into code of any language.
- Pass values to a database as bound parameters, and to JSON through an encoder
  such as `jq --arg`, not by joining strings.

## Try hostile arguments

Each has to come back as data that wasn't found, or be refused:

```sh
sanic-review tools try log '{"cluster":"qa","from":"-1h","text":"$(id)"}' --file block.toml
```

Try `$(id)`, `` `id` ``, `; id`, `' OR '1'='1`, `"`, a line break, `../..`,
`*`, and a leading `-` such as `--help`, in every argument that takes them.

## Read-only comes from the credential

Use a credential or a role that can only read, and only what a review needs.
Don't rely on checking the query, such as refusing any but `SELECT`: a function
or a second statement gets past that. If all there is can write, tell the user
so and stop there.

What it prints reaches a model and stays in the review's transcript on disk, and
an agent can quote it in a draft. Leave out columns nobody needs, personal
details above all.
