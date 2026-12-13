//! Standalone JSON speed test profiles and `profiles.json` default/registry index.
//!
//! Layout under the config directory (`$XDG_CONFIG_HOME/inst` or `~/.config/inst`):
//! - `profiles.json` — stores the optional `default` (profile name or file path) and a map of
//!   named profiles to their standalone `.json` file paths (relative to the config dir or absolute).
//! - `profiles/<name>.json` — one standalone JSON file per managed profile.
//!
//! Profiles intentionally omit `auth_token` so secrets are never persisted to plaintext config;
//! pass credentials via `--auth-token` or `INST_AUTH_TOKEN`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::engine::{Config, IpVersion};
use crate::error::{InstError, Result};
use crate::metrics::Unit;
use crate::types::{AuthToken, PingCount, RateLimit, ServerUrl, StreamCount};

/// Current schema version written to standalone profile `.json` files and `profiles.json`.
pub const PROFILE_SCHEMA_VERSION: u32 = 1;

/// Serializable speed test profile saved as a standalone `.json` file.
///
/// Intentionally excludes `auth_token` so secrets are not stored in plaintext config files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Profile {
    /// Schema version (currently [`PROFILE_SCHEMA_VERSION`]).
    #[serde(default = "default_schema_version")]
    pub version: u32,
    #[serde(default)]
    pub base_url: ServerUrl,
    #[serde(default)]
    pub streams: StreamCount,
    #[serde(default = "default_duration_secs")]
    pub duration_secs: u64,
    #[serde(default)]
    pub ping_samples: PingCount,
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
    #[serde(default = "default_true")]
    pub run_download: bool,
    #[serde(default = "default_true")]
    pub run_upload: bool,
    #[serde(default = "default_true")]
    pub measure_loaded_latency: bool,
    #[serde(default)]
    pub ip_version: IpVersion,
    #[serde(default = "default_unit")]
    pub unit: Unit,
    #[serde(default)]
    pub ca_cert_path: Option<PathBuf>,
    #[serde(default)]
    pub insecure: bool,
    #[serde(default)]
    pub download_limit_bps: Option<RateLimit>,
    #[serde(default)]
    pub upload_limit_bps: Option<RateLimit>,
}

impl Default for Profile {
    fn default() -> Self {
        Self {
            version: PROFILE_SCHEMA_VERSION,
            base_url: ServerUrl::default(),
            streams: StreamCount::default(),
            duration_secs: default_duration_secs(),
            ping_samples: PingCount::default(),
            timeout_secs: default_timeout_secs(),
            run_download: true,
            run_upload: true,
            measure_loaded_latency: true,
            ip_version: IpVersion::Auto,
            unit: default_unit(),
            ca_cert_path: None,
            insecure: false,
            download_limit_bps: None,
            upload_limit_bps: None,
        }
    }
}

impl Profile {
    /// Captures a [`Profile`] from an active runtime [`Config`], [`Unit`], and optional CA cert path.
    pub fn from_config(config: &Config, unit: Unit, ca_cert_path: Option<PathBuf>) -> Self {
        Self {
            version: PROFILE_SCHEMA_VERSION,
            base_url: config.base_url.clone(),
            streams: config.streams,
            duration_secs: config.duration.as_secs().max(1),
            ping_samples: config.ping_samples,
            timeout_secs: config.request_timeout.as_secs().max(1),
            run_download: config.run_download,
            run_upload: config.run_upload,
            measure_loaded_latency: config.measure_loaded_latency,
            ip_version: config.ip_version,
            unit,
            ca_cert_path,
            insecure: config.danger_accept_invalid_certs,
            download_limit_bps: config.download_limit,
            upload_limit_bps: config.upload_limit,
        }
    }

