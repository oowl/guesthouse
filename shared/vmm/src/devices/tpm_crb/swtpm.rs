// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! External `swtpm` Unix control + `SCM_RIGHTS` data socket client (`SwtpmBackend`).

use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use super::proto::{TPM_RC_COMMAND_SIZE, TPM_RC_FAILURE, TPM2_HEADER_SIZE, tpm2_simple_response};
use super::{TPM_CRB_DATA_BUFFER_SIZE, TpmBackend};
use crate::os::{disable_sigpipe, verify_peer_euid};

/// Default read/write timeout on `swtpm` control and data Unix sockets.
pub const SWTPM_IO_TIMEOUT: Duration = Duration::from_secs(5);

// ---------------------------------------------------------------------------
// `swtpm` Unix control channel wire protocol (`backends/tpm/tpm_ioctl.h`)
// ---------------------------------------------------------------------------

pub(super) const CMD_GET_CAPABILITY: u32 = 1;
pub(super) const CMD_INIT: u32 = 2;
pub(super) const CMD_SHUTDOWN: u32 = 3;
pub(super) const CMD_SET_LOCALITY: u32 = 5;
pub(super) const CMD_SET_DATAFD: u32 = 16;
pub(super) const CMD_SET_BUFFERSIZE: u32 = 17;

const PTM_CAP_INIT: u32 = 1 << 0;
const PTM_CAP_SHUTDOWN: u32 = 1 << 1;
const PTM_CAP_SET_LOCALITY: u32 = 1 << 3;
const PTM_CAP_SET_DATAFD: u32 = 1 << 12;
const PTM_CAP_SET_BUFFERSIZE: u32 = 1 << 13;

pub(super) const SWTPM_REQUIRED_CAPS: u32 =
    PTM_CAP_INIT | PTM_CAP_SHUTDOWN | PTM_CAP_SET_LOCALITY | PTM_CAP_SET_DATAFD | PTM_CAP_SET_BUFFERSIZE;

pub(super) const SWTPM_REQUESTED_BUFFER_SIZE: u32 = 4096;

struct SwtpmConn {
    ctrl: UnixStream,
    data: UnixStream,
    max_buffer_size: usize,
    io_timeout: Duration,
    current_locality: Option<u8>,
    shut_down: bool,
}

impl SwtpmConn {
    fn disconnect(&mut self) {
        self.shut_down = true;
        let _ = self.data.shutdown(Shutdown::Both);
        let _ = self.ctrl.shutdown(Shutdown::Both);
    }
}

/// Real `swtpm` external emulator client communicating over the Unix control socket
/// (`swtpm socket --tpm2 --ctrl type=unixio,path=...`) and an `SCM_RIGHTS` data socketpair.
pub struct SwtpmBackend {
    conn: Mutex<SwtpmConn>,
}

#[repr(C)]
pub(super) struct AlignedCmsgBuf {
    pub(super) _align: [libc::cmsghdr; 0],
    pub(super) bytes: [u8; 64],
}

fn send_ctrl_cmd_with_fd(ctrl: &mut UnixStream, cmd: u32, fd_to_send: RawFd) -> io::Result<()> {
    let payload = cmd.to_be_bytes();
    let mut iov = libc::iovec { iov_base: payload.as_ptr().cast_mut().cast(), iov_len: payload.len() };
    let mut cmsg_buf = AlignedCmsgBuf { _align: [], bytes: [0u8; 64] };
    let fd_len = std::mem::size_of::<RawFd>() as libc::c_uint;
    // SAFETY: `CMSG_SPACE` is a pure size calculation helper.
    let cmsg_space = unsafe { libc::CMSG_SPACE(fd_len) } as usize;
    if cmsg_space > cmsg_buf.bytes.len() {
        return Err(io::Error::other("SCM_RIGHTS control buffer too small"));
    }

    // SAFETY: `msghdr` is zero-initialized and populated with valid stack-local pointers
    // (`iov` and properly aligned `cmsg_buf`) before invoking `libc::sendmsg`.
    let sent = unsafe {
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &raw mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cmsg_buf.bytes.as_mut_ptr().cast();
        msg.msg_controllen = cmsg_space as _;

        let cmsg = libc::CMSG_FIRSTHDR(&raw const msg);
        if cmsg.is_null() {
            return Err(io::Error::other("CMSG_FIRSTHDR returned null"));
        }
        (*cmsg).cmsg_level = libc::SOL_SOCKET;
        (*cmsg).cmsg_type = libc::SCM_RIGHTS;
        (*cmsg).cmsg_len = libc::CMSG_LEN(fd_len) as _;
        std::ptr::copy_nonoverlapping(
            (&raw const fd_to_send).cast::<u8>(),
            libc::CMSG_DATA(cmsg),
            std::mem::size_of::<RawFd>(),
        );

        loop {
            let n = libc::sendmsg(ctrl.as_raw_fd(), &raw const msg, 0);
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            break n as usize;
        }
    };

    if sent == 0 {
        return Err(io::Error::new(
            io::ErrorKind::WriteZero,
            "swtpm control socket closed while sending CMD_SET_DATAFD",
        ));
    }
    if sent < payload.len() {
        ctrl.write_all(&payload[sent..])?;
    }
    Ok(())
}

