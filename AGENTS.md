# AGENTS.md

This file provides guidance to Codex (Codex.ai/code) when working with code in this repository.

## Project

Accessible Windows file explorer, written in Rust. Windows-only (`x86_64-pc-windows-msvc`), Rust 1.95+, edition 2024, workspace resolver v3.

## Build & run

```
cargo build --release
cargo run --release [initial_path]
cargo test -p <crate>                 # run tests for a single crate
cargo test -p navigator-rclone log    # single test / module
cargo clippy --workspace --all-targets
cargo fmt --all
```

Personal install: `./r.sh` (Git Bash / WSL) or `r.cmd` (PowerShell / cmd) builds `--release` and copies `target/release/navigator.exe` to a personal bin dir as `x.exe`. Destination defaults to `~/stuff/bin/x.exe` (`%USERPROFILE%\stuff\bin\x.exe`) and is overridable via the `NAVIGATOR_INSTALL` env var.

Runtime env: `NAVIGATOR_LOG` sets the `tracing` `EnvFilter` (default `info`).

### Native dependencies

- **Prism** (screen-reader / TTS C library) is linked by `crates/navigator-prism/build.rs`.
  - Resolution: `PRISM_DIR` env var, else the prebuilt prism **vendored in the crate** at `crates/navigator-prism/vendor/prism-windows-x64` (dynamic-only, ~5 MB, checked into git) — a fresh clone builds with no external setup. Only `prism.*` is vendored; tolk is not needed.
  - Expects `<base>/dynamic/<profile>/lib/prism.lib` + `<base>/dynamic/<profile>/bin/prism.dll`. Build copies `prism.dll` next to the output binary. `--features static` switches to `static/<profile>/lib`, which is **not** vendored — set `PRISM_DIR` to a full distribution for static builds.
  - `<profile>` is `debug` for dev builds, `release` otherwise.
- **rclone** must be on `PATH` at runtime — all file operations shell out to it.
- **7z** must be on `PATH` for the Extract action (Ctrl+E). Missing binary surfaces as a prism announcement, not a dialog. See `[extraction]` config + `extract.rs`.

## Architecture

Thin binary, fat workspace. `crates/navigator/src/main.rs` only parses args + initializes tracing, then calls `navigator_gui::run`. Everything else lives in sibling crates.

### Crates (dependency direction: top → bottom)

- **`navigator`** — binary entry point.
- **`navigator-gui`** — Win32 window shell. The only crate that knows about HWNDs. Owns `AppState`, the message loop, the virtual `SysListView32`, plugin host wiring, speech sink, file watcher, and worker threads.
- **`navigator-config`** — TOML config at `<exe_dir>/config.toml` (never `%APPDATA%`). `ConfigHandle` is an `Arc<RwLock<Config>>` clone-able handle. Also defines shortcut actions.
- **`navigator-plugin-api`** — stable C ABI for plugins. Plugins are `cdylib` crates exporting `navigator_plugin_entry`. Strings crossing the boundary are `*const u8 + len` (UTF-8), everything `#[repr(C)]`. Loaded with `libloading`.
- **`navigator-prism`** — safe FFI wrapper around the prism C library. `Prism` is a process-wide singleton guarded by an `AtomicBool`; `Speaker` handles are `Send` but not `Sync`.
- **`navigator-rclone`** — rclone driver. Spawns `rclone` with `--use-json-log --stats=1s --transfers N`, parses each stdout line as a structured log record. Emits `OpEvent::{Progress, Log, Done}` on a crossbeam channel. Pre-flight `--dry-run` detects overwrites before the real op starts. `RcloneDriver::with_transfers(n)` sets `--transfers`; `AppState::clone_for_worker` re-reads `config.rclone.transfers_clamped()` on every spawn so a config save applies to the next op without a restart. `base_args()` is exposed for tests.
- **`navigator-fs`** — directory scanning via raw `FindFirstFileExW` with `FindExInfoBasic` + `FIND_FIRST_EX_LARGE_FETCH`. Exposes `read_dir`, `list_drives` (for the virtual "This PC" view), and `search_recursive`.
- **`navigator-core`** — shared value types (`NavPath`, `Entry`, `Selection`, `Event`, `Error`). No GUI / OS code; safe to use from plugins.
- **`plugins/sample`** — example plugin.

### Threading model

One UI thread (the Win32 message loop) and several workers. All cross-thread comms go through `crossbeam-channel` or Win32 `PostMessageW`. Worker names below are thread names / modules inside `navigator-gui`, not separate crates.

