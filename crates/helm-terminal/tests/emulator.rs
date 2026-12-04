//! The libghostty emulator against what a shell and a TUI program send.

use helm_terminal::GhosttyEmulator;
use nsh_base::{
    TerminalColor, TerminalEmulator, TerminalEmulatorEvent, TerminalSize,
};

/// An emulator of `cols` × `rows` with 100 lines of scrollback.
fn emulator(cols: u16, rows: u16) -> GhosttyEmulator {
    GhosttyEmulator::new(TerminalSize::new(cols, rows), 100)
        .expect("test setup failed")
}

#[test]
fn colors_bold_and_wide_characters() {
    let mut term = emulator(40, 5);
    term.feed(
        "\x1b[1;32m➜\x1b[0m \x1b[38;2;10;20;30mhelm\x1b[0m 中文".as_bytes(),
    );

    let line = term.line(0);
    assert_eq!(line.text(), "➜ helm 中文");
    assert!(line.runs[0].style.bold);
    assert_eq!(line.runs[0].style.fg, Some(TerminalColor::Indexed(2)));
    let helm = line.runs.iter().find(|run| run.text == "helm").unwrap();
    assert_eq!(helm.style.fg, Some(TerminalColor::Rgb(10, 20, 30)));
    // Two wide characters take four cells.
    assert_eq!(term.cursor().unwrap().col, 11);
}

#[test]
fn title_bell_and_replies() {
    let mut term = emulator(20, 4);
    // Set the title, ring, then ask where the cursor is (DSR 6).
    term.feed(b"\x1b]2;cargo test\x07ab\x07\x1b[6n");
    let events = term.take_events();
    assert!(
        events.contains(&TerminalEmulatorEvent::Title("cargo test".into()))
    );
    assert!(events.contains(&TerminalEmulatorEvent::Bell));
    assert!(
        events.contains(&TerminalEmulatorEvent::Reply(b"\x1b[1;3R".to_vec()))
    );
    assert!(term.take_events().is_empty());
}

#[test]
fn scrollback_keeps_lines_above_the_screen() {
    let mut term = emulator(20, 3);
    for index in 0..10 {
        term.feed(format!("line {index}\r\n").as_bytes());
    }
    // Ten written lines plus the empty one the cursor sits on.
    assert_eq!(term.line_count(), 11);
    assert_eq!(term.line(0).text(), "line 0");
    assert_eq!(term.line(9).text(), "line 9");
    assert_eq!(term.line(10).text(), "");
    assert_eq!(term.line(99).text(), "");
}

#[test]
fn alternate_screen_modes_and_cursor() {
    let mut term = emulator(20, 4);
    term.feed(b"shell prompt");
    // A TUI: alternate screen, application cursor keys, bracketed paste,
    // hidden cursor.
    term.feed(b"\x1b[?1049h\x1b[?1h\x1b[?2004h\x1b[?25l\x1b[2;3Hvim");
    assert!(term.modes().application_cursor);
    assert!(term.modes().bracketed_paste);
    assert!(term.cursor().is_none());
    assert_eq!(term.cursor_position().row, 1);
    assert_eq!(term.line(1).text(), "  vim");

    // Leaving it restores the shell's screen.
    term.feed(b"\x1b[?1049l\x1b[?25h");
    assert_eq!(term.line(0).text(), "shell prompt");
    assert!(term.cursor().is_some());
}

#[test]
fn resize_reflows_into_the_new_width() {
    let mut term = emulator(10, 3);
    term.feed(b"0123456789abcdef");
    term.resize(TerminalSize::new(20, 3));
    assert_eq!(term.line(0).text(), "0123456789abcdef");
}
