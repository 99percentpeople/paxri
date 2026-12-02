//! Restore the caller's terminal when a CLI viewer leaves a still-running TUI.
use alacritty_terminal::vte::{Params, Parser, Perform};
use std::{collections::BTreeSet, io::Write};

#[derive(Default)]
struct Modes {
    changed: BTreeSet<u16>,
    keypad: bool,
    styled: bool,
}

impl Perform for Modes {
    fn csi_dispatch(&mut self, params: &Params, intermediate: &[u8], ignore: bool, action: char) {
        if ignore {
            return;
        }
        if intermediate.is_empty() && action == 'm' {
            self.styled = params.iter().any(|param| param != [0]);
        } else if intermediate == b"?" && matches!(action, 'h' | 'l') {
            for param in params {
                let [mode] = *param else { continue };
                if !matches!(
                    mode,
                    1 | 6
                        | 7
                        | 25
                        | 47
                        | 1000
                        | 1002
                        | 1003
                        | 1004
                        | 1005
                        | 1006
                        | 1047
                        | 1049
                        | 2004
                ) {
                    continue;
                }
                let default_on = matches!(mode, 7 | 25);
                if (action == 'h') == default_on {
                    self.changed.remove(&mode);
                } else {
                    self.changed.insert(mode);
                }
            }
        }
    }

    fn esc_dispatch(&mut self, intermediate: &[u8], ignore: bool, byte: u8) {
        if !ignore && intermediate.is_empty() && matches!(byte, b'=' | b'>') {
            self.keypad = byte == b'=';
        }
    }
}

impl Modes {
    fn reset(&self) -> Vec<u8> {
        let mut result = Vec::new();
        // Return to the main screen before restoring cursor visibility and attributes.
        for mode in [1049, 1047, 47]
            .into_iter()
            .filter(|mode| self.changed.contains(mode))
        {
            write!(result, "\x1b[?{mode}l").unwrap();
        }
        for mode in self
            .changed
            .iter()
            .filter(|mode| !matches!(mode, 47 | 1047 | 1049))
        {
            let toggle = if matches!(mode, 7 | 25) { 'h' } else { 'l' };
            write!(result, "\x1b[?{mode}{toggle}").unwrap();
        }
        if self.keypad {
            result.extend_from_slice(b"\x1b>");
        }
        if self.styled {
            result.extend_from_slice(b"\x1b[0m");
        }
        result
    }
}

#[derive(Default)]
pub(super) struct ConsoleModes {
    parser: Parser,
    modes: Modes,
}

impl ConsoleModes {
    pub(super) fn observe(&mut self, bytes: &[u8]) {
        self.parser.advance(&mut self.modes, bytes);
    }
}

impl Drop for ConsoleModes {
    fn drop(&mut self) {
        let reset = self.modes.reset();
        if !reset.is_empty() {
            let mut stdout = std::io::stdout().lock();
            let _ = stdout.write_all(&reset);
            let _ = stdout.flush();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_resets_modes_still_set_on_detach() {
        let mut modes = Modes::default();
        let mut parser = Parser::new();
        parser.advance(
            &mut modes,
            b"\x1b[?1049h\x1b[?25l\x1b[?1002h\x1b[?1002l\x1b[31m",
        );
        assert_eq!(modes.reset(), b"\x1b[?1049l\x1b[?25h\x1b[0m");
    }
}
