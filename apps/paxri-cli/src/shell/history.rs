//! Redisplay retained terminal output without repeating clipboard writes, bells,
//! device queries or other commands directed at the physical terminal.
use alacritty_terminal::vte::{Params, Parser, Perform};

#[derive(Default)]
struct Replay {
    bytes: Vec<u8>,
    unfinished: bool,
}

impl Perform for Replay {
    fn print(&mut self, c: char) {
        self.unfinished = false;
        if !c.is_control() {
            self.bytes
                .extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
        }
    }

    fn execute(&mut self, byte: u8) {
        if matches!(byte, 0x18 | 0x1a) {
            self.unfinished = false;
        }
        if matches!(byte, b'\x08' | b'\t' | b'\n' | b'\r') {
            self.bytes.push(byte);
        }
    }

    fn osc_dispatch(&mut self, _: &[&[u8]], bell_terminated: bool) {
        self.unfinished = !bell_terminated;
    }

    fn esc_dispatch(&mut self, intermediate: &[u8], ignore: bool, byte: u8) {
        self.unfinished = false;
        if !ignore
            && ((intermediate.is_empty() && b"78DEM=>".contains(&byte))
                || (matches!(intermediate, b"(" | b")") && b"0AB".contains(&byte)))
        {
            self.bytes.push(0x1b);
            self.bytes.extend_from_slice(intermediate);
            self.bytes.push(byte);
        }
    }

    fn csi_dispatch(&mut self, params: &Params, intermediate: &[u8], ignore: bool, action: char) {
        self.unfinished = false;
        if ignore {
            return;
        }
        let drawing = intermediate.is_empty() && "@ABCDEFGHJKLMPSTX`abdefgmrsu".contains(action);
        let mode = intermediate == b"?"
            && matches!(action, 'h' | 'l')
            && params.iter().all(|p| {
                matches!(
                    p,
                    [1 | 6
                        | 7
                        | 12
                        | 25
                        | 47
                        | 1000
                        | 1002
                        | 1003
                        | 1004
                        | 1005
                        | 1006
                        | 1007
                        | 1047
                        | 1048
                        | 1049
                        | 2004]
                )
            });
        if !(drawing || mode) {
            return;
        }
        self.bytes.extend_from_slice(b"\x1b[");
        self.bytes.extend_from_slice(intermediate);
        for (i, group) in params.iter().enumerate() {
            if i > 0 {
                self.bytes.push(b';');
            }
            for (j, val) in group.iter().enumerate() {
                if j > 0 {
                    self.bytes.push(b':');
                }
                self.bytes.extend_from_slice(val.to_string().as_bytes());
            }
        }
        self.bytes.push(action as u8);
    }
}

#[derive(Default)]
pub(super) struct Restore {
    parser: Parser,
    replay: Replay,
}

impl Restore {
    fn byte(&mut self, byte: u8) {
        if byte == 0x1b || byte >= 0x80 {
            self.replay.unfinished = true;
        }
        self.parser.advance(&mut self.replay, &[byte]);
    }

    pub(super) fn history(&mut self, bytes: &[u8]) -> Vec<u8> {
        for &byte in bytes {
            self.byte(byte);
        }
        std::mem::take(&mut self.replay.bytes)
    }

    /// The snapshot can end inside a UTF-8 character or an escape sequence.
    /// Finish that operation under replay rules before forwarding live bytes.
    pub(super) fn live<'a>(&mut self, bytes: &'a [u8]) -> std::borrow::Cow<'a, [u8]> {
        if !self.replay.unfinished {
            return bytes.into();
        }
        for (i, &byte) in bytes.iter().enumerate() {
            self.byte(byte);
            if !self.replay.unfinished {
                self.replay.bytes.extend_from_slice(&bytes[i + 1..]);
                break;
            }
        }
        std::mem::take(&mut self.replay.bytes).into()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn preserves_screen_content_without_replaying_terminal_requests() {
        let bytes =
            b"last\x1b[31m red\x1b[0m\x1b]52;c;c2VjcmV0\x07\x1b[6n\x07\x1bP+q544e\x1b\\\r\n";
        assert_eq!(
            super::Restore::default().history(bytes),
            b"last\x1b[31m red\x1b[0m\r\n"
        );
    }

    #[test]
    fn completes_partial_unicode_and_escape_sequences_at_the_replay_boundary() {
        let mut restore = super::Restore::default();
        assert_eq!(restore.history(b"A\xe4\xb8"), b"A");
        assert_eq!(restore.live(b"\xadB").as_ref(), "中B".as_bytes());
        assert_eq!(restore.history(b"\x1b]52;c;"), b"");
        assert_eq!(restore.live(b"aGVsbG8=\x1b").as_ref(), b"");
        assert_eq!(restore.live(b"\\next\x07").as_ref(), b"next\x07");
        assert_eq!(restore.history(b"\x1b[3"), b"");
        assert_eq!(restore.live(b"1mX").as_ref(), b"\x1b[31mX");
    }
}
