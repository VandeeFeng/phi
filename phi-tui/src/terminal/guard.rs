use std::io;

use crossterm::cursor::{Hide, Show};
use crossterm::event::{
    DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
    EnableFocusChange, EnableMouseCapture, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use crossterm::style::Print;
use crossterm::terminal::{
    EndSynchronizedUpdate, EnterAlternateScreen, LeaveAlternateScreen, SetTitle, disable_raw_mode,
    enable_raw_mode,
};

use crate::{StyledLine, Theme};

const KEYBOARD_FLAGS: KeyboardEnhancementFlags =
    KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
        .union(KeyboardEnhancementFlags::REPORT_ALTERNATE_KEYS)
        .union(KeyboardEnhancementFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES);

pub struct TerminalGuard {
    input: InputModes,
    alternate: AlternateScreen,
    title_pushed: bool,
    suspended: bool,
}

#[derive(Default)]
struct InputModes {
    active: bool,
    keyboard: KeyboardFlags,
}

#[derive(Default)]
struct AlternateScreen {
    active: bool,
    keyboard: KeyboardFlags,
}

// Tracks our successful write, not terminal acknowledgment.
#[derive(Default)]
struct KeyboardFlags(bool);

impl KeyboardFlags {
    fn push(&mut self, output: &mut impl io::Write) {
        self.0 = execute!(output, PushKeyboardEnhancementFlags(KEYBOARD_FLAGS)).is_ok();
    }

    fn pop(&mut self, output: &mut impl io::Write) -> io::Result<()> {
        if self.0 {
            execute!(output, PopKeyboardEnhancementFlags)?;
            self.0 = false;
        }
        Ok(())
    }
}

impl TerminalGuard {
    pub fn enter() -> anyhow::Result<Self> {
        enable_raw_mode()?;
        let mut guard = Self {
            input: InputModes::default(),
            alternate: AlternateScreen::default(),
            title_pushed: false,
            suspended: false,
        };
        guard.input.enable(&mut io::stdout())?;
        Ok(guard)
    }

    pub fn set_title(&mut self, title: &str) -> anyhow::Result<()> {
        if !self.title_pushed {
            execute!(io::stdout(), Print("\x1b[22;0t"))?;
            self.title_pushed = true;
        }
        execute!(io::stdout(), SetTitle(title))?;
        Ok(())
    }

    pub(crate) fn enter_alternate_screen(&mut self) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.suspended,
            "resume the terminal before entering the alternate screen"
        );
        self.alternate.enter(&mut io::stdout())?;
        Ok(())
    }

    pub(crate) fn leave_alternate_screen(&mut self) -> anyhow::Result<()> {
        self.alternate.leave(&mut io::stdout())?;
        Ok(())
    }

    /// Append styled lines below the primary viewport, letting the terminal scroll
    /// naturally without clearing the screen or purging scrollback.
    ///
    /// This moves the primary cursor outside any existing renderer's paint state.
    /// Callers must pause primary rendering and replay while displaying this output
    /// and rebuild the primary renderer’s state before painting again.
    pub fn write_scrollback(&mut self, lines: &[StyledLine], theme: &Theme) -> anyhow::Result<()> {
        anyhow::ensure!(!self.alternate.active, "primary screen is not active");
        crate::render::append_scrollback(lines, theme)
    }

    /// Release input reporting and raw mode, and show the cursor for an external
    /// program. Leave the alternate screen and pause input polling before calling.
    pub fn suspend(&mut self) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.alternate.active,
            "leave the alternate screen before suspending"
        );
        if !self.suspended {
            self.stop_input()?;
            execute!(io::stdout(), Show)?;
            super::event::discard_pending_input()?;
            disable_raw_mode()?;
            self.suspended = true;
        }
        Ok(())
    }

    /// Reacquire raw input and TUI input reporting after an external program exits.
    /// This does not enter the alternate screen or repaint anything.
    pub fn resume(&mut self) -> anyhow::Result<()> {
        if self.suspended {
            enable_raw_mode()?;
            // From here on, Drop must clean up even if input setup fails.
            self.suspended = false;
            if let Err(error) = self.input.enable(&mut io::stdout()) {
                let _ = self.suspend();
                return Err(error.into());
            }
        }
        Ok(())
    }

    /// Restores primary input reporting while keeping raw mode active until final cleanup.
    /// Leave the alternate screen before calling.
    pub fn stop_input(&mut self) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.alternate.active,
            "leave the alternate screen before stopping input"
        );
        self.input.stop(&mut io::stdout())?;
        Ok(())
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = self.leave_alternate_screen();
        let _ = self.stop_input();
        let _ = execute!(io::stdout(), Show);
        if self.title_pushed {
            let _ = execute!(io::stdout(), Print("\x1b[23;0t"));
        }
        if !self.suspended {
            // Buffered protocol bytes belong to the TUI, not the shell that follows it.
            let _ = super::event::discard_pending_input();
            let _ = disable_raw_mode();
        }
    }
}

