use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::ffi::OsStr;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;

use serde::{Deserialize, Serialize, de};
use serde_json as json;
use toml_edit::{DocumentMut, Item};

use crate::glob::glob_match;

/// A byte count parsed from and rendered as a human string. Accepts a
/// bare integer (bytes) or a `<number><unit>` form with a `B`, `KB`,
/// `MB`, or `GB` suffix, base 1024 and case-insensitive. Serializes to
/// the largest unit that divides it exactly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteSize(pub u64);

const KB: u64 = 1024;
const MB: u64 = 1024 * KB;
const GB: u64 = 1024 * MB;

impl ByteSize {
    pub fn bytes(self) -> u64 {
        self.0
    }
}

impl FromStr for ByteSize {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let s = s.trim();
        let upper = s.to_ascii_uppercase();
        let (num, unit) = match upper.strip_suffix("GB") {
            Some(n) => (n, GB),
            None => match upper.strip_suffix("MB") {
                Some(n) => (n, MB),
                None => match upper.strip_suffix("KB") {
                    Some(n) => (n, KB),
                    None => match upper.strip_suffix('B') {
                        Some(n) => (n, 1),
                        None => (upper.as_str(), 1),
                    },
                },
            },
        };
        let value: u64 = num
            .trim()
            .parse()
            .map_err(|e| format!("invalid size {s:?}: {e}"))?;
        value
            .checked_mul(unit)
            .map(ByteSize)
            .ok_or_else(|| format!("size overflows: {s}"))
    }
}

impl fmt::Display for ByteSize {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let n = self.0;
        if n != 0 && n.is_multiple_of(GB) {
            write!(f, "{}GB", n / GB)
        } else if n != 0 && n.is_multiple_of(MB) {
            write!(f, "{}MB", n / MB)
        } else if n != 0 && n.is_multiple_of(KB) {
            write!(f, "{}KB", n / KB)
        } else {
            write!(f, "{n}B")
        }
    }
}

impl Serialize for ByteSize {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for ByteSize {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl de::Visitor<'_> for V {
            type Value = ByteSize;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a byte count as an integer or a string like \"256MB\"")
            }
            fn visit_u64<E: de::Error>(self, v: u64) -> Result<ByteSize, E> {
                Ok(ByteSize(v))
            }
            fn visit_i64<E: de::Error>(self, v: i64) -> Result<ByteSize, E> {
                u64::try_from(v)
                    .map(ByteSize)
                    .map_err(|_e| E::custom("size must not be negative"))
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<ByteSize, E> {
                v.parse().map_err(E::custom)
            }
        }
        d.deserialize_any(V)
    }
}

/// Returns the gage home directory.
///
/// If `GAGE_HOME` is set, uses that value. Otherwise uses `$HOME/.gage`.
pub fn gage_home() -> PathBuf {
    if let Ok(home) = env::var("GAGE_HOME") {
        PathBuf::from(home)
    } else {
        let home = env::var("HOME").expect("HOME should be set");
        PathBuf::from(home).join(".gage")
    }
}

/// The base directory for derived caches when a caller names none:
/// `<gage_home>/cache`. A writer of derived data takes its cache root
/// from the caller, through the options or builder that opens it,
/// and falls back to this value.
pub fn default_cache_root() -> PathBuf {
    gage_home().join("cache")
}

/// Returns the agent session corpus root: `<gage_home>/claude`. Agent
/// session JSONLs are archived here per agent name, in the same layout
/// as the Claude projects dir.
pub fn agent_sessions_dir() -> PathBuf {
    gage_home().join("claude")
}

/// Returns the user config file path: `<gage_home>/config.toml`.
pub fn user_config_path() -> PathBuf {
    gage_home().join("config.toml")
}

/// Returns the plugin marketplace directory: `~/.gage/.plugin-marketplace`.
pub fn plugin_marketplace_dir() -> PathBuf {
    gage_home().join(".plugin-marketplace")
}

/// Display-friendly path for the user config file, with `~` in place
/// of `$HOME`.
pub fn display_user_config_path() -> String {
    crate::path::shorten_home(&user_config_path())
}

/// The settings of Gage. One schema describes every config file: the
/// user config, `<gage_home>/config.toml`, and each project config,
/// `<project>/.gage/config.toml`. A value of this type is one file
/// read alone, or the settings in effect for a directory, which
/// [`Config::load_in`] builds from every file that applies there.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub scanners: ScannerConfig,

    #[serde(default)]
    pub filters: FilterConfig,

    #[serde(default)]
    pub issues: IssuesConfig,

    #[serde(default)]
    pub storage: StorageConfig,

    #[serde(default)]
    pub backup: BackupConfig,

    #[serde(default)]
    pub drivers: DriversConfig,

    #[serde(default, skip_serializing_if = "SiteConfig::is_unnamed")]
    pub site: SiteConfig,

    #[serde(default, skip_serializing_if = "StoreConfig::is_unset")]
    pub store: StoreConfig,

    /// Names for native sources, one `name = "source"` entry each
    /// under `[native]`. A name is accepted wherever a source is and
    /// is read as its source, which is `SCHEME:PATH` or a scheme
    /// alone. A name is looked up before a scheme. The name
    /// [`DEFAULT_NATIVE`] is the source a command reads when it is
    /// given none. Each source is as its file wrote it: a relative
    /// path in a project config is under that project's directory, so
    /// a reader places it with the [`ConfigLayer`] that sets it.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub native: BTreeMap<String, String>,
}

/// The key under `[native]` that holds the default native source:
/// the source a command reads when it is given none. Every other key
/// in the table is a name a user chose.
pub const DEFAULT_NATIVE: &str = "default";

/// The `[store]` table.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoreConfig {
    /// The store, as written: a path that names a place under the
    /// `.gage` directory of the config file that sets it, such as
    /// `.gage/store.git`. [`config_store`] reads it as a full path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
}

impl StoreConfig {
    fn is_unset(&self) -> bool {
        self.path.is_none()
    }
}

/// One config file of those that apply in a directory.
#[derive(Debug, Clone)]
pub struct ConfigLayer {
    pub path: PathBuf,
    /// True for the user config and false for a project config
    pub user: bool,
    /// The settings the file sets itself, and no others
    pub table: toml::Table,
    /// The file read alone: each setting it sets, and the default of
    /// each setting it does not
    pub config: Config,
}

