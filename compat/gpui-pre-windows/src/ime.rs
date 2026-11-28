#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum ImeEndAction {
    Cancel,
    CommitAscii,
}

impl ImeEndAction {
    pub(crate) fn commit_text(
        self,
        marked_text: impl FnOnce() -> Option<String>,
    ) -> Option<String> {
        if self != Self::CommitAscii {
            return None;
        }
        marked_text().filter(|text| {
            !text.is_empty()
                && text
                    .bytes()
                    .all(|byte| byte.is_ascii_graphic() || byte == b' ')
        })
    }
}

#[derive(Clone, Copy, Default)]
pub(crate) struct PendingImeEnd {
    ticket: usize,
    action: Option<ImeEndAction>,
}

impl PendingImeEnd {
    pub(crate) fn schedule(&mut self, action: ImeEndAction) -> Option<usize> {
        if let Some(pending) = &mut self.action {
            // A mode change explains why a still-uncommitted composition ended.
            *pending = (*pending).max(action);
            return None;
        }
        self.ticket = self.ticket.wrapping_add(1);
        self.action = Some(action);
        Some(self.ticket)
    }

    pub(crate) fn clear(&mut self) {
        self.action = None;
    }

    pub(crate) fn take(&mut self, ticket: usize) -> Option<ImeEndAction> {
        if self.ticket == ticket {
            self.action.take()
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ImeEndAction::*, PendingImeEnd};

    #[test]
    fn switch_to_direct_input_commits_marked_letters_once_in_either_order() {
        for [first, second] in [[Cancel, CommitAscii], [CommitAscii, Cancel]] {
            let mut end = PendingImeEnd::default();
            let ticket = end.schedule(first).unwrap();
            assert_eq!(end.schedule(second), None);
            let action = end.take(ticket).unwrap();
            assert_eq!(
                action.commit_text(|| Some("nihao".into())).as_deref(),
                Some("nihao")
            );
            assert_eq!(end.take(ticket), None);
        }
    }

    #[test]
    fn native_result_supersedes_the_pending_fallback() {
        let mut end = PendingImeEnd::default();
        let fallback = end.schedule(CommitAscii).unwrap();
        end.clear();
        let next_end = end.schedule(Cancel).unwrap();
        assert_eq!(end.take(fallback), None);
        assert_eq!(end.take(next_end), Some(Cancel));
    }

    #[test]
    fn cancellation_does_not_read_or_commit_the_marked_text() {
        assert_eq!(
            Cancel.commit_text(|| panic!("read during cancellation")),
            None
        );
    }

    #[test]
    fn fallback_never_commits_non_ascii_text_or_control_keys() {
        for marked in ["ni你", "ni\r", "ni\x1b", ""] {
            assert_eq!(CommitAscii.commit_text(|| Some(marked.into())), None);
        }
        assert_eq!(CommitAscii.commit_text(|| None), None);
    }
}
