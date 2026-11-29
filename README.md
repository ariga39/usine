# Usine

Usine is a local software-delivery coordinator. It turns an authorized Task
into an isolated implementation, project checks, independent exact-SHA review,
and credential-scoped GitHub delivery. Durable facts, rather than agent prose or
process state, decide lifecycle and completion.

## Current implementation

The active implementation is the Rust v2 R1-3 slice: one `usine` binary backed
by its own SQLite database. It registers and views Repositories, admits and
views Tasks, validates full lowercase commit SHAs, and enforces one writer lease
per Repository. It prepares an isolated Implementer worktree and read-only task
brief, starts a host-selected native CLI through `hc` with only its native write
sandbox and an isolated credential-free home, freezes the Implementer's clean
descendant commit as the exact Candidate SHA, and runs host checks in a separate
exact-SHA checkout.

After local checks pass, R1-3 pushes the Candidate to its task branch with an
ordinary non-force push, reuses or creates the Task PR, and observes selected CI
checks and trusted native reviews at the exact head. APPROVED, CHANGES_REQUESTED,
and COMMENTED-only reviews follow the bounded repair, reviewed-PR, or authorized
expected-head merge paths. A minimal loopback HTTP surface exposes the same Task
operations. The TypeScript tree remains in the repository as reference for later
slices; the Rust binary never opens its `usine.sqlite` database.

## Quick start

With Rust 1.85 or newer:

```sh
cargo build --release
./target/release/usine --help
```

Follow [`docs/USAGE.md`](docs/USAGE.md) for state-directory selection, Repository
registration, Task admission, JSON output, and error codes.

Verification:

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

## Documentation map

- [`AGENTS.md`](AGENTS.md): bootstrap for an agent developing Usine itself.
- [`docs/USAGE.md`](docs/USAGE.md): current Rust CLI operation and guarantees.
- [`docs/DESIGN.md`](docs/DESIGN.md): current Rust v2 slice and the retained
  product design for later slices.
- [`docs/DECISIONS.md`](docs/DECISIONS.md): durable technical decisions and
  re-entry conditions.
- [`docs/DEVELOPMENT.md`](docs/DEVELOPMENT.md) and
  [`docs/AGENT_QUICKSTART.md`](docs/AGENT_QUICKSTART.md): TypeScript-era
  development and operation reference, not the R1-3 build path.

## License

[MIT](LICENSE).
