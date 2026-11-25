//! Reading and editing `ferrocrawl.toml`.
//!
//! Edits change only the keys that changed: comments, order and formatting stay. Nothing is
//! written unless the result parses, means exactly what was asked for, and passes
//! [`Config::validate`]. Changes that weaken security are named and need confirmation.

use std::collections::{BTreeMap, BTreeSet};
use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use fc_core::config::{ApiKeyConfig, Config, SecurityProfile};
use fc_service::sha256_hex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use toml_edit::{
    Array, ArrayOfTables, DocumentMut, InlineTable, Item, Table, TableLike, value as toml_value,
};

use crate::fields::{self, GROUPS, Kind};

/// A change to a secret. Secrets that aren't mentioned stay as they are.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "op", rename_all = "lowercase", deny_unknown_fields)]
pub enum SecretEdit {
    Set { value: String },
    Clear,
}

/// What the user changed.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Edits {
    /// The revision the edits are based on.
    pub revision: String,
    pub values: BTreeMap<String, Value>,
    pub secrets: BTreeMap<String, SecretEdit>,
    /// Positions of API keys to remove.
    pub remove_keys: BTreeSet<usize>,
    /// Weakenings the user has confirmed.
    pub confirmed: BTreeSet<String>,
}

/// Something wrong with one option.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Problem {
    pub key: String,
    pub message: String,
}

/// A change that weakens security.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Weakening {
    pub id: String,
    pub message: String,
}

/// How a save ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Saved {
        backup: Option<PathBuf>,
    },
    Unchanged,
    Invalid(Vec<Problem>),
    /// Nothing was written; these need confirmation first.
    NeedsConfirmation(Vec<Weakening>),
    /// The file changed since it was read.
    Conflict,
}

/// The configuration file as read.
#[derive(Debug, Clone)]
pub struct Loaded {
    path: PathBuf,
    text: String,
    exists: bool,
    mode: u32,
    doc: DocumentMut,
    pub config: Config,
}

impl Loaded {
    /// Read `path`. A missing file is the default configuration.
    ///
    /// # Errors
    /// If it can't be read or isn't a valid configuration file; the window then offers only to
    /// open it in an editor.
    pub fn read(path: &Path) -> Result<Self, String> {
        // Through symlinks, so that saving doesn't replace a link with a file.
        let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        let (text, exists) = match std::fs::read_to_string(&path) {
            Ok(text) => (text, true),
            Err(e) if e.kind() == ErrorKind::NotFound => (String::new(), false),
            Err(e) => return Err(format!("{} can't be read: {e}", path.display())),
        };
        let mode = std::fs::metadata(&path).map_or(0o600, |m| m.permissions().mode() & 0o777);
        let doc: DocumentMut = text
            .parse()
            .map_err(|e| format!("{} is not valid TOML:\n{e}", path.display()))?;
        let config =
            toml::from_str(&text).map_err(|e| format!("{} has a mistake:\n{e}", path.display()))?;
        Ok(Self {
            path,
            text,
            exists,
            mode,
            doc,
            config,
        })
    }

    /// Identifies this content.
    #[must_use]
    pub fn revision(&self) -> String {
        sha256_hex(self.text.as_bytes())
    }

    /// What the window shows. Secrets appear only as set or not set, API keys only by principal
    /// and the start of their hash.
    #[must_use]
    pub fn view(&self) -> Value {
        let all = serde_json::to_value(&self.config).unwrap_or_default();
        let mut values = serde_json::Map::new();
        for field in GROUPS.iter().flat_map(|g| g.fields) {
            let value = all.pointer(&field.pointer()).cloned().unwrap_or_default();
            let shown = match field.kind {
                Kind::Secret => json!({ "set": value.as_str().is_some_and(|s| !s.is_empty()) }),
                _ => value,
            };
            values.insert(field.key.into(), shown);
        }
        let keys: Vec<Value> = self
            .config
            .server
            .api_keys
            .iter()
            .map(|k| {
                json!({
                    "principal": k.principal,
                    "fingerprint": k.key_sha256.get(..8).unwrap_or(""),
                })
            })
            .collect();
        json!({
            "path": self.path.display().to_string(),
            "exists": self.exists,
            "revision": self.revision(),
            "groups": GROUPS,
            "values": values,
            "apiKeys": keys,
        })
    }

