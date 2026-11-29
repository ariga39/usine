# Usine Rust v2 usage (R1-2)

This guide covers the R1-2 slice: local Repository registration, Task admission,
and one isolated Implementer activation on a new Rust SQLite database. R1-2 does
not call GitHub, review code, deliver, merge, or migrate TypeScript data.

## Build

```sh
cargo build --release
./target/release/usine --help
```

The Rust package is a single binary crate. The TypeScript tree remains as
reference only and is not opened or migrated by this binary.

## State directory and database

Rust uses the fixed file `<state-dir>/usine-v2.sqlite3`:

| Selection | State directory |
|---|---|
| `--state-dir <path>` | The explicit directory. |
| `USINE_STATE_DIR` | The environment directory. |
| Default | `$XDG_STATE_HOME/usine`, or `$HOME/.local/state/usine`. |

The directory is created and canonicalized before any database, worktree, brief,
or implementer path is derived. A relative `--state-dir` therefore resolves once
and reaches Git and `hc` as an absolute path.

The TypeScript `usine.sqlite` beside the fixed file is never opened. There is no
option to select an arbitrary database file. The fixed leaf is rejected with
`database_leaf_symlink` if it is a symlink, including a dangling symlink.

One SQLite connection and an immediate transaction own initialization. A foreign
or WIP schema at the fixed leaf is rejected with `unrecognized_database`; a newer
schema is rejected with `database_version`. An owned v2 file is opened normally,
so SQLite resolves its own hot journal before the schema is verified. The
TypeScript file beside it is not opened, so its bytes and journal mode remain
untouched. The binary does not change journal mode.

An R1-1 database at the fixed leaf with schema version 1 upgrades in place to
version 2; its Repository and Task rows are preserved. Unrecognized or newer
schemas are rejected rather than migrated, and unpublished intermediate schemas
have no compatibility path.

Use a separate state directory for experiments:

```sh
export USINE_STATE_DIR="$PWD/.tmp/usine-v2-state"
```

## Register a Repository

```json
{
  "id": "usine",
  "path": "/absolute/path/to/usine",
  "owner": "ariga39",
  "name": "usine",
  "baseBranch": "main",
  "projectCheck": {
    "command": "cargo test --locked",
    "timeoutMs": 600000
  },
  "acceptanceChecks": [
    {
      "id": "help",
      "command": "cargo run -- --help",
      "timeoutMs": 120000
    }
  ]
}
```

`projectCheck` is optional at registration so an R1-1 Repository remains
readable, but `task activate` requires it. `acceptanceChecks` may only be present
when `projectCheck` is also present. Check commands are nonblank strings bounded
to 4096 bytes; each timeout is positive and at most 24 hours. Acceptance identifiers must be unique safe
identifiers. Registration identity and configured checks are immutable. An
R1-1 registration whose checks are both absent may set `projectCheck` and its
acceptance checks once; after that, changing or clearing them fails with
`repository_conflict`.

```sh
usine repository register repository.json
usine repository list
usine repository get usine
```

Registration canonicalizes `path`, requires an existing directory, and rejects
duplicate identifiers with different facts or a second identifier for the same
path. Registering identical facts again is idempotent.

## Admit a Task

```json
{
  "id": "task-1",
  "repositoryId": "usine",
  "baseSha": "0123456789abcdef0123456789abcdef01234567",
  "instructions": "Implement the requested change.",
  "acceptance": ["The project checks pass"],
  "nonGoals": ["No deployment"]
}
```

```sh
usine task submit task-1.json
usine task list
usine task get task-1
```

`task admit` is an alias for `task submit`. Admission validates the contract,
requires a registered Repository, and records the Task as `admitted`. The
contract is immutable: resubmitting the same bytes for the same Task returns
the existing Task, while different facts fail with `task_conflict`.

### Exact SHA

`baseSha` must be exactly 40 lowercase hexadecimal characters. Abbreviations,
uppercase hex, and non-hex values fail with `invalid_task_contract`. Candidate
and check facts use the same complete SHA shape; later slices add review and
delivery facts.

### One writer per Repository

Admission reserves the Repository writer lease in the same SQLite transaction
that inserts the Task. A second Task for the same Repository fails with
`repository_busy`. R1-2 keeps the lease after a checked Candidate; R1-3 owns
delivery and terminal release. Different Repositories can hold leases
concurrently. Concurrent processes serialize on an immediate transaction and a
unique lease row; this does not require changing the database journal mode.

## Activate an Implementer