fn swtpm_ctrl_write(ctrl: &mut UnixStream, cmd: u32, req_payload: &[u8]) -> io::Result<()> {
    let mut buf = Vec::with_capacity(4 + req_payload.len());
    buf.extend_from_slice(&cmd.to_be_bytes());
    buf.extend_from_slice(req_payload);
    ctrl.write_all(&buf)
}

pub(super) fn swtpm_read_u32_be(stream: &mut UnixStream) -> io::Result<u32> {
    let mut b = [0u8; 4];
    stream.read_exact(&mut b)?;
    Ok(u32::from_be_bytes(b))
}

/// `CMD_INIT` powers the emulator on. On a running one it is a `_TPM_Init` pulse: swtpm
/// terminates libtpms and starts it again from the permanent state.
fn swtpm_init(ctrl: &mut UnixStream) -> io::Result<()> {
    swtpm_ctrl_write(ctrl, CMD_INIT, &0u32.to_be_bytes())?;
    let init_res = swtpm_read_u32_be(ctrl)?;
    if init_res != 0 {
        return Err(io::Error::other(format!("swtpm CMD_INIT failed with ptm_res=0x{init_res:08x}")));
    }
    Ok(())
}

fn swtpm_send_set_locality(conn: &mut SwtpmConn, locality: u8) -> io::Result<()> {
    if conn.current_locality == Some(locality) {
        return Ok(());
    }
    // `struct ptm_loc` is a 4-byte union (`u.req.loc` at byte 0, bytes 1..3 zeroed).
    let req = [locality, 0, 0, 0];
    swtpm_ctrl_write(&mut conn.ctrl, CMD_SET_LOCALITY, &req)?;
    let res = swtpm_read_u32_be(&mut conn.ctrl)?;
    if res != 0 {
        return Err(io::Error::other(format!(
            "swtpm CMD_SET_LOCALITY({locality}) failed with ptm_res=0x{res:08x}"
        )));
    }
    conn.current_locality = Some(locality);
    Ok(())
}

impl SwtpmBackend {
    /// Connect to a running `swtpm` Unix control socket with [`SWTPM_IO_TIMEOUT`] and perform
    /// peer-UID verification + the full control channel handshake (`CMD_GET_CAPABILITY`,
    /// `CMD_SET_DATAFD`, `CMD_SET_BUFFERSIZE`, `CMD_INIT`).
    pub fn connect(ctrl_socket: &Path) -> io::Result<Self> {
        Self::connect_with_timeout(ctrl_socket, SWTPM_IO_TIMEOUT)
    }

