//! Hand-written bindings for the bits of the Objective-C runtime and Metal that we touch.
//!
//! Everything here is plain C ABI: `libobjc`'s runtime functions and `objc_msgSend`.
//!
//! see: <https://developer.apple.com/documentation/objectivec/objective-c_runtime>

use std::ffi::{CStr, c_char, c_void};

/// `id`, a pointer to any Objective-C object
pub type Id = *mut c_void;
pub type Class = *mut c_void;
pub type Sel = *const c_void;
pub type Method = *mut c_void;

/// `IMP`, a method implementation. The real signature is `fn(self, _cmd, ...args)`, so this
/// has to be transmuted to that before it's called.
pub type Imp = unsafe extern "C" fn();

/// `MTLPixelFormatBGRA8Unorm`
pub const MTL_PIXEL_FORMAT_BGRA8_UNORM: usize = 80;
/// `MTLTextureUsageRenderTarget`
pub const MTL_TEXTURE_USAGE_RENDER_TARGET: usize = 4;
/// `MTLStorageModeManaged`
pub const MTL_STORAGE_MODE_MANAGED: usize = 1;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct NSRange {
    pub location: usize,
    pub length: usize,
}

#[link(name = "objc")]
unsafe extern "C" {
    /// Not actually `fn()`. See [`msg_send!`].
    pub fn objc_msgSend();

    pub fn sel_registerName(name: *const c_char) -> Sel;
    pub fn objc_getClass(name: *const c_char) -> Class;
    pub fn object_getClass(object: Id) -> Class;
    pub fn class_getSuperclass(class: Class) -> Class;
    pub fn class_getName(class: Class) -> *const c_char;
    pub fn class_getInstanceMethod(class: Class, name: Sel) -> Method;
    pub fn class_replaceMethod(
        class: Class,
        name: Sel,
        imp: Imp,
        types: *const c_char,
    ) -> Option<Imp>;
    pub fn method_getImplementation(method: Method) -> Option<Imp>;
    pub fn method_getTypeEncoding(method: Method) -> *const c_char;
    pub fn objc_autoreleasePoolPush() -> *mut c_void;
    pub fn objc_autoreleasePoolPop(pool: *mut c_void);
}

#[link(name = "Foundation", kind = "framework")]
unsafe extern "C" {}

#[link(name = "Metal", kind = "framework")]
unsafe extern "C" {
    /// Returns a retained `id<MTLDevice>`, or nil.
    pub fn MTLCreateSystemDefaultDevice() -> Id;
    /// Returns a retained `NSArray<id<MTLDevice>>`.
    pub fn MTLCopyAllDevices() -> Id;
}

pub fn sel(name: &CStr) -> Sel {
    unsafe { sel_registerName(name.as_ptr()) }
}

/// Sends a message to an object: `msg_send!(ReturnType, object, selector, arg => ArgType, ...)`.
///
/// `objc_msgSend` has to be called as if it had the signature of the method being invoked,
/// so this casts it to that first. None of the methods we call return structs, so we never
/// need the `_stret` variant on x86_64.
///
/// SAFETY: the types must match the method's real signature.
macro_rules! msg_send {
    ($ret:ty, $object:expr, $sel:expr $(, $arg:expr => $ty:ty)* $(,)?) => {{
        let send: unsafe extern "C" fn($crate::objc::Id, $crate::objc::Sel $(, $ty)*) -> $ret =
            ::std::mem::transmute($crate::objc::objc_msgSend as unsafe extern "C" fn());
        send($object, $sel $(, $arg)*)
    }};
}
pub(crate) use msg_send;

/// Runs `f` inside an autorelease pool so temporaries we create on someone else's thread
/// don't outlive the call.
///
/// # Safety
///
/// Nothing autoreleased inside `f` may be used after this returns.
pub unsafe fn autoreleasepool<R>(f: impl FnOnce() -> R) -> R {
    unsafe {
        let pool = objc_autoreleasePoolPush();
        let result = f();
        objc_autoreleasePoolPop(pool);
        result
    }
}

/// Sends `release` to an object.
///
/// # Safety
///
/// `object` must be nil or a valid object that the caller owns a reference to.
pub unsafe fn release(object: Id) {
    if !object.is_null() {
        unsafe { msg_send!((), object, sel(c"release")) }
    }
}
