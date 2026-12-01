# Usine Rust v3 engineering best practices

Companion to [rust-v3-plan.md](./rust-v3-plan.md). Grounded in observed failures from previous rewrites (`#512`, `#532`, `#533`, `#537`, `#542`, `#544`) so implementations reuse mature crates and keep isolation at the microVM boundary.

---

## 1. Reuse mature crates; do not hand-roll infrastructure

Caution about unnecessary dependencies is **not** a mandate to rebuild protocols and concurrency primitives with `std`. Use one cohesive, mainstream Rust stack across the codebase:

| Need | Default choice | Replaces (do not hand-roll) |
| --- | --- | --- |
| Async runtime, timers, subprocesses, cancellation | Multi-thread `tokio` (`#[tokio::main]`, never `current_thread`) + `tokio-util` (`CancellationToken`, `TaskTracker`) | `std::thread::sleep` loops, manual `try_wait` polling, blocking sync subprocesses starving a single-threaded runtime |
| Local IPC / HTTP API (over Unix domain socket) | `axum` (with `tokio::net::UnixListener`) | Raw `TcpListener` / `BufReader` HTTP/1.1 string parsing and response formatting |
| GitHub REST client & URL handling | `reqwest` (with `rustls`) + `url` | Manual URL percent-encoding, custom URL host/path parsers, naive `len < 100` pagination (parse standard `Link` header instead) |
| SQLite persistence | `rusqlite` (bundled) or `sqlx` (`FromRow`) | Over-normalized schemas with brittle `CHECK (status IN ...)` table-rebuild migrations and 1,000+ lines of row-mapping boilerplate |
| CLI & structured errors/serialization | `clap` (derive), `serde` / `serde_json`, `thiserror` | Manual argv parsing and ad-hoc stringly errors |
| Deterministic short hashes / IDs | `sha2` or `blake3` | Hand-written FNV-1a bit-twiddling loops |
| In-process HTTP test stubs | `axum` (ephemeral local test router) or `wiremock` | External Python `http.server` fixtures |
| Execution isolation & cleanup | `microsandbox` (`msb` CLI) | Host-side sandbox wrappers, `hc` PTY state heuristics, `setpgid` orphan tracking |

### Heavy dependencies to avoid (unless concrete scale proves otherwise)

- **No `git2` / `libgit2` / `gix`:** Shell out to the system `git` binary asynchronously (`tokio::process::Command`). It is smaller, faster to compile, and matches host Git semantics without auth/worktree quirks.
- **No `octocrab`:** Usine calls only 5–6 GitHub REST endpoints. A thin typed `reqwest` wrapper is faster to compile, simpler to test, and easier to inspect.
- **No heavy ORMs (`diesel`, `sea-orm`):** With a few focused tables and JSON columns for nested config/results, direct SQL in explicit transactions is simpler and clearer.

---

## 2. Put isolation in the microVM, not in host-side defense spaghetti

- **MicroVM boundary owns execution safety:** Run implementer work (OpenCode v2), conflict resolution, and candidate checks inside separate fresh ephemeral `microsandbox` microVMs (`implement VM → import & freeze commit → destroy implement VM → verify VM → destroy verify VM`). A clean synchronization that the host can merge without conflicts runs only the verifier. Give the implementer VM and verifier VM **separate exchange directories** so the implementer cannot tamper with inputs read by the verifier.
- **Avoid host-level security theater:** Do not add host `env_clear()`, fake isolated `HOME` directories, host `.git/config` credential scanners, URL secret redactors, `SIGKILL` PID-table forensics, or SQLite symlink/hardlink checks.
- **Keep host delivery credentials strictly on the host:** Hold the GitHub delivery token in memory inside `usine daemon` exclusively for GitHub REST API calls, host `git push`, and a base-branch fetch whose origin is the authorized GitHub delivery destination (never in command-line `argv`, `.git/config`, any guest VM, or a local/unrelated origin).
- **Ephemeral per attempt, never reused across PR rounds:** Destroy VMs immediately after each phase/attempt. Solve build speed with base images and caches/snapshots, never by keeping VMs alive while waiting on CI or reviews.

---

## 3. Correctness invariants proven necessary in practice

- **Single owner per state directory:** `usine daemon` holds `<state-dir>/usine.lock`, creates missing state directories with `0700`, binds `<state-dir>/usine.sock` with `0600`, and sets `0600` on `usine-v3.sqlite` (preserving operator ownership of existing directories).
- **Never block the async runtime:** Use multi-thread `#[tokio::main]`, run `git`/`msb` via `tokio::process::Command`, and keep SQLite critical sections short and transactional (`BEGIN IMMEDIATE` / `transaction()`).
- **Never touch shared Git refs:** Import guest bundles directly into a unique private ref (never writing `FETCH_HEAD`) and namespace pinned candidate refs by state directory (`refs/usine/<state-hash>/activations/<id>`) so multiple state directories sharing a repository never overwrite each other's candidates.
- **Repository ownership lives in SQLite:** Keep delivery and cleanup ownership in the state database, not in target repositories. A target repository may hold namespaced refs and an ordinary process-lifetime lock file; neither records cross-daemon ownership after exit.
- **Keep SQLite schema additive and clean:** Persist durable facts for `Task`, `Job`, `Review`, `Decision`, and (in R2) `Campaign`. Enforce state machines with Rust enums rather than brittle SQLite `CHECK (status IN ...)` clauses that force table rebuilds on every new state. Wrap multi-table state transitions in single transactions.
- **Exact VM ownership on restart:** Persist the exact `vm_name` on each `CodeJob` (scoped with `<state-hash>`, `<job-id>`, and role) before launch. On restart, remove only the exact `vm_name` entries recorded on interrupted jobs—never wildcard-sweep VMs from other state directories. Retry a local cleanup block with `usine repository cleanup <repository-id>`; clear it only after every recorded VM is confirmed absent. A retired state directory leaves no cross-state marker.
- **Separate pure level-triggered reconciliation from I/O:** Keep `reconcile(snapshot)` (deciding the next `Job` or terminal state from current durable facts) as pure, I/O-free Rust functions over owned domain data (`enum` outcomes). Never bury routing/gate logic inside imperative network/VM loops.
- **No unchecked panics in production:** Keep `#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]` in library and binary targets.
