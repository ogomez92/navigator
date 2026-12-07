//! File-backed cross-instance clipboard + operation history.
//!
//! The Windows clipboard is intentionally not used — copy/cut/paste in
//! navigator is an rclone batch operation, not OLE `IDataObject` shell
//! integration, and polluting the OS clipboard with navigator's own idea
//! of "selected files" would fight whatever the user is actually doing
//! in other apps.
//!
//! Instead, state lives in a small JSON file next to the executable:
//!
//! - `clipboard.json`         — the current clip (sources + cut flag).
//!   Read on every paste, written on every copy/cut/append. Two
//!   navigator instances share it automatically.
//! - `clipboard_history.json` — rolling log of recent operations (copy,
//!   cut, paste, delete). Feeds the File menu's "Recent operations"
//!   submenu so users can re-seed the clipboard from a past action.
//!
//! Portability: `<exe_dir>` matches where `config.toml` and `plugins/`
//! already live (see `navigator_config::exe_dir`), so the whole app is
//! still a single drop-in folder.

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// Max history entries kept on disk / shown in the menu.
pub const MAX_HISTORY: usize = 20;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ClipFile {
    /// Absolute source paths, in the order they were added.
    #[serde(default)]
    pub sources: Vec<String>,
    /// `true` = cut (move on paste). `false` = copy.
    #[serde(default)]
    pub cut: bool,
    /// Unix timestamp in seconds of the last mutation.
    #[serde(default)]
    pub ts: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HistoryEntry {
    /// "copy" | "cut" | "append-copy" | "append-cut" | "paste" | "delete" |
    /// "rename" | "undo".
    pub kind: String,
    pub sources: Vec<String>,
    /// Destination folder for `paste`, the new path for `rename`; `None`
    /// otherwise.
    #[serde(default)]
    pub dest: Option<String>,
    pub ts: u64,
    /// Ties the entry to this session's undo stack, which is how the ops
    /// window knows whether it can still be undone without stat-ing a
    /// single file. 0 = written by a build that predates ids.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub id: u64,
    /// Paste: the clipboard was a cut, so the items were moved.
    #[serde(default, skip_serializing_if = "is_false")]
    pub cut: bool,
    /// Delete: where the items went — [`DELETE_TRASH`] and friends.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub method: String,
    /// Undo: the label of the operation it reversed.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub undid: String,
}

fn is_zero(v: &u64) -> bool {
    *v == 0
}

fn is_false(v: &bool) -> bool {
    !*v
}

/// Delete methods recorded in [`HistoryEntry::method`].
pub const DELETE_TRASH: &str = "trash";
pub const DELETE_PERMANENT: &str = "permanent";
pub const DELETE_NETWORK: &str = "network";
pub const DELETE_REMOTE: &str = "remote";

impl HistoryEntry {
    /// A fresh entry stamped with the current time and a new id.
    pub fn new(kind: &str, sources: Vec<String>) -> Self {
        Self {
            kind: kind.into(),
            sources,
            ts: now_ts(),
            id: new_id(),
            ..Default::default()
        }
    }
}

/// Process-unique, and unique across instances sharing the history file
/// for any practical purpose: seeded from the clock, then counted.
fn new_id() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let seed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(1)
        | 1;
    let _ = NEXT.compare_exchange(0, seed, Ordering::Relaxed, Ordering::Relaxed);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Whether an entry can still be undone from this session. Answered from
/// the in-memory undo stack, never from the disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UndoStatus {
    /// Still on the undo stack.
    CanUndo,
    /// Undone this session (by Ctrl+Z or from the ops window).
    Undone,
    /// Never undoable, from an earlier session, or pushed off the stack.
    No,
}

pub fn clip_path() -> PathBuf {
    exe_dir().join("clipboard.json")
}

pub fn history_path() -> PathBuf {
    exe_dir().join("clipboard_history.json")
}

fn exe_dir() -> PathBuf {
    navigator_config::exe_dir().unwrap_or_else(|_| PathBuf::from("."))
}

pub fn now_ts() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// A clip naming anything inside an encrypted folder. Held here, never
/// written to `clipboard.json`: the decrypted names would sit next to the
/// exe in plain text. The price is that a peer instance can't paste it.
static PRIVATE_CLIP: parking_lot::Mutex<Option<ClipFile>> = parking_lot::Mutex::new(None);

