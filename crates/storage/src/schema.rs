use crate::StorageError;
use rusqlite::{functions::FunctionFlags, Connection};
use rusqlite_migration::{Migrations, M};

const SQL: &[&str] = &[
    include_str!("migrations/create-call-and-recording-tables.sql"),
    include_str!("migrations/identify-channel-generations.sql"),
    include_str!("migrations/journal-recording-operations.sql"),
    concat!(
        include_str!("migrations/retain-tables-for-history-upgrade.sql"),
        include_str!("migrations/index-call-history-and-recording-publications.sql"),
        include_str!("migrations/restore-calls-and-outstanding-recordings.sql"),
    ),
];

const EMPTY_HISTORY: &str =
    include_str!("migrations/index-call-history-and-recording-publications.sql");

pub(super) fn history_order(value: &str) -> Vec<u8> {
    let Ok(timestamp) = value.parse::<jiff::Timestamp>() else {
        return Vec::new();
    };
    // Flipping the sign bit orders big-endian timestamps chronologically across the Unix epoch.
    let mut bytes = timestamp.as_nanosecond().to_be_bytes();
    const SIGN_BIT: u8 = 1 << (u8::BITS - 1);
    bytes[0] ^= SIGN_BIT;
    bytes.to_vec()
}

pub(super) fn open(path: &std::path::Path) -> Result<(Connection, bool), StorageError> {
    let mut connection = Connection::open(path)?;
    let version: i64 = connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if !(0..=SQL.len() as i64).contains(&version) {
        return Err(StorageError::UnknownSchema);
    }
    if version == 0
        && connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name NOT GLOB 'sqlite_*')",
            [],
            |row| row.get::<_, bool>(0),
        )?
    {
        return Err(StorageError::UnknownSchema);
    }
    connection.busy_timeout(std::time::Duration::from_secs(2))?;
    connection.pragma_update(None, "journal_mode", "WAL")?;
    connection.pragma_update(None, "synchronous", "FULL")?;
    if version == SQL.len() as i64 {
        return Ok((connection, false));
    }
    let mut steps: Vec<_> = SQL.iter().map(|sql| M::up(sql)).collect();
    if version == 0 {
        // Fresh databases need no historical tables to rebuild.
        let initial = [M::up(""), M::up(""), M::up(""), M::up(EMPTY_HISTORY)];
        steps[..initial.len()].clone_from_slice(&initial);
    } else {
        connection.create_scalar_function(
            "history_order",
            1,
            FunctionFlags::SQLITE_DETERMINISTIC,
            |args| Ok(history_order(args.get_raw(0).as_str()?)),
        )?;
    }
    Migrations::from_slice(&steps)
        .to_latest(&mut connection)
        .map_err(StorageError::Migration)?;
    Ok((connection, version == 0))
}

#[test]
fn released_migrations_keep_their_sql_and_position() {
    use sha2::{Digest, Sha256};
    let released = [
        "e653176480da9fb76abc19276c01173f538146273c84a9629148d0659878402e",
        "b01e7d8b010339a2a8e84e679901ef833271d6a1a824b6872b4ac2a635deab39",
        "0b1c42cdc84bb774510786c5aa2ea18454c852a4b489accb89f774f43f50c2d8",
        "c2b9fdde617c65fe06864f2e3208089b78dd678d4d67153a3e64d9e76fc3f444",
    ];
    assert!(SQL.len() >= released.len());
    for (sql, digest) in SQL.iter().zip(released) {
        assert_eq!(hex::encode(Sha256::digest(sql.as_bytes())), digest);
    }
}
