# SiltDB

SiltDB is a small relational database written from scratch in Rust, using only
the standard library.

> Built by DeepSeek V4 Pro and DeepSeek V4.1 Flash, then audited and extensively
> reworked by Claude Opus 5.5, which also directed the project. Published as an experiment.

![SiltDB architecture: SQL to planner to executor to MVCC and page storage, with the page and WAL layouts](docs/architecture.svg)

## What is here

- 4 KiB checksummed pages, a slotted heap with overflow chains, and a B+tree with
  variable-length keys, splits, merges, and range scans.
- A redo-only write-ahead log with one fsync per commit, checkpoints, and recovery
  that has been crashed at every write, fsync, rename, and file-extension point.
- MVCC snapshot isolation with first-committer-wins, statement-level rollback,
  indexes that respect snapshots, and vacuum.
- SQL: DDL with primary, unique, check, and foreign keys; `INSERT`/`UPDATE`/`DELETE`;
  inner, left, and cross joins; aggregates; correlated subqueries; `UNION`;
  non-recursive CTEs; `LIKE ... ESCAPE`; `EXPLAIN`, `EXPLAIN ANALYZE`, `ANALYZE`.
- A cost-based planner with histograms, dynamic-programming join order, index
  selection, and hash, index nested-loop, merge, and nested-loop joins.
- An exclusive file lock, so a second process is refused instead of corrupting data.
- A shell with `.dump`, `.import`, `.schema`, timing, and one-shot `-c`, and a library
  API with prepared statements and interleaved transactions.

There are no dependencies and no `unsafe` code.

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

**Reading.** The parser produces an AST. The planner pushes single-table predicates
into scans, uses `ANALYZE` histograms to estimate how many rows survive, picks an
index for equality prefixes and selective ranges, and enumerates left-deep join orders
with a dynamic program over sets of tables. Column names are then replaced by row
positions, which is also when a misspelled column becomes an error. The executor
materialises the rows of each operator. A subquery is planned once per statement; if an
execution reads nothing from the enclosing row, its result is kept for the rest of the
statement, otherwise an equality with an outer column can drive an index lookup.

**Writing.** A transaction buffers its changes in memory, per table and per row. Its
reads, through scans or indexes, see the versions visible to its snapshot with those
changes on top. `UPDATE` and `DELETE` compute every new row before buffering any, so a
statement never sees its own half-finished work, and a failed statement restores the
buffer to what it was.

**Committing.** `COMMIT` checks that every row it changed is still at the version it
read, looks up new unique keys in their indexes, and checks foreign keys for the rows
that were touched. It then applies the changes to cached pages, appends full images of
the modified pages and a commit record to the log, and fsyncs once. If applying fails,
the cached pages are restored and pages allocated on the way are discarded. If the fsync
itself fails, the database refuses further writes until it is reopened, because nobody
can know what reached the disk.

**Recovering.** Uncommitted pages never reach the database file, so there is nothing to
undo. Recovery drops the tail after the last complete commit record and replays page
images that are newer than what is on disk, which also repairs torn pages. A checkpoint
writes the pages, fsyncs them, and replaces the log by renaming a new one over it and
fsyncing the directory. The header page carries the last commit timestamp, so a cleanly
closed `.db` file is complete without its `.wal`.

**Versions.** A row carries the commit timestamps that created and removed it. Index keys
are the column values, NULLs included, followed by the row id, so several versions of a
row coexist in an index until vacuum removes the dead ones.

