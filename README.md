# SiltDB

SiltDB is a small relational database written from scratch in Rust, using only
the standard library.

> Built by DeepSeek V4 Pro and DeepSeek V4.1 Flash, directed and reviewed by Claude Opus 5.5, published
> as an experiment.

![SiltDB architecture: SQL to planner to executor to MVCC and page storage, with the page and WAL layouts](docs/architecture.svg)

## What is here

- 4 KiB pages with CRC-32 checksums, a slotted heap, overflow chains, and a
  B+tree index with splits, merges, redistributions, and range scans.
- A CLOCK buffer pool with pinning and a WAL page-flush rule.
- A physical redo WAL with single-fsync commits, checkpoints, log rotation at
  1 MiB, and recovery that discards uncommitted tails and replays committed
  page images.
- MVCC snapshot isolation with first-committer-wins, read-your-writes overlays,
  and vacuum.
- A hand-written lexer and Pratt parser for the SQL subset in the specification:
  DDL, `INSERT`/`UPDATE`/`DELETE`, joins, aggregates, subqueries, `UNION`,
  non-recursive CTEs, `EXPLAIN`, `EXPLAIN ANALYZE`, and `ANALYZE`.
- A cost-based planner with predicate pushdown, `ANALYZE` histograms, left-deep
  dynamic-programming join ordering, index selection, hash joins, index nested
  loops, merge joins, and external merge sort with spill.
- A shell with `.tables`, `.schema`, `.dump`, `.import`, `.timer`, history, and
  one-shot `-c`, plus a library API with prepared statements and parameters.
- Tests that inject a crash at every write/fsync point, fuzz the B+tree against
  `BTreeMap`, compare random SQL against an independent reference evaluator and
  against `sqlite3` when it is installed, exercise snapshot-isolation anomalies,
  round-trip and fuzz the parser, and check that corrupt pages return errors.

There are no runtime dependencies and no `unsafe` code.

## Build and run

```sh
cargo build --release
cargo test
```

The test suite is self-contained. The differential test looks for `sqlite3` on
`PATH` and reports a match count if it is present; it still passes without it.

Run the shell:

```sh
cargo run --release -- example.db
```

```text
SiltDB 0.1.0 on example.db
Type .help for commands, .quit to exit.
siltdb> CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL);
siltdb> INSERT INTO users VALUES (1, 'Ada'), (2, 'Linus');
siltdb> SELECT * FROM users ORDER BY id;
+----+-------+
| id | name  |
+----+-------+
| 1  | Ada   |
| 2  | Linus |
+----+-------+
(2 rows)
```

One-shot commands:

```sh
target/release/siltdb example.db -c "SELECT count(*) FROM users;"
```

Shell commands: `.tables`, `.schema [TABLE]`, `.dump`, `.import FILE TABLE
[--header]`, `.timer on|off`, `.history`, `.vacuum`, `.checkpoint`, `.quit`, and
`!N` to repeat a history entry. SQL statements end with a semicolon.

Library use:

```rust
use siltdb::{Database, Value};

let mut db = Database::open("app.db")?;
db.execute("CREATE TABLE events (id INTEGER PRIMARY KEY, kind TEXT, weight REAL)")?;
db.execute("BEGIN")?;
let mut insert = db.prepare("INSERT INTO events VALUES (?, ?, ?)")?;
insert.bind_all(&[
    Value::Integer(1),
    Value::Text("write".into()),
    Value::Real(2.5),
])?;
insert.execute(&mut db)?;
db.execute("COMMIT")?;

let mut lookup = db.prepare("SELECT weight FROM events WHERE id = ?")?;
lookup.bind(0, Value::Integer(1))?;
for row in lookup.query(&mut db)?.rows {
    println!("{}", row[0]);
}
```

Open transactions can also be interleaved explicitly with
`begin_transaction`, `execute_in`, and `commit_transaction`; the isolation tests
use this API to run two snapshots at once.

## How it works

The parser produces an AST. The planner pushes single-table predicates into
scans, uses `ANALYZE` histograms to estimate selectivity, chooses an index when
a leading index column has an equality or lower bound, and enumerates left-deep
join orders with a dynamic program. The executor materialises rows at every
operator; joins use hash tables, index lookups, or sorted merge, and large sorts
spill sorted runs to temporary files.

Transactions buffer their logical writes. A snapshot records the current durable
commit timestamp. Reads see committed versions visible to that snapshot plus the
transaction's own changes. At `COMMIT`, the engine checks that every row it
updated or deleted is still at the version it read, then applies the changes and
logs full after-images to the WAL. One fsync makes all page records and the
commit record durable. Uncommitted pages are never written to the database file,
so recovery only needs redo: it truncates a torn tail and replays committed
images in LSN order. Checkpoints flush pages and record a durable point in the
WAL.

The heap stores rows in slotted pages and pushes large values into overflow
chains. Index keys are the indexed values plus the row id, which lets multiple
MVCC versions coexist in one index until vacuum removes the dead ones. The
catalog is itself stored in heap tables whose roots are in page 0.

