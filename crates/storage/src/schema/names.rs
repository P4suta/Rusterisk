use crate::StorageError;
use rusqlite::Connection;
use std::path::Path;

pub(super) fn case_sensitive(directory: &Path) -> Result<bool, StorageError> {
    if !std::fs::symlink_metadata(directory)?.is_dir() {
        return Err(StorageError::InvalidName);
    }
    let probe = tempfile::Builder::new()
        .prefix(".rusterisk-")
        .suffix(".case")
        .tempfile_in(directory)?;
    let case_sensitive = !probe.path().with_extension("CASE").try_exists()?;
    probe.close()?;
    Ok(case_sensitive)
}

fn previous(connection: &Connection) -> Result<bool, StorageError> {
    Ok(connection.query_row(
        "SELECT case_sensitive FROM recording_name_comparison WHERE singleton=1",
        [],
        |row| row.get(0),
    )?)
}

pub(super) fn matches(connection: &Connection, directory: &Path) -> Result<bool, StorageError> {
    Ok(directory.try_exists()? && previous(connection)? == case_sensitive(directory)?)
}

pub(super) fn match_existing(
    connection: &mut Connection,
    case_sensitive: bool,
) -> Result<(), StorageError> {
    if previous(connection)? != case_sensitive {
        let transaction = connection.transaction()?;
        transaction.execute_batch(&change_sql(case_sensitive, false))?;
        transaction.commit()?;
    }
    Ok(())
}

pub(super) fn change_sql(case_sensitive: bool, empty: bool) -> String {
    let (prepare, restore) = if empty {
        (
            "DROP TABLE recordings; DROP TABLE recording_operations;",
            "",
        )
    } else {
        ("ALTER TABLE recordings RENAME TO prior_recordings; ALTER TABLE recording_operations RENAME TO prior_operations;", include_str!("match-recording-names.sql"))
    };
    let tables = include_str!("recording-name-tables.sql");
    let collation = if case_sensitive { "BINARY" } else { "NOCASE" };
    format!("{prepare}\n{tables}\n{restore}\nUPDATE recording_name_comparison SET case_sensitive={case_sensitive} WHERE singleton=1;").replace("RECORDING_COLLATION", collation)
}
