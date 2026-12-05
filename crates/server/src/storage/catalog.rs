use rusterisk_storage::{CatalogReconciliation, StorageError, Store};
use std::time::Duration;
use tokio::{sync::mpsc, time::Instant};

const FIRST_RETRY: Duration = Duration::from_secs(1);
const MAX_RETRY: Duration = Duration::from_secs(60);

pub(super) struct CatalogWork {
    scan: Option<CatalogReconciliation>,
    retry_at: Option<Instant>,
    delay: Duration,
}

impl CatalogWork {
    pub(super) fn start(store: &Store) -> Self {
        let mut work = Self {
            scan: None,
            retry_at: None,
            delay: FIRST_RETRY,
        };
        match store.startup_reconciliation() {
            Ok(scan) => work.scan = scan,
            Err(error) => work.retry(error),
        }
        work
    }

    fn retry(&mut self, error: StorageError) {
        tracing::warn!(%error, retry_seconds = self.delay.as_secs(), "recording catalog scan will retry");
        self.scan = None;
        self.retry_at = Some(Instant::now() + self.delay);
        self.delay = (self.delay * 2).min(MAX_RETRY);
    }

    pub(super) fn wait(&self, wakes: &mut mpsc::Receiver<()>) -> bool {
        if self.scan.is_some() {
            return true;
        }
        match self.retry_at {
            Some(deadline) => tokio::runtime::Handle::current().block_on(async {
                !matches!(
                    tokio::time::timeout_at(deadline, wakes.recv()).await,
                    Ok(None)
                )
            }),
            None => wakes.blocking_recv().is_some(),
        }
    }

    pub(super) fn advance(&mut self, store: &mut Store) {
        if self
            .retry_at
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            self.retry_at = None;
            match store.reconcile_catalog() {
                Ok(scan) => self.scan = Some(scan),
                Err(error) => self.retry(error),
            }
        }
        if let Some(scan) = &mut self.scan {
            match scan.advance(store) {
                Ok(false) => {}
                Ok(true) => self.scan = None,
                Err(error) => self.retry(error),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::WorkerError;

    #[tokio::test(start_paused = true)]
    async fn a_transient_catalog_failure_retries_at_its_deadline_without_restarting(
    ) -> Result<(), WorkerError> {
        let directory = tempfile::tempdir()?;
        let original =
            rusterisk_storage::Recorder::create(directory.path(), "seed", 8000)?.finish()?;
        std::fs::copy(&original, original.with_file_name("recover.wav"))?;
        let mut store = Store::open(directory.path())?;
        let db = rusqlite::Connection::open(directory.path().join("calls.sqlite3"))
            .map_err(StorageError::from)?;
        db.execute_batch("CREATE TRIGGER defer_registration BEFORE INSERT ON recordings WHEN NEW.name='recover' BEGIN SELECT RAISE(FAIL, 'deferred'); END").map_err(StorageError::from)?;
        let mut work = CatalogWork::start(&store);
        while work.scan.is_some() {
            work.advance(&mut store);
        }
        assert_eq!(work.retry_at, Some(Instant::now() + FIRST_RETRY));
        db.execute_batch("DROP TRIGGER defer_registration")
            .map_err(StorageError::from)?;
        work.advance(&mut store);
        assert!(work.scan.is_none());
        tokio::time::advance(FIRST_RETRY).await;
        work.advance(&mut store);
        while work.scan.is_some() {
            work.advance(&mut store);
        }
        assert!(work.retry_at.is_none());
        let count: u32 = db
            .query_row(
                "SELECT count(*) FROM recordings WHERE name='recover'",
                [],
                |row| row.get(0),
            )
            .map_err(StorageError::from)?;
        assert_eq!(count, 1);
        Ok(())
    }
}