[`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) gives the page and log layouts, the commit
order, the visibility formula, and the planner rules.

## Tests

```sh
cargo fmt -- --check
cargo clippy --all-targets -- -D warnings
cargo test
```

The suite needs no network and no other tools. Two tests compare with `sqlite3` when it
is on `PATH` and say so when it is not.

| Suite | What it checks |
| --- | --- |
| `sqlite_fuzz` | random schemas, DML, and queries against `sqlite3`: up to five-way joins, outer joins, nested and correlated subqueries, grouping, set operations, CTEs, and reads over uncommitted changes. 4,800 queries by default |
| `differential` | 2,000 queries against an independent reference evaluator |
| `audit_storage` | crashes at every operation with writes reordered, dropped, or torn by sector, index checked against heap after each; lost renames; foreign files; locking; B+tree with keys from 1 to 900 bytes, and one three levels deep, against `BTreeMap`; byte flips, truncation, and resealed garbage; damaged logs |
| `audit_sql` | NULL logic, integer and REAL edges, coercion, `LIKE`, stable `UPDATE`/`DELETE`, nesting limits, 60,000 token-soup statements, dump and reload |
| `audit_txn` | statement rollback, index reads over own writes, old snapshots and vacuum, write conflicts, unique and foreign keys across transactions, 30 random interleavings against a snapshot model |
| `crash`, `wal_*` | a crash at every write point under two policies, checkpoints, bounded log size, page images |
| `btree_fuzz`, `isolation`, `features`, `engine`, `parser`, `corruption`, `storage_smoke` | structure, isolation anomalies, SQL features, round trips |

The longer fuzz runs use the same test:

```sh
SILTDB_FUZZ_SEEDS=200 SILTDB_FUZZ_START=5000 cargo test --release --test sqlite_fuzz
```

Runs of that size, with seeds 1000 to 1199 and 5000 to 5199, compared 48,000 queries with
SQLite 3 and found no difference. The same
generator found 195 differences in 1,200 queries when pointed at the previous version of
this code, in joins inside transactions, reversed range predicates, CTE scope, and
correlated subqueries over groups. The tests cover what their generators can express; see
the limitations for what they leave out.

## Benchmarks

`cargo run --release --example bench`, one run each on 2026-11-30, on an Intel Xeon E5-1680
v2 at 3.00 GHz (8 cores). The machine was busy with other builds, less so during the second
run, so compare the two columns by order of magnitude and expect better numbers on an idle
machine. "Before" is the previous version of this code with the same benchmark program.

| Operation | Work | Before | Now |
| --- | ---: | ---: | ---: |
| insert, one transaction, two indexes | 50,000 rows | 34.9 s | 2.75 s |
| insert, one transaction per row | 200 rows | 25.2 s | 2.38 s |
| point lookup by primary key | 20,000 lookups | 3.53 s | 1.25 s |
| indexed equality lookup, about 500 rows each | 5,000 lookups | 7.63 s | 4.31 s |
| full scan with `GROUP BY` | 50,000 rows, 100 groups | 0.127 s | 0.057 s |
| join | 50,000 x 100 rows | 0.231 s | 0.218 s |
| self join on the primary key | 50,000 x 50,000 rows | 5.90 s | 0.702 s |
| three-way join, one filtered input | 50,000, 50,000, 100 rows | 0.238 s | 0.242 s |
| `IN (SELECT ...)` | 50,000 rows | 7.24 s | 0.085 s |
| correlated `EXISTS` | 5,000 rows | 1.25 s | 0.039 s |
| sort | 50,000 rows | 3.75 s | 0.245 s |
| update through an index, in a transaction | 5,202 rows | 8.53 s | 0.388 s |
| delete and vacuum | 5,049 rows, 10,251 versions | 11.5 s | 0.718 s |

A single-row commit is dominated by one `F_FULLFSYNC`, about 12 ms here. The file was
12.0 MiB after the run.

## Limitations

- Dropped tables and replaced catalogs leave their pages behind. Space freed by vacuum is
  reused only until the database is closed. The file does not shrink.
- DDL commits immediately and is rejected while a transaction is open.
- One process at a time, one thread, no network protocol, no backup tool. The lock is
  advisory and is not reliable on some network filesystems.
- Each commit has its own fsync. There is no group commit across transactions.
- Constraints are checked at commit, so a duplicate key inside a transaction is reported
  by `COMMIT`, which leaves the transaction open.
- An index key may take at most 990 bytes and a row at most 64 MiB. A statement may nest
  about 45 parentheses or 20 subqueries, chain about 390 operators, and join 63 tables.
- Every operator materialises its result, and large sorts still hold their input in
  memory while they spill. The buffer pool grows past its size during a large commit.
- Predicates are not pushed below an outer join.
- Text and numbers compare by type, with no conversion: `id = '5'` is false for an
  INTEGER column, while storing `'5'` in it converts. SQLite differs here. A non-empty
  string counts as true.
- `SUM` and arithmetic that overflow 64 bits continue in REAL. `LIKE` is case-sensitive.
- Foreign keys are `RESTRICT` only and may reference columns that are not unique. No recursive CTEs, window functions, `ALTER TABLE`,
  `RIGHT JOIN`, `INTERSECT`, or `EXCEPT`.
- Snapshot isolation permits write skew.
- Corruption is found by checksums when a page is read; there is no background scrub. Damage
  inside the log is reported, but damage to its very last commit looks like a torn write
  and drops that commit.
- The shell has no line editor beyond `.history` and `!N`.

## License

MIT. See [`LICENSE`](LICENSE).
