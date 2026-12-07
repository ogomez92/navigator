//! Encrypted folders ("vaults"): rclone `crypt` remotes that exist only in
//! this process's memory.
//!
//! A vault is an ordinary folder — local, or on any rclone remote — whose
//! files rclone's `crypt` backend has encrypted, names included. Anything
//! that speaks rclone crypt opens it, on any platform; nothing about the
//! format is ours.
//!
//! **Nothing secret is ever written down.** A crypt remote in
//! `rclone.conf` keeps its password there (merely *obscured*, which is
//! reversible by design). Instead, an unlocked vault is defined through
//! rclone's environment-variable config (`RCLONE_CONFIG_<NAME>_TYPE=crypt`
//! …), set on each rclone child we spawn — never on our own process, so
//! nothing else we launch inherits it. The obscured password lives in this
//! module's registry until the vault is locked, and is wiped on the way
//! out. The plain password is only ever written to `rclone obscure`'s
//! stdin, never argv.
//!
//! **A wrong password must be caught, not discovered.** rclone crypt has
//! no password check: a wrong key lists the vault as empty (every name
//! fails to decrypt and is skipped), and anything then copied in is
//! encrypted under that wrong key — the vault silently splits in two. So
//! every vault holds one encrypted file, [`CHECK_NAME`], written through
//! the crypt backend when it is made. It shows up in a listing exactly
//! when the key is right, and it makes a vault never empty — the one case
//! no check could otherwise answer. Navigator hides it from its listings.
//!
//! The folder holds **only** encrypted names — no plain-text marker — so
//! it also works with rclone's `strict_names = true` on other machines,
//! which turns a wrong password into a listing error there. The price is
//! that a vault is recognised by the shape of its names
//! ([`looks_like_vault`]) rather than by a file.
//!
//! A vault made elsewhere has no check file; [`RcloneDriver::probe_root`]
//! then judges the password by whether the root's names decrypt, and the
//! check file is added once a password is proven.

use std::io::Write;
use std::process::{Command, Stdio};

use parking_lot::Mutex;

use navigator_core::NavPath;

use crate::RcloneDriver;

/// The encrypted file that proves a password (see the module docs). This
/// is the name it decrypts to; on disk it is base32 like every other name
/// in the vault.
pub const CHECK_NAME: &str = ".navigator-vault-check";

/// What the check file says, to anyone who opens the vault and finds it.
pub const CHECK_TEXT: &str = "navigator keeps this file in every encrypted folder it makes. \
Finding it is how navigator knows a password is right, so a mistyped password \
can't make the folder look empty. Leave it here.\r\n";

/// Every vault's remote name starts with this, so the address bar and the
/// title say what the place is (`vault_secrets:taxes`).
pub const NAME_PREFIX: &str = "vault_";

/// A string that is overwritten with zeros when dropped. Best effort: it
/// covers this copy, not every copy the allocator or a Win32 edit control
/// made on the way in.
pub struct Secret(String);

impl Secret {
    pub fn new(s: String) -> Self {
        Self(s)
    }
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        wipe(&mut self.0);
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret(..)")
    }
}

/// Overwrite `s` with zeros in place and empty it. Volatile writes so the
/// compiler can't decide a buffer about to be freed needs no stores.
pub fn wipe(s: &mut String) {
    // SAFETY: zero bytes are valid UTF-8, so the string stays valid.
    let bytes = unsafe { s.as_bytes_mut() };
    for b in bytes.iter_mut() {
        unsafe { std::ptr::write_volatile(b, 0) };
    }
    s.clear();
}

struct Vault {
    name: String,
    /// The folder holding the encrypted files.
    folder: NavPath,
    /// `folder` as rclone's `remote =` option takes it.
    spec: String,
    /// How its encrypted names are spelled on disk.
    encoding: NameEncoding,
    /// `Some` while unlocked.
    obscured: Option<Secret>,
}

/// Every vault this session has known. Locked ones stay listed so their
/// name keeps meaning the same folder: Back into a locked vault can ask
/// for its password again instead of failing with "no such remote".
static VAULTS: Mutex<Vec<Vault>> = Mutex::new(Vec::new());