pub fn load_clip() -> ClipFile {
    let file = match std::fs::read_to_string(clip_path()) {
        Ok(s) => serde_json::from_str(&s).unwrap_or_default(),
        Err(_) => ClipFile::default(),
    };
    newer_clip(PRIVATE_CLIP.lock().clone(), file)
}

/// The private clip when it is at least as recent as the file's. Pure.
fn newer_clip(private: Option<ClipFile>, file: ClipFile) -> ClipFile {
    match private {
        Some(p) if p.ts >= file.ts => p,
        _ => file,
    }
}

/// Whether `c` names anything in an encrypted folder.
fn mentions_vault(paths: &[String]) -> bool {
    paths
        .iter()
        .any(|s| navigator_rclone::vault::is_vault_path_str(s))
}

pub fn save_clip(c: &ClipFile) {
    if mentions_vault(&c.sources) {
        *PRIVATE_CLIP.lock() = Some(c.clone());
        return;
    }
    *PRIVATE_CLIP.lock() = None;
    if let Ok(s) = serde_json::to_string_pretty(c) {
        let _ = std::fs::write(clip_path(), s);
    }
}

/// Forget a clip that points into an encrypted folder — called when the
/// folders lock, so a paste can't reach into one that is now locked.
pub fn drop_private_clip() {
    *PRIVATE_CLIP.lock() = None;
}

pub fn load_history() -> Vec<HistoryEntry> {
    match std::fs::read_to_string(history_path()) {
        Ok(s) => serde_json::from_str(&s).unwrap_or_default(),
        Err(_) => Vec::new(),
    }
}

/// Push a new entry at the front, cap at `MAX_HISTORY`.
///
/// **Queued, not written inline.** Every copy / cut / paste / delete calls
/// this from the UI thread, and the write is a read-modify-write of the
/// *whole* file: each of the 20 retained entries holds the complete source
/// list of its operation, so a user who copies 50k files a few times is
/// asking the message pump to parse and re-serialise millions of path
/// strings on the next Ctrl+C. The work goes to a single dedicated thread
/// instead, which keeps the writes ordered — a per-call `thread::spawn`
/// would race and could drop entries.
///
/// Readers (`load_history`, the File menu, the ops window) may therefore
/// miss an entry that is still in flight. That is already true of the
/// peer-instance case the file format exists to support, and the window
/// is one file write wide.
pub fn push_history(entry: HistoryEntry) {
    // The history file is plain JSON next to the exe; an operation inside
    // an encrypted folder would put its decrypted names in it.
    if mentions_vault(&entry.sources)
        || entry
            .dest
            .as_deref()
            .is_some_and(|d| mentions_vault(&[d.to_string()]))
    {
        return;
    }
    let _ = history_writer().send(HistoryCmd::Push(entry));
}

/// Block until every queued history entry has hit disk, or `timeout`
/// elapses. Called once on shutdown: the process exits via
/// `std::process::exit`, which kills the writer thread where it stands, so
/// without this a copy immediately followed by Alt+F4 would lose its
/// history entry. Bounded because a stuck disk must not stop the app from
/// closing.
pub fn flush_history(timeout: std::time::Duration) {
    // Peek rather than `history_writer()`: a session that never touched
    // the clipboard has no writer, and starting one purely to flush it
    // would spawn a thread on the way out the door.
    let Some(tx) = HISTORY_TX.get() else {
        return;
    };
    let (ack_tx, ack_rx) = crossbeam_channel::bounded::<()>(1);
    if tx.send(HistoryCmd::Flush(ack_tx)).is_err() {
        return;
    }
    let _ = ack_rx.recv_timeout(timeout);
}

enum HistoryCmd {
    Push(HistoryEntry),
    /// Replied to once every `Push` queued ahead of it has been written.
    Flush(crossbeam_channel::Sender<()>),
}

static HISTORY_TX: std::sync::OnceLock<crossbeam_channel::Sender<HistoryCmd>> =
    std::sync::OnceLock::new();

