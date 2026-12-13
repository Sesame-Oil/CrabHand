//! Unix pseudo-terminals for the web workbench. Keep browser terminal I/O separate from the
//! agent's shell tool so user-entered terminal output is not part of the model transcript.

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, VecDeque},
    fs::File,
    io::{Read, Write},
    os::fd::{AsRawFd, FromRawFd},
    path::Path,
    process::Stdio,
    sync::{Arc, Mutex},
};
use tokio::{io::unix::AsyncFd, process::Command, sync::mpsc};

const OUTPUT_CHUNKS: usize = 256;

#[derive(Clone, Default)]
pub struct Terminals(Arc<Mutex<BTreeMap<String, Terminal>>>);

struct Terminal {
    control: mpsc::Sender<Control>,
    buffer: Arc<Mutex<Buffer>>,
}

#[derive(Default)]
struct Buffer {
    sequence: u64,
    chunks: VecDeque<(u64, String)>,
    exited: bool,
    code: Option<i32>,
}

pub enum Control {
    Send(String),
    Resize(u16, u16),
    Stop,
}

impl Terminals {
    pub fn list(&self) -> Value {
        let entries = self.0.lock().unwrap();
        let rows: Vec<_> = entries
            .iter()
            .map(|(id, terminal)| {
                let buffer = terminal.buffer.lock().unwrap();
                json!({"id":id,"running":!buffer.exited,"exit_code":buffer.code})
            })
            .collect();
        json!({"terminals":rows})
    }

    pub fn running(&self) -> bool {
        self.0
            .lock()
            .unwrap()
            .values()
            .any(|terminal| !terminal.buffer.lock().unwrap().exited)
    }

    pub fn read(&self, id: &str, after: u64) -> Result<Value> {
        let terms = self.0.lock().unwrap();
        let terminal = terms.get(id).context("unknown terminal")?;
        let buffer = terminal.buffer.lock().unwrap();
        let output: String = buffer
            .chunks
            .iter()
            .filter(|(sequence, _)| *sequence > after)
            .map(|(_, text)| text.as_str())
            .collect();
        Ok(
            json!({"text":output,"after":buffer.sequence,"running":!buffer.exited,"exit_code":buffer.code}),
        )
    }

    pub fn tell(&self, id: &str, command: Control) -> Result<()> {
        let terms = self.0.lock().unwrap();
        let terminal = terms.get(id).context("unknown terminal")?;
        terminal
            .control
            .try_send(command)
            .context("terminal has exited or its input is full")
    }

    pub fn start(&self, cwd: &Path, cols: u16, rows: u16) -> Result<String> {
        let mut terms = self.0.lock().unwrap();
        terms.retain(|_, term| !term.buffer.lock().unwrap().exited);
        ensure!(terms.len() < 12, "close a terminal before opening another");
        let (master, slave) = open(cols, rows)?;
        let size = std::env::var_os("SHELL")
            .filter(|shell| !shell.is_empty())
            .unwrap_or_else(|| "/bin/bash".into());
        let mut command = Command::new(size);
        command
            .arg("-i")
            .current_dir(cwd)
            .stdin(Stdio::from(slave.try_clone()?))
            .stdout(Stdio::from(slave.try_clone()?))
            .stderr(Stdio::from(slave))
            .env("TERM", "xterm-256color")
            .env("COLORTERM", "truecolor")
            .kill_on_drop(true);
        // The child needs its own terminal session for job control and terminal-generated signals.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        // AsyncFd owns the master descriptor and this is its only registration.
        let io = unsafe { AsyncFd::register(master) }.context("register pseudo-terminal")?;
        let child = command.spawn().context("start terminal shell")?;
        let (control, receive) = mpsc::channel(32);
        let id = uuid::Uuid::new_v4().simple().to_string();
        let buffer = Arc::new(Mutex::new(Buffer::default()));
        tokio::spawn(drive(io, child, receive, buffer.clone()));
        terms.insert(id.clone(), Terminal { control, buffer });
        Ok(id)
    }
}

