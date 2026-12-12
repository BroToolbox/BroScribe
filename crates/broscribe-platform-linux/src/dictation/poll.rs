use std::io;
use std::os::fd::{AsRawFd, FromRawFd as _, OwnedFd, RawFd};
use std::time::Instant;

pub fn pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [-1; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

pub fn wake(writer: &OwnedFd) {
    loop {
        if unsafe { libc::write(writer.as_raw_fd(), [1u8].as_ptr().cast(), 1) } >= 0
            || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted
        {
            return;
        }
    }
}

pub fn drain(reader: &OwnedFd) -> bool {
    let mut bytes = [0u8; 128];
    loop {
        match unsafe { libc::read(reader.as_raw_fd(), bytes.as_mut_ptr().cast(), bytes.len()) } {
            0 => return false,
            -1 => match io::Error::last_os_error().kind() {
                io::ErrorKind::Interrupted => continue,
                io::ErrorKind::WouldBlock => return true,
                _ => return false,
            },
            _ => {}
        }
    }
}

pub fn wait(
    fd: RawFd,
    events: libc::c_short,
    wake: Option<&OwnedFd>,
    deadline: Option<Instant>,
) -> io::Result<(libc::c_short, bool)> {
    let mut fds = [
        libc::pollfd {
            fd,
            events,
            revents: 0,
        },
        libc::pollfd {
            fd: wake.map_or(-1, AsRawFd::as_raw_fd),
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    loop {
        let timeout = deadline.map_or(-1, |at| {
            let duration = at.saturating_duration_since(Instant::now());
            (duration.as_nanos().div_ceil(1_000_000)).min(i32::MAX as u128) as i32
        });
        if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) } >= 0 {
            return Ok((fds[0].revents, fds[1].revents != 0));
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}
