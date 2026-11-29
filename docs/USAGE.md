# Usine Rust v2 usage (R1-1)

This guide covers the R1-1 slice: local Repository registration and Task
admission on a new Rust SQLite database. R1-1 does not create worktrees, start
`hc`, call GitHub, review code, merge, or advance a Task beyond `admitted`.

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

The TypeScript `usine.sqlite` beside the fixed file is never opened. There is no
option to select an arbitrary database file. The fixed leaf is rejected with
`database_leaf_symlink` if it is a symlink, including a dangling symlink.

One SQLite connection and an immediate transaction own initialization. A foreign
or WIP schema at the fixed leaf is rejected with `unrecognized_database`; a newer
schema is rejected with `database_version`. An owned v2 file is opened normally,
so SQLite resolves its own hot journal before the schema is verified. The
TypeScript file beside it is not opened, so its bytes and journal mode remain
untouched. The binary does not change journal mode.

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
  "baseBranch": "main"
}
```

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
uppercase hex, and non-hex values fail with `invalid_task_contract`. Later
slices compare Candidate, check, review, and delivery facts to this complete
SHA.

### One writer per Repository

Admission reserves the Repository writer lease in the same SQLite transaction
that inserts the Task. A second Task for the same Repository fails with
`repository_busy` until a later slice provides a legal terminal transition.
Different Repositories can hold leases concurrently. Concurrent processes
serialize on an immediate transaction and a unique lease row; this does not
require changing the database journal mode.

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
database isolation, schema rejection, and v2 hot-journal recovery. CI runs the
same commands on every pull request.
