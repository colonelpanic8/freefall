//! Linux account profiles. Only labels, random IDs and the CLI choice go in
//! preferences. Each profile owns one Codex home, including its login file.
mod managed;

use std::{
    fs::{self, File},
    io::{ErrorKind, Read},
    os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    process::Stdio,
};

use anyhow::{Context, Result, ensure};
use base64::Engine;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    auth::{self, AuthSource, Credentials},
    config::default_config_dir,
    options::{default_data_dir, executable},
};

pub(crate) const SYSTEM: &str = "system";
pub(crate) const NONE: &str = "none";

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) enum Cli {
    #[default]
    Managed,
    System,
    Custom(PathBuf),
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct Profile {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Settings {
    pub selected: String,
    pub profiles: Vec<Profile>,
    pub cli: Cli,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            selected: SYSTEM.into(),
            profiles: Vec::new(),
            cli: Cli::Managed,
        }
    }
}

impl Settings {
    pub fn find(&self, id: &str) -> Result<&Profile> {
        self.profiles
            .iter()
            .find(|p| p.id == id)
            .context("Unknown Freefall account")
    }

    pub fn id_for(&self, name: Option<&str>) -> Result<String> {
        let Some(name) = name else {
            return Ok(self.selected.clone());
        };
        if name.eq_ignore_ascii_case(SYSTEM) {
            return Ok(SYSTEM.into());
        }
        if name == NONE {
            return Ok(NONE.into());
        }
        self.profiles
            .iter()
            .find(|p| p.id == name || p.name.to_lowercase() == name.to_lowercase())
            .map(|p| p.id.clone())
            .context("Unknown Freefall account. Add it in the bar under Accounts.")
    }

    fn validate(&self) -> Result<()> {
        let mut ids = std::collections::HashSet::new();
        let mut names = std::collections::HashSet::new();
        for p in &self.profiles {
            ensure!(valid_id(&p.id) && ids.insert(&p.id), "Invalid account ID");
            let name = p.name.to_lowercase();
            ensure!(
                !name.is_empty()
                    && p.name == p.name.trim()
                    && p.name.chars().count() <= 32
                    && !name.chars().any(char::is_control),
                "Enter a name of 1 to 32 characters"
            );
            ensure!(
                !matches!(name.as_str(), SYSTEM | NONE) && !valid_id(&name),
                "That name is reserved. Choose a different name."
            );
            ensure!(names.insert(name), "An account already has this name");
        }
        if !matches!(self.selected.as_str(), SYSTEM | NONE) {
            self.find(&self.selected)?;
        }
        if let Cli::Custom(path) = &self.cli {
            ensure!(path.is_absolute(), "Choose an absolute path to Codex");
        }
        Ok(())
    }
}

fn valid_id(id: &str) -> bool {
    Uuid::try_parse(id).is_ok_and(|uuid| uuid.to_string() == id)
}

fn private_dir(path: &Path, create: bool) -> Result<()> {
    if create {
        fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(path)?;
    }
    let metadata = fs::symlink_metadata(path)?;
    ensure!(
        metadata.is_dir() && metadata.mode() & 0o077 == 0,
        "Expected a private directory at {}",
        path.display()
    );
    Ok(())
}

fn check_executable(path: &Path) -> Result<()> {
    ensure!(
        path.is_absolute()
            && path
                .metadata()
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0),
        "Choose an existing executable using its absolute path"
    );
    Ok(())
}

pub(crate) struct Accounts {
    file: PathBuf,
    data: PathBuf,
    pub settings: Settings,
}

impl Accounts {
    pub fn load() -> Result<Self> {
        let config = default_config_dir().context("Cannot locate Freefall settings")?;
        let data = default_data_dir().context("Cannot locate Freefall data")?;
        Self::open(config.join("freefall/accounts.json"), data.join("freefall"))
    }

    pub(crate) fn open(file: PathBuf, data: PathBuf) -> Result<Self> {
        ensure!(
            file.is_absolute() && data.is_absolute(),
            "Invalid account storage path"
        );
        let settings = Self::read(&file)
            .with_context(|| format!("Cannot load account settings at {}", file.display()))?;
        Ok(Self {
            file,
            data,
            settings,
        })
    }

