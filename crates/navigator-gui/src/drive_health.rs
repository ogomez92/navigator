//! Drive health — as administrator.
//!
//! A USB enclosure (the Samsung T7 Shield's ASMedia bridge) answers the
//! NVMe health log only through SCSI pass-through, and Windows opens the
//! read/write disk handle that needs for administrators alone — see
//! `navigator_fs::health`. Same answer as `drive_users`: navigator itself
//! stays unelevated, and only the read runs as a helper,
//! `navigator --drive-health <root> --out <file>`, which writes the result
//! as JSON and exits. Offered from the properties window's "Read health as
//! administrator" button, never automatically: a UAC prompt is the user's
//! call.

use std::path::PathBuf;

use navigator_fs::{HealthError, NvmeHealth};

pub const HELPER_FLAG: &str = "--drive-health";

pub const EXIT_OK: i32 = 0;
pub const EXIT_FAILED: i32 = 1;
pub const EXIT_BAD_ARGS: i32 = 3;

/// What the helper hands back: the drive's answer, or why it gave none.
pub type HealthResult = Result<NvmeHealth, HealthError>;

pub fn parse_helper_args(argv: &[String]) -> Option<Result<(String, PathBuf), String>> {
    crate::drive_users::parse_flagged(HELPER_FLAG, argv)
}

/// The helper body: read, write JSON, exit. A refusal from the drive is a
/// successful run — it is written out for the parent to show.
pub fn run_helper(root: &str, out: &PathBuf) -> i32 {
    let result: HealthResult = navigator_fs::drive_health(root);
    match serde_json::to_vec(&result).map(|bytes| std::fs::write(out, bytes)) {
        Ok(Ok(())) => EXIT_OK,
        _ => EXIT_FAILED,
    }
}

/// Read the health log as administrator. Blocks for the UAC prompt and
/// the helper; worker thread only. The outer `Err` is why nothing came
/// back at all (prompt declined, helper failed).
pub fn read_elevated(root: &str) -> Result<HealthResult, String> {
    let bytes = crate::drive_users::run_elevated(
        HELPER_FLAG,
        root,
        crate::tempsweep::DRIVE_HEALTH_PREFIX,
        "health read",
    )?;
    serde_json::from_slice(&bytes).map_err(|e| format!("health result unreadable: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn only_its_own_flag_is_recognised() {
        assert!(parse_helper_args(&s(&["--drive-users", "D:\\", "--out", "x"])).is_none());
        let (root, out) = parse_helper_args(&s(&["--drive-health", "D:\\", "--out", "x.json"]))
            .unwrap()
            .unwrap();
        assert_eq!((root.as_str(), out), ("D:\\", PathBuf::from("x.json")));
        assert!(parse_helper_args(&s(&["--drive-health"])).unwrap().is_err());
    }

    #[test]
    fn helper_writes_json_the_parent_can_read() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("health.json");
        assert_eq!(run_helper("C:\\", &out), EXIT_OK);
        // Whatever this machine's C: answers, it round-trips.
        let back: HealthResult = serde_json::from_slice(&std::fs::read(&out).unwrap()).unwrap();
        assert_eq!(
            back,
            navigator_fs::drive_health("C:\\").map(|mut h| {
                // Counters can tick between the two reads; compare the rest.
                if let Ok(b) = &back {
                    h.data_units_read = b.data_units_read;
                    h.data_units_written = b.data_units_written;
                    h.power_on_hours = b.power_on_hours;
                    h.temperature_kelvin = b.temperature_kelvin;
                }
                h
            })
        );
    }
}
