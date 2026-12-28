use std::io::Read;

use flate2::read::MultiGzDecoder;
use http_body_util::BodyExt;
use hyper::body::Body;
use hyper::header::{CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_TYPE, HeaderMap, HeaderName};

use crate::config::CONTENT_TYPES;
use crate::{FetchError, transport::Exchange};

fn joined(headers: &HeaderMap, name: HeaderName) -> String {
    let values: Vec<_> = headers
        .get_all(name)
        .iter()
        .map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned())
        .collect();
    values.join(", ")
}

/// The declared type, if it is one a page may have.
pub(crate) fn content_type(headers: &HeaderMap) -> Result<String, FetchError> {
    let declared = joined(headers, CONTENT_TYPE);
    let essence = declared.split(';').next().unwrap_or_default().trim();
    if headers.get_all(CONTENT_TYPE).iter().count() == 1
        && CONTENT_TYPES
            .iter()
            .any(|allowed| allowed.eq_ignore_ascii_case(essence))
    {
        Ok(declared)
    } else {
        Err(FetchError::ContentType(declared))
    }
}

/// Reads and decompresses the body, holding neither form beyond `limit` bytes.
pub(crate) async fn read(
    mut exchange: Exchange,
    host: &str,
    limit: usize,
) -> Result<Vec<u8>, FetchError> {
    let headers = exchange.response.headers();
    let encoding = joined(headers, CONTENT_ENCODING).to_ascii_lowercase();
    let gzip = match encoding.trim() {
        "" | "identity" => false,
        "gzip" | "x-gzip" => true,
        _ => return Err(FetchError::Encoding(encoding)),
    };
    let declared = headers
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok()?.parse::<u64>().ok());
    if declared.is_some_and(|length| length > limit as u64)
        || exchange.response.body().size_hint().lower() > limit as u64
    {
        return Err(FetchError::TooLarge(limit));
    }

    let mut received = Vec::new();
    while let Some(frame) = exchange.response.body_mut().frame().await {
        let frame = frame.map_err(|_| FetchError::Protocol(host.to_owned()))?;
        if let Some(data) = frame.data_ref() {
            if data.len() > limit.saturating_sub(received.len()) {
                return Err(FetchError::TooLarge(limit));
            }
            received.extend_from_slice(data);
        }
    }
    if !gzip {
        return Ok(received);
    }

    let mut decoded = Vec::new();
    MultiGzDecoder::new(received.as_slice())
        .take((limit as u64).saturating_add(1))
        .read_to_end(&mut decoded)
        .map_err(|_| FetchError::Compression)?;
    if decoded.len() > limit {
        return Err(FetchError::TooLarge(limit));
    }
    Ok(decoded)
}
