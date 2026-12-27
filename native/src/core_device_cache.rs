//! Let crun cache its device program in a private bpffs. Only the single-threaded
//! monitor child joins this namespace. Hosts without mount support keep crun's
//! normal per-start compilation. Never change the host's /sys/fs/bpf mount.
use std::{
    fs::File, os::fd::AsRawFd, os::unix::process::CommandExt, process::Command, sync::OnceLock,
};
struct Cache {
    ns: File,
    bpf: File,
}
static NS: OnceLock<Option<Cache>> = OnceLock::new();

fn private_mount() -> Option<Cache> {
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
    Some(Cache {
        ns: File::open("/proc/thread-self/ns/mnt").ok()?,
        bpf: File::open("/sys/fs/bpf").ok()?,
    })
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
    let fd = ns.ns.as_raw_fd();
    // SAFETY: a static File owns fd until process exit. Only setns runs in
    // the forked child. Failure leaves the original mounts and policy intact.
    unsafe {
        command.pre_exec(move || {
            libc::setns(fd, libc::CLONE_NEWNS);
            Ok(())
        });
    }
}

// The worker's original mount namespace predates freshly created network
// endpoints. Keep the live /run/netns view, cloning only the private bpffs.
// On a kernel lacking either mount syscall crun compiles its normal policy.
pub fn attach_networked(command: &mut Command) {
    let Some(Some(cache)) = NS.get() else { return };
    let Ok(current) = File::open("/proc/thread-self/ns/mnt") else {
        return;
    };
    let fd = cache.bpf.as_raw_fd();
    let source = cache.ns.as_raw_fd();
    // SAFETY: the static cache owns fd. Only syscalls are made after fork.
    // Never attach anything unless mount isolation and propagation both succeeded.
    unsafe {
        command.pre_exec(move || {
            const OPEN_TREE_CLONE: libc::c_int = 1;
            const MOVE_MOUNT_F_EMPTY_PATH: libc::c_int = 4;
            // open_tree requires its source to belong to the caller's
            // namespace. Enter the cache briefly, then restore the endpoint
            // view before installing the detached mount in our own copy.
            if libc::setns(source, libc::CLONE_NEWNS) != 0 {
                return Ok(());
            }
            let tree = libc::syscall(
                libc::SYS_open_tree,
                fd,
                c"".as_ptr(),
                OPEN_TREE_CLONE | libc::AT_EMPTY_PATH | libc::O_CLOEXEC,
            );
            if libc::setns(current.as_raw_fd(), libc::CLONE_NEWNS) != 0 {
                // Never start with stale network endpoints.
                return Err(std::io::Error::last_os_error());
            }
            if tree < 0 {
                return Ok(());
            }
            if libc::unshare(libc::CLONE_NEWNS) == 0
                && libc::mount(
                    std::ptr::null(),
                    c"/".as_ptr(),
                    std::ptr::null(),
                    libc::MS_REC | libc::MS_PRIVATE,
                    std::ptr::null(),
                ) == 0
            {
                libc::syscall(
                    libc::SYS_move_mount,
                    tree,
                    c"".as_ptr(),
                    libc::AT_FDCWD,
                    c"/sys/fs/bpf".as_ptr(),
                    MOVE_MOUNT_F_EMPTY_PATH,
                );
            }
            libc::close(tree as libc::c_int);
            Ok(())
        });
    }
}
