use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use fs2::FileExt;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::errors::{PhontrolError, Result};
use crate::screen::{Element, ScreenSnapshot};

pub const SCHEMA_VERSION: u32 = 1;

pub fn default_global_state_dir() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_STATE_HOME") {
        let trimmed = xdg.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed).join("phontrol");
        }
    }
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".local")
        .join("state")
        .join("phontrol")
}

pub fn resolve_state_dir(override_dir: Option<&Path>) -> PathBuf {
    if let Some(p) = override_dir {
        return p.to_path_buf();
    }
    if let Ok(env) = std::env::var("PHONTROL_STATE_DIR") {
        let trimmed = env.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    default_global_state_dir()
}

pub fn resolve_cache_dir() -> PathBuf {
    if let Ok(env) = std::env::var("PHONTROL_CACHE_DIR") {
        let trimmed = env.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    if let Ok(xdg) = std::env::var("XDG_CACHE_HOME") {
        let trimmed = xdg.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed).join("phontrol");
        }
    }
    dirs::cache_dir()
        .or_else(|| dirs::home_dir().map(|h| h.join(".cache")))
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join("phontrol")
}

pub fn unix_secs_f64() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub fn validate_cursor_name(cursor: &str) -> Result<()> {
    if cursor.is_empty()
        || cursor.len() > 64
        || !cursor
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return Err(PhontrolError::validation(
            "invalid_cursor",
            format!(
                "Invalid digest cursor name {cursor:?}; use 1..=64 ASCII letters, digits, '_' or '-'."
            ),
        ));
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AliasEntry {
    pub serial: String,
    #[serde(default)]
    pub hardware_serial: String,
    #[serde(default)]
    pub device_key: String,
    #[serde(default)]
    pub updated_at: f64,
}

pub fn validate_alias_name(name: &str) -> Result<()> {
    let bytes = name.as_bytes();
    if bytes.is_empty()
        || bytes.len() > 48
        || !bytes[0].is_ascii_alphabetic()
        || !bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return Err(PhontrolError::validation(
            "invalid_alias",
            format!(
                "Invalid alias name {name:?}; start with an ASCII letter and use 1..=48 ASCII letters, digits, '_' or '-'."
            ),
        ));
    }
    if name.to_ascii_lowercase().starts_with("emulator-") {
        return Err(PhontrolError::validation(
            "invalid_alias",
            "Alias names cannot start with 'emulator-' (reserved for ADB emulators).",
        ));
    }
    Ok(())
}

pub fn validate_target_serial(serial: &str) -> Result<()> {
    let clean = serial.trim();
    if clean.is_empty()
        || clean != serial
        || clean.len() > 128
        || clean.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(PhontrolError::validation(
            "invalid_serial",
            "Target device serial must be a non-empty token without whitespace or control characters.",
        ));
    }
    Ok(())
}

pub fn aliases_path(state_dir: &Path) -> PathBuf {
    state_dir.join("aliases.json")
}

pub fn lock_aliases(state_dir: &Path, timeout_sec: f64) -> Result<LockGuard> {
    if !timeout_sec.is_finite() || !(0.1..=3600.0).contains(&timeout_sec) {
        return Err(PhontrolError::validation(
            "invalid_lock_timeout",
            "--lock-timeout must be a finite number in 0.1..=3600 seconds.",
        ));
    }
    fs::create_dir_all(state_dir).map_err(|e| {
        PhontrolError::new(
            "io_error",
            format!("Failed to create state dir {}: {e}", state_dir.display()),
        )
    })?;
    let lock_path = state_dir.join("aliases.lock");
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|e| {
            PhontrolError::new(
                "io_error",
                format!("Failed to open alias lock {}: {e}", lock_path.display()),
            )
        })?;
    let wait_dur = Duration::from_secs_f64(timeout_sec);
    let deadline = Instant::now().checked_add(wait_dur).ok_or_else(|| {
        PhontrolError::validation("invalid_lock_timeout", "--lock-timeout overflowed clock.")
    })?;
    let contended_os = fs2::lock_contended_error().raw_os_error();
    loop {
        match file.try_lock_exclusive() {
            Ok(()) => return Ok(LockGuard { file }),
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || (contended_os.is_some() && e.raw_os_error() == contended_os) =>
            {
                if Instant::now() >= deadline {
                    return Err(PhontrolError::new(
                        "lock_timeout",
                        format!("Timed out waiting {timeout_sec:.1}s for aliases lock."),
                    ));
                }
                thread::sleep(Duration::from_millis(25));
            }
            Err(e) => {
                return Err(PhontrolError::new(
                    "io_error",
                    format!("Failed to acquire alias lock {}: {e}", lock_path.display()),
                ));
            }
        }
    }
}

