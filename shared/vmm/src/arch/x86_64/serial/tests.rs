// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
use std::fs::Permissions;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};

use super::*;

struct NoopIrqChip;
impl IrqChip for NoopIrqChip {
    fn set_irq_line(&self, _irq: u32, _level: bool) -> Result<(), crate::VmmError> {
        Ok(())
    }

    fn send_msi_message(&self, _msg: crate::MsiMessage) -> Result<(), crate::VmmError> {
        Ok(())
    }
}

#[test]
fn com1_bind_socket_replaces_stale_socket_but_refuses_active_listener_and_non_sockets() {
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("serial.sock");

    // 1. Stale Unix socket left behind by an earlier process is atomically replaced with 0600.
    let stale = UnixListener::bind(&sock).unwrap();
    let stale_ino = fs::symlink_metadata(&sock).unwrap().ino();
    drop(stale);

    let com1 = Arc::new(Com1Serial::new_unstarted(Arc::new(NoopIrqChip), None).unwrap());
    let bound = com1.bind_socket(&sock).expect("stale serial.sock must be replaced");
    let meta = fs::symlink_metadata(&sock).unwrap();
    assert!(meta.file_type().is_socket());
    assert_eq!(meta.mode() & 0o777, 0o600);
    assert_ne!(meta.ino(), stale_ino);

    // 2. While `bound` is actively listening, another Com1Serial MUST be refused with AddrInUse.
    let com1_other = Arc::new(Com1Serial::new_unstarted(Arc::new(NoopIrqChip), None).unwrap());
    let err =
        com1_other.bind_socket(&sock).err().expect("active listener at serial.sock must not be clobbered");
    assert_eq!(err.kind(), ErrorKind::AddrInUse, "unexpected error: {err}");
    assert_eq!(fs::symlink_metadata(&sock).unwrap().ino(), meta.ino());
    drop(bound);
    assert!(!sock.exists());

    // 3. Regular file and symlink targets MUST still be refused with InvalidInput.
    let regular = dir.path().join("not-a-socket");
    fs::write(&regular, b"keep").unwrap();
    let err = com1_other.bind_socket(&regular).err().expect("regular file must be refused");
    assert_eq!(err.kind(), ErrorKind::InvalidInput, "unexpected error: {err}");
    assert_eq!(fs::read(&regular).unwrap(), b"keep");
}

#[test]
fn bind_socket_0600_rejects_unsafe_and_symlinked_parent_directories() {
    let dir = tempfile::tempdir().unwrap();
    let com1 = Arc::new(Com1Serial::new_unstarted(Arc::new(NoopIrqChip), None).unwrap());

    // 1. Group-writable (0o770) parent directory MUST be rejected.
    let grp_dir = dir.path().join("grp-writable");
    DirBuilder::new().mode(0o700).create(&grp_dir).unwrap();
    fs::set_permissions(&grp_dir, Permissions::from_mode(0o770)).unwrap();
    let err = bind_socket_0600(&grp_dir.join("serial.sock"), true, |stage| UnixListener::bind(stage))
        .expect_err("0o770 parent directory must be rejected");
    assert_eq!(err.kind(), ErrorKind::PermissionDenied, "unexpected error: {err}");

    // 2. World-writable (0o777) parent directory MUST be rejected.
    let world_dir = dir.path().join("world-writable");
    DirBuilder::new().mode(0o700).create(&world_dir).unwrap();
    fs::set_permissions(&world_dir, Permissions::from_mode(0o777)).unwrap();
    let err = bind_socket_0600(&world_dir.join("serial.sock"), true, |stage| UnixListener::bind(stage))
        .expect_err("0o777 parent directory must be rejected");
    assert_eq!(err.kind(), ErrorKind::PermissionDenied, "unexpected error: {err}");
    let err = com1
        .bind_socket(&world_dir.join("com1.sock"))
        .err()
        .expect("Com1Serial::bind_socket must reject 0o777 parent directory");
    assert_eq!(err.kind(), ErrorKind::PermissionDenied, "unexpected error: {err}");

    // 3. Symlinked parent directory MUST be rejected via O_NOFOLLOW without creating files.
    let real_sub = dir.path().join("real-sub");
    DirBuilder::new().mode(0o700).create(&real_sub).unwrap();
    let link_sub = dir.path().join("link-sub");
    std::os::unix::fs::symlink(&real_sub, &link_sub).unwrap();
    assert!(
        bind_socket_0600(&link_sub.join("serial.sock"), true, |stage| UnixListener::bind(stage)).is_err()
    );
    assert!(com1.bind_socket(&link_sub.join("com1.sock")).is_err());
    assert_eq!(fs::read_dir(&real_sub).unwrap().count(), 0);

    // 4. Symlink destination inside a 0o700 directory MUST be rejected without touching target.
    let victim = real_sub.join("victim.txt");
    fs::write(&victim, b"untouched").unwrap();
    let link_dst = real_sub.join("link.sock");
    std::os::unix::fs::symlink(&victim, &link_dst).unwrap();
    let err = bind_socket_0600(&link_dst, true, |stage| UnixListener::bind(stage))
        .expect_err("symlink destination must be rejected");
    assert_eq!(err.kind(), ErrorKind::InvalidInput, "unexpected error: {err}");
    assert_eq!(fs::read(&victim).unwrap(), b"untouched");
}
