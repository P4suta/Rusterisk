use super::{credentials, error, id, response};
use crate::{
    ControlError, Controller, StoredRecordingOperation as Operation, StoredRecordingResponse,
};
use axum::{
    body::Body,
    extract::{Path, RawQuery, State},
    http::{header, HeaderMap},
    response::{IntoResponse, Response},
    routing::get,
    Router,
};
use rusterisk_api::{history::DEFAULT_LIMIT, ManagementOperation};
use serde::Deserialize;
use std::collections::BTreeMap;

pub(super) fn router(controller: Controller) -> Router {
    Router::new()
        .route(
            ManagementOperation::CallHistory.metadata().path,
            get(history),
        )
        .route(
            ManagementOperation::ArchiveRecording.metadata().path,
            get(archive).delete(release),
        )
        .with_state(controller)
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Query {
    limit: Option<u16>,
    cursor: Option<String>,
}

async fn history(
    State(controller): State<Controller>,
    headers: HeaderMap,
    RawQuery(raw): RawQuery,
) -> Response {
    const MAX_HISTORY_QUERY_BYTES: usize = 256;
    let query = raw.as_deref().unwrap_or("");
    let operation = if query.len() > MAX_HISTORY_QUERY_BYTES {
        Err(ControlError::Invalid("Invalid call history query"))
    } else {
        serde_urlencoded::from_str::<Query>(query)
            .map(|query| Operation::History {
                limit: query.limit.unwrap_or(DEFAULT_LIMIT),
                cursor: query.cursor,
            })
            .map_err(|_| ControlError::Invalid("Invalid call history query"))
    };
    run(controller, headers, operation).await
}

async fn archive(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Response {
    run(controller, headers, id(&name).map(Operation::Archive)).await
}

async fn release(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Response {
    const PUBLICATION_HEX_DIGITS: usize = 32;
    let generation = headers.get(header::IF_MATCH).map(|tag| {
        tag.to_str()
            .ok()
            .and_then(|s| s.strip_prefix('"'))
            .and_then(|s| s.strip_suffix('"'))
            .filter(|s| {
                s.len() == PUBLICATION_HEX_DIGITS && s.bytes().all(|b| b.is_ascii_hexdigit())
            })
            .unwrap_or("")
            .to_owned()
    });
    run(
        controller,
        headers,
        id(&name).map(|name| Operation::Release { name, generation }),
    )
    .await
}

async fn run(
    controller: Controller,
    headers: HeaderMap,
    operation: Result<Operation, ControlError>,
) -> Response {
    let result = async {
        let auth = credentials(&headers, &BTreeMap::new())?;
        let origin = headers
            .get(header::ORIGIN)
            .map(|value| value.to_str().map(str::to_owned))
            .transpose()
            .map_err(|_| ControlError::Forbidden)?;
        reply(
            controller
                .stored_recording(auth, origin, operation?)
                .await?,
        )
        .await
    }
    .await;
    result.unwrap_or_else(error)
}

pub(super) async fn reply(value: StoredRecordingResponse) -> Result<Response, ControlError> {
    let mut reply = match value {
        StoredRecordingResponse::Json(outcome) => response(outcome),
        StoredRecordingResponse::File(file) => {
            let mut builder = Response::builder()
                .header(header::CONTENT_TYPE, "audio/wav")
                .header(header::CONTENT_LENGTH, file.length());
            if let Some(token) = file.generation() {
                builder = builder.header(header::ETAG, format!("\"{token}\""));
            }
            builder
                .body(Body::from_stream(file.into_stream()))
                .map_err(|e| ControlError::Encoding(e.to_string()))
        }
        StoredRecordingResponse::List(mut list) => {
            let first = list
                .page()
                .await
                .map_err(crate::runner::stored_recording_error)?;
            let stream = futures_util::stream::try_unfold(
                (Some(list), Some(first)),
                |(list, first)| async move {
                    let Some(mut list) = list else {
                        return Ok(None);
                    };
                    let opening = first.is_some();
                    let page = match first {
                        Some(page) => page,
                        None => list
                            .page()
                            .await
                            .map_err(crate::runner::stored_recording_error)?,
                    };
                    if page.is_empty() {
                        let end = if opening {
                            b"[]".as_slice()
                        } else {
                            b"]".as_slice()
                        };
                        return Ok(Some((end.to_vec(), (None, None))));
                    }
                    let mut bytes = serde_json::to_vec(&page)?;
                    bytes.pop();
                    if !opening {
                        bytes[0] = b',';
                    }
                    Ok::<_, ControlError>(Some((bytes, (Some(list), None))))
                },
            );
            Ok((
                [(header::CONTENT_TYPE, "application/json")],
                Body::from_stream(stream),
            )
                .into_response())
        }
    }?;
    reply.headers_mut().insert(
        header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    Ok(reply)
}