    /// Apply `edits` and `new_keys` and write the file.
    ///
    /// # Errors
    /// If the file can't be read or written.
    pub fn save(&self, edits: &Edits, new_keys: &[ApiKeyConfig]) -> Result<Outcome, String> {
        // Edits are applied to what is on disk now, and only if it is what the user saw.
        let on_disk = Self::read(&self.path)?;
        if edits.revision != on_disk.revision() {
            return Ok(Outcome::Conflict);
        }
        on_disk.write(edits, new_keys)
    }

    fn write(&self, edits: &Edits, new_keys: &[ApiKeyConfig]) -> Result<Outcome, String> {
        let (changes, mut problems) = self.changes(edits);
        let wanted = self.wanted(&changes, edits, new_keys, &mut problems);
        let Some(wanted) = wanted.filter(|_| problems.is_empty()) else {
            return Ok(Outcome::Invalid(problems));
        };
        if wanted == self.config {
            return Ok(Outcome::Unchanged);
        }
        problems.extend(rules(&self.config, &wanted));
        if !problems.is_empty() {
            return Ok(Outcome::Invalid(problems));
        }
        let open: Vec<Weakening> = weakenings(&self.config, &wanted)
            .into_iter()
            .filter(|w| !edits.confirmed.contains(&w.id))
            .collect();
        if !open.is_empty() {
            return Ok(Outcome::NeedsConfirmation(open));
        }

        let mut doc = self.doc.clone();
        for (key, value) in &changes {
            set(&mut doc, key, value).map_err(|e| {
                format!("`{key}` can't be edited here ({e}); edit the file instead")
            })?;
        }
        edit_keys(&mut doc, &edits.remove_keys, new_keys)
            .map_err(|e| format!("API keys can't be edited here ({e}); edit the file instead"))?;
        let text = doc.to_string();
        // The written text must mean what was asked for, whatever shape the file had.
        if toml::from_str::<Config>(&text).ok().as_ref() != Some(&wanted) {
            return Err(
                "this file's layout can't be edited here without changing its meaning; edit the file instead"
                    .into(),
            );
        }

        fc_service::ensure_private_dir(&fc_service::workdir_for(&self.path))
            .map_err(|e| e.to_string())?;
        let backup = if self.exists {
            let mut name = self.path.clone().into_os_string();
            name.push(".bak");
            let backup = PathBuf::from(name);
            fc_service::write_private(&backup, self.text.as_bytes()).map_err(|e| e.to_string())?;
            Some(backup)
        } else {
            None
        };
        fc_service::write_private(&self.path, text.as_bytes()).map_err(|e| e.to_string())?;
        // The file keeps its permissions, unless it holds secrets: then only the owner reads it.
        let mode = if holds_secrets(&wanted) {
            self.mode & 0o700
        } else {
            self.mode
        };
        std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(mode))
            .map_err(|e| format!("setting permissions of {}: {e}", self.path.display()))?;
        Ok(Outcome::Saved { backup })
    }

    /// The changed keys and their new values, in the configuration's form.
    fn changes(&self, edits: &Edits) -> (BTreeMap<String, Value>, Vec<Problem>) {
        let current = serde_json::to_value(&self.config).unwrap_or_default();
        let mut changes = BTreeMap::new();
        let mut problems = Vec::new();
        let mut problem = |key: &str, message: String| {
            problems.push(Problem {
                key: key.into(),
                message,
            });
        };
        for (key, value) in &edits.values {
            let Some(field) = fields::find(key) else {
                problem(key, "is not an option of this window".into());
                continue;
            };
            match field.check(value) {
                Ok(value) if current.pointer(&field.pointer()) == Some(&value) => {}
                Ok(value) => {
                    changes.insert(key.clone(), value);
                }
                Err(message) => problem(key, message),
            }
        }
        for (key, edit) in &edits.secrets {
            if fields::find(key).is_none_or(|f| f.kind != Kind::Secret) {
                problem(key, "is not a secret of this window".into());
                continue;
            }
            let value = match edit {
                SecretEdit::Clear => String::new(),
                SecretEdit::Set { value }
                    if value.is_empty() || value.chars().any(char::is_control) =>
                {
                    problem(
                        key,
                        "must be non-empty text without control characters".into(),
                    );
                    continue;
                }
                SecretEdit::Set { value } => value.clone(),
            };
            let pointer = format!("/{}", key.replace('.', "/"));
            if current.pointer(&pointer).and_then(Value::as_str) != Some(&value) {
                changes.insert(key.clone(), value.into());
            }
        }
        // The public URL follows the address as long as it was derived from it.
        if let Some(bind) = changes.get("server.bind").and_then(Value::as_str)
            && !changes.contains_key("server.public_base_url")
            && self.config.server.public_base_url == format!("http://{}", self.config.server.bind)
            && bind
                .parse::<std::net::SocketAddr>()
                .is_ok_and(|a| !a.ip().is_unspecified())
        {
            let url = format!("http://{bind}");
            changes.insert("server.public_base_url".into(), url.into());
        }
        (changes, problems)
    }

    /// The configuration that should result.
    fn wanted(
        &self,
        changes: &BTreeMap<String, Value>,
        edits: &Edits,
        new_keys: &[ApiKeyConfig],
        problems: &mut Vec<Problem>,
    ) -> Option<Config> {
        let mut tree = serde_json::to_value(&self.config).ok()?;
        for (key, value) in changes {
            *tree.pointer_mut(&format!("/{}", key.replace('.', "/")))? = value.clone();
        }
        let mut wanted: Config = match serde_json::from_value(tree) {
            Ok(config) => config,
            Err(e) => {
                problems.push(Problem {
                    key: String::new(),
                    message: e.to_string(),
                });
                return None;
            }
        };
        let keys = &mut wanted.server.api_keys;
        if edits.remove_keys.iter().any(|i| *i >= keys.len()) {
            problems.push(Problem {
                key: "server.api_keys".into(),
                message: "there is no such key".into(),
            });
            return None;
        }
        let mut position = 0;
        keys.retain(|_| {
            position += 1;
            !edits.remove_keys.contains(&(position - 1))
        });
        keys.extend(new_keys.iter().cloned());
        Some(wanted)
    }
}