The host selects one native Implementer CLI. There is no built-in default,
model, provider profile, or fallback. Supply a JSON document in
`USINE_IMPLEMENTER`:

```sh
export USINE_IMPLEMENTER='{
  "program": "/path/to/host-provisioned/launcher",
  "args": [
    "exec",
    "-p", "<host-profile>",
    "-m", "<host-model>",
    "--sandbox", "workspace-write",
    "--cd", "{worktree}",
    "{prompt}"
  ]
}'
```

The launcher is host-provisioned. It sets its own filtered `CODEX_HOME` with
provider and approval settings, and may add the Git common directory with
`--add-dir "$(git -C "$worktree" rev-parse --git-common-dir)"` so the native
runtime can commit. Keep `--sandbox workspace-write`.

`program` is resolved from `PATH` unless it contains a path separator; it is
canonicalized to an absolute path at selection time, so a relative host launcher
continues to work after `hc` changes working directory. Both `{worktree}` and
`{prompt}` must appear in `args`. A command that selects `danger-full-access` or
disables the sandbox is refused with `implementer_unavailable` before a terminal
starts. The profile and model remain host configuration and are not recorded by
Usine.

```sh
usine task activate task-1
usine task settle task-1 --timeout 3600
usine task cancel task-1
```

`task settle --timeout` limits only the wait for the Implementer to stop. Host
checks keep the separate `timeoutMs` values registered with the Repository.

`task activate` prepares an isolated detached worktree from the Task base SHA,
writes a read-only task brief under the state directory, passes its absolute path
in the prompt, and starts `hc run --bg --no-parent` with:

- a deterministic name bounded to 32 characters, derived from one hash of the
  canonical state directory, Repository, Task, and activation, with a short task
  prefix for recognition;
- labels `usine=implementer`, `usine-state`, `usine-task`, `usine-activation`,
  `usine-repository`, and `usine-repository-identity`; cleanup requires all of
  them to match before touching the terminal;
- only portable values such as `PATH`, user, shell, locale, and temporary
  directories, plus `GIT_CONFIG_NOSYSTEM=1`, `GIT_CONFIG_GLOBAL=/dev/null`, and
  `GIT_TERMINAL_PROMPT=0`;
- an isolated home and XDG roots under
  `<state-dir>/runtime/worker-home/<task>/<activation>`.

Host checks use a separate empty home under
`<state-dir>/runtime/check-home/<task>/<activation>`. Neither environment
inherits the host `HOME` or XDG configuration, so ordinary `gh` discovery through
those default paths sees no host account credentials. Checks receive only the
host rustup toolchain location: an explicit `RUSTUP_HOME`, otherwise an existing
`$HOME/.rustup`. The same toolchain path is provided to workers so cargo/rustc
shims resolve. Cargo configuration and credentials remain isolated in the check
home. Workers also receive a neutral credential-free commit identity
(`Usine Implementer <usine@localhost>`) instead of host/global Git settings.

The brief does not overwrite a project-owned file or change shared Git
configuration. The host-selected Implementer may read provider settings only
through what that program provisions itself, for example a wrapper that sets its
own provider home. Usine does not forward host provider or Forge configuration.
Forge tokens, SSH agents, Git askpass helpers, and Usine's own configuration are
not passed to the worker or to host checks. This isolation assumes the local
host account and the host-selected implementer are trusted; the native CLI
sandbox remains the worker sandbox, and no additional Usine sandbox is added.

`task settle` waits on `hc wait` as an observation only. It then removes its own
labeled terminal and requires a clean worktree. A clean `HEAD` equal to the base
SHA is rejected with `empty_candidate`; an uncommitted worktree fails with
`dirty_worktree`; a non-descendant fails with `candidate_not_descendant`. The
accepted commit is stored as the exact Candidate SHA and retained under the
task-owned ref `refs/usine/candidates/<full-candidate-sha>` before the worktree
is removed. If ref creation fails, the candidate worktree is preserved.

Checks run in a disposable detached checkout at that exact SHA, not in the
writer worktree. `projectCheck` runs first. `acceptanceChecks` run in registration
order only when the project check passes. Each command runs under the same
credential-free environment with its registered timeout; stdout and stderr are
read through a capped byte limit and stored bounded to 16,384 characters. After
each command, Usine verifies that `HEAD` and tracked files still match the frozen
Candidate; a later check never sees tracked changes from an earlier command. A
timed-out or normally exited check's process group is reclaimed before the next
check or removal of its disposable checkout. A passing project check and all acceptance checks move the Task to
`checked`. Any failing or timed-out check
leaves it at `candidate` and `task settle` exits with `checks_failed`.

