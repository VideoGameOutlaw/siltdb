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

`Page::seal` writes the magic and a CRC-32 of the page with the checksum field read as
zero. Pages are sealed once, when a commit logs them, not on every change. Every page
read from disk is verified, and a heap page also has its slot bounds checked, so even a
page with a valid checksum and nonsense inside is an error rather than a panic.

Page 0 is the database header. Its body stores the format version, the page count, the
five catalog roots (tables, columns, indexes, constraints, statistics), and the last
commit timestamp. It is part of every commit, so its LSN is the newest in the file: a
database opened without its log continues from there. An existing file is initialised
only if it is empty or holds an interrupted copy of the initial header; anything else is
refused and left untouched.

Version 2 files index NULL keys. A version 1 file is upgraded when it is opened, by
rebuilding its indexes in one commit.

### Slotted heap page

Heap pages are linked both ways (`next`, `prev`) and contain a slot directory
that grows down from the end of the page. A slot is `(offset: u16, len: u16)`;
a zero length retires the slot. Records grow up from the page header. RIDs are
`(page_id, slot)` and stay stable when a page is compacted.

A heap record begins with `xmin: u64`, `xmax: u64`, flags, an overflow head
page, and the data length. Values up to 600 bytes are inline. Larger values are
written to a chain of overflow pages, at most 64 MiB in total; each overflow page stores the next page
id, a 16-bit chunk length, and up to 4064 bytes. The chain is bounded and
checked for cycles.

### B+tree nodes

Indexes are B+trees keyed by a vector of SQL values plus the row id. Appending
the row id makes every key unique, so several MVCC versions of the same logical
key can coexist in the index until vacuum removes the dead version. Leaf pages
are linked in key order for range scans. Interior nodes hold separator keys and
child page ids. Nodes are rebuilt when modified, which keeps the variable-length
entry logic simple.

Insertion splits a full node in half and promotes the middle key. Keys are limited to
990 bytes, so a node always holds at least four entries and both halves fit. Deletion
merges an underfull node with a sibling when the result fits, counting the separator that
comes down from the parent. Otherwise it borrows one entry, provided that the child, the
sibling, and the parent with its new separator all still fit; with variable-length keys
that is not a given, and then the thin node is left as it is. Lookups compare encoded keys
in place. The invariant checker used by the fuzz tests verifies key order, separator
bounds, child count, parent pointers, and the leaf chain.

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
record. Commit LSNs in a log are consecutive, and a commit is written only after the one
before it is synced. A valid record two or more LSNs past the first broken one therefore
proves damage rather than a torn tail, and the open fails. The WAL constructor truncates a torn tail before replay. This also
prevents a later transaction from reusing a commit timestamp that appeared in
an uncommitted tail.

Checkpoints flush committed pages, fsync the database file, create a new WAL containing a
checkpoint record, fsync it, rename it over the old file, and fsync the directory. Without
the last step a power failure could bring the old directory entry back and lose commits
that had been acknowledged into the new file. The WAL is compacted after recovery, on
clean close, and whenever it reaches 1 MiB. A checkpoint that follows a commit and fails
does not fail the commit.

If fsync of the log fails, or the log cannot be truncated after a failed append, or a
rename fails, the store refuses all further writes until it is reopened.

The engine is single-threaded. The WAL API can append many records before one
`sync`, and a single transaction already batches all its page records into one
fsync, but there is no cross-transaction group-commit queue.
`tests/wal_group.rs` exercises two independent commits covered by a single
fsync at the WAL/redo level.

### Crash model

The in-memory VFS tracks, separately for file contents, lengths, and directory entries,
what is live and what is durable. `tests/crash.rs` crashes before every write, fsync,
rename, and extension, under two policies: keep all unsynced changes except a torn final
write, and lose all of them. `tests/audit_storage.rs` adds a policy in which each unsynced
write independently survives, vanishes, or is torn at a sector, on a workload of index
splits, updates, vacuum, and checkpoints with an eight-frame pool. After each recovery the
table must equal the last acknowledged state or the one in flight, the index must agree
with the heap, and the tree must pass the invariant checker.

## Buffer pool

The pool holds a fixed number of frames and uses CLOCK eviction. A fetch pins
the frame and sets its reference bit. Eviction skips pinned frames, clears a
set reference bit, and only reuses a clean frame. Frames that are dirty but not
yet covered by a durable WAL commit are not evictable; the pool grows when every
frame is pinned or unflushable. Evicting a dirty frame seals and writes it.

The buffer pool snapshots a page on its first write inside a commit. If applying
a commit fails, those before-images restore the pages, frames of pages allocated
on the way are dropped, the page count is reset, and the WAL is truncated back to the start of the failed attempt.

## MVCC and isolation

Rows carry `xmin` and `xmax` commit timestamps. Commit timestamps are assigned
by a serialized commit path and are durable through the WAL. A snapshot stores
the current durable commit timestamp `S`. A stored version is visible when:

```
(xmin == 0 or xmin <= S) and (xmax == 0 or xmax > S)
```

Transactions buffer their writes in maps keyed by table and row. Scans and index scans
evaluate the snapshot and overlay those writes. Each statement keeps an undo list, so one
that fails inside a transaction leaves the buffer as it found it. `COMMIT` re-reads every
updated or deleted row and aborts with `SerializationFailure` if its `(xmin, xmax)`
changed: first-committer-wins snapshot isolation. It prevents dirty reads, lost updates,
and non-repeatable reads. Write skew is allowed, and `tests/isolation.rs` documents it.

Constraint work at commit is proportional to the rows touched. Each new unique key is
looked up in its index, ignoring dead versions and rows this transaction replaces. For
foreign keys, new child rows look for their parent, and removed parent keys look for
remaining children, in the latest committed state plus the transaction's own writes;
a few keys use an index, many use one scan. The effective referential action is
`RESTRICT`.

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
- chooses an index for equality on leading columns, with literals, parameters, or, in a
  correlated subquery, columns of the enclosing query; or for a range on the first column
  that keeps at most a quarter of the rows;
- estimates selectivity from `ANALYZE` histograms (minimum, maximum, null count,
  exact distinct count, and equi-depth cumulative buckets);
- estimates an equi-join as `left * right / distinct keys`, and enumerates left-deep join
  orders for up to eight inner inputs with a dynamic program over total cost; beyond that
  it joins connected inputs in source order;
- uses an index nested loop when the outer side is small or a quarter of the inner, merge
  join for equi-joins with more than 400 estimated rows on both sides, hash join for other
  equi-joins, and nested loop otherwise;
- handles `ORDER BY` columns that are not in the select list by appending hidden
  projection columns, sorting, and truncating them afterwards.

The executor materialises vectors of rows at each operator and evaluates
expressions in a separate module. Aggregates support `COUNT`, `SUM`, `AVG`,
`MIN`, `MAX`, and `DISTINCT` arguments. Sorting spills sorted runs to temporary
files through the same VFS when more than 4096 rows are sorted, then performs a
k-way merge. `EXPLAIN ANALYZE` reports per-operator row counts and elapsed time.

Nested SELECTs run through the same planner and executor with the rows of the enclosing
queries in scope. Plans are kept for the statement. While one runs, the executor records
the outermost enclosing level it reads; if it reads none, the result cannot depend on the
outer row and is reused, with a hash set for `IN`. CTE definitions are copied into the
subqueries of their statement so that they are in scope there. Parsing bounds nesting and
operator chains so that later recursion fits a 2 MiB stack.

## Known limits

See the Limitations section of the [README](../README.md).
