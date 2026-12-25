//! What `-i` leaves of the file it replaces: the owner, the group, the permissions and the POSIX ACL,
//! as GNU sed 4.9 does (measured by running it).
#![cfg(target_os = "linux")]

use std::ffi::{CStr, CString};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

const BIN: &str = env!("CARGO_BIN_EXE_ripgsed");
const ACCESS: &CStr = c"system.posix_acl_access";
const DEFAULT: &CStr = c"system.posix_acl_default";

unsafe extern "C" {
    fn getxattr(path: *const u8, name: *const u8, value: *mut u8, size: usize) -> isize;
    fn setxattr(path: *const u8, name: *const u8, value: *const u8, size: usize, flags: i32)
    -> i32;
    fn removexattr(path: *const u8, name: *const u8) -> i32;
    fn getgroups(size: i32, list: *mut u32) -> i32;
}

fn c_path(path: &Path) -> CString {
    CString::new(path.as_os_str().as_bytes()).unwrap()
}

fn get_acl(path: &Path, name: &CStr) -> Option<Vec<u8>> {
    let path = c_path(path);
    let mut value = vec![0; 4096];
    // SAFETY: both strings end with a NUL, and the buffer is as long as it says.
    let length = unsafe {
        getxattr(
            path.as_ptr().cast(),
            name.as_ptr().cast(),
            value.as_mut_ptr(),
            value.len(),
        )
    };
    value.truncate(usize::try_from(length).ok()?);
    Some(value)
}

fn set_acl(path: &Path, name: &CStr, value: &[u8]) {
    let c = c_path(path);
    // SAFETY: both strings end with a NUL, and the value is as long as it says.
    let status = unsafe {
        setxattr(
            c.as_ptr().cast(),
            name.as_ptr().cast(),
            value.as_ptr(),
            value.len(),
            0,
        )
    };
    assert_eq!(
        status,
        0,
        "cannot set an ACL on {}: {}",
        path.display(),
        std::io::Error::last_os_error()
    );
}

/// `u::rw-, u:65534:rw-, g::r--, m::rw-, o::---` in the form the kernel keeps it.
fn acl_with_a_named_user() -> Vec<u8> {
    let mut acl = 2u32.to_le_bytes().to_vec();
    let entries: [(u16, u16, u32); 5] = [
        (0x01, 6, u32::MAX),
        (0x02, 6, 65534),
        (0x04, 4, u32::MAX),
        (0x10, 6, u32::MAX),
        (0x20, 0, u32::MAX),
    ];
    for (tag, permissions, id) in entries {
        acl.extend_from_slice(&tag.to_le_bytes());
        acl.extend_from_slice(&permissions.to_le_bytes());
        acl.extend_from_slice(&id.to_le_bytes());
    }
    acl
}

