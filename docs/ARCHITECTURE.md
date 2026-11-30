# SiltDB architecture

SiltDB is a single-process relational database written in Rust with the standard
library only. This document describes the on-disk format, the write and recovery
protocol, the concurrency model, and the query pipeline. The hero diagram is
[`architecture.svg`](architecture.svg).

## Layers

```
SQL text
  |  lexer + Pratt parser (src/sql)
  v
AST
  |  planner: predicate pushdown, histograms, DP join order, index choice
  v
materialised plan (src/plan)
  |  executor: scans, joins, aggregation, sort spill, subqueries
  v
catalog + MVCC write set (src/engine)
  |  buffer pool, heap, B+tree, overflow chains (src/storage)
  v
pages (4 KiB, checksummed)
  |  WAL: physical redo records, checkpoints
  v
Vfs: OS files, or an in-memory filesystem with fault injection
```

Everything below the parser is pure Rust. There is no `unsafe` anywhere:
`src/lib.rs` and `src/main.rs` both contain `#![forbid(unsafe_code)]`. The buffer
pool returns `Rc<RefCell<Page>>` guards rather than raw pointers.

## Pages

Every page is exactly 4096 bytes.

| Offset | Size | Meaning |
| --- | --- | --- |
| 0 | 4 | magic `SLT1` |
| 4 | 4 | CRC-32 of the page with this field zeroed |
| 8 | 8 | LSN of the last WAL record that changed the page |
| 16 | 2 | page kind |
| 18 | 6 | reserved |
| 24 | 4072 | page-type body |

`Page::seal` writes the magic, zeroes the checksum field, computes CRC-32 over
all 4096 bytes, and stores the checksum. `Page::verify` recomputes it. Every
page read through the buffer pool is verified. A torn or edited page is an
error, not a silently accepted value.

Page 0 is the database header. Its body stores the format version, the page
count, and the five catalog roots (tables, columns, indexes, constraints,
statistics). It is updated through the same WAL path as other pages.

### Slotted heap page

Heap pages are linked both ways (`next`, `prev`) and contain a slot directory
that grows down from the end of the page. A slot is `(offset: u16, len: u16)`;
a zero length retires the slot. Records grow up from the page header. RIDs are
`(page_id, slot)` and stay stable when a page is compacted.

A heap record begins with `xmin: u64`, `xmax: u64`, flags, an overflow head
page, and the data length. Values up to 600 bytes are inline. Larger values are
written to a chain of overflow pages; each overflow page stores the next page
id, a 16-bit chunk length, and up to 4064 bytes. The chain is bounded and
checked for cycles.

### B+tree nodes

Indexes are B+trees keyed by a vector of SQL values plus the row id. Appending
the row id makes every key unique, so several MVCC versions of the same logical
key can coexist in the index until vacuum removes the dead version. Leaf pages
are linked in key order for range scans. Interior nodes hold separator keys and
child page ids. Nodes are rebuilt when modified, which keeps the variable-length
entry logic simple.

Insertion splits a full node in half and promotes the middle key. Deletion
borrows one entry from a sibling when the sibling can spare it, otherwise it
merges the two nodes, removes the separator from the parent, and recursively
repairs the parent. A secondary index stores row ids rather than row payloads,
so a large row value lives in the heap overflow chain instead of an index node;
the index key itself must still fit. The invariant checker used by the fuzz
test verifies key order, separator bounds, child count, parent pointers, and the
leaf chain.

The catalog is stored in ordinary heap tables. It is rewritten as new system
tables on each DDL or `ANALYZE`, then the five roots in page 0 are swapped
inside the same WAL commit.

## Write-ahead log

The WAL lives next to the database as `FILE.wal`. Each record is:

```
u32 length | u32 crc | u64 lsn | u64 commit_ts | u8 type | 7 reserved | payload
```

Record types are page image, commit, and checkpoint. The CRC covers the LSN,
commit timestamp, type, and payload. The LSN is a monotonically increasing
logical value; every page image and the commit record of one transaction share
the commit LSN.

### Commit protocol

1. A transaction accumulates logical writes in memory.
2. `COMMIT` validates row conflicts, uniqueness, check constraints, and foreign
   keys against the latest committed state plus its own buffered writes.
3. The physical changes are applied to buffer-pool pages. Modified pages are
   sealed with the transaction's commit LSN.
4. Full after-images of every modified page are appended to the WAL, followed
   by a commit record. Then the WAL file is fsynced once. One fsync therefore
   covers all page records of the transaction.
5. After the WAL fsync, the commit LSN becomes durable and the dirty pages may
   be evicted. A page whose LSN is newer than the durable LSN is never written
   to the database file.

This is a **no-steal, redo-only** design. Uncommitted changes never reach the
database file. Recovery does not need an undo pass: it discards any WAL suffix
after the last complete commit or checkpoint, then replays committed page
images in LSN order when the on-disk page is missing, torn, or older than the
record. The WAL constructor truncates a torn tail before replay. This also
prevents a later transaction from reusing a commit timestamp that appeared in
an uncommitted tail.

Checkpoints flush committed pages, fsync the database file, then create a
new WAL containing a checkpoint record and atomically rename it over the old
file. The WAL is compacted after recovery, on clean close, and whenever it
reaches 1 MiB. Because the database pages are fsynced before the rename, a
crash leaves either the old WAL or the compact checkpoint WAL; both recover.

