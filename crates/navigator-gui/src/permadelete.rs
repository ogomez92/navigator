//! Permanent delete (Ctrl+Shift+Delete): the pure half.
//!
//! The dialog that guards a permanent delete names what is about to go —
//! names only, like Explorer and Finder: sizing it meant walking every
//! folder before the dialog could open. Its wording and truncation are
//! built here so they are unit-tested. The impure driver is
//! `AppState::op_permanent_delete` → `confirm_permanent_delete_survey`
//! (dialog on the UI thread) → `WorkerCtx::run_permanent_delete`.

/// Items listed by name before the list is cut off with "… and N more".
/// A `MessageBoxW` has no scrollbar, so a Ctrl+A over a big folder must
/// not produce a dialog taller than the screen.
pub const MAX_LISTED: usize = 15;

/// The confirmation body: a warning and one line per item, folders
/// marked as such. The headline count is always the whole selection,
/// even when the list is truncated.
pub fn confirm_body(items: &[(String, bool)]) -> String {
    let n = items.len();
    let mut body = format!(
        "Permanently delete {} {}?\n\
         This skips .trash — there is no undo.\n\n",
        n,
        if n == 1 { "item" } else { "items" },
    );
    for (name, is_dir) in items.iter().take(MAX_LISTED) {
        body.push_str("• ");
        body.push_str(name);
        if *is_dir {
            body.push_str(" (folder)");
        }
        body.push('\n');
    }
    if n > MAX_LISTED {
        body.push_str(&format!("… and {} more\n", n - MAX_LISTED));
    }
    body
}

/// The sentence spoken once the delete has run.
pub fn summary(ok: usize, failed: usize) -> String {
    match failed {
        0 => format!(
            "permanently deleted {} {}",
            ok,
            if ok == 1 { "item" } else { "items" }
        ),
        f => format!("permanently deleted {}, {} failed", ok, f),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(name: &str, is_dir: bool) -> (String, bool) {
        (name.into(), is_dir)
    }

    #[test]
    fn body_names_every_item_and_marks_folders() {
        let body = confirm_body(&[item("a.txt", false), item("photos", true)]);
        assert!(body.starts_with("Permanently delete 2 items?"), "{body}");
        assert!(body.contains("• a.txt\n"), "{body}");
        assert!(body.contains("• photos (folder)\n"), "{body}");
    }

    #[test]
    fn a_single_item_is_singular() {
        let body = confirm_body(&[item("x", false)]);
        assert!(body.starts_with("Permanently delete 1 item?"), "{body}");
    }

    #[test]
    fn the_list_is_truncated_but_the_count_is_not() {
        let items: Vec<(String, bool)> = (0..40).map(|i| item(&format!("f{i}"), false)).collect();
        let body = confirm_body(&items);
        assert!(body.starts_with("Permanently delete 40 items?"), "{body}");
        assert!(body.contains("• f14\n"), "{body}");
        assert!(!body.contains("• f15\n"), "{body}");
        assert!(body.contains("… and 25 more\n"), "{body}");
    }

    #[test]
    fn summary_reports_failures() {
        assert_eq!(summary(1, 0), "permanently deleted 1 item");
        assert_eq!(summary(3, 0), "permanently deleted 3 items");
        assert_eq!(summary(2, 1), "permanently deleted 2, 1 failed");
    }
}