impl AlternateScreen {
    fn enter(&mut self, output: &mut impl io::Write) -> io::Result<()> {
        if self.active {
            return Ok(());
        }
        self.active = true;
        execute!(output, EnterAlternateScreen)?;
        // Kitty keyboard flags are stacked separately on each screen.
        self.keyboard.push(output);
        execute!(output, EnableMouseCapture, Hide)
    }

    fn leave(&mut self, output: &mut impl io::Write) -> io::Result<()> {
        if !self.active {
            return Ok(());
        }
        let mouse = execute!(output, EndSynchronizedUpdate, DisableMouseCapture);
        let keyboard = self.keyboard.pop(output);
        execute!(output, LeaveAlternateScreen)?;
        self.active = false;
        self.keyboard = KeyboardFlags::default();
        mouse.and(keyboard)
    }
}

impl InputModes {
    fn enable(&mut self, output: &mut impl io::Write) -> io::Result<()> {
        self.active = true;
        self.keyboard.push(output);
        execute!(
            output,
            EnableBracketedPaste,
            EnableFocusChange,
            Hide,
            Print("\x1b[?u\x1b[>4;2m\x1b[?12l"),
        )
    }

    fn stop(&mut self, output: &mut impl io::Write) -> io::Result<()> {
        if !self.active {
            return Ok(());
        }
        execute!(
            output,
            DisableFocusChange,
            DisableBracketedPaste,
            Print("\x1b[>4;0m")
        )?;
        self.keyboard.pop(output)?;
        self.active = false;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alternate_screen_balances_input_modes() {
        let mut screen = AlternateScreen::default();
        let mut output = Vec::new();
        screen.enter(&mut output).unwrap();
        screen.enter(&mut output).unwrap();
        screen.leave(&mut output).unwrap();
        screen.leave(&mut output).unwrap();
        let encoded = String::from_utf8(output).unwrap();
        let expected = ["[?1049h", "[>13u", "[?1006h", "[?1006l", "[<1u", "[?1049l"];
        let modes: Vec<_> = encoded
            .split('\x1b')
            .filter(|part| expected.contains(part))
            .collect();
        assert_eq!(modes, expected);

        let mut limited = io::Cursor::new([0_u8; b"\x1b[?1049h".len()]);
        assert!(screen.enter(&mut limited).is_err());
        let mut cleanup = Vec::new();
        screen.leave(&mut cleanup).unwrap();
        assert!(cleanup.ends_with(b"\x1b[?1049l"));
        assert!(!cleanup.windows(5).any(|bytes| bytes == b"\x1b[<1u"));
    }

    #[test]
    fn alternate_screen_leaves_even_if_keyboard_pop_fails() {
        struct FailPop(Vec<u8>);

        impl io::Write for FailPop {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.0.write(bytes)
            }

            fn flush(&mut self) -> io::Result<()> {
                if self.0.ends_with(b"\x1b[<1u") {
                    Err(io::Error::other("keyboard pop failed"))
                } else {
                    Ok(())
                }
            }
        }

        let mut screen = AlternateScreen::default();
        screen.enter(&mut Vec::new()).unwrap();
        let mut output = FailPop(Vec::new());
        assert_eq!(
            screen.leave(&mut output).unwrap_err().to_string(),
            "keyboard pop failed"
        );
        assert!(output.0.ends_with(b"\x1b[?1049l"));
        let restored = output.0.len();
        screen.leave(&mut output).unwrap();
        assert_eq!(output.0.len(), restored);
    }

    #[test]
    fn keyboard_modes_are_balanced_and_stop_is_idempotent() {
        let mut modes = InputModes::default();
        let mut output = Vec::new();
        modes.enable(&mut output).unwrap();
        modes.stop(&mut output).unwrap();
        let stopped = output.clone();
        modes.stop(&mut output).unwrap();
        assert_eq!(output, stopped);
        let encoded = String::from_utf8(output).unwrap();
        assert!(encoded.starts_with("\x1b[>13u"));
        assert_eq!(encoded.matches("\x1b[<1u").count(), 1);
        assert!(!encoded.contains("\x1b[<u"));
    }

    #[test]
    fn partial_startup_is_restored() {
        const PUSH: &[u8] = b"\x1b[>13u";
        for capacity in [0, PUSH.len()] {
            let mut modes = InputModes::default();
            let mut limited = io::Cursor::new(vec![0; capacity].into_boxed_slice());
            assert!(modes.enable(&mut limited).is_err());
            let mut cleanup = Vec::new();
            modes.stop(&mut cleanup).unwrap();
            let encoded = String::from_utf8(cleanup).unwrap();
            assert!(encoded.contains("\x1b[>4;0m"));
            let pops: Vec<_> = encoded
                .split('\x1b')
                .filter(|part| part.starts_with("[<"))
                .collect();
            let expected: &[_] = if capacity == 0 { &[] } else { &["[<1u"] };
            assert_eq!(pops, expected, "output capacity: {capacity}");
            assert!(!modes.active);
        }
    }
}