impl ConfigLayer {
    /// Read the config file at `path`. The file is checked against the
    /// schema alone, so the error names the file and the place in it.
    /// A missing file sets nothing.
    pub fn read(path: &Path, user: bool) -> io::Result<Self> {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(reading(path, &e)),
        };
        let config: Config = toml::from_str(&text).map_err(|e| reading(path, &e))?;
        let table: toml::Table = toml::from_str(&text).map_err(|e| reading(path, &e))?;
        Ok(Self {
            path: path.to_path_buf(),
            user,
            table,
            config,
        })
    }

    /// The directory that holds the file: the gage home for the user
    /// config, and `<project>/.gage` for a project config.
    pub fn gage_dir(&self) -> &Path {
        self.path
            .parent()
            .expect("a config file should be in a directory")
    }

    /// The directory a relative path in a project config is under,
    /// which is the one that holds `.gage`. The user config has none.
    pub fn project_dir(&self) -> Option<&Path> {
        if self.user {
            None
        } else {
            self.gage_dir().parent()
        }
    }

    /// Whether the file itself sets the setting with the dotted name
    /// `name`.
    pub fn sets(&self, name: &str) -> bool {
        let mut keys = name.split('.');
        let first = keys.next().expect("split should yield >= one substr");
        let mut at = self.table.get(first);
        for key in keys {
            at = at.and_then(|value| value.get(key));
        }
        at.is_some()
    }
}

fn reading(path: &Path, error: &dyn fmt::Display) -> io::Error {
    io::Error::other(format!(
        "reading {}: {error}",
        crate::path::shorten_home(path)
    ))
}

/// The config files that apply in `start`, outermost first: the user
/// config, then each project config found walking up from `start`,
/// from the outermost in. The user config is present whether or not
/// its file exists.
pub fn config_layers(start: &Path) -> io::Result<Vec<ConfigLayer>> {
    let mut layers = vec![ConfigLayer::read(&user_config_path(), true)?];
    layers.extend(project_layers(start)?);
    Ok(layers)
}

/// The project configs that apply in `start`, outermost first.
pub fn project_layers(start: &Path) -> io::Result<Vec<ConfigLayer>> {
    project_config_paths(start)
        .into_iter()
        .rev()
        .map(|path| ConfigLayer::read(&path, false))
        .collect()
}

/// Apply the settings of `over` to `base`. A table is merged key by
/// key, so a named entry of `over` joins those of `base` and replaces
/// the entry of the same name. Any other value replaces the value of
/// `base` whole, a list included: a list that combined could only
/// grow, and a nearer file could then never shorten it. `path` is the
/// dotted name of the table being merged, one key per element.
fn merge_tables(base: &mut toml::Table, over: &toml::Table, path: &mut Vec<String>) {
    for (key, value) in over {
        path.push(key.clone());
        match (base.get_mut(key), value) {
            (Some(toml::Value::Table(base)), toml::Value::Table(over)) if !is_param_value(path) => {
                merge_tables(base, over, path);
            }
            _ => {
                base.insert(key.clone(), value.clone());
            }
        }
        path.pop();
    }
}

/// Whether `path` names one param of a scanner or of a filter:
/// `scanners.<name>.params.<param>`. A param is one value to the
/// scanner that declares it, so a param that is a table is replaced
/// whole.
fn is_param_value(path: &[String]) -> bool {
    matches!(path, [section, _, params, _]
        if (section == "scanners" || section == "filters") && params == "params")
}

/// The store a config file names
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigStore {
    /// The config file that names the store
    pub config: PathBuf,
    /// The store, under the directory that holds `config`
    pub path: PathBuf,
}

/// The store that the nearest config file to `start` names, among the
/// files that apply there. A config that does not load is an error,
/// and so is a `store.path` that names a place outside the `.gage`
/// directory of its file: a project config arrives with a cloned
/// repository, and it must not point a command at a store elsewhere
/// on the machine.
pub fn config_store(start: &Path) -> io::Result<Option<ConfigStore>> {
    store_of(&config_layers(start)?)
}

/// The store that the last of `layers` to set `store.path` names.
fn store_of(layers: &[ConfigLayer]) -> io::Result<Option<ConfigStore>> {
    for layer in layers.iter().rev() {
        let Some(written) = &layer.config.store.path else {
            continue;
        };
        let path = store_path_under(layer.gage_dir(), written)
            .map_err(|e| io::Error::other(format!("{}: {e}", layer.path.display())))?;
        return Ok(Some(ConfigStore {
            config: layer.path.clone(),
            path,
        }));
    }
    Ok(None)
}

/// `written` placed under `gage_dir`, when it names a place under the
/// `.gage` directory of its config file. The leading `.gage` stands
/// for `gage_dir`, wherever `GAGE_HOME` puts the user's. The check is
/// on the path as written, so `..` is refused wherever it appears.
fn store_path_under(gage_dir: &Path, written: &Path) -> Result<PathBuf, String> {
    let parts: Vec<Component<'_>> = written
        .components()
        .filter(|part| *part != Component::CurDir)
        .collect();
    let under_gage_dir = parts.len() > 1
        && parts.first() == Some(&Component::Normal(OsStr::new(".gage")))
        && parts
            .iter()
            .all(|part| matches!(part, Component::Normal(_)));
    if !under_gage_dir {
        return Err(format!(
            "store.path: {} is not a path under the .gage directory of its config file, such \
             as .gage/store.git",
            written.display()
        ));
    }
    Ok(gage_dir.join(parts.iter().skip(1).collect::<PathBuf>()))
}

/// The `backup.native` list that applies to the store `layers` name:
/// the list of the nearest file that sets one, among the file that
/// names the store and the files nearer than it. The user config
/// names the store under the Gage home, so every file counts when no
/// file sets `store.path`. A file further out than the one that names
/// the store lists the sources of another store, and reading them
/// would add that store's sessions to this one.
pub fn backup_native(layers: &[ConfigLayer]) -> &[String] {
    let names_store = layers
        .iter()
        .rposition(|layer| layer.config.store.path.is_some())
        .unwrap_or(0);
    layers
        .iter()
        .skip(names_store)
        .rev()
        .find(|layer| layer.sets("backup.native"))
        .map_or(&[], |layer| layer.config.backup.native.as_slice())
}

/// Set `name` to `source` in the `[native]` table of the config file
/// at `path`, which is a user config or a project config. The rest of
/// the file's text stays as written, and a comment on the line of an
/// entry whose source is replaced stays on it. A file with no
/// `[native]` table gains one at its end. A missing file is created
/// with that table alone.
pub fn set_native_source(path: &Path, name: &str, source: &str) -> io::Result<()> {
    edit_document(path, |doc| {
        let table = doc
            .entry("native")
            .or_insert_with(toml_edit::table)
            .as_table_like_mut()
            .ok_or_else(|| not_a_table(path))?;
        match table.get_mut(name).and_then(Item::as_value_mut) {
            Some(slot) => replace_value(slot, source),
            None => {
                table.insert(name, toml_edit::value(source));
            }
        }
        Ok(true)
    })
    .map(|_changed| ())
}

