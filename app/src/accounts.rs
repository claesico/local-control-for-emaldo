// SPDX-License-Identifier: GPL-3.0-only
//
// (Ported from Hannes Westman's fork: github.com/klaparp/local-control-for-emaldo.)
//
// Extra web accounts besides the built-in "admin", whose password stays in the
// config. They live in their own file: an older build ignores it, so rolling
// back keeps working, and the settings API can never read or overwrite it.

use std::collections::BTreeMap;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::RwLock;

use serde::{Deserialize, Serialize};

use crate::util;

const FILE_NAME: &str = "users.json";
pub const BUILTIN_ADMIN: &str = "admin";
pub const MIN_PASSWORD_LEN: usize = 10;
const MAX_NAME_LEN: usize = 32;
const MAX_ACCOUNTS: usize = 20;

/// What a signed-in user may do.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Access {
    Admin,
    /// Sees everything, changes nothing but their own password.
    Viewer,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Account {
    access: Access,
    salt: String,
    hash: String,
    /// Set for accounts imported from the bridge role's legacy user table:
    /// PBKDF2 with this iteration count over the salt *string*, hex-encoded
    /// hash. Absent = the current format (`util::hash_password`).
    #[serde(default)]
    iterations: Option<u32>,
}

impl Account {
    fn new(access: Access, password: &str) -> Account {
        let salt = util::new_salt();
        let hash = util::hash_password(password, &salt);
        Account {
            access,
            salt,
            hash,
            iterations: None,
        }
    }

    fn verify(&self, password: &str) -> bool {
        match self.iterations {
            Some(iterations) => {
                // Legacy bridge format: the hex salt string itself is the
                // PBKDF2 salt and the hash is hex-encoded.
                let mut out = [0u8; 32];
                pbkdf2::pbkdf2_hmac::<sha2::Sha256>(
                    password.as_bytes(),
                    self.salt.as_bytes(),
                    iterations,
                    &mut out,
                );
                let got: String = out.iter().map(|b| format!("{b:02x}")).collect();
                got.len() == self.hash.len()
                    && got
                        .bytes()
                        .zip(self.hash.bytes())
                        .fold(0, |d, (a, b)| d | (a ^ b))
                        == 0
            }
            None => util::hash_password(password, &self.salt) == self.hash,
        }
    }
}

type Accounts = BTreeMap<String, Account>;

#[derive(Default, Serialize, Deserialize)]
struct Stored {
    users: Accounts,
}

pub struct AccountStore {
    path: PathBuf,
    /// Err holds why the file cannot be used. It is then never overwritten.
    accounts: RwLock<Result<Accounts, String>>,
    /// True while no `users.json` existed at load: the legacy bridge user
    /// table may then be imported exactly once.
    fresh: bool,
}

/// Names are case-insensitive and stored in lower case.
pub fn normalize_name(name: &str) -> String {
    name.trim().to_ascii_lowercase()
}

pub fn check_password_length(password: &str) -> Result<(), String> {
    if password.chars().count() < MIN_PASSWORD_LEN {
        return Err(format!(
            "password must be at least {MIN_PASSWORD_LEN} characters"
        ));
    }
    Ok(())
}

fn check_name(name: &str) -> Result<(), String> {
    let allowed = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || "._-".contains(c);
    if name.is_empty() || name.len() > MAX_NAME_LEN || !name.chars().all(allowed) {
        return Err(format!(
            "user name must be 1-{MAX_NAME_LEN} characters: a-z, 0-9, . _ -"
        ));
    }
    if name == BUILTIN_ADMIN {
        return Err(format!("\"{BUILTIN_ADMIN}\" is the built-in account"));
    }
    Ok(())
}

fn read_accounts(path: &Path) -> Result<Accounts, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str::<Stored>(&text)
            .map(|stored| stored.users)
            .map_err(|e| format!("{FILE_NAME} is not valid: {e}")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Accounts::new()),
        Err(e) => Err(format!("cannot read {FILE_NAME}: {e}")),
    }
}