- **`navigator-scan`** — long-lived worker. Handles `ScanCmd::List` (directory scan) and `ScanCmd::Search` (recursive search). Posts results back as `WMAPP_DIR_LISTED` / `WMAPP_SEARCH_RESULTS`.
- **`navigator-plugin-nav`** — bridges plugin nav requests into `AppState::navigate` via a weak `Arc` so it dies with the app.
- **`navigator-rclone-op` / `navigator-batch-op` / `navigator-batch-delete`** — short-lived per-operation threads. They hold a `WorkerCtx` (cheap clone of rclone driver, speech sender, scan sender, optional progress handle) — never borrow `AppState`.
- **Speech sink** — `SpeechSink` owns its own thread; everything (plugins, workers, UI) just sends `Utterance` messages.
- **File watcher** — `notify::RecommendedWatcher` in `AppState.watcher`. Replaced on each navigation; dropping unsubscribes.

### Virtual ListView

The main control is `SysListView32` in `LVS_OWNERDATA` (virtual) mode. The backing store is `Model` in `navigator-gui/src/model.rs`. Row data is pulled on-demand via `LVN_GETDISPINFO`, so million-entry folders render instantly. Mutations don't rebuild the control — they update `Model` and send targeted `LVM_REDRAWITEMS` (`WMAPP_REDRAW_ROW`).

**Column visibility is dynamic.** `Name` always shows at iSubItem 0; `Size`/`Type`/`Modified` are toggled in `config.general.columns`. `ListView::create` walks `listview::visible_columns(&cols)` to insert only enabled columns, so the physical iSubItem indices are a *prefix* of the logical enum. `fill_dispinfo` must go through `listview::column_for_subitem(&cols, sub)` to recover the `LogicalColumn`; indexing with the old hard-coded `COL_NAME`/`COL_SIZE`/… constants is wrong once a column is hidden. Options → Columns commits via `AppState::reconfigure_listview_columns`, which posts `WMAPP_RECONFIGURE_COLUMNS` so the UI thread tears down + re-inserts columns and refreshes the virtual count. Sort keys (`SortMode::Type` included) are independent of column visibility: you can sort by Type with the Type column hidden.

### Input handling (landmines)

The Win32 input pipeline has two stages in the message pump and several interacting sources of truth. Getting these wrong silently breaks shortcuts.

- **Pump order is accelerators → IsDialogMessageW → TranslateMessage/DispatchMessage** (Petzold order). Reversing the first two lets `IsDialogMessageW` swallow `Ctrl+letter` / `Alt+letter` chords before the accel table sees them — every user-configured shortcut and every static `Ctrl+C/X/V/A/H/F` binding dies silently. Keep accel first.
- **Accel table deliberately omits VK_BACK, VK_DELETE, VK_RETURN.** Those are scoped to the listview via `SetWindowSubclass` in `crates/navigator-gui/src/listview.rs`, which posts `WM_COMMAND(Commands::{Back,Delete,OpenFocused})` to the parent only when the listview actually has focus. If those keys were in the global accel they would fire from inside the address-bar edit too, breaking editing (Backspace navigates up, Delete deletes the selection, Enter fires IDOK).
- **Enter routing.** `IsDialogMessageW` turns `VK_RETURN` into `WM_COMMAND(IDOK)` when no default button exists. The IDOK arm in `handle_command` routes by `GetFocus()` — listview → `open_focused`, address → `navigate_from_address`. Don't blindly call `navigate_from_address` on IDOK; that was the previous bug.
- **Model is source of truth for selection/focus.** `LVN_ITEMCHANGED` must be mirrored into `Model.selection` via `mirror_item_change` (diffs `uOldState` / `uNewState`). Without the mirror, `selected_paths()` / `focus()` are empty, so `op_copy` / `op_delete` / `open_focused` / `run_action` all no-op. `Selection::insert` / `remove` are idempotent for exactly this path; `toggle` flips and is wrong here.
- **Range multi-select needs a second notification.** Virtual (`LVS_OWNERDATA`) listviews fire `LVN_ODSTATECHANGED` (one `NMLVODSTATECHANGE` with `iFrom..=iTo`) for shift-click / shift-arrow / Ctrl+A, *not* per-row `LVN_ITEMCHANGED`. `mirror_range_change` handles it. Without that arm, multi-select rows never make it into `Model.selection` and every batch op says "nothing selected". **Do not apply the reported `iFrom..iTo` delta incrementally** — a multi-row gesture that crosses the anchor (Shift+Home/End, Shift+PageUp/Down, shift-click to the other side) deselects one block and selects another in one shot, and `insert`/`remove` over the single reported range leaves far-side rows stuck → the model selection drifts larger than the control's and looks "inverted". `mirror_range_change` instead calls `rebuild_selection_from_control`, which re-derives the model's selected set from the control via `LVM_GETNEXTITEM`/`LVNI_SELECTED` (the OS owns authoritative item state for owner-data). Single-row shift-arrow stays on the cheap `mirror_item_change` delta path.
- **Refocus after navigate-up.** `AppState.pending_focus: Mutex<Option<NavPath>>` stores the child path before `navigate_up` fires. The post-listing hook (`refocus_after_up` in `window.rs`) consumes it and calls `select_row`. For drive-root → This PC it matches via `navigator_fs::drive_path_from_display` inverse; for regular folders it matches by filename.
- **WM_SETFOCUS on the main hwnd redirects to the listview.** Without it Windows parks focus on the first tabstop (address bar) after first-show and alt-tab-back. Listview is what the user wants 99% of the time.
- **UNC bare shares.** Rust's `Path::is_absolute` returns `false` for `\\host\share` (prefix without root component). `NavPath::new` retries with a trailing `\` so IP-based shares like `\\100.86.173.34\media` navigate.
- **Default shortcuts are populated on first run only.** `default_actions()` seeds Copy / Cut / Paste / F2 / F5 / Hotspots etc. when no `config.toml` exists. There is intentionally **no migration chain** — this is a single-user tool, and if a stale config ever drifts from current defaults we delete `config.toml` and regenerate. Don't add a migration helper; just ship a breaking default change and expect the user to re-run.
- **Listview needs `LVS_EDITLABELS` for F2.** `LVM_EDITLABELW` is a silent no-op without that style. `LVN_BEGINLABELEDITW` / `LVN_ENDLABELEDITW` route the result to `op_rename`.
- **We drive type-ahead, not `SysListView32`.** The control's private prefix buffer is not clearable externally — a letter typed after navigating into a new folder would resume the old buffer. `AppState.type_ahead: Mutex<(String, Instant)>` is our own buffer; the listview subclass consumes `WM_CHAR` (returns `LRESULT(0)`) so the control never accumulates, and `AppState::reset_type_ahead()` runs at the top of every `navigate`. `type_ahead_step(ch)` appends + searches via `model.find_prefix`, auto-resetting after a >1s gap for Explorer-cadence.