/// Sender into the history-writer thread, started on first use.
fn history_writer() -> &'static crossbeam_channel::Sender<HistoryCmd> {
    HISTORY_TX.get_or_init(|| {
        let (tx, rx) = crossbeam_channel::unbounded::<HistoryCmd>();
        std::thread::Builder::new()
            .name("navigator-history".into())
            .spawn(move || {
                while let Ok(cmd) = rx.recv() {
                    match cmd {
                        HistoryCmd::Push(entry) => write_history_entry(entry),
                        HistoryCmd::Flush(ack) => {
                            let _ = ack.send(());
                        }
                    }
                }
            })
            .expect("spawn history writer");
        tx
    })
}

/// The actual read-modify-write. Separated from [`push_history`] so it can
/// be exercised synchronously in tests without going through the thread.
fn write_history_entry(entry: HistoryEntry) {
    let mut entries = load_history();
    entries.insert(0, entry);
    if entries.len() > MAX_HISTORY {
        entries.truncate(MAX_HISTORY);
    }
    if let Ok(s) = serde_json::to_string_pretty(&entries) {
        let _ = std::fs::write(history_path(), s);
    }
}

/// How many paths the detail pane lists before it gives a count instead.
/// High enough that "what exactly did I delete?" is answered in full for
/// any ordinary selection; a cap at all only so a 50k-file batch doesn't
/// turn the pane into a multi-megabyte edit control.
pub const DETAIL_HEAD: usize = 1000;

/// Multi-line detail view of a history entry. Shown in the ops history
/// window's bottom pane when the user highlights a row: what was done,
/// where the items went, whether it can still be undone (and if not,
/// why), then every path the operation touched up to [`DETAIL_HEAD`].
/// Pure — `status` comes from the in-memory undo stack, nothing here
/// touches the disk.
pub fn entry_details(e: &HistoryEntry, status: UndoStatus) -> String {
    let n = e.sources.len();
    let mut s = String::new();
    s.push_str(&format!("Operation: {}\n", operation_line(e)));
    s.push_str(&format!("When:      {}\n", format_ts(e.ts)));
    s.push_str(&format!("Undo:      {}\n", undo_line(e, status)));
    s.push_str(&format!("Items:     {}\n", n));
    // Source roots — one line summarising which directories the op
    // touched. Dedup so a batch of 50 files from one folder still shows
    // one entry, and heterogeneous drives both show up without
    // pretending they share a root.
    let roots = distinct_parents(&e.sources);
    if !roots.is_empty() {
        s.push_str(&format!("From:      {}\n", roots.join(", ")));
    }
    match e.kind.as_str() {
        "paste" => {
            if let Some(dst) = e.dest.as_deref() {
                s.push_str(&format!("Dest:      {}\n", dst));
            }
        }
        "rename" => {
            if let Some(dst) = e.dest.as_deref() {
                s.push_str(&format!("New name:  {}\n", dst));
            }
        }
        "delete" if e.method == DELETE_TRASH => {
            if let Some(t) = trash_location(e) {
                s.push_str(&format!("Now in:    {}\n", t));
            }
        }
        _ => {}
    }

    let header = match e.kind.as_str() {
        "paste" if e.cut => "\nMoved:\n",
        "paste" => "\nCopied:\n",
        "delete" => "\nDeleted:\n",
        "rename" => "\nRenamed:\n",
        _ => "\nPaths:\n",
    };
    s.push_str(header);
    for p in e.sources.iter().take(DETAIL_HEAD) {
        s.push_str("  ");
        s.push_str(p);
        s.push('\n');
    }
    if n > DETAIL_HEAD {
        s.push_str(&format!("  … {} more not shown\n", n - DETAIL_HEAD));
    }
    s
}

/// The "Operation:" line: the verb plus, where it matters, what became of
/// the items — whether a delete can be got back is the first thing
/// someone reading this needs.
fn operation_line(e: &HistoryEntry) -> String {
    match e.kind.as_str() {
        "copy" => "Copy to clipboard".into(),
        "cut" => "Cut to clipboard".into(),
        "append-copy" => "Append to copy clipboard".into(),
        "append-cut" => "Append to cut clipboard".into(),
        "paste" if e.cut => "Paste (move)".into(),
        "paste" => "Paste (copy)".into(),
        "rename" => "Rename".into(),
        "undo" if e.undid.is_empty() => "Undo".into(),
        "undo" => format!("Undo of: {}", e.undid),
        "delete" => match e.method.as_str() {
            DELETE_TRASH => "Delete — moved to the trash".into(),
            DELETE_PERMANENT => "Permanent delete".into(),
            DELETE_NETWORK => "Delete on a network share (by Windows)".into(),
            DELETE_REMOTE => "Delete on a remote".into(),
            _ => "Delete".into(),
        },
        other => other.into(),
    }
}

