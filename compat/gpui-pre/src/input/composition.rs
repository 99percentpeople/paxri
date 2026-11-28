use std::ops::Range;

/// An IME edit after the platform has resolved its native event order.
///
/// Preedit is temporary. Only a commit inserts text. Cancel does not commit or
/// delete the current selection. Empty preedit and commit payloads cancel.
#[derive(Debug, PartialEq, Eq)]
pub enum CompositionEdit<'a> {
    /// Replace the current preedit and set its selection in UTF-16 units.
    Preedit {
        /// Text to display while composing.
        text: &'a str,
        /// Selection within the preedit, or `None` for the default caret.
        selection: Option<Range<usize>>,
    },
    /// Replace the preedit (or current selection) with confirmed text.
    Commit(&'a str),
    /// Discard any uncommitted text.
    Cancel,
}

impl<'a> CompositionEdit<'a> {
    /// Update the preedit without an explicit selection.
    pub fn preedit(text: &'a str) -> Self {
        Self::Preedit {
            text,
            selection: None,
        }
    }

    pub(crate) fn normalized(self) -> Self {
        match self {
            Self::Preedit { text: "", .. } | Self::Commit("") => Self::Cancel,
            edit => edit,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::CompositionEdit::{self, Cancel, Commit, Preedit};

    #[test]
    fn an_empty_edit_cancels_instead_of_replacing_the_selection() {
        assert_eq!(Cancel.normalized(), Cancel);
        assert_eq!(CompositionEdit::preedit("").normalized(), Cancel);
        assert_eq!(Commit("").normalized(), Cancel);
    }

    #[test]
    fn normalization_keeps_preedit_and_committed_text_distinct() {
        assert_eq!(
            Preedit {
                text: "🐈n",
                selection: Some(2..3)
            }
            .normalized(),
            Preedit {
                text: "🐈n",
                selection: Some(2..3)
            },
        );
        assert_eq!(Commit("你").normalized(), Commit("你"));
    }
}