A settle that loses the activation-state recheck returns without touching the
terminal or worktree. `hc` cleanup failure leaves the activation and worktree
recoverable; only the activation transition owner removes the worktree after
`hc` confirms the terminal stopped. Activation startup and cancel/cleanup share
a real per-task lock. The lock is held through worktree preparation, `hc`
startup, and terminal cleanup, but not while waiting for the Implementer. A running host check holds the same lock and
moves the activation to `checking`; `task activate` is refused while it runs. A `task cancel` started during host
checking waits for that check's existing timeout before cleanup; Usine adds no
separate in-process cancellation mechanism.
Activation transitions are also fenced by durable status. Cancel commits the
active activation as `cancelled` before cleanup; a concurrent or late activate
or settle cannot later mark it running, candidate, or checked and receives
`activation_state_changed`. Failed checks return the activation to `failed` and
the Task to `candidate`, so a later activation can retry.

`task cancel` stops and removes the current activation terminal and its
worktree. It refuses to touch a terminal unless all Usine activation labels
match. Starting the next activation also reclaims the previous terminal and
worktree.

## Machine-readable output

Pass `--json` before or after the subcommand:

```sh
usine --json repository get usine
usine task get task-1 --json
```

With `--json`, success writes one JSON object or array to stdout. After
argument parsing, `--json` command failures write
`{"error":{"code":"...","message":"..."}}` to stderr and exit non-zero; without
`--json`, failures use `error[code]: ...`. Argument parsing and usage errors are
reported by the argument parser in its standard text form with exit code 2, even
when `--json` is present; they are not JSON command results.

| Code | Meaning |
|---|---|
| `invalid_registration` | Registration JSON or Repository facts are invalid. |
| `invalid_task_contract` | Task contract JSON or its facts are invalid. |
| `invalid_json` | An internal JSON encode/decode operation failed. |
| `repository_not_found` | The Task names an unregistered Repository. |
| `repository_conflict` | The identifier exists with different registration facts. |
| `repository_path_conflict` | The canonical path belongs to another identifier. |
| `repository_busy` | Another Task holds the Repository writer lease. |
| `task_not_found` | The Task identifier is unknown. |
| `task_conflict` | The Task identifier exists with a different contract. |
| `database_leaf_symlink` | The fixed `usine-v2.sqlite3` leaf is a symlink. |
| `unrecognized_database` | The fixed leaf has a foreign or WIP schema. |
| `database_version` | The schema version is newer than this binary supports. |
| `state_directory_unavailable` | No state directory is available from `--state-dir`, `USINE_STATE_DIR`, `XDG_STATE_HOME`, or `HOME`. |
| `checks_not_configured` | The Repository has no `projectCheck`; activation cannot start. |
| `implementer_unavailable` | `USINE_IMPLEMENTER` is missing, invalid, unresolved, or lacks the native write sandbox. |
| `not_git_repository` | The registered path is not the root of a usable Git repository. |
| `git_error` | A Git command failed. |
| `hc_error` | An `hc` command failed. |
| `terminal_ownership_mismatch` | A named terminal does not carry this Task activation's Usine labels. |
| `activation_not_found` | The Task has no activation. |
| `activation_running` | The Task already has a preparing or running activation. |
| `activation_state_changed` | A concurrent transition superseded this activation command. |
| `no_running_activation` | `task settle` found no running activation. |
| `dirty_worktree` | The Implementer left uncommitted changes. |
| `empty_candidate` | The Implementer produced no commit beyond the base SHA. |
| `candidate_not_descendant` | The Implementer commit does not descend from the base SHA. |
| `checks_failed` | A host check failed or timed out. |
| `activation_timeout` | `task settle --timeout` expired; the terminal was reclaimed and the worktree preserved for cancel/reactivation. |
| `io_error` | A file or directory operation failed. |
| `database_error` | SQLite reported a failure. |
| `corrupt_state` | Persisted rows do not match the stored contract. |

## Verify the slice

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

The test suite covers registration and views, Task admission and views, exact
SHA rejection, same-Repository lease rejection, idempotent resubmission,
concurrent admission by multiple connections in one process, adjacent legacy
database isolation, schema rejection, R1-1 schema upgrade, v2 hot-journal
recovery, clean Candidate freeze, empty and dirty run rejection,
credential-free worker execution, exact-SHA checkouts, host check results,
cancellation, and terminal reclamation. CI runs the same commands on every pull
request.