    /// Connect to a running `swtpm` Unix control socket using an explicit socket I/O timeout.
    pub fn connect_with_timeout(ctrl_socket: &Path, io_timeout: Duration) -> io::Result<Self> {
        let mut ctrl = UnixStream::connect(ctrl_socket)?;
        disable_sigpipe(ctrl.as_raw_fd());
        verify_peer_euid(ctrl.as_raw_fd())?;
        ctrl.set_read_timeout(Some(io_timeout))?;
        ctrl.set_write_timeout(Some(io_timeout))?;

        // 1. CMD_GET_CAPABILITY -> 8-byte `ptm_cap_n` (`ptm_res` BE32 + `caps` BE32).
        swtpm_ctrl_write(&mut ctrl, CMD_GET_CAPABILITY, &[])?;
        let cap_res = swtpm_read_u32_be(&mut ctrl)?;
        if cap_res != 0 {
            return Err(io::Error::other(format!(
                "swtpm CMD_GET_CAPABILITY failed with ptm_res=0x{cap_res:08x}"
            )));
        }
        let caps = swtpm_read_u32_be(&mut ctrl)?;
        if (caps & SWTPM_REQUIRED_CAPS) != SWTPM_REQUIRED_CAPS {
            return Err(io::Error::other(format!(
                "swtpm missing required capabilities: got 0x{caps:08x}, need 0x{SWTPM_REQUIRED_CAPS:08x}"
            )));
        }

        // 2. CMD_SET_DATAFD -> create Unix socketpair and pass remote fd via SCM_RIGHTS.
        // Keep `data_remote` open until the server acknowledges receipt (`datafd_res`) so macOS
        // XNU never observes a zero-owner in-flight socketpair endpoint during `SCM_RIGHTS` transit.
        let (data_local, data_remote) = UnixStream::pair()?;
        disable_sigpipe(data_local.as_raw_fd());
        disable_sigpipe(data_remote.as_raw_fd());
        data_local.set_read_timeout(Some(io_timeout))?;
        data_local.set_write_timeout(Some(io_timeout))?;
        send_ctrl_cmd_with_fd(&mut ctrl, CMD_SET_DATAFD, data_remote.as_raw_fd())?;
        let datafd_res = swtpm_read_u32_be(&mut ctrl)?;
        drop(data_remote);
        if datafd_res != 0 {
            return Err(io::Error::other(format!(
                "swtpm CMD_SET_DATAFD failed with ptm_res=0x{datafd_res:08x}"
            )));
        }

        // 3. CMD_SET_BUFFERSIZE -> request 4096 bytes, read 16-byte response, and strictly clamp
        // the peer-negotiated size to `[TPM2_HEADER_SIZE, TPM_CRB_DATA_BUFFER_SIZE]`.
        swtpm_ctrl_write(&mut ctrl, CMD_SET_BUFFERSIZE, &SWTPM_REQUESTED_BUFFER_SIZE.to_be_bytes())?;
        let buf_res = swtpm_read_u32_be(&mut ctrl)?;
        if buf_res != 0 {
            return Err(io::Error::other(format!(
                "swtpm CMD_SET_BUFFERSIZE failed with ptm_res=0x{buf_res:08x}"
            )));
        }
        let negotiated = swtpm_read_u32_be(&mut ctrl)?;
        let _minsize = swtpm_read_u32_be(&mut ctrl)?;
        let _maxsize = swtpm_read_u32_be(&mut ctrl)?;
        let max_buffer_size = (negotiated as usize).clamp(TPM2_HEADER_SIZE, TPM_CRB_DATA_BUFFER_SIZE);

        // 4. CMD_INIT -> initialize emulator with `init_flags = 0`.
        swtpm_init(&mut ctrl)?;

        Ok(Self {
            conn: Mutex::new(SwtpmConn {
                ctrl,
                data: data_local,
                max_buffer_size,
                io_timeout,
                current_locality: None,
                shut_down: false,
            }),
        })
    }
}

impl TpmBackend for SwtpmBackend {
    fn execute(&self, cmd: &[u8]) -> Vec<u8> {
        if cmd.len() < TPM2_HEADER_SIZE {
            return tpm2_simple_response(TPM_RC_COMMAND_SIZE);
        }
        let declared_len = u32::from_be_bytes([cmd[2], cmd[3], cmd[4], cmd[5]]) as usize;
        if declared_len < TPM2_HEADER_SIZE || declared_len > cmd.len() {
            return tpm2_simple_response(TPM_RC_COMMAND_SIZE);
        }

        let Ok(mut conn) = self.conn.lock() else {
            return tpm2_simple_response(TPM_RC_FAILURE);
        };
        if conn.shut_down {
            return tpm2_simple_response(TPM_RC_FAILURE);
        }
        if declared_len > conn.max_buffer_size {
            return tpm2_simple_response(TPM_RC_COMMAND_SIZE);
        }

        // Ensure locality 0 is established before the first data command if not already set.
        if conn.current_locality.is_none() && swtpm_send_set_locality(&mut conn, 0).is_err() {
            conn.disconnect();
            return tpm2_simple_response(TPM_RC_FAILURE);
        }

        if conn.data.write_all(&cmd[..declared_len]).is_err() {
            conn.disconnect();
            return tpm2_simple_response(TPM_RC_FAILURE);
        }

        let mut hdr = [0u8; TPM2_HEADER_SIZE];
        if conn.data.read_exact(&mut hdr).is_err() {
            conn.disconnect();
            return tpm2_simple_response(TPM_RC_FAILURE);
        }

        let rsp_len = u32::from_be_bytes([hdr[2], hdr[3], hdr[4], hdr[5]]) as usize;
        if rsp_len < TPM2_HEADER_SIZE || rsp_len > conn.max_buffer_size {
            conn.disconnect();
            return tpm2_simple_response(TPM_RC_FAILURE);
        }

        let mut rsp = vec![0u8; rsp_len];
        rsp[..TPM2_HEADER_SIZE].copy_from_slice(&hdr);
        if rsp_len > TPM2_HEADER_SIZE && conn.data.read_exact(&mut rsp[TPM2_HEADER_SIZE..]).is_err() {
            conn.disconnect();
            return tpm2_simple_response(TPM_RC_FAILURE);
        }

        rsp
    }