    /// Validates this profile's settings without reading `ca_cert_path` from disk.
    pub fn validate(&self) -> Result<()> {
        validate_schema_version(self.version, "profile")?;
        let cfg = Config {
            base_url: self.base_url.clone(),
            streams: self.streams,
            duration: Duration::from_secs(self.duration_secs),
            ping_samples: self.ping_samples,
            request_timeout: Duration::from_secs(self.timeout_secs),
            run_ping: true,
            run_download: self.run_download,
            run_upload: self.run_upload,
            measure_loaded_latency: self.measure_loaded_latency,
            ip_version: self.ip_version,
            danger_accept_invalid_certs: self.insecure,
            download_limit: self.download_limit_bps,
            upload_limit: self.upload_limit_bps,
            ..Config::default()
        };
        cfg.validate()
    }

    /// Converts this profile into a validated runtime [`Config`], loading `ca_cert_path` if set.
    pub fn to_config(&self, auth_token: Option<AuthToken>) -> Result<Config> {
        let ca_cert_pem = match &self.ca_cert_path {
            Some(path) => {
                let mut buf = Vec::new();
                crate::server::read_pem_bounded(path, &mut buf).map_err(|err| {
                    InstError::InvalidConfig(format!(
                        "failed to read ca_cert_path {}: {err}",
                        path.display()
                    ))
                })?;
                Some(buf)
            }
            None => None,
        };

        let cfg = Config {
            base_url: self.base_url.clone(),
            streams: self.streams,
            duration: Duration::from_secs(self.duration_secs),
            ping_samples: self.ping_samples,
            request_timeout: Duration::from_secs(self.timeout_secs),
            run_ping: true,
            run_download: self.run_download,
            run_upload: self.run_upload,
            measure_loaded_latency: self.measure_loaded_latency,
            ip_version: self.ip_version,
            auth_token,
            ca_cert_pem,
            danger_accept_invalid_certs: self.insecure,
            download_limit: self.download_limit_bps,
            upload_limit: self.upload_limit_bps,
            ..Config::default()
        };
        cfg.validate()?;
        Ok(cfg)
    }

    /// Loads and validates a standalone profile JSON file from disk.
    pub fn load_file(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let raw = fs::read_to_string(path).map_err(|err| {
            InstError::InvalidConfig(format!("failed to read profile {}: {err}", path.display()))
        })?;
        let profile: Self = serde_json::from_str(&raw).map_err(|err| {
            InstError::InvalidConfig(format!("invalid profile JSON {}: {err}", path.display()))
        })?;
        profile.validate()?;
        Ok(profile)
    }

    /// Validates and atomically writes this profile as pretty-printed JSON.
    pub fn save_file(&self, path: impl AsRef<Path>) -> Result<()> {
        self.validate()?;
        let json = serde_json::to_string_pretty(self).map_err(|err| {
            InstError::InvalidConfig(format!("failed to serialize profile: {err}"))
        })?;
        write_atomic(path.as_ref(), format!("{json}\n").as_bytes())
    }
}

/// Contents of `profiles.json` pointing to the default profile and named profile paths.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProfileIndex {
    /// Schema version (currently [`PROFILE_SCHEMA_VERSION`]).
    #[serde(default = "default_schema_version")]
    pub version: u32,
    /// Default profile name or standalone file path used when `--profile` is omitted.
    #[serde(default)]
    pub default: Option<String>,
    /// Map of profile names to `.json` paths (relative to config dir or absolute).
    #[serde(default)]
    pub profiles: BTreeMap<String, PathBuf>,
}

impl Default for ProfileIndex {
    fn default() -> Self {
        Self {
            version: PROFILE_SCHEMA_VERSION,
            default: None,
            profiles: BTreeMap::new(),
        }
    }
}

/// Entry returned by [`ProfileStore::list`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileEntry {
    pub name: String,
    pub path: PathBuf,
    pub is_default: bool,
}

/// Manages `profiles.json` and standalone profile files under an `inst` config directory.
#[derive(Debug, Clone)]
pub struct ProfileStore {
    config_dir: PathBuf,
}

impl ProfileStore {
    /// Opens a profile store rooted at `config_dir` (directory is created on first write).
    pub fn open(config_dir: PathBuf) -> Self {
        Self { config_dir }
    }

