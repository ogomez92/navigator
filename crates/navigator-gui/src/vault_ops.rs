//! Encrypted folders (rclone crypt vaults) in the window: create, unlock,
//! lock. The format and the in-memory remote definitions live in
//! [`navigator_rclone::vault`]; this is the half that asks and announces.
//!
//! An unlocked vault is an ordinary rclone remote named `vault_<folder>`,
//! so browsing, copying, opening and editing inside it are the remote code
//! paths unchanged. What is specific to vaults is kept here and in the
//! guards it is called from:
//!
//! - Enter on a folder whose names are encrypted asks for the password
//!   instead of showing them; Up from the vault's root lands back on
//!   that folder's row. Navigating to a path in a vault that has since
//!   locked (Back, Forward) asks again.
//! - A wrong password is refused, never shown as an empty vault.
//! - Locking — File menu, idle time, Windows locking or sleeping, exit —
//!   forgets the key, deletes every decrypted copy staged for opening, and
//!   takes the user out of the vault.

use std::sync::atomic::{AtomicBool, Ordering};

use navigator_config::SoundEvent;
use navigator_core::NavPath;
use navigator_rclone::vault::{self, RootProbe};

use crate::app::{AppState, ask_password, confirm_default_no};
use crate::password_dialog::Kind;
use crate::window::HwndSend;

/// How a folder is shown in prompts: `gdrive:secrets`, or the local path.
fn display(p: &NavPath) -> String {
    p.rclone_arg().unwrap_or_else(|| p.to_string())
}

/// Is `path` a local folder holding a vault? Recognised by its names —
/// a vault holds nothing in plain text (see [`navigator_rclone::vault`]) —
/// from at most [`SNIFF`] entries, so Enter can ask on the UI thread at a
/// bounded cost. Remote folders are opened from the File menu instead:
/// finding out would cost an rclone round-trip per Enter.
pub fn is_vault_folder(path: &NavPath) -> bool {
    if vault::name_of_folder(path).is_some() {
        return true;
    }
    if path.is_remote()
        || path.is_rustic()
        || path.is_this_pc()
        || path.is_remotes_root()
        || path.is_unc_host_only()
    {
        return false;
    }
    let Ok(rd) = std::fs::read_dir(path.as_path()) else {
        return false;
    };
    let names: Vec<String> = rd
        .take(SNIFF)
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    vault::looks_like_vault(names.iter().map(String::as_str))
}

/// Set while an unlock prompt is open or its checks are running.
static UNLOCKING: AtomicBool = AtomicBool::new(false);

/// Entries [`is_vault_folder`] reads at most.
const SNIFF: usize = 64;

impl AppState {
    /// Enter on a folder that [`is_vault_folder`] recognised.
    pub fn enter_vault_folder(&self, folder: NavPath) {
        if let Some(name) = vault::name_of_folder(&folder)
            && vault::is_unlocked(&name)
        {
            self.navigate(NavPath::remote(&name, ""));
            return;
        }
        self.unlock_vault(folder, None);
    }

    /// File → Open as encrypted folder: the focused folder, or the current
    /// one when a file or nothing is focused. For vaults made elsewhere
    /// (no check file yet), for vaults on a remote, and for a folder Enter
    /// didn't recognise.
    pub fn op_open_vault(&self) {
        let Some(cwd) = self.model.cwd() else { return };
        let target = self
            .model
            .selection_snapshot()
            .focus()
            .and_then(|i| self.model.get(i))
            .filter(|e| e.is_dir())
            .map(|e| cwd.join(&e.name))
            .unwrap_or(cwd);
        if vault::vault_of(&target).is_some() {
            self.say("already in an encrypted folder", false);
            return;
        }
        if vault::remote_spec(&target).is_none() {
            self.play(SoundEvent::Error);
            self.say("focus a folder to open it as an encrypted folder", true);
            return;
        }
        self.enter_vault_folder(target);
    }