[`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) gives the page and WAL layouts,
the exact commit order, the visibility formula, the planner rules, and the
known limitations.

## Tests

```sh
cargo fmt -- --check
cargo clippy --all-targets -- -D warnings
cargo test
```

The full suite includes:

- `tests/crash.rs`: a fault-injecting in-memory VFS and a crash at every write,
  fsync, and file-extension point, under two unsynced-write policies.
- `tests/btree_fuzz.rs`: randomized insert/delete against `BTreeMap` with a
  structural invariant checker.
- `tests/differential.rs`: 2,000 deterministic random queries compared with an
  independent materialising reference evaluator, plus 400 shared-dialect
  queries compared with `sqlite3` when it is on `PATH` (400/400 matched on the
  recorded run). The generated set covers qualified `ORDER BY`, self joins,
  three-way joins, `NOT IN` with NULLs, correlated scalar subqueries, negative
  integer division/modulo, `CASE`, `UNION`, `HAVING`, and `LIMIT`/`OFFSET`.
- `tests/isolation.rs`: dirty read, non-repeatable read, lost update, stable
  repeat reads, and a documented write-skew case that snapshot isolation allows.
- `tests/parser.rs`: parser round trips and a deterministic never-panic byte
  fuzz.
- `tests/corruption.rs`: targeted page/header corruption and random byte flips
  must produce errors, not panics.
- `tests/wal_checkpoint.rs`: WAL size stays bounded under autocommit inserts,
  clean open/close compacts it, and a checkpoint is crashed at every one of its
  write points with the data checked after recovery.
- `tests/wal_group.rs`: two independent commits made durable by one WAL fsync,
  then recovered from the WAL.

Test matrix from the release run (39 cases, all passing):

| Suite | Cases | Evidence |
| --- | ---: | --- |
| `btree_fuzz` | 2 | 4,000 randomized operations against `BTreeMap`; invariants after each batch |
| `corruption` | 3 | targeted page/header corruption and 20 random byte flips |
| `crash` | 2 | every write/fsync injection point under two crash policies |
| `differential` | 1 | 2,000 reference comparisons and 400 `sqlite3` comparisons |
| `engine` | 4 | CRUD, joins/subqueries/CTE, reopen, constraints |
| `features` | 11 | indexes, join methods, foreign keys, 3VL, hidden order columns, aggregate edges, prepared binding, qualified `ORDER BY`, numeric joins, spill, vacuum |
| `isolation` | 6 | dirty read, repeatable read, lost update, write skew, phantom inserts, concurrent unique conflict, FK against latest state |
| `parser` | 3 | round trips, error spans, 4,000 no-panic inputs |
| `storage_smoke` | 3 | CRC-32 known value, heap overflow, B+tree insert/delete |
| `wal_checkpoint` | 2 | bounded WAL, every checkpoint write point |
| `wal_group` | 1 | two commits, one fsync, recovery |
| `wal_images` | 1 | every committed page image verifies during recovery |

## Benchmarks

Measured with the release binary on 2026-11-29 on an Intel Xeon E5-1680 v2 at
3.00 GHz (8 cores). This is one run with no tuning or repetition; timings on a
busy machine vary, so treat the rates as indicative rather than a benchmark
suite. Run it with `cargo bench` or `cargo run --release --example bench`.
These are the numbers the recorded run printed.

| Operation | Work | Time | Rate |
| --- | ---: | ---: | ---: |
| insert | 50,000 rows | 18.043 s | 2,771 rows/s |
| point lookup (primary key) | 20,000 lookups | 1.411 s | 14,170 lookups/s |
| indexed equality lookup | 5,000 lookups | 4.465 s | 1,120 lookups/s |
| full scan + group by | 50,000 rows, 100 groups | 0.041 s | 1,212,150 rows/s |
| update | 5,002 rows | 4.519 s | 1,107 rows/s |
| delete + vacuum | 5,049 rows, 10,051 versions | 5.731 s | 881 rows/s |

The resulting database file was 11.8 MiB; the close checkpoint left the WAL
under 0.1 MiB. The insert phase includes the checkpoint triggered by the single
large commit, so it also pays for flushing the new pages. Dropped objects still
leave database pages behind because pages are not returned to a reusable free
pool across restarts.

## Limitations

- `DROP TABLE`/`DROP INDEX` and old catalog heaps leave pages
  behind; vacuum reclaims row versions but not whole pages.
- DDL commits immediately and is rejected while a transaction is open.
- One process, one thread, no network protocol, no backup tool.
- The engine commits one transaction per fsync. The WAL can append many records
  before one sync and a commit batches all of its page records, but there is no
  cross-transaction group-commit queue.
- Index keys must fit in a B+tree node. Large column values use heap overflow
  pages, but an index on a multi-kilobyte value can fail to insert.
- The executor materialises each operator. Sort spill helps with sorting, not
  with the size of intermediate join or aggregate results.
- Referential actions are `RESTRICT` only. Recursive CTEs, window functions,
  and `ALTER TABLE` are not implemented. CTE names are visible in the query
  that declares them, not inside independently planned nested subqueries.
- Snapshot isolation permits write skew. The engine does not claim
  serializability.
- `LIKE` supports `%` and `_`, is case-sensitive, and has no `ESCAPE` clause.
- The shell reads line input with the standard library; `.history` and `!N`
  provide history, but there is no arrow-key line editor.

## License

MIT. See [`LICENSE`](LICENSE).
