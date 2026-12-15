//! Metal backend, for GPUI apps on macOS.
//!
//! This is a dylib that gets loaded into the app with `DYLD_INSERT_LIBRARIES`. From there:
//!
//! - We use [dyld interposing] to replace the two C functions an app can get a `MTLDevice`
//!   from, which is our equivalent of the `D3D11CreateDevice` export or `vkCreateDevice`.
//! - Metal itself is Objective-C, so there's no vtable or dispatch table to patch. Instead we
//!   swizzle a handful of methods on the device's (private, driver-specific) render command
//!   encoder class through the Objective-C runtime. See [`hooks`].
//!
//! Go read:
//! - <https://github.com/zed-industries/zed/blob/main/crates/gpui_apple/src/metal_renderer.rs>
//! - <https://developer.apple.com/documentation/objectivec/objective-c_runtime>
//!
//! [dyld interposing]: https://github.com/apple-oss-distributions/dyld/blob/main/include/mach-o/dyld-interposing.h

#![cfg(target_os = "macos")]
#![forbid(unsafe_op_in_unsafe_fn)]

pub mod hooks;
pub mod objc;

use std::ffi::c_void;

use objc::{Id, msg_send, sel};

/// One entry of the `__DATA,__interpose` section. When a library with this section is loaded
/// through `DYLD_INSERT_LIBRARIES`, dyld rebinds every other image's imports of `replacee` to
/// `replacement`. Our own image is left alone, so calling `replacee` from here still reaches
/// the real function.
#[repr(C)]
struct Interpose {
    replacement: *const c_void,
    replacee: *const c_void,
}
unsafe impl Sync for Interpose {}

#[used]
#[unsafe(link_section = "__DATA,__interpose")]
static INTERPOSE: [Interpose; 2] = [
    Interpose {
        replacement: erebus_MTLCreateSystemDefaultDevice as *const c_void,
        replacee: objc::MTLCreateSystemDefaultDevice as *const c_void,
    },
    Interpose {
        replacement: erebus_MTLCopyAllDevices as *const c_void,
        replacee: objc::MTLCopyAllDevices as *const c_void,
    },
];

/// runs instead of `MTLCreateSystemDefaultDevice`
#[allow(non_snake_case)]
unsafe extern "C" fn erebus_MTLCreateSystemDefaultDevice() -> Id {
    erebus_backend::ipc::init_logging();

    let device = unsafe { objc::MTLCreateSystemDefaultDevice() };
    unsafe { hooks::device_create(device) };
    device
}

/// runs instead of `MTLCopyAllDevices`, which is what GPUI uses to pick a GPU on macOS
#[allow(non_snake_case)]
unsafe extern "C" fn erebus_MTLCopyAllDevices() -> Id {
    erebus_backend::ipc::init_logging();

    let devices = unsafe { objc::MTLCopyAllDevices() };
    if devices.is_null() {
        return devices;
    }

    // we don't know which one the app is going to pick, so hook them all
    unsafe {
        let count = msg_send!(usize, devices, sel(c"count"));
        for index in 0..count {
            let device = msg_send!(Id, devices, sel(c"objectAtIndex:"), index => usize);
            hooks::device_create(device);
        }
    }

    devices
}
