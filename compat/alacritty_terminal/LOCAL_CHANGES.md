# Terminal emoji cells

The patch applies to `alacritty_terminal` 0.26.0. Desktop, Android and the CLI's redirected terminal use the same grid.

`Term::input` gives a single regional indicator two columns. A second indicator completes the pair in those columns. `term::emoji` shares these rules and the handling of emoji presentation selectors, skin tones and joined pictographs with the input method preview. It uses ICU character properties and the existing cell contents, so a PTY read boundary does not split the sequence. A narrow prefix grows through the ordinary wide-character path, including wrapping at the right margin. The remaining code points stay on the base cell like combining marks.

The terminal uses the characters and cursor movements it receives. Backspace and overwrite follow the normal grid rules. The terminal does not restore overwritten characters or infer missing joiners.

This lets the renderer, cursor reports, selection and scrollback reflow agree on two columns per emoji instead of counting either the number of code points or the number of shaped glyphs. Regression tests are in `crates/paxri-ui/src/terminal`.