/// The "Undo:" line. When it can't be undone, say why — "no" alone reads
/// as "it's gone", which for a trash delete from an earlier session is
/// not true.
fn undo_line(e: &HistoryEntry, status: UndoStatus) -> String {
    match status {
        UndoStatus::CanUndo => "available — press Undo (Ctrl+Z undoes the newest)".into(),
        UndoStatus::Undone => "already undone".into(),
        UndoStatus::No => match (e.kind.as_str(), e.method.as_str()) {
            ("delete", DELETE_PERMANENT) => "not possible — deleted for good".into(),
            ("delete", DELETE_REMOTE) => "not possible — remote deletes are permanent".into(),
            ("delete", DELETE_NETWORK) => {
                "not from here — Windows deleted it; check the share's recycle bin, if it has one"
                    .into()
            }
            ("delete", DELETE_TRASH) => match trash_location(e) {
                Some(t) => format!(
                    "not from here (earlier session) — the items stay in {} until the trash is emptied",
                    t
                ),
                None => "not from here (earlier session)".into(),
            },
            ("rename", _) => "not from here — rename it back".into(),
            ("undo", _) => "—".into(),
            _ => "not available (earlier session, or no longer on the undo list)".into(),
        },
    }
}

/// `<volume>\.trash` for a trash delete — pure path arithmetic on the
/// first source, the same rule `trash_dir_on_volume_of` stages under.
fn trash_location(e: &HistoryEntry) -> Option<String> {
    let first = e.sources.first()?;
    let root = crate::app::volume_root_of(std::path::Path::new(first))?;
    Some(root.join(".trash").to_string_lossy().into_owned())
}

/// Distinct parent directories across `paths`, preserving first-seen
/// order. Empty parents (bare filenames) are dropped — the user can
/// read those straight off the per-path list below.
fn distinct_parents(paths: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for p in paths {
        let parent = std::path::Path::new(p)
            .parent()
            .map(|x| x.to_string_lossy().to_string())
            .unwrap_or_default();
        if parent.is_empty() {
            continue;
        }
        if !out.iter().any(|x| x == &parent) {
            out.push(parent);
        }
    }
    out
}

/// Unix seconds → human-readable timestamp. Also used by the backup
/// module's picker labels, hence `pub(crate)`.
pub(crate) fn format_ts(ts: u64) -> String {
    // Convert Unix seconds → FILETIME (100-ns since 1601) so we reuse
    // the existing formatter without pulling in chrono.
    if ts == 0 {
        return "—".to_string();
    }
    let ticks = ts
        .saturating_mul(10_000_000)
        .saturating_add(116_444_736_000_000_000);
    let out = crate::listview::format_filetime(ticks);
    if out.is_empty() { ts.to_string() } else { out }
}

/// Short human-readable label for an entry.
pub fn entry_label(e: &HistoryEntry) -> String {
    let n = e.sources.len();
    let first = e
        .sources
        .first()
        .and_then(|p| std::path::Path::new(p).file_name())
        .and_then(|s| s.to_str())
        .unwrap_or("?");
    let suffix = if n > 1 {
        format!(" (+{} more)", n - 1)
    } else {
        String::new()
    };
    let dest_name = || {
        e.dest
            .as_deref()
            .and_then(|p| std::path::Path::new(p).file_name())
            .and_then(|s| s.to_str())
            .unwrap_or("?")
    };
    match e.kind.as_str() {
        "paste" => {
            let verb = if e.cut { "Paste (move)" } else { "Paste" };
            format!("{} {}{} → {}", verb, first, suffix, dest_name())
        }
        "rename" => format!("Rename {} → {}", first, dest_name()),
        "undo" if !e.undid.is_empty() => format!("Undo: {}", e.undid),
        other => {
            let verb = match (other, e.method.as_str()) {
                ("copy", _) => "Copy",
                ("cut", _) => "Cut",
                ("append-copy", _) => "Append copy",
                ("append-cut", _) => "Append cut",
                ("delete", DELETE_PERMANENT) => "Permanently delete",
                ("delete", DELETE_TRASH) => "Delete to trash",
                ("delete", _) => "Delete",
                ("undo", _) => "Undo",
                _ => other,
            };
            format!("{} {}{}", verb, first, suffix)
        }
    }
}

