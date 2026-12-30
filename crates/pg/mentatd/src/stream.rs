//! Query results as Server-Sent Events, in batches.
//!
//! `POST /stream/query` takes the same body as the other endpoints, for the
//! query operations (`:q`, `:as-of`, `:since`, `:history`). It sends one
//! `columns` event, a `batch` event for every 1000 rows, and a `done` event;
//! or an `error` event. Event data is EDN.
//!
//! PostgreSQL computes the whole result before the first batch goes out, so
//! this saves memory in the client, not in the server.

use crate::metrics;
use crate::ops::{self, OpError};
use crate::protocol::{
    parser::{parse_operation, ParseError},
    serializer::serialize_response,
    Format, Operation, Query, Response, ResponseValue,
};
use crate::server::AppState;
use axum::{
    body::Bytes,
    extract::State,
    http::{header, HeaderMap},
    response::sse::{Event, KeepAlive, Sse},
};
use std::convert::Infallible;
use std::time::Instant;

const BATCH_SIZE: usize = 1000;

pub async fn handle_stream_query(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Sse<impl tokio_stream::Stream<Item = Result<Event, Infallible>>> {
    metrics::STREAM_QUERY_COUNT.inc();
    metrics::REQUEST_COUNT.inc();
    let format = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map_or(Format::Edn, Format::of_content_type);

    let stream = async_stream::stream! {
        let start = Instant::now();
        let result = match read_query(format, &body) {
            Ok(query) => ops::run_query(&query, &state).await,
            Err(e) => Err(e.into()),
        };
        let result = match result {
            Ok(result) => result,
            Err(e) => {
                metrics::ERROR_COUNT.inc();
                yield Ok(Event::default().event("error").data(error_edn(e)));
                return;
            }
        };
        let columns = result.columns.into_iter().map(ResponseValue::String).collect();
        yield Ok(event("columns", ResponseValue::Vector(columns)));

        // A scalar or a single tuple is one batch.
        let rows = match result.result {
            ResponseValue::Vector(rows) => rows,
            ResponseValue::Nil => Vec::new(),
            scalar => vec![scalar],
        };
        let total = rows.len();
        for batch in rows.chunks(BATCH_SIZE) {
            metrics::STREAM_ROWS_SENT.inc_by(batch.len() as u64);
            yield Ok(event("batch", ResponseValue::Vector(batch.to_vec())));
        }
        metrics::STREAM_DURATION.observe(start.elapsed().as_secs_f64());
        let keyword = |k: &str| ResponseValue::Keyword(k.to_string());
        let count = |n: usize| ResponseValue::Integer(n as i64);
        yield Ok(event("done", ResponseValue::Map(vec![
            (keyword("total-rows"), count(total)),
            (keyword("batches"), count(total.div_ceil(BATCH_SIZE))),
        ])));
    };
    Sse::new(stream).keep_alive(KeepAlive::default())
}

fn read_query(format: Format, body: &[u8]) -> Result<Query, ParseError> {
    match parse_operation(&format.read(body)?)? {
        Operation::Query(query) => Ok(query),
        _ => Err(ParseError::Invalid(
            "only :q, :as-of, :since and :history can be streamed".to_string(),
        )),
    }
}

fn event(name: &str, result: ResponseValue) -> Event {
    let response = Response::Success { result };
    Event::default()
        .event(name)
        .data(serialize_response(&response, None))
}

fn error_edn(error: OpError) -> String {
    let response = Response::Error {
        anomaly: error.into(),
    };
    serialize_response(&response, None)
}
