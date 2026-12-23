//! A connection to a socket in a slot's run folder, whose listener is told what to do with a VM, is handed
//! open devices, and hears what the user types and copies.
//!
//! The run folder is QEMU's, or `guesthouse-vmm`'s, to write in, so a guest that has taken it over could
//! make a name there a link to another slot's socket. The socket itself is opened first, following no
//! link in its place, and then connected to. Its listener has to run as this user, whom the app starts
//! both of them as. A file in there that the app reads or writes is opened with the same care.

use rustix::fs::{FileType, Mode, OFlags, fstat, open};
use rustix::net::{
    AddressFamily, SocketAddrUnix, SocketFlags, SocketType, connect as connect_to, socket_with,
};
use rustix::process::{Uid, geteuid};
use std::fs::File;
use std::io::{self, ErrorKind};
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::UnixStream;
use std::path::Path;

/// What to do about a listener whose queue of connections is full.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Full {
    Wait,
    Refuse,
}

/// A connection to `socket`, and the pid of its listener: the process that started listening, which keeps
/// it if it then runs another program.
pub fn connect(socket: &Path, full: Full) -> io::Result<(UnixStream, u32)> {
    connect_as(socket, full, geteuid())
}

/// The same, for a listener that has to run as `uid`.
pub(crate) fn connect_as(socket: &Path, full: Full, uid: Uid) -> io::Result<(UnixStream, u32)> {
    let found = open(socket, OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty())?;
    if FileType::from_raw_mode(fstat(&found)?.st_mode) != FileType::Socket {
        let why = format!("{} is not a socket", socket.display());
        return Err(io::Error::new(ErrorKind::ConnectionRefused, why));
    }
    let waits = if full == Full::Refuse { SocketFlags::NONBLOCK } else { SocketFlags::empty() };
    let fd = socket_with(AddressFamily::UNIX, SocketType::STREAM, SocketFlags::CLOEXEC | waits, None)?;
    connect_to(&fd, &SocketAddrUnix::new(format!("/proc/self/fd/{}", found.as_raw_fd()))?)?;
    let stream = UnixStream::from(fd);
    let peer = rustix::net::sockopt::socket_peercred(&stream)?;
    check_user(peer.uid, uid)?;
    stream.set_nonblocking(false)?;
    Ok((stream, peer.pid.as_raw_nonzero().get().unsigned_abs()))
}

fn check_user(peer: Uid, wanted: Uid) -> io::Result<()> {
    if peer == wanted {
        return Ok(());
    }
    let (peer, wanted) = (peer.as_raw(), wanted.as_raw());
    let why = format!("the socket's peer UID {peer} is not {wanted}, whom the VM runs as");
    Err(io::Error::new(ErrorKind::PermissionDenied, why))
}

/// A regular file in the run folder, to read and write, and never one that a link in its place leads to.
pub fn open_file(path: &Path) -> io::Result<File> {
    // A pipe there would be waited for.
    let flags = OFlags::RDWR | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC;
    let file = File::from(open(path, flags, Mode::empty())?);
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(ErrorKind::InvalidInput, format!("{} is not a file", path.display())));
    }
    Ok(file)
}

/// Whether some process of this user's listens on this socket, however busy it is. A file left by one
/// that has gone has nobody.
pub(crate) fn listens(socket: &Path) -> bool {
    match connect(socket, Full::Refuse) {
        Ok(_) => true,
        Err(error) => error.kind() == ErrorKind::WouldBlock,
    }
}

/// Whether there is a socket at this name, with a listener or not. A link to one is none.
pub(crate) fn is_there(socket: &Path) -> bool {
    socket.symlink_metadata().is_ok_and(|found| found.file_type().is_socket())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Scratch;
    use std::os::unix::fs::symlink;
    use std::os::unix::net::UnixListener;

    #[test]
    fn a_link_to_a_socket_is_not_that_socket() {
        let scratch = Scratch::new();
        let (theirs, link) = (scratch.path("theirs.sock"), scratch.path("qmp.sock"));
        let listener = UnixListener::bind(&theirs).unwrap();
        listener.set_nonblocking(true).unwrap();
        symlink(&theirs, &link).unwrap();
        for full in [Full::Wait, Full::Refuse] {
            assert_eq!(connect(&link, full).unwrap_err().kind(), ErrorKind::ConnectionRefused);
        }
        assert!(!listens(&link) && !is_there(&link));
        assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock, "it heard nothing");

        assert!(listens(&theirs) && is_there(&theirs));
        assert_eq!(connect(&theirs, Full::Wait).unwrap().1, std::process::id());
    }

    /// What is typed and copied goes to this VM alone, and so does a plugin's or the screen's connection.
    #[test]
    fn a_link_in_an_input_s_or_a_screen_s_place_leads_nothing_to_another_vm() {
        let scratch = Scratch::new();
        let theirs = scratch.path("theirs.sock");
        let listener = UnixListener::bind(&theirs).unwrap();
        listener.set_nonblocking(true).unwrap();
        let link = scratch.path("input.sock");
        symlink(&theirs, &link).unwrap();
        assert!(crate::input::Guest::connect(&link).is_err());
        assert!(crate::forwarded_input::ForwardedInput::connect(&link).is_err());
        assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock, "it heard nothing");
        assert!(crate::input::Guest::connect(&theirs).is_ok(), "the socket itself is");
    }

    #[test]
    fn a_file_is_opened_only_where_it_is_and_only_if_it_is_one() {
        let scratch = Scratch::new();
        let theirs = scratch.write("theirs.display", "page");
        let (link, socket) = (scratch.path("show.display"), scratch.path("show.sock"));
        symlink(&theirs, &link).unwrap();
        let _listener = UnixListener::bind(&socket).unwrap();
        let pipe = scratch.path("pipe");
        assert!(std::process::Command::new("mkfifo").arg(&pipe).status().unwrap().success());
        assert!(open_file(&theirs).is_ok());
        for other in [&link, &socket, &pipe, &scratch.path("gone")] {
            assert!(open_file(other).is_err(), "{}", other.display());
        }
    }

    #[test]
    fn a_folder_on_the_way_may_be_a_link_and_the_way_longer_than_a_socket_s_name_can_be() {
        let scratch = Scratch::new();
        let far = scratch.path(&"a-long-name/".repeat(20));
        std::fs::create_dir_all(&far).unwrap();
        let near = scratch.path("near");
        symlink(&far, &near).unwrap();
        let _listener = UnixListener::bind(near.join("qmp.sock")).unwrap();
        assert!(listens(&near.join("qmp.sock")) && listens(&far.join("qmp.sock")));
    }

    #[test]
    fn a_listener_of_another_user_s_is_not_spoken_to() {
        let scratch = Scratch::new();
        let path = scratch.path("qmp.sock");
        let _listener = UnixListener::bind(&path).unwrap();
        let other = Uid::from_raw(geteuid().as_raw().wrapping_add(1));
        let refused = connect_as(&path, Full::Wait, other).unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::PermissionDenied);
        assert!(refused.to_string().contains("peer UID"), "{refused}");
    }
}
