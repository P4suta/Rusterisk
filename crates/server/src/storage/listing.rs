use super::{receive, StoragePort, StoredCommand, WorkerError};
use rusterisk_api::StoredRecording;
use rusterisk_storage::{RecordingListing, StorageError, Store};
use tokio::sync::{mpsc, oneshot};

type Page = Result<Vec<StoredRecording>, StorageError>;
pub(super) type Output = mpsc::Sender<Page>;

pub struct RecordingList {
    pages: mpsc::Receiver<Page>,
    port: StoragePort,
}

impl Drop for RecordingList {
    fn drop(&mut self) {
        self.pages.close();
        self.port.wake();
    }
}

impl RecordingList {
    pub async fn page(&mut self) -> Result<Vec<StoredRecording>, WorkerError> {
        let page = self.pages.recv().await.ok_or(WorkerError::Closed)??;
        self.port.wake();
        Ok(page)
    }
}

impl StoragePort {
    pub async fn recording_list(&self) -> Result<RecordingList, WorkerError> {
        let (output, pages) = mpsc::channel(1);
        let (reply, response) = oneshot::channel();
        self.send_stored(StoredCommand::List { output, reply })?;
        receive(response).await?;
        Ok(RecordingList {
            pages,
            port: self.clone(),
        })
    }

    pub async fn recordings(&self) -> Result<Vec<StoredRecording>, WorkerError> {
        let mut list = self.recording_list().await?;
        let mut result = Vec::new();
        loop {
            let page = list.page().await?;
            if page.is_empty() {
                return Ok(result);
            }
            result.extend(page);
        }
    }
}

pub(super) struct Listing {
    scan: RecordingListing,
    output: Output,
}

impl Listing {
    pub(super) fn open(store: &Store, output: Output) -> Result<Self, StorageError> {
        Ok(Self {
            scan: store.recording_listing()?,
            output,
        })
    }

    pub(super) fn ready(&self) -> bool {
        self.output.is_closed() || self.output.capacity() > 0
    }

    pub(super) fn advance(&mut self) -> bool {
        let permit = match self.output.try_reserve() {
            Ok(permit) => permit,
            Err(mpsc::error::TrySendError::Closed(())) => return false,
            Err(mpsc::error::TrySendError::Full(())) => return true,
        };
        let page = match self.scan.scan_batch() {
            Ok(false) => return true,
            Ok(true) => self.scan.next_page(),
            Err(error) => Err(error),
        };
        let more = page.as_ref().is_ok_and(|rows| !rows.is_empty());
        permit.send(page);
        more
    }
}