/// Add to `cmd`'s environment the definition of each unlocked vault its
/// arguments name — and of no other. Must run after the arguments are in
/// place, which is why the driver spawns through [`VaultEnv`] rather than
/// building the environment up front: a copy between two ordinary remotes
/// never carries a vault's key, so only the processes that need a key can
/// be read for it.
pub fn apply_env(cmd: &mut Command) {
    let args: Vec<String> = cmd
        .get_args()
        .map(|a| a.to_string_lossy().to_ascii_lowercase())
        .collect();
    for v in VAULTS.lock().iter() {
        let Some(pw) = &v.obscured else { continue };
        if !names_remote(&args, &v.name) {
            continue;
        }
        for (k, val) in env_for(&v.name, &v.spec, pw.expose(), v.encoding) {
            cmd.env(k, val);
        }
    }
}

/// Does any of `args` (lower-cased) address remote `name`? Pure. An rclone
/// path argument starts with `name:`; a flag that takes one (`--files-from`
/// takes a local list, never a remote) would carry it after `=`.
pub fn names_remote(args: &[String], name: &str) -> bool {
    let prefix = format!("{}:", name.to_ascii_lowercase());
    args.iter().any(|a| {
        a.starts_with(&prefix)
            || a.split_once('=')
                .is_some_and(|(_, v)| v.starts_with(&prefix))
    })
}

/// Spawning with the vault environment applied — see [`apply_env`].
pub trait VaultEnv {
    fn spawn_with_vaults(&mut self) -> std::io::Result<std::process::Child>;
    fn output_with_vaults(&mut self) -> std::io::Result<std::process::Output>;
}

impl VaultEnv for Command {
    fn spawn_with_vaults(&mut self) -> std::io::Result<std::process::Child> {
        apply_env(self);
        self.spawn()
    }
    fn output_with_vaults(&mut self) -> std::io::Result<std::process::Output> {
        apply_env(self);
        self.output()
    }
}

/// How a vault spells its encrypted names on disk (rclone crypt's
/// `filename_encoding`). Not recorded anywhere — unlocking tries each, and
/// only the right one finds the check file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameEncoding {
    /// 15 bits per UTF-16 unit. What navigator makes: on NTFS, exFAT and
    /// the cloud drives that count name length in UTF-16, a name of up to
    /// ~470 bytes fits in the 255-unit limit. Measured on NTFS: a 254-char
    /// name copies in. On a filesystem that counts bytes (ext4) it allows
    /// about what base32 does, never less.
    Base32768,
    /// rclone's default, 5 bits per ASCII character: a 255-character limit
    /// leaves ~143 bytes of name. Measured: every name of 144+ characters
    /// failed to copy in with "The filename, directory name, or volume
    /// label syntax is incorrect", which is what made vaults of real files
    /// (long titles, accented letters at two bytes each) lose most of a
    /// paste. Still read, for vaults made that way.
    Base32,
}

impl NameEncoding {
    /// Unlocking tries these in order.
    pub const ALL: [NameEncoding; 2] = [NameEncoding::Base32768, NameEncoding::Base32];

    pub fn rclone_value(self) -> &'static str {
        match self {
            NameEncoding::Base32768 => "base32768",
            NameEncoding::Base32 => "base32",
        }
    }
}

/// What a new vault is made with.
pub const NEW_VAULT_ENCODING: NameEncoding = NameEncoding::Base32768;