/// Owner-only and atomic: the file holds password hashes.
fn write_accounts(path: &Path, accounts: &Accounts) -> Result<(), String> {
    let text = serde_json::to_string_pretty(&Stored {
        users: accounts.clone(),
    })
    .map_err(|e| format!("cannot encode {FILE_NAME}: {e}"))?;
    let partial = path.with_extension("json.tmp");
    let _ = std::fs::remove_file(&partial); // so that `mode` applies
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&partial)
        .and_then(|mut file| {
            file.write_all(text.as_bytes())?;
            file.sync_all()
        })
        .and_then(|_| std::fs::rename(&partial, path))
        .map_err(|e| format!("cannot save {FILE_NAME}: {e}"))
}

impl AccountStore {
    pub fn load(dir: &Path) -> AccountStore {
        let path = dir.join(FILE_NAME);
        let fresh = !path.exists();
        let accounts = RwLock::new(read_accounts(&path));
        AccountStore {
            path,
            accounts,
            fresh,
        }
    }

    /// Import one account from the bridge role's legacy user table. Only a
    /// store whose `users.json` did not exist accepts imports, they cannot
    /// overwrite an existing name, and the built-in "admin" is skipped (its
    /// password lives in the config). Imported accounts keep their legacy
    /// password hash, which `Account::verify` still checks.
    pub fn import_legacy(
        &self,
        name: &str,
        access: Access,
        salt: &str,
        hash: &str,
        iterations: u32,
    ) -> Result<(), String> {
        if !self.fresh {
            return Ok(()); // an existing users.json is authoritative
        }
        let name = normalize_name(name);
        if name.is_empty() || name == BUILTIN_ADMIN {
            return Ok(()); // nothing importable under this name
        }
        self.change(|accounts| {
            if accounts.contains_key(&name) {
                return Ok(()); // first import wins
            }
            accounts.insert(
                name,
                Account {
                    access,
                    salt: salt.to_string(),
                    hash: hash.to_string(),
                    iterations: Some(iterations),
                },
            );
            Ok(())
        })
    }

    /// Why the extra accounts are unavailable, if they are.
    pub fn fault(&self) -> Option<String> {
        self.accounts.read().unwrap().as_ref().err().cloned()
    }

    pub fn list(&self) -> Vec<(String, Access)> {
        let guard = self.accounts.read().unwrap();
        let Ok(accounts) = guard.as_ref() else {
            return Vec::new();
        };
        accounts
            .iter()
            .map(|(name, a)| (name.clone(), a.access))
            .collect()
    }

    pub fn access_of(&self, name: &str) -> Option<Access> {
        let guard = self.accounts.read().unwrap();
        guard.as_ref().ok()?.get(name).map(|a| a.access)
    }

    /// The account's access level if the password is right.
    pub fn verify(&self, name: &str, password: &str) -> Option<Access> {
        let account = self
            .accounts
            .read()
            .unwrap()
            .as_ref()
            .ok()?
            .get(name)
            .cloned()?;
        account.verify(password).then_some(account.access)
    }

    pub fn create(&self, name: &str, access: Access, password: &str) -> Result<(), String> {
        check_name(name)?;
        check_password_length(password)?;
        let account = Account::new(access, password);
        self.change(|accounts| {
            if accounts.contains_key(name) {
                return Err(format!("user \"{name}\" already exists"));
            }
            if accounts.len() >= MAX_ACCOUNTS {
                return Err(format!("at most {MAX_ACCOUNTS} extra users"));
            }
            accounts.insert(name.to_string(), account);
            Ok(())
        })
    }

    pub fn set_access(&self, name: &str, access: Access) -> Result<(), String> {
        self.change(|accounts| {
            existing(accounts, name)?.access = access;
            Ok(())
        })
    }

    pub fn set_password(&self, name: &str, password: &str) -> Result<(), String> {
        check_password_length(password)?;
        let (salt, hash) = {
            let fresh = Account::new(Access::Viewer, password);
            (fresh.salt, fresh.hash)
        };
        self.change(|accounts| {
            let account = existing(accounts, name)?;
            account.salt = salt;
            account.hash = hash;
            Ok(())
        })
    }

    pub fn delete(&self, name: &str) -> Result<(), String> {
        self.change(|accounts| {
            accounts
                .remove(name)
                .map(drop)
                .ok_or_else(|| format!("no user \"{name}\""))
        })
    }

    /// Apply `edit` to a copy and keep it only once it is on disk.
    fn change(&self, edit: impl FnOnce(&mut Accounts) -> Result<(), String>) -> Result<(), String> {
        let mut guard = self.accounts.write().unwrap();
        let mut next = guard.as_ref().map_err(Clone::clone)?.clone();
        edit(&mut next)?;
        write_accounts(&self.path, &next)?;
        *guard = Ok(next);
        Ok(())
    }
}

