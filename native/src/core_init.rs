//! A minimal first process. It forwards signals to the workload and reaps
//! orphans. The worker binary itself is mounted into the container for this.
use super::*;

pub const TARGET: &str = "/dev/hatch-init";

/// A stable copy, so replacing the worker never breaks existing containers.
pub fn binary() -> Result<PathBuf> {
    let dir = Path::new(ROOT).join("bin");
    let path = dir.join("init-1");
    if !path.is_file() {
        mkdir(&dir)?;
        let tmp = dir.join(format!(".tmp-{}", random_id()?));
        fs::copy("/proc/self/exe", &tmp)?;
        fs::set_permissions(&tmp, std::os::unix::fs::PermissionsExt::from_mode(0o755))?;
        fs::rename(tmp, &path)?;
    }
    Ok(path)
}
/// Runs as PID 1 inside the container and returns the exit code.
pub fn run(args: &[String]) -> i32 {
    let Some((program, rest)) = args.split_first() else {
        return 127;
    };
    // SAFETY: the set is initialized by sigfillset and only used locally. This
    // process has a single thread, so blocking applies to all of it.
    let mut set: libc::sigset_t = unsafe { std::mem::zeroed() };
    let mut before: libc::sigset_t = unsafe { std::mem::zeroed() };
    unsafe {
        libc::sigfillset(&mut set);
        libc::sigprocmask(libc::SIG_SETMASK, &set, &mut before);
    }
    let mut command = Command::new(program);
    command.args(rest);
    // SAFETY: the forked child only restores the mask from its own copy.
    unsafe {
        command.pre_exec(move || {
            libc::sigprocmask(libc::SIG_SETMASK, &before, std::ptr::null_mut());
            Ok(())
        });
    }
    let child = match command.spawn() {
        Ok(child) => child.id() as i32,
        Err(e) => {
            eprintln!("{program}: {e}");
            return if e.kind() == std::io::ErrorKind::NotFound {
                127
            } else {
                126
            };
        }
    };
    loop {
        let mut signal = 0;
        // SAFETY: both pointers refer to live local values.
        if unsafe { libc::sigwait(&set, &mut signal) } != 0 {
            continue;
        }
        if signal != libc::SIGCHLD {
            // SAFETY: the child is not reaped yet, so its PID is still ours.
            unsafe { libc::kill(child, signal) };
            continue;
        }
        loop {
            let mut status = 0;
            // SAFETY: status is a live local value.
            let pid = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
            if pid <= 0 {
                break;
            }
            if pid == child {
                return if libc::WIFSIGNALED(status) {
                    128 + libc::WTERMSIG(status)
                } else {
                    libc::WEXITSTATUS(status)
                };
            }
        }
    }
}
