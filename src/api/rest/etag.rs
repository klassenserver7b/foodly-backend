//! Conditional GET for the catalog-like routes the FE caches offline
//! (Foodly-FE #624): `/users/me`, `/users/me/units`, `/tags`, `/ingredients`,
//! `/categories`.
//!
//! The `ETag` is a hash of the response body, so it changes exactly when what
//! this user would receive changes, without per-route version bookkeeping.
//! The handler still runs on a match; only the transfer is saved. The tag
//! format is the one `/ingredients` has used since #530, so caches stay valid.

use axum::{
    body::Body,
    extract::Request,
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use sha2::{Digest, Sha256};

/// Adds an `ETag` and `Cache-Control: private, no-cache` to successful
/// `GET` responses and answers `304 Not Modified` without a body when
/// `If-None-Match` carries that tag. Other methods and statuses pass through.
/// Use it as `get(handler).layer(axum::middleware::from_fn(etag::conditional_get))`.
pub async fn conditional_get(request: Request, next: Next) -> Response {
    if request.method() != Method::GET {
        return next.run(request).await;
    }
    let if_none_match: Vec<String> = request
        .headers()
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|value| value.to_str().ok().map(str::to_owned))
        .collect();
    let response = next.run(request).await;
    if response.status() != StatusCode::OK {
        return response;
    }

    let (mut parts, body) = response.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, usize::MAX).await else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let tag = body_tag(&bytes);
    set_cache_headers(&mut parts.headers, &tag);

    if if_none_match.iter().any(|value| matches_any(value, &tag)) {
        let mut not_modified = StatusCode::NOT_MODIFIED.into_response();
        set_cache_headers(not_modified.headers_mut(), &tag);
        return not_modified;
    }
    Response::from_parts(parts, Body::from(bytes))
}

/// `"<SHA-256 of the body as hex>"`. Strong, since it covers the exact bytes.
fn body_tag(body: &[u8]) -> String {
    format!("\"{}\"", hex::encode(Sha256::digest(body)))
}

pub(crate) fn set_cache_headers(headers: &mut HeaderMap, tag: &str) {
    if let Ok(value) = HeaderValue::from_str(tag) {
        headers.insert(header::ETAG, value);
    }
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-cache"),
    );
}

/// Weak comparison (RFC 9110 13.1.2): `W/` is ignored on both sides; `*`
/// matches any current representation.
pub(crate) fn matches_any(if_none_match: &str, tag: &str) -> bool {
    let opaque = |t: &str| t.trim().trim_start_matches("W/").to_string();
    let ours = opaque(tag);
    if_none_match
        .split(',')
        .any(|candidate| candidate.trim() == "*" || opaque(candidate) == ours)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn weak_comparison() {
        let tag = body_tag(b"{}");
        assert!(tag.starts_with('"') && tag.ends_with('"'));
        assert!(matches_any(&tag, &tag));
        assert!(matches_any(&format!("W/{tag}"), &tag));
        assert!(matches_any(&format!("W/\"other\", {tag}"), &tag));
        assert!(matches_any("*", &tag));
        assert!(!matches_any("W/\"other\"", &tag));
        assert!(!matches_any("", &tag));
        assert_ne!(body_tag(b"{}"), body_tag(b"[]"));
    }
}