/// A new API key for `principal`: the key itself, to show once, and the record to store.
#[must_use]
pub fn generate_key(principal: &str) -> (String, ApiKeyConfig) {
    use std::fmt::Write as _;
    let bytes: [u8; 32] = rand::random();
    let key = bytes.iter().fold(String::from("fc-"), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    });
    let record = ApiKeyConfig {
        principal: principal.into(),
        key_sha256: sha256_hex(key.as_bytes()),
    };
    (key, record)
}

fn holds_secrets(config: &Config) -> bool {
    let Ok(values) = serde_json::to_value(config) else {
        return true;
    };
    GROUPS
        .iter()
        .flat_map(|g| g.fields)
        .filter(|f| f.kind == Kind::Secret)
        .any(|f| values.pointer(&f.pointer()).is_some_and(|v| v != ""))
        || !config.storage.signing_secret.is_empty()
        || config.tools.providers.iter().any(|p| !p.key.is_empty())
        || !config.server.api_keys.is_empty()
}

/// Validation: the server's own rules, plus what the server accepts but this window must not
/// produce.
fn rules(old: &Config, new: &Config) -> Vec<Problem> {
    let mut problems: Vec<Problem> = new
        .validate()
        .err()
        .unwrap_or_default()
        .into_iter()
        .map(|e| Problem {
            key: e.key,
            message: e.reason,
        })
        .collect();
    let mut problem = |key: &str, message: &str| {
        problems.push(Problem {
            key: key.into(),
            message: message.into(),
        });
    };
    if !new.server.admin_bind.ip().is_loopback() && old.server.admin_bind != new.server.admin_bind {
        problem(
            "server.admin_bind",
            "must stay on loopback: metrics have no authentication",
        );
    }
    if new.server.admin_bind == new.server.bind {
        problem("server.admin_bind", "must differ from the API address");
    }
    if !new.server.bind.ip().is_loopback() && new.security.profile == SecurityProfile::Local {
        problem(
            "security.profile",
            "must be shared, with an API key, when the API address is not loopback",
        );
    }
    let mut principals = BTreeSet::new();
    for key in &new.server.api_keys {
        if !principals.insert(&key.key_sha256) {
            problem("server.api_keys", "the same key appears twice");
        }
    }
    problems
}

