use std::{fs, path::Path};
pub const CRUN: &str = "/opt/hatch/crun-1.32";
pub fn crun_available() -> bool {
    Path::new(CRUN).is_file()
        && fs::read_to_string("/sys/module/apparmor/parameters/enabled")
            .is_ok_and(|s| s.trim() == "N")
}
