//! C ABI. JSON entry points take and return NUL-terminated UTF-8 (release results with `msbuild_graph_free_string`);
//! protobuf entry points (`proto/static_graph.proto`) take and return byte buffers (release results with
//! `msbuild_graph_free_bytes`).

use std::ffi::{c_char, c_void, CStr, CString};

use prost::Message;

use crate::proto;

/// Bump when the request/response contract changes incompatibly.
pub const ABI_VERSION: u32 = 2;

#[no_mangle]
pub extern "C" fn msbuild_graph_abi_version() -> u32 {
    ABI_VERSION
}

/// Builds a static graph from a JSON request (see `api::GraphRequest`) and returns a JSON response
/// (see `api::GraphResponse`). Returns NULL only if `request_json` is NULL or not valid UTF-8.
///
/// # Safety
/// `request_json` must be NULL or point to a NUL-terminated string valid for the duration of the call.
#[no_mangle]
pub unsafe extern "C" fn msbuild_graph_build(request_json: *const c_char) -> *mut c_char {
    if request_json.is_null() {
        return std::ptr::null_mut();
    }
    let Ok(req) = CStr::from_ptr(request_json).to_str() else {
        return std::ptr::null_mut();
    };
    let resp = crate::api::run_json(req);
    CString::new(resp).map(|c| c.into_raw()).unwrap_or(std::ptr::null_mut())
}

/// Like `msbuild_graph_build`, with an optional host SDK resolver callback (see `sdk::SdkResolveCallback`).
/// The callback may be invoked concurrently from multiple threads.
///
/// # Safety
/// `request_json` as for `msbuild_graph_build`; `resolver` must be NULL or a valid, thread-safe function.
#[no_mangle]
pub unsafe extern "C" fn msbuild_graph_build_ex(
    request_json: *const c_char,
    resolver: Option<crate::sdk::SdkResolveCallback>,
    context: *mut std::ffi::c_void,
) -> *mut c_char {
    if request_json.is_null() {
        return std::ptr::null_mut();
    }
    let Ok(req) = CStr::from_ptr(request_json).to_str() else {
        return std::ptr::null_mut();
    };
    let host = resolver.map(|callback| crate::sdk::HostSdkResolver { callback, context });
    let resp = crate::api::run_json_with_host(req, host);
    CString::new(resp).map(|c| c.into_raw()).unwrap_or(std::ptr::null_mut())
}

/// Frees a string returned by `msbuild_graph_build`.
///
/// # Safety
/// `s` must be NULL or a pointer previously returned by `msbuild_graph_build` and not yet freed.
#[no_mangle]
pub unsafe extern "C" fn msbuild_graph_free_string(s: *mut c_char) {
    if !s.is_null() {
        drop(CString::from_raw(s));
    }
}

/// Returns an encoded message as a native buffer for the host (free with `msbuild_graph_free_bytes`).
unsafe fn give_bytes(msg: &impl Message, len: *mut usize) -> *mut u8 {
    let bytes = msg.encode_to_vec().into_boxed_slice();
    *len = bytes.len();
    Box::into_raw(bytes) as *mut u8
}

unsafe fn host_resolver(resolver: Option<crate::sdk::SdkResolveCallback>, context: *mut c_void) -> Option<crate::sdk::HostSdkResolver> {
    resolver.map(|callback| crate::sdk::HostSdkResolver { callback, context })
}

fn decode_request(request: &[u8]) -> Result<crate::api::GraphRequest, crate::api::GraphResponse> {
    proto::GraphRequest::decode(request).map(Into::into).map_err(|e| crate::api::GraphResponse {
        error: Some(crate::error::EvalError::new(crate::error::ErrorKind::InvalidRequest, format!("Invalid GraphRequest: {e}"))),
        ..Default::default()
    })
}

