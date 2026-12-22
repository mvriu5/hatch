//! Let crun cache its device program in a private bpffs. Only the single-threaded
//! monitor child joins this namespace. Hosts without mount support keep crun's
//! normal per-start compilation. Never change the host's /sys/fs/bpf mount.
use std::{
    fs::File, os::fd::AsRawFd, os::unix::process::CommandExt, process::Command, sync::OnceLock,
};
static NS: OnceLock<Option<File>> = OnceLock::new();

fn private_mount() -> Option<File> {
    // SAFETY: this disposable thread unshares its own mounts. All pointers
    // are static, NUL-terminated strings or null for ignored fields.
    unsafe {
        if libc::unshare(libc::CLONE_NEWNS) != 0
            || libc::mount(
                std::ptr::null(),
                c"/".as_ptr(),
                std::ptr::null(),
                libc::MS_REC | libc::MS_PRIVATE,
                std::ptr::null(),
            ) != 0
            || libc::mount(
                c"bpf".as_ptr(),
                c"/sys/fs/bpf".as_ptr(),
                c"bpf".as_ptr(),
                libc::MS_NODEV | libc::MS_NOSUID | libc::MS_NOEXEC,
                c"mode=0700".as_ptr().cast(),
            ) != 0
        {
            return None;
        }
    }
    File::open("/proc/thread-self/ns/mnt").ok()
}

pub fn init() {
    NS.get_or_init(|| {
        std::thread::Builder::new()
            .spawn(private_mount)
            .ok()?
            .join()
            .ok()?
    });
}
pub fn attach(command: &mut Command) {
    let Some(Some(ns)) = NS.get() else { return };
    let fd = ns.as_raw_fd();
    // SAFETY: a static File owns fd until process exit. Only setns runs in
    // the forked child. Failure leaves the original mounts and policy intact.
    unsafe {
        command.pre_exec(move || {
            libc::setns(fd, libc::CLONE_NEWNS);
            Ok(())
        });
    }
}