    /// File → New encrypted folder…: make one inside the current folder,
    /// unlock it, and go in.
    pub fn op_new_vault(&self) {
        let Some(cwd) = self.model.cwd() else { return };
        if vault::vault_of(&cwd).is_some() {
            self.play(SoundEvent::Error);
            self.say(
                "an encrypted folder can't be made inside another one; its files are already encrypted",
                true,
            );
            return;
        }
        if cwd.is_this_pc() || cwd.is_remotes_root() || cwd.is_rustic() || cwd.is_unc_host_only() {
            self.play(SoundEvent::Error);
            self.say("go to a folder to make an encrypted folder in it", true);
            return;
        }
        let Some(hwnd) = self.main_hwnd() else { return };
        let Some(req) = crate::vault_dialog::ask(hwnd, &display(&cwd)) else {
            return;
        };
        let folder = cwd.join(&req.name);
        let Some(state) = self.arc() else { return };
        std::thread::Builder::new()
            .name("navigator-vault-new".into())
            .spawn(move || {
                let _guard = state.op_guard();
                match state.create_vault(&folder, req.password) {
                    Ok(name) => {
                        state.say(
                            &format!(
                                "encrypted folder {} created and unlocked",
                                folder.file_name()
                            ),
                            true,
                        );
                        state.navigate(NavPath::remote(&name, ""));
                    }
                    Err(why) => {
                        state.play(SoundEvent::Error);
                        state.say(&why, true);
                        crate::dialogs::show_error(state.hwnd(), "New encrypted folder", &why);
                    }
                }
            })
            .expect("spawn vault-new worker");
    }

    /// Worker half of [`Self::op_new_vault`]. Returns the vault's name.
    fn create_vault(&self, folder: &NavPath, password: vault::Secret) -> Result<String, String> {
        let spec =
            vault::remote_spec(folder).ok_or("that location can't hold an encrypted folder")?;
        // Refuse anything already there: turning a folder of plain files
        // into a "vault" would leave them unencrypted beside encrypted ones.
        let mut created_local = false;
        if folder.is_remote() {
            let arg = folder.rclone_arg().unwrap_or_default();
            if let Ok(entries) = self.rclone.lsjson(&arg)
                && !entries.is_empty()
            {
                return Err(format!(
                    "{} already exists and isn't empty",
                    folder.file_name()
                ));
            }
        } else {
            match std::fs::create_dir(folder.as_path()) {
                Ok(()) => created_local = true,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    let empty = std::fs::read_dir(folder.as_path())
                        .map(|mut r| r.next().is_none())
                        .unwrap_or(false);
                    if !empty {
                        return Err(format!(
                            "{} already exists and isn't empty",
                            folder.file_name()
                        ));
                    }
                }
                Err(e) => return Err(format!("can't create {}: {e}", folder.file_name())),
            }
        }
        let undo_dir = || {
            if created_local {
                let _ = std::fs::remove_dir(folder.as_path());
            }
        };

