#![cfg(all(unix, feature = "event-stream"))]

use std::time::Duration;
use std::{
    fs::File,
    io::{self, Write},
};

use crossterm::event::{Event, EventStream, KeyCode, KeyEvent, KeyModifiers};
use futures::StreamExt;
use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
use rustix::stdio::dup2_stdin;
use rustix::termios::{LocalModes, OptionalActions, SpecialCodeIndex, tcgetattr, tcsetattr};

#[tokio::test(flavor = "current_thread")]
async fn event_stream_reports_dead_stdin_and_terminates() -> io::Result<()> {
    let controller = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY)?;
    grantpt(&controller)?;
    unlockpt(&controller)?;
    let path = ptsname(&controller, Vec::new())?.into_string().unwrap();
    let terminal = File::options().read(true).write(true).open(path)?;
    let mut termios = tcgetattr(&terminal)?;
    termios.local_modes.insert(LocalModes::ICANON);
    termios.special_codes[SpecialCodeIndex::VEOF] = 4;
    tcsetattr(&terminal, OptionalActions::Now, &termios)?;
    dup2_stdin(&terminal)?;
    drop(terminal);

    let mut stream = EventStream::new();
    let mut controller = File::from(controller);
    controller.write_all(b"\x04q\n")?;
    for code in [KeyCode::Char('q'), KeyCode::Enter] {
        let event = tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .expect("canonical input never reached the stream")
            .expect("Ctrl-D must not end a live stream")?;
        assert_eq!(event, Event::Key(KeyEvent::new(code, KeyModifiers::NONE)));
    }
    // Wait in a task, which is only polled again if the stream wakes it.
    let waiting = tokio::spawn(async move { (stream.next().await, stream) });
    tokio::time::sleep(Duration::from_millis(50)).await;
    drop(controller);

    let (result, mut stream) = tokio::time::timeout(Duration::from_secs(2), waiting)
        .await
        .expect("EventStream did not wake its task when stdin closed")?;
    let error = result
        .expect("EventStream terminated without reporting the closed stdin")
        .expect_err("EventStream unexpectedly yielded an event");
    assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);

    let result = tokio::time::timeout(Duration::from_millis(100), stream.next())
        .await
        .expect("EventStream did not terminate after reporting the error");
    assert!(result.is_none());

    Ok(())
}
