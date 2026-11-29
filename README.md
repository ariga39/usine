# Usine

Usine is a local software-delivery coordinator. It turns an authorized Task
into an isolated implementation, project checks, independent exact-SHA review,
and credential-scoped GitHub delivery. Durable facts, rather than agent prose or
process state, decide lifecycle and completion.

## Current implementation

The active implementation is the Rust v2 R1-1 slice: one `usine` binary backed
by its own SQLite database. It registers and views Repositories, admits and
views Tasks, validates full lowercase commit SHAs, and enforces one writer lease
per Repository.

R1-1 does not yet create worktrees, start `hc` Implementers, run project checks,
call GitHub, review, or merge. The TypeScript tree remains in the repository as
reference for later slices; the Rust binary never opens its `usine.sqlite`
database.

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
cargo clippy --all-targets -- -D warnings
cargo test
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
  development and operation reference, not the R1-1 build path.

## License

[MIT](LICENSE).