    /// Opens the user's default profile store (`$XDG_CONFIG_HOME/inst` or `$HOME/.config/inst`).
    pub fn open_default() -> Result<Self> {
        let dir = default_config_dir().ok_or_else(|| {
            InstError::InvalidConfig(
                "could not determine config directory (set XDG_CONFIG_HOME or HOME)".into(),
            )
        })?;
        Ok(Self::open(dir))
    }

    pub fn config_dir(&self) -> &Path {
        &self.config_dir
    }

    pub fn index_path(&self) -> PathBuf {
        self.config_dir.join("profiles.json")
    }

    pub fn profiles_dir(&self) -> PathBuf {
        self.config_dir.join("profiles")
    }

    /// Reads `profiles.json`, returning an empty index if it does not exist yet.
    pub fn load_index(&self) -> Result<ProfileIndex> {
        let path = self.index_path();
        if !path.exists() {
            return Ok(ProfileIndex::default());
        }
        let raw = fs::read_to_string(&path)?;
        let index: ProfileIndex = serde_json::from_str(&raw).map_err(|err| {
            InstError::InvalidConfig(format!("invalid {}: {err}", path.display()))
        })?;
        validate_schema_version(index.version, "profiles.json")?;
        Ok(index)
    }

    fn save_index(&self, index: &ProfileIndex) -> Result<()> {
        let json = serde_json::to_string_pretty(index).map_err(|err| {
            InstError::InvalidConfig(format!("failed to serialize profiles.json: {err}"))
        })?;
        write_atomic(&self.index_path(), format!("{json}\n").as_bytes())
    }

    /// Loads a profile by registered name, file path, or `<config_dir>/profiles/<name>.json`.
    pub fn load(&self, name_or_path: &str) -> Result<Profile> {
        let path = self.resolve_existing_path(name_or_path)?;
        Profile::load_file(path)
    }

    /// Loads the default profile configured in `profiles.json`, if any.
    pub fn load_default(&self) -> Result<Option<(String, Profile)>> {
        let index = self.load_index()?;
        let Some(target) = index.default else {
            return Ok(None);
        };
        let profile = self.load(&target)?;
        Ok(Some((target, profile)))
    }

    /// Saves `profile` either as a named managed profile (`profiles/<name>.json` + `profiles.json`
    /// entry) or directly to a standalone file when `name_or_path` looks like a file path.
    pub fn save(&self, name_or_path: &str, profile: &Profile) -> Result<PathBuf> {
        profile.validate()?;
        if looks_like_path(name_or_path) {
            let path = PathBuf::from(name_or_path);
            profile.save_file(&path)?;
            return Ok(path);
        }

        validate_profile_name(name_or_path)?;
        let rel = PathBuf::from("profiles").join(format!("{name_or_path}.json"));
        let full = self.config_dir.join(&rel);
        profile.save_file(&full)?;

        let mut index = self.load_index()?;
        index.profiles.insert(name_or_path.to_owned(), rel);
        self.save_index(&index)?;
        Ok(full)
    }

    /// Registers an existing external profile `.json` file under a short `name` in `profiles.json`.
    pub fn register(&self, name: &str, file_path: impl AsRef<Path>) -> Result<()> {
        validate_profile_name(name)?;
        let path = file_path.as_ref();
        let _ = Profile::load_file(path)?;
        let stored = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());