/// A directory of its own, removed at the end of the test.
struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Dir {
        let dir =
            std::env::temp_dir().join(format!("ripgsed-in-place-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        Dir(dir)
    }

    fn file(&self, name: &str, mode: u32) -> PathBuf {
        let path = self.0.join(name);
        std::fs::write(&path, "a\n").unwrap();
        set_mode(&path, mode);
        path
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn set_mode(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().mode() & 0o7777
}

fn sed(dir: &Dir, args: &[&str]) {
    let out = Command::new(BIN)
        .args(args)
        .current_dir(&dir.0)
        .env("LC_ALL", "C")
        .output()
        .expect("run ripgsed");
    assert_eq!(String::from_utf8_lossy(&out.stderr), "");
    assert_eq!(out.status.code(), Some(0));
}

#[test]
fn the_acl_of_the_file_is_kept() {
    let dir = Dir::new("acl");
    let file = dir.file("f", 0o640);
    let acl = acl_with_a_named_user();
    set_acl(&file, ACCESS, &acl);

    sed(&dir, &["-i.bak", "s/a/b/", "f"]);

    assert_eq!(std::fs::read_to_string(&file).unwrap(), "b\n");
    assert_eq!(get_acl(&file, ACCESS), Some(acl.clone()));
    assert_eq!(get_acl(&dir.0.join("f.bak"), ACCESS), Some(acl));
    assert_eq!(mode(&file), 0o660);
}

#[test]
fn the_acl_of_the_target_goes_to_the_file_that_replaces_a_link() {
    let dir = Dir::new("acl-link");
    let file = dir.file("f", 0o640);
    let acl = acl_with_a_named_user();
    set_acl(&file, ACCESS, &acl);
    std::os::unix::fs::symlink("f", dir.0.join("l")).unwrap();

    sed(&dir, &["-i", "s/a/b/", "l"]);

    assert_eq!(get_acl(&dir.0.join("l"), ACCESS), Some(acl.clone()));
    sed(&dir, &["--follow-symlinks", "-i", "s/a/b/", "f"]);
    assert_eq!(get_acl(&file, ACCESS), Some(acl));
}

#[test]
fn the_default_acl_of_the_directory_is_not_given_to_a_file_without_an_acl() {
    let dir = Dir::new("default-acl");
    set_acl(&dir.0, DEFAULT, &acl_with_a_named_user());
    let file = dir.file("f", 0o640);
    // The file was made in the directory, so it has inherited the entries.
    let c = c_path(&file);
    // SAFETY: both strings end with a NUL.
    assert_eq!(
        unsafe { removexattr(c.as_ptr().cast(), ACCESS.as_ptr().cast()) },
        0
    );
    set_mode(&file, 0o640);

    sed(&dir, &["-i", "s/a/b/", "f"]);

    assert_eq!(get_acl(&file, ACCESS), None);
    assert_eq!(mode(&file), 0o640);
}

/// The mode is given to the temporary file before the output is written to it: the kernel drops the
/// set-user-ID bit of an unprivileged user's file when it is written, so it stays on an empty result.
#[test]
fn the_set_id_bits_are_dropped_by_writing_and_not_before() {
    let dir = Dir::new("set-id");
    let empty = dir.file("empty", 0o6755);
    let written = dir.file("written", 0o6755);

    sed(&dir, &["-i", "d", "empty"]);
    sed(&dir, &["-i", "s/a/b/", "written"]);

    assert_eq!(mode(&empty), 0o6755);
    // (root keeps them.)
    let root = std::fs::metadata(&written).unwrap().uid() == 0;
    assert_eq!(mode(&written), if root { 0o6755 } else { 0o755 });
}

/// Another user's file in a group of ours: the owner cannot be kept, the group can. Making such a
/// file needs `sudo` without a password (as the CI runners have); without it the test says so and
/// does nothing.
#[test]
fn the_group_is_kept_when_the_owner_cannot_be() {
    let dir = Dir::new("group");
    let file = dir.file("f", 0o664);
    let own = std::fs::metadata(&file).unwrap();
    let mut groups = [0u32; 256];
    // SAFETY: the list is as long as it says.
    let count = unsafe { getgroups(256, groups.as_mut_ptr()) };
    let other = groups[..usize::try_from(count).unwrap_or(0)]
        .iter()
        .copied()
        .find(|&g| g != own.gid());
    let Some(group) = other.filter(|_| own.uid() != 0) else {
        eprintln!("skipped: needs a user who is not root and has a supplementary group");
        return;
    };
    let chown = Command::new("sudo")
        .args(["-n", "chown", &format!("0:{group}")])
        .arg(&file)
        .output();
    if !chown.is_ok_and(|out| out.status.success()) {
        eprintln!("skipped: needs sudo without a password");
        return;
    }

    sed(&dir, &["-i", "s/a/b/", "f"]);

    let meta = std::fs::metadata(&file).unwrap();
    assert_eq!((meta.uid(), meta.gid()), (own.uid(), group));
    assert_eq!(mode(&file), 0o664);
}
