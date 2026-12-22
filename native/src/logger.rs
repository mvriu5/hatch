use anyhow::{Result, ensure};
use std::time::{SystemTime, UNIX_EPOCH};

pub fn timestamp() -> Result<String> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?;
    let secs = now.as_secs() as i64;
    let mut buf = std::mem::MaybeUninit::uninit();
    // SAFETY: gmtime_r initializes the supplied tm on success.
    let t = unsafe {
        ensure!(
            !libc::gmtime_r(&secs, buf.as_mut_ptr()).is_null(),
            "Invalid clock"
        );
        buf.assume_init()
    };
    Ok(format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:09}Z",
        t.tm_year + 1900,
        t.tm_mon + 1,
        t.tm_mday,
        t.tm_hour,
        t.tm_min,
        t.tm_sec,
        now.subsec_nanos()
    ))
}
