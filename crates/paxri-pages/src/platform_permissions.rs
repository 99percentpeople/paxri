//! Local operating-system permissions. Paired-device policy stays in the gateway.
#[cfg(not(target_os = "android"))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PlatformPermissions {
    /// Effective privileges of the desktop app, independent of its gateway.
    pub administrator: Option<bool>,
}

#[cfg(any(test, target_os = "android"))]
mod android {
    use std::sync::atomic::{AtomicI64, Ordering};

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub enum TermuxState {
        #[default]
        Missing,
        Unsupported,
        NeedsPermission,
        Granted,
    }

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub enum TermuxAccess {
        #[default]
        Unverified,
        Checking(i64),
        Granted,
        Disabled,
        StartFailed,
    }

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct PlatformPermissions {
        pub battery_unrestricted: bool,
        pub termux: TermuxState,
        pub termux_access: TermuxAccess,
    }

    impl PlatformPermissions {
        /// Requests can outlive the Android window that started them.
        pub fn refresh_termux(&mut self, state: TermuxState) -> Option<i64> {
            static NEXT: AtomicI64 = AtomicI64::new(1);
            self.termux = state;
            if state != TermuxState::Granted {
                self.termux_access = TermuxAccess::Unverified;
                return None;
            }
            if matches!(self.termux_access, TermuxAccess::Checking(_)) {
                return None;
            }
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            self.termux_access = TermuxAccess::Checking(id);
            Some(id)
        }

        pub fn complete_termux(&mut self, id: i64, status: i32) {
            if self.termux_access != TermuxAccess::Checking(id) {
                return;
            }
            // Result codes from TermuxCheck.java.
            self.termux_access = match status {
                1 => TermuxAccess::Granted,
                2 => TermuxAccess::Disabled,
                3 => TermuxAccess::StartFailed,
                _ => TermuxAccess::Unverified,
            };
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn only_an_android_grant_can_start_a_check() {
            let mut permissions = PlatformPermissions::default();
            for state in [
                TermuxState::Missing,
                TermuxState::Unsupported,
                TermuxState::NeedsPermission,
            ] {
                assert_eq!(permissions.refresh_termux(state), None);
                assert_eq!(permissions.termux_access, TermuxAccess::Unverified);
            }
            let id = permissions.refresh_termux(TermuxState::Granted).unwrap();
            assert_eq!(permissions.refresh_termux(TermuxState::Granted), None);
            permissions.complete_termux(id, 1);
            assert_eq!(permissions.termux_access, TermuxAccess::Granted);
        }

        #[test]
        fn revocation_and_window_recreation_invalidate_pending_checks() {
            let mut permissions = PlatformPermissions::default();
            let first = permissions.refresh_termux(TermuxState::Granted).unwrap();
            permissions.refresh_termux(TermuxState::NeedsPermission);
            permissions.complete_termux(first, 1);
            assert_eq!(permissions.termux_access, TermuxAccess::Unverified);
            let second = permissions.refresh_termux(TermuxState::Granted).unwrap();
            let mut replacement = PlatformPermissions::default();
            let third = replacement.refresh_termux(TermuxState::Granted).unwrap();
            replacement.complete_termux(second, 1);
            assert_eq!(replacement.termux_access, TermuxAccess::Checking(third));
        }

        #[test]
        fn foreground_refresh_replaces_previous_results() {
            let mut permissions = PlatformPermissions {
                battery_unrestricted: true,
                ..Default::default()
            };
            for (code, expected) in [
                (1, TermuxAccess::Granted),
                (2, TermuxAccess::Disabled),
                (3, TermuxAccess::StartFailed),
                (0, TermuxAccess::Unverified),
            ] {
                let id = permissions.refresh_termux(TermuxState::Granted).unwrap();
                permissions.complete_termux(id, code);
                permissions.complete_termux(id, 1);
                assert_eq!(permissions.termux_access, expected);
                assert!(permissions.battery_unrestricted);
            }
        }
    }
}

#[cfg(target_os = "android")]
pub use android::{PlatformPermissions, TermuxAccess, TermuxState};

impl gpui::Global for PlatformPermissions {}