/// The ways `new` is less safe than `old`.
#[must_use]
pub fn weakenings(old: &Config, new: &Config) -> Vec<Weakening> {
    let mut found = Vec::new();
    let mut add = |when: bool, id: &str, message: &str| {
        if when {
            found.push(Weakening {
                id: id.into(),
                message: message.into(),
            });
        }
    };
    let (os, ns) = (&old.security, &new.security);
    add(
        old.server.bind.ip().is_loopback() && !new.server.bind.ip().is_loopback(),
        "expose",
        "Other machines on your network will be able to reach the API.",
    );
    add(
        !old.server.api_keys.is_empty() && new.server.api_keys.is_empty(),
        "no-auth",
        "With no API keys left, any program on this machine can use the API.",
    );
    add(
        old.server.rate_limit_per_minute != 0 && new.server.rate_limit_per_minute == 0,
        "no-rate-limit",
        "Requests will not be rate limited.",
    );
    add(
        os.profile == SecurityProfile::Shared && ns.profile == SecurityProfile::Local,
        "local-profile",
        "The local profile trusts every caller and allows weakening options by default.",
    );
    add(
        !os.ignore_robots_allowed() && ns.ignore_robots_allowed(),
        "ignore-robots",
        "Callers will be allowed to ignore robots.txt.",
    );
    add(
        !os.skip_tls_allowed() && ns.skip_tls_allowed(),
        "skip-tls",
        "Callers will be allowed to skip TLS verification.",
    );
    add(
        !os.code_execution_allowed() && ns.code_execution_allowed(),
        "code-execution",
        "Callers will be allowed to run code in the browser sandbox.",
    );
    add(
        os.block_private_networks && !ns.block_private_networks,
        "private-networks",
        "Scrapes will be able to reach this machine, your LAN and cloud metadata services.",
    );
    add(
        ns.target_allowlist_cidrs
            .iter()
            .any(|n| !os.target_allowlist_cidrs.contains(n)),
        "allowed-networks",
        "Scrapes will be able to reach the private networks you added.",
    );
    add(
        new.fetch
            .allowed_ports
            .iter()
            .any(|p| !old.fetch.allowed_ports.contains(p)),
        "allowed-ports",
        "Scrapes will be able to connect to the ports you added.",
    );
    add(
        old.fetch.respect_robots_default && !new.fetch.respect_robots_default,
        "robots-default",
        "Scrapes will ignore robots.txt by default.",
    );
    add(
        !old.llm.zdr_safe && new.llm.zdr_safe
            || new.llm.zdr_safe && old.llm.base_url != new.llm.base_url,
        "zdr",
        "Zero-data-retention content will be sent to this language model endpoint.",
    );
    let third_party =
        |c: &Config| c.search.provider == "duckduckgo" || c.search.fallback == "duckduckgo";
    add(
        !third_party(old) && third_party(new),
        "third-party-search",
        "Search queries will be sent to DuckDuckGo.",
    );
    add(
        !old.storage.webhook_secret.is_empty() && new.storage.webhook_secret.is_empty(),
        "unsigned-webhooks",
        "Webhook deliveries will no longer be signed.",
    );
    found
}

/// The table holding `key`'s last segment, created if needed.
fn parent<'a>(doc: &'a mut DocumentMut, section: &str) -> Result<&'a mut dyn TableLike, String> {
    let item = doc
        .as_table_mut()
        .entry(section)
        .or_insert_with(|| Item::Table(Table::new()));
    item.as_table_like_mut()
        .ok_or_else(|| format!("`{section}` is not a table"))
}

fn split(key: &str) -> Result<(&str, &str), String> {
    match key.split_once('.') {
        Some((section, name)) if !name.contains('.') => Ok((section, name)),
        _ => Err("unsupported key".into()),
    }
}

fn set(doc: &mut DocumentMut, key: &str, new: &Value) -> Result<(), String> {
    let (section, name) = split(key)?;
    let table = parent(doc, section)?;
    if new.is_null() {
        table.remove(name);
        return Ok(());
    }
    if let Value::Array(items) = new {
        return set_array(table, name, items);
    }
    let value = scalar(new)?;
    match table.get_mut(name) {
        Some(Item::Value(old)) => {
            // Keep the spacing and the comment after the value.
            let decor = old.decor().clone();
            *old = value;
            *old.decor_mut() = decor;
        }
        _ => {
            table.insert(name, toml_value(value));
        }
    }
    Ok(())
}

fn scalar(value: &Value) -> Result<toml_edit::Value, String> {
    match value {
        Value::Bool(b) => Ok((*b).into()),
        Value::String(s) => Ok(s.as_str().into()),
        Value::Number(n) => n
            .as_i64()
            .map(Into::into)
            .ok_or_else(|| "number out of range".into()),
        _ => Err("unsupported value".into()),
    }
}

