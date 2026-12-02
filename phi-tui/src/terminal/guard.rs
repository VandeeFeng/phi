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

pub struct TerminalGuard {
    input: InputModes,
    alternate: AlternateScreen,
    title_pushed: bool,
    suspended: bool,
}

#[derive(Default)]
struct InputModes {
    active: bool,
    keyboard_pushed: bool,
}

#[derive(Default)]
struct AlternateScreen {
    active: bool,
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

    /// Restores input reporting while keeping raw mode active until final cleanup.
    pub fn stop_input(&mut self) -> anyhow::Result<()> {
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
        execute!(output, EnterAlternateScreen, EnableMouseCapture, Hide)
    }

    fn leave(&mut self, output: &mut impl io::Write) -> io::Result<()> {
        if !self.active {
            return Ok(());
        }
        let mouse = execute!(output, EndSynchronizedUpdate, DisableMouseCapture);
        let screen = execute!(output, LeaveAlternateScreen);
        mouse.and(screen)?;
        self.active = false;
        Ok(())
    }
}

impl InputModes {
    fn enable(&mut self, output: &mut impl io::Write) -> io::Result<()> {
        let flags = KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
            | KeyboardEnhancementFlags::REPORT_ALTERNATE_KEYS
            | KeyboardEnhancementFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES;
        self.active = true;
        self.keyboard_pushed = execute!(output, PushKeyboardEnhancementFlags(flags)).is_ok();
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
        if self.keyboard_pushed {
            execute!(output, PopKeyboardEnhancementFlags)?;
            self.keyboard_pushed = false;
        }
        self.active = false;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alternate_screen_balances_mouse_reporting_and_restores_after_partial_entry() {
        let mut screen = AlternateScreen::default();
        let mut output = Vec::new();
        screen.enter(&mut output).unwrap();
        screen.enter(&mut output).unwrap();
        screen.leave(&mut output).unwrap();
        screen.leave(&mut output).unwrap();
        let encoded = String::from_utf8(output).unwrap();
        assert_eq!(encoded.matches("\x1b[?1049h").count(), 1);
        assert_eq!(encoded.matches("\x1b[?1049l").count(), 1);
        assert!(encoded.find("\x1b[?1006h").unwrap() < encoded.find("\x1b[?1006l").unwrap());
        assert!(encoded.find("\x1b[?1006l").unwrap() < encoded.find("\x1b[?1049l").unwrap());

        let mut limited = io::Cursor::new([0_u8; b"\x1b[?1049h".len()]);
        assert!(screen.enter(&mut limited).is_err());
        let mut cleanup = Vec::new();
        screen.leave(&mut cleanup).unwrap();
        assert!(cleanup.ends_with(b"\x1b[?1049l"));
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
    fn partial_startup_keeps_enough_state_to_restore_keyboard_modes() {
        let mut modes = InputModes::default();
        let mut limited_output = io::Cursor::new([0_u8; b"\x1b[>13u".len()]);
        assert!(modes.enable(&mut limited_output).is_err());
        assert!(modes.active);
        assert!(modes.keyboard_pushed);
        let mut cleanup = Vec::new();
        modes.stop(&mut cleanup).unwrap();
        assert!(String::from_utf8(cleanup).unwrap().contains("\x1b[<1u"));
        assert!(!modes.active);
    }

    #[test]
    fn failed_keyboard_push_does_not_pop_the_callers_modes() {
        let mut modes = InputModes {
            active: true,
            keyboard_pushed: false,
        };
        let mut output = Vec::new();
        modes.stop(&mut output).unwrap();
        let encoded = String::from_utf8(output).unwrap();
        assert!(!encoded.contains("\x1b[<"));
        assert!(encoded.contains("\x1b[>4;0m"));
    }
}