fn existing<'a>(accounts: &'a mut Accounts, name: &str) -> Result<&'a mut Account, String> {
    accounts
        .get_mut(name)
        .ok_or_else(|| format!("no user \"{name}\""))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("lce-accounts-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn create_verify_change_delete_survive_a_reload() {
        let dir = temp_dir("lifecycle");
        let store = AccountStore::load(&dir);
        store
            .create("guest", Access::Viewer, "first-password")
            .unwrap();
        assert_eq!(
            store.verify("guest", "first-password"),
            Some(Access::Viewer)
        );
        assert_eq!(store.verify("guest", "wrong-password"), None);

        store.set_access("guest", Access::Admin).unwrap();
        store.set_password("guest", "second-password").unwrap();
        let reloaded = AccountStore::load(&dir);
        assert_eq!(
            reloaded.verify("guest", "second-password"),
            Some(Access::Admin)
        );
        assert_eq!(reloaded.verify("guest", "first-password"), None);

        reloaded.delete("guest").unwrap();
        assert!(AccountStore::load(&dir).list().is_empty());
    }

    #[test]
    fn the_file_is_owner_only() {
        let dir = temp_dir("mode");
        AccountStore::load(&dir)
            .create("guest", Access::Viewer, "long-enough-pw")
            .unwrap();
        let mode = std::fs::metadata(dir.join(FILE_NAME))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn refuses_bad_input() {
        let store = AccountStore::load(&temp_dir("input"));
        for name in ["", "admin", "Has Space", "UPPER", "å", &"x".repeat(33)] {
            assert!(
                store
                    .create(name, Access::Viewer, "long-enough-pw")
                    .is_err(),
                "{name:?}"
            );
        }
        assert!(store.create("guest", Access::Viewer, "short").is_err());
        store
            .create("guest", Access::Viewer, "long-enough-pw")
            .unwrap();
        assert!(store
            .create("guest", Access::Admin, "long-enough-pw")
            .is_err());
        assert!(store.delete("nobody").is_err());
        assert!(store.set_access("nobody", Access::Admin).is_err());
        assert_eq!(normalize_name("  Guest "), "guest");
    }

    #[test]
    fn a_broken_file_is_reported_and_left_alone() {
        let dir = temp_dir("broken");
        std::fs::write(dir.join(FILE_NAME), "{oops").unwrap();
        let store = AccountStore::load(&dir);
        assert!(store.fault().is_some());
        assert!(store
            .create("guest", Access::Viewer, "long-enough-pw")
            .is_err());
        assert_eq!(
            std::fs::read_to_string(dir.join(FILE_NAME)).unwrap(),
            "{oops"
        );
    }

    /// The bridge role's legacy user table (hex salt used as the PBKDF2
    /// salt, per-user iterations) imports once into a fresh store and the
    /// old password still verifies.
    #[test]
    fn legacy_bridge_accounts_import_once_and_still_verify() {
        let dir = temp_dir("legacy");
        let store = AccountStore::load(&dir);
        let salt = "a1b2c3";
        let mut out = [0u8; 32];
        pbkdf2::pbkdf2_hmac::<sha2::Sha256>(
            b"operator-password",
            salt.as_bytes(),
            100_000,
            &mut out,
        );
        let hash: String = out.iter().map(|b| format!("{b:02x}")).collect();

        store
            .import_legacy("Operator", Access::Admin, salt, &hash, 100_000)
            .unwrap();
        assert_eq!(
            store.verify("operator", "operator-password"),
            Some(Access::Admin)
        );
        assert_eq!(store.verify("operator", "wrong"), None);
        // The built-in name and a second import are skipped; a store loaded
        // from the written file is no longer fresh and refuses imports.
        store
            .import_legacy("admin", Access::Admin, salt, &hash, 100_000)
            .unwrap();
        assert!(store.access_of("admin").is_none());
        let reloaded = AccountStore::load(&dir);
        assert!(!reloaded.fresh);
        reloaded
            .import_legacy("newbie", Access::Viewer, salt, &hash, 100_000)
            .unwrap();
        assert!(reloaded.access_of("newbie").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
