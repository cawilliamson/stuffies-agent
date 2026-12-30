//! logs the key events a real terminal delivers to a file, so what it sends can be read
//! back without watching the screen.
#![expect(clippy::expect_used, reason = "tests assert by panicking")]
use crossterm::event::{EventStream, KeyboardEnhancementFlags, PushKeyboardEnhancementFlags};
use futures_util::StreamExt as _;
use std::io::Write as _;

#[tokio::main]
async fn main() {
    let path = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "/tmp/shiftprobe.log".to_owned());
    let mut file = std::fs::File::create(&path).expect("log file");

    crossterm::terminal::enable_raw_mode().expect("raw mode");
    let pushed = crossterm::execute!(
        std::io::stdout(),
        PushKeyboardEnhancementFlags(
            KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                | KeyboardEnhancementFlags::REPORT_EVENT_TYPES
                | KeyboardEnhancementFlags::REPORT_ALTERNATE_KEYS
        )
    )
    .is_ok();
    writeln!(file, "pushed={pushed}").unwrap_or(());

    let mut stream = EventStream::new();
    let deadline = tokio::time::Instant::now()
        .checked_add(std::time::Duration::from_secs(25))
        .expect("deadline");
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(Ok(event))) =
            tokio::time::timeout(std::time::Duration::from_millis(200), stream.next()).await
        {
            writeln!(file, "{event:?}").unwrap_or(());
            file.flush().unwrap_or(());
        }
    }

    crossterm::execute!(
        std::io::stdout(),
        crossterm::event::PopKeyboardEnhancementFlags
    )
    .unwrap_or(());
    crossterm::terminal::disable_raw_mode().unwrap_or(());
}