/// Remove `name` from the `[native]` table of the config file at
/// `path`, with the comment lines above it. The rest of the file's
/// text stays as written. Returns whether the file held the name.
pub fn remove_native_source(path: &Path, name: &str) -> io::Result<bool> {
    edit_document(path, |doc| {
        let Some(native) = doc.get_mut("native") else {
            return Ok(false);
        };
        let table = native
            .as_table_like_mut()
            .ok_or_else(|| not_a_table(path))?;
        Ok(table.remove(name).is_some())
    })
}

/// Give the entry `name` in the `[native]` table of the config file
/// at `path` the name `new_name`. The entry keeps its source and its
/// comments and becomes the last entry of the table. The rest of the
/// file's text stays as written. Returns whether the file held the
/// name.
pub fn rename_native_source(path: &Path, name: &str, new_name: &str) -> io::Result<bool> {
    edit_document(path, |doc| {
        let Some(native) = doc.get_mut("native") else {
            return Ok(false);
        };
        let table = native
            .as_table_like_mut()
            .ok_or_else(|| not_a_table(path))?;
        let Some(decor) = table.key(name).map(|key| key.leaf_decor().clone()) else {
            return Ok(false);
        };
        let item = table.remove(name).expect("a key should have an item");
        table.insert(new_name, item);
        let mut key = table
            .key_mut(new_name)
            .expect("an inserted item should have a key");
        *key.leaf_decor_mut() = decor;
        Ok(true)
    })
}

/// Replace each `name` in the `backup.native` list of the config file
/// at `path` with `new_name`. The rest of the file's text stays as
/// written. Returns whether the list held the name.
pub fn rename_backup_native(path: &Path, name: &str, new_name: &str) -> io::Result<bool> {
    edit_document(path, |doc| {
        let Some(list) = doc
            .get_mut("backup")
            .and_then(|backup| backup.get_mut("native"))
            .and_then(Item::as_array_mut)
        else {
            return Ok(false);
        };
        let mut changed = false;
        for slot in list.iter_mut().filter(|slot| slot.as_str() == Some(name)) {
            replace_value(slot, new_name);
            changed = true;
        }
        Ok(changed)
    })
}

/// Apply `edit` to the TOML document at `path` and write the document
/// back when `edit` returns true. A missing file is read as an empty
/// document. Returns what `edit` returned.
fn edit_document(
    path: &Path,
    edit: impl FnOnce(&mut DocumentMut) -> io::Result<bool>,
) -> io::Result<bool> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e),
    };
    let mut doc: DocumentMut = text.parse().map_err(io::Error::other)?;
    if !edit(&mut doc)? {
        return Ok(false);
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, doc.to_string())?;
    Ok(true)
}

/// Put the string `value` in `slot`. A comment on the line is the old
/// value's decoration and moves to the new one.
fn replace_value(slot: &mut toml_edit::Value, value: &str) {
    let decor = slot.decor().clone();
    *slot = toml_edit::Value::from(value);
    *slot.decor_mut() = decor;
}

fn not_a_table(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("{}: native is not a table", path.display()),
    )
}

/// Each `<dir>/.gage` directory that exists walking up from `start`,
/// innermost first. The walk stops at `$HOME`, so it never reaches
/// the user's gage home there.
pub fn project_gage_dirs(start: &Path) -> Vec<PathBuf> {
    let home = env::var_os("HOME").map(PathBuf::from);
    let mut out = Vec::new();
    let mut cur = Some(start);
    while let Some(dir) = cur {
        if home.as_deref() == Some(dir) {
            break;
        }
        let candidate = dir.join(".gage");
        if candidate.is_dir() {
            out.push(candidate);
        }
        cur = dir.parent();
    }
    out
}

/// Each project config file, `<dir>/.gage/config.toml`, that exists
/// walking up from `start`, innermost first. The gage home is the
/// user's and is never a project, wherever `GAGE_HOME` puts it.
pub fn project_config_paths(start: &Path) -> Vec<PathBuf> {
    let user = gage_home();
    project_gage_dirs(start)
        .into_iter()
        .filter(|dir| *dir != user)
        .map(|dir| dir.join("config.toml"))
        .filter(|path| path.is_file())
        .collect()
}

/// The driver a build treats as default when the config names none
pub const DEFAULT_DRIVER: &str = "claude";

/// Session driver settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DriversConfig {
    /// The driver an agent model with no scheme goes to, by name,
    /// and the driver whose default location the empty source is
    /// when the config sets no default native source
    #[serde(default = "default_driver")]
    pub default: String,

    /// Per-driver settings, one `[drivers.<name>]` table each. The
    /// name is the driver's; `default` is the setting above, so no
    /// driver has that name.
    #[serde(default, flatten)]
    pub entries: BTreeMap<String, DriverEntry>,
}

/// Settings for one driver.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DriverEntry {
    /// Whether the driver is in use, set as
    /// `drivers.<name>.enabled`. A driver that is not reads no native
    /// source and runs no agent, and `gage init` does not set Gage up
    /// in its harness. The sessions it stored are still read.
    #[serde(default = "enabled", skip_serializing_if = "is_true")]
    pub enabled: bool,

    /// The model each size name resolves to on this driver, set under
    /// `[drivers.<name>.models]`. A size set here replaces the
    /// driver's default model for it.
    #[serde(default, skip_serializing_if = "ModelsConfig::is_empty")]
    pub models: ModelsConfig,
}

impl Default for DriverEntry {
    fn default() -> Self {
        Self {
            enabled: true,
            models: ModelsConfig::default(),
        }
    }
}

fn enabled() -> bool {
    true
}

fn is_true(value: &bool) -> bool {
    *value
}

/// A model for each size name a driver resolves.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelsConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub small: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub medium: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub large: Option<String>,
}

impl ModelsConfig {
    pub fn is_empty(&self) -> bool {
        self.small.is_none() && self.medium.is_none() && self.large.is_none()
    }
}

fn default_driver() -> String {
    DEFAULT_DRIVER.to_string()
}

impl DriversConfig {
    /// The names of the drivers set as not enabled
    pub fn disabled(&self) -> BTreeSet<String> {
        self.entries
            .iter()
            .filter(|(_, entry)| !entry.enabled)
            .map(|(name, _)| name.clone())
            .collect()
    }
}

impl Default for DriversConfig {
    fn default() -> Self {
        Self {
            default: default_driver(),
            entries: BTreeMap::new(),
        }
    }
}