/// The environment that defines vault `name` over `spec`. Pure.
///
/// The crypt options are spelled out even where they equal rclone's
/// defaults: the vault's format must not change under it if a future
/// rclone changes a default, and these are what another machine needs.
/// `strict_names` stays off here: a stray `desktop.ini` the OS drops into
/// the folder would otherwise make the whole vault unlistable, and the
/// check file already guards the password.
pub fn env_for(
    name: &str,
    spec: &str,
    obscured: &str,
    encoding: NameEncoding,
) -> Vec<(String, String)> {
    let key = |field: &str| format!("RCLONE_CONFIG_{}_{}", name.to_ascii_uppercase(), field);
    vec![
        (key("TYPE"), "crypt".into()),
        (key("REMOTE"), spec.into()),
        (key("PASSWORD"), obscured.into()),
        (key("FILENAME_ENCRYPTION"), "standard".into()),
        (key("DIRECTORY_NAME_ENCRYPTION"), "true".into()),
        (key("FILENAME_ENCODING"), encoding.rclone_value().into()),
        (key("STRICT_NAMES"), "false".into()),
    ]
}

/// `folder` as the crypt backend's `remote` option: a local path in
/// rclone's namespace (see [`crate::encoding`]), or `name:sub` for a
/// folder on a remote. `None` for anything that isn't a folder — and for a
/// folder inside another vault, which would hand one vault's files to a
/// definition that disappears when the other locks.
pub fn remote_spec(folder: &NavPath) -> Option<String> {
    if folder.is_remote() {
        let (name, _) = folder.remote_parts()?;
        if is_vault(&name) {
            return None;
        }
        return folder.rclone_arg();
    }
    if folder.is_this_pc() || folder.is_remotes_root() || folder.is_rustic() {
        return None;
    }
    Some(crate::encoding::to_standard_path(
        &folder.as_path().to_string_lossy(),
    ))
}

/// A remote name for a vault in a folder named `leaf`, not in `taken`.
/// Pure: `vault_` plus the folder's name folded to `[a-z0-9_]`, with a
/// numeric suffix if needed. rclone looks an environment-defined remote up
/// by its upper-cased name, so only characters that survive that are used.
pub fn pick_name(leaf: &str, taken: &[String]) -> String {
    let mut slug: String = leaf
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    while slug.contains("__") {
        slug = slug.replace("__", "_");
    }
    let slug: String = slug.trim_matches('_').chars().take(32).collect();
    let base = if slug.is_empty() {
        format!("{NAME_PREFIX}folder")
    } else {
        format!("{NAME_PREFIX}{slug}")
    };
    let free = |n: &str| !taken.iter().any(|t| t.eq_ignore_ascii_case(n));
    if free(&base) {
        return base;
    }
    (2..)
        .map(|i| format!("{base}_{i}"))
        .find(|n| free(n))
        .expect("an unbounded range always has a free name")
}

/// The name already given to `folder` this session, if any.
pub fn name_of_folder(folder: &NavPath) -> Option<String> {
    VAULTS
        .lock()
        .iter()
        .find(|v| &v.folder == folder)
        .map(|v| v.name.clone())
}

/// Names known this session, locked or not.
pub fn known_names() -> Vec<String> {
    VAULTS.lock().iter().map(|v| v.name.clone()).collect()
}

/// Is `name` a vault remote this session created?
pub fn is_vault(name: &str) -> bool {
    VAULTS
        .lock()
        .iter()
        .any(|v| v.name.eq_ignore_ascii_case(name))
}

/// Is `name` a vault that is currently unlocked?
pub fn is_unlocked(name: &str) -> bool {
    VAULTS
        .lock()
        .iter()
        .any(|v| v.name.eq_ignore_ascii_case(name) && v.obscured.is_some())
}

/// The vault `p` is inside, if any (locked or not).
pub fn vault_of(p: &NavPath) -> Option<String> {
    let (name, _) = p.remote_parts()?;
    is_vault(&name).then_some(name)
}

/// Does the path string `s` (as stored in the clipboard or history files)
/// point into a vault? Accepts both the internal and the `name:sub` form.
pub fn is_vault_path_str(s: &str) -> bool {
    NavPath::new(std::path::PathBuf::from(s)).is_ok_and(|p| vault_of(&p).is_some())
}

/// The folder vault `name` lives in.
pub fn folder_of(name: &str) -> Option<NavPath> {
    VAULTS
        .lock()
        .iter()
        .find(|v| v.name.eq_ignore_ascii_case(name))
        .map(|v| v.folder.clone())
}