    fn read(file: &Path) -> Result<Settings> {
        let bytes = match fs::read(file) {
            Ok(data) => data,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Settings::default()),
            Err(e) => return Err(e.into()),
        };
        let settings: Settings = serde_json::from_slice(&bytes)?;
        settings.validate()?;
        Ok(settings)
    }

    // Serialize preference edits across multiple bars and reject stale writes.
    fn lock(&self) -> Result<File> {
        let parent = self.file.parent().context("Invalid settings path")?;
        fs::create_dir_all(parent)?;
        let lock = File::open(parent)?;
        lock.try_lock().context("Accounts are busy. Try again.")?;
        ensure!(
            Self::read(&self.file)? == self.settings,
            "Accounts changed in another window. Reopen Freefall."
        );
        Ok(lock)
    }

    fn save(&mut self, settings: Settings) -> Result<()> {
        settings.validate()?;
        let file = tempfile::NamedTempFile::new_in(self.file.parent().unwrap())?;
        serde_json::to_writer_pretty(&file, &settings)?;
        file.persist(&self.file)?;
        self.settings = settings;
        Ok(())
    }

    pub fn add(&mut self, name: &str) -> Result<String> {
        let _lock = self.lock()?;
        let id = Uuid::new_v4().to_string();
        let mut next = self.settings.clone();
        next.profiles.push(Profile {
            id: id.clone(),
            name: name.trim().into(),
        });
        // Never continue on the previous account while a new sign-in is pending.
        next.selected = id.clone();
        next.validate()?;
        let root = self.data.join("accounts");
        private_dir(&root, true)?;
        let home = root.join(&id);
        fs::DirBuilder::new().mode(0o700).create(&home)?;
        if let Err(err) = self.save(next) {
            let _ = fs::remove_dir(&home);
            return Err(err);
        }
        Ok(id)
    }

    pub fn select(&mut self, id: &str) -> Result<()> {
        let _lock = self.lock()?;
        let mut next = self.settings.clone();
        next.selected = id.into();
        self.save(next)
    }

    pub fn rename(&mut self, id: &str, name: &str) -> Result<()> {
        let _lock = self.lock()?;
        let mut next = self.settings.clone();
        let profile = next
            .profiles
            .iter_mut()
            .find(|p| p.id == id)
            .context("Unknown account")?;
        profile.name = name.trim().into();
        self.save(next)
    }

    pub fn set_cli(&mut self, cli: Cli) -> Result<()> {
        if let Cli::Custom(path) = &cli {
            check_executable(path)?;
        }
        let _lock = self.lock()?;
        let mut next = self.settings.clone();
        next.cli = cli;
        self.save(next)
    }

    pub fn managed_installed(&self) -> bool {
        self.data
            .join("bin")
            .join(managed::VERSION)
            .join("codex")
            .is_file()
    }

    fn home(&self, id: &str) -> Result<PathBuf> {
        self.settings.find(id)?;
        let root = self.data.join("accounts");
        private_dir(&root, false)?;
        let home = root.join(id);
        private_dir(&home, false).context("Cannot open this profile's private Codex home")?;
        Ok(home)
    }

    fn lock_home(&self, id: &str) -> Result<(PathBuf, File)> {
        let home = self.home(id)?;
        let lock = File::open(&home)?;
        lock.try_lock()
            .context("Sign-in in progress. Finish the terminal command first.")?;
        Ok((home, lock))
    }

    pub fn sign_out(&self, id: &str) -> Result<()> {
        let _lock = self.lock()?;
        let (home, _profile_lock) = self.lock_home(id)?;
        match fs::remove_file(home.join("auth.json")) {
            Err(e) if e.kind() != ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        }
    }

    pub fn remove(&mut self, id: &str) -> Result<()> {
        let _lock = self.lock()?;
        let (home, _profile_lock) = self.lock_home(id)?;
        let mut next = self.settings.clone();
        next.profiles.retain(|p| p.id != id);
        if next.selected == id {
            next.selected = NONE.into();
        }
        fs::remove_dir_all(&home)?;
        self.save(next)
    }

    // Never ask an app-server, a keyring or the ambient process for a named
    // profile. Do not propagate parser errors containing credential contents.
    pub fn credentials(&self, id: &str) -> Result<Credentials> {
        ensure!(id != NONE, "Choose an account in the Freefall bar");
        let path = self.home(id)?.join("auth.json");
        let missing = "Sign in to this Freefall account from the Accounts panel";
        let meta = fs::symlink_metadata(&path).context(missing)?;
        ensure!(
            meta.is_file() && meta.nlink() == 1 && meta.mode() & 0o077 == 0,
            "This profile needs a private auth.json file"
        );
        let mut contents = String::new();
        File::open(&path)?
            .take(1024 * 1024)
            .read_to_string(&mut contents)
            .context(missing)?;
        let creds = auth::parse_auth_json(&contents, &path, AuthSource::AuthFile(path.clone()))
            .map_err(|_| anyhow::anyhow!(missing))?;
        // A recognizable JWT expiry can tell us that a login needs renewal.
        // Only the service can establish whether a token is actually valid.
        if let Some(expiry) = token_expiry(creds.access_token()) {
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?;
            ensure!(
                expiry > now.as_secs(),
                "Login expired. Sign in again from Accounts."
            );
        }
        Ok(creds)
    }

    pub fn command(&self, id: &str) -> Result<String> {
        self.settings.find(id)?;
        let exe = std::env::current_exe()?;
        let path = exe.to_str().context("Non-UTF-8 Freefall path")?;
        ensure!(!path.chars().any(char::is_control), "Invalid Freefall path");
        // The ID is a validated UUID. No display name or custom executable is
        // interpolated into shell syntax, even after a rename.
        Ok(format!(
            "'{}' --login --account {id}",
            path.replace('\'', "'\\''")
        ))
    }

    async fn login(&self, id: &str) -> Result<()> {
        let (home, _profile_lock) = self.lock_home(id)?;
        let cli = match &self.settings.cli {
            Cli::Managed => managed::install(&self.data).await?,
            Cli::System => executable("codex").context("Codex is missing from PATH")?,
            Cli::Custom(path) => path.clone(),
        };
        check_executable(&cli)?;
        println!(
            "Signing in to {} with {}",
            self.settings.find(id)?.name,
            cli.display()
        );
        let mut cmd = login_command(&cli, &home);
        let status = cmd.status().await.context("Starting Codex login")?;
        ensure!(status.success(), "Codex login failed ({status})");
        self.credentials(id)?;
        println!("Login verified. Return to Accounts in Freefall.");
        Ok(())
    }
}

