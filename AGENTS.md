# Usine repository guide

## Project

The [Rust design](docs/rust-v3-design.md) defines shared system behavior.
GitHub Issues authorize individual outcomes from the [development plan](docs/rust-v3-plan.md).
Repo skills under `.agents/skills/` provide working methods.

## Start work

Read the active Issue, its PR and unresolved review threads, then inspect the
branch, base SHA, status, and complete diff. Identify its owner, active falsifier, and next
observable outcome before editing. Repeat after compaction, handoff,
worktree/Issue changes, or user direction corrections. Repository and GitHub
facts override summaries and agent claims.

One outcome owns one Issue, isolated branch/worktree, and coherent PR. Use
[write-behavior-task](.agents/skills/write-behavior-task/SKILL.md) to frame work
by observable behavior, authority, evidence, and stopping condition—not by file,
function, or layer checklists. The outcome owner may revise every internal layer
needed for coherence unless a real permission, safety, or independent-ownership
boundary forbids it.

Publish the first checkable state as a small commit and draft PR; continue
visible checkpoint commits until the Issue gate passes. Green commands and a PR
are evidence, not completion.

## Ownership and roles

The primary orchestrator owns direction, task selection, repository-agent
policy, integration, review, delivery, and continuation. It launches every
delegated repository implementer and reviewer through Herdr: verify
`HERDR_ENV=1`, then use Herdr to start, prompt, inspect, and wait for the agent.
Do not substitute native/internal subagent APIs; if Herdr is unavailable, report
the development-environment blocker.

Every delegated implementation worker is a leaf writer. It begins the authorized
repository work directly and does not launch another implementer or reviewer
unless the primary explicitly delegates orchestration authority.

Repository product-code implementation uses a fresh worker in an isolated
writable workspace.

Continue through the authorized stopping condition; a plan, local commit, green
subset, status report, or tool-success message is not completion. Decide
reversible implementation details without asking. Stop only for missing product
intent or authority, unavailable required input, an irreversible external
choice, or verified acceptance.

Keep one writer per repository and separate delivery credentials from implementation work.
Never put secrets,
private keys, transcripts, usernames, hostnames, local absolute paths, or other
machine-specific/private data in committed or GitHub-facing surfaces.

## Avoiding over-engineering

- Match defenses to concrete risks in the active Issue.
- Reuse existing capabilities. Before adding a dependency, identify the code it
  replaces and weigh that saving against integration and upgrade costs.
- Add tables, states and recovery mechanisms only when the current behavior
  requires them.
- Keep single-caller modules with their owner. Extract a crate when a dependency
  or credential boundary requires one. Separate pure decisions from persistence
  where that makes each easier to change.

At design and PR review, ask which observable workflow improves or which
observed failure is fixed, and which old code, dependency, compatibility branch,
or fixture can now be removed. If two successive fixes at the same point keep
exposing new edge cases, revisit the underlying assumption before adding another
fix.

## Commands

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo build --release
```

Use [codebase-design](.agents/skills/codebase-design/SKILL.md) for boundaries and
ownership, [find-simplifications](.agents/skills/find-simplifications/SKILL.md)
for deletion or replacement, and [prose-standard](.agents/skills/prose-standard/SKILL.md)
for visible text.
