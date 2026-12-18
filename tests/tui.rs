#[cfg(unix)]
#[test]
fn actual_tui_switches_views_scrolls_help_and_exits_cleanly_through_a_pty() {
    use portable_pty::{native_pty_system, CommandBuilder, PtySize};
    use std::io::{Read, Write};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    let temp = tempfile::tempdir().unwrap();
    let pair = native_pty_system()
        .openpty(PtySize {
            rows: 24,
            cols: 90,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
    let mut command = CommandBuilder::new(env!("CARGO_BIN_EXE_kds"));
    command.args(["--data-dir", temp.path().to_str().unwrap(), "tui"]);
    command.env("TERM", "xterm-256color");
    let mut child = pair.slave.spawn_command(command).unwrap();
    drop(pair.slave);
    let mut writer = pair.master.take_writer().unwrap();
    let mut reader = pair.master.try_clone_reader().unwrap();
    let output = Arc::new(Mutex::new(vt100::Parser::new(24, 90, 0)));
    let shared = output.clone();
    let reader_thread = std::thread::spawn(move || {
        let mut buf = [0; 8192];
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => shared.lock().unwrap().process(&buf[..n]),
            }
        }
    });
    let wait_for = |needle: &str| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if output.lock().unwrap().screen().contents().contains(needle) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(30));
        }
        false
    };
    let theory_seen = wait_for("adversarially reviewed");
    writer.write_all(b"\x1bOQ").unwrap();
    writer.flush().unwrap();
    let drill_seen = wait_for("Muscle memory");
    writer.write_all(b"\x1b[19~").unwrap();
    writer.flush().unwrap();
    let help_seen = wait_for("Controls and boundaries");
    let initial_help = output.lock().unwrap().screen().contents();
    writer.write_all(b"\x1b[6~\x1b[6~").unwrap();
    writer.flush().unwrap();
    let scrolled_help_seen = wait_for("EXAM MODE");
    let screenshot = output.lock().unwrap().screen().contents();
    writer.write_all(b"\x1b[21~").unwrap();
    writer.flush().unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= deadline {
            child.kill().unwrap();
            panic!("The TUI did not respond to F10");
        }
        std::thread::sleep(Duration::from_millis(30));
    };
    drop(writer);
    drop(pair.master);
    reader_thread.join().unwrap();
    assert!(status.success(), "{screenshot}");
    assert!(theory_seen, "{screenshot}");
    assert!(drill_seen, "{screenshot}");
    assert!(help_seen, "{screenshot}");
    assert!(!initial_help.contains("EXAM MODE"), "{initial_help}");
    assert!(scrolled_help_seen, "{screenshot}");
}