    fn set_locality(&self, locality: u8) {
        if locality > 4 {
            return;
        }
        if let Ok(mut conn) = self.conn.lock() {
            if conn.shut_down {
                return;
            }
            if swtpm_send_set_locality(&mut conn, locality).is_err() {
                conn.disconnect();
            }
        }
    }

    fn reset(&self) -> io::Result<()> {
        let mut conn = self.conn.lock().map_err(|_| io::Error::other("swtpm client poisoned"))?;
        if conn.shut_down {
            return Err(io::ErrorKind::NotConnected.into());
        }
        let result = swtpm_init(&mut conn.ctrl);
        // A new instance starts without a locality. Never talk to one in an unknown state.
        conn.current_locality = None;
        if result.is_err() {
            conn.disconnect();
        }
        result
    }

    fn shutdown(&self) {
        if let Ok(mut conn) = self.conn.lock() {
            if conn.shut_down {
                return;
            }
            conn.shut_down = true;
            let shut_timeout = conn.io_timeout.min(Duration::from_secs(1));
            let _ = conn.ctrl.set_read_timeout(Some(shut_timeout));
            let _ = conn.ctrl.set_write_timeout(Some(shut_timeout));
            if swtpm_ctrl_write(&mut conn.ctrl, CMD_SHUTDOWN, &[]).is_ok() {
                let _ = swtpm_read_u32_be(&mut conn.ctrl);
            }
            let _ = conn.data.shutdown(Shutdown::Both);
            let _ = conn.ctrl.shutdown(Shutdown::Both);
        }
    }

    fn backend_name(&self) -> &'static str {
        "swtpm"
    }
}

impl Drop for SwtpmBackend {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::super::proto::{TPM_RC_SUCCESS, TPM_ST_NO_SESSIONS, TPM2_CC_STARTUP};
    use super::*;
    use std::thread;

    #[test]
    fn execute_rejects_command_exceeding_max_buffer_size_without_desync() {
        let (ctrl_client, ctrl_server) = UnixStream::pair().unwrap();
        let (data_client, mut data_server) = UnixStream::pair().unwrap();
        // Drop the peer ctrl end so `SwtpmBackend::drop` shutdown fails cleanly without waiting.
        drop(ctrl_server);
        data_client.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        data_client.set_write_timeout(Some(Duration::from_secs(2))).unwrap();
        data_server.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        data_server.set_write_timeout(Some(Duration::from_secs(2))).unwrap();

        let backend = SwtpmBackend {
            conn: Mutex::new(SwtpmConn {
                ctrl: ctrl_client,
                data: data_client,
                max_buffer_size: 64,
                io_timeout: Duration::from_secs(1),
                current_locality: Some(0),
                shut_down: false,
            }),
        };

        // 1. Outbound command larger than negotiated `max_buffer_size` (64) must return
        //    TPM_RC_COMMAND_SIZE before writing anything to the data socket.
        let mut oversized = vec![0u8; 128];
        let oversized_len = oversized.len() as u32;
        oversized[0..2].copy_from_slice(&TPM_ST_NO_SESSIONS.to_be_bytes());
        oversized[2..6].copy_from_slice(&oversized_len.to_be_bytes());
        oversized[6..10].copy_from_slice(&TPM2_CC_STARTUP.to_be_bytes());
        let rsp = backend.execute(&oversized);
        assert_eq!(rsp, tpm2_simple_response(TPM_RC_COMMAND_SIZE));

        // Verify zero bytes were written to `data_server` and the connection stayed open.
        data_server.set_nonblocking(true).unwrap();
        let mut probe = [0u8; 1];
        let err = data_server.read(&mut probe).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock, "oversized cmd must not write to data socket");
        data_server.set_nonblocking(false).unwrap();
        assert!(!backend.conn.lock().unwrap().shut_down);

        // 2. Subsequent valid command (<= 64 bytes) still frames cleanly with zero desync.
        let mut valid_cmd = vec![0u8; 12];
        let valid_len = valid_cmd.len() as u32;
        valid_cmd[0..2].copy_from_slice(&TPM_ST_NO_SESSIONS.to_be_bytes());
        valid_cmd[2..6].copy_from_slice(&valid_len.to_be_bytes());
        valid_cmd[6..10].copy_from_slice(&TPM2_CC_STARTUP.to_be_bytes());
        let expected_cmd = valid_cmd.clone();

        let responder = thread::spawn(move || {
            let mut got = vec![0u8; 12];
            data_server.read_exact(&mut got).unwrap();
            assert_eq!(got, expected_cmd);
            data_server.write_all(&tpm2_simple_response(TPM_RC_SUCCESS)).unwrap();
        });

        let ok_rsp = backend.execute(&valid_cmd);
        responder.join().unwrap();
        assert_eq!(ok_rsp, tpm2_simple_response(TPM_RC_SUCCESS));
    }
}
