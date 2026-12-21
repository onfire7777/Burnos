//! A controlling terminal for a single reviewed process. Follow the
//! session and UTF-8 setup in Alacritty's tty/unix.rs. Keep BurnOS's own
//! cancellation, exact argv, limited child environment and exit owner.
use super::Process;
use rustix_openpty::{
    openpty,
    rustix::termios::{self, InputModes, LocalModes, OptionalActions, Winsize},
};
use std::{
    fs::File,
    io,
    os::unix::process::CommandExt,
    process::{Command, Stdio},
};

pub(crate) type Session = Process;

pub(crate) fn launch(
    mut command: Command,
    columns: u16,
    rows: u16,
) -> io::Result<(Session, File, File)> {
    let dimensions = Winsize {
        ws_col: columns,
        ws_row: rows,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let pair = openpty(None, Some(&dimensions))?;
    let mut attrs = termios::tcgetattr(&pair.user)?;
    attrs.input_modes.insert(InputModes::IUTF8);
    // A line reader can still print the answer. Avoid an unsolicited
    // second copy of every utterance in the terminal transcript.
    attrs.local_modes.remove(LocalModes::ECHO);
    termios::tcsetattr(&pair.user, OptionalActions::Now, &attrs)?;
    let out = File::from(pair.controller);
    let input = out.try_clone()?;
    command
        .stdin(Stdio::from(pair.user.try_clone()?))
        .stdout(Stdio::from(pair.user.try_clone()?))
        .stderr(Stdio::from(pair.user));
    // SAFETY: std has installed our PTY as descriptor 0 before the closure.
    // Only async-signal-safe, non-allocating setup is permitted in the child.
    // setsid makes it process-group leader for Process::close_group.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY.into(), 0) != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = command.spawn()?;
    Ok((
        Process {
            child,
            reaped: false,
        },
        out,
        input,
    ))
}