struct StrictAliasMap(BTreeMap<String, AliasEntry>);

impl<'de> serde::Deserialize<'de> for StrictAliasMap {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct AliasMapVisitor;
        impl<'de> serde::de::Visitor<'de> for AliasMapVisitor {
            type Value = StrictAliasMap;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "a JSON object mapping alias names to AliasEntry records")
            }
            fn visit_map<A>(self, mut map: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let mut out = BTreeMap::new();
                while let Some((k, v)) = map.next_entry::<String, AliasEntry>()? {
                    if let Err(e) = validate_alias_name(&k) {
                        return Err(serde::de::Error::custom(e.message));
                    }
                    if let Err(e) = validate_target_serial(&v.serial) {
                        return Err(serde::de::Error::custom(format!(
                            "alias {k:?}: {}",
                            e.message
                        )));
                    }
                    if out.insert(k.clone(), v).is_some() {
                        return Err(serde::de::Error::custom(format!(
                            "duplicate alias key {k:?}"
                        )));
                    }
                }
                Ok(StrictAliasMap(out))
            }
        }
        deserializer.deserialize_map(AliasMapVisitor)
    }
}

pub fn load_aliases(state_dir: &Path) -> Result<BTreeMap<String, AliasEntry>> {
    use std::io::Read;
    let p = aliases_path(state_dir);
    let mut fh = match File::open(&p) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(e) => {
            return Err(PhontrolError::new(
                "io_error",
                format!("Failed to read alias store {}: {e}", p.display()),
            ));
        }
    };
    let meta = fh.metadata().map_err(|e| {
        PhontrolError::new(
            "io_error",
            format!("Failed to stat alias store {}: {e}", p.display()),
        )
    })?;
    if !meta.is_file() {
        return Err(PhontrolError::new(
            "corrupt_aliases",
            format!("Alias store {} must be a regular file.", p.display()),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = meta.permissions().mode() & 0o777;
        if (mode & 0o077) != 0 {
            return Err(PhontrolError::new(
                "unsafe_alias_permissions",
                format!(
                    "Alias store {} has unsafe permissions {:04o}; run `chmod 600 {}` before continuing.",
                    p.display(),
                    mode,
                    p.display()
                ),
            ));
        }
    }
    let mut text = String::new();
    fh.read_to_string(&mut text).map_err(|e| {
        PhontrolError::new(
            "io_error",
            format!("Failed to read alias store {}: {e}", p.display()),
        )
    })?;
    let parsed: StrictAliasMap = serde_json::from_str(&text).map_err(|e| {
        PhontrolError::new(
            "corrupt_aliases",
            format!(
                "Alias store {} is corrupt ({e}); fix or remove the file to continue.",
                p.display()
            ),
        )
    })?;
    Ok(parsed.0)
}

/// Load aliases from `state_dir`, merging missing keys from each directory in `fallback_dirs`
/// in priority order (custom `state_dir` entries always win on conflict).
pub fn load_aliases_with_fallback_dirs(
    state_dir: &Path,
    fallback_dirs: &[PathBuf],
) -> Result<BTreeMap<String, AliasEntry>> {
    let mut aliases = load_aliases(state_dir)?;
    for dir in fallback_dirs {
        if dir == state_dir {
            continue;
        }
        if let Ok(global_aliases) = load_aliases(dir) {
            for (k, v) in global_aliases {
                aliases.entry(k).or_insert(v);
            }
        }
    }
    Ok(aliases)
}

/// Load aliases from `state_dir`, falling back to the default global `aliases.json`
/// for any alias name not defined in `state_dir` (unless `PHONTROL_NO_GLOBAL_ALIASES=1`).
/// Custom `state_dir` entries always take precedence on conflict.
pub fn load_aliases_with_fallback(state_dir: &Path) -> Result<BTreeMap<String, AliasEntry>> {
    let disable_fallback = std::env::var("PHONTROL_NO_GLOBAL_ALIASES")
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"));
    if disable_fallback {
        return load_aliases(state_dir);
    }

    let mut fallback_dirs = Vec::new();
    let env_default = resolve_state_dir(None);
    if env_default != state_dir {
        fallback_dirs.push(env_default);
    }
    let global_default = default_global_state_dir();
    if global_default != state_dir && !fallback_dirs.contains(&global_default) {
        fallback_dirs.push(global_default);
    }
    load_aliases_with_fallback_dirs(state_dir, &fallback_dirs)
}

pub fn save_aliases(state_dir: &Path, aliases: &BTreeMap<String, AliasEntry>) -> Result<()> {
    let p = aliases_path(state_dir);
    atomic_write_json_private(&p, aliases)
}

fn atomic_write_text_inner(path: &Path, text: &str, private: bool) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| {
            PhontrolError::new(
                "io_error",
                format!("Failed to create dir {}: {e}", parent.display()),
            )
        })?;
    }
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let fname = path.file_name().and_then(|n| n.to_str()).unwrap_or("tmp");
    let tmp_path = path.with_file_name(format!(".{fname}.{pid}.{nanos}.tmp"));
    {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        if private {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut fh = opts.open(&tmp_path).map_err(|e| {
            PhontrolError::new(
                "io_error",
                format!("Failed to write {}: {e}", tmp_path.display()),
            )
        })?;
        #[cfg(unix)]
        if private {
            use std::os::unix::fs::PermissionsExt;
            fh.set_permissions(fs::Permissions::from_mode(0o600))
                .map_err(|e| {
                    let _ = fs::remove_file(&tmp_path);
                    PhontrolError::new(
                        "io_error",
                        format!(
                            "Failed to set 0600 permissions on {}: {e}",
                            tmp_path.display()
                        ),
                    )
                })?;
        }
        fh.write_all(text.as_bytes()).map_err(|e| {
            let _ = fs::remove_file(&tmp_path);
            PhontrolError::new(
                "io_error",
                format!("Failed to write {}: {e}", tmp_path.display()),
            )
        })?;
        fh.sync_all().map_err(|e| {
            let _ = fs::remove_file(&tmp_path);
            PhontrolError::new(
                "io_error",
                format!("Failed to sync {}: {e}", tmp_path.display()),
            )
        })?;
    }
    fs::rename(&tmp_path, path).map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        PhontrolError::new(
            "io_error",
            format!("Failed to rename {}: {e}", path.display()),
        )
    })?;
    Ok(())
}

