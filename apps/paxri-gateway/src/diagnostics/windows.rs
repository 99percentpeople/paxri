use std::ptr;
use tracing_core::Level;
use windows_sys::{
    Win32::System::EventLog::{
        DeregisterEventSource, EVENTLOG_ERROR_TYPE, EVENTLOG_INFORMATION_TYPE,
        EVENTLOG_WARNING_TYPE, RegisterEventSourceW, ReportEventW,
    },
    core::w,
};

pub(super) fn send(level: Level, message: &str) -> bool {
    let kind = match level {
        Level::ERROR => EVENTLOG_ERROR_TYPE,
        Level::WARN => EVENTLOG_WARNING_TYPE,
        _ => EVENTLOG_INFORMATION_TYPE,
    };
    // ReportEvent permits at most 31,839 UTF-16 characters per insertion string.
    let mut text: Vec<_> = message
        .encode_utf16()
        .take(31_838)
        .map(|unit| if unit == 0 { 0xfffd } else { unit })
        .collect();
    if text.last().is_some_and(|u| (0xd800..=0xdbff).contains(u)) {
        text.pop();
    }
    text.push(0);
    // SAFETY: All strings are terminated, and both the insertion string and its
    // pointer remain alive until ReportEventW returns. Release the source handle once.
    unsafe {
        let handle = RegisterEventSourceW(ptr::null(), w!("paxri-gateway"));
        if handle.is_null() {
            return false;
        }
        let ok = ReportEventW(
            handle,
            kind,
            0,
            1,
            ptr::null_mut(),
            1,
            0,
            &text.as_ptr(),
            ptr::null(),
        ) != 0;
        DeregisterEventSource(handle);
        ok
    }
}
