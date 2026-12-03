//! Golden dates of the `ls -l` long name, the SSH_FXP_NAME string clients
//! show: pinned before chrono goes, so its replacement keeps every byte.
//!
//! The date is in the local zone (`TZ`). Setting `TZ` in this process needs
//! `unsafe`, so the test runs itself again in a child process for each zone.

use super::super::long_name;
use std::fs::{File, FileTimes};
use std::process::Command;
use std::time::{Duration, UNIX_EPOCH};

const TEST: &str = "tests::dates::long_name_dates_are_pinned";
const CHILD: &str = "MICA_SFTP_GOLDEN_TZ";

/// 2026-12-03T15:04:05Z.
const NOW: i64 = 1_796_310_245;
/// The six months of `long_name`.
const SIX_MONTHS: i64 = 15_768_000;

/// mtime, now, then the date in UTC and in UTC+2 (POSIX `XXX-2`).
const CASES: &[(i64, i64, &str, &str)] = &[
    // An hour old: the time.
    (NOW - 3600, NOW, "Dec  3 14:04", "Dec  3 16:04"),
    // Older than six months: the year, two spaces before it.
    (1_768_001_400, NOW, "Jan  9  2026", "Jan 10  2026"),
    // Across a year end, recent: the time, in the zone's own day.
    (1_767_222_000, 1_767_312_000, "Dec 31 23:00", "Jan  1 01:00"),
    // Ten days ahead is recent too.
    (NOW + 864_000, NOW, "Dec 13 15:04", "Dec 13 17:04"),
    // Exactly six months is old; one second less is recent.
    (NOW - SIX_MONTHS, NOW, "Jun  4  2026", "Jun  4  2026"),
    (NOW - SIX_MONTHS + 1, NOW, "Jun  4 03:04", "Jun  4 05:04"),
    // The epoch.
    (0, NOW, "Jan  1  1970", "Jan  1  1970"),
];

fn check(zone: &str) {
    let dir = tempfile::tempdir().expect("temp dir");
    let name = "f";
    let path = dir.path().join(name);
    let file = File::create(&path).expect("file");
    let mut wrong = Vec::new();
    for &(mtime, now, utc, plus_two) in CASES {
        let seconds = u64::try_from(mtime).expect("no mtime before the epoch here");
        file.set_times(FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(seconds)))
            .expect("set mtime");
        let meta = std::fs::symlink_metadata(&path).expect("lstat");
        let line = long_name(name, &meta, now);
        let end = line.len() - name.len() - 1;
        let date = &line[end - 12..end];
        let want = if zone == "UTC0" { utc } else { plus_two };
        if date != want {
            wrong.push(format!("mtime {mtime} now {now}: `{date}`, want `{want}`"));
        }
    }
    assert!(wrong.is_empty(), "TZ={zone}:\n{}", wrong.join("\n"));
}

#[test]
fn long_name_dates_are_pinned() {
    if let Ok(zone) = std::env::var(CHILD) {
        check(&zone);
        return;
    }
    let exe = std::env::current_exe().expect("test binary");
    for zone in ["UTC0", "XXX-2"] {
        let out = Command::new(&exe)
            .args([TEST, "--exact", "--nocapture", "--test-threads=1"])
            .env("TZ", zone)
            .env(CHILD, zone)
            .output()
            .expect("the test binary runs");
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.status.success(), "TZ={zone}: {text}");
        assert!(text.contains("1 passed"), "TZ={zone} ran no test: {text}");
    }
}