### Archive extraction (Ctrl+E)

`extract.rs` shells out to `7z.exe` on `PATH`. Pure helpers (`is_extractable`, `parse_top_level_count`, `archive_stem`, `decide_dest`, `unique_dest`) are kept separate from `run_extract` so the wrap-folder decision and extension classification are unit-testable without spawning a process. `EXTRACTABLE_EXTENSIONS` is the source of truth — extend it, don't pre-filter elsewhere.

`AppState::op_extract` drops remote rclone paths (7z can't read `\\?\NavigatorRemote\...`), then validates `find_7z()` before spawning the worker. Two error paths announce via prism: "no extractable archives selected" and "7z not found on PATH".

**A selected folder is a sweep root.** `split_extract_selection` routes files to a direct extract and directories to `sweep_archives`, which walks the tree and extracts every archive it finds *in place*. Three rules, each with a test:

- **The sweep sees `SWEEP_EXTENSIONS`, not `EXTRACTABLE_EXTENSIONS`.** The full list is deliberately wide — 7-Zip opens `.exe` (SFX), `.jar`, `.msi`, `.apk`, `.iso` — and that width is only safe for a file the user pointed at. Swept recursively with the default `delete_when_extracted`, it would "extract" every binary in a source tree and then delete it.
- **The walk runs on `navigator-extract-survey`**, never the pump: unbounded IO. It posts `WMAPP_EXTRACT_SURVEYED` with `(targets, 7z path, body)`; the UI thread confirms and spawns the extractor. Same shape as the empty-trash survey.
- **A sweep always confirms first, defaulting to No** — one keystroke on a folder row can reach a whole drive, and the purge is a plain `remove_file` with no undo. A flat selection of archives keeps the old zero-dialog path.

**The purge deletes the volume set, not the file 7z was handed.** `purge_targets` does one `read_dir` and feeds the pure `volume_set`, which collects `movie.partN.rar` siblings (or old-style `movie.rNN` next to `movie.rar`); deleting part 1 alone leaves eight parts that are now unopenable. The sweep skips continuation volumes — 7-Zip pulls the set in from part 1, so queueing part 2 is one guaranteed failure per part.

**A numbered split set (`movie.7z.001`) is recognised by filename, not extension** — `split_volume` parses `<base>.<3+ digits>` and `is_extractable` asks it before the extension table. The base keeps its own extension: `is_sweepable` takes the set only when that base is itself sweepable (`foo.7z.001` yes, `foo.mkv.001` no), `archive_stem` falls through to `movie`, `is_continuation_volume` skips `.002`+, `volume_set` purges every numbered sibling, and `drop_covered_volumes` removes continuations whose first part is also selected so Ctrl+A over a set extracts once instead of failing N-1 times.

Wrap-folder rule (`decide_dest`): if `[extraction] create_folder = false` OR the archive already has ≤1 top-level entry → extract straight into the parent (no `name/name/...` double); otherwise wrap in `parent/<archive_stem>` deduped by `unique_dest`. `archive_stem` strips layered extensions so `foo.tar.gz` → `foo`.

**Both 7z calls (`l` and `x`) MUST set `CREATE_NO_WINDOW`** via the local `no_console` helper. Without it 7z pops a console that steals focus from the listview every archive — same flag the rclone driver uses.

**Every 7z call also gets a null stdin, and an encrypted archive asks for its password.** 7z prompts for a password on stdin, and with `CREATE_NO_WINDOW` nobody can see or answer it — an encrypted archive used to hang the extract worker forever. With stdin null the prompt reads EOF and 7z exits 255 with `Break signaled`; a password it was handed (`-p<pw>`) and refused shows as `Wrong password` (`Cannot open encrypted archive. Wrong password?` for encrypted headers, at open; `ERROR: Wrong password : <entry>` per file for contents-only encryption, *after* creating each output file empty). `password_state` classifies that stderr (the console strings are not localised). `run_extract` takes an `ask(name, retry)` closure — `spawn_extract` wires it to `app::ask_password(.., Kind::Archive, ..)`, which **sends** `WMAPP_PASSWORD` (shared with rustic) so the worker blocks on the modal; the window plays `SoundEvent::PasswordPrompt` as it opens, because a password box raised while the user is elsewhere is otherwise an op that looks hung. Header-encrypted archives ask at the listing; contents-only ones are spotted by `Encrypted = +` (`listing_is_encrypted`) and ask *before* `x`. The last password that worked is tried first on the next archive of the run (and a refusal of that one is not announced as "not accepted"); Cancel skips the archive and the run carries on. Two rules keep a wrong password from costing data: an encrypted archive that would unpack straight onto an existing top-level name gets a wrapper folder instead (`-y` would otherwise overwrite it with an empty file), and after a refusal the wrapper — or the single top-level entry, only if it didn't exist before — is removed before asking again. `an_encrypted_archive_asks_and_never_clobbers` pins all of it against the real 7z.

The Extract worker deliberately does NOT call `state.refresh()`. The notify watcher already folds new files into the listing via `Model::append_entries`, which keeps existing sort order and lands fresh entries at the bottom — provided `general.new_items_at_bottom` is true (the default; guarded by `new_items_at_bottom_default_is_on`). Don't add a refresh; it would re-sort and lose the user's anchor.

`opts.delete_when_extracted` only deletes on `7z x` exit-success. Failures keep the archive.

**Extract holds an `OpGuard` and its children die with us.** `spawn_extract` counts it in `ops_in_flight` — without that, Alt+F4 closed the window mid-extract with no warning. Both 7z calls go through `run_child`, which registers the child with the process-wide kill-on-close job (`navigator_rclone::kill_child_with_process`). `Command::status()` hands back no `Child` to register, and an unregistered 7z outlives us, unpacking into a folder nobody is watching and never purging. `run_zip` uses the same helper.

### Which engine runs a file operation

Most mutations run through `navigator-rclone` (progress, cancel, error reports and the elevated retry live there); use a direct OS call when it is plainly the better tool. Moving a local item into `.trash` is a plain rename with rclone as the per-item fallback — see `CLAUDE.md`.

Ctrl+Alt+V (paste from the OS clipboard) runs `SHFileOperationW` in a **detached child process** (`navigator --shell-op …`, see `shell_op.rs`) so the copy neither blocks the message pump nor dies when navigator closes. `CLAUDE.md`'s *Detached shell copy* section is authoritative.

> **This section is a summary. `CLAUDE.md` is the authoritative version** — see its *Conflict handling is mode-based, not per-item* and *Batching* sections. The per-item `Overwrite` / `Skip` prompt described in older revisions of this file no longer exists; `ItemChoice`, `prompt_item`, `BatchDecision` and `OverwritePolicy` were all deleted.

Conflict handling is **mode-based, decided once per batch**, not per file. A paste carries a `navigator_core::ConflictMode` — `AddNewOnly` (`--ignore-existing`), `Update` (`--update`, the default), `Replace` (`--ignore-times`), or `Mirror` (verb becomes `sync`, Paste special only). `RcloneDriver::conflicts` diffs two `--dry-run` passes to find what would actually be destroyed, and Ctrl+V prompts *only* when that comes back non-empty. `Mirror` is never honoured as a plain-paste default even if `config.toml` names it.

`Keep both` renames the whole selected item (`photos` → `photos (1)`) via `preflight::unique_numbered_path`; it never numbers files inside a merging directory. For copy paths the batch worker uses `Operation::CopyTo { src, dst }`; for cut paths `Operation::Rename { src, dst }`. `CopyTo` is distinct from `Copy { dest_dir, .. }` because `Copy` always keeps the source filename — don't shove a renamed destination through it.

Multi-file pastes collapse into one `rclone copy --files-from` invocation per source folder (`Operation::CopyBatch` / `MoveBatch`, partitioned by `navigator_gui::batch`). **Directories must never enter a `--files-from` list** — rclone ignores them silently and exits 0.

**Undo may only delete destinations that did not exist before the paste.** `op_paste` filters the undo record accordingly; without it Ctrl+Z deletes precisely the files the chosen mode protected.

**Progress is reported per user action, not per rclone invocation.** `navigator_gui::narrate` holds a `Meter` (weighted, monotonic across every invocation the action takes) and a `Cadence` (silent for the first interval, one utterance per interval, never repeating itself); `OpProgress` in `app.rs` drives them, the progress window and the cancel flag. `run_op` runs one invocation against a job-level `OpProgress` and must **not** post completion — that belongs to the job. `general.announce_interval_secs` defaults to 5. See CLAUDE.md's *Progress reporting* section.

### Finishing an operation must not move the user

**A background operation owns its files, not the user's location.** `WorkerCtx.refresh_target` is the folder captured at spawn and is only re-listed through `refresh_with_focus`, which checks `AppState::is_viewing` first — it used to post that listing unconditionally, so a long paste dragged the user out of whatever folder they had since browsed to. `AppState::refresh_dir(dir)` is the same rule for the workers without a `WorkerCtx` (shell-op reapers, remote purge, remote upload).

- **"Where the user is" is `nav_target`, not `model.cwd()`.** A navigation is a queued scan, so between the keypress and the listing arriving `cwd()` still names the folder being left; a worker trusting it re-listed the old folder, and since the scan worker is FIFO that listing landed *after* the user's and pulled them back. `navigate` publishes the destination; `settle_nav_target` retires it when the listing or `WMAPP_DIR_ERROR` lands. `effective_folder` is the pure rule, unit-tested.
- **`pending_focus` is scoped by `focus_target_belongs`** — a target belongs to the listing of its parent (drive roots to This PC). It is armed before the op runs, so an unrelated folder's listing would otherwise consume it and land the caret on a coincidentally same-named row or on row 0.
- **A re-listing of the folder on screen keeps the caret.** `WMAPP_DIR_LISTED` reads `Model::focused_name` before installing and restores it when nothing armed a target: row 0 is right for arriving somewhere new and wrong for F5 or an op finishing under you.
### Clipboard + undo + trash

- **Clipboard is file-backed**, not the Windows clipboard. `<exe_dir>/clipboard.json` holds `{sources, cut, ts}`; written by copy/cut/append, read by paste. Two running navigator instances share it automatically. The OS clipboard is untouched except by `op_copy_paths` (CF_UNICODETEXT on purpose).
- **Operation history** lives in `<exe_dir>/clipboard_history.json`, capped at `MAX_HISTORY` (20) rolling entries. Feeds File → Recent operations; `WM_INITMENUPOPUP` rebuilds the submenu each time from disk so peer instances' writes show up. Command IDs `Commands::RecentOpsBase..+20` route clicks to `op_restore_from_history`.
- **Undo stack is in-memory only** (`AppState.undo_stack: Mutex<Vec<UndoAction>>`, capped at 50). Variants: `ClipChange { prev }` (reverse copy/cut/append/restore) and `Paste { created, originals, cut_mode }` (copy-undo deletes `created`, cut-undo moves each back to its `originals[i]`) and `Delete { pairs: Vec<(trash, original)> }`. Push happens *before* spawning the worker so Ctrl+Z can reach even in-flight operations.
- **Paste arms `pending_focus`.** `run_batch` captures the first successfully created destination and calls `AppState::set_pending_focus` before `refresh()`, so `refocus_after_up` lands the caret on the pasted row by filename. Same pattern as undo-delete; relies on the weak `Arc<AppState>` in `WorkerCtx.state`.
- **Delete → trash, not purge.** `op_delete` renames each target to `<volume_root>/.trash/<unix_ts>_<counter>/<basename>` on the *same* drive (derived via `volume_root_of`) so the move is atomic — no cross-drive copy. The worker is `run_trash_batch`; undo is `run_revert_delete`, which skips targets whose original path is now re-occupied rather than clobbering. On successful undo the worker arms `AppState::set_pending_focus` with the first restored path, so the subsequent refresh lands the caret back on the recovered row — the worker reaches into `AppState` via the `Weak<AppState>` stored on `WorkerCtx.state` (set up in `AppState::new` via `self_weak: OnceCell<Weak<Self>>` so methods on `&self` can still hand workers a route back). Trash is never auto-purged; closing the app orphans the undo handle but the staged files remain.
- **Clipboard path validity is checked at paste/restore, not at copy.** `op_paste` filters sources via `NavPath::new`; `op_restore_from_history` partitions by `Path::exists()` and announces missing-count without touching the clip file if *all* paths are gone.

### Text viewer (Alt+Enter / Alt+L)

`viewer.rs` is a singleton top-level window with a readonly multiline EDIT + Close button. Used for any "here is a block of text, copy what you need" screen — currently `op_show_properties` (Alt+Enter) and `op_dump_tree` (Alt+L). Workers compute the text off the UI thread and post `WMAPP_VIEWER_SHOW` with a `Box<(title, body)>` payload; the window proc reclaims the box and calls `viewer::show`. On open the edit takes focus and gets `EM_SETSEL(0, -1)` so Ctrl+C copies immediately.

**Alt+Enter on a This PC row must not take the folder path.** The row is a display string (`"D: (Data)"`), not a path, so `cwd.join` builds an unstattable sentinel and the walk rendered a page of zeroes. `op_show_properties` routes `is_this_pc()` to `navigator_fs::drive_info` → `props::format_drive_properties`: constant-time volume queries, plus one non-recursive `top_level_counts` of the root. A drive is never walked — the tally would be unbounded *and* would disagree with the OS capacity figures, since it can only count what the user may read. An empty bay says "Drive not ready" instead of zeroes.

Pure computation (folder stats, extension histogram, TOML tree dump) lives in `props.rs`, kept free of HWND / speech so the logic is unit-testable without a live window. Recursion is iterative — explicit stack, no risk of blowing the process stack on deep trees. Symlinks are counted but not followed.

### Real Win32 dialogs

`crate::dialog::run_modal(parent, title, cx_dlu, cy_dlu, dlg_proc, init_param)` is the one way to open a modal dialog. It constructs an in-memory `DLGTEMPLATE` (`WS_POPUP | WS_CAPTION | WS_SYSMENU | DS_MODALFRAME | DS_SETFONT | DS_CENTER | DS_3DLOOK`, `WS_EX_CONTROLPARENT`), calls `DialogBoxIndirectParamW`, and the OS registers the default `#32770` dialog class — so MSAA/UIA announce `ROLE_SYSTEM_DIALOG`, Enter/Esc route through `DefDlgProc` to IDOK/IDCANCEL, and Tab traversal works without a custom pump. Controls are still built in `WM_INITDIALOG`. Do **not** roll custom `RegisterClassEx` + message pumps for dialogs — screen readers only see them as generic windows.

- Init state is passed via `Box::into_raw(Box::new(...))` → `lParam` on `WM_INITDIALOG`. The proc must `Box::from_raw` it once and stash per-dialog data in `DWLP_USER` (offset 16 on x64; we define it as a constant because the `windows` crate exports `DWL_USER` instead).
- `EndDialog(hwnd, rc)` closes a modal; never `DestroyWindow`.
- For tabbed dialogs use the **PropertySheet API** (`options.rs`), not a single dialog + `SysTabControl32` + show/hide panels. A property sheet wires each page as its own child dialog with an independent `DLGTEMPLATE` (see `dialog::build_propsheet_page_template`, flagged `WS_CHILD | DS_CONTROL`), so Ctrl+Tab cycling, tab ↔ page accessibility relationships, and per-page tab-order isolation come from the OS. Per-page commits run on `PSN_APPLY` via `DWLP_MSGRESULT = PSNRET_NOERROR`.

### History & "This PC"

- `History` (`navigator-gui/src/history.rs`) is a back/forward stack. `navigate` pushes unless `suppress_history` is set (back/forward set it before calling `navigate`).
- "This PC" is a sentinel `NavPath` (`NavPath::this_pc`, check with `is_this_pc()`). The scan worker routes it to `list_drives()` instead of `read_dir`. Navigating "up" from a drive root lands here.
- **Drive rows lead with the letter — `D: (Data)`, not Explorer's `Data (D:)`.** The row reads left to right and the letter is what the user navigates by; a variable-length label first meant listening past it, and it made the sort key the label rather than the letter. Unlabelled volumes fall back to their kind (`E: (CD Drive)`). `drive_path_from_display` parses only the leading token, so a folder named `Backup (C:)` is no longer mistaken for a volume.
- **Volume queries are wrapped in `ErrorModeGuard`** (`SetThreadErrorMode(SEM_FAILCRITICALERRORS)`): reading the label or capacity of an empty card reader pops a system modal and blocks the calling thread, so an empty slot would stall the scan worker on every This PC listing.

### Remote browsing (rclone)

- **Two virtual sentinels, plus a prefix.** `NavPath::remotes_root()` (`\\?\NavigatorRemotes`, check `is_remotes_root()`) is the listing of every configured rclone remote. Individual remote paths store as `\\?\NavigatorRemote\<name>\<sub\with\backslashes>` (prefix constant `REMOTE_PREFIX`, check `is_remote()` / `is_remote_root()`). Tools → Connect to remote… navigates to `remotes_root`; activating an entry from there calls `NavPath::remotes_root().join("<name>")` which is special-cased in `join` to build a remote root instead of concatenating onto the sentinel.
- **Scan worker branches three ways** before falling through to `read_dir`: `is_this_pc` → `list_drives`, `is_remotes_root` → `RcloneDriver::listremotes`, `is_remote` → `RcloneDriver::lsjson(name, sub)`. The worker receives its own `RcloneDriver` clone at startup (`scan_rclone` in `AppState::new`) — don't try to share the app's main driver, they have independent lifetimes.
- **`rclone lsjson` parsing.** `navigator-rclone` maps rclone's JSON (`Name` / `Size` / `IsDir` / `ModTime`) to `Entry`, converting RFC3339 timestamps to `FileTime` via a Howard-Hinnant `days_from_civil` helper. `attrs` / `hidden` / `system` / `created` stay zero — rclone doesn't surface Windows attributes. Second-granularity is fine; the UI never renders sub-second.
- **CLI arg translation.** `Operation` variants still carry `NavPath`; `push_op_args` now routes through `nav_arg(p)` which returns `p.rclone_arg()` (`remote:sub/path`) when remote, else falls through to the existing `path_arg` for local paths. `copyto` / `moveto` / `purge` are the same verbs regardless of endpoint, so remote↔local / remote↔remote work with no extra code.
- **Address bar accepts rclone syntax.** `NavPath::new("gdrive:")` / `NavPath::new("mac:Downloads/incoming")` build remote paths directly when the prefix-before-colon is a valid rclone name (more than one char, alphanumeric/underscore/dash/dot). Bare one-letter prefixes are treated as Windows drive-relative paths and still rejected. Title + address bar display uses `rclone_arg()` so the user sees `mac:Downloads` rather than `\\?\NavigatorRemote\mac\Downloads`.
- **CLI.** `navigator -r <remote>[:sub]` / `navigator --remote <remote>[:sub]` opens a remote at launch. A bare `-r mac` becomes `mac:` (remote root). Passing `mac:Downloads` without `-r` also works because `NavPath::new` accepts the syntax; `-r` exists for discoverability and to let users pass a bare remote name. `parse_args` in `crates/navigator/src/main.rs` has unit tests covering every form.
- **Watcher skipped.** `AppState::watch_cwd` drops any existing watcher for `is_remotes_root` / `is_remote` paths — `notify` can't watch anything behind rclone, and reusing a stale local watcher would be worse than nothing.
- **rclone config.** rclone auto-discovers `%APPDATA%\rclone\rclone.conf`; we don't pass `--config`. If the user reconfigures remotes while the app is running, a second "Connect to remote…" call re-invokes `listremotes` and picks up the new set.
- **Opening remote files → stage → watch → upload prompt.** `AppState::open_file` checks `path.is_remote()` and routes to `open_remote_file`, which spawns a worker that runs `Operation::CopyTo { src: remote, dst: <exe_dir>/.remote-cache/<remote>/<sub>/<file> }` and then `ShellExecute`s the staged copy. The staging machinery lives in `navigator-gui/src/remote_cache.rs` (`RemoteCache` struct on `AppState::remote_cache`). Each staged file records `(remote NavPath, last_known_mtime, prompting flag)`. A single process-wide `notify::RecommendedWatcher` is lazily armed on the cache root (`ensure_watcher`, recursive) the first time a file is registered — posts `WMAPP_REMOTE_EDIT` with `Box<PathBuf>` payload when a recorded path's mtime advances. The window proc reclaims the box, calls `prompt_remote_upload` (Yes/No `MessageBoxW`), and on Yes invokes `AppState::op_remote_upload` which spawns another `CopyTo` worker to push the staged copy back. `RemoteCache::finish_prompt(path, new_mtime)` clears the `prompting` flag and re-baselines the mtime so the next save re-triggers rather than fires forever. Stage files are never auto-purged — same no-cleanup stance as per-volume `.trash/`.

### Config & persistence

- `ConfigHandle::load_or_default()` is infallible — a corrupt `config.toml` logs a warning and returns defaults.
- `config.toml`, `plugins/`, `clipboard.json`, `clipboard_history.json`, and `.trash/` all live next to the exe (or in the case of `.trash`, at each volume root). `navigator_config::exe_dir()` is the source of truth; don't hardcode.
- Sort mode, filters (show hidden/system), shortcut bindings, hotspot slots, and per-column visibility (`general.columns`) all persist here.
- **`[rclone]` section** holds `progress_window` (moved out of `[general]`) and `transfers` (default 8, clamped 1..=64 via `Rclone::transfers_clamped`). Options → Rclone tab writes both. `transfers` feeds rclone's `--transfers N`.
- **`[extraction]` section** holds `delete_when_extracted` (default true) and `create_folder` (default true). Options → Extraction tab writes both. Read by `AppState::op_extract` per invocation so a config save applies to the next extract without a restart.
- `Columns` defaults to all-on (Size/Type/Modified shown) so pre-existing configs keep the historical four-column view after upgrade. `SortMode::Type` was added alongside — sort works regardless of column visibility, so `type_key()` in `model.rs` is the source of truth and not the Type column label.
- **TOML can't hold `None` in arrays.** `hotspots` is stored as `Vec<String>` (empty string = unset), not `Vec<Option<String>>` — the latter serializes `None` and fails with `UnsupportedNone`. Hotspot slots must be exactly `HOTSPOT_COUNT` long; the code trusts the file to have the right length (no runtime padding), so a hand-edited short vec can panic — delete `config.toml` if it does.

### Hotspots

Ten numbered slots storing a `NavPath`. Two built-in actions per slot:

- `Hotspot{N}` (default `Ctrl+{N}`, slot 10 = `Ctrl+0`) — jump: navigate to parent and focus the entry. Empty slot announces "hotspot N empty" and does nothing.
- `HotspotSet{N}` (default `Ctrl+Shift+{N}`) — save the single selected entry into the slot, overwriting. Strict gate: exactly one selected row or prism announces the error count.

Jump reuses `AppState.pending_focus` + the existing `refocus_after_up` post-listing hook, so focus-by-filename works for any navigate, not just `navigate_up`. `AppState::jump_to(target)` is the one-shot helper for that path. Options → Hotspots tab shows slot contents and has Clear / Clear-all.

## Conventions

- **No `anyhow`** in the binary — `crates/navigator/src/main.rs` has a three-line `anyhow_lite` shim instead. Library crates use `thiserror`.
- **No cross-crate GUI leakage.** Anything touching `HWND` must stay in `navigator-gui`. `navigator-core` types cross the plugin ABI, so keep them OS-free.
- **`#![cfg(windows)]`** on crates that call Win32 directly (`navigator-gui`, `navigator-fs`, `navigator-prism`).
- Release profile uses `lto = "thin"`, `panic = "abort"`, `codegen-units = 1`, `strip = "symbols"`. Don't add `panic = "unwind"` dependencies without checking.

## Key bindings

See `README.md` for the user-facing table. User-bound actions live under `shortcuts` in `config.toml`; `navigator_config::shortcuts::default_actions()` returns the seeded defaults (Copy/Cut/Paste/Append/CopyPaths/SelectAll/Rename/Refresh/ToggleHidden/ToggleSystem/Search/NavigateUp/Hist Back+Forward/Undo + Hotspot1..10 + HotspotSet1..10 + ShowProperties[Alt+Enter] + DumpTree[Alt+L]). The accel table is rebuilt on startup and on shortcut-editor save via `window::rebuild_accels`.

Adding a new `InternalCommand` variant touches three places: enum in `shortcuts.rs`, seed line in `default_actions()`, and a `dispatch_internal` arm in `window.rs`. Accel matches modifiers strictly, so `Alt+Enter` does **not** collide with the listview's plain-Enter handler (those are distinct ACCEL entries only when modifiers match).

A user's existing `config.toml` does NOT auto-pick up new default shortcuts — `default_actions()` only seeds on first run. Ship the breaking default change, expect the user to either re-run with no config or hand-edit. There is intentionally no migration chain.
