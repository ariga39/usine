# Usine repository guide

## Project

Usine is a local coordinator and CLI that moves an authorized development Task
through isolated implementation, project checks, independent exact-SHA review,
and credential-scoped GitHub delivery. Durable facts—not agent prose, hooks, or
process state—decide lifecycle and completion.

The active implementation is the Rust v2 R1-3 slice in [`src/`](src/): one
`usine` binary with its own SQLite database. It registers and views
Repositories, admits and views Tasks, validates full lowercase commit SHAs,
holds one writer lease per Repository, runs one isolated Implementer
activation, and delivers a checked Candidate through a normal task branch and
pull request. An activation prepares a detached worktree and read-only
task brief, starts a host-selected native CLI through `hc`, observes only the
terminal state, freezes a clean descendant commit as the exact Candidate SHA,
runs host checks in a separate exact-SHA checkout, and reclaims the terminal.
Delivery observes trusted native reviews and selected CI checks at the exact PR
head, repairs from one actionable review, or merges only with frozen Task
authority and an expected head SHA. The TypeScript tree under `apps/` and
`packages/` is reference for later slices; the Rust binary never opens its
`usine.sqlite` database.

The design authorities are [DESIGN](docs/DESIGN.md) and
[DECISIONS](docs/DECISIONS.md). [USAGE](docs/USAGE.md) owns the current CLI
surface. [DEVELOPMENT](docs/DEVELOPMENT.md) and
[the agent quickstart](docs/AGENT_QUICKSTART.md) retain the TypeScript-era
protocol as reference and are not the R1-3 build path. GitHub Issues authorize
individual outcomes. Repo skills under `.agents/skills/` are on-demand methods,
never competing authority.

## Start work

Read the active Issue, its PR and unresolved review threads, then inspect the
branch, base SHA, status, and complete diff. Read the canonical sections
relevant to the behavior and identify its owner, active falsifier, and next
observable outcome before editing. Repeat after compaction, handoff,
worktree/Issue changes, or user direction corrections. Repository and GitHub
facts override summaries and agent claims.

One outcome owns one Issue, isolated branch/worktree, and coherent PR. Place
linked worktrees outside every existing package workspace so the parent
workspace cannot capture tool or dependency resolution. Use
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
writable workspace. Exact-SHA review uses a fresh context with a read-only
candidate and no implementer chat. These are repository-development isolation
rules, not Usine product runtime rules: product Coding Session remains defined by
the canonical design. Herdr lifecycle state and agent prose are evidence, never
completion authority.

Continue through the authorized stopping condition; a plan, local commit, green
subset, status report, or tool-success message is not completion. Decide
reversible implementation details without asking. Stop only for missing product
intent or authority, unavailable required input, an irreversible external
choice, or verified acceptance.

Keep one writer per repository, isolated workspaces, immutable candidate SHAs,
independent exact-SHA evidence, and credential separation. Never put secrets,
private keys, transcripts, usernames, hostnames, local absolute paths, or other
machine-specific/private data in committed or GitHub-facing surfaces.

## Avoiding over-engineering

- Match defenses to the local coordinator's threat model. Protect Forge
  credentials, the single-writer lease, exact-SHA evidence, independent host
  checks, and explicit merge authorization. Keep ordinary configuration reads
  and diagnostic archives simple. A debug log needs a recovery protocol only if
  a documented contract depends on recovering it.
- Reuse the system that owns each capability. For work using `herdr-core`, use
  its terminal lifecycle and operator view. For work using `compte-rendu`,
  consume its native GitHub review evidence. Keep task state and merge authority
  in Usine. Duplicating a sandbox, private CLI protocol, reviewer, or dashboard
  requires a concrete gap in the owning system.
- Follow the stack decisions in [DECISIONS](docs/DECISIONS.md). Reuse the
  schema, cancellation model, and error format at the boundary being changed.
  Before adding a dependency, identify the code it replaces and weigh that saving
  against the integration and upgrade cost.
- During v0.x, honor promised compatibility and preserve durable evidence. For an
  authorized format cutover, prefer a backed-up, verified offline conversion and
  a new migration baseline. Retire obsolete decoders and aliases once supported
  data has moved.
- Build new offline evaluations, benchmarks, telemetry exports, and third-party
  bridges as tools that consume the public CLI or HTTP interface. The existing
  PostHog observer and its SQLite acknowledgements remain governed by D-037 until
  an authorized cutover. Give each durable fact one authoritative representation
  so reporting can read it directly.
- Build only the tables and states the current slice calls. Do not reserve later
  Roles, gates, Campaign facts, or recovery machinery without a caller.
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

`.github/workflows/verify.yml` keeps the existing `Verify` check name and runs
`cargo fmt --check`, `cargo clippy --locked --all-targets -- -D warnings`, and
`cargo test --locked` on every pull request. `cargo build --release` is the local
binary build. The TypeScript tree is reference only; its pnpm/Vite+ checks are
not part of the default CI path.

Use [codebase-design](.agents/skills/codebase-design/SKILL.md) for boundaries and
ownership, [find-simplifications](.agents/skills/find-simplifications/SKILL.md)
for deletion or replacement, [prose-standard](.agents/skills/prose-standard/SKILL.md)
for visible text, and [review-change](.agents/skills/review-change/SKILL.md) in a
fresh context before acceptance.