fn winsize(cols: u16, rows: u16) -> libc::winsize {
    libc::winsize {
        ws_col: cols.clamp(10, 500),
        ws_row: rows.clamp(4, 250),
        ws_xpixel: 0,
        ws_ypixel: 0,
    }
}

fn open(cols: u16, rows: u16) -> Result<(File, File)> {
    let mut master = -1;
    let mut slave = -1;
    let mut size = winsize(cols, rows);
    // openpty initializes both descriptors, and ownership transfers to the File handles below.
    let opened = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::addr_of_mut!(size),
        )
    };
    if opened < 0 {
        return Err(std::io::Error::last_os_error()).context("open pseudo-terminal");
    }
    let (master, slave) = unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };
    for file in [&master, &slave] {
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return Err(std::io::Error::last_os_error())
                .context("configure pseudo-terminal descriptor");
        }
    }
    if unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) } < 0 {
        return Err(std::io::Error::last_os_error()).context("set pseudo-terminal non-blocking");
    }
    Ok((master, slave))
}

async fn drive(
    io: AsyncFd<File>,
    mut child: tokio::process::Child,
    mut receive: mpsc::Receiver<Control>,
    buffer: Arc<Mutex<Buffer>>,
) {
    let pid = child.id();
    let mut bytes = [0u8; 1024];
    let status = loop {
        tokio::select! {
            ready = io.readable() => {
                let Ok(mut ready) = ready else { break None; };
                match ready.try_io(|io| io.get_ref().read(&mut bytes)) {
                    Ok(Ok(0)) => break child.wait().await.ok(),
                    Ok(Ok(count)) => {
                        let mut output = buffer.lock().unwrap();
                        output.sequence += 1;
                        let seq = output.sequence;
                        output.chunks.push_back((seq, String::from_utf8_lossy(&bytes[..count]).into_owned()));
                        if output.chunks.len() > OUTPUT_CHUNKS { output.chunks.pop_front(); }
                    }
                    Ok(Err(error)) if error.raw_os_error() == Some(libc::EIO) => break child.wait().await.ok(),
                    Ok(Err(_)) => break None,
                    Err(_) => (),
                }
            }
            event = receive.recv() => match event {
                Some(Control::Send(text)) => {
                    if !matches!(
                        tokio::time::timeout(std::time::Duration::from_millis(500), send(&io, &text)).await,
                        Ok(Ok(()))
                    ) {
                        break None;
                    }
                }
                Some(Control::Resize(cols, rows)) => {
                    let size = winsize(cols, rows);
                    // The master descriptor refers to this terminal throughout the driver.
                    unsafe { libc::ioctl(io.as_raw_fd(), libc::TIOCSWINSZ, &size); }
                }
                Some(Control::Stop) | None => break None,
            }
        }
    };
    let code = if let Some(status) = status {
        status.code()
    } else {
        if let Some(pid) = pid {
            // The shell created its own session and process group before exec.
            unsafe {
                libc::kill(-(pid as i32), libc::SIGHUP);
            }
        }
        let _ = child.start_kill();
        child.wait().await.ok().and_then(|status| status.code())
    };
    let mut buffer = buffer.lock().unwrap();
    buffer.code = code;
    buffer.exited = true;
}

async fn send(io: &AsyncFd<File>, text: &str) -> std::io::Result<()> {
    let mut data = text.as_bytes();
    while !data.is_empty() {
        let mut fd = io.writable().await?;
        match fd.try_io(|io| io.get_ref().write(data)) {
            Ok(Ok(0)) => return Err(std::io::ErrorKind::WriteZero.into()),
            Ok(Ok(count)) => data = &data[count..],
            Ok(Err(error)) => return Err(error),
            Err(_) => (),
        }
    }
    Ok(())
}