        let obscured = match self.rclone.obscure(password.expose()) {
            Ok(o) => o,
            Err(e) => {
                undo_dir();
                return Err(format!("rclone couldn't take the password: {e}"));
            }
        };
        drop(password);
        let name = self.vault_name_for(folder);
        let was_known = vault::is_vault(&name);
        vault::register(&name, folder, &spec, obscured);
        let fail = |why: String| {
            if was_known {
                vault::lock(&name);
            } else {
                vault::forget(&name);
            }
            undo_dir();
            Err(why)
        };
        if let Err(e) = self.rclone.write_check(&name) {
            return fail(format!("couldn't write into the new folder: {e}"));
        }
        Ok(name)
    }

    /// The name `folder`'s vault goes by this session: the one it already
    /// has, else a fresh one clear of every configured remote.
    fn vault_name_for(&self, folder: &NavPath) -> String {
        if let Some(n) = vault::name_of_folder(folder) {
            return n;
        }
        let mut taken = self.rclone.listremotes().unwrap_or_default();
        taken.extend(vault::known_names());
        let leaf = match folder.file_name() {
            "" => "folder",
            s => s,
        };
        vault::pick_name(leaf, &taken)
    }

    /// Ask for `folder`'s password, check it, and go in — to `then` if
    /// given (a path inside the vault the user was heading for), else the
    /// vault's root. Runs on a worker: every step is an rclone call.
    pub fn unlock_vault(&self, folder: NavPath, then: Option<NavPath>) {
        let Some(target) = self.hwnd() else { return };
        let Some(state) = self.arc() else { return };
        // One unlock at a time: a second Enter while the first prompt is up
        // would queue a second password box behind it.
        if UNLOCKING.swap(true, Ordering::SeqCst) {
            self.say("already asking for a password", false);
            return;
        }
        std::thread::Builder::new()
            .name("navigator-vault-unlock".into())
            .spawn(move || {
                let outcome = state.unlock_worker(target, &folder);
                UNLOCKING.store(false, Ordering::SeqCst);
                state.finish_unlock(outcome, &folder, then);
            })
            .expect("spawn vault-unlock worker");
    }

    fn finish_unlock(
        &self,
        outcome: Result<Option<String>, String>,
        folder: &NavPath,
        then: Option<NavPath>,
    ) {
        let state = self;
        match outcome {
            Ok(Some(name)) => {
                state.say(&format!("{} unlocked", folder.file_name()), true);
                state.navigate(then.unwrap_or_else(|| NavPath::remote(&name, "")));
            }
            Ok(None) => {
                state.clear_nav_arming();
                state.say("cancelled", false);
            }
            Err(why) => {
                state.clear_nav_arming();
                state.play(SoundEvent::Error);
                state.say(&why, true);
                crate::dialogs::show_error(state.hwnd(), "Encrypted folder", &why);
            }
        }
    }

    /// `Ok(Some(name))` unlocked, `Ok(None)` cancelled.
    fn unlock_worker(&self, target: HwndSend, folder: &NavPath) -> Result<Option<String>, String> {
        let spec =
            vault::remote_spec(folder).ok_or("that can't be opened as an encrypted folder")?;
        let name = self.vault_name_for(folder);
        let was_known = vault::is_vault(&name);
        let shown = display(folder);
        let mut retry = false;
        loop {
            let Some(typed) = ask_password(target, Kind::Vault, &shown, retry) else {
                return Ok(None);
            };
            let typed = vault::Secret::new(typed);
            retry = true;
            if typed.expose().is_empty() {
                continue;
            }
            let obscured = self
                .rclone
                .obscure(typed.expose())
                .map_err(|e| format!("rclone couldn't take the password: {e}"))?;
            drop(typed);
            let undo = || {
                if was_known {
                    vault::lock(&name);
                } else {
                    vault::forget(&name);
                }
            };
            // The encoding isn't recorded anywhere, so try each: with the
            // wrong one no name decodes, exactly as with the wrong key.
            let mut empty = false;
            for enc in vault::NameEncoding::ALL {
                let key = vault::Secret::new(obscured.expose().to_string());
                vault::register_with(&name, folder, &spec, key, enc);
                let listing = match self.rclone.probe_root(&name) {
                    Ok(l) => l,
                    Err(e) => {
                        undo();
                        return Err(format!("couldn't read {shown}: {e}"));
                    }
                };
                if listing.has_check() {
                    return Ok(Some(name));
                }
                // No check file: a vault made elsewhere, or the wrong key
                // or encoding.
                match listing.judge() {
                    RootProbe::Wrong => {}
                    RootProbe::Empty => empty = true,
                    RootProbe::Opens => {
                        // Proven: add the check file so the next unlock is
                        // exact. A failure costs only that.
                        if let Err(e) = self.rclone.write_check(&name) {
                            tracing::warn!("vault check file not written: {e}");
                        }
                        return Ok(Some(name));
                    }
                    RootProbe::Mixed { undecryptable } => {
                        // Probably right, with strays. No check file: this
                        // may not be the key the folder was made with.
                        self.say(
                            &format!(
                                "{undecryptable} items here don't decrypt with this password and are hidden"
                            ),
                            false,
                        );
                        return Ok(Some(name));
                    }
                }
            }
            undo();
            if empty {
                return Err(format!(
                    "{shown} is empty, so there is nothing to check a password against. To start an encrypted folder use File, New encrypted folder, which asks for the password twice."
                ));
            }
        }
    }

    /// File → Lock encrypted folders.
    pub fn op_lock_vaults(&self) {
        if vault::unlocked_names().is_empty() {
            self.say("no encrypted folder is unlocked", false);
            return;
        }
        let unsaved = self.remote_cache.unsaved_vault_files(None);
        if !unsaved.is_empty() {
            let list: Vec<String> = unsaved
                .iter()
                .take(10)
                .map(|p| {
                    p.file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default()
                })
                .collect();
            let body = format!(
                "{} opened file(s) have changes that are not saved into the encrypted folder yet:\n\n{}\n\n\
                 Locking deletes the decrypted copies, and those changes are lost. Lock anyway?",
                unsaved.len(),
                list.join("\n")
            );
            if !confirm_default_no(self.main_hwnd(), "Lock encrypted folders", &body) {
                return;
            }
        }
        if self.ops_in_flight() > 0
            && !confirm_default_no(
                self.main_hwnd(),
                "Lock encrypted folders",
                "File operations are still running. Any that read or write an encrypted folder will fail once it is locked. Lock anyway?",
            )
        {
            return;
        }
        let left = self.lock_vaults_now();
        self.say(&lock_summary("encrypted folders locked", left), true);
    }

    /// Lock without asking — idle time, Windows locking, sleep. Put off
    /// (silently; it is tried again) while an operation runs or an opened
    /// vault file holds unsaved changes: locking then would lose data.
    pub fn auto_lock_vaults(&self, why: &str) {
        if vault::unlocked_names().is_empty() {
            return;
        }
        if self.ops_in_flight() > 0 || !self.remote_cache.unsaved_vault_files(None).is_empty() {
            tracing::info!("vault auto-lock ({why}) put off: work in progress");
            return;
        }
        let left = self.lock_vaults_now();
        self.say(
            &lock_summary(&format!("encrypted folders locked, {why}"), left),
            false,
        );
    }

    /// The idle check, from the main window's timer.
    pub fn vault_idle_tick(&self) {
        let minutes = self.config.read().vault.auto_lock_minutes;
        if minutes == 0 || vault::unlocked_names().is_empty() {
            return;
        }
        if idle_millis() >= u64::from(minutes) * 60_000 {
            self.auto_lock_vaults("computer idle");
        }
    }

    /// Lock every vault: forget the keys, delete the staged copies, drop a
    /// clipboard that points into one, and walk out if inside. Returns how
    /// many staged files could not be deleted yet.
    fn lock_vaults_now(&self) -> usize {
        let names = vault::unlocked_names();
        let mut left = 0;
        for n in &names {
            vault::lock(n);
            left += self.remote_cache.purge_vault(n).left.len();
        }
        crate::clipboard::drop_private_clip();
        let here = self.current_folder();
        if let Some(name) = here.as_ref().and_then(vault::vault_of)
            && let Some(folder) = vault::folder_of(&name)
        {
            self.jump_to(folder);
        }
        left
    }

    /// Process exit: lock everything and delete the staging folder.
    pub fn shutdown_vaults(&self) {
        for n in vault::unlocked_names() {
            vault::lock(&n);
        }
        let left = self.remote_cache.purge_all_vaults().left;
        if !left.is_empty() {
            tracing::warn!(
                "{} decrypted vault file(s) still open elsewhere; the next start removes them",
                left.len()
            );
        }
    }

    /// Up from a vault's root: back to the folder holding it, on its row.
    /// `true` when it handled the move.
    pub fn vault_navigate_up(&self, cwd: &NavPath) -> bool {
        if !cwd.is_remote_root() {
            return false;
        }
        let Some(folder) = vault::vault_of(cwd).and_then(|n| vault::folder_of(&n)) else {
            return false;
        };
        self.jump_to(folder);
        true
    }

    /// Navigation into a vault that is known but locked: ask instead of
    /// letting rclone fail with "didn't find section in config file".
    /// `true` when it took the navigation over.
    pub fn intercept_locked_vault(&self, path: &NavPath) -> bool {
        let Some(name) = vault::vault_of(path) else {
            return false;
        };
        if vault::is_unlocked(&name) {
            return false;
        }
        let Some(folder) = vault::folder_of(&name) else {
            return false;
        };
        self.unlock_vault(folder, Some(path.clone()));
        true
    }
}

fn lock_summary(head: &str, left: usize) -> String {
    if left == 0 {
        head.to_string()
    } else {
        format!(
            "{head}. {left} opened files are still in use by another program; they are deleted when navigator closes"
        )
    }
}

/// Milliseconds since the last keyboard or mouse input anywhere in the
/// session.
fn idle_millis() -> u64 {
    use windows::Win32::System::SystemInformation::GetTickCount;
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
    let mut lii = LASTINPUTINFO {
        cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32,
        dwTime: 0,
    };
    unsafe {
        if !GetLastInputInfo(&mut lii).as_bool() {
            return 0;
        }
        u64::from(GetTickCount().wrapping_sub(lii.dwTime))
    }
}