fn token_expiry(token: &str) -> Option<u64> {
    let payload = token.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .ok()?;
    serde_json::from_slice::<serde_json::Value>(&bytes)
        .ok()?
        .get("exp")?
        .as_u64()
}

fn login_command(cli: &Path, home: &Path) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(cli);
    cmd.current_dir(home)
        .env("CODEX_HOME", home)
        .args(["-c", "cli_auth_credentials_store=\"file\"", "login"])
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .kill_on_drop(true);
    for name in [
        auth::ENV_ACCESS_TOKEN,
        auth::ENV_ACCOUNT_ID,
        "OPENAI_API_KEY",
        "CODEX_API_KEY",
        "CODEX_ACCESS_TOKEN",
        "OPENAI_IDENTITY_TOKEN",
        "OPENAI_IDENTITY_TOKEN_FILE",
    ] {
        cmd.env_remove(name);
    }
    cmd
}

pub async fn login(account: Option<&str>) -> Result<()> {
    let store = Accounts::load()?;
    let id = store.settings.id_for(account)?;
    if id == SYSTEM {
        return auth::login().await;
    }
    ensure!(id != NONE, "Choose an account in the Freefall bar");
    store.login(&id).await
}

pub(crate) fn selected_credentials(account: Option<&str>) -> Result<Option<Credentials>> {
    if account.is_some_and(|name| name.eq_ignore_ascii_case(SYSTEM))
        || account.is_none() && default_config_dir().is_none()
    {
        return Ok(None);
    }
    let store = Accounts::load()?;
    let id = store.settings.id_for(account)?;
    if id == SYSTEM {
        return Ok(None);
    }
    store.credentials(&id).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn store(root: &Path) -> Result<Accounts> {
        Accounts::open(root.join("settings/accounts.json"), root.join("data"))
    }

    fn signed(store: &Accounts, id: &str, token: &str) -> Result<PathBuf> {
        let file = store.home(id)?.join("auth.json");
        fs::write(
            &file,
            serde_json::to_vec(&serde_json::json!({
                "tokens": {"access_token":token, "account_id":"fixture"}
            }))?,
        )?;
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600))?;
        Ok(file)
    }

    #[test]
    fn separate_logins_survive_renames_restarts_and_removal() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut accounts = store(tmp.path())?;
        assert_eq!(accounts.settings.selected, SYSTEM);
        let personal = accounts.add("Personal")?;
        let first = signed(&accounts, &personal, "private-one")?;
        let work = accounts.add("Work")?;
        assert!(accounts.credentials(&work).is_err());
        let second = signed(&accounts, &work, "private-two")?;
        assert_ne!(first, second);
        assert_eq!(
            accounts.credentials(&personal)?.access_token(),
            "private-one"
        );
        assert_eq!(accounts.credentials(&work)?.access_token(), "private-two");
        let command = accounts.command(&work)?;
        let dangerous = "A ' $(printf test) ; ../";
        accounts.rename(&work, dangerous)?;
        assert_eq!(command, accounts.command(&work)?);
        assert!(!command.contains(dangerous));
        assert_eq!(accounts.home(&work)?.metadata()?.mode() & 0o777, 0o700);
        assert_eq!(accounts.file.metadata()?.mode() & 0o777, 0o600);
        let saved = fs::read_to_string(&accounts.file)?;
        assert!(!saved.contains("private-") && !saved.contains("fixture"));
        accounts.select(&personal)?;
        let mut reopened = store(tmp.path())?;
        assert_eq!(reopened.settings.id_for(None)?, personal);
        assert_eq!(reopened.settings.id_for(Some(dangerous))?, work);
        reopened.sign_out(&personal)?;
        assert!(!first.exists() && second.is_file());
        assert_eq!(reopened.settings.selected, personal);
        assert!(reopened.credentials(&personal).is_err());
        reopened.remove(&personal)?;
        assert!(!first.parent().unwrap().exists());
        assert_eq!(store(tmp.path())?.settings.selected, NONE);
        assert!(reopened.credentials(NONE).is_err());
        assert!(reopened.command(&personal).is_err());
        assert_eq!(reopened.credentials(&work)?.access_token(), "private-two");
        reopened.select(SYSTEM)?;
        assert_eq!(store(tmp.path())?.settings.selected, SYSTEM);
        Ok(())
    }

    #[test]
    fn reject_stale_edits_invalid_profiles_and_busy_homes() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut accounts = store(tmp.path())?;
        let mut stale = store(tmp.path())?;
        for name in [
            "",
            "  ",
            "system",
            "none",
            "name\nnext",
            "012345678901234567890123456789012",
        ] {
            assert!(accounts.add(name).is_err());
        }
        let work = accounts.add(" Work ")?;
        assert!(accounts.add("wORK").is_err());
        assert!(stale.add("Duplicate writer").is_err());
        assert!(accounts.select("unknown").is_err());
        assert!(accounts.set_cli(Cli::Custom("relative".into())).is_err());
        assert!(
            accounts
                .set_cli(Cli::Custom(tmp.path().join("missing")))
                .is_err()
        );
        let (_, lock) = accounts.lock_home(&work)?;
        assert!(accounts.sign_out(&work).is_err());
        assert!(accounts.remove(&work).is_err());
        drop(lock);
        accounts.remove(&work)?;
        fs::write(
            &accounts.file,
            r#"{"profiles":[{"id":"../../escape","name":"x"}],"selected":"system","cli":"Managed"}"#,
        )?;
        assert!(store(tmp.path()).is_err());
        fs::write(&accounts.file, "{")?;
        assert!(store(tmp.path()).is_err());
        Ok(())
    }

    #[test]
    fn reject_expired_and_unsafe_login_files_without_leaking_secrets() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut accounts = store(tmp.path())?;
        let id = accounts.add("Test")?;
        let path = signed(&accounts, &id, "fake.eyJleHAiOjF9.signature")?;
        assert!(
            accounts
                .credentials(&id)
                .unwrap_err()
                .to_string()
                .contains("expired")
        );
        fs::write(
            &path,
            r#"{"tokens":{"access_token":"never-print-this","account_id":false}}"#,
        )?;
        let err = accounts.credentials(&id).unwrap_err();
        assert!(!format!("{err:#}").contains("never-print-this"));
        let outside = tmp.path().join("outside");
        fs::rename(&path, &outside)?;
        symlink(&outside, &path)?;
        assert!(accounts.credentials(&id).is_err());
        accounts.sign_out(&id)?;
        assert!(outside.is_file());
        let home = accounts.home(&id)?;
        fs::remove_dir(&home)?;
        symlink(tmp.path(), &home)?;
        assert!(accounts.remove(&id).is_err());
        assert!(outside.is_file());
        Ok(())
    }
}