        let mut index = self.load_index()?;
        index.profiles.insert(name.to_owned(), stored);
        self.save_index(&index)
    }

    /// Sets the default profile in `profiles.json` (accepts a profile name or a `.json` file path).
    pub fn set_default(&self, name_or_path: &str) -> Result<String> {
        let resolved = self.resolve_existing_path(name_or_path)?;
        let _ = Profile::load_file(&resolved)?;

        let stored_default = if looks_like_path(name_or_path) {
            fs::canonicalize(&resolved)
                .unwrap_or(resolved)
                .to_string_lossy()
                .into_owned()
        } else {
            name_or_path.to_owned()
        };

        let mut index = self.load_index()?;
        index.default = Some(stored_default.clone());
        self.save_index(&index)?;
        Ok(stored_default)
    }

    /// Clears the default profile setting in `profiles.json`.
    pub fn clear_default(&self) -> Result<()> {
        let mut index = self.load_index()?;
        index.default = None;
        self.save_index(&index)
    }

    /// Deletes a named profile from `profiles.json`, removing its `.json` file only if it lives
    /// inside `profiles/` (external linked files are unregistered without deleting the file).
    pub fn delete(&self, name: &str) -> Result<()> {
        validate_profile_name(name)?;
        let mut index = self.load_index()?;
        let removed_entry = index.profiles.remove(name);
        let managed_file = self.profiles_dir().join(format!("{name}.json"));

        let mut existed = removed_entry.is_some();
        if let Some(ref rel_or_abs) = removed_entry {
            let full = self.resolve_stored_path(rel_or_abs);
            if self.is_managed_profile_file(&full) {
                fs::remove_file(&full)?;
            }
        } else if self.is_managed_profile_file(&managed_file) {
            fs::remove_file(&managed_file)?;
            existed = true;
        }

        if !existed {
            return Err(InstError::InvalidConfig(format!(
                "profile '{name}' not found"
            )));
        }

        if index.default.as_deref() == Some(name) {
            index.default = None;
        }
        self.save_index(&index)
    }

    /// Lists all named profiles (combining `profiles.json` entries and `profiles/*.json` files).
    pub fn list(&self) -> Result<Vec<ProfileEntry>> {
        let index = self.load_index()?;
        let mut map: BTreeMap<String, PathBuf> = BTreeMap::new();

        // Discover any .json files dropped directly into <config_dir>/profiles/.
        if let Ok(read_dir) = fs::read_dir(self.profiles_dir()) {
            for entry in read_dir.flatten() {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) == Some("json")
                    && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
                    && validate_profile_name(stem).is_ok()
                {
                    map.insert(stem.to_owned(), path);
                }
            }
        }

        // Overlay explicit entries from profiles.json (takes precedence).
        for (name, p) in &index.profiles {
            map.insert(name.clone(), self.resolve_stored_path(p));
        }

        let default_ref = index.default.as_deref();
        let entries = map
            .into_iter()
            .map(|(name, path)| {
                let is_default = default_ref == Some(name.as_str())
                    || default_ref.is_some_and(|d| Path::new(d) == path);
                ProfileEntry {
                    name,
                    path,
                    is_default,
                }
            })
            .collect();
        Ok(entries)
    }

    fn resolve_stored_path(&self, stored: &Path) -> PathBuf {
        if stored.is_absolute() {
            stored.to_path_buf()
        } else {
            self.config_dir.join(stored)
        }
    }

    fn is_managed_profile_file(&self, path: &Path) -> bool {
        let Ok(meta) = fs::symlink_metadata(path) else {
            return false;
        };
        if !meta.file_type().is_file() {
            return false;
        }
        let (Ok(dir), Ok(target)) = (
            fs::canonicalize(self.profiles_dir()),
            fs::canonicalize(path),
        ) else {
            return false;
        };
        target.starts_with(&dir) && target != dir
    }

    fn resolve_existing_path(&self, name_or_path: &str) -> Result<PathBuf> {
        let as_path = Path::new(name_or_path);
        if looks_like_path(name_or_path) || as_path.is_file() {
            if as_path.is_file() {
                return Ok(as_path.to_path_buf());
            }
            return Err(InstError::InvalidConfig(format!(
                "profile file not found: {}",
                as_path.display()
            )));
        }

        validate_profile_name(name_or_path)?;
        let index = self.load_index()?;
        if let Some(stored) = index.profiles.get(name_or_path) {
            let full = self.resolve_stored_path(stored);
            if full.is_file() {
                return Ok(full);
            }
            return Err(InstError::InvalidConfig(format!(
                "profile '{name_or_path}' points to missing file {}",
                full.display()
            )));
        }

        let discovered = self.profiles_dir().join(format!("{name_or_path}.json"));
        if discovered.is_file() {
            return Ok(discovered);
        }

        Err(InstError::InvalidConfig(format!(
            "profile '{name_or_path}' not found"
        )))
    }
}

