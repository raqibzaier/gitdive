//! Objective-C ABI shared by the NSWorkspace query and HUD. Use each selector's
//! fixed signature. A variadic declaration passes the wrong registers on arm64.
use std::ffi::{CStr, c_char, c_void};

pub(crate) type Id = *mut c_void;

#[link(name = "objc")]
unsafe extern "C" {
    fn objc_getClass(name: *const c_char) -> Id;
    pub(crate) fn sel_registerName(name: *const c_char) -> Id;
    pub(crate) fn objc_msgSend();
    fn objc_autoreleasePoolPush() -> Id;
    fn objc_autoreleasePoolPop(pool: Id);
}

macro_rules! msg {
    ($object:expr, $method:literal, $ret:ty $(, $t:ty => $v:expr)* $(,)?) => {{
        use $crate::desktop::macos::objc::{Id, objc_msgSend, sel_registerName};
        let send: unsafe extern "C" fn(Id, Id, $($t),*) -> $ret = std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
        send($object, sel_registerName($method.as_ptr()), $($v),*)
    }};
}
pub(crate) use msg;

pub(crate) fn class(name: &CStr) -> Id {
    unsafe { objc_getClass(name.as_ptr()) }
}

pub(crate) struct Pool(Id);
impl Pool {
    pub(crate) fn new() -> Self {
        Self(unsafe { objc_autoreleasePoolPush() })
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        unsafe { objc_autoreleasePoolPop(self.0) };
    }
}
