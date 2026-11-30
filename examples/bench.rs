use siltdb::{Database, Value};

use std::hint::black_box;
use std::time::Instant;

const ROWS: i64 = 50_000;
const GROUPS: i64 = 100;
const LOOKUPS: i64 = 20_000;

fn next(seed: &mut u64) -> u64 {
    *seed ^= *seed << 13;
    *seed ^= *seed >> 7;
    *seed ^= *seed << 17;
    *seed
}

fn main() {
    let path = ".siltdb-bench.db";
    let _ = std::fs::remove_file(path);
    let _ = std::fs::remove_file(format!("{path}.wal"));

    println!("siltdb write/read benchmark");
    println!(
        "build: {}",
        if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        }
    );
    println!();

    let mut db = Database::open(path).expect("open");
    db.execute(
        "CREATE TABLE bench (id INTEGER PRIMARY KEY, grp INTEGER NOT NULL, name TEXT, score REAL)",
    )
    .expect("create");
    db.execute("CREATE INDEX bench_grp ON bench (grp)")
        .expect("index");

    let mut insert = db
        .prepare("INSERT INTO bench VALUES (?, ?, ?, ?)")
        .expect("prepare insert");
    let start = Instant::now();
    db.execute("BEGIN").expect("begin");
    let mut seed = 0x1234_5678_9abc_def0u64;
    for id in 0..ROWS {
        let grp = Value::Integer((next(&mut seed) % GROUPS as u64) as i64);
        let name = Value::Text(format!("name-{id:06}"));
        let score = Value::Real((next(&mut seed) % 10000) as f64 / 100.0);
        insert
            .bind_all(&[Value::Integer(id), grp, name, score])
            .expect("bind");
        insert.execute(&mut db).expect("insert");
    }
    db.execute("COMMIT").expect("commit");
    let insert_secs = start.elapsed().as_secs_f64();
    println!(
        "insert        {ROWS:>7} rows in {:>8.3} s   {:>10.0} rows/s",
        insert_secs,
        ROWS as f64 / insert_secs
    );

    let start = Instant::now();
    db.execute("ANALYZE").expect("analyze");
    println!(
        "analyze       {:>7} rows in {:>8.3} s",
        ROWS,
        start.elapsed().as_secs_f64()
    );

    let mut lookup = db
        .prepare("SELECT name, score FROM bench WHERE id = ?")
        .expect("prepare lookup");
    let start = Instant::now();
    let mut checksum = 0i64;
    for _ in 0..LOOKUPS {
        let id = (next(&mut seed) % ROWS as u64) as i64;
        lookup.bind(0, Value::Integer(id)).expect("bind");
        let result = lookup.query(&mut db).expect("lookup");
        black_box(&result.rows);
        checksum += id;
    }
    let lookup_secs = start.elapsed().as_secs_f64();
    println!(
        "pk lookup     {LOOKUPS:>7} rows in {:>8.3} s   {:>10.0} lookups/s  (checksum {checksum})",
        lookup_secs,
        LOOKUPS as f64 / lookup_secs
    );

    let mut grouped = db
        .prepare("SELECT count(*), sum(score) FROM bench WHERE grp = ?")
        .expect("prepare group");
    let start = Instant::now();
    let mut total = 0i64;
    for _ in 0..5_000 {
        let grp = (next(&mut seed) % GROUPS as u64) as i64;
        grouped.bind(0, Value::Integer(grp)).expect("bind");
        let result = grouped.query(&mut db).expect("group");
        if let Some(v) = result.rows[0][0].as_i64() {
            total += v;
        }
    }
    let group_secs = start.elapsed().as_secs_f64();
    println!(
        "index lookup  {:>7} keys in {:>8.3} s   {:>10.0} lookups/s  (sum {total})",
        5_000,
        group_secs,
        5_000.0 / group_secs
    );

    let start = Instant::now();
    let result = db
        .execute("SELECT grp, count(*), avg(score) FROM bench GROUP BY grp ORDER BY grp")
        .expect("aggregate");
    let agg_secs = start.elapsed().as_secs_f64();
    println!(
        "full aggregate {:>6} groups in {:>8.3} s   {:>10.0} rows/s",
        result.rows.len(),
        agg_secs,
        ROWS as f64 / agg_secs
    );

    db.execute("CREATE TABLE dim (grp INTEGER PRIMARY KEY, label TEXT)")
        .expect("create dim");
    for g in 0..GROUPS {
        db.execute_params(
            "INSERT INTO dim VALUES (?, ?)",
            &[Value::Integer(g), Value::Text(format!("group-{g}"))],
        )
        .expect("insert dim");
    }
    let mut timed = |name: &str, sql: &str| {
        let start = Instant::now();
        let result = db.execute(sql).expect(name);
        println!(
            "{name:<24} {:>8.3} s   first row: {}",
            start.elapsed().as_secs_f64(),
            result.rows[0][0]
        );
    };
    timed(
        "join 50k x 100",
        "SELECT count(*) FROM bench JOIN dim ON bench.grp = dim.grp WHERE dim.label <> 'x'",
    );
    timed(
        "self join 50k x 50k",
        "SELECT count(*) FROM bench AS a JOIN bench AS b ON a.id = b.id WHERE a.score < b.id",
    );
    timed(
        "3-way join",
        "SELECT count(*) FROM bench AS a JOIN bench AS b ON a.id = b.id \
         JOIN dim ON b.grp = dim.grp WHERE dim.grp < 5",
    );
    timed(
        "uncorrelated IN",
        "SELECT count(*) FROM bench WHERE grp IN (SELECT grp FROM dim WHERE grp > 50)",
    );
    timed(
        "correlated EXISTS",
        "SELECT count(*) FROM bench AS b WHERE id < 5000 AND EXISTS \
         (SELECT 1 FROM dim WHERE dim.grp = b.grp AND dim.grp < 50)",
    );
    timed(
        "sort 50k",
        "SELECT score FROM bench ORDER BY score DESC, id",
    );

    let start = Instant::now();
    for id in 0..200i64 {
        db.execute_params(
            "INSERT INTO bench VALUES (?, 1, 'auto', 0.0)",
            &[Value::Integer(ROWS + id)],
        )
        .expect("autocommit insert");
    }
    println!(
        "autocommit    {:>7} rows in {:>8.3} s",
        200,
        start.elapsed().as_secs_f64()
    );

    let start = Instant::now();
    db.execute("BEGIN").expect("begin");
    let updated = db
        .execute("UPDATE bench SET score = score + 1.0 WHERE grp < 10")
        .expect("update");
    db.execute("COMMIT").expect("commit");
    println!(
        "update        {:>7} rows in {:>8.3} s",
        updated.affected,
        start.elapsed().as_secs_f64()
    );

    let start = Instant::now();
    let deleted = db
        .execute("DELETE FROM bench WHERE grp >= 90")
        .expect("delete");
    let vacuumed = db.vacuum().expect("vacuum");
    println!(
        "delete+vacuum {:>7} rows in {:>8.3} s  ({vacuumed} versions reclaimed)",
        deleted.affected,
        start.elapsed().as_secs_f64()
    );

    db.close().expect("close");
    let db_size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let wal_size = std::fs::metadata(format!("{path}.wal"))
        .map(|m| m.len())
        .unwrap_or(0);
    println!();
    println!(
        "file size     {:.1} MiB database + {:.1} MiB WAL",
        db_size as f64 / (1024.0 * 1024.0),
        wal_size as f64 / (1024.0 * 1024.0)
    );
    let _ = std::fs::remove_file(path);
    let _ = std::fs::remove_file(format!("{path}.wal"));
}
