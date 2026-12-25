---
name: sanic-review
description: Group pull requests in sanic-review so related work is reported and reviewed together. Use after opening or pushing a pull request, when asked to group, label or organize pull requests, or when asked which pull requests belong together.
---

# Grouping pull requests with sanic-review

sanic-review keeps local groups of pull requests. A group of the user's own
pull requests is listed on its dashboard with each one's review state, and
copied into Slack so it can be reviewed together. Group freely: the user
doesn't need to be asked first.

## Commands

```sh
sanic-review labels list                     # every open group and its pull requests
sanic-review labels add <PR> "<group>"       # add a pull request and its stack
sanic-review labels remove <PR>              # take one pull request out of its group
sanic-review labels rename "<old>" "<new>"   # rename a group, or merge it into another
sanic-review labels ungroup "<group>"        # ungroup a group whose work is done
```

`groups` is another name for `labels`. `<PR>` is a GitHub URL or
`owner/repo#123`. `add` also adds the rest of the pull request's GitHub
stack that sanic-review tracks, so adding one pull request of a stack is
enough. A pull request is in one group at most: `add` of one that is in
another group moves it out of that group, along with the members of its
stack that are in the same group. Members of its stack in a different group
stay there, and `add` says which; add each of those by itself to move it.
Ungrouping a
group lets its pull requests go and keeps the group only as history; its
name is then free for a new group. A group of other people's pull requests
is also ungrouped by itself, as finished, once every pull request in it is
settled.

A group holds one kind of pull request: the user's own, or other people's
that the user reviews. It takes its kind from the first pull request added
to it, and `add` refuses a pull request of the other kind. Group the pull
requests you open for the user, which are theirs; adding someone else's
pull request asks the running `sanic-review serve` to queue a review of it,
so do that only when the user asks.

The user's own pull requests are added whether or not `serve` is running,
once it has run at least once, including one you just opened that
sanic-review hasn't seen yet. If `add` says `serve` isn't running, the pull
request is someone else's or couldn't be read from GitHub: tell the user
rather than retrying.

## Choosing a group

A group names a piece of work that a reviewer would want to read as one
meaningful chunk: the pull requests that only make sense next to each
other, or that together finish one goal.

- **Run `sanic-review labels list` first** and reuse an existing group when
  the pull request belongs to that work, even across repositories. Don't
  create a near-duplicate of a group that already exists.
- **Not too broad.** A group like "fixes", "backend" or "misc" lumps
  unrelated work together, and nobody can review it as one thing.
- **Keep a ticket's and a stack's pull requests together.** Pull requests
  linked to the same ticket almost always share a group, as do the pull
  requests in one GitHub stack (each based on the one before). Split them
  only when there are a lot of them, or the ticket is scoped too broadly to
  review as one thing.
- **Not too narrow.** A group usually spans several tickets or stacks that
  serve the same goal; a group per pull request, per ticket or per stack
  groups too little. A single pull request gets its own group only when it
  really is its own piece of work and more is expected to join it.
- **A group's name is the headline reviewers see in Slack**, above the
  titles of its pull requests, which they see too. It groups work that is
  already named, so it doesn't repeat what the titles say. Keep it short
  (one to ten words) and only as specific as it needs to be to tell the
  work apart from the other open groups. Name the work in plain lowercase
  words, not a ticket number or a branch name.
- **Sharpen groups as the work grows.** A broad group can be right while
  it is the only group of its kind. When a new pull request would blur it,
  for example alerting work landing next to an "observability" group of
  logging and metrics changes that alerting doesn't use, propose to the
  user splitting it into narrower groups ("alerting" for the work that
  builds towards alerts, "observability" for the rest), with `labels
  add` for the pull requests that move, since `add` moves them. Ask
  before moving pull requests that are already in a group, which `add`
  does to any pull request in another group; adding ones that aren't in
  any needs no asking.
- When a new pull request continues work that has a group, add it to that
  group. When it starts a new effort, start a new group, and say so in
  your reply so the user can rename or merge it.
- Merged and closed pull requests stay in a group, showing how they ended,
  until the user clears them from the dashboard. Don't remove them
  yourself.
