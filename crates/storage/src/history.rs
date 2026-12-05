use crate::{parse_outcome, validate_name, CallOutcome, CallRecord, StorageError, Store};
use rusqlite::OptionalExtension;
use rusterisk_api::history::{CallHistoryPage, MAX_CURSOR_BYTES, MAX_LIMIT};

#[derive(Clone, Debug)]
pub enum CallHistoryChange {
    Started {
        id: String,
        channel: String,
        generation: u64,
        timestamp: String,
    },
    Finished {
        id: String,
        outcome: CallOutcome,
        timestamp: String,
    },
}

impl CallHistoryChange {
    pub fn validate(&self) -> Result<(), StorageError> {
        let (id, timestamp) = match self {
            Self::Started {
                id,
                channel,
                timestamp,
                ..
            } => {
                validate_name(channel)?;
                (id, timestamp)
            }
            Self::Finished {
                id,
                outcome,
                timestamp,
            } => {
                if *outcome == CallOutcome::Active {
                    return Err(StorageError::InvalidState);
                }
                (id, timestamp)
            }
        };
        validate_name(id)?;
        if timestamp.len() > 64 {
            return Err(StorageError::Capacity);
        }
        Ok(())
    }
}

fn record(row: &rusqlite::Row<'_>) -> Result<CallRecord, StorageError> {
    let generation: String = row.get(2)?;
    let outcome: String = row.get(5)?;
    Ok(CallRecord {
        id: row.get(0)?,
        channel: row.get(1)?,
        generation: generation.parse().map_err(|_| StorageError::InvalidState)?,
        started_at: row.get(3)?,
        ended_at: row.get(4)?,
        outcome: parse_outcome(&outcome)?,
    })
}

impl Store {
    pub fn apply_history(&mut self, changes: &[CallHistoryChange]) -> Result<(), StorageError> {
        if changes.len() > 128 {
            return Err(StorageError::Capacity);
        }
        for change in changes {
            change.validate()?;
        }
        let transaction = self.connection.transaction()?;
        for change in changes {
            match change {
                CallHistoryChange::Started {
                    id,
                    channel,
                    generation,
                    timestamp,
                } => {
                    transaction
                        .prepare_cached("INSERT INTO calls (id,channel,generation,started_at,started_order,outcome) VALUES (?1,?2,?3,?4,?5,'active')")?
                        .execute((id, channel, generation.to_string(), timestamp, crate::schema::history_order(timestamp)))?;
                }
                CallHistoryChange::Finished {
                    id,
                    outcome,
                    timestamp,
                } => {
                    let updated = transaction
                        .prepare_cached("UPDATE calls SET outcome=?1, ended_at=?2 WHERE id=?3 AND outcome='active'")?
                        .execute((outcome.as_str(), timestamp, id))?;
                    if updated == 0 {
                        let value: String = transaction.query_row(
                            "SELECT outcome FROM calls WHERE id=?1",
                            [id],
                            |row| row.get(0),
                        )?;
                        if parse_outcome(&value)? != *outcome {
                            return Err(StorageError::InvalidState);
                        }
                    }
                }
            }
        }
        transaction.commit()?;
        Ok(())
    }

    pub fn history_page(
        &self,
        limit: u16,
        cursor: Option<&str>,
    ) -> Result<CallHistoryPage, StorageError> {
        if !(1..=MAX_LIMIT).contains(&limit) {
            return Err(StorageError::InvalidCursor);
        }
        let max: i64 = self.connection.query_row(
            "SELECT coalesce(max(sequence),0) FROM calls",
            [],
            |row| row.get(0),
        )?;
        let mut high = max;
        let following = if let Some(cursor) = cursor {
            let (snapshot, last) = cursor
                .split_once('.')
                .filter(|_| cursor.len() <= MAX_CURSOR_BYTES)
                .ok_or(StorageError::InvalidCursor)?;
            high = snapshot.parse().map_err(|_| StorageError::InvalidCursor)?;
            let sequence: i64 = last.parse().map_err(|_| StorageError::InvalidCursor)?;
            if !(1..=max).contains(&high) || !(1..=high).contains(&sequence) {
                return Err(StorageError::InvalidCursor);
            }
            Some(
                self.connection
                    .query_row(
                        "SELECT started_order,id FROM calls WHERE sequence=?1",
                        [sequence],
                        |row| Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, String>(1)?)),
                    )
                    .optional()?
                    .ok_or(StorageError::InvalidCursor)?,
            )
        } else {
            None
        };
        let select = "SELECT id,channel,generation,started_at,ended_at,outcome,sequence FROM calls WHERE sequence<=?1";
        let seek = if following.is_some() {
            " AND started_order<=?3 AND (started_order<?3 OR id>?4)"
        } else {
            ""
        };
        let mut statement = self.connection.prepare(&format!(
            "{select}{seek} ORDER BY started_order DESC,id LIMIT ?2"
        ))?;
        let take = u32::from(limit) + 1;
        let mut rows = match &following {
            Some((time, id)) => statement.query(rusqlite::params![high, take, time, id])?,
            None => statement.query((high, take))?,
        };
        let mut records = Vec::with_capacity(usize::from(limit));
        let mut last = 0i64;
        let mut next_cursor = None;
        while let Some(row) = rows.next()? {
            if records.len() == usize::from(limit) {
                next_cursor = Some(format!("{high}.{last}"));
                break;
            }
            records.push(record(row)?);
            last = row.get("sequence")?;
        }
        Ok(CallHistoryPage {
            records,
            next_cursor,
        })
    }

    pub fn call_records(&self, limit: u16) -> Result<Vec<CallRecord>, StorageError> {
        if !(1..=4096).contains(&limit) {
            return Err(StorageError::Capacity);
        }
        let mut statement = self.connection.prepare("SELECT id,channel,generation,started_at,ended_at,outcome FROM calls ORDER BY id LIMIT ?1")?;
        let mut rows = statement.query([i64::from(limit)])?;
        let mut records = Vec::new();
        while let Some(row) = rows.next()? {
            records.push(record(row)?);
        }
        Ok(records)
    }
}
