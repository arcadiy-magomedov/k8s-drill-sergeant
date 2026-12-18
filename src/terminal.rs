use anyhow::{bail, Result};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};

pub fn shell_rc(workspace: &Path) -> Result<std::path::PathBuf> {
    let path = workspace.join(".kds-bashrc");
    std::fs::write(
        &path,
        include_str!("../assets/shell.bash").replace("\r\n", "\n"),
    )?;
    Ok(path)
}

pub fn child_path() -> Result<std::ffi::OsString> {
    let executable = std::env::current_exe()?;
    let directory = executable
        .parent()
        .ok_or_else(|| anyhow::anyhow!("Cannot locate the trainer executable directory"))?;
    let inherited = std::env::var_os("PATH")
        .ok_or_else(|| anyhow::anyhow!("PATH is missing; the lab shell cannot locate its tools"))?;
    Ok(std::env::join_paths(
        std::iter::once(directory.to_path_buf()).chain(std::env::split_paths(&inherited)),
    )?)
}

pub struct Shell {
    master: Box<dyn MasterPty + Send>,
    writer: Box<dyn Write + Send>,
    child: Box<dyn Child + Send + Sync>,
    parser: Arc<Mutex<vt100::Parser>>,
    reader_error: Arc<Mutex<Option<String>>>,
    size: (u16, u16),
}

impl Shell {
    pub fn spawn(
        workspace: &Path,
        environment: &[(String, String)],
        rows: u16,
        cols: u16,
    ) -> Result<Self> {
        if cfg!(windows) {
            bail!("The interactive lab shell runs inside WSL/Linux. From Windows use `wsl`, then run kds there.");
        }
        let rows = rows.max(2);
        let cols = cols.max(10);
        let pair = native_pty_system().openpty(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })?;
        let mut command = CommandBuilder::new("/bin/bash");
        command.arg("--noprofile");
        command.arg("--rcfile");
        command.arg(shell_rc(workspace)?);
        command.arg("-i");
        command.cwd(workspace);
        command.env("TERM", "xterm-256color");
        command.env("KDS_WORKSPACE", workspace);
        command.env("PS1", "\\[\\e[36m\\]ckad:\\w\\$ \\[\\e[0m\\]");
        command.env("HISTFILE", workspace.join(".bash_history"));
        for (key, value) in environment {
            command.env(key, value);
        }
        command.env("PATH", child_path()?);
        let child = pair.slave.spawn_command(command)?;
        drop(pair.slave);
        let writer = pair.master.take_writer()?;
        let mut reader = pair.master.try_clone_reader()?;
        let parser = Arc::new(Mutex::new(vt100::Parser::new(rows, cols, 1000)));
        let shared = parser.clone();
        let reader_error = Arc::new(Mutex::new(None));
        let shared_error = reader_error.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 8192];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => match shared.lock() {
                        Ok(mut parser) => parser.process(&buf[..n]),
                        Err(_) => {
                            if let Ok(mut error) = shared_error.lock() {
                                *error = Some("Terminal parser lock was poisoned".into());
                            }
                            break;
                        }
                    },
                    Err(error) => {
                        if let Ok(mut state) = shared_error.lock() {
                            *state = Some(format!("Terminal reader: {error}"));
                        }
                        break;
                    }
                }
            }
        });
        Ok(Self {
            master: pair.master,
            writer,
            child,
            parser,
            reader_error,
            size: (rows, cols),
        })
    }

    pub fn resize(&mut self, rows: u16, cols: u16) -> Result<()> {
        let size = (rows.max(2), cols.max(10));
        if self.size == size {
            return Ok(());
        }
        self.master.resize(PtySize {
            rows: size.0,
            cols: size.1,
            pixel_width: 0,
            pixel_height: 0,
        })?;
        self.parser
            .lock()
            .map_err(|_| anyhow::anyhow!("Terminal parser lock was poisoned"))?
            .set_size(size.0, size.1);
        self.size = size;
        Ok(())
    }

    pub fn screen(&self) -> Result<vt100::Screen> {
        Ok(self
            .parser
            .lock()
            .map_err(|_| anyhow::anyhow!("Terminal parser lock was poisoned"))?
            .screen()
            .clone())
    }

    pub fn write(&mut self, bytes: &[u8]) -> Result<()> {
        self.writer.write_all(bytes)?;
        self.writer.flush()?;
        Ok(())
    }

    pub fn key(&mut self, key: KeyEvent) -> Result<()> {
        let mut bytes = key_bytes(key);
        if self.screen()?.application_cursor()
            && matches!(
                key.code,
                KeyCode::Up | KeyCode::Down | KeyCode::Left | KeyCode::Right
            )
        {
            bytes[1] = b'O';
        }
        self.write(&bytes)
    }

    pub fn paste(&mut self, text: &str) -> Result<()> {
        if self.screen()?.bracketed_paste() {
            self.write(b"\x1b[200~")?;
            self.write(text.as_bytes())?;
            self.write(b"\x1b[201~")
        } else {
            self.write(text.as_bytes())
        }
    }

    pub fn exited(&mut self) -> Result<bool> {
        Ok(self.child.try_wait()?.is_some())
    }

    pub fn error(&self) -> Result<Option<String>> {
        Ok(self
            .reader_error
            .lock()
            .map_err(|_| anyhow::anyhow!("Terminal error lock was poisoned"))?
            .clone())
    }
}

