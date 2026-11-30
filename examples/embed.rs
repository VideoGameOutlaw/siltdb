use siltdb::{Database, Value};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = ".siltdb-embed.db";
    let _ = std::fs::remove_file(path);
    let _ = std::fs::remove_file(format!("{path}.wal"));

    {
        let mut db = Database::open(path)?;
        db.execute(
            "CREATE TABLE events (id INTEGER PRIMARY KEY, kind TEXT NOT NULL, weight REAL)",
        )?;

        db.execute("BEGIN")?;
        let mut insert = db.prepare("INSERT INTO events VALUES (?, ?, ?)")?;
        for (i, (kind, weight)) in [("read", 1.5), ("write", 2.0), ("fsync", 4.25)]
            .into_iter()
            .enumerate()
        {
            insert.bind_all(&[
                Value::Integer(i as i64),
                Value::Text(kind.into()),
                Value::Real(weight),
            ])?;
            insert.execute(&mut db)?;
        }
        db.execute("COMMIT")?;

        db.execute("CREATE INDEX events_kind ON events (kind)")?;
        let mut by_kind = db.prepare("SELECT count(*), sum(weight) FROM events WHERE kind = ?")?;
        by_kind.bind(0, Value::Text("write".into()))?;
        let result = by_kind.query(&mut db)?;
        println!("{:?}", result.rows);

        let all = db.execute("SELECT kind, weight FROM events ORDER BY weight DESC")?;
        for row in all.rows {
            println!("{} {}", row[0], row[1]);
        }
        db.close()?;
    }
    let _ = std::fs::remove_file(path);
    let _ = std::fs::remove_file(format!("{path}.wal"));
    Ok(())
}