/// Returns `true` when `input` should be treated as a filesystem path rather than a profile name.
pub fn looks_like_path(input: &str) -> bool {
    input.contains('/') || input.contains('\\') || input.ends_with(".json")
}

/// Validates a managed profile name (`[A-Za-z0-9._-]`, 1–64 chars, no `.`/`..` traversal).
pub fn validate_profile_name(name: &str) -> Result<()> {
    if name.is_empty() || name.len() > 64 {
        return Err(InstError::InvalidConfig(
            "profile name must be 1 to 64 characters".into(),
        ));
    }
    if name == "." || name == ".." || name.contains("..") {
        return Err(InstError::InvalidConfig(
            "profile name must not contain '..'".into(),
        ));
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(InstError::InvalidConfig(
            "profile name may only contain letters, digits, '-', '_', and '.'".into(),
        ));
    }
    Ok(())
}

fn default_config_dir() -> Option<PathBuf> {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
        && !xdg.trim().is_empty()
    {
        return Some(PathBuf::from(xdg).join("inst"));
    }
    std::env::var("HOME")
        .ok()
        .filter(|h| !h.trim().is_empty())
        .map(|h| PathBuf::from(h).join(".config").join("inst"))
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;

    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("json.tmp.{}.{seq}", std::process::id()));
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&tmp)?;
    if let Err(err) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = fs::remove_file(&tmp);
        return Err(err.into());
    }
    drop(file);
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(err.into());
    }
    Ok(())
}

fn validate_schema_version(version: u32, kind: &str) -> Result<()> {
    if version == 0 || version > PROFILE_SCHEMA_VERSION {
        return Err(InstError::InvalidConfig(format!(
            "unsupported {kind} schema version {version} (supported: 1..={PROFILE_SCHEMA_VERSION})"
        )));
    }
    Ok(())
}