/// Unlocked vault names.
pub fn unlocked_names() -> Vec<String> {
    VAULTS
        .lock()
        .iter()
        .filter(|v| v.obscured.is_some())
        .map(|v| v.name.clone())
        .collect()
}

/// Define (or re-unlock) vault `name` over `folder`, spelled the way new
/// vaults are. From here every rclone child that names it sees it.
pub fn register(name: &str, folder: &NavPath, spec: &str, obscured: Secret) {
    register_with(name, folder, spec, obscured, NEW_VAULT_ENCODING);
}

/// [`register`] with an explicit name encoding.
pub fn register_with(
    name: &str,
    folder: &NavPath,
    spec: &str,
    obscured: Secret,
    encoding: NameEncoding,
) {
    let mut g = VAULTS.lock();
    if let Some(v) = g.iter_mut().find(|v| v.name == name) {
        v.folder = folder.clone();
        v.spec = spec.to_string();
        v.encoding = encoding;
        v.obscured = Some(obscured);
        return;
    }
    g.push(Vault {
        name: name.to_string(),
        folder: folder.clone(),
        spec: spec.to_string(),
        encoding,
        obscured: Some(obscured),
    });
}

/// Forget vault `name`'s key (the name stays known). Returns whether it
/// was unlocked. A child already running keeps the environment it was
/// started with; only new spawns lose it.
pub fn lock(name: &str) -> bool {
    let mut g = VAULTS.lock();
    match g.iter_mut().find(|v| v.name.eq_ignore_ascii_case(name)) {
        Some(v) => v.obscured.take().is_some(),
        None => false,
    }
}

/// Undo a [`register`] that turned out to carry the wrong password, for a
/// name that had never been unlocked before.
pub fn forget(name: &str) {
    VAULTS.lock().retain(|v| v.name != name);
}

/// Could `name` be one rclone crypt wrote, in either encoding? Pure.
/// Standard name encryption is EME over whole 16-byte blocks, so only the
/// lengths whole blocks encode to occur: in base32 (lower-case base32hex,
/// no padding) `[0-9a-v]` at 5 bits a character; in base32768 characters
/// far outside ASCII (measured: U+019B and up) at 15 bits each.
pub fn is_crypt_name(name: &str) -> bool {
    let lens = |bits: usize| (1..=16usize).map(move |blocks| (blocks * 128).div_ceil(bits));
    if !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'v').contains(&b))
    {
        let len = name.len();
        return lens(5).any(|l| l == len);
    }
    if !name.is_empty()
        && name
            .chars()
            .all(|c| (c as u32) >= 0x180 && !c.is_whitespace())
    {
        let len = name.chars().count();
        return lens(15).any(|l| l == len);
    }
    false
}

/// Does a folder holding `names` look like a vault? Pure. At least one
/// encrypted name, and at least three quarters of what is there — a stray
/// `desktop.ini` or `.DS_Store` the OS left in it must not hide a vault,
/// and a folder of ordinary files must never be mistaken for one.
pub fn looks_like_vault<'a>(names: impl IntoIterator<Item = &'a str>) -> bool {
    let (mut crypt, mut total) = (0usize, 0usize);
    for n in names {
        total += 1;
        if is_crypt_name(n) {
            crypt += 1;
        }
    }
    crypt > 0 && crypt * 4 >= total * 3
}

/// A vault root as [`RcloneDriver::probe_root`] saw it.
#[derive(Debug, Clone, Default)]
pub struct RootListing {
    /// Names that decrypted; folders end in `/`.
    pub names: Vec<String>,
    /// Names rclone skipped because they don't decrypt with this key.
    pub undecryptable: usize,
}

impl RootListing {
    /// The check file decrypted: the password is the vault's.
    pub fn has_check(&self) -> bool {
        self.names.iter().any(|n| n == CHECK_NAME)
    }

    pub fn judge(&self) -> RootProbe {
        judge_root(self.names.len(), self.undecryptable)
    }
}