pub fn atomic_write_text(path: &Path, text: &str) -> Result<()> {
    atomic_write_text_inner(path, text, false)
}

pub fn atomic_write_json<T: Serialize>(path: &Path, data: &T) -> Result<()> {
    let mut s = serde_json::to_string_pretty(data)
        .map_err(|e| PhontrolError::new("json_error", format!("Failed to serialize JSON: {e}")))?;
    s.push('\n');
    atomic_write_text_inner(path, &s, false)
}

pub fn atomic_write_json_private<T: Serialize>(path: &Path, data: &T) -> Result<()> {
    let mut s = serde_json::to_string_pretty(data)
        .map_err(|e| PhontrolError::new("json_error", format!("Failed to serialize JSON: {e}")))?;
    s.push('\n');
    atomic_write_text_inner(path, &s, true)
}

pub fn read_json_optional(path: &Path) -> (Option<Value>, bool) {
    if !path.exists() {
        return (None, false);
    }
    let Ok(text) = fs::read_to_string(path) else {
        return (None, true);
    };
    match serde_json::from_str::<Value>(&text) {
        Ok(v) if v.is_object() => (Some(v), false),
        _ => (None, true),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RefEntry {
    #[serde(rename = "ref")]
    pub ref_num: u64,
    pub last_gen: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RefDetail {
    pub device_key: String,
    pub epoch: u64,
    #[serde(rename = "gen")]
    pub generation: u64,
    pub app_pkg: String,
    pub focus_window: String,
    pub rotation: i32,
    pub role: String,
    pub label: String,
    pub resource_id: String,
    pub path: String,
    pub dup_index: usize,
    pub dup_count: usize,
    pub bounds: crate::screen::Rect,
    pub identity_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionBaseline {
    pub epoch: u64,
    #[serde(rename = "gen")]
    pub generation: u64,
    pub app_pkg: String,
    pub rotation: i32,
    pub width: i32,
    pub height: i32,
    pub locked: bool,
    pub ocr_enabled: bool,
    pub max_elements: Option<usize>,
    pub truncated: bool,
    #[serde(default)]
    pub interactive_only: bool,
    pub tree_lines: BTreeMap<String, String>,
    pub ocr_lines: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RefsState {
    pub schema_version: u32,
    pub device_key: String,
    pub epoch: u64,
    #[serde(rename = "gen")]
    pub generation: u64,
    pub next_ref: u64,
    pub ref_map: HashMap<String, RefEntry>,
    pub ref_details: HashMap<String, RefDetail>,
    pub sessions: HashMap<String, SessionBaseline>,
}

impl RefsState {
    pub fn fresh(device_key: impl Into<String>, epoch: u64) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            device_key: device_key.into(),
            epoch,
            generation: 0,
            next_ref: 1,
            ref_map: HashMap::new(),
            ref_details: HashMap::new(),
            sessions: HashMap::new(),
        }
    }
}

#[derive(Debug)]
pub struct LockGuard {
    file: File,
}

impl Drop for LockGuard {
    fn drop(&mut self) {
        let _ = FileExt::unlock(&self.file);
    }
}

#[derive(Debug, Clone)]
pub struct DeviceStateStore {
    pub state_dir: PathBuf,
    pub device_key: String,
}

impl DeviceStateStore {
    pub fn new(state_dir: PathBuf, device_key: impl Into<String>) -> Result<Self> {
        fs::create_dir_all(&state_dir).map_err(|e| {
            PhontrolError::new(
                "io_error",
                format!("Failed to create state dir {}: {e}", state_dir.display()),
            )
        })?;
        Ok(Self {
            state_dir,
            device_key: device_key.into(),
        })
    }

    pub fn lock_path(&self) -> PathBuf {
        self.state_dir.join(format!("{}.lock", self.device_key))
    }
    pub fn epoch_path(&self) -> PathBuf {
        self.state_dir.join(format!("{}.epoch", self.device_key))
    }
    pub fn refs_path(&self) -> PathBuf {
        self.state_dir
            .join(format!("{}.refs.json", self.device_key))
    }
    pub fn record_path(&self) -> PathBuf {
        self.state_dir
            .join(format!("{}.record.json", self.device_key))
    }
    pub fn ime_path(&self) -> PathBuf {
        self.state_dir.join(format!("{}.ime.json", self.device_key))
    }
    pub fn wifi_path(&self) -> PathBuf {
        self.state_dir
            .join(format!("{}.wifi.json", self.device_key))
    }
    pub fn session_path(&self) -> PathBuf {
        self.state_dir
            .join(format!("{}.session.json", self.device_key))
    }
    pub fn macro_path(&self) -> PathBuf {
        self.state_dir
            .join(format!("{}.macro.json", self.device_key))
    }
    pub fn events_path(&self) -> PathBuf {
        self.state_dir
            .join(format!("{}.events.json", self.device_key))
    }

    pub fn mirror_marker_path(&self) -> PathBuf {
        self.state_dir
            .join(format!("{}.mirror.active", self.device_key))
    }

    pub fn digest_path(&self, cursor: &str) -> Result<PathBuf> {
        validate_cursor_name(cursor)?;
        Ok(self
            .state_dir
            .join(format!("{}.digest.{cursor}.json", self.device_key)))
    }

    pub fn load_digest(&self, cursor: &str) -> Result<Option<Value>> {
        let p = self.digest_path(cursor)?;
        match fs::read_to_string(&p) {
            Ok(text) => {
                let parsed: Value = serde_json::from_str(&text).map_err(|e| {
                    PhontrolError::new(
                        "corrupt_cursor",
                        format!(
                            "Digest cursor {cursor:?} is corrupt ({e}); pass `--reset` to rebuild it."
                        ),
                    )
                })?;
                if !parsed.is_object() {
                    return Err(PhontrolError::new(
                        "corrupt_cursor",
                        format!(
                            "Digest cursor {cursor:?} is not a JSON object; pass `--reset` to rebuild it."
                        ),
                    ));
                }
                Ok(Some(parsed))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(PhontrolError::new(
                "io_error",
                format!("Failed to read digest cursor {cursor:?}: {e}"),
            )),
        }
    }

    pub fn save_digest(&self, cursor: &str, data: &Value) -> Result<()> {
        let p = self.digest_path(cursor)?;
        atomic_write_json_private(&p, data)
    }

    pub fn clear_digest(&self, cursor: &str) -> Result<bool> {
        let p = self.digest_path(cursor)?;
        if p.exists() {
            fs::remove_file(&p).map_err(|e| {
                PhontrolError::new("io_error", format!("Failed to remove digest cursor: {e}"))
            })?;
            return Ok(true);
        }
        Ok(false)
    }

    /// Non-mutating read of refs.json for read-only observers (such as `mirror`).
    /// Never initializes, resets, or modifies state files on disk.
    pub fn peek_refs_readonly(&self) -> Option<RefsState> {
        let (val, _) = read_json_optional(&self.refs_path());
        serde_json::from_value(val?).ok()
    }

    pub fn set_mirror_active(&self, active: bool) {
        let p = self.mirror_marker_path();
        if active {
            let _ = atomic_write_text(&p, &format!("{:.3}\n", unix_secs_f64()));
        } else {
            let _ = fs::remove_file(p);
        }
    }

    pub fn is_mirror_active(&self) -> bool {
        let p = self.mirror_marker_path();
        let Ok(raw) = fs::read_to_string(&p) else {
            return false;
        };
        let Ok(ts) = raw.trim().parse::<f64>() else {
            return false;
        };
        (unix_secs_f64() - ts).abs() <= 120.0
    }

    pub fn lock(&self, timeout_sec: f64) -> Result<LockGuard> {
        if !timeout_sec.is_finite() || !(0.1..=3600.0).contains(&timeout_sec) {
            return Err(PhontrolError::validation(
                "invalid_lock_timeout",
                "--lock-timeout must be a finite number in 0.1..=3600 seconds.",
            ));
        }
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(self.lock_path())
            .map_err(|e| {
                PhontrolError::new("io_error", format!("Failed to open lock file: {e}"))
            })?;

        let deadline = Instant::now()
            .checked_add(Duration::from_secs_f64(timeout_sec))
            .ok_or_else(|| {
                PhontrolError::validation(
                    "invalid_lock_timeout",
                    "--lock-timeout overflowed clock.",
                )
            })?;
        let contended_os = fs2::lock_contended_error().raw_os_error();
        loop {
            match file.try_lock_exclusive() {
                Ok(()) => return Ok(LockGuard { file }),
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        || (contended_os.is_some() && e.raw_os_error() == contended_os) =>
                {
                    let now = Instant::now();
                    if now >= deadline {
                        return Err(PhontrolError::new(
                            "lock_timeout",
                            format!(
                                "Timed out waiting {:.1}s for device lock ({}).",
                                timeout_sec, self.device_key
                            ),
                        ));
                    }
                    let rem = deadline.saturating_duration_since(now);
                    thread::sleep(
                        rem.min(Duration::from_millis(50))
                            .max(Duration::from_millis(5)),
                    );
                }
                Err(e) => {
                    return Err(PhontrolError::new(
                        "io_error",
                        format!("Failed to acquire device lock ({}): {e}", self.device_key),
                    ));
                }
            }
        }
    }

    pub fn read_epoch(&self) -> Result<u64> {
        let p = self.epoch_path();
        if !p.exists() {
            atomic_write_text(&p, "1\n")?;
            return Ok(1);
        }
        if let Ok(raw) = fs::read_to_string(&p)
            && let Ok(val) = raw.trim().parse::<u64>()
            && val >= 1
        {
            return Ok(val);
        }
        let fallback = (unix_secs_f64() * 1000.0) as u64;
        atomic_write_text(&p, &format!("{fallback}\n"))?;
        Ok(fallback)
    }

    pub fn bump_epoch(&self) -> Result<u64> {
        let cur = self.read_epoch()?;
        let nxt = cur.saturating_add(1);
        atomic_write_text(&self.epoch_path(), &format!("{nxt}\n"))?;
        Ok(nxt)
    }

    pub fn load_refs(&self) -> Result<RefsState> {
        let epoch = self.read_epoch()?;
        let p = self.refs_path();
        if !p.exists() {
            return Ok(RefsState::fresh(&self.device_key, epoch));
        }
        let Ok(text) = fs::read_to_string(&p) else {
            return self.recover_corrupt_refs("unreadable");
        };
        match serde_json::from_str::<RefsState>(&text) {
            Ok(state)
                if state.schema_version == SCHEMA_VERSION
                    && state.device_key == self.device_key
                    && state.epoch == epoch =>
            {
                Ok(state)
            }
            Ok(_) => self.recover_corrupt_refs("incompatible"),
            Err(_) => self.recover_corrupt_refs("corrupt"),
        }
    }

    fn recover_corrupt_refs(&self, reason: &str) -> Result<RefsState> {
        let new_epoch = self.bump_epoch()?;
        eprintln!(
            "Warning: {reason} state file {}; reset to epoch {new_epoch}.",
            self.refs_path().display()
        );
        let fresh = RefsState::fresh(&self.device_key, new_epoch);
        self.save_refs(&fresh)?;
        Ok(fresh)
    }

    pub fn save_refs(&self, state: &RefsState) -> Result<()> {
        atomic_write_json(&self.refs_path(), state)
    }

    pub fn reset_refs(&self) -> Result<u64> {
        let new_epoch = self.bump_epoch()?;
        let fresh = RefsState::fresh(&self.device_key, new_epoch);
        self.save_refs(&fresh)?;
        Ok(new_epoch)
    }

    pub fn update_ref_details(
        &self,
        state: &mut RefsState,
        snapshot: &ScreenSnapshot,
        elements: &[Element],
    ) {
        let mut base_totals: HashMap<String, usize> = HashMap::new();
        for elem in elements {
            if elem.ref_id.is_empty() || elem.source != "tree" {
                continue;
            }
            let base = format!(
                "{}\0{}\0{}\0{}\0{}\0{}",
                snapshot.app_pkg,
                snapshot.rotation,
                elem.role,
                elem.label,
                elem.resource_id,
                elem.path
            );
            *base_totals.entry(base).or_insert(0) += 1;
        }
        for elem in elements {
            if elem.ref_id.is_empty() || elem.source != "tree" {
                continue;
            }
            let base = format!(
                "{}\0{}\0{}\0{}\0{}\0{}",
                snapshot.app_pkg,
                snapshot.rotation,
                elem.role,
                elem.label,
                elem.resource_id,
                elem.path
            );
            let dup_count = base_totals.get(&base).copied().unwrap_or(1);
            state.ref_details.insert(
                elem.ref_id.clone(),
                RefDetail {
                    device_key: self.device_key.clone(),
                    epoch: state.epoch,
                    generation: state.generation,
                    app_pkg: snapshot.app_pkg.clone(),
                    focus_window: snapshot.focus_window.clone(),
                    rotation: snapshot.rotation,
                    role: elem.role.clone(),
                    label: elem.label.clone(),
                    resource_id: elem.resource_id.clone(),
                    path: elem.path.clone(),
                    dup_index: elem.dup_index,
                    dup_count,
                    bounds: elem.bounds,
                    identity_key: elem.identity_key(&snapshot.app_pkg, snapshot.rotation),
                },
            );
        }
        let active: std::collections::HashSet<String> = state
            .ref_map
            .values()
            .map(|v| format!("{}.{}", state.epoch, v.ref_num))
            .collect();
        state.ref_details.retain(|k, _| active.contains(k));
    }

    #[allow(clippy::too_many_arguments)]
    pub fn save_session_baseline(
        &self,
        state: &mut RefsState,
        session: &str,
        snapshot: &ScreenSnapshot,
        shown_tree: &[Element],
        shown_ocr: &[Element],
        ocr_enabled: bool,
        max_elements: Option<usize>,
        truncated: bool,
        interactive_only: bool,
    ) {
        let mut tree_lines = BTreeMap::new();
        for elem in shown_tree {
            if !elem.ref_id.is_empty() {
                tree_lines.insert(elem.ref_id.clone(), elem.render_line());
            }
        }
        let ocr_lines = shown_ocr.iter().map(Element::render_line).collect();
        state.sessions.insert(
            session.to_string(),
            SessionBaseline {
                epoch: state.epoch,
                generation: state.generation,
                app_pkg: snapshot.app_pkg.clone(),
                rotation: snapshot.rotation,
                width: snapshot.width,
                height: snapshot.height,
                locked: snapshot.locked,
                ocr_enabled,
                max_elements,
                truncated,
                interactive_only,
                tree_lines,
                ocr_lines,
            },
        );
    }

    pub fn load_record(&self) -> Option<Value> {
        read_json_optional(&self.record_path()).0
    }
    pub fn save_record(&self, data: &Value) -> Result<()> {
        atomic_write_json(&self.record_path(), data)
    }
    pub fn clear_record(&self) {
        let _ = fs::remove_file(self.record_path());
    }

    pub fn load_ime(&self) -> Option<Value> {
        read_json_optional(&self.ime_path()).0
    }
    pub fn save_ime(&self, data: &Value) -> Result<()> {
        atomic_write_json(&self.ime_path(), data)
    }
    pub fn clear_ime(&self) {
        let _ = fs::remove_file(self.ime_path());
    }

    pub fn load_wifi(&self) -> Option<Value> {
        read_json_optional(&self.wifi_path()).0
    }
    pub fn save_wifi(&self, data: &Value) -> Result<()> {
        atomic_write_json(&self.wifi_path(), data)
    }
    pub fn clear_wifi(&self) {
        let _ = fs::remove_file(self.wifi_path());
    }

    pub fn load_session(&self) -> Option<Value> {
        read_json_optional(&self.session_path()).0
    }
    pub fn save_session(&self, data: &Value) -> Result<()> {
        atomic_write_json(&self.session_path(), data)
    }
    pub fn clear_session(&self) {
        let _ = fs::remove_file(self.session_path());
    }

    pub fn load_macro(&self) -> Option<Value> {
        read_json_optional(&self.macro_path()).0
    }
    pub fn save_macro(&self, data: &Value) -> Result<()> {
        atomic_write_json(&self.macro_path(), data)
    }
    pub fn clear_macro(&self) {
        let _ = fs::remove_file(self.macro_path());
    }

    pub fn record_ui_event(&self, kind: &str, x: i32, y: i32, label: Option<&str>) {
        // Only record input coordinates while a local mirror session is actively running.
        if !self.is_mirror_active() {
            return;
        }
        let now = unix_secs_f64();
        let mut events: Vec<Value> = self
            .load_ui_events()
            .into_iter()
            .filter(|e| {
                e.get("ts")
                    .and_then(Value::as_f64)
                    .is_some_and(|ts| (now - ts) <= 15.0)
            })
            .collect();
        events.push(serde_json::json!({
            "ts": now,
            "kind": kind,
            "x": x,
            "y": y,
            "label": label,
        }));
        if events.len() > 30 {
            events = events.split_off(events.len() - 30);
        }
        let path = self.events_path();
        if atomic_write_json(&path, &serde_json::json!({ "events": events })).is_ok() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
            }
        }
    }

    pub fn load_ui_events(&self) -> Vec<Value> {
        let now = unix_secs_f64();
        read_json_optional(&self.events_path())
            .0
            .and_then(|v| v.get("events").and_then(Value::as_array).cloned())
            .unwrap_or_default()
            .into_iter()
            .filter(|e| {
                e.get("ts")
                    .and_then(Value::as_f64)
                    .is_some_and(|ts| (now - ts) <= 15.0)
            })
            .collect()
    }
}