The engine is single-threaded. The WAL API can append many records before one
`sync`, and a single transaction already batches all its page records into one
fsync, but there is no cross-transaction group-commit queue.
`tests/wal_group.rs` exercises two independent commits covered by a single
fsync at the WAL/redo level.

### Crash model

`tests/crash.rs` runs a workload and injects a crash before every write, fsync,
and file-extension operation. It repeats the whole run for every injection
point under two policies: keep all unsynced writes except a torn final write,
and discard all unsynced writes. After recovery it checks that every reported
commit is present and that no transaction is partially present. The in-memory
VFS implements unsynced writes, torn writes, and durable state explicitly; the
test touches every injection point in the workload. `tests/wal_checkpoint.rs`
does the same for an explicit checkpoint and checks that the committed rows
survive after every checkpoint write point.

## Buffer pool

The pool holds a fixed number of frames and uses CLOCK eviction. A fetch pins
the frame and sets its reference bit. Eviction skips pinned frames, clears a
set reference bit, and only reuses a clean frame. Frames that are dirty but not
yet covered by a durable WAL commit are not evictable; the pool grows when every
frame is pinned or unflushable. Evicting a dirty frame seals and writes it.

The buffer pool snapshots a page on its first write inside a commit. If applying
a commit fails, those before-images restore the pages and the allocated page
count, and the WAL is truncated back to the start of the failed attempt.

## MVCC and isolation

Rows carry `xmin` and `xmax` commit timestamps. Commit timestamps are assigned
by a serialized commit path and are durable through the WAL. A snapshot stores
the current durable commit timestamp `S`. A stored version is visible when:

```
(xmin == 0 or xmin <= S) and (xmax == 0 or xmax > S)
```

Transactions buffer their writes. Reads evaluate the latest committed state at
the transaction snapshot, then overlay the transaction's own inserts, updates,
and deletes. `COMMIT` re-reads every updated or deleted row and aborts with
`SerializationFailure` if its `(xmin, xmax)` changed. This is
first-committer-wins snapshot isolation. It prevents dirty reads, lost updates,
and non-repeatable reads. Write skew and predicate write skew are allowed, as
they are under plain snapshot isolation; `tests/isolation.rs` documents both
behaviour and the write-skew case.

Uniqueness is checked against the would-be final state of the table at commit.
Foreign keys are checked by scanning both sides and requiring every non-null
child key to have a parent; `ON DELETE`/`ON UPDATE` actions are not implemented,
so the effective behaviour is `RESTRICT`.

`VACUUM` removes versions with a non-zero `xmax` older than the oldest active
snapshot, deletes their exact composite index entries, frees overflow chains,
and compacts the heap page. It is available as `Database::vacuum` and `.vacuum`
in the shell. It is not a transactional SQL statement.

## SQL front end

The lexer produces tokens with byte spans. The parser is a hand-written Pratt
parser with precedence for `OR`, `AND`, `NOT`, comparisons, concatenation,
addition, multiplication, and unary operators. Errors carry the byte position
of the offending token. Expressions, statements, and canonical SQL text are
round-tripped in `tests/parser.rs`; a deterministic byte fuzz checks that the
parser never panics.

The planner:

- splits `WHERE` into conjuncts and pushes single-table predicates into scans;
- chooses an index when a leading index column has an equality, or a lower
  bound from `>`/`>=`;
- estimates selectivity from `ANALYZE` histograms (minimum, maximum, null count,
  exact distinct count, and equi-depth cumulative buckets);
- enumerates left-deep join orders for up to eight inner-join inputs with a
  dynamic program, then falls back to source order;
- selects hash join for equi-joins, index nested loop when the inner scan has a
  usable index, merge join for large inputs, and nested loop otherwise;
- handles `ORDER BY` columns that are not in the select list by appending hidden
  projection columns, sorting, and truncating them afterwards.

The executor materialises vectors of rows at each operator and evaluates
expressions in a separate module. Aggregates support `COUNT`, `SUM`, `AVG`,
`MIN`, `MAX`, and `DISTINCT` arguments. Sorting spills sorted runs to temporary
files through the same VFS when more than 4096 rows are sorted, then performs a
k-way merge. `EXPLAIN ANALYZE` reports per-operator row counts and elapsed time.

Subqueries are executed by the same planner and executor with an outer-scope
stack, so `IN`, `EXISTS`, and scalar subqueries can be correlated. CTEs are
non-recursive; a recursive reference is rejected.

## Known limits

- The database file grows with history; dropping a table or index
  does not reuse its pages. Vacuum reclaims row versions but not whole pages.
- DDL is autocommit and rejected while any transaction is open.
- Index keys must fit in one B+tree node. Large column values overflow through
  heap overflow pages, but an index on a multi-kilobyte value can exceed the
  node size and fail the insert.
- Everything runs in one process and one thread. There is no network protocol,
  no write-ahead group commit queue, and no backup tool.
- The executor materialises each operator, so a very large query can use a lot
  of memory before the sort spill threshold helps.
- `ON DELETE`/`ON UPDATE` referential actions, recursive CTEs, window functions,
  and `ALTER TABLE` are not implemented.
- The shell uses line input from the standard library. History is available via
  `.history` and `!N`; arrow-key editing is not implemented.
