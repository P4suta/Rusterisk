use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

pub const DEFAULT_LIMIT: u16 = 50;
pub const MAX_LIMIT: u16 = 256;
pub const MAX_CURSOR_BYTES: usize = 39;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum CallOutcome {
    Active,
    Completed,
    Interrupted,
}

impl CallOutcome {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Completed => "completed",
            Self::Interrupted => "interrupted",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CallRecord {
    pub id: String,
    pub channel: String,
    pub generation: u64,
    pub started_at: String,
    pub ended_at: Option<String>,
    pub outcome: CallOutcome,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CallHistoryPage {
    pub records: Vec<CallRecord>,
    pub next_cursor: Option<String>,
}