/// Whether "Put on clipboard" means anything for this entry: only
/// operations whose sources are still meant to exist where they were. A
/// delete's sources are gone by definition, an undo's are whatever it
/// moved, and a rename's old name no longer exists.
pub fn can_put_on_clipboard(e: &HistoryEntry) -> bool {
    matches!(
        e.kind.as_str(),
        "copy" | "cut" | "append-copy" | "append-cut" | "paste"
    ) && !e.sources.is_empty()
}

/// Where "Go to" takes the user, as a path to land the caret on: the
/// pasted copy of the first item inside the paste's destination, a
/// rename's new name, otherwise the first source — for a delete that
/// opens the folder it was deleted from (and lands on the item again if
/// it has been restored).
pub fn goto_target(e: &HistoryEntry) -> Option<String> {
    let first = e.sources.first();
    match e.kind.as_str() {
        "paste" => {
            let dest = e.dest.as_deref()?;
            let name = first
                .and_then(|p| std::path::Path::new(p).file_name())
                .map(|n| n.to_string_lossy().into_owned());
            Some(match name {
                Some(n) => std::path::Path::new(dest)
                    .join(n)
                    .to_string_lossy()
                    .into_owned(),
                None => dest.to_string(),
            })
        }
        "rename" => e.dest.clone().or_else(|| first.cloned()),
        _ => first.cloned(),
    }
}