/// Change an array in place: items that stay keep their place and comments.
fn set_array(table: &mut dyn TableLike, name: &str, items: &[Value]) -> Result<(), String> {
    let wanted: Vec<toml_edit::Value> = items.iter().map(scalar).collect::<Result<_, _>>()?;
    let same = |a: &toml_edit::Value, b: &toml_edit::Value| {
        (a.as_str().is_some() && a.as_str() == b.as_str())
            || (a.as_integer().is_some() && a.as_integer() == b.as_integer())
    };
    if let Some(Item::Value(toml_edit::Value::Array(array))) = table.get_mut(name) {
        array.retain(|old| wanted.iter().any(|w| same(old, w)));
        let kept: Vec<toml_edit::Value> = array.iter().cloned().collect();
        let in_order = kept.iter().zip(&wanted).all(|(a, b)| same(a, b));
        if in_order && kept.len() <= wanted.len() {
            for value in wanted.into_iter().skip(kept.len()) {
                array.push(value);
            }
            return Ok(());
        }
        // Reordered: replace the items, keep the array's own formatting.
        array.clear();
        for value in wanted {
            array.push(value);
        }
        return Ok(());
    }
    let mut array = Array::new();
    for value in wanted {
        array.push(value);
    }
    table.insert(name, toml_value(array));
    Ok(())
}

