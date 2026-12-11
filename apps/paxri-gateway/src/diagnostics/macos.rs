use std::ffi::{CString, c_char, c_int};
use tracing_core::Level;

unsafe extern "C" {
    fn paxri_os_log(priority: c_int, message: *const c_char);
}

pub(super) fn send(level: Level, message: &str) -> bool {
    let priority = match level {
        Level::ERROR => 3,
        Level::WARN => 4,
        Level::INFO => 6,
        _ => 7,
    };
    let text = CString::new(message.replace('\0', "�")).expect("NULs replaced");
    // SAFETY: The C shim uses a literal os_log format and consumes the string synchronously.
    unsafe { paxri_os_log(priority, text.as_ptr()) };
    true
}
