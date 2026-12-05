use crate::{http, session, Error, RemoteOptions};
use serde::{Deserialize, Serialize};

#[derive(Deserialize, Serialize)]
struct Page {
    records: Vec<Record>,
    next_cursor: Option<String>,
}

#[derive(Deserialize, Serialize)]
struct Record {
    id: String,
    channel: String,
    generation: u64,
    started_at: String,
    ended_at: Option<String>,
    outcome: String,
}

pub fn history(
    options: &RemoteOptions,
    limit: u16,
    cursor: Option<&str>,
    json: bool,
) -> Result<String, Error> {
    let (runtime, remote) = session(options)?;
    let bytes =
        runtime.block_on(async { http::body(remote.get_page(limit, cursor).await?).await })?;
    let page: Page =
        serde_json::from_slice(&bytes).map_err(|_| Error::Response("Invalid call history page"))?;
    if json {
        return serde_json::to_string(&page)
            .map_err(|_| Error::Response("Invalid call history page"));
    }
    let mut lines = Vec::new();
    for row in page.records {
        lines.push(format!(
            "{}  {}  {}  generation {}  {}",
            row.started_at.escape_debug(),
            row.id.escape_debug(),
            row.channel.escape_debug(),
            row.generation,
            row.outcome.escape_debug()
        ));
    }
    if let Some(cursor) = page.next_cursor {
        lines.push(format!("Continue with --cursor {}", cursor.escape_debug()));
    }
    if lines.is_empty() {
        lines.push("No calls recorded.".into());
    }
    Ok(lines.join("\n"))
}