fn edit_keys(
    doc: &mut DocumentMut,
    remove: &BTreeSet<usize>,
    add: &[ApiKeyConfig],
) -> Result<(), String> {
    if remove.is_empty() && add.is_empty() {
        return Ok(());
    }
    let server = doc.get("server");
    let compact = server.is_some_and(|s| s.as_inline_table().is_some())
        || server
            .and_then(Item::as_table)
            .is_some_and(Table::is_dotted);
    let table = parent(doc, "server")?;
    if table.get("api_keys").is_none() {
        let empty = if compact {
            toml_value(Array::new())
        } else {
            Item::ArrayOfTables(ArrayOfTables::new())
        };
        table.insert("api_keys", empty);
    }
    let remaining = match table.get_mut("api_keys") {
        Some(Item::ArrayOfTables(tables)) => {
            for index in remove.iter().rev() {
                tables.remove(*index);
            }
            for key in add {
                let mut entry = Table::new();
                entry.insert("principal", toml_value(&key.principal));
                entry.insert("key_sha256", toml_value(&key.key_sha256));
                tables.push(entry);
            }
            tables.len()
        }
        Some(Item::Value(toml_edit::Value::Array(array))) => {
            for index in remove.iter().rev() {
                array.remove(*index);
            }
            for key in add {
                let mut entry = InlineTable::new();
                entry.insert("principal", key.principal.as_str().into());
                entry.insert("key_sha256", key.key_sha256.as_str().into());
                array.push(entry);
            }
            array.len()
        }
        _ => return Err("`server.api_keys` is not a list".into()),
    };
    if remaining == 0 {
        table.remove("api_keys");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: &str = "# my settings\n\n[server]   # the API\nbind = \"127.0.0.1:4002\"  # not 3002\n\
                        public_base_url = 'http://127.0.0.1:4002'\nadmin_bind='127.0.0.1:4003'\n\n\
                        [fetch]\nallowed_ports = [\n  80,   # plain\n  443,  # tls\n]\n\n\
                        # models\n[llm]\napi_key = \"sk-secret\" # rotate\n\n\
                        [storage]\nwebhook_secret = \"hush\"\n";

    struct Fixture {
        _dir: tempfile::TempDir,
        path: PathBuf,
    }

    impl Fixture {
        fn new(text: &str) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().canonicalize().unwrap().join("ferrocrawl.toml");
            std::fs::write(&path, text).unwrap();
            Self { _dir: dir, path }
        }

        fn load(&self) -> Loaded {
            Loaded::read(&self.path).unwrap()
        }

        fn text(&self) -> String {
            std::fs::read_to_string(&self.path).unwrap()
        }

        fn save(&self, values: Value, rest: Value) -> Outcome {
            self.save_keys(values, rest, &[])
        }

        fn save_keys(&self, values: Value, rest: Value, keys: &[ApiKeyConfig]) -> Outcome {
            let loaded = self.load();
            let mut edits = json!({ "revision": loaded.revision(), "values": values });
            for (k, v) in rest.as_object().unwrap() {
                edits[k] = v.clone();
            }
            let edits: Edits = serde_json::from_value(edits).unwrap();
            loaded.save(&edits, keys).unwrap()
        }
    }

    fn keys_of(outcome: &Outcome) -> Vec<&str> {
        match outcome {
            Outcome::Invalid(problems) => problems.iter().map(|p| p.key.as_str()).collect(),
            other => panic!("expected problems, got {other:?}"),
        }
    }

    fn ids(outcome: &Outcome) -> Vec<&str> {
        match outcome {
            Outcome::NeedsConfirmation(w) => w.iter().map(|w| w.id.as_str()).collect(),
            other => panic!("expected confirmations, got {other:?}"),
        }
    }

    #[test]
    fn an_edit_changes_only_its_own_text() {
        let f = Fixture::new(FILE);
        let saved = f.save(
            json!({"server.bind": "127.0.0.1:5002", "log.level": "info", "fetch.allowed_ports": [443]}),
            json!({}),
        );
        let Outcome::Saved {
            backup: Some(backup),
        } = saved
        else {
            panic!("{saved:?}")
        };
        let expected = FILE
            .replace("bind = \"127.0.0.1:4002\"", "bind = \"127.0.0.1:5002\"")
            // Derived from the address, so it follows.
            .replace("'http://127.0.0.1:4002'", "\"http://127.0.0.1:5002\"")
            .replace(
                "\n  80,   # plain\n  443,  # tls\n",
                "   # plain\n  443,  # tls\n",
            )
            + "\n[log]\nlevel = \"info\"\n";
        assert_eq!(f.text(), expected);
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), FILE);
        assert_eq!(
            std::fs::metadata(&backup).unwrap().permissions().mode() & 0o777,
            0o600
        );
        // No temporary files.
        assert_eq!(
            std::fs::read_dir(f.path.parent().unwrap()).unwrap().count(),
            2
        );
    }

    #[test]
    fn the_window_never_sees_a_secret_and_an_untouched_secret_stays() {
        let f = Fixture::new(FILE);
        let view = f.load().view();
        let shown = view.to_string();
        assert!(
            !shown.contains("sk-secret") && !shown.contains("hush"),
            "{shown}"
        );
        assert_eq!(view["values"]["llm.api_key"], json!({"set": true}));
        f.save(json!({"log.level": "error"}), json!({}));
        assert_eq!(f.load().config.llm.api_key, "sk-secret");

        let outcome = f.save(
            json!({}),
            json!({"secrets": {"llm.api_key": {"op": "set", "value": "new"}}}),
        );
        assert!(matches!(outcome, Outcome::Saved { .. }));
        assert!(f.text().contains("api_key = \"new\" # rotate"));
        assert_eq!(
            ids(&f.save(
                json!({}),
                json!({"secrets": {"storage.webhook_secret": {"op": "clear"}}})
            )),
            ["unsigned-webhooks"]
        );
        assert_eq!(f.load().config.storage.webhook_secret, "hush");
        // A secret can't be read or written through the ordinary values.
        assert_eq!(
            keys_of(&f.save(json!({"llm.api_key": "x"}), json!({}))),
            ["llm.api_key"]
        );
        assert_eq!(
            keys_of(&f.save(
                json!({}),
                json!({"secrets": {"llm.model": {"op": "clear"}}})
            )),
            ["llm.model"]
        );
    }

    #[test]
    fn files_with_secrets_become_private_and_others_keep_their_mode() {
        let mode = |f: &Fixture| std::fs::metadata(&f.path).unwrap().permissions().mode() & 0o777;
        let provider = "[[tools.providers]]\nid = \"x\"\nname = \"X\"\ndescription = \"d\"\n\
                        category = \"c\"\nbase_url = \"https://x.example\"\nkey = \"k\"\n\
                        key_header = \"x-key\"\n[[tools.providers.capabilities]]\nid = \"a\"\n\
                        name = \"A\"\ndescription = \"d\"\npath = \"a\"\n";
        for (text, expected) in [
            (FILE, 0o600),
            ("", 0o644),
            ("[indexes]\ngithub_token = \"t\"\n", 0o600),
            ("[tools]\nfred_key = \"k\"\n", 0o600),
            (provider, 0o600),
        ] {
            let f = Fixture::new(text);
            std::fs::set_permissions(&f.path, std::fs::Permissions::from_mode(0o644)).unwrap();
            f.save(json!({"log.level": "info"}), json!({}));
            assert_eq!(mode(&f), expected, "{text}");
        }
    }

    #[test]
    fn invalid_results_are_never_written() {
        let f = Fixture::new(FILE);
        let cases = [
            (json!({"llm.enabled": true}), "llm.model"),
            (json!({"fetch.allowed_ports": []}), "fetch.allowed_ports"),
            (json!({"server.bind": "nonsense"}), "server.bind"),
            (
                json!({"server.admin_bind": "0.0.0.0:4003"}),
                "server.admin_bind",
            ),
            (
                json!({"server.admin_bind": "127.0.0.1:4002"}),
                "server.admin_bind",
            ),
            (
                json!({"server.trusted_proxies": ["x"]}),
                "server.trusted_proxies",
            ),
            (json!({"nope": 1}), "nope"),
        ];
        for (values, key) in cases {
            let outcome = f.save(values.clone(), json!({}));
            assert!(keys_of(&outcome).contains(&key), "{values}: {outcome:?}");
        }
        assert_eq!(f.text(), FILE);
        assert!(!f.path.with_file_name("ferrocrawl.toml.bak").exists());
    }

    #[test]
    fn exposing_the_api_needs_the_shared_profile_a_key_and_confirmation() {
        let f = Fixture::new(FILE);
        let public = json!({"server.bind": "0.0.0.0:4002"});
        assert!(keys_of(&f.save(public.clone(), json!({}))).contains(&"security.profile"));
        let shared = json!({"server.bind": "0.0.0.0:4002", "security.profile": "shared"});
        assert!(keys_of(&f.save(shared.clone(), json!({}))).contains(&"server.api_keys"));
        let (_, key) = generate_key("alice");
        let keys = [key];
        // Confirming something doesn't replace the requirements.
        let confirmed = json!({"confirmed": ["expose", "local-profile", "no-auth"]});
        assert!(
            keys_of(&f.save_keys(public, confirmed.clone(), &keys)).contains(&"security.profile")
        );
        assert_eq!(
            ids(&f.save_keys(shared.clone(), json!({}), &keys)),
            ["expose"]
        );
        assert_eq!(f.text(), FILE);
        assert!(matches!(
            f.save_keys(shared, confirmed, &keys),
            Outcome::Saved { .. }
        ));
        let config = f.load().config;
        config.validate().unwrap();
        assert_eq!(config.server.api_keys[0].principal, "alice");
        // A wildcard address is not a URL clients can use.
        assert_eq!(config.server.public_base_url, "http://127.0.0.1:4002");
    }

    #[test]
    fn every_weakening_is_named() {
        let (_, key) = generate_key("a");
        let mut strict = Config::default();
        strict.server.api_keys = vec![key];
        strict.server.rate_limit_per_minute = 10;
        strict.security.profile = SecurityProfile::Shared;
        strict.storage.webhook_secret = "s".into();
        type Weaken = fn(&mut Config);
        let cases: [(&str, Weaken); 14] = [
            ("expose", |c| c.server.bind = "0.0.0.0:1".parse().unwrap()),
            ("no-auth", |c| c.server.api_keys.clear()),
            ("no-rate-limit", |c| c.server.rate_limit_per_minute = 0),
            ("local-profile", |c| {
                c.security.profile = SecurityProfile::Local
            }),
            ("ignore-robots", |c| {
                c.security.allow_ignore_robots = Some(true)
            }),
            ("skip-tls", |c| {
                c.security.allow_skip_tls_verification = Some(true)
            }),
            ("code-execution", |c| {
                c.security.allow_code_execution = Some(true)
            }),
            ("private-networks", |c| {
                c.security.block_private_networks = false
            }),
            ("allowed-networks", |c| {
                c.security.target_allowlist_cidrs.push("10.0.0.0/8".into())
            }),
            ("allowed-ports", |c| c.fetch.allowed_ports.push(22)),
            ("robots-default", |c| c.fetch.respect_robots_default = false),
            ("zdr", |c| c.llm.zdr_safe = true),
            ("unsigned-webhooks", |c| c.storage.webhook_secret.clear()),
            ("third-party-search", |c| {
                c.search.fallback = "duckduckgo".into()
            }),
        ];
        for (id, weaken) in cases {
            let mut weaker = strict.clone();
            weaken(&mut weaker);
            let found = weakenings(&strict, &weaker);
            assert!(found.iter().any(|w| w.id == id), "{id}: {found:?}");
            assert!(
                weakenings(&weaker, &strict).is_empty(),
                "tightening {id} needs no confirmation"
            );
        }
        // Approval doesn't carry over to another endpoint.
        let mut approved = strict;
        approved.llm.zdr_safe = true;
        let mut moved = approved.clone();
        moved.llm.base_url = "http://elsewhere/v1".into();
        assert_eq!(weakenings(&approved, &moved)[0].id, "zdr");
    }

    #[test]
    fn api_keys_are_stored_as_hashes_and_can_be_removed() {
        let f = Fixture::new(FILE);
        let (raw, alice) = generate_key("alice");
        let (_, bob) = generate_key("bob");
        assert_eq!(alice.key_sha256, sha256_hex(raw.as_bytes()));
        assert!(raw.starts_with("fc-") && raw.len() == 67);
        f.save_keys(json!({}), json!({}), &[alice.clone(), bob.clone()]);
        assert!(!f.text().contains(&raw));
        assert!(f.text().starts_with("# my settings\n"));
        assert_eq!(f.load().config.server.api_keys, [alice, bob.clone()]);
        let shown = f.load().view();
        assert_eq!(shown["apiKeys"][0]["principal"], "alice");
        assert!(!shown.to_string().contains(&bob.key_sha256));

        f.save(json!({}), json!({"remove_keys": [0]}));
        assert_eq!(f.load().config.server.api_keys, [bob]);
        assert_eq!(
            keys_of(&f.save(json!({}), json!({"remove_keys": [7]}))),
            ["server.api_keys"]
        );
        assert_eq!(
            ids(&f.save(json!({}), json!({"remove_keys": [0]}))),
            ["no-auth"]
        );
        let done = f.save(
            json!({}),
            json!({"remove_keys": [0], "confirmed": ["no-auth"]}),
        );
        assert!(matches!(done, Outcome::Saved { .. }));
        assert_eq!(f.text(), FILE);
    }

    #[test]
    fn unusual_layouts_keep_their_meaning() {
        let (_, key) = generate_key("alice");
        for text in [
            "server = { bind = \"127.0.0.1:4002\" } # one line\n",
            "server.bind = \"127.0.0.1:4002\" # dotted\n",
            "[server]\nbind = \"127.0.0.1:4002\"\napi_keys = []\n",
            "# nothing but a comment\n",
            "",
        ] {
            let f = Fixture::new(text);
            let saved = f.save_keys(
                json!({"server.bind": "127.0.0.1:5002", "security.allow_ignore_robots": false}),
                json!({}),
                std::slice::from_ref(&key),
            );
            assert!(
                matches!(saved, Outcome::Saved { .. }),
                "{text:?}: {saved:?}"
            );
            let config = f.load().config;
            assert_eq!(config.server.bind.port(), 5002, "{text:?}");
            assert_eq!(
                config.server.api_keys,
                std::slice::from_ref(&key),
                "{text:?}"
            );
            assert_eq!(config.security.allow_ignore_robots, Some(false));
            for comment in ["# one line", "# dotted", "# nothing"] {
                assert_eq!(
                    text.contains(comment),
                    f.text().contains(comment),
                    "{}",
                    f.text()
                );
            }
            // Back to the profile default removes the key.
            f.save(
                json!({"security.allow_ignore_robots": null}),
                json!({"confirmed": ["ignore-robots"]}),
            );
            assert_eq!(f.load().config.security.allow_ignore_robots, None);
        }
    }

    #[test]
    fn a_concurrent_change_is_a_conflict_and_no_change_writes_nothing() {
        let f = Fixture::new(FILE);
        let loaded = f.load();
        let edits: Edits = serde_json::from_value(
            json!({"revision": loaded.revision(), "values": {"log.level": "info"}}),
        )
        .unwrap();
        std::fs::write(&f.path, "# edited elsewhere\n").unwrap();
        assert_eq!(loaded.save(&edits, &[]).unwrap(), Outcome::Conflict);
        assert_eq!(f.text(), "# edited elsewhere\n");
        assert_eq!(
            f.save(json!({"log.level": "warn"}), json!({})),
            Outcome::Unchanged
        );
        assert!(!f.path.with_file_name("ferrocrawl.toml.bak").exists());
    }

    #[test]
    fn a_symlinked_file_stays_a_symlink_and_a_missing_file_is_created() {
        let f = Fixture::new(FILE);
        let link = f.path.with_file_name("link.toml");
        std::os::unix::fs::symlink(&f.path, &link).unwrap();
        let loaded = Loaded::read(&link).unwrap();
        let edits = |revision: String| -> Edits {
            serde_json::from_value(json!({"revision": revision, "values": {"log.level": "info"}}))
                .unwrap()
        };
        loaded.save(&edits(loaded.revision()), &[]).unwrap();
        assert!(link.is_symlink());
        assert!(f.text().contains("level = \"info\""));

        let fresh = f.path.with_file_name("sub").join("new.toml");
        let loaded = Loaded::read(&fresh).unwrap();
        assert_eq!(loaded.view()["exists"], false);
        assert_eq!(
            loaded.save(&edits(loaded.revision()), &[]).unwrap(),
            Outcome::Saved { backup: None }
        );
        assert_eq!(
            std::fs::metadata(&fresh).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn a_file_that_does_not_parse_is_reported_and_left_alone() {
        for bad in ["[server", "[server]\nbindd = 1\n", "[log]\nlevel = 3\n"] {
            let f = Fixture::new(bad);
            assert!(
                Loaded::read(&f.path)
                    .unwrap_err()
                    .contains("ferrocrawl.toml")
            );
            assert_eq!(f.text(), bad);
        }
    }
}