/// The site: this Gage home, as the place an object is created. A
/// site is one account's Gage on one machine, whichever store a
/// command writes.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct SiteConfig {
    /// The name every object created under this config records as
    /// its site. `gage init` sets it to `user@hostname` when the
    /// config names none. No object is created while it is unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

impl SiteConfig {
    fn is_unnamed(&self) -> bool {
        self.name.is_none()
    }
}

/// `gage backup` settings.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct BackupConfig {
    /// Sources whose sessions are added to the store before each
    /// backup. `gage backup --native` replaces the list for one run;
    /// `--stored` skips it. [`backup_native`] gives the list that
    /// applies to the store in use.
    #[serde(default)]
    pub native: Vec<String>,
}

/// Session storage settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StorageConfig {
    /// The largest total content a single session may write to the
    /// store. `gage session add` refuses a session whose stored files
    /// exceed this; `--max-size` overrides it for one run.
    #[serde(default = "default_max_session_size")]
    pub max_session_size: ByteSize,
}

fn default_max_session_size() -> ByteSize {
    ByteSize(256 * MB)
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            max_session_size: default_max_session_size(),
        }
    }
}

/// Issue settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IssuesConfig {
    /// Similarity score at or above which two issues are reported as
    /// related (see `related_issue` and `gage issue show`).
    #[serde(default = "default_related_threshold")]
    pub related_threshold: f64,
}

fn default_related_threshold() -> f64 {
    0.2
}

impl Default for IssuesConfig {
    fn default() -> Self {
        Self {
            related_threshold: default_related_threshold(),
        }
    }
}

/// The Git repository `gage scanner` reads when the config names none.
pub const DEFAULT_SCANNER_SOURCE: &str = "https://github.com/gageml/gage-scanners.git";

fn default_scanner_source() -> String {
    DEFAULT_SCANNER_SOURCE.to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScannerConfig {
    /// When non-empty, only these scanners are enabled. Otherwise all
    /// scanners not in `disable` are enabled.
    #[serde(default)]
    pub enable: Vec<String>,

    /// Scanners that are explicitly disabled. Takes precedence over
    /// `enable`.
    #[serde(default)]
    pub disable: Vec<String>,

    /// The Git repository scanners are installed from: a URL or the
    /// path of a local repository.
    #[serde(default = "default_scanner_source")]
    pub source: String,

    /// Per-scanner settings, one `[scanners.<name>]` table each.
    #[serde(default, flatten)]
    pub entries: BTreeMap<String, ScannerEntry>,
}

/// Settings for one scanner.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct ScannerEntry {
    /// Values for the scanner's declared params, set under
    /// `[scanners.<name>.params]`. A value here replaces the default
    /// the scanner declares; a `--scanner` override replaces both.
    #[serde(default, skip_serializing_if = "json::Map::is_empty")]
    pub params: json::Map<String, json::Value>,
}

impl Default for ScannerConfig {
    fn default() -> Self {
        ScannerConfig {
            enable: Vec::new(),
            disable: Vec::new(),
            source: default_scanner_source(),
            entries: BTreeMap::new(),
        }
    }
}

impl ScannerConfig {
    /// The params the config sets for the scanner with the full name
    /// `name`: those of the table under the full name, and otherwise
    /// those of the table under the name without its namespace.
    pub fn params(&self, name: &str) -> Option<&json::Map<String, json::Value>> {
        self.entries
            .get(name)
            .or_else(|| self.entries.get(scanner_short_name(name)))
            .map(|e| &e.params)
    }
}

/// The part of a scanner's full name after its namespace.
fn scanner_short_name(name: &str) -> &str {
    name.rsplit_once('/').map_or(name, |(_, short)| short)
}

/// Whether a config pattern names the scanner with the full name
/// `name`. A pattern with a `/` is matched against the full name, and
/// a pattern without one against the name without its namespace, so
/// it names that scanner in any namespace.
fn scanner_pattern_matches(pattern: &str, name: &str) -> bool {
    if pattern.contains('/') {
        glob_match(pattern, name)
    } else {
        glob_match(pattern, scanner_short_name(name))
    }
}

/// Publish filter settings.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct FilterConfig {
    /// Per-filter settings, one `[filters.<name>]` table each.
    #[serde(default, flatten)]
    pub entries: BTreeMap<String, FilterEntry>,
}

/// Settings for one publish filter.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct FilterEntry {
    /// Values for the filter's declared params, set under
    /// `[filters.<name>.params]`. A value here replaces the default
    /// the filter declares; a `--filter` override replaces both.
    #[serde(default, skip_serializing_if = "json::Map::is_empty")]
    pub params: json::Map<String, json::Value>,
}

impl FilterConfig {
    /// The params the config sets for the named filter.
    pub fn params(&self, name: &str) -> Option<&json::Map<String, json::Value>> {
        self.entries.get(name).map(|e| &e.params)
    }
}

impl Config {
    /// Load the settings in effect in the current directory.
    pub fn load() -> io::Result<Self> {
        Self::load_in(&env::current_dir()?)
    }

    /// Load the settings in effect in `start`: the user config, with
    /// each project config found walking up from `start` applied over
    /// it, from the outermost in. A file that does not load is the
    /// error, and names itself.
    pub fn load_in(start: &Path) -> io::Result<Self> {
        Self::from_layers(&config_layers(start)?)
    }

    /// The settings in effect given `layers`, outermost first. Each
    /// layer is applied over those before it: a single value and a
    /// list replace the earlier one, and named entries join the
    /// earlier ones.
    pub fn from_layers(layers: &[ConfigLayer]) -> io::Result<Self> {
        let mut merged = toml::Table::new();
        for layer in layers {
            merge_tables(&mut merged, &layer.table, &mut Vec::new());
        }
        merged.try_into().map_err(io::Error::other)
    }