/// One row of the ops window's list: the label, the folder it happened
/// in, when, and whether it can still be undone — enough to tell "the
/// delete I regret" apart from the others without opening each one.
pub fn row_label(e: &HistoryEntry, status: UndoStatus) -> String {
    let mut s = entry_label(e);
    if !matches!(e.kind.as_str(), "paste" | "rename" | "undo")
        && let Some(dir) = e
            .sources
            .first()
            .and_then(|p| std::path::Path::new(p).parent())
            .map(|p| {
                p.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    // A drive root has no file name; show it whole.
                    .unwrap_or_else(|| p.to_string_lossy().into_owned())
            })
            .filter(|d| !d.is_empty())
    {
        s.push_str(&format!(" in {}", dir));
    }
    s.push_str(&format!(", {}", format_ts(e.ts)));
    match status {
        UndoStatus::CanUndo => s.push_str(", can undo"),
        UndoStatus::Undone => s.push_str(", undone"),
        UndoStatus::No => {}
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_newer_clip_wins_between_memory_and_file() {
        let clip = |ts, s: &str| ClipFile {
            sources: vec![s.into()],
            cut: false,
            ts,
        };
        assert_eq!(
            newer_clip(Some(clip(5, "mem")), clip(4, "file")).sources[0],
            "mem"
        );
        assert_eq!(
            newer_clip(Some(clip(5, "mem")), clip(5, "file")).sources[0],
            "mem"
        );
        assert_eq!(
            newer_clip(Some(clip(5, "mem")), clip(6, "file")).sources[0],
            "file"
        );
        assert_eq!(newer_clip(None, clip(1, "file")).sources[0], "file");
    }

    #[test]
    fn vault_paths_are_told_from_ordinary_ones() {
        use navigator_core::NavPath;
        use navigator_rclone::vault;
        vault::register(
            "vault_clip_test",
            &NavPath::new(r"C:\vault").unwrap(),
            r"C:\vault",
            vault::Secret::new("o".into()),
        );
        assert!(mentions_vault(&["vault_clip_test:taxes/2025.pdf".into()]));
        assert!(mentions_vault(&[
            NavPath::remote("vault_clip_test", "a").to_string()
        ]));
        assert!(!mentions_vault(&[
            r"C:\proj\a.txt".into(),
            "gdrive:a".into()
        ]));
        vault::forget("vault_clip_test");
    }

    fn sources(n: usize) -> Vec<String> {
        (0..n).map(|i| format!(r"C:\proj\file{i}.txt")).collect()
    }

    fn entry(kind: &str, sources: Vec<String>) -> HistoryEntry {
        HistoryEntry {
            kind: kind.into(),
            sources,
            ..Default::default()
        }
    }

    #[test]
    fn delete_says_where_the_items_went_and_how_to_get_them_back() {
        let mut e = entry("delete", vec![r"C:\proj\a.txt".into()]);
        e.method = DELETE_TRASH.into();
        let s = entry_details(&e, UndoStatus::CanUndo);
        assert!(s.contains("Operation: Delete — moved to the trash"), "{s}");
        assert!(s.contains(r"Now in:    C:\.trash"), "{s}");
        assert!(s.contains("Undo:      available"), "{s}");
        assert!(s.contains(r"  C:\proj\a.txt"), "{s}");
        // From an earlier session the undo is gone but the files are not.
        let s = entry_details(&e, UndoStatus::No);
        assert!(
            s.contains(r"stay in C:\.trash until the trash is emptied"),
            "{s}"
        );
    }

    #[test]
    fn a_permanent_delete_never_reads_as_recoverable() {
        let mut e = entry("delete", vec![r"C:\proj\a.txt".into()]);
        e.method = DELETE_PERMANENT.into();
        assert_eq!(entry_label(&e), "Permanently delete a.txt");
        let s = entry_details(&e, UndoStatus::No);
        assert!(s.contains("Operation: Permanent delete"), "{s}");
        assert!(s.contains("deleted for good"), "{s}");
        assert!(!s.contains("Now in:"), "{s}");
    }

    #[test]
    fn row_label_names_folder_time_and_undo_state() {
        let mut e = entry("delete", vec![r"C:\proj\a.txt".into(), r"C:\proj\b".into()]);
        e.method = DELETE_TRASH.into();
        assert_eq!(
            row_label(&e, UndoStatus::CanUndo),
            "Delete to trash a.txt (+1 more) in proj, —, can undo"
        );
        assert_eq!(
            row_label(&e, UndoStatus::Undone),
            "Delete to trash a.txt (+1 more) in proj, —, undone"
        );
        assert_eq!(
            row_label(&e, UndoStatus::No),
            "Delete to trash a.txt (+1 more) in proj, —"
        );
        // A drive root has no folder name of its own.
        let e = entry("copy", vec![r"D:\x.bin".into()]);
        assert_eq!(row_label(&e, UndoStatus::No), r"Copy x.bin in D:\, —");
    }

    #[test]
    fn a_moving_paste_says_so() {
        let mut e = entry("paste", vec![r"C:\a\f.txt".into()]);
        e.dest = Some(r"D:\to".into());
        e.cut = true;
        assert_eq!(entry_label(&e), "Paste (move) f.txt → to");
        let s = entry_details(&e, UndoStatus::No);
        assert!(
            s.contains("Operation: Paste (move)") && s.contains("Moved:"),
            "{s}"
        );
    }

    #[test]
    fn undo_and_rename_entries_read_back() {
        let mut u = entry("undo", vec![r"C:\a\f.txt".into()]);
        u.undid = "Delete to trash f.txt".into();
        assert_eq!(entry_label(&u), "Undo: Delete to trash f.txt");
        let mut r = entry("rename", vec![r"C:\a\old.txt".into()]);
        r.dest = Some(r"C:\a\new.txt".into());
        assert_eq!(entry_label(&r), "Rename old.txt → new.txt");
        assert_eq!(goto_target(&r).as_deref(), Some(r"C:\a\new.txt"));
        assert!(!can_put_on_clipboard(&r));
    }

    #[test]
    fn goto_lands_on_the_pasted_copy() {
        let mut e = entry("paste", vec![r"C:\a\f.txt".into(), r"C:\a\g".into()]);
        e.dest = Some(r"D:\to".into());
        assert_eq!(goto_target(&e).as_deref(), Some(r"D:\to\f.txt"));
        assert!(can_put_on_clipboard(&e));
        let mut d = entry("delete", vec![r"C:\a\f.txt".into()]);
        d.method = DELETE_TRASH.into();
        assert_eq!(goto_target(&d).as_deref(), Some(r"C:\a\f.txt"));
        assert!(!can_put_on_clipboard(&d));
    }

    #[test]
    fn old_history_files_still_load() {
        // Written before ids/method/cut existed.
        let v: Vec<HistoryEntry> =
            serde_json::from_str(r#"[{"kind":"delete","sources":["C:\\a"],"dest":null,"ts":5}]"#)
                .unwrap();
        assert_eq!(v[0].id, 0);
        assert!(v[0].method.is_empty() && !v[0].cut);
    }

    #[test]
    fn ids_are_unique() {
        let a = HistoryEntry::new("copy", vec![]);
        let b = HistoryEntry::new("copy", vec![]);
        assert_ne!(a.id, 0);
        assert_ne!(a.id, b.id);
    }

    #[test]
    fn copy_details_show_paths_and_count() {
        let e = HistoryEntry {
            kind: "copy".into(),
            sources: sources(3),
            dest: None,
            ts: 0,
            ..Default::default()
        };
        let s = entry_details(&e, UndoStatus::No);
        assert!(s.contains("Operation: Copy to clipboard"));
        assert!(s.contains("Items:     3"));
        assert!(s.contains(r"C:\proj\file0.txt"));
        assert!(
            s.contains("From:      C:\\proj"),
            "common parent missing:\n{s}"
        );
        assert!(!s.contains("Dest:"));
    }

    #[test]
    fn paste_details_show_dest() {
        let e = HistoryEntry {
            kind: "paste".into(),
            sources: sources(2),
            dest: Some(r"D:\backup".into()),
            ts: 0,
            ..Default::default()
        };
        let s = entry_details(&e, UndoStatus::No);
        assert!(s.contains("Operation: Paste (copy)"));
        assert!(s.contains(r"Dest:      D:\backup"));
        assert!(s.contains("Copied:"));
    }

    #[test]
    fn delete_details_use_deleted_header() {
        let e = HistoryEntry {
            kind: "delete".into(),
            sources: sources(1),
            dest: None,
            ts: 0,
            ..Default::default()
        };
        let s = entry_details(&e, UndoStatus::No);
        assert!(s.contains("Operation: Delete"));
        assert!(s.contains("Deleted:"));
    }

    #[test]
    fn large_batch_truncates_after_head() {
        let e = HistoryEntry {
            kind: "copy".into(),
            sources: sources(DETAIL_HEAD + 70),
            dest: None,
            ts: 0,
            ..Default::default()
        };
        let s = entry_details(&e, UndoStatus::No);
        assert!(s.contains(&format!("Items:     {}", DETAIL_HEAD + 70)));
        assert!(
            s.contains("… 70 more not shown"),
            "truncation tail missing:\n{s}"
        );
        // First few listed, last few elided.
        assert!(s.contains(r"C:\proj\file0.txt"));
        assert!(!s.contains(&format!(r"C:\proj\file{}.txt", DETAIL_HEAD + 69)));
    }

    #[test]
    fn heterogeneous_parents_list_all_distinct_roots() {
        let e = HistoryEntry {
            kind: "copy".into(),
            sources: vec![r"C:\a\1.txt".into(), r"D:\b\2.txt".into()],
            dest: None,
            ts: 0,
            ..Default::default()
        };
        let s = entry_details(&e, UndoStatus::No);
        assert!(
            s.contains(r"From:      C:\a, D:\b"),
            "expected both roots comma-separated, got:\n{s}"
        );
    }

    #[test]
    fn repeated_parents_deduped_in_from_line() {
        // Batch of 3 files from same folder → `From:` shows it once.
        let e = HistoryEntry {
            kind: "copy".into(),
            sources: vec![
                r"C:\proj\a.rs".into(),
                r"C:\proj\b.rs".into(),
                r"C:\proj\c.rs".into(),
            ],
            dest: None,
            ts: 0,
            ..Default::default()
        };
        let s = entry_details(&e, UndoStatus::No);
        // Count occurrences of the path — should be 1 on the From line.
        let from_lines: Vec<&str> = s.lines().filter(|l| l.starts_with("From:")).collect();
        assert_eq!(from_lines.len(), 1);
        assert_eq!(from_lines[0], r"From:      C:\proj");
    }
}
