//! BALVR OpenXR runtime. Games load this DLL. The OpenVR driver owns the headset session.

#[cfg(windows)]
mod d3d11;
#[cfg(windows)]
mod d3d12;
#[cfg(windows)]
mod debug_utils;
#[cfg(windows)]
mod input_ext;
#[cfg(windows)]
mod ipc;
#[cfg(windows)]
mod opengl;
pub mod protocol;
#[cfg(windows)]
mod runtime;
#[cfg(windows)]
mod tracking_ext;
#[cfg(windows)]
mod vulkan;
#[cfg(windows)]
pub mod xr_api;

#[cfg(windows)]
pub use runtime::{
    NegotiateLoaderInfo, NegotiateRuntimeRequest, xr_negotiate_loader_runtime_interface,
};

/// Loader entry. On Windows this negotiates the runtime interface. Elsewhere it declines so the
/// crate still builds in the workspace.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn xrNegotiateLoaderRuntimeInterface(
    loader_info: *const u8,
    runtime_request: *mut u8,
) -> i32 {
    #[cfg(windows)]
    {
        let result = unsafe {
            xr_negotiate_loader_runtime_interface(
                loader_info as *const NegotiateLoaderInfo,
                runtime_request as *mut NegotiateRuntimeRequest,
            )
        };
        result.into_raw()
    }
    #[cfg(not(windows))]
    {
        let _ = (loader_info, runtime_request);
        -1
    }
}
