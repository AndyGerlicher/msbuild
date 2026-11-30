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
    CString::new(resp)
        .map(|c| c.into_raw())
        .unwrap_or(std::ptr::null_mut())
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
    CString::new(resp)
        .map(|c| c.into_raw())
        .unwrap_or(std::ptr::null_mut())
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