fn default_schema_version() -> u32 {
    PROFILE_SCHEMA_VERSION
}
fn default_duration_secs() -> u64 {
    8
}
fn default_timeout_secs() -> u64 {
    15
}
fn default_true() -> bool {
    true
}
fn default_unit() -> Unit {
    Unit::Mbps
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_store(tag: &str) -> (PathBuf, ProfileStore) {
        let dir =
            std::env::temp_dir().join(format!("inst_profile_test_{tag}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        (dir.clone(), ProfileStore::open(dir))
    }

    #[test]
    fn saves_loads_defaults_and_deletes_named_profiles() {
        let (dir, store) = temp_store("named");
        let p = Profile {
            base_url: ServerUrl::parse("http://192.168.1.5:8080").unwrap(),
            streams: StreamCount::new(6).unwrap(),
            duration_secs: 5,
            unit: Unit::MBytesPerSec,
            download_limit_bps: Some(RateLimit::const_mbps(50)),
            ..Profile::default()
        };

        let saved_path = store.save("office-lan", &p).unwrap();
        assert_eq!(saved_path, dir.join("profiles/office-lan.json"));
        assert_eq!(store.load("office-lan").unwrap(), p);

        store.set_default("office-lan").unwrap();
        let (def_name, def_profile) = store.load_default().unwrap().unwrap();
        assert_eq!(def_name, "office-lan");
        assert_eq!(def_profile, p);

        let list = store.list().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].name, "office-lan");
        assert!(list[0].is_default);

        store.delete("office-lan").unwrap();
        assert!(!saved_path.exists());
        assert!(store.load_default().unwrap().is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn supports_standalone_profile_paths_and_external_links() {
        let (dir, store) = temp_store("paths");
        let external = dir.join("shared/vpn.json");
        let p = Profile {
            base_url: ServerUrl::parse("https://vpn.example:8443").unwrap(),
            streams: StreamCount::new(8).unwrap(),
            ..Profile::default()
        };

        // Save directly to a custom file path.
        store.save(external.to_str().unwrap(), &p).unwrap();
        assert!(external.is_file());
        assert_eq!(store.load(external.to_str().unwrap()).unwrap(), p);

        // Set external path as default directly.
        store.set_default(external.to_str().unwrap()).unwrap();
        let (_, def_p) = store.load_default().unwrap().unwrap();
        assert_eq!(def_p, p);

        // Register external file under an alias, then delete alias without removing the external file.
        store.register("corp-vpn", &external).unwrap();
        assert_eq!(store.load("corp-vpn").unwrap(), p);
        store.delete("corp-vpn").unwrap();
        assert!(
            external.is_file(),
            "deleting an external link must not delete the file"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_path_traversal_profile_names() {
        assert!(validate_profile_name("my-lan_01.v2").is_ok());
        assert!(validate_profile_name("").is_err());
        assert!(validate_profile_name("..").is_err());
        assert!(validate_profile_name("../evil").is_err());
        assert!(validate_profile_name("foo/bar").is_err());
        assert!(validate_profile_name("bad space").is_err());
    }

    #[test]
    fn validates_and_persists_schema_version() {
        let (dir, store) = temp_store("version");
        let saved_path = store.save("v1", &Profile::default()).unwrap();

        let profile_raw = fs::read_to_string(&saved_path).unwrap();
        assert!(profile_raw.contains("\"version\": 1"));
        let index_raw = fs::read_to_string(store.index_path()).unwrap();
        assert!(index_raw.contains("\"version\": 1"));

        // Missing version in hand-written JSON defaults to v1.
        let minimal = dir.join("minimal.json");
        fs::write(&minimal, "{}\n").unwrap();
        assert_eq!(
            Profile::load_file(&minimal).unwrap().version,
            PROFILE_SCHEMA_VERSION
        );

        // Unsupported future or zero version is rejected for both profile and profiles.json.
        let future = dir.join("future.json");
        fs::write(&future, "{\"version\": 99}\n").unwrap();
        assert!(matches!(
            Profile::load_file(&future),
            Err(InstError::InvalidConfig(_))
        ));

        let zero = dir.join("zero.json");
        fs::write(&zero, "{\"version\": 0}\n").unwrap();
        assert!(matches!(
            Profile::load_file(&zero),
            Err(InstError::InvalidConfig(_))
        ));

        fs::write(store.index_path(), "{\"version\": 2}\n").unwrap();
        assert!(matches!(
            store.load_index(),
            Err(InstError::InvalidConfig(_))
        ));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn delete_refuses_path_traversal_and_sets_private_mode() {
        let (dir, store) = temp_store("delete_safety");
        let saved = store.save("safe", &Profile::default()).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&saved).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        // Craft an index entry attempting lexical traversal out of profiles/.
        let victim = dir.join("victim.txt");
        fs::write(&victim, "keep me").unwrap();
        let mut index = store.load_index().unwrap();
        index
            .profiles
            .insert("escape".into(), PathBuf::from("profiles/../victim.txt"));
        store.save_index(&index).unwrap();

        store.delete("escape").unwrap();
        assert!(
            victim.is_file(),
            "traversal entry must not delete files outside profiles/"
        );

        #[cfg(unix)]
        {
            let link = store.profiles_dir().join("symlinked.json");
            std::os::unix::fs::symlink(&victim, &link).unwrap();
            let mut idx = store.load_index().unwrap();
            idx.profiles
                .insert("symlinked".into(), PathBuf::from("profiles/symlinked.json"));
            store.save_index(&idx).unwrap();
            store.delete("symlinked").unwrap();
            assert!(
                victim.is_file(),
                "symlink entry must not delete target file"
            );
            assert!(link.symlink_metadata().is_ok());
        }

        let _ = fs::remove_dir_all(&dir);
    }
}