impl Drop for Shell {
    fn drop(&mut self) {
        match self.child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) => {}
            Err(error) => eprintln!("Cannot inspect the lab shell during cleanup: {error}"),
        }
        if let Err(error) = self.child.kill() {
            eprintln!("Could not stop the lab shell: {error}");
        }
        if let Err(error) = self.child.wait() {
            eprintln!("Could not reap the lab shell: {error}");
        }
    }
}

pub fn key_bytes(key: KeyEvent) -> Vec<u8> {
    let mut bytes = match key.code {
        KeyCode::Char(c) if key.modifiers.contains(KeyModifiers::CONTROL) => {
            let lower = c.to_ascii_lowercase();
            if ('@'..='_').contains(&c) {
                vec![(c as u8) & 0x1f]
            } else if lower.is_ascii_lowercase() {
                vec![(lower as u8) - b'a' + 1]
            } else if c == ' ' {
                vec![0]
            } else {
                c.to_string().into_bytes()
            }
        }
        KeyCode::Char(c) => c.to_string().into_bytes(),
        KeyCode::Enter => vec![b'\r'],
        KeyCode::Backspace => vec![0x7f],
        KeyCode::Tab => vec![b'\t'],
        KeyCode::BackTab => b"\x1b[Z".to_vec(),
        KeyCode::Esc => vec![0x1b],
        KeyCode::Up => b"\x1b[A".to_vec(),
        KeyCode::Down => b"\x1b[B".to_vec(),
        KeyCode::Right => b"\x1b[C".to_vec(),
        KeyCode::Left => b"\x1b[D".to_vec(),
        KeyCode::Home => b"\x1b[H".to_vec(),
        KeyCode::End => b"\x1b[F".to_vec(),
        KeyCode::Delete => b"\x1b[3~".to_vec(),
        KeyCode::Insert => b"\x1b[2~".to_vec(),
        KeyCode::PageUp => b"\x1b[5~".to_vec(),
        KeyCode::PageDown => b"\x1b[6~".to_vec(),
        _ => vec![],
    };
    if key.modifiers.contains(KeyModifiers::ALT) && key.code != KeyCode::Esc {
        bytes.insert(0, 0x1b);
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editing_and_control_keys_are_forwarded_to_real_shell_programs() {
        assert_eq!(
            key_bytes(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            vec![3]
        );
        assert_eq!(
            key_bytes(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE)),
            b"\x1b[A"
        );
        assert_eq!(
            key_bytes(KeyEvent::new(KeyCode::Char('é'), KeyModifiers::NONE)),
            "é".as_bytes()
        );
    }

    #[test]
    #[cfg(unix)]
    fn real_pty_executes_commands_and_resizes() {
        let temp = tempfile::tempdir().unwrap();
        let mut shell = Shell::spawn(temp.path(), &[], 12, 70).unwrap();
        shell.write(b"printf '\\nKDS_''PTY_OK\\n'\r").unwrap();
        let start = std::time::Instant::now();
        while !shell.screen().unwrap().contents().contains("KDS_PTY_OK")
            && start.elapsed().as_secs() < 5
        {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(shell.screen().unwrap().contents().contains("KDS_PTY_OK"));
        shell.resize(20, 90).unwrap();
        assert_eq!(shell.screen().unwrap().size(), (20, 90));
    }
}