/// What a listing of a vault's root says about the password, for a vault
/// without a check file. Pure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RootProbe {
    /// Names decrypted and none failed.
    Opens,
    /// Some decrypted, some didn't: stray plain files, or a folder that
    /// already mixes keys.
    Mixed { undecryptable: usize },
    /// Nothing decrypted although there were names: the wrong password.
    Wrong,
    /// Nothing there at all: no way to tell.
    Empty,
}

pub fn judge_root(decrypted: usize, undecryptable: usize) -> RootProbe {
    match (decrypted, undecryptable) {
        (0, 0) => RootProbe::Empty,
        (0, _) => RootProbe::Wrong,
        (_, 0) => RootProbe::Opens,
        (_, u) => RootProbe::Mixed { undecryptable: u },
    }
}

impl RcloneDriver {
    /// `rclone obscure -`, with the password on stdin so it never shows
    /// up in a process listing.
    pub fn obscure(&self, password: &str) -> std::io::Result<Secret> {
        let mut child = self
            .plain_command()
            .args(["obscure", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn_with_vaults()?;
        crate::kill_child_with_process(&child);
        {
            let mut stdin = child.stdin.take().expect("piped stdin");
            stdin.write_all(password.as_bytes())?;
        }
        let out = child.wait_with_output()?;
        if !out.status.success() {
            return Err(std::io::Error::other(format!(
                "rclone obscure failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
        let value = text.trim().to_string();
        wipe(&mut text);
        if value.is_empty() {
            return Err(std::io::Error::other("rclone obscure printed nothing"));
        }
        Ok(Secret::new(value))
    }

    /// List vault `name`'s root: the names that decrypt, and how many
    /// rclone skipped as undecryptable.
    pub fn probe_root(&self, name: &str) -> std::io::Result<RootListing> {
        let out = self
            .plain_command()
            .args(["lsf", &format!("{name}:")])
            .stdin(Stdio::null())
            .output_with_vaults()?;
        if !out.status.success() {
            return Err(std::io::Error::other(format!(
                "rclone lsf failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        let names = String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect();
        let undecryptable = String::from_utf8_lossy(&out.stderr)
            .lines()
            .filter(|l| l.contains("Skipping undecryptable"))
            .count();
        Ok(RootListing {
            names,
            undecryptable,
        })
    }

    /// Write the check file into unlocked vault `name`.
    pub fn write_check(&self, name: &str) -> std::io::Result<()> {
        self.write_small(&format!("{name}:{CHECK_NAME}"), CHECK_TEXT.as_bytes())
    }

    /// Write `bytes` to `target` (`remote:path`) with `rclone rcat`.
    pub fn write_small(&self, target: &str, bytes: &[u8]) -> std::io::Result<()> {
        let mut child = self
            .plain_command()
            .args(["rcat", target])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn_with_vaults()?;
        crate::kill_child_with_process(&child);
        {
            let mut stdin = child.stdin.take().expect("piped stdin");
            stdin.write_all(bytes)?;
        }
        let out = child.wait_with_output()?;
        if !out.status.success() {
            return Err(std::io::Error::other(format!(
                "rclone rcat failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_env_safe_and_unique() {
        assert_eq!(pick_name("My Secrets", &[]), "vault_my_secrets");
        assert_eq!(pick_name("--", &[]), "vault_folder");
        let taken = vec!["vault_x".to_string(), "VAULT_X_2".to_string()];
        assert_eq!(pick_name("x", &taken), "vault_x_3");
        for n in [pick_name("a b.c-d", &[]), pick_name("😀 ü", &[])] {
            assert!(
                n.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
            );
        }
    }

    #[test]
    fn only_a_command_naming_the_vault_gets_its_key() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(names_remote(
            &a(&["copy", "c:/x", "vault_a:docs"]),
            "vault_a"
        ));
        assert!(names_remote(&a(&["lsf", "vault_a:"]), "VAULT_A"));
        assert!(!names_remote(&a(&["copy", "gdrive:x", "c:/y"]), "vault_a"));
        assert!(!names_remote(&a(&["lsf", "vault_ab:"]), "vault_a"));
        assert!(!names_remote(&a(&["listremotes"]), "vault_a"));
    }

    #[test]
    fn env_names_upper_case_the_remote() {
        let env = env_for("vault_a", r"D:\v", "OBS", NameEncoding::Base32768);
        assert!(env.contains(&(
            "RCLONE_CONFIG_VAULT_A_FILENAME_ENCODING".into(),
            "base32768".into()
        )));
        assert!(env.contains(&("RCLONE_CONFIG_VAULT_A_TYPE".into(), "crypt".into())));
        assert!(env.contains(&("RCLONE_CONFIG_VAULT_A_REMOTE".into(), r"D:\v".into())));
        assert!(env.contains(&("RCLONE_CONFIG_VAULT_A_PASSWORD".into(), "OBS".into())));
    }

    #[test]
    fn crypt_names_are_recognised_by_shape() {
        // Real names from rclone 1.73.5 (one block, two blocks).
        assert!(is_crypt_name("eq6hobvt14v4is77hvulb08vn0"));
        assert!(is_crypt_name(
            "1otocfu7armg6rta6btgpbunit0lt7v875lpcdipdnq52kfs2eng"
        ));
        assert!(!is_crypt_name("desktop.ini"));
        assert!(!is_crypt_name("eq6hobvt14v4is77hvulb08vn"));
        assert!(!is_crypt_name("EQ6HOBVT14V4IS77HVULB08VN0"));
        assert!(!is_crypt_name("wq6hobvt14v4is77hvulb08vn0"));
        // base32768, from rclone 1.73.5: one block is 9 characters.
        let one: String = [
            0x7d0f, 0x6387, 0x846e, 0x82b9, 0x7d0f, 0x6387, 0x846e, 0x82b9, 0x63a1,
        ]
        .iter()
        .map(|&u| char::from_u32(u).unwrap())
        .collect();
        assert!(is_crypt_name(&one));
        let eight: String = one.chars().take(8).collect();
        assert!(
            !is_crypt_name(&eight),
            "8 characters is no whole block count"
        );
        assert!(!is_crypt_name("日本語の歌.mp3"));
        assert!(!is_crypt_name(""));
    }

    #[test]
    fn vault_folders_are_told_from_ordinary_ones() {
        let one = "eq6hobvt14v4is77hvulb08vn0";
        assert!(looks_like_vault([one]));
        assert!(looks_like_vault([one, one, one, "desktop.ini"]));
        assert!(!looks_like_vault([one, "notes.txt", "photo.jpg"]));
        assert!(!looks_like_vault(["desktop.ini"]));
        assert!(!looks_like_vault(std::iter::empty()));
    }

    #[test]
    fn the_check_file_is_how_a_listing_proves_the_password() {
        let l = RootListing {
            names: vec!["docs/".into(), CHECK_NAME.into()],
            undecryptable: 0,
        };
        assert!(l.has_check());
        assert!(!RootListing::default().has_check());
    }

    #[test]
    fn root_probe_verdicts() {
        assert_eq!(judge_root(0, 0), RootProbe::Empty);
        assert_eq!(judge_root(0, 3), RootProbe::Wrong);
        assert_eq!(judge_root(2, 0), RootProbe::Opens);
        assert_eq!(judge_root(2, 1), RootProbe::Mixed { undecryptable: 1 });
    }

    #[test]
    fn wipe_zeroes_and_empties() {
        let mut s = String::from("hunter2");
        wipe(&mut s);
        assert!(s.is_empty());
    }

    #[test]
    fn a_folder_inside_a_vault_is_not_a_vault_spec() {
        register(
            "vault_spec_test",
            &NavPath::new(r"C:\x").unwrap(),
            r"C:\x",
            Secret::new("o".into()),
        );
        assert!(remote_spec(&NavPath::remote("vault_spec_test", "inner")).is_none());
        assert_eq!(
            remote_spec(&NavPath::remote("gdrive", "v")).as_deref(),
            Some("gdrive:v")
        );
        forget("vault_spec_test");
    }
}