/// Builds a static graph from a protobuf `GraphRequest` and returns an encoded `GraphResponse` (length in
/// `*response_len`). Returns NULL only if a pointer argument is NULL.
///
/// # Safety
/// `request` must point to `request_len` readable bytes; `response_len` must be valid; `resolver` as for
/// `msbuild_graph_build_ex`.
#[no_mangle]
pub unsafe extern "C" fn msbuild_graph_build_pb(
    request: *const u8,
    request_len: usize,
    resolver: Option<crate::sdk::SdkResolveCallback>,
    context: *mut c_void,
    response_len: *mut usize,
) -> *mut u8 {
    if (request.is_null() && request_len > 0) || response_len.is_null() {
        return std::ptr::null_mut();
    }
    let bytes = if request_len == 0 { &[][..] } else { std::slice::from_raw_parts(request, request_len) };
    let resp = match decode_request(bytes) {
        Ok(req) => match std::panic::catch_unwind(|| crate::api::run_core(&req, host_resolver(resolver, context), false)) {
            Ok(Ok((r, _, _))) => r,
            Ok(Err(e)) => crate::api::GraphResponse { error: Some(e), ..Default::default() },
            Err(_) => crate::api::GraphResponse {
                error: Some(crate::error::EvalError::new(crate::error::ErrorKind::Internal, "panic during graph construction")),
                ..Default::default()
            },
        },
        Err(r) => r,
    };
    give_bytes(&proto::GraphResponse::from(&resp), response_len)
}

/// Builds a graph from a protobuf `GraphRequest` and keeps every node's evaluation alive for
/// `msbuild_graph_session_query`. Writes the encoded `GraphResponse` to `*response`/`*response_len` (free with
/// `msbuild_graph_free_bytes`). Returns NULL if the graph could not be built (see the response's error).
///
/// # Safety
/// `request` must point to `request_len` readable bytes; `response`/`response_len` must be valid pointers;
/// `resolver` as for `msbuild_graph_build_ex` (it is only called during this function).
#[no_mangle]
pub unsafe extern "C" fn msbuild_graph_session_create(
    request: *const u8,
    request_len: usize,
    resolver: Option<crate::sdk::SdkResolveCallback>,
    context: *mut c_void,
    response: *mut *mut u8,
    response_len: *mut usize,
) -> *mut c_void {
    if (request.is_null() && request_len > 0) || response.is_null() || response_len.is_null() {
        return std::ptr::null_mut();
    }
    let bytes = if request_len == 0 { &[][..] } else { std::slice::from_raw_parts(request, request_len) };
    let (session, resp) = match decode_request(bytes) {
        Ok(req) => crate::session::Session::create(&req, host_resolver(resolver, context)),
        Err(r) => (None, r),
    };
    *response = give_bytes(&proto::GraphResponse::from(&resp), response_len);
    match session {
        Some(s) => Box::into_raw(Box::new(s)) as *mut c_void,
        None => std::ptr::null_mut(),
    }
}

/// Answers an encoded protobuf `Query` with an encoded `QueryResponse` (length in `*response_len`; free with
/// `msbuild_graph_free_bytes`). Thread-safe. Returns NULL only if a pointer argument is NULL.
///
/// # Safety
/// `session` must come from `msbuild_graph_session_create` and not be freed; `query` must point to `query_len`
/// readable bytes; `response_len` must be valid.
#[no_mangle]
pub unsafe extern "C" fn msbuild_graph_session_query(
    session: *const c_void,
    query: *const u8,
    query_len: usize,
    response_len: *mut usize,
) -> *mut u8 {
    if session.is_null() || (query.is_null() && query_len > 0) || response_len.is_null() {
        return std::ptr::null_mut();
    }
    let session = &*(session as *const crate::session::Session);
    let bytes = if query_len == 0 { &[][..] } else { std::slice::from_raw_parts(query, query_len) };
    let resp = match proto::Query::decode(bytes) {
        Ok(q) => session.query(&q),
        Err(e) => proto::QueryResponse {
            result: Some(proto::query_response::Result::Error(proto::Error {
                kind: "InvalidRequest".into(),
                message: format!("Invalid Query: {e}"),
                file: None,
            })),
        },
    };
    give_bytes(&resp, response_len)
}

/// Frees a buffer returned by a protobuf entry point.
///
/// # Safety
/// `p` must be NULL or a buffer returned by this library with its `len`, not yet freed.
#[no_mangle]
pub unsafe extern "C" fn msbuild_graph_free_bytes(p: *mut u8, len: usize) {
    if !p.is_null() {
        drop(Box::from_raw(std::ptr::slice_from_raw_parts_mut(p, len)));
    }
}

/// Frees a session.
///
/// # Safety
/// `session` must be NULL or come from `msbuild_graph_session_create`, with no queries in flight.
#[no_mangle]
pub unsafe extern "C" fn msbuild_graph_session_free(session: *mut c_void) {
    if !session.is_null() {
        drop(Box::from_raw(session as *mut crate::session::Session));
    }
}