    pub fn load_from(path: &Path) -> io::Result<Self> {
        match fs::read_to_string(path) {
            Ok(s) => toml::from_str(&s).map_err(io::Error::other),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Config::default()),
            Err(e) => Err(e),
        }
    }

    pub fn save_to(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let s = toml::to_string_pretty(self).map_err(io::Error::other)?;
        fs::write(path, s)
    }

    /// Name `driver` as the default driver in the config file at
    /// `path`, when the file names none. A missing file is created
    /// with every setting at its default. A file that sets other
    /// things gains a `[drivers]` table at its end, so its comments
    /// and layout stay as written. A file that already opens a
    /// `[drivers]` table without a default cannot take a second one
    /// and is an error. Returns whether the file changed.
    pub fn name_default_driver(path: &Path, driver: &str) -> io::Result<bool> {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let mut config = Config::default();
                config.drivers.default = driver.to_string();
                config.save_to(path)?;
                return Ok(true);
            }
            Err(e) => return Err(e),
        };
        let table: toml::Table = toml::from_str(&text).map_err(io::Error::other)?;
        if let Some(toml::Value::Table(drivers)) = table.get("drivers")
            && drivers.contains_key("default")
        {
            return Ok(false);
        }
        let separator = if text.is_empty() || text.ends_with("\n\n") {
            ""
        } else if text.ends_with('\n') {
            "\n"
        } else {
            "\n\n"
        };
        let table = toml::to_string(&toml::Table::from_iter([(
            "drivers".to_string(),
            toml::Value::Table(toml::Table::from_iter([(
                "default".to_string(),
                toml::Value::String(driver.to_string()),
            )])),
        )]))
        .map_err(io::Error::other)?;
        let text = format!("{text}{separator}{table}");
        // A file with only `[drivers.<name>]` tables takes the
        // `[drivers]` table after them; one that opens `[drivers]`
        // itself does not parse with a second.
        if toml::from_str::<toml::Table>(&text).is_err() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "{} has a drivers table with no default; add default = {driver:?} to it",
                    path.display()
                ),
            ));
        }
        fs::write(path, text)?;
        Ok(true)
    }

    /// Name the site `name` in the config file at `path`, when the
    /// file names none. The rest of the file's text stays as written,
    /// and a file with no `[site]` table gains one at its end. A
    /// missing file is created with that table alone. Returns whether
    /// the file changed.
    pub fn name_site(path: &Path, name: &str) -> io::Result<bool> {
        edit_document(path, |doc| {
            let table = doc
                .entry("site")
                .or_insert_with(toml_edit::table)
                .as_table_like_mut()
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("{}: site is not a table", path.display()),
                    )
                })?;
            if table.contains_key("name") {
                return Ok(false);
            }
            table.insert("name", toml_edit::value(name));
            Ok(true)
        })
    }

    /// The default driver the config file at `path` names itself. A
    /// missing file, and a file that leaves the setting to its
    /// default, name none.
    pub fn named_default_driver(path: &Path) -> io::Result<Option<String>> {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let table: toml::Table = toml::from_str(&text).map_err(io::Error::other)?;
        let named = table
            .get("drivers")
            .and_then(|drivers| drivers.get("default"))
            .and_then(toml::Value::as_str);
        Ok(named.map(String::from))
    }

    /// Make `driver` the default driver in the config file at `path`,
    /// whether or not the file names one. A file that names another
    /// has that one value replaced, and the rest of its text stays as
    /// written. Returns whether the file changed.
    pub fn set_default_driver(path: &Path, driver: &str) -> io::Result<bool> {
        match Self::named_default_driver(path)? {
            None => Self::name_default_driver(path, driver),
            Some(named) if named == driver => Ok(false),
            Some(_) => {
                let text = fs::read_to_string(path)?;
                let mut doc: DocumentMut = text.parse().map_err(io::Error::other)?;
                let slot = doc
                    .get_mut("drivers")
                    .and_then(|drivers| drivers.get_mut("default"))
                    .and_then(Item::as_value_mut)
                    .expect("a named default should be a value");
                replace_value(slot, driver);
                fs::write(path, doc.to_string())?;
                Ok(true)
            }
        }
    }

    /// True if the scanner with the full name `name` is enabled per
    /// this config. Entries in `enable` / `disable` may contain `*`
    /// wildcards that match any run of characters. An entry without a
    /// `/` names a scanner in any namespace.
    pub fn is_scanner_enabled(&self, name: &str) -> bool {
        if self.is_scanner_disabled(name) {
            return false;
        }
        if self.scanners.enable.is_empty() {
            return true;
        }
        self.scanners
            .enable
            .iter()
            .any(|p| scanner_pattern_matches(p, name))
    }

    /// True if the named scanner is explicitly disabled. Unlike
    /// `is_scanner_enabled`, absence from a non-empty `enable` list
    /// does not count — this consults the `disable` list only.
    pub fn is_scanner_disabled(&self, name: &str) -> bool {
        self.scanners
            .disable
            .iter()
            .any(|p| scanner_pattern_matches(p, name))
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use std::io;
    use std::path::Path;

    use super::{
        Config, ConfigLayer, ConfigStore, DEFAULT_NATIVE, backup_native, project_config_paths,
        project_layers, remove_native_source, rename_backup_native, rename_native_source,
        set_native_source, store_of,
    };
    use serde_json as json;

    /// The store the project configs that apply in `start` name
    fn project_store(start: &Path) -> io::Result<Option<ConfigStore>> {
        store_of(&project_layers(start)?)
    }

    /// The config in effect given the text of each file, outermost
    /// first. The first is the user config.
    fn layered(dir: &Path, texts: &[&str]) -> Config {
        Config::from_layers(&layers(dir, texts)).unwrap()
    }

    /// The config files with the given texts, outermost first. The
    /// first is the user config.
    fn layers(dir: &Path, texts: &[&str]) -> Vec<ConfigLayer> {
        texts
            .iter()
            .enumerate()
            .map(|(depth, text)| {
                let path = dir.join(format!("{depth}/.gage/config.toml"));
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(&path, text).unwrap();
                ConfigLayer::read(&path, depth == 0).unwrap()
            })
            .collect()
    }

    #[test]
    fn backup_native_is_read_from_the_file_that_names_the_store_and_nearer_files() {
        let dir = tempfile::tempdir().unwrap();
        let user = "[backup]\nnative = [\"claude\"]\n";
        let store = "[store]\npath = \".gage/store.git\"\n";
        let listed = |texts: &[&str]| backup_native(&layers(dir.path(), texts)).to_vec();

        // No file names a store, so the store is the user's
        assert_eq!(listed(&[user]), ["claude"]);
        assert_eq!(listed(&[user, ""]), ["claude"]);
        assert_eq!(listed(&[user, "[backup]\nnative = [\"pi\"]\n"]), ["pi"]);

        // A project names the store, so the user's list is not read
        assert!(listed(&[user, store]).is_empty());
        let store_with_list = format!("{store}\n[backup]\nnative = [\"pi\"]\n");
        assert_eq!(listed(&[user, &store_with_list]), ["pi"]);
        // A file nearer than the one that names the store counts, and
        // one further out does not
        assert_eq!(
            listed(&[user, store, "[backup]\nnative = [\"codex\"]\n"]),
            ["codex"]
        );
        assert!(listed(&[user, "[backup]\nnative = [\"pi\"]\n", store]).is_empty());

        // The user config names its own store
        let user_store = format!("{user}\n{store}");
        assert_eq!(listed(&[&user_store, ""]), ["claude"]);
    }

    #[test]
    fn default_driver_is_claude_until_the_config_names_one() {
        assert_eq!(Config::default().drivers.default, "claude");
        let config: Config = toml::from_str("[drivers]\ndefault = \"codex\"\n").unwrap();
        assert_eq!(config.drivers.default, "codex");
    }

    #[test]
    fn native_names_are_read_from_their_table_and_left_out_when_none_are_set() {
        assert!(Config::default().native.is_empty());
        let unset = toml::to_string_pretty(&Config::default()).unwrap();
        assert!(!unset.contains("[native]"), "{unset}");
        let config: Config = toml::from_str("[native]\nwork = \"pi:~/x\"\n").unwrap();
        assert_eq!(config.native["work"], "pi:~/x");
        let set = toml::to_string_pretty(&config).unwrap();
        assert!(set.contains("[native]\nwork = \"pi:~/x\"\n"), "{set}");
    }

    #[test]
    fn every_config_file_is_read_with_the_one_schema() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        for user in [true, false] {
            fs::write(
                &path,
                "[native]\ndefault = \"pi:sessions\"\n\n[backup]\nnative = [\"claude\"]\n\n\
                 [store]\npath = \".gage/store.git\"\n",
            )
            .unwrap();
            let layer = ConfigLayer::read(&path, user).unwrap();
            assert_eq!(layer.config.native[DEFAULT_NATIVE], "pi:sessions");
            assert_eq!(layer.config.backup.native, ["claude"]);
            assert_eq!(
                layer.config.store.path,
                Some(PathBuf::from(".gage/store.git"))
            );
            assert!(layer.sets("backup.native") && layer.sets("store.path"));
            assert!(!layer.sets("drivers.default") && !layer.sets("backup.other"));

            fs::write(&path, "[store]\nurl = \"x\"\n").unwrap();
            let err = ConfigLayer::read(&path, user).unwrap_err().to_string();
            assert!(
                err.starts_with(&format!("reading {}: ", path.display())),
                "{err}"
            );
            assert!(err.contains("unknown field `url`"), "{err}");
        }

        let missing = ConfigLayer::read(&dir.path().join("none.toml"), true).unwrap();
        assert!(missing.table.is_empty());
    }

    #[test]
    fn a_nearer_config_replaces_a_value_and_a_list_and_joins_named_entries() {
        let dir = tempfile::tempdir().unwrap();
        let user = r#"
[site]
name = "ada@engine"

[drivers]
default = "claude"

[drivers.claude.models]
small = "user-small"
large = "user-large"

[backup]
native = ["claude", "pi"]

[scanners]
enable = ["a", "b"]
disable = ["noisy"]

[scanners.general.params]
depth = 1
shape = { kind = "wide", rows = 3 }

[native]
work = "pi:~/work"
old = "codex"
"#;
        let outer = r#"
[backup]
native = ["claude"]

[scanners]
disable = []

[scanners.general.params]
shape = { kind = "tall" }

[drivers.claude.models]
small = "project-small"

[native]
work = "pi:sessions"
"#;
        let inner = "[site]\nname = \"lab\"\n\n[storage]\nmax_session_size = \"1MB\"\n";

        let config = layered(dir.path(), &[user, outer, inner]);
        assert_eq!(config.site.name.as_deref(), Some("lab"));
        assert_eq!(config.storage.max_session_size.bytes(), 1024 * 1024);
        assert_eq!(config.drivers.default, "claude");
        assert_eq!(config.backup.native, ["claude"]);
        assert_eq!(config.scanners.enable, ["a", "b"]);
        assert!(config.scanners.disable.is_empty());
        assert_eq!(config.issues.related_threshold, 0.2);

        let models = &config.drivers.entries["claude"].models;
        assert_eq!(models.small.as_deref(), Some("project-small"));
        assert_eq!(models.large.as_deref(), Some("user-large"));
        assert_eq!(config.native["work"], "pi:sessions");
        assert_eq!(config.native["old"], "codex");

        // A param the nearer file leaves alone stays, and a param that
        // is a table is replaced whole
        let params = config.scanners.params("general").unwrap();
        assert_eq!(params["depth"], json::json!(1));
        assert_eq!(params["shape"], json::json!({ "kind": "tall" }));

        let alone = layered(dir.path(), &[user]);
        assert_eq!(alone.backup.native, ["claude", "pi"]);
        assert_eq!(alone.scanners.disable, ["noisy"]);
    }

    #[test]
    fn setting_a_native_source_adds_a_table_or_an_entry_and_keeps_the_text() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub/config.toml");
        set_native_source(&path, "work", "pi:~/w").unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "[native]\nwork = \"pi:~/w\"\n"
        );

        let written = "# kept\n[backup]\nnative = [\"work\"]\n";
        fs::write(&path, written).unwrap();
        set_native_source(&path, "work", "pi:~/w").unwrap();
        set_native_source(&path, "home", "claude").unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            format!("{written}\n[native]\nwork = \"pi:~/w\"\nhome = \"claude\"\n")
        );
        let config = Config::load_from(&path).unwrap();
        assert_eq!(config.native["home"], "claude");
        assert_eq!(config.backup.native, ["work"]);
    }

    #[test]
    fn setting_a_native_source_that_is_set_replaces_its_value_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let written = "[native]\n# mine\nwork = \"pi:~/w\" # here\nold = \"codex\"\n";
        fs::write(&path, written).unwrap();
        set_native_source(&path, "work", "claude:/x").unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            written.replace("pi:~/w", "claude:/x")
        );
    }

    #[test]
    fn removing_a_native_source_takes_its_line_and_says_whether_it_was_set() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        assert!(!remove_native_source(&path, "work").unwrap());
        assert!(!path.exists());

        let written =
            "[native]\nwork = \"pi:~/w\"\nold = \"codex\" # kept\n\n[backup]\nnative = []\n";
        fs::write(&path, written).unwrap();
        assert!(!remove_native_source(&path, "none").unwrap());
        assert_eq!(fs::read_to_string(&path).unwrap(), written);
        assert!(remove_native_source(&path, "work").unwrap());
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            written.replace("work = \"pi:~/w\"\n", "")
        );
    }

    #[test]
    fn renaming_a_native_source_keeps_its_source_and_comments() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let written = "[native]\n# mine\nwork = \"pi:~/w\" # here\nold = \"codex\"\n";
        fs::write(&path, written).unwrap();
        assert!(!rename_native_source(&path, "none", "job").unwrap());
        assert!(rename_native_source(&path, "work", "job").unwrap());
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "[native]\nold = \"codex\"\n# mine\njob = \"pi:~/w\" # here\n"
        );
    }

    #[test]
    fn renaming_a_backup_native_source_replaces_each_entry_of_that_name() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let written = "[backup]\nnative = [\"work\", \"pi:\", \"work\"] # all\n";
        fs::write(&path, written).unwrap();
        assert!(!rename_backup_native(&path, "none", "job").unwrap());
        assert!(rename_backup_native(&path, "work", "job").unwrap());
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            written.replace("work", "job")
        );
    }

    #[test]
    fn project_config_paths_are_found_walking_up_innermost_first() {
        let root = tempfile::tempdir().unwrap();
        let outer = root.path().join("outer");
        let inner = outer.join("mid/inner");
        fs::create_dir_all(inner.join(".gage")).unwrap();
        fs::create_dir_all(outer.join("mid/.gage")).unwrap();
        fs::create_dir_all(outer.join(".gage")).unwrap();
        fs::write(inner.join(".gage/config.toml"), "").unwrap();
        fs::write(outer.join(".gage/config.toml"), "").unwrap();
        let found: Vec<PathBuf> = project_config_paths(&inner)
            .into_iter()
            .filter(|path| path.starts_with(root.path()))
            .collect();
        assert_eq!(
            found,
            [
                inner.join(".gage/config.toml"),
                outer.join(".gage/config.toml"),
            ]
        );
    }

    #[test]
    fn a_project_store_is_the_one_the_nearest_project_names() {
        let root = tempfile::tempdir().unwrap();
        let outer = root.path().join("outer");
        let inner = outer.join("mid/inner");
        fs::create_dir_all(inner.join(".gage")).unwrap();
        fs::create_dir_all(outer.join(".gage")).unwrap();
        let outer_config = outer.join(".gage/config.toml");
        let inner_config = inner.join(".gage/config.toml");

        assert_eq!(project_store(&inner).unwrap(), None);

        fs::write(
            &outer_config,
            "[store]\npath = \"./.gage/trial/store.git\"\n",
        )
        .unwrap();
        fs::write(&inner_config, "[native]\ndefault = \"pi:sessions\"\n").unwrap();
        let store = project_store(&inner).unwrap().unwrap();
        assert_eq!(store.config, outer_config);
        assert_eq!(store.path, outer.join(".gage/trial/store.git"));

        fs::write(&inner_config, "[store]\npath = \".gage/store.git\"\n").unwrap();
        let store = project_store(&inner).unwrap().unwrap();
        assert_eq!(store.config, inner_config);
        assert_eq!(store.path, inner.join(".gage/store.git"));
        assert_eq!(
            project_store(&outer.join("mid")).unwrap().unwrap().path,
            outer.join(".gage/trial/store.git")
        );

        // Every config that applies is read, so one that does not
        // load is an error wherever the store is named
        fs::write(&outer_config, "not toml").unwrap();
        for start in [&inner, &outer] {
            let err = project_store(start).unwrap_err().to_string();
            assert!(
                err.starts_with(&format!("reading {}: ", outer_config.display())),
                "{err}"
            );
        }
    }

    #[test]
    fn the_user_config_names_a_store_under_the_gage_home() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("config.toml");
        fs::write(&path, "[store]\npath = \".gage/trial/store.git\"\n").unwrap();
        let user = ConfigLayer::read(&path, true).unwrap();
        let store = store_of(std::slice::from_ref(&user)).unwrap().unwrap();
        assert_eq!(store.config, path);
        assert_eq!(store.path, home.path().join("trial/store.git"));
        assert_eq!(user.project_dir(), None);
    }

    #[test]
    fn a_project_store_outside_the_project_gage_directory_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("project");
        fs::create_dir_all(project.join(".gage")).unwrap();
        let config = project.join(".gage/config.toml");
        for path in [
            "store.git",
            ".gage",
            ".gage/../store.git",
            ".gage/a/../../store.git",
            "../.gage/store.git",
            "/tmp/store.git",
            "~/.gage/store.git",
            "",
        ] {
            fs::write(&config, format!("[store]\npath = {path:?}\n")).unwrap();
            let err = project_store(&project).unwrap_err().to_string();
            assert!(
                err.contains("store.path") && err.contains(".gage/config.toml"),
                "{path}: {err}"
            );
        }
    }

    #[test]
    fn naming_the_default_driver_creates_a_missing_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        assert!(Config::name_default_driver(&path, "codex").unwrap());
        let config = Config::load_from(&path).unwrap();
        assert_eq!(config.drivers.default, "codex");
    }

    #[test]
    fn naming_the_default_driver_appends_to_a_config_and_keeps_its_text() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let written = "# kept\n[backup]\nnative = [\"claude:\"]";
        std::fs::write(&path, written).unwrap();
        assert!(Config::name_default_driver(&path, "claude").unwrap());
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            text,
            format!("{written}\n\n[drivers]\ndefault = \"claude\"\n")
        );
        assert_eq!(Config::load_from(&path).unwrap().backup.native, ["claude:"]);
    }

    #[test]
    fn naming_the_default_driver_leaves_a_named_default_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let written = "[drivers]\ndefault = \"codex\"\n";
        std::fs::write(&path, written).unwrap();
        assert!(!Config::name_default_driver(&path, "claude").unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), written);
    }

    #[test]
    fn naming_the_site_adds_the_table_and_keeps_the_text() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let written = "# kept\n[backup]\nnative = [\"claude:\"]\n";
        std::fs::write(&path, written).unwrap();
        assert!(Config::name_site(&path, "ada@engine").unwrap());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            format!("{written}\n[site]\nname = \"ada@engine\"\n")
        );
        let config = Config::load_from(&path).unwrap();
        assert_eq!(config.site.name.as_deref(), Some("ada@engine"));
        assert_eq!(config.backup.native, ["claude:"]);
    }

    #[test]
    fn naming_the_site_leaves_a_named_site_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let written = "[site]\nname = \"mine\"\n";
        std::fs::write(&path, written).unwrap();
        assert!(!Config::name_site(&path, "ada@engine").unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), written);
    }

    #[test]
    fn naming_the_site_creates_a_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        assert!(Config::name_site(&path, "ada@engine").unwrap());
        let config = Config::load_from(&path).unwrap();
        assert_eq!(config.site.name.as_deref(), Some("ada@engine"));
    }

    #[test]
    fn a_config_with_no_site_name_saves_no_site_table() {
        let text = toml::to_string_pretty(&Config::default()).unwrap();
        assert!(!text.contains("site"), "{text}");
    }

    #[test]
    fn the_named_default_driver_is_what_the_file_says_and_not_the_default() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        assert_eq!(Config::named_default_driver(&path).unwrap(), None);
        std::fs::write(&path, "[drivers.codex.models]\nsmall = \"x\"\n").unwrap();
        assert_eq!(Config::named_default_driver(&path).unwrap(), None);
        std::fs::write(&path, "[drivers]\ndefault = \"codex\"\n").unwrap();
        assert_eq!(
            Config::named_default_driver(&path).unwrap().as_deref(),
            Some("codex")
        );
    }

    #[test]
    fn setting_the_default_driver_replaces_a_named_one_and_keeps_the_text() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let written = "# kept\n[drivers]\ndefault = \"claude\" # mine\n\n[backup]\nnative = []\n";
        std::fs::write(&path, written).unwrap();
        assert!(Config::set_default_driver(&path, "codex").unwrap());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            written.replace("\"claude\"", "\"codex\"")
        );
        assert!(!Config::set_default_driver(&path, "codex").unwrap());
    }

    #[test]
    fn setting_the_default_driver_names_one_where_the_file_names_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        assert!(Config::set_default_driver(&path, "codex").unwrap());
        assert_eq!(
            Config::named_default_driver(&path).unwrap().as_deref(),
            Some("codex")
        );
    }

    #[test]
    fn naming_the_default_driver_refuses_a_drivers_table_without_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[drivers]\n").unwrap();
        let err = Config::name_default_driver(&path, "claude").unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn naming_the_default_driver_follows_per_driver_tables() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let written = "[drivers.claude.models]\nsmall = \"haiku\"\n";
        std::fs::write(&path, written).unwrap();
        assert!(Config::name_default_driver(&path, "claude").unwrap());
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            text,
            format!("{written}\n[drivers]\ndefault = \"claude\"\n")
        );
        let config = Config::load_from(&path).unwrap();
        assert_eq!(config.drivers.default, "claude");
        assert_eq!(
            config.drivers.entries["claude"].models.small.as_deref(),
            Some("haiku")
        );
    }

    #[test]
    fn driver_models_are_read_from_a_per_driver_table_and_survive_a_save() {
        let config: Config = toml::from_str(
            r#"
[drivers]
default = "claude"

[drivers.claude.models]
medium = "claude-sonnet-5-5"
"#,
        )
        .unwrap();
        let models = &config.drivers.entries["claude"].models;
        assert_eq!(models.medium.as_deref(), Some("claude-sonnet-5-5"));
        assert_eq!(models.small, None);
        let text = toml::to_string_pretty(&config).unwrap();
        let loaded: Config = toml::from_str(&text).unwrap();
        assert_eq!(loaded.drivers.default, "claude");
        assert_eq!(&loaded.drivers.entries["claude"].models, models);
    }

    #[test]
    fn a_driver_is_enabled_unless_its_table_says_otherwise() {
        use std::collections::BTreeSet;

        let config: Config = toml::from_str(
            "[drivers.codex]\nenabled = false\n\n[drivers.claude.models]\nsmall = \"haiku\"\n",
        )
        .unwrap();
        assert!(config.drivers.entries["claude"].enabled);
        assert!(!config.drivers.entries["codex"].enabled);
        assert_eq!(
            config.drivers.disabled(),
            BTreeSet::from(["codex".to_string()])
        );
        assert!(Config::default().drivers.disabled().is_empty());

        // A save writes the setting only for a driver that is disabled
        let saved = toml::to_string_pretty(&config).unwrap();
        assert!(
            saved.contains("[drivers.codex]\nenabled = false\n"),
            "{saved}"
        );
        assert_eq!(saved.matches("enabled").count(), 1, "{saved}");
    }

    #[test]
    fn a_model_size_the_drivers_do_not_have_is_refused() {
        let err = toml::from_str::<Config>("[drivers.claude.models]\nhuge = \"x\"\n").unwrap_err();
        assert!(err.to_string().contains("huge"), "{err}");
    }

    #[test]
    fn scanner_enable_disable_globs() {
        let mut config = Config::default();
        config.scanners.disable.push("hidden-*".to_string());
        assert!(!config.is_scanner_enabled("gage/hidden-thinking"));
        assert!(!config.is_scanner_enabled("local/hidden-thinking"));
        assert!(config.is_scanner_enabled("gage/general"));

        // A pattern with a namespace names the scanner of that
        // namespace alone
        config.scanners.disable = vec!["gage/gen*".to_string()];
        assert!(!config.is_scanner_enabled("gage/general"));
        assert!(config.is_scanner_enabled("local/general"));
    }

    #[test]
    fn scanner_source_is_read_from_the_scanners_table() {
        assert_eq!(
            Config::default().scanners.source,
            super::DEFAULT_SCANNER_SOURCE
        );
        let config: Config = toml::from_str("[scanners]\nsource = \"/repos/scanners\"\n").unwrap();
        assert_eq!(config.scanners.source, "/repos/scanners");
        // The setting is not taken for a scanner's own table
        assert!(config.scanners.params("source").is_none());
    }

    #[test]
    fn scanner_params_are_read_from_a_per_scanner_table() {
        let config: Config = toml::from_str(
            r#"
[scanners]
disable = ["hidden-*"]

[scanners.findings.params]
wontfix = ["Actions taken without approval."]
budget = 3
"#,
        )
        .unwrap();
        assert_eq!(config.scanners.disable, ["hidden-*"]);
        assert_eq!(config.scanners.source, super::DEFAULT_SCANNER_SOURCE);
        let params = config.scanners.params("findings").unwrap();
        assert_eq!(
            params["wontfix"],
            json::json!(["Actions taken without approval."])
        );
        assert_eq!(params["budget"], json::json!(3));
        assert!(config.scanners.params("general").is_none());
    }

    #[test]
    fn filter_params_are_read_from_a_per_filter_table_and_survive_a_save() {
        let config: Config = toml::from_str(
            r#"
[filters.pii.params]
prompt = "Treat project codenames as names."
"#,
        )
        .unwrap();
        assert_eq!(
            config.filters.params("pii").unwrap()["prompt"],
            json::json!("Treat project codenames as names.")
        );
        assert!(config.filters.params("secret").is_none());
        let text = toml::to_string_pretty(&config).unwrap();
        let loaded: Config = toml::from_str(&text).unwrap();
        assert_eq!(loaded.filters.params("pii"), config.filters.params("pii"));
    }

    #[test]
    fn scanner_params_survive_a_save_and_load() {
        let mut config = Config::default();
        config
            .scanners
            .entries
            .entry("findings".to_string())
            .or_default()
            .params
            .insert("wontfix".to_string(), json::json!(["a", "b"]));
        let text = toml::to_string_pretty(&config).unwrap();
        let loaded: Config = toml::from_str(&text).unwrap();
        assert_eq!(
            loaded.scanners.params("findings").unwrap()["wontfix"],
            json::json!(["a", "b"])
        );
    }
}
