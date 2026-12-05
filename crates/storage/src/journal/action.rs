use crate::StorageError;
use rusterisk_api::RecordingIfExists;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Phase {
    Writing,
    Publishing,
    Cancelling,
}

#[derive(Clone, Copy)]
pub(super) enum Action {
    Capture(RecordingIfExists, Phase),
    Copy(Phase),
    Delete,
}

impl Action {
    pub(super) fn fields(self) -> (&'static str, &'static str) {
        let (operation, phase) = match self {
            Self::Capture(policy, phase) => (
                match policy {
                    RecordingIfExists::Fail => "create",
                    RecordingIfExists::Overwrite => "overwrite",
                    RecordingIfExists::Append => "append",
                },
                phase,
            ),
            Self::Copy(phase) => ("copy", phase),
            Self::Delete => return ("delete", "deleting"),
        };
        (
            operation,
            match phase {
                Phase::Writing => "writing",
                Phase::Publishing => "publishing",
                Phase::Cancelling => "cancelling",
            },
        )
    }

    pub(super) fn parse(operation: &str, phase: &str) -> Result<Self, StorageError> {
        if (operation, phase) == ("delete", "deleting") {
            return Ok(Self::Delete);
        }
        let phase = match phase {
            "writing" => Phase::Writing,
            "publishing" => Phase::Publishing,
            "cancelling" => Phase::Cancelling,
            _ => return Err(StorageError::InvalidState),
        };
        match operation {
            "create" => Ok(Self::Capture(RecordingIfExists::Fail, phase)),
            "overwrite" => Ok(Self::Capture(RecordingIfExists::Overwrite, phase)),
            "append" => Ok(Self::Capture(RecordingIfExists::Append, phase)),
            "copy" => Ok(Self::Copy(phase)),
            _ => Err(StorageError::InvalidState),
        }
    }
}
