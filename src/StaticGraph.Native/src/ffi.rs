//! C ABI. All strings are NUL-terminated UTF-8. Results must be released with `msbuild_graph_free_string`.

use std::ffi::{c_char, CStr, CString};

/// Bump when the request/response contract changes incompatibly.
pub const ABI_VERSION: u32 = 1;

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

/// Builds a graph and keeps every node's evaluation alive for `msbuild_graph_session_query`. Writes the graph
/// response JSON (same shape as `msbuild_graph_build`) to `*response`. Returns NULL if the graph could not be built.
///
/// # Safety
/// `request_json` must be a valid NUL-terminated string; `response` must be a valid pointer; `resolver` as for
/// `msbuild_graph_build_ex` (it is only called during this function).
#[no_mangle]
pub unsafe extern "C" fn msbuild_graph_session_create(
    request_json: *const c_char,
    resolver: Option<crate::sdk::SdkResolveCallback>,
    context: *mut std::ffi::c_void,
    response: *mut *mut c_char,
) -> *mut std::ffi::c_void {
    if request_json.is_null() || response.is_null() {
        return std::ptr::null_mut();
    }
    let Ok(req) = CStr::from_ptr(request_json).to_str() else {
        return std::ptr::null_mut();
    };
    let host = resolver.map(|callback| crate::sdk::HostSdkResolver { callback, context });
    let (session, json) = crate::session::Session::create(req, host);
    *response = CString::new(json).map(|c| c.into_raw()).unwrap_or(std::ptr::null_mut());
    match session {
        Some(s) => Box::into_raw(Box::new(s)) as *mut std::ffi::c_void,
        None => std::ptr::null_mut(),
    }
}

/// Answers a JSON query `{"op": .., "node": N, "itemType": .., "value": ..}` (ops are documented in the C header).
/// Thread-safe. The result must be freed with `msbuild_graph_free_string`.
///
/// # Safety
/// `session` must come from `msbuild_graph_session_create` and not be freed; `query_json` must be a valid string.
#[no_mangle]
pub unsafe extern "C" fn msbuild_graph_session_query(session: *const std::ffi::c_void, query_json: *const c_char) -> *mut c_char {
    if session.is_null() || query_json.is_null() {
        return std::ptr::null_mut();
    }
    let session = &*(session as *const crate::session::Session);
    let Ok(q) = CStr::from_ptr(query_json).to_str() else {
        return std::ptr::null_mut();
    };
    CString::new(session.query(q)).map(|c| c.into_raw()).unwrap_or(std::ptr::null_mut())
}

/// Frees a session.
///
/// # Safety
/// `session` must be NULL or come from `msbuild_graph_session_create`, with no queries in flight.
#[no_mangle]
pub unsafe extern "C" fn msbuild_graph_session_free(session: *mut std::ffi::c_void) {
    if !session.is_null() {
        drop(Box::from_raw(session as *mut crate::session::Session));
    }
}
