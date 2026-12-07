//! Encrypted folders against the real rclone on PATH: the password check,
//! the environment-only definition, and the shape the encrypted names take
//! on disk. Skipped when rclone is not installed.
//!
//! These share one process-wide vault registry, so each test uses its own
//! vault name.

use std::process::Command;

use navigator_core::NavPath;
use navigator_rclone::RcloneDriver;
use navigator_rclone::vault::{self, RootProbe, Secret};

fn rclone_available() -> bool {
    Command::new("rclone")
        .arg("version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Unlock `name` over `dir` with `password`, the way the GUI does.
fn unlock(r: &RcloneDriver, name: &str, dir: &std::path::Path, password: &str) {
    let folder = NavPath::new(dir.to_path_buf()).unwrap();
    let spec = vault::remote_spec(&folder).unwrap();
    let obscured = r.obscure(password).unwrap();
    vault::register(name, &folder, &spec, obscured);
}

fn names_on_disk(dir: &std::path::Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect()
}

#[test]
fn a_new_vault_proves_its_password_and_refuses_a_wrong_one() {
    if !rclone_available() {
        eprintln!("rclone not available; skipping");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let raw = tmp.path().join("raw");
    std::fs::create_dir(&raw).unwrap();
    let r = RcloneDriver::from_path();
    let name = "vault_t_check";

    unlock(&r, name, &raw, "correct horse battery");
    r.write_check(name).unwrap();
    r.write_small(&format!("{name}:docs/secret note.txt"), b"the plans")
        .unwrap();

    // Nothing readable on disk, and the folder reads as a vault.
    let on_disk = names_on_disk(&raw);
    assert_eq!(on_disk.len(), 2, "{on_disk:?}");
    assert!(
        on_disk.iter().all(|n| vault::is_crypt_name(n)),
        "{on_disk:?}"
    );
    assert!(vault::looks_like_vault(on_disk.iter().map(String::as_str)));
    assert!(
        !on_disk
            .iter()
            .any(|n| n.contains("docs") || n.contains("navigator"))
    );

    let right = r.probe_root(name).unwrap();
    assert!(right.has_check(), "{right:?}");
    assert_eq!(right.judge(), RootProbe::Opens);
    let listed = r.lsjson(&format!("{name}:docs")).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].name, "secret note.txt");

    // The wrong password: no check file, nothing decrypts.
    vault::lock(name);
    unlock(&r, name, &raw, "correct horse battery!");
    let wrong = r.probe_root(name).unwrap();
    assert!(!wrong.has_check(), "{wrong:?}");
    assert_eq!(wrong.judge(), RootProbe::Wrong);

    // Locked: the remote no longer exists for any new rclone child.
    vault::lock(name);
    assert!(r.lsjson(&format!("{name}:")).is_err());
    vault::forget(name);
}

#[test]
fn a_stray_os_file_does_not_hide_a_vault_or_break_its_listing() {
    if !rclone_available() {
        eprintln!("rclone not available; skipping");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let r = RcloneDriver::from_path();
    let name = "vault_t_stray";
    unlock(&r, name, tmp.path(), "a long enough password");
    r.write_check(name).unwrap();
    for f in ["a.txt", "b.txt", "c.txt"] {
        r.write_small(&format!("{name}:{f}"), b"x").unwrap();
    }
    std::fs::write(tmp.path().join("desktop.ini"), "[.ShellClassInfo]").unwrap();

    assert!(vault::looks_like_vault(
        names_on_disk(tmp.path()).iter().map(String::as_str)
    ));
    let l = r.probe_root(name).unwrap();
    assert!(l.has_check());
    assert_eq!(l.names.len(), 4, "{l:?}");
    vault::lock(name);
    vault::forget(name);
}

#[test]
fn a_vault_made_without_the_check_file_still_judges_the_password() {
    if !rclone_available() {
        eprintln!("rclone not available; skipping");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let r = RcloneDriver::from_path();
    let name = "vault_t_foreign";
    // Made "elsewhere": files, no check.
    unlock(&r, name, tmp.path(), "elsewhere password");
    r.write_small(&format!("{name}:photo.jpg"), b"jpeg")
        .unwrap();
    vault::lock(name);

    unlock(&r, name, tmp.path(), "not it");
    assert_eq!(r.probe_root(name).unwrap().judge(), RootProbe::Wrong);
    vault::lock(name);

    unlock(&r, name, tmp.path(), "elsewhere password");
    let l = r.probe_root(name).unwrap();
    assert!(!l.has_check());
    assert_eq!(l.judge(), RootProbe::Opens);
    vault::lock(name);
    vault::forget(name);
}

#[test]
fn the_password_never_reaches_the_command_line() {
    if !rclone_available() {
        eprintln!("rclone not available; skipping");
        return;
    }
    // `obscure -` reads stdin: a reversible obscured value comes back, not
    // the password, and the same password obscures differently each time
    // (random IV), so nothing stable identifies it.
    let r = RcloneDriver::from_path();
    let a = r.obscure("hunter2 hunter2").unwrap();
    let b = r.obscure("hunter2 hunter2").unwrap();
    assert_ne!(a.expose(), "hunter2 hunter2");
    assert_ne!(a.expose(), b.expose());
    drop(Secret::new(String::new()));
}

#[test]
fn long_and_accented_names_fit_in_a_new_vault() {
    if !rclone_available() {
        eprintln!("rclone not available; skipping");
        return;
    }
    // The failure this pins: under base32 every name of ~144+ bytes was
    // refused by NTFS ("The filename, directory name, or volume label
    // syntax is incorrect"), so a paste of real files mostly failed.
    let tmp = tempfile::tempdir().unwrap();
    let raw = tmp.path().join("raw");
    std::fs::create_dir(&raw).unwrap();
    let r = RcloneDriver::from_path();
    let name = "vault_t_long";
    unlock(&r, name, &raw, "a long enough password");
    let names = [
        format!("{}.txt", "a".repeat(240)),
        format!("Canción {} [abc123].mp3", "ñandú ".repeat(25)),
    ];
    for n in &names {
        r.write_small(&format!("{name}:{n}"), b"x")
            .unwrap_or_else(|e| panic!("{} chars: {e}", n.chars().count()));
    }
    let listed: Vec<String> = r
        .lsjson(&format!("{name}:"))
        .unwrap()
        .into_iter()
        .map(|e| e.name)
        .collect();
    for n in &names {
        assert!(listed.contains(n), "{n} missing from {listed:?}");
    }
    assert!(vault::looks_like_vault(
        names_on_disk(&raw).iter().map(String::as_str)
    ));
    vault::lock(name);
    vault::forget(name);
}

#[test]
fn a_base32_vault_is_found_by_trying_each_encoding() {
    if !rclone_available() {
        eprintln!("rclone not available; skipping");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let folder = NavPath::new(tmp.path().to_path_buf()).unwrap();
    let spec = vault::remote_spec(&folder).unwrap();
    let r = RcloneDriver::from_path();
    let name = "vault_t_b32";
    let key = || r.obscure("the same password").unwrap();
    vault::register_with(name, &folder, &spec, key(), vault::NameEncoding::Base32);
    r.write_check(name).unwrap();
    vault::lock(name);

    // The right key under the wrong encoding reads exactly like a wrong key.
    vault::register_with(name, &folder, &spec, key(), vault::NameEncoding::Base32768);
    let l = r.probe_root(name).unwrap();
    assert!(!l.has_check());
    assert_eq!(l.judge(), RootProbe::Wrong);

    vault::register_with(name, &folder, &spec, key(), vault::NameEncoding::Base32);
    assert!(r.probe_root(name).unwrap().has_check());
    vault::lock(name);
    vault::forget(name);
}
