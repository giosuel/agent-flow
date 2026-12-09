---
title: Pull requests
description: PRs in merge order, merged on GitHub, with the releases and the milestone tags beside them.
---

Agents open pull requests on GitHub as usual. AgentFlow picks them up from the project's
repository by itself: every three minutes it reads each active project's open PRs and the ones it
still thinks are open. Merges, closes and failing CI become news for the agent.

## One PR per step

A step is one PR, or one per theme in a big step, and each of its tasks is a commit in it, not a
PR of its own. The owner merges it once they've tried it, so a stack stays a step or two deep.
Give the step's tasks its branch (`branch` in `add_tasks`), and the PR links them by itself.

The agent's `where` (in `hello`) names each step's open PRs. It says so when a step's tasks are
in several, and when more than two ready PRs wait for the owner: then the agent tells the owner
what to try and merge before it stacks more.

## Merge order

The **Releases** tab lists a project's open PRs in merge order, worked out from their bases,
numbered from the top. A PR based on another PR is **stacked** and says which one goes first
("after #51"). Each line shows whether the PR is ready, or why not: CI running, CI failing or
conflicts (the agent is told about the last two). Drafts fold away below the list.

Whether a PR is ready is GitHub's draft flag alone: a draft isn't, anything else is. To hold one
back, the agent makes it a draft again (`gh pr ready --undo <n>`).

## Merging on GitHub

The list is read-only: the owner merges PRs on GitHub, from the top. Each line links to its PR,
and the tab to the repository's pull requests. The next sync sees the merge, and the agent hears
of it.

Beside the list, **Releases** shows the next release with its **Push tag** button, and below it
the earlier releases: the repository's tags that read as a version (`v1.3.0`, `0.4.1`,
`v0.4.0-m3`) or that a release in AgentFlow made. Tags that only mark a milestone (`m20`, `p11`)
are listed apart under **Milestone tags**, each with its milestone.

## Buttons for anything else

For something unusual, an agent can put its own button on a PR or a release with `add_button`: the
exact `git` or `gh` commands, at most 40 lines and 2,000 characters, because the owner reads all of
it. The page shows the exact command before the press, and the press carries a hash of what was
shown, so the command can't change between looking and pressing. Buttons can't be edited;
`withdraw_button` takes one back. Agents never merge or tag themselves, and there are no Merge
buttons: the owner merges on GitHub.

## Linking work

A PR whose branch doesn't say which tasks it carries out can say so with `update_pr`
(`implements: ["T-14"]`). The Dashboard lists PRs ready to merge under **Merge and release**; they
aren't counted in the badge.
