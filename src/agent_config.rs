use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    fs::{self, File, OpenOptions},
    io::{self, BufReader},
    net::Ipv4Addr,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use url::Url;
use uuid::Uuid;

pub type ConfigResult<T> = Result<T, &'static str>;
pub type EditResult<T> = Result<T, EditError>;

pub const MAX_REQUEST_BYTES: usize = 1024 * 1024;
const MAX_CATALOG_MODELS: usize = 512;
const MAX_CATALOG_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_SELECTED: usize = 64;
pub const MAX_KEYS: usize = 16;
pub const MAX_KEY_BYTES: usize = 2048;
pub const MAX_NAME_BYTES: usize = 256;
pub const MAX_URL_BYTES: usize = 2048;
const MAX_MODEL_FIELD_BYTES: usize = 512;
const MAX_CONTEXT: u64 = (1 << 53) - 1;

#[derive(Debug, Serialize, Deserialize)]
pub struct EditError {
    error: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    key: Option<Uuid>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub conflict: bool,
}

impl std::fmt::Display for EditError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.error)
    }
}

impl From<&'static str> for EditError {
    fn from(error: &'static str) -> Self {
        Self::from(error.to_owned())
    }
}

impl From<String> for EditError {
    fn from(error: String) -> Self {
        Self {
            error,
            key: None,
            conflict: false,
        }
    }
}

/// Rejects a write based on an older snapshot of the same settings.
fn check_revision(previous: Option<Uuid>, revision: Option<Uuid>) -> EditResult<()> {
    if previous == revision {
        return Ok(());
    }
    Err(EditError {
        error: "配置已在其他窗口更改，请先查看最新版本".into(),
        key: None,
        conflict: true,
    })
}

#[derive(Clone, Copy, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Agent {
    Claude,
    Gpt,
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Model {
    pub id: String,
    pub name: String,
    pub upstream_context: Option<u64>,
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
#[serde(deny_unknown_fields)]
pub struct Selection {
    pub id: String,
    pub context_override: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compact_percent: Option<u8>,
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Profile {
    pub agent: Agent,
    pub name: String,
    pub base_url: String,
    pub models: Vec<Model>,
    pub selected: Vec<Selection>,
}

impl Profile {
    fn keep_selected_models(&mut self) {
        let selected: BTreeSet<_> = self.selected.iter().map(|model| &model.id).collect();
        self.models.retain(|model| selected.contains(&model.id));
    }
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyChanges {
    #[serde(default)]
    pub remove: Vec<Uuid>,
    #[serde(default)]
    pub add: Vec<KeyInput>,
}

#[derive(Deserialize, Serialize)]
pub struct KeyInput {
    id: Uuid,
    secret: String,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FetchResult {
    pub models: Vec<Model>,
    pub failures: Vec<KeyFailure>,
    pub successful_keys: usize,
}

#[derive(Serialize, Deserialize)]
pub struct KeyFailure {
    pub key: Uuid,
    pub reason: String,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedProfile {
    pub profile: Profile,
    pub key_ids: Vec<Uuid>,
    pub enabled: bool,
    pub needs_restart: bool,
    #[serde(default = "Uuid::nil")]
    pub revision: Uuid,
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Supplier {
    pub name: String,
    pub base_url: String,
    pub models: Vec<Model>,
    pub selected: Vec<Selection>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedSupplier {
    pub id: Uuid,
    pub supplier: Supplier,
    pub key_ids: Vec<Uuid>,
    pub revision: Uuid,
}

#[derive(Clone, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ModelRef {
    pub supplier_id: Uuid,
    pub id: String,
}

impl ModelRef {
    /// Stable across edits and unambiguous even when upstream IDs coincide.
    fn gateway_alias(&self, agent: Agent) -> String {
        use std::fmt::Write as _;
        let mut digest = ring::digest::Context::new(&ring::digest::SHA256);
        digest.update(self.supplier_id.as_bytes());
        digest.update(self.id.as_bytes());
        let mut alias = String::from(match agent {
            Agent::Claude => "anthropic/anew-",
            Agent::Gpt => "anew-",
        });
        for byte in digest.finish().as_ref() {
            write!(alias, "{byte:02x}").expect("writing to a String cannot fail");
        }
        alias
    }
}

pub(crate) struct HarnessProfile {
    pub address: std::net::SocketAddrV4,
    pub models: Vec<HarnessModel>,
}

pub(crate) struct HarnessModel {
    pub alias: String,
    pub name: String,
    pub upstream_context: Option<u64>,
    pub context_override: Option<u64>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct GatewayRoute {
    pub base_url: String,
    pub model: String,
    pub secret: String,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentSelection {
    pub agent: Agent,
    pub selected: Vec<ModelRef>,
    pub enabled: bool,
    pub revision: Uuid,
}

#[derive(Serialize)]
pub struct PanelConfig {
    pub suppliers: Vec<SavedSupplier>,
    pub agents: Vec<AgentSelection>,
}

const MIN_GATEWAY_PORT: u16 = 1024;

#[derive(Clone, Copy, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GatewaySettings {
    host: Ipv4Addr,
    port: u16,
}

impl Default for GatewaySettings {
    /// Uses the same initial listener as the legacy application.
    fn default() -> Self {
        Self {
            host: Ipv4Addr::LOCALHOST,
            port: 47123,
        }
    }
}

impl GatewaySettings {
    /// Returns the configured listener address without opening a socket.
    pub(crate) fn address(self) -> std::net::SocketAddrV4 {
        std::net::SocketAddrV4::new(self.host, self.port)
    }

    /// Checks the listener settings before saving them or binding a socket.
    pub(crate) fn validate(self) -> ConfigResult<Self> {
        self.validate_port()?;
        if !self.host.is_loopback() {
            return Err("网关目前只允许监听本机 IPv4 回环地址（127.0.0.0/8）");
        }
        Ok(self)
    }

    fn validate_port(self) -> ConfigResult<()> {
        if self.port < MIN_GATEWAY_PORT {
            return Err("网关端口必须是 1024 到 65535 之间的整数");
        }
        Ok(())
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SavedGateway {
    pub settings: GatewaySettings,
    pub revision: Option<Uuid>,
}

#[derive(Deserialize, Serialize)]
pub struct GatewaySaveResult {
    pub saved: SavedGateway,
    pub warning: Option<String>,
}

#[derive(Default, Deserialize, Serialize)]
struct ConfigFile {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    agents: Vec<SavedProfile>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    suppliers: Vec<SavedSupplier>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    assignments: Vec<AgentSelection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    key_scope: Option<String>,
    #[serde(skip)]
    loaded_credentials: Option<CredentialSnapshot>,
}

impl ConfigFile {
    fn from_loaded(
        agents: Vec<SavedProfile>,
        suppliers: Vec<SavedSupplier>,
        assignments: Vec<AgentSelection>,
        key_scope: Option<String>,
    ) -> Self {
        Self {
            agents,
            suppliers,
            assignments,
            key_scope,
            loaded_credentials: None,
        }
    }

    /// Writes only the new schema; legacy Agent records are migrated first.
    fn serialized_for_write(&self) -> ConfigResult<serde_json::Value> {
        let mut file = Self::from_loaded(
            self.agents.clone(),
            self.suppliers.clone(),
            self.assignments.clone(),
            self.key_scope.clone(),
        );
        file.migrate_profiles();
        serde_json::to_value(&file).map_err(|_| "无法序列化配置")
    }
}

// Only credential ownership matters here; a name, model or availability edit
// must not invalidate a pending cleanup.
#[derive(Deserialize, Eq, PartialEq, Serialize)]
struct CredentialSnapshot {
    key_scope: Option<String>,
    references: BTreeSet<Uuid>,
}

#[derive(Default, Deserialize, Serialize)]
struct CredentialJournal {
    key_scope: String,
    pending: BTreeSet<Uuid>,
    before: Option<CredentialSnapshot>,
    after: Option<CredentialSnapshot>,
}

impl CredentialJournal {
    fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    fn check_snapshot(&self, file: &ConfigFile) -> ConfigResult<()> {
        if self.is_empty() {
            return Ok(());
        }
        let snapshot = file
            .loaded_credentials
            .as_ref()
            .ok_or("配置文件缺失，无法确认凭据归属；请恢复配置文件后重试")?;
        if self.before.as_ref() == Some(snapshot) || self.after.as_ref() == Some(snapshot) {
            Ok(())
        } else {
            Err("当前配置与凭据事务记录不匹配，未改动系统凭据")
        }
    }
}

impl ConfigFile {
    fn credential_snapshot(&self) -> CredentialSnapshot {
        CredentialSnapshot {
            key_scope: self.key_scope.clone(),
            references: self
                .agents
                .iter()
                .flat_map(|item| item.key_ids.iter().copied())
                .chain(self.suppliers.iter().flat_map(|item| item.key_ids.iter().copied()))
                .collect(),
        }
    }

    fn supplier(&self, id: Uuid) -> Option<&SavedSupplier> {
        self.suppliers.iter().find(|saved| saved.id == id)
    }

    fn assignment(&self, agent: Agent) -> Option<&AgentSelection> {
        self.assignments.iter().find(|saved| saved.agent == agent)
    }

    /// Serves only the configured and enabled Agent for this protocol.
    fn enabled_assignment(&self, agent: Agent) -> ConfigResult<&AgentSelection> {
        self.assignment(agent)
            .filter(|item| item.enabled)
            .ok_or("请先启用 Agent 配置")
    }

    /// Resolves only models that are both in the supplier catalog and still selected.
    fn resolve(&self, model: &ModelRef) -> Option<&SavedSupplier> {
        self.supplier(model.supplier_id).filter(|saved| {
            saved.supplier.models.iter().any(|row| row.id == model.id)
                && saved.supplier.selected.iter().any(|row| row.id == model.id)
        })
    }

    fn assignment_references(&self, supplier_id: Uuid, model_id: &str) -> bool {
        self.assignments.iter().any(|item| {
            item.selected
                .iter()
                .any(|row| row.supplier_id == supplier_id && row.id == model_id)
        })
    }

    /// Moves legacy Agent records into suppliers and assignments before any edit.
    fn migrate_profiles(&mut self) {
        if self.agents.is_empty() {
            return;
        }
        for saved in self.agents.drain(..) {
            let Profile {
                agent,
                name,
                base_url,
                models,
                selected,
            } = saved.profile;
            // Reserved, deterministic IDs keep read-only migration stable before the first save.
            let id = Uuid::from_u128(match agent {
                Agent::Claude => 1,
                Agent::Gpt => 2,
            });
            self.assignments.push(AgentSelection {
                agent,
                enabled: saved.enabled,
                revision: saved.revision,
                selected: selected
                    .iter()
                    .map(|model| ModelRef {
                        supplier_id: id,
                        id: model.id.clone(),
                    })
                    .collect(),
            });
            self.suppliers.push(SavedSupplier {
                id,
                supplier: Supplier {
                    name,
                    base_url,
                    models,
                    selected,
                },
                key_ids: saved.key_ids,
                revision: saved.revision,
            });
        }
    }

    /// Finds the legacy configuration used by storage fixtures.
    #[cfg(test)]
    fn index(&self, agent: Agent) -> Option<usize> {
        self.agents
            .iter()
            .position(|item| item.profile.agent == agent)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveResult<T = SavedProfile> {
    pub saved: T,
    pub warning: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cleanup_pending: bool,
}

struct PreparedFetch {
    upstream: String,
    key_scope: Option<String>,
    retained: Vec<Uuid>,
    added: Vec<KeyInput>,
}

impl PreparedFetch {
    fn run_with_keys(
        self,
        retained: Vec<(Uuid, ConfigResult<String>)>,
        deadline: Instant,
    ) -> EditResult<FetchResult> {
        validate_key_values(&retained, &self.added, false)?;
        let keys = retained
            .into_iter()
            .chain(self.added.into_iter().map(|key| (key.id, Ok(key.secret))));
        fetch_models(&provider_url(&self.upstream)?, keys, deadline).map_err(EditError::from)
    }
}

pub struct Store {
    directory: PathBuf,
    credential_service: &'static str,
    #[cfg(test)]
    test_vault: Option<Arc<std::sync::Mutex<BTreeMap<(String, Uuid), Arc<keyring::Entry>>>>>,
}

impl Store {
    /// Opens the single storage boundary without touching any Harness files.
    pub fn new(directory: PathBuf, credential_service: &'static str) -> Self {
        Self {
            directory,
            credential_service,
            #[cfg(test)]
            test_vault: None,
        }
    }

    /// Uses keyring's fake entries but retains them across calls to the storage boundary.
    #[cfg(test)]
    pub fn for_test(directory: PathBuf) -> Self {
        let mut store = Self::new(directory, "anew.test");
        store.test_vault = Some(Default::default());
        store
    }

    #[cfg(test)]
    fn toggle(&self, agent: Agent, enabled: bool) -> EditResult<SaveResult> {
        let revision = self
            .list()?
            .into_iter()
            .find(|item| item.profile.agent == agent)
            .map(|item| item.revision);
        self.set_enabled(agent, enabled, revision)
    }

    pub fn local() -> ConfigResult<Self> {
        Ok(Self::new(profile_directory()?, "anew.agents"))
    }

    /// Lists saved records without opening the credential vault.
    pub fn list(&self) -> ConfigResult<Vec<SavedProfile>> {
        Ok(self.load()?.agents)
    }

    /// Reads only the gateway settings; a missing file uses the legacy defaults.
    pub fn gateway(&self) -> ConfigResult<SavedGateway> {
        self.load_gateway(&self.directory.join("gateway.json"))
    }

    /// Saves a gateway snapshot under the shared config lock without changing Agent records.
    pub fn save_gateway(
        &self,
        settings: GatewaySettings,
        revision: Option<Uuid>,
    ) -> EditResult<GatewaySaveResult> {
        let settings = settings.validate()?;
        let lock = self.open_config_lock()?;
        lock.try_lock().map_err(|_| "配置正在使用，请稍后再试")?;
        let path = self.directory.join("gateway.json");
        let current = self.load_gateway(&path)?;
        check_revision(current.revision, revision)?;
        if settings == current.settings {
            return Ok(GatewaySaveResult {
                saved: current,
                warning: None,
            });
        }
        let saved = SavedGateway {
            settings,
            revision: Some(Uuid::new_v4()),
        };
        let warning = self
            .write_config(&saved, &path)
            .map_err(config_write_error)?
            .map(str::to_owned);
        Ok(GatewaySaveResult { saved, warning })
    }

    /// Validates the persisted listener, refusing to treat a corrupt file as missing.
    fn load_gateway(&self, path: &Path) -> ConfigResult<SavedGateway> {
        check_config_path(path)?;
        let file = match File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(SavedGateway {
                    settings: GatewaySettings::default(),
                    revision: None,
                });
            }
            Err(_) => return Err("无法读取网关配置"),
        };
        let saved: SavedGateway =
            serde_json::from_reader(BufReader::new(file)).map_err(|_| "网关配置格式不正确")?;
        // A previously saved non-loopback address must remain editable, not bindable.
        saved.settings.validate_port()?;
        Ok(saved)
    }

    /// Checks that the CLI can proceed before looking up the target client.
    pub(crate) fn check_agent_enabled(&self, agent: Agent) -> ConfigResult<()> {
        let mut file = self.load()?;
        file.migrate_profiles();
        file.enabled_assignment(agent).map(|_| ())
    }

    /// Builds the client catalog only when each selected supplier has a usable inference key.
    pub(crate) fn harness_profile(&self, agent: Agent) -> ConfigResult<HarnessProfile> {
        let mut file = self.load()?;
        file.migrate_profiles();
        let assignment = file.enabled_assignment(agent)?;
        let mut models = Vec::with_capacity(assignment.selected.len());
        let mut checked = BTreeSet::new();
        for reference in &assignment.selected {
            let saved = file
                .resolve(reference)
                .ok_or("所选模型已不可用，请重新编辑 Agent")?;
            if checked.insert(saved.id) {
                self.inference_key(&file, saved)?;
            }
            let model = saved
                .supplier
                .models
                .iter()
                .find(|model| model.id == reference.id)
                .ok_or("所选模型缺少目录信息，请重新保存供应商")?;
            let selection = saved
                .supplier
                .selected
                .iter()
                .find(|choice| choice.id == reference.id)
                .ok_or("所选模型已不可用，请重新编辑 Agent")?;
            models.push(HarnessModel {
                alias: reference.gateway_alias(agent),
                name: format!("{} / {}", saved.supplier.name, model.name),
                upstream_context: model.upstream_context,
                context_override: selection.context_override,
            });
        }
        if models.is_empty() {
            return Err("请先保存至少一个已选模型");
        }
        Ok(HarnessProfile {
            address: self.gateway()?.settings.validate()?.address(),
            models,
        })
    }

    /// Provisions a local, per-Agent credential; the caller holds the config lock.
    pub(crate) fn ensure_gateway_token(&self, agent: Agent) -> ConfigResult<()> {
        let entry = self.gateway_entry(agent)?;
        match entry.get_secret() {
            Ok(secret) if std::str::from_utf8(&secret).is_ok_and(valid_key) => Ok(()),
            Ok(_) => Err("本地网关凭据格式不正确"),
            Err(keyring::Error::NoEntry) => entry
                .set_secret(Uuid::new_v4().to_string().as_bytes())
                .map_err(|_| "无法保存本地网关凭据"),
            Err(_) => Err("无法读取本地网关凭据"),
        }
    }

    /// Returns only the local credential for the client, never a supplier secret.
    pub(crate) fn gateway_token(&self, agent: Agent) -> ConfigResult<String> {
        read_secret(self.gateway_entry(agent)?)
    }

    /// Keeps gateway credentials outside the supplier credential journal.
    fn gateway_entry(&self, agent: Agent) -> ConfigResult<Arc<keyring::Entry>> {
        let scope = self.gateway_scope()?;
        let id = Uuid::from_u128(match agent {
            Agent::Claude => 1,
            Agent::Gpt => 2,
        });
        self.credential(&scope, id)
    }

    /// Resolves an authenticated request in one snapshot, without trying other models or keys.
    pub(crate) fn gateway_route(&self, agent: Agent, alias: &str) -> ConfigResult<GatewayRoute> {
        let mut file = self.load()?;
        file.migrate_profiles();
        let reference = file
            .enabled_assignment(agent)?
            .selected
            .iter()
            .find(|reference| reference.gateway_alias(agent) == alias)
            .ok_or("请求的模型不在此 Agent 的已选目录中")?;
        let supplier = file.resolve(reference).ok_or("所选供应商模型已不可用")?;
        Ok(GatewayRoute {
            base_url: supplier.supplier.base_url.clone(),
            model: reference.id.clone(),
            secret: self.inference_key(&file, supplier)?,
        })
    }

    /// Enforces the same single readable upstream key at launch and on every request.
    fn inference_key(&self, file: &ConfigFile, supplier: &SavedSupplier) -> ConfigResult<String> {
        let [key] = supplier.key_ids.as_slice() else {
            return Err("转发要求对应供应商恰好配置一把 API 密钥");
        };
        let scope = file.key_scope.as_deref().ok_or("密钥不属于当前配置目录")?;
        read_secret(self.credential(scope, *key)?)
    }

    /// Identifies a gateway by its configuration directory, not merely by its port.
    pub(crate) fn gateway_scope(&self) -> ConfigResult<String> {
        self.key_scope().map(|scope| format!("{scope}.gateway"))
    }

    pub(crate) fn canonical_directory(&self) -> ConfigResult<PathBuf> {
        self.directory
            .canonicalize()
            .map_err(|_| "无法解析 Agent 配置目录")
    }

    pub(crate) fn credential_helper(directory: PathBuf) -> ConfigResult<Self> {
        if !directory.is_absolute() {
            return Err("凭据助手需要绝对配置目录");
        }
        Ok(Self::new(directory, "anew.agents"))
    }

    pub fn panel_config(&self) -> ConfigResult<PanelConfig> {
        let mut file = self.load()?;
        file.migrate_profiles();
        Ok(PanelConfig {
            suppliers: file.suppliers,
            agents: file.assignments,
        })
    }

    /// Uses the same bounded catalog fetch for a new supplier and for an edit.
    pub fn fetch_supplier(
        &self,
        id: Uuid,
        base_url: &str,
        changes: KeyChanges,
        revision: Option<Uuid>,
        deadline: Instant,
    ) -> EditResult<FetchResult> {
        let lookup = |file: &mut ConfigFile| {
            file.migrate_profiles();
            file.supplier(id).map(|old| {
                (
                    old.revision,
                    old.supplier.base_url.clone(),
                    old.key_ids.clone(),
                )
            })
        };
        self.fetch_catalog(base_url, changes, revision, deadline, lookup)
    }

    fn fetch_catalog(
        &self,
        base_url: &str,
        changes: KeyChanges,
        revision: Option<Uuid>,
        deadline: Instant,
        lookup: impl Fn(&mut ConfigFile) -> Option<(Uuid, String, Vec<Uuid>)>,
    ) -> EditResult<FetchResult> {
        let upstream = provider_url(base_url)?;
        if upstream.as_str().len() > MAX_URL_BYTES {
            return Err("Base URL 最多 2048 字节".into());
        }
        let mut file = self.load()?;
        let old = lookup(&mut file);
        check_revision(old.as_ref().map(|old| old.0), revision)?;
        let previous = old.as_ref().map(|old| (old.1.as_str(), old.2.as_slice()));
        let (retained, added) = key_changes(previous, &upstream, changes)?;
        let fetch = PreparedFetch {
            upstream: upstream.to_string(),
            key_scope: file.key_scope,
            retained,
            added,
        };
        let retained = read_keys(&fetch.retained, |id| {
            self.credential(
                fetch.key_scope.as_deref().ok_or("密钥不属于当前配置目录")?,
                id,
            )
        });
        let result = fetch.run_with_keys(retained, deadline);
        check_revision(lookup(&mut self.load()?).map(|old| old.0), revision)?;
        result
    }

    #[cfg(test)]
    fn fetch(
        &self,
        agent: Agent,
        base_url: &str,
        changes: KeyChanges,
        revision: Option<Uuid>,
        deadline: Instant,
    ) -> EditResult<FetchResult> {
        self.fetch_catalog(base_url, changes, revision, deadline, |file| {
            file.index(agent)
                .map(|index| &file.agents[index])
                .map(|old| {
                    (
                        old.revision,
                        old.profile.base_url.clone(),
                        old.key_ids.clone(),
                    )
                })
        })
    }

    #[cfg(test)]
    fn fetch_current(
        &self,
        agent: Agent,
        base_url: &str,
        changes: KeyChanges,
        deadline: Instant,
    ) -> EditResult<FetchResult> {
        let revision = self
            .list()?
            .into_iter()
            .find(|saved| saved.profile.agent == agent)
            .map(|saved| saved.revision);
        self.fetch(agent, base_url, changes, revision, deadline)
    }

    /// Saves one Agent and publishes references before deleting removed credentials.
    #[cfg(test)]
    pub fn save(
        &self,
        mut profile: Profile,
        changes: KeyChanges,
        revision: Option<Uuid>,
    ) -> EditResult<SaveResult> {
        let upstream = provider_url(&profile.base_url)?;
        profile.base_url = upstream.to_string();
        profile.name = profile.name.trim().to_owned();
        validate_profile(&profile)?;
        profile.keep_selected_models();
        validate_edit(&profile)?;
        let _guard = self.lock()?;
        let file = self.load()?;
        let scope = self.key_scope()?;
        let index = file.index(profile.agent);
        let previous = index.map(|index| &file.agents[index]);
        check_revision(previous.map(|old| old.revision), revision)?;
        let (key_ids, added) = key_changes(
            previous.map(|old| (old.profile.base_url.as_str(), old.key_ids.as_slice())),
            &upstream,
            changes,
        )?;
        if !added.is_empty() {
            validate_key_values(
                &read_keys(&key_ids, |id| self.credential(&scope, id)),
                &added,
                true,
            )?;
        }
        let enabled = previous.is_some_and(|old| old.enabled);
        if enabled && added.is_empty() && previous.is_some_and(|old| old.key_ids != key_ids) {
            self.check_available_keys(&scope, &key_ids)?;
        }
        let unchanged = previous
            .filter(|old| old.profile == profile && old.key_ids == key_ids && added.is_empty())
            .cloned();
        let old_ids = previous.map(|old| old.key_ids.clone()).unwrap_or_default();
        self.publish_credentials(
            file,
            scope,
            old_ids,
            key_ids,
            added,
            unchanged,
            |file, key_ids| {
                let saved = SavedProfile {
                    profile,
                    key_ids,
                    enabled,
                    needs_restart: true,
                    revision: Uuid::new_v4(),
                };
                if let Some(index) = index {
                    file.agents[index] = saved.clone();
                } else {
                    file.agents.push(saved.clone());
                }
                saved
            },
        )
    }

    pub fn save_supplier(
        &self,
        id: Uuid,
        mut supplier: Supplier,
        changes: KeyChanges,
        revision: Option<Uuid>,
    ) -> EditResult<SaveResult<SavedSupplier>> {
        let upstream = provider_url(&supplier.base_url)?;
        supplier.base_url = upstream.to_string();
        supplier.name = supplier.name.trim().to_owned();
        validate_supplier(&supplier)?;
        validate_edit_fields(
            &supplier.name,
            &supplier.base_url,
            &supplier.models,
            &supplier.selected,
        )?;
        let selected: BTreeSet<_> = supplier.selected.iter().map(|model| &model.id).collect();
        supplier.models.retain(|model| selected.contains(&model.id));
        let _guard = self.lock()?;
        let mut file = self.load()?;
        file.migrate_profiles();
        let previous = file.supplier(id);
        check_revision(previous.map(|old| old.revision), revision)?;
        if let Some(previous) = previous {
            if let Some(model) = previous
                .supplier
                .selected
                .iter()
                .find(|row| !selected.contains(&row.id) && file.assignment_references(id, &row.id))
            {
                return Err(format!(
                    "模型 {} 仍被 Agent 引用，请先在 Agent 页取消选择后再保存供应商",
                    model.id
                )
                .into());
            }
        }
        let scope = self.key_scope()?;
        let (key_ids, added) = key_changes(
            previous.map(|old| (old.supplier.base_url.as_str(), old.key_ids.as_slice())),
            &upstream,
            changes,
        )?;
        if !added.is_empty() {
            validate_key_values(
                &read_keys(&key_ids, |id| self.credential(&scope, id)),
                &added,
                true,
            )?;
        }
        let old_ids = previous.map(|old| old.key_ids.clone()).unwrap_or_default();
        if added.is_empty()
            && old_ids != key_ids
            && file
                .assignments
                .iter()
                .any(|item| item.enabled && item.selected.iter().any(|row| row.supplier_id == id))
        {
            self.check_available_keys(&scope, &key_ids)?;
        }
        let unchanged = previous
            .filter(|old| old.supplier == supplier && old.key_ids == key_ids && added.is_empty())
            .cloned();
        self.publish_credentials(
            file,
            scope,
            old_ids,
            key_ids,
            added,
            unchanged,
            |file, key_ids| {
                let saved = SavedSupplier {
                    id,
                    supplier,
                    key_ids,
                    revision: Uuid::new_v4(),
                };
                if let Some(old) = file.suppliers.iter_mut().find(|old| old.id == id) {
                    *old = saved.clone();
                } else {
                    file.suppliers.push(saved.clone());
                }
                saved
            },
        )
    }

    /// Removes a supplier and its Agent references atomically before retiring its local keys.
    pub fn remove_supplier(
        &self,
        id: Uuid,
        revision: Uuid,
    ) -> EditResult<SaveResult<Vec<AgentSelection>>> {
        let _guard = self.lock()?;
        let mut file = self.load()?;
        file.migrate_profiles();
        let previous = file.supplier(id);
        check_revision(previous.map(|old| old.revision), Some(revision))?;
        let old_ids = previous
            .expect("revision check requires a matching supplier")
            .key_ids
            .clone();
        self.publish_credentials(
            file,
            self.key_scope()?,
            old_ids,
            Vec::new(),
            Vec::new(),
            None,
            |file, _| {
                file.suppliers.retain(|supplier| supplier.id != id);
                let mut affected = Vec::new();
                for agent in &mut file.assignments {
                    let count = agent.selected.len();
                    agent.selected.retain(|model| model.supplier_id != id);
                    if agent.selected.len() != count {
                        agent.enabled &= !agent.selected.is_empty();
                        agent.revision = Uuid::new_v4();
                        affected.push(agent.clone());
                    }
                }
                affected
            },
        )
    }

    /// Caller holds the config lock. Publish new references before retiring old credentials.
    #[allow(clippy::too_many_arguments)]
    fn publish_credentials<T>(
        &self,
        mut file: ConfigFile,
        scope: String,
        old_ids: Vec<Uuid>,
        mut key_ids: Vec<Uuid>,
        added: Vec<KeyInput>,
        unchanged: Option<T>,
        replace: impl FnOnce(&mut ConfigFile, Vec<Uuid>) -> T,
    ) -> EditResult<SaveResult<T>> {
        let mut journal = self.pending_for_scope(&scope)?;
        journal.check_snapshot(&file)?;
        if let Some(saved) = unchanged {
            return Ok(SaveResult {
                saved,
                warning: None,
                cleanup_pending: !journal.is_empty(),
            });
        }
        let path = self.config_path();
        check_config_path(&path)?;
        check_writable(&path).map_err(config_write_error)?;
        let retired: Vec<_> = old_ids
            .into_iter()
            .filter(|id| !key_ids.contains(id))
            .collect();
        let created: Vec<_> = added
            .into_iter()
            .map(|key| (Uuid::new_v4(), key.secret))
            .collect();
        let changes_credentials = !created.is_empty() || !retired.is_empty();
        if changes_credentials {
            if file.loaded_credentials.is_none() {
                // Identify an empty baseline before any vault entry is created.
                file.key_scope = Some(scope.clone());
                if self.persist(&file)?.is_some() {
                    return Err("无法确认初始配置已落盘，未写入凭据".into());
                }
                file.loaded_credentials = Some(file.credential_snapshot());
            }
            journal.before = file.loaded_credentials.take();
            journal.pending.extend(retired);
            journal.pending.extend(created.iter().map(|(id, _)| *id));
            key_ids.extend(created.iter().map(|(id, _)| *id));
        }
        let saved = replace(&mut file, key_ids);
        if changes_credentials {
            file.key_scope = Some(scope.clone());
            journal.key_scope = scope.clone();
            journal.after = Some(file.credential_snapshot());
            self.write_journal(&journal)?;
            for (id, secret) in created {
                self.credential(&scope, id)?
                    .set_secret(secret.as_bytes())
                    .map_err(|_| "无法写入系统凭据库")?;
            }
        }
        let warning = self.persist(&file)?.map(str::to_owned);
        Ok(SaveResult {
            saved,
            cleanup_pending: warning.is_none() && !journal.is_empty(),
            warning,
        })
    }

    /// Saves Agent model references or availability without changing credential ownership.
    pub fn save_assignment(
        &self,
        agent: Agent,
        selected: Option<Vec<ModelRef>>,
        enabled: Option<bool>,
        revision: Option<Uuid>,
    ) -> EditResult<SaveResult<AgentSelection>> {
        let _guard = self.lock()?;
        let mut file = self.load()?;
        file.migrate_profiles();
        let previous = file.assignment(agent);
        check_revision(previous.map(|old| old.revision), revision)?;
        let mut saved = previous.cloned().unwrap_or(AgentSelection {
            agent,
            enabled: false,
            selected: Vec::new(),
            revision: Uuid::nil(),
        });
        if let Some(selected) = selected {
            if selected.len() > MAX_SELECTED {
                return Err("每个 Agent 最多选择 64 个模型".into());
            }
            if selected.iter().collect::<BTreeSet<_>>().len() != selected.len() {
                return Err("模型引用不能重复".into());
            }
            for reference in &selected {
                file.resolve(reference)
                    .ok_or("所选模型已不可用，请调整选择")?;
            }
            saved.selected = selected;
            if saved.selected.is_empty() {
                saved.enabled = false;
            }
        }
        if let Some(enabled) = enabled {
            if previous.is_none() {
                return Err("请先保存 Agent 配置".into());
            }
            saved.enabled = enabled;
        }
        if saved.enabled {
            if saved.selected.is_empty() {
                return Err("请先为 Agent 选择模型".into());
            }
            let scope = self.key_scope()?;
            for id in saved
                .selected
                .iter()
                .map(|model| model.supplier_id)
                .collect::<BTreeSet<_>>()
            {
                let supplier = file.supplier(id).ok_or("所选供应商已不可用，请调整选择")?;
                self.check_available_keys(&scope, &supplier.key_ids)?;
            }
            if saved
                .selected
                .iter()
                .any(|model| file.resolve(model).is_none())
            {
                return Err("所选模型已不可用，请调整选择".into());
            }
        }
        let warning = if previous
            .is_some_and(|old| old.enabled == saved.enabled && old.selected == saved.selected)
        {
            None
        } else {
            saved.revision = Uuid::new_v4();
            if let Some(old) = file.assignments.iter_mut().find(|old| old.agent == agent) {
                *old = saved.clone();
            } else {
                file.assignments.push(saved.clone());
            }
            self.persist(&file)?.map(str::to_owned)
        };
        Ok(SaveResult {
            saved,
            // Retry cleanup after availability is confirmed, without making the save depend on the journal.
            cleanup_pending: enabled.is_some() && warning.is_none(),
            warning,
        })
    }

    /// Updates availability and marks an actual change as pending application.
    #[cfg(test)]
    pub fn set_enabled(
        &self,
        agent: Agent,
        enabled: bool,
        revision: Option<Uuid>,
    ) -> EditResult<SaveResult> {
        let _guard = self.lock()?;
        let mut file = self.load()?;
        let index = file.index(agent).ok_or("请先保存 Agent 配置")?;
        check_revision(Some(file.agents[index].revision), revision)?;
        let item = &mut file.agents[index];
        if enabled {
            self.check_available_keys(&self.key_scope()?, &item.key_ids)?;
        }
        let warning = if item.enabled != enabled {
            item.enabled = enabled;
            item.needs_restart = true;
            item.revision = Uuid::new_v4();
            self.persist(&file)?.map(str::to_owned)
        } else {
            None
        };
        Ok(SaveResult {
            saved: file.agents.swap_remove(index),
            cleanup_pending: warning.is_none(),
            warning,
        })
    }

    fn check_available_keys(&self, scope: &str, ids: &[Uuid]) -> ConfigResult<()> {
        if ids.is_empty() {
            return Err("请先保存当前目录的 API 密钥");
        }
        let mut unavailable = false;
        for &id in ids {
            match self.credential(scope, id)?.get_secret() {
                Ok(secret)
                    if std::str::from_utf8(&secret).is_ok_and(|value| valid_key(value.trim())) =>
                {
                    return Ok(());
                }
                Err(keyring::Error::NoEntry) => {}
                _ => unavailable = true,
            }
        }
        Err(if unavailable {
            "无法读取或验证系统凭据，请检查凭据库"
        } else {
            "已保存的密钥不在系统凭据库中，请重新输入"
        })
    }

    /// Serializes read-modify-write and credential staging across panel instances.
    pub(crate) fn lock(&self) -> ConfigResult<File> {
        let file = self.open_config_lock()?;
        file.lock().map_err(|_| "无法锁定 Agent 配置")?;
        Ok(file)
    }

    /// Opens the shared configuration lock file without waiting for a lock.
    fn open_config_lock(&self) -> ConfigResult<File> {
        let error = "无法锁定配置";
        #[cfg(target_os = "macos")]
        create_config_directory(&self.directory).map_err(|_| error)?;
        #[cfg(not(target_os = "macos"))]
        fs::create_dir_all(&self.directory).map_err(|_| error)?;
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.directory.join("agents.lock"))
            .map_err(|_| error)
    }

    /// Namespaces vault entries by the canonical directory, not a value copied with the JSON.
    fn key_scope(&self) -> ConfigResult<String> {
        let path = self
            .directory
            .canonicalize()
            .map_err(|_| "无法解析配置目录")?;
        #[cfg(windows)]
        let digest = {
            use std::os::windows::ffi::OsStrExt;
            let bytes: Vec<_> = path
                .as_os_str()
                .encode_wide()
                .flat_map(u16::to_le_bytes)
                .collect();
            ring::digest::digest(&ring::digest::SHA256, &bytes)
        };
        #[cfg(not(windows))]
        let digest =
            ring::digest::digest(&ring::digest::SHA256, path.as_os_str().as_encoded_bytes());
        let hex = digest
            .as_ref()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        Ok(format!("{}.v2.{hex}", self.credential_service))
    }

    fn journal_path(&self) -> PathBuf {
        self.directory.join("agents-credentials.json")
    }

    fn pending_for_scope(&self, scope: &str) -> ConfigResult<CredentialJournal> {
        let path = self.journal_path();
        check_config_path(&path)?;
        let file = match File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(CredentialJournal::default());
            }
            Err(_) => return Err("无法读取凭据事务记录"),
        };
        let journal: CredentialJournal = serde_json::from_reader(BufReader::new(file))
            .map_err(|_| "凭据事务记录损坏，未改动系统凭据")?;
        Ok(if journal.key_scope == scope {
            journal
        } else {
            CredentialJournal::default()
        })
    }

    fn write_journal(&self, journal: &CredentialJournal) -> ConfigResult<()> {
        let path = self.journal_path();
        check_config_path(&path)?;
        match self.write_config(journal, &path) {
            Ok(None) => Ok(()),
            _ => Err("无法确认凭据事务记录已落盘"),
        }
    }

    /// Retry only against a known durable snapshot, in a bounded worker process.
    pub fn recover(&self) -> ConfigResult<()> {
        if !self
            .journal_path()
            .try_exists()
            .map_err(|_| "无法检查凭据事务记录")?
        {
            return Ok(());
        }
        let _guard = self.lock()?;
        let scope = self.key_scope()?;
        let mut journal = self.pending_for_scope(&scope)?;
        if journal.is_empty() {
            return Ok(());
        }
        let file = self.load()?;
        journal.check_snapshot(&file)?;
        confirm_snapshot(&self.config_path()).map_err(|_| "无法确认配置已落盘，未清理系统凭据")?;
        let live = file.credential_snapshot().references;
        journal
            .pending
            .retain(|&id| !live.contains(&id) && self.delete_key(&scope, id).is_err());
        self.write_journal(&journal)?;
        if !journal.is_empty() {
            return Err("未能清理部分系统凭据，事务记录已保留");
        }
        Ok(())
    }

    fn delete_key(&self, scope: &str, id: Uuid) -> ConfigResult<()> {
        #[cfg(target_os = "macos")]
        {
            #[cfg(test)]
            if self.test_vault.is_some() {
                return delete_entry(self.credential(scope, id)?);
            }
            delete_macos_key(scope, id)
        }
        #[cfg(not(target_os = "macos"))]
        delete_entry(self.credential(scope, id)?)
    }

    /// Loads the complete JSON file; only a genuinely missing file is empty.
    fn load(&self) -> ConfigResult<ConfigFile> {
        let path = self.config_path();
        check_config_path(&path)?;
        let file = match File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(ConfigFile::default());
            }
            Err(_) => return Err("无法读取 Agent 配置"),
        };
        let mut config: ConfigFile =
            serde_json::from_reader(BufReader::new(file)).map_err(|_| "Agent 配置格式不正确")?;
        config.loaded_credentials = Some(config.credential_snapshot());
        let mut agents = BTreeSet::new();
        let mut keys = BTreeSet::new();
        let scope_matches = match &config.key_scope {
            Some(scope) => self.key_scope()? == *scope,
            None => false,
        };
        for saved in &mut config.agents {
            if !agents.insert(saved.profile.agent) {
                return Err("Agent 配置包含重复的 Agent");
            }
            if saved.key_ids.iter().any(|id| !keys.insert(*id)) {
                return Err("Agent 配置包含重复的密钥引用");
            }
            // Legacy versions saved the whole catalog. Only selected metadata is configuration.
            saved.profile.keep_selected_models();
            validate_profile(&saved.profile)?;
            if !scope_matches {
                saved.key_ids.clear();
                // Never show an imported provider as usable without its local credentials.
                saved.needs_restart |= saved.enabled;
                saved.enabled = false;
            }
        }
        if !config.agents.is_empty()
            && (!config.suppliers.is_empty() || !config.assignments.is_empty())
        {
            return Err("配置混用了新版和旧版格式");
        }
        let mut suppliers = BTreeSet::new();
        for saved in &mut config.suppliers {
            if !suppliers.insert(saved.id) || saved.key_ids.iter().any(|id| !keys.insert(*id)) {
                return Err("供应商配置包含重复的供应商或密钥引用");
            }
            validate_supplier(&saved.supplier)?;
            if !scope_matches {
                saved.key_ids.clear();
            }
        }
        for item in &mut config.assignments {
            if !agents.insert(item.agent)
                || item.selected.iter().collect::<BTreeSet<_>>().len() != item.selected.len()
            {
                return Err("Agent 配置包含重复的 Agent 或模型引用");
            }
            if !scope_matches {
                item.enabled = false;
            }
        }
        if !scope_matches {
            config.key_scope = None;
        }
        Ok(config)
    }

    /// Publishes the replacement. Only an error before publication permits key rollback.
    fn persist(&self, config: &ConfigFile) -> ConfigResult<Option<&'static str>> {
        let path = self.config_path();
        check_config_path(&path)?;
        let serialized = config.serialized_for_write()?;
        self.write_config(&serialized, &path)
            .map_err(config_write_error)
    }

    fn write_config(
        &self,
        config: &impl Serialize,
        path: &std::path::Path,
    ) -> io::Result<Option<&'static str>> {
        use io::Write;
        check_writable(path)?;
        #[cfg(not(windows))]
        let mut file = tempfile::NamedTempFile::new_in(&self.directory)?;
        #[cfg(windows)]
        let mut file = tempfile::Builder::new().make_in(&self.directory, |path| {
            OpenOptions::new().write(true).create_new(true).open(path)
        })?;
        serde_json::to_writer_pretty(file.as_file_mut(), config)?;
        file.as_file_mut().write_all(b"\n")?;
        file.as_file().sync_all()?;
        publish_config(file, path)
    }

    /// Resolves the single file shared by both Agent records.
    fn config_path(&self) -> PathBuf {
        self.directory.join("agents.json")
    }

    /// Opens exactly one OS-owned API key by its public, opaque reference.
    fn credential(&self, scope: &str, id: Uuid) -> ConfigResult<Arc<keyring::Entry>> {
        #[cfg(test)]
        if let Some(vault) = &self.test_vault {
            return Ok(Arc::clone(
                vault
                    .lock()
                    .unwrap()
                    .entry((scope.to_owned(), id))
                    .or_insert_with(|| {
                        let item = keyring::mock::default_credential_builder()
                            .build(None, scope, &id.to_string())
                            .unwrap();
                        Arc::new(keyring::Entry::new_with_credential(item))
                    }),
            ));
        }
        os_credential(scope, id)
    }

    #[cfg(test)]
    fn read_key(&self, id: Uuid) -> ConfigResult<String> {
        read_secret(self.credential(&self.key_scope()?, id)?)
    }
}

fn os_credential(scope: &str, id: Uuid) -> ConfigResult<Arc<keyring::Entry>> {
    keyring::Entry::new(scope, &id.to_string())
        .map(Arc::new)
        .map_err(|_| "无法访问系统凭据库")
}

fn read_secret(entry: Arc<keyring::Entry>) -> ConfigResult<String> {
    let bytes = entry.get_secret().map_err(|_| "无法读取已保存的密钥")?;
    let value = String::from_utf8(bytes).map_err(|_| "系统凭据格式不正确")?;
    if !valid_key(value.trim()) {
        return Err("系统凭据格式不正确");
    }
    Ok(value)
}

fn read_keys(
    ids: &[Uuid],
    mut entry: impl FnMut(Uuid) -> ConfigResult<Arc<keyring::Entry>>,
) -> Vec<(Uuid, ConfigResult<String>)> {
    ids.iter()
        .map(|&id| (id, entry(id).and_then(read_secret)))
        .collect()
}

fn config_write_error(error: io::Error) -> &'static str {
    match error.kind() {
        io::ErrorKind::PermissionDenied => "无法保存 Agent 配置：文件或目录没有写入权限",
        _ => "无法写入本地 Agent 配置文件",
    }
}

pub(crate) fn check_writable(path: &std::path::Path) -> io::Result<()> {
    // An atomic replacement could overwrite a read-only file if the directory is writable.
    match OpenOptions::new().write(true).open(path) {
        Ok(file) if file.metadata()?.permissions().readonly() => {
            Err(io::ErrorKind::PermissionDenied.into())
        }
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

#[cfg(any(not(target_os = "macos"), test))]
fn delete_entry(entry: Arc<keyring::Entry>) -> ConfigResult<()> {
    match entry.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(_) => Err("未能清理系统凭据"),
    }
}

#[cfg(target_os = "macos")]
fn delete_macos_key(scope: &str, id: Uuid) -> ConfigResult<()> {
    use core_foundation::base::TCFType;
    use security_framework::os::macos::keychain::{SecKeychain, SecPreferencesDomain};
    use security_framework_sys::keychain_item::SecKeychainItemDelete;

    const ITEM_NOT_FOUND: i32 = -25300;
    let keychain = SecKeychain::default_for_domain(SecPreferencesDomain::User)
        .map_err(|_| "无法访问系统凭据库")?;
    match keychain.find_generic_password(scope, &id.to_string()) {
        Ok((password, item)) => {
            drop(password);
            // Read the OSStatus that keyring's deletion wrapper discards. The item owns the reference.
            match unsafe { SecKeychainItemDelete(item.as_concrete_TypeRef()) } {
                0 | ITEM_NOT_FOUND => Ok(()),
                _ => Err("未能清理系统凭据"),
            }
        }
        Err(error) if error.code() == ITEM_NOT_FOUND => Ok(()),
        Err(_) => Err("未能清理系统凭据"),
    }
}

fn confirm_snapshot(path: &std::path::Path) -> io::Result<()> {
    let file = OpenOptions::new().write(true).open(path)?;
    #[cfg(windows)]
    return file.sync_all();
    #[cfg(not(windows))]
    sync_replacement(
        &File::open(path.parent().expect("configuration parent"))?,
        &file,
    )
}

#[cfg(target_os = "macos")]
fn create_config_directory(path: &std::path::Path) -> io::Result<()> {
    match fs::metadata(path) {
        Ok(metadata) if metadata.is_dir() => return Ok(()),
        Ok(_) => return Err(io::ErrorKind::NotADirectory.into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let parent = path.parent().ok_or(io::ErrorKind::NotFound)?;
    create_config_directory(parent)?;
    let parent = File::open(parent)?;
    match fs::create_dir(path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists && path.is_dir() => {}
        Err(error) => return Err(error),
    }
    // Persist only the directory entry created here, not unrelated ancestors.
    sync_directory(&parent)
}

fn check_config_path(path: &std::path::Path) -> ConfigResult<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err("Agent 配置文件不能是符号链接"),
        Ok(metadata) if metadata.is_file() => Ok(()),
        Ok(_) => Err("Agent 配置必须是普通文件"),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err("无法检查 Agent 配置文件"),
    }
}

#[cfg(not(windows))]
pub(crate) fn publish_config(
    file: tempfile::NamedTempFile,
    path: &std::path::Path,
) -> io::Result<Option<&'static str>> {
    let directory = File::open(path.parent().expect("config file has a parent"))?;
    let file = file.persist(path)?;
    // A failed sync cannot undo a visible rename. Keep both sets of keys if durability is unknown.
    Ok(sync_replacement(&directory, &file)
        .err()
        .map(|_| "未能确认配置已落盘，旧密钥未清理"))
}

#[cfg(target_os = "macos")]
fn sync_replacement(directory: &File, file: &File) -> io::Result<()> {
    // Drain directory metadata first, then flush the volume's hardware cache via the new file.
    sync_directory(directory)?;
    file.sync_all()
}

#[cfg(target_os = "macos")]
fn sync_directory(directory: &File) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    // SAFETY: directory owns the descriptor until fsync returns.
    if unsafe { libc::fsync(directory.as_raw_fd()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(any(windows, target_os = "macos")))]
fn sync_replacement(directory: &File, _file: &File) -> io::Result<()> {
    directory.sync_all()
}

#[cfg(windows)]
pub(crate) fn publish_config(
    file: tempfile::NamedTempFile,
    path: &std::path::Path,
) -> io::Result<Option<&'static str>> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    };

    let wide = |path: &std::path::Path| {
        path.as_os_str()
            .encode_wide()
            .chain([0])
            .collect::<Vec<_>>()
    };
    let parent = path
        .parent()
        .expect("configuration parent")
        .canonicalize()?;
    let from = wide(&parent.join(file.path().file_name().expect("temporary filename")));
    let to = wide(&parent.join(path.file_name().expect("configuration filename")));
    // The names are NUL-terminated and the temporary file is on the same volume as the destination.
    let moved = unsafe {
        MoveFileExW(
            from.as_ptr(),
            to.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if moved == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(None)
}

/// Resolves an edit against the full provider URL before any credential access.
fn key_changes(
    previous: Option<(&str, &[Uuid])>,
    upstream: &Url,
    changes: KeyChanges,
) -> ConfigResult<(Vec<Uuid>, Vec<KeyInput>)> {
    let reusable = previous
        .and_then(|(base_url, _)| provider_url(base_url).ok())
        .is_some_and(|saved| saved == *upstream);
    let known = previous
        .filter(|_| reusable)
        .map(|(_, ids)| ids)
        .unwrap_or_default();
    let removals: BTreeSet<_> = changes.remove.into_iter().collect();
    if changes.add.len() > MAX_KEYS {
        return Err("每个供应商最多保存 16 把密钥");
    }
    if removals.iter().any(|id| !known.contains(id)) {
        return Err("密钥列表已变化，请重新加载配置");
    }
    let retained: Vec<_> = known
        .iter()
        .copied()
        .filter(|id| !removals.contains(id))
        .collect();
    let mut ids: BTreeSet<_> = known.iter().copied().collect();
    let mut added = Vec::new();
    for mut key in changes.add {
        key.secret = key.secret.trim().to_owned();
        if !ids.insert(key.id) || !valid_key(&key.secret) {
            return Err("密钥行重复，或密钥为空、过长、包含空白字符");
        }
        added.push(key);
    }
    if retained.len() + added.len() > MAX_KEYS {
        return Err("每个供应商最多保存 16 把密钥");
    }
    if retained.is_empty() && added.is_empty() {
        return Err("请添加至少一把密钥");
    }
    Ok((retained, added))
}

fn valid_key(secret: &str) -> bool {
    !secret.is_empty()
        && secret.len() <= MAX_KEY_BYTES
        && secret.bytes().all(|byte| byte.is_ascii_graphic())
}

/// Save requires all retained keys to be readable when checking a new key for duplicates.
/// Fetch can report an unreadable key on its own row and still try the other keys.
fn validate_key_values(
    retained: &[(Uuid, ConfigResult<String>)],
    added: &[KeyInput],
    saving: bool,
) -> EditResult<()> {
    let mut seen = BTreeSet::new();
    for (id, secret) in retained {
        match secret {
            Ok(secret) if !seen.insert(secret.trim()) => {
                return Err(EditError {
                    error: "这把密钥已存在".into(),
                    key: Some(*id),
                    conflict: false,
                });
            }
            Err(error) if saving => {
                return Err(EditError {
                    error: (*error).into(),
                    key: Some(*id),
                    conflict: false,
                });
            }
            _ => {}
        }
    }
    for key in added {
        if !seen.insert(key.secret.as_str()) {
            return Err(EditError {
                error: "这把密钥已存在".into(),
                key: Some(key.id),
                conflict: false,
            });
        }
    }
    Ok(())
}

/// Resolves anew's configuration directory using an absolute XDG override or the home directory.
pub fn profile_directory() -> ConfigResult<PathBuf> {
    if let Some(root) = env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
    {
        return Ok(root.join("anew"));
    }
    let dirs = directories::BaseDirs::new().ok_or("无法定位应用配置目录")?;
    Ok(dirs.home_dir().join(".config").join("anew"))
}

/// Validate stored structure separately from limits on new edits. Older legitimate
/// selections remain editable without weakening the rules for a new save.
fn validate_profile(profile: &Profile) -> ConfigResult<()> {
    validate_config_fields(
        &profile.name,
        &profile.base_url,
        &profile.models,
        &profile.selected,
    )
}

fn validate_supplier(supplier: &Supplier) -> ConfigResult<()> {
    validate_config_fields(
        &supplier.name,
        &supplier.base_url,
        &supplier.models,
        &supplier.selected,
    )
}

fn validate_config_fields(
    name: &str,
    base_url: &str,
    models: &[Model],
    selections: &[Selection],
) -> ConfigResult<()> {
    if name.trim().is_empty() {
        return Err("请输入名称");
    }
    provider_url(base_url)?;
    let catalog: BTreeSet<_> = models.iter().map(|model| &model.id).collect();
    if catalog.len() != models.len() || catalog.iter().any(|id| id.trim().is_empty()) {
        return Err("模型列表包含重复或无效的 ID");
    }
    let mut selected = BTreeSet::new();
    for model in selections {
        if model
            .compact_percent
            .is_some_and(|percent| !(1..=100).contains(&percent))
        {
            return Err("自动压缩触发阈值必须是 1 到 100 的整数百分比");
        }
        if !catalog.contains(&model.id)
            || !selected.insert(&model.id)
            || model.context_override == Some(0)
        {
            return Err("所选模型或上下文大小无效");
        }
    }
    Ok(())
}

#[cfg(test)]
fn validate_edit(profile: &Profile) -> ConfigResult<()> {
    validate_edit_fields(
        &profile.name,
        &profile.base_url,
        &profile.models,
        &profile.selected,
    )
}

fn validate_edit_fields(
    name: &str,
    base_url: &str,
    models: &[Model],
    selected: &[Selection],
) -> ConfigResult<()> {
    if name.len() > MAX_NAME_BYTES {
        return Err("名称最多 256 字节");
    }
    if base_url.len() > MAX_URL_BYTES {
        return Err("Base URL 最多 2048 字节");
    }
    if selected.len() > MAX_SELECTED {
        return Err("每个供应商最多选择 64 个模型，请取消多余选择");
    }
    if models.iter().any(|model| !valid_model(model))
        || selected
            .iter()
            .any(|row| row.context_override.is_some_and(|size| size > MAX_CONTEXT))
    {
        return Err("所选模型的元数据或上下文超过限制，请取消选择或调整上下文后重试");
    }
    Ok(())
}

fn valid_model(model: &Model) -> bool {
    !model.id.trim().is_empty()
        && model.id.len() <= MAX_MODEL_FIELD_BYTES
        && !model.name.trim().is_empty()
        && model.name.len() <= MAX_MODEL_FIELD_BYTES
        && model
            .upstream_context
            .is_none_or(|size| size > 0 && size <= MAX_CONTEXT)
}

#[derive(Deserialize)]
struct ModelPage {
    data: Vec<serde_json::Value>,
    #[serde(default)]
    has_more: bool,
    last_id: Option<String>,
}

#[derive(Deserialize)]
struct UpstreamModel {
    id: String,
    display_name: Option<String>,
    name: Option<String>,
    context_window: Option<u64>,
    context_length: Option<u64>,
    max_input_tokens: Option<u64>,
}

/// Defines the canonical provider identity shared by persistence and credential lookup.
pub(crate) fn provider_url(base_url: &str) -> ConfigResult<Url> {
    let mut url = Url::parse(base_url.trim()).map_err(|_| "Base URL 无效")?;
    let local = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    if (url.scheme() != "https" && !(url.scheme() == "http" && local))
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err("Base URL 必须使用 HTTPS（本机可用 HTTP），且不能包含凭据、查询参数或片段");
    }
    let path = url.path().trim_end_matches('/');
    let path = if path.is_empty() { "/v1" } else { path }.to_owned();
    url.set_path(&path);
    Ok(url)
}

/// Builds the shared provider transport without redirects or a proxy for local upstreams.
pub(crate) fn provider_client(upstream: &Url) -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        .max_redirects(0)
        .http_status_as_error(false);
    let local = matches!(
        upstream.host_str(),
        Some("localhost" | "127.0.0.1" | "[::1]")
    );
    let config = if local { config.proxy(None) } else { config };
    config.build().into()
}

/// Lists models with each key and merges successful results by their exact upstream ID.
fn fetch_models(
    upstream: &Url,
    keys: impl IntoIterator<Item = (Uuid, ConfigResult<String>)>,
    deadline: Instant,
) -> ConfigResult<FetchResult> {
    let mut byte_budget = MAX_CATALOG_BYTES;
    let client = provider_client(upstream);
    let mut endpoint = upstream.clone();
    endpoint
        .path_segments_mut()
        .expect("validated provider URL")
        .push("models");
    let mut models = BTreeMap::new();
    let mut failures = Vec::new();
    let mut successful_keys = 0;
    for (key, secret) in keys {
        let mut invalid = 0;
        let mut found = false;
        let result = secret.and_then(|secret| {
            fetch_for_key(
                &client,
                &endpoint,
                &secret,
                deadline,
                &mut byte_budget,
                |row| {
                    if let Some(model) = decode_model(row) {
                        found = true;
                        merge_model(&mut models, model);
                        if models.len() > MAX_CATALOG_MODELS {
                            return Err(CATALOG_LIMIT);
                        }
                    } else {
                        invalid += 1;
                    }
                    Ok(())
                },
            )
        });
        if matches!(result, Err(CATALOG_LIMIT)) {
            return Err(CATALOG_LIMIT);
        }
        if found || (result.is_ok() && invalid == 0) {
            successful_keys += 1;
        }
        let invalid_reason =
            (invalid > 0).then(|| format!("上游返回 {invalid} 条无效模型，目录不完整"));
        let reason = match (result, invalid_reason) {
            (Ok(()), reason) => reason,
            (Err(error), None) => Some(error.to_owned()),
            (Err(error), Some(invalid)) => Some(format!("{error}；{invalid}")),
        };
        if let Some(reason) = reason {
            failures.push(KeyFailure { key, reason });
        }
    }
    Ok(FetchResult {
        models: models.into_values().collect(),
        failures,
        successful_keys,
    })
}

const CATALOG_LIMIT: &str = "模型目录超过上限，请缩小供应商目录后再获取";

fn merge_model(models: &mut BTreeMap<String, Model>, model: Model) {
    models
        .entry(model.id.clone())
        .and_modify(|existing| {
            existing.upstream_context = match (existing.upstream_context, model.upstream_context) {
                (Some(first), Some(second)) => Some(first.min(second)),
                (first, second) => first.or(second),
            };
            if existing.name == existing.id {
                existing.name.clone_from(&model.name);
            }
        })
        .or_insert(model);
}

fn decode_model(row: serde_json::Value) -> Option<Model> {
    let model = serde_json::from_value::<UpstreamModel>(row).ok()?;
    let upstream_context = [
        model.context_window,
        model.context_length,
        model.max_input_tokens,
    ]
    .into_iter()
    .flatten()
    .find(|&size| size > 0);
    let name = model
        .display_name
        .or(model.name)
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| model.id.clone());
    let model = Model {
        id: model.id,
        name,
        upstream_context,
    };
    valid_model(&model).then_some(model)
}

/// Uses Bearer authentication and follows pagination advertised by the model list.
fn fetch_for_key(
    client: &ureq::Agent,
    endpoint: &Url,
    key: &str,
    deadline: Instant,
    byte_budget: &mut usize,
    mut accept_model: impl FnMut(serde_json::Value) -> ConfigResult<()>,
) -> ConfigResult<()> {
    const TIMEOUT: &str = "获取模型超时";
    let mut url = endpoint.clone();
    let mut cursors = BTreeSet::new();
    for _ in 0..25 {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(TIMEOUT);
        }
        let request = client
            .get(url.as_str())
            .config()
            .timeout_global(Some(remaining.min(Duration::from_secs(15))))
            .build()
            .header("Authorization", format!("Bearer {key}"));
        let mut response = request.call().map_err(|error| match error {
            ureq::Error::Timeout(_) => TIMEOUT,
            _ => "无法连接模型列表接口",
        })?;
        if !response.status().is_success() {
            return Err(match response.status().as_u16() {
                401 | 403 => "上游拒绝这把密钥",
                429 => "上游限制了请求频率",
                _ => "上游模型列表请求失败",
            });
        }
        use io::Read;
        let mut reader = response.body_mut().as_reader();
        let mut body = Vec::new();
        let mut chunk = [0; 8192];
        loop {
            let count =
                reader
                    .read(&mut chunk)
                    .map_err(|error| match ureq::Error::from(error) {
                        ureq::Error::Timeout(_) => TIMEOUT,
                        _ => "无法读取上游模型列表",
                    })?;
            if count == 0 {
                break;
            }
            *byte_budget = byte_budget.checked_sub(count).ok_or(CATALOG_LIMIT)?;
            if body.len() + count > 4 * 1024 * 1024 {
                return Err(CATALOG_LIMIT);
            }
            body.extend_from_slice(&chunk[..count]);
        }
        let page: ModelPage =
            serde_json::from_slice(&body).map_err(|_| "上游模型列表格式不正确")?;
        for row in page.data {
            accept_model(row)?;
        }
        if !page.has_more {
            return Ok(());
        }
        let cursor = page
            .last_id
            .filter(|id| !id.is_empty() && cursors.insert(id.clone()))
            .ok_or("上游分页游标无效")?;
        url.query_pairs_mut()
            .clear()
            .append_pair("after_id", &cursor);
    }
    Err("上游模型列表分页过多")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tiny_http::{Header, Response, Server};

    /// Exercises two successful keys with overlapping IDs, plus one rejected key.
    #[test]
    fn combines_key_catalogs_without_leaking_failed_credentials() {
        let server = Server::http("127.0.0.1:0").unwrap();
        let base = format!("http://{}/v1", server.server_addr());
        let worker = std::thread::spawn(move || {
            for (key, status, body) in [
                (
                    "first",
                    200,
                    r#"{"data":[{"id":"shared","context_window":200000}]}"#,
                ),
                (
                    "second",
                    200,
                    r#"{"data":[{"id":"shared","name":"Shared","context_length":128000},{"id":"unknown"}]}"#,
                ),
                ("failure", 401, r#"{"error":"failure"}"#),
            ] {
                let request = server
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap()
                    .unwrap();
                assert_eq!(request.url(), "/v1/models");
                assert!(
                    request
                        .headers()
                        .iter()
                        .any(|entry| entry.field.equiv("Authorization")
                            && entry.value.as_str() == format!("Bearer {key}"))
                );
                request
                    .respond(
                        Response::from_string(body)
                            .with_status_code(status)
                            .with_header(
                                Header::from_bytes("Content-Type", "application/json").unwrap(),
                            ),
                    )
                    .unwrap();
            }
        });
        let endpoint = provider_url(&base).unwrap();
        assert!(provider_client(&endpoint).config().proxy().is_none());
        let rejected_id = Uuid::new_v4();
        let result = fetch_models(
            &endpoint,
            [
                (Uuid::new_v4(), Ok("first".into())),
                (Uuid::new_v4(), Ok("second".into())),
                (rejected_id, Ok("failure".into())),
            ],
            Instant::now() + Duration::from_secs(5),
        )
        .unwrap();
        worker.join().unwrap();
        assert_eq!(result.models.len(), 2);
        assert_eq!(result.models[0].name, "Shared");
        assert_eq!(result.models[0].upstream_context, Some(128_000));
        assert_eq!(result.models[1].upstream_context, None);
        assert_eq!(result.successful_keys, 2);
        assert_eq!(result.failures[0].key, rejected_id);
        assert!(
            !serde_json::to_string(&result)
                .unwrap()
                .contains("\"failure\"")
        );
    }

    /// Checks Bearer auth on every page and failure redaction when all keys fail.
    #[test]
    fn follows_model_pages_with_bearer_and_reports_total_failure() {
        let server = Server::http("127.0.0.1:0").unwrap();
        let base = format!("http://{}", server.server_addr());
        let worker = std::thread::spawn(move || {
            for (path, key, status, body) in [
                (
                    "/v1/models",
                    "demo",
                    200,
                    r#"{"data":[{"id":"a","display_name":"First","max_input_tokens":200000}],"has_more":true,"last_id":"a"}"#,
                ),
                (
                    "/v1/models?after_id=a",
                    "demo",
                    200,
                    r#"{"data":[{"id":"b","display_name":"Second"}],"has_more":false}"#,
                ),
                ("/v1/models", "bad", 429, "sensitive response"),
            ] {
                let request = server
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap()
                    .unwrap();
                assert_eq!(request.url(), path);
                assert!(
                    request
                        .headers()
                        .iter()
                        .any(|entry| entry.field.equiv("Authorization")
                            && entry.value.as_str() == format!("Bearer {key}"))
                );
                assert!(request.headers().iter().all(|entry| {
                    !entry.field.equiv("x-api-key") && !entry.field.equiv("anthropic-version")
                }));
                request
                    .respond(Response::from_string(body).with_status_code(status))
                    .unwrap();
            }
        });
        let endpoint = provider_url(&base).unwrap();
        assert!(provider_client(&endpoint).config().proxy().is_none());
        let models = fetch_models(
            &endpoint,
            [(Uuid::new_v4(), Ok("demo".into()))],
            Instant::now() + Duration::from_secs(5),
        )
        .unwrap()
        .models;
        let failed = fetch_models(
            &endpoint,
            [(Uuid::new_v4(), Ok("bad".into()))],
            Instant::now() + Duration::from_secs(5),
        )
        .unwrap();
        worker.join().unwrap();
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].upstream_context, Some(200_000));
        assert!(failed.models.is_empty());
        assert_eq!(failed.successful_keys, 0);
        assert_eq!(failed.failures.len(), 1);
        assert!(
            !serde_json::to_string(&failed)
                .unwrap()
                .contains("sensitive response")
        );
    }

    #[test]
    fn keeps_conservative_model_metadata_when_a_later_page_fails() {
        let server = Server::http("127.0.0.1:0").unwrap();
        let upstream = provider_url(&format!("http://{}", server.server_addr())).unwrap();
        let fixture = std::thread::spawn(move || {
            for (path, status, body) in [
                (
                    "/v1/models",
                    200,
                    r#"{"data":[{"id":"a","display_name":"First","context_window":128000}],"has_more":true,"last_id":"a"}"#,
                ),
                (
                    "/v1/models?after_id=a",
                    200,
                    r#"{"data":[{"id":"a","context_window":200000},{"id":"b"}],"has_more":true,"last_id":"b"}"#,
                ),
                ("/v1/models?after_id=b", 429, ""),
            ] {
                let call = server
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap()
                    .unwrap();
                assert_eq!(call.url(), path);
                call.respond(Response::from_string(body).with_status_code(status))
                    .unwrap();
            }
        });
        let id = Uuid::new_v4();
        let result = fetch_models(
            &upstream,
            [(id, Ok("fixture-key".into()))],
            Instant::now() + Duration::from_secs(5),
        )
        .unwrap();
        fixture.join().unwrap();
        assert_eq!(result.successful_keys, 1);
        assert_eq!(result.models.len(), 2);
        assert_eq!(result.models[0].name, "First");
        assert_eq!(result.models[0].upstream_context, Some(128_000));
        assert_eq!(result.failures[0].key, id);
        assert!(result.failures[0].reason.contains("限制了请求频率"));
    }

    #[test]
    fn limits_the_merged_catalog_across_keys() {
        let server = Server::http("127.0.0.1:0").unwrap();
        let upstream = provider_url(&format!("http://{}", server.server_addr())).unwrap();
        let worker = std::thread::spawn(move || {
            for part in 0..2 {
                let data: Vec<_> = (0..=(MAX_CATALOG_MODELS / 2))
                    .map(|index| serde_json::json!({"id": format!("{part}-{index}")}))
                    .collect();
                let call = server
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap()
                    .unwrap();
                call.respond(Response::from_string(
                    serde_json::json!({"data": data}).to_string(),
                ))
                .unwrap();
            }
        });
        let result = fetch_models(
            &upstream,
            ["first", "second"].map(|key| (Uuid::new_v4(), Ok(key.into()))),
            Instant::now() + Duration::from_secs(5),
        );
        assert!(matches!(result, Err(CATALOG_LIMIT)));
        worker.join().unwrap();
    }

    #[test]
    fn limits_total_bytes_across_pages_before_merging() {
        let server = Server::http("127.0.0.1:0").unwrap();
        let upstream = provider_url(&format!("http://{}", server.server_addr())).unwrap();
        let worker = std::thread::spawn(move || {
            for index in 0..3 {
                let call = server
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap()
                    .unwrap();
                let body = serde_json::json!({"data": [{"id":format!("{index}")}],
                    "has_more":true,"last_id":format!("{index}"), "ignored":"x".repeat(3 * 1024 * 1024)});
                let response = call.respond(Response::from_string(body.to_string()));
                if index < 2 {
                    response.unwrap();
                }
            }
        });
        let result = fetch_models(
            &upstream,
            [(Uuid::new_v4(), Ok("key".into()))],
            Instant::now() + Duration::from_secs(10),
        );
        assert!(matches!(result, Err(CATALOG_LIMIT)));
        worker.join().unwrap();
    }

    #[test]
    fn largest_legal_selection_fits_the_same_save_request_budget() {
        // Control characters expand to six bytes each in JSON, more than valid upstream labels usually need.
        let mut profile = fixture_profile();
        for index in 0..MAX_SELECTED {
            let id = format!(
                "{:02}{}",
                index,
                "\u{0001}".repeat(MAX_MODEL_FIELD_BYTES - 2)
            );
            profile.models.push(Model {
                id: id.clone(),
                name: "\u{0001}".repeat(MAX_MODEL_FIELD_BYTES),
                upstream_context: Some(MAX_CONTEXT),
            });
            profile.selected.push(Selection {
                id,
                context_override: Some(MAX_CONTEXT),
                compact_percent: None,
            });
        }
        let add: Vec<_> = (0..MAX_KEYS)
            .map(|_| KeyInput {
                id: Uuid::new_v4(),
                secret: "\\".repeat(MAX_KEY_BYTES),
            })
            .collect();
        assert!(validate_edit(&profile).is_ok());
        let request =
            serde_json::json!({"profile":profile, "keys":{"add":add}, "revision":Uuid::new_v4()});
        assert!(serde_json::to_vec(&request).unwrap().len() <= MAX_REQUEST_BYTES);
        profile.selected.push(Selection {
            id: "excess".into(),
            context_override: None,
            compact_percent: None,
        });
        assert!(validate_edit(&profile).is_err());
    }

    #[test]
    fn shares_the_fetch_deadline_across_pages_and_keys() {
        let server = Server::http("127.0.0.1:0").unwrap();
        let upstream = provider_url(&format!("http://{}", server.server_addr())).unwrap();
        let worker = std::thread::spawn(move || {
            let request = server
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .unwrap();
            request
                .respond(Response::from_string(
                    r#"{"data":[{"id":"first"}],"has_more":true,"last_id":"first"}"#,
                ))
                .unwrap();
            let next = server
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .unwrap();
            assert_eq!(next.url(), "/v1/models?after_id=first");
            assert!(
                server
                    .recv_timeout(Duration::from_millis(800))
                    .unwrap()
                    .is_none()
            );
            drop(next);
        });
        let deadline = Instant::now() + Duration::from_millis(500);
        let result = fetch_models(
            &upstream,
            [
                (Uuid::new_v4(), Ok("first".into())),
                (Uuid::new_v4(), Ok("second".into())),
            ],
            deadline,
        )
        .unwrap();
        assert_eq!(result.successful_keys, 1);
        assert_eq!(result.models[0].id, "first");
        assert_eq!(result.failures.len(), 2);
        assert!(
            result
                .failures
                .iter()
                .all(|failure| failure.reason == "获取模型超时")
        );
        worker.join().unwrap();
    }

    /// Checks that a retained key keeps its identity after an earlier key is removed.
    #[test]
    fn attributes_a_rejected_retained_key_to_its_stored_id() {
        let upstream = Server::http("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}/v1", upstream.server_addr());
        let worker = std::thread::spawn(move || {
            let request = upstream
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .unwrap();
            assert!(request.headers().iter().any(|header| {
                header.field.equiv("Authorization") && header.value.as_str() == "Bearer second"
            }));
            request.respond(Response::empty(401)).unwrap();
        });
        let directory = tempfile::tempdir().unwrap();
        let store = Store::for_test(directory.path().to_owned());
        let profile = Profile {
            agent: Agent::Gpt,
            name: "Key identity".into(),
            base_url: base_url.clone(),
            models: vec![],
            selected: vec![],
        };
        let saved = store
            .save(
                profile,
                KeyChanges {
                    remove: vec![],
                    add: ["first", "second"]
                        .into_iter()
                        .map(|key| KeyInput {
                            id: Uuid::new_v4(),
                            secret: key.into(),
                        })
                        .collect(),
                },
                None,
            )
            .unwrap()
            .saved;
        let result = store
            .fetch_current(
                Agent::Gpt,
                &base_url,
                KeyChanges {
                    remove: vec![saved.key_ids[0]],
                    add: vec![],
                },
                Instant::now() + Duration::from_secs(5),
            )
            .unwrap();
        worker.join().unwrap();
        assert_eq!(result.successful_keys, 0);
        assert_eq!(result.failures.len(), 1);
        assert_eq!(result.failures[0].key, saved.key_ids[1]);
    }

    /// Exercises independent Agent records, no-op saves, and resistance to malformed files.
    #[test]
    fn stores_both_agents_without_rewriting_unchanged_or_malformed_config() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::for_test(directory.path().to_owned());
        let no_key_changes = || KeyChanges {
            remove: vec![],
            add: vec![],
        };
        let make_profile = |agent| Profile {
            agent,
            name: "Provider".into(),
            base_url: "https://fixture.invalid/v1".into(),
            models: vec![],
            selected: vec![],
        };
        std::thread::scope(|scope| {
            for (agent, secret) in [
                (Agent::Claude, "claude-fixture"),
                (Agent::Gpt, "gpt-fixture"),
            ] {
                let store = &store;
                scope.spawn(move || {
                    store
                        .save(
                            make_profile(agent),
                            KeyChanges {
                                remove: vec![],
                                add: vec![KeyInput {
                                    id: Uuid::new_v4(),
                                    secret: secret.into(),
                                }],
                            },
                            None,
                        )
                        .unwrap();
                });
            }
        });
        let config_path = store.config_path();
        let mut file = store.load().unwrap();
        assert_eq!(file.agents.len(), 2);
        let claude = file.index(Agent::Claude).unwrap();
        let gpt = file.index(Agent::Gpt).unwrap();
        assert_eq!(
            store.read_key(file.agents[claude].key_ids[0]).unwrap(),
            "claude-fixture"
        );
        assert_eq!(
            store.read_key(file.agents[gpt].key_ids[0]).unwrap(),
            "gpt-fixture"
        );
        file.agents[claude].needs_restart = false;
        store.persist(&file).unwrap();
        let toggled = store.toggle(Agent::Claude, true).unwrap().saved;
        assert!(toggled.needs_restart);
        assert_ne!(toggled.revision, file.agents[claude].revision);
        let before = fs::read(&config_path).unwrap();
        assert!(
            !before
                .windows(b"-fixture".len())
                .any(|window| window == b"-fixture")
        );
        // A deliberately old timestamp distinguishes a skipped write from identical JSON.
        OpenOptions::new()
            .write(true)
            .open(&config_path)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_000_000))
            .unwrap();
        let modified = fs::metadata(&config_path).unwrap().modified().unwrap();
        let saved = store
            .save(
                make_profile(Agent::Claude),
                no_key_changes(),
                Some(toggled.revision),
            )
            .unwrap()
            .saved;
        assert_eq!(saved.revision, toggled.revision);
        assert_eq!(
            store.toggle(Agent::Claude, true).unwrap().saved.revision,
            toggled.revision
        );
        assert!(saved.enabled && saved.needs_restart);
        assert_eq!(
            fs::metadata(&config_path).unwrap().modified().unwrap(),
            modified
        );
        assert_eq!(fs::read(&config_path).unwrap(), before);
        let mut edited = make_profile(Agent::Claude);
        edited.name = "Changed provider".into();
        assert!(
            store
                .save(edited, no_key_changes(), Some(toggled.revision))
                .unwrap()
                .saved
                .needs_restart
        );
        let saved = store.list().unwrap();
        assert!(saved.iter().any(|item| item.profile.agent == Agent::Gpt
            && !item.enabled
            && item.profile.name == "Provider"));

        let damaged = b"{not valid json";
        fs::write(&config_path, damaged).unwrap();
        assert!(store.list().is_err());
        assert!(
            store
                .save(
                    make_profile(Agent::Claude),
                    no_key_changes(),
                    Some(toggled.revision)
                )
                .is_err()
        );
        assert!(store.toggle(Agent::Gpt, true).is_err());
        assert_eq!(fs::read(&config_path).unwrap(), damaged);
    }

    /// An atomic rename must not make a read-only profile writable by replacement.
    #[test]
    fn rejects_writes_to_read_only_config_and_keeps_existing_credentials() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::for_test(directory.path().to_owned());
        let profile = Profile {
            agent: Agent::Gpt,
            name: "Provider".into(),
            base_url: "https://fixture.invalid/v1".into(),
            models: vec![],
            selected: vec![],
        };
        let saved = store
            .save(
                profile.clone(),
                KeyChanges {
                    remove: vec![],
                    add: vec![KeyInput {
                        id: Uuid::new_v4(),
                        secret: "original-test-key".into(),
                    }],
                },
                None,
            )
            .unwrap()
            .saved;
        let path = store.config_path();
        let original = fs::read(&path).unwrap();
        let permissions = fs::metadata(&path).unwrap().permissions();
        let mut read_only = permissions.clone();
        read_only.set_readonly(true);
        fs::set_permissions(&path, read_only).unwrap();
        let update = store.save(
            profile,
            KeyChanges {
                remove: saved.key_ids.clone(),
                add: vec![KeyInput {
                    id: Uuid::new_v4(),
                    secret: "replacement-test-key".into(),
                }],
            },
            Some(saved.revision),
        );
        let toggle = store.toggle(Agent::Gpt, true);
        fs::set_permissions(&path, permissions).unwrap();

        let message = "无法保存 Agent 配置：文件或目录没有写入权限";
        assert!(matches!(update, Err(error) if error.error == message));
        assert!(matches!(toggle, Err(error) if error.error == message));
        assert_eq!(fs::read(&path).unwrap(), original);
        assert_eq!(
            store.read_key(saved.key_ids[0]).unwrap(),
            "original-test-key"
        );
        let vault = store.test_vault.as_ref().unwrap().lock().unwrap();
        assert_eq!(
            vault
                .values()
                .filter(|entry| entry.get_secret().is_ok())
                .count(),
            1
        );
    }

    #[test]
    fn rejects_reused_credential_references_on_load() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::for_test(directory.path().to_owned());
        let id = Uuid::new_v4();
        let record = |agent, key_ids| {
            serde_json::json!({
                "profile": { "agent": agent, "name": "Fixture", "baseUrl": "https://fixture.invalid/v1",
                    "models": [], "selected": [] },
                "keyIds": key_ids, "enabled": false, "needsRestart": false
            })
        };
        for agents in [
            vec![record("claude", vec![id, id])],
            vec![record("claude", vec![id]), record("gpt", vec![id])],
        ] {
            let file = serde_json::to_vec(&serde_json::json!({ "agents": agents })).unwrap();
            fs::write(store.config_path(), &file).unwrap();
            assert!(matches!(store.list(), Err("Agent 配置包含重复的密钥引用")));
            assert!(store.toggle(Agent::Claude, true).is_err());
            assert_eq!(fs::read(store.config_path()).unwrap(), file);
        }
    }

    /// A failed publish keeps credentials; only a durable removal permits retiring the key.
    #[test]
    fn supplier_removal_retires_only_its_key_after_publication() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::for_test(directory.path().to_owned());
        let create = |name: &str| {
            store
                .save_supplier(
                    Uuid::new_v4(),
                    Supplier {
                        name: name.into(),
                        base_url: "https://fixture.invalid/v1".into(),
                        models: Vec::new(),
                        selected: Vec::new(),
                    },
                    add_test_key(name),
                    None,
                )
                .unwrap()
                .saved
        };
        let removed = create("removed-key");
        let kept = create("kept-key");
        let config = store.config_path();
        let permissions = fs::metadata(&config).unwrap().permissions();
        let mut readonly = permissions.clone();
        readonly.set_readonly(true);
        fs::set_permissions(&config, readonly).unwrap();
        let denied = store.remove_supplier(removed.id, removed.revision);
        fs::set_permissions(&config, permissions).unwrap();
        assert!(denied.is_err());
        assert_eq!(store.panel_config().unwrap().suppliers.len(), 2);
        assert_eq!(store.read_key(removed.key_ids[0]).unwrap(), "removed-key");

        let result = store.remove_supplier(removed.id, removed.revision).unwrap();
        assert!(result.saved.is_empty() && result.cleanup_pending && result.warning.is_none());
        assert_eq!(store.panel_config().unwrap().suppliers[0].id, kept.id);
        assert_eq!(store.read_key(removed.key_ids[0]).unwrap(), "removed-key");
        store.recover().unwrap();
        assert!(store.read_key(removed.key_ids[0]).is_err());
        assert_eq!(store.read_key(kept.key_ids[0]).unwrap(), "kept-key");
    }

    #[test]
    fn copied_config_and_journal_cannot_touch_original_vault_entries() {
        let root = tempfile::tempdir().unwrap();
        let original = Store::for_test(root.path().join("original"));
        let mut copied = Store::for_test(root.path().join("copied"));
        copied.test_vault = original.test_vault.clone();
        let saved = original
            .save(fixture_profile(), add_test_key("original-key"), None)
            .unwrap()
            .saved;
        original
            .write_journal(&CredentialJournal {
                key_scope: original.key_scope().unwrap(),
                pending: BTreeSet::from([saved.key_ids[0]]),
                ..Default::default()
            })
            .unwrap();
        fs::create_dir(&copied.directory).unwrap();
        fs::copy(original.config_path(), copied.config_path()).unwrap();
        fs::copy(original.journal_path(), copied.journal_path()).unwrap();
        assert!(copied.list().unwrap()[0].key_ids.is_empty());
        copied.recover().unwrap();
        let new = copied
            .save(
                fixture_profile(),
                add_test_key("copied-key"),
                Some(saved.revision),
            )
            .unwrap()
            .saved;
        assert_eq!(copied.read_key(new.key_ids[0]).unwrap(), "copied-key");
        assert!(copied.read_key(saved.key_ids[0]).is_err());
        assert_eq!(original.read_key(saved.key_ids[0]).unwrap(), "original-key");
    }

    #[test]
    fn recovery_uses_committed_references_at_both_crash_boundaries() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::for_test(root.path().to_owned());
        let saved = store
            .save(fixture_profile(), add_test_key("existing-key"), None)
            .unwrap()
            .saved;
        let old = saved.key_ids[0];
        let scope = store.key_scope().unwrap();
        let future = Uuid::new_v4();
        let mut reopened = Store::for_test(store.directory.clone());
        reopened.test_vault = store.test_vault.clone();
        let pending = CredentialJournal {
            key_scope: scope.clone(),
            pending: BTreeSet::from([old, future]),
            before: Some(store.load().unwrap().credential_snapshot()),
            after: Some(CredentialSnapshot {
                key_scope: Some(scope.clone()),
                references: BTreeSet::from([future]),
            }),
        };
        store.write_journal(&pending).unwrap();
        store
            .credential(&scope, future)
            .unwrap()
            .set_secret(b"staged-only")
            .unwrap();
        reopened.recover().unwrap();
        assert!(store.read_key(old).is_ok());
        assert!(store.read_key(future).is_err());
        assert!(store.pending_for_scope(&scope).unwrap().is_empty());

        store.write_journal(&pending).unwrap();
        store
            .credential(&scope, future)
            .unwrap()
            .set_secret(b"published")
            .unwrap();
        let mut file = store.load().unwrap();
        file.agents[0].key_ids = vec![future];
        assert!(store.persist(&file).unwrap().is_none());
        reopened.recover().unwrap();
        assert!(store.read_key(old).is_err());
        assert_eq!(store.read_key(future).unwrap(), "published");
        assert!(store.pending_for_scope(&scope).unwrap().is_empty());
    }

    #[test]
    fn recovery_requires_a_snapshot_and_retries_after_it_returns() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::for_test(root.path().to_owned());
        let first = store
            .save(fixture_profile(), add_test_key("before"), None)
            .unwrap()
            .saved;
        let old = first.key_ids[0];
        let mut changes = add_test_key("after");
        changes.remove.push(old);
        let current = store
            .save(first.profile, changes, Some(first.revision))
            .unwrap()
            .saved;
        let spare = root.path().join("backup.json");
        fs::rename(store.config_path(), &spare).unwrap();
        assert!(matches!(store.recover(), Err(message) if message.contains("配置文件缺失")));
        assert!(
            store
                .save(fixture_profile(), add_test_key("unrelated"), None)
                .is_err()
        );
        assert!(!store.config_path().exists());
        assert_eq!(store.read_key(old).unwrap(), "before");
        assert_eq!(store.read_key(current.key_ids[0]).unwrap(), "after");
        fs::rename(spare, store.config_path()).unwrap();
        store.recover().unwrap();
        assert!(store.read_key(old).is_err());
        assert_eq!(store.read_key(current.key_ids[0]).unwrap(), "after");
    }

    #[test]
    fn recovery_rejects_replacement_snapshots_until_the_original_returns() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::for_test(root.path().join("current"));
        let foreign = Store::for_test(root.path().join("foreign"));
        let first = store
            .save(fixture_profile(), add_test_key("prior"), None)
            .unwrap()
            .saved;
        store.recover().unwrap();
        let old = first.key_ids[0];
        let mut changes = add_test_key("replaced");
        changes.remove.push(old);
        let current = store
            .save(first.profile, changes, Some(first.revision))
            .unwrap()
            .saved;
        let snapshot = fs::read(store.config_path()).unwrap();
        let journal = fs::read(store.journal_path()).unwrap();
        foreign
            .save(fixture_profile(), add_test_key("foreign"), None)
            .unwrap();
        let unrelated = ConfigFile {
            key_scope: Some(store.key_scope().unwrap()),
            ..Default::default()
        };
        for bytes in [
            fs::read(foreign.config_path()).unwrap(),
            serde_json::to_vec(&unrelated).unwrap(),
        ] {
            fs::write(store.config_path(), bytes).unwrap();
            assert!(matches!(store.recover(), Err(message) if message.contains("不匹配")));
            assert_eq!(fs::read(store.journal_path()).unwrap(), journal);
            assert_eq!(store.read_key(old).unwrap(), "prior");
            assert_eq!(store.read_key(current.key_ids[0]).unwrap(), "replaced");
        }
        fs::write(store.config_path(), snapshot).unwrap();
        store.recover().unwrap();
        assert!(store.read_key(old).is_err());
        assert_eq!(store.read_key(current.key_ids[0]).unwrap(), "replaced");
    }

    #[test]
    fn availability_remains_independent_of_an_invalid_cleanup_record() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::for_test(root.path().to_owned());
        let saved = store
            .save(fixture_profile(), add_test_key("existing"), None)
            .unwrap()
            .saved;
        let enabled = store
            .set_enabled(Agent::Gpt, true, Some(saved.revision))
            .unwrap()
            .saved;
        let bad_record = b"{invalid";
        fs::write(store.journal_path(), bad_record).unwrap();
        let disabled = store
            .set_enabled(Agent::Gpt, false, Some(enabled.revision))
            .unwrap();
        assert!(!disabled.saved.enabled);
        assert!(!store.list().unwrap()[0].enabled);
        assert!(disabled.cleanup_pending);
        assert!(store.recover().is_err());
        assert_eq!(fs::read(store.journal_path()).unwrap(), bad_record);
        assert_eq!(store.read_key(saved.key_ids[0]).unwrap(), "existing");
    }

    #[test]
    fn save_cannot_remove_the_last_usable_key_from_an_enabled_agent() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::for_test(root.path().to_owned());
        let mut changes = add_test_key("missing");
        changes.add.extend(add_test_key("usable").add);
        let saved = store.save(fixture_profile(), changes, None).unwrap().saved;
        let enabled = store
            .set_enabled(Agent::Gpt, true, Some(saved.revision))
            .unwrap()
            .saved;
        let [missing, usable] = saved.key_ids[..] else {
            panic!("expected two fixture keys")
        };
        store
            .delete_key(&store.key_scope().unwrap(), missing)
            .unwrap();
        let before = fs::read(store.config_path()).unwrap();
        let failure = store.save(
            enabled.profile.clone(),
            KeyChanges {
                remove: vec![usable],
                add: vec![],
            },
            Some(enabled.revision),
        );
        assert!(matches!(failure, Err(error) if error.error.contains("不在系统凭据库")));
        assert_eq!(fs::read(store.config_path()).unwrap(), before);
        assert_eq!(store.read_key(usable).unwrap(), "usable");
    }

    #[test]
    fn legacy_key_lists_can_be_reduced_in_a_single_save() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::for_test(root.path().to_owned());
        let mut file = ConfigFile::default();
        file.key_scope = Some(store.key_scope().unwrap());
        let old = SavedProfile {
            profile: fixture_profile(),
            key_ids: (0..(2 * MAX_KEYS + 1)).map(|_| Uuid::new_v4()).collect(),
            enabled: false,
            needs_restart: false,
            revision: Uuid::new_v4(),
        };
        file.agents.push(old.clone());
        store.persist(&file).unwrap();
        let result = store
            .save(
                old.profile,
                KeyChanges {
                    remove: old.key_ids[MAX_KEYS..].to_vec(),
                    add: vec![],
                },
                Some(old.revision),
            )
            .unwrap();
        assert_eq!(result.saved.key_ids, old.key_ids[..MAX_KEYS]);
        store.recover().unwrap();
    }

    #[test]
    fn unavailable_vault_entry_blocks_enable_but_new_key_can_fetch() {
        let upstream = Server::http("127.0.0.1:0").unwrap();
        let root = tempfile::tempdir().unwrap();
        let store = Store::for_test(root.path().to_owned());
        let mut profile = fixture_profile();
        profile.base_url = format!("http://{}", upstream.server_addr());
        let saved = store
            .save(profile, add_test_key("missing-key"), None)
            .unwrap()
            .saved;
        let missing = saved.key_ids[0];
        store
            .delete_key(&store.key_scope().unwrap(), missing)
            .unwrap();
        let error = store
            .set_enabled(Agent::Gpt, true, Some(saved.revision))
            .err()
            .unwrap();
        assert!(error.error.contains("不在系统凭据库"));
        assert!(!store.list().unwrap()[0].enabled);
        let server = std::thread::spawn(move || {
            let request = upstream
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .unwrap();
            assert!(
                request
                    .headers()
                    .iter()
                    .any(|header| header.field.equiv("Authorization")
                        && header.value.as_str() == "Bearer fresh-key")
            );
            request
                .respond(Response::from_string(r#"{"data":[{"id":"working"}]}"#))
                .unwrap();
        });
        let result = store
            .fetch(
                Agent::Gpt,
                &saved.profile.base_url,
                add_test_key("fresh-key"),
                Some(saved.revision),
                Instant::now() + Duration::from_secs(5),
            )
            .unwrap();
        assert_eq!(result.models[0].id, "working");
        assert_eq!(result.failures[0].key, missing);
        server.join().unwrap();
    }

    #[test]
    fn legacy_over_limit_selection_does_not_block_other_agent() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::for_test(root.path().to_owned());
        let mut profile = fixture_profile();
        for index in 0..600 {
            let id = index.to_string();
            profile.models.push(Model {
                id: id.clone(),
                name: id.clone(),
                upstream_context: None,
            });
            if index <= MAX_SELECTED {
                profile.selected.push(Selection {
                    id,
                    context_override: None,
                    compact_percent: None,
                });
            }
        }
        let mut file = ConfigFile::default();
        file.agents.push(SavedProfile {
            profile,
            key_ids: vec![],
            enabled: false,
            needs_restart: false,
            revision: Uuid::nil(),
        });
        store.persist(&file).unwrap();
        let mut claude = fixture_profile();
        claude.agent = Agent::Claude;
        store
            .save(claude, add_test_key("other-agent"), None)
            .unwrap();
        let mut loaded = store.list().unwrap().remove(0);
        assert_eq!(loaded.profile.models.len(), MAX_SELECTED + 1);
        assert_eq!(loaded.profile.selected.len(), MAX_SELECTED + 1);
        assert!(validate_edit(&loaded.profile).is_err());
        loaded.profile.selected.pop();
        let repaired = store
            .save(
                loaded.profile,
                add_test_key("restored"),
                Some(loaded.revision),
            )
            .unwrap()
            .saved;
        assert_eq!(repaired.profile.selected.len(), MAX_SELECTED);
    }

    #[test]
    fn malformed_model_rows_are_reported_without_losing_valid_rows() {
        let upstream = Server::http("127.0.0.1:0").unwrap();
        let base = provider_url(&format!("http://{}", upstream.server_addr())).unwrap();
        let server = std::thread::spawn(move || {
            for data in [r#"[{"id":"ok"}, {}, {"id":""}]"#, r#"[{"id":""}]"#, "[]"] {
                let request = upstream
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap()
                    .unwrap();
                request
                    .respond(Response::from_string(format!(r#"{{"data":{data}}}"#)))
                    .unwrap();
            }
        });
        let fetch = || {
            fetch_models(
                &base,
                [(Uuid::new_v4(), Ok("fixture-key".into()))],
                Instant::now() + Duration::from_secs(5),
            )
            .unwrap()
        };
        let partial = fetch();
        assert_eq!(partial.models[0].id, "ok");
        assert_eq!(partial.successful_keys, 1);
        assert!(partial.failures[0].reason.contains("2 条无效模型"));
        let invalid = fetch();
        assert_eq!(invalid.successful_keys, 0);
        assert_eq!(invalid.failures.len(), 1);
        let empty = fetch();
        assert_eq!(empty.successful_keys, 1);
        assert!(empty.failures.is_empty());
        server.join().unwrap();
    }

    #[test]
    fn fetch_rejects_a_stale_snapshot_without_resolving_any_keys() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::for_test(root.path().to_owned());
        let saved = store
            .save(fixture_profile(), add_test_key("original-key"), None)
            .unwrap()
            .saved;
        store
            .save(
                fixture_profile(),
                add_test_key("new-key"),
                Some(saved.revision),
            )
            .unwrap();
        let stale = store.fetch(
            Agent::Gpt,
            &saved.profile.base_url,
            KeyChanges {
                remove: vec![],
                add: vec![],
            },
            Some(saved.revision),
            Instant::now(),
        );
        assert!(matches!(stale, Err(error) if error.conflict));
    }

    #[test]
    fn reload_rejects_invalid_selection_without_writing() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::for_test(root.path().to_owned());
        let saved = store
            .save(fixture_profile(), add_test_key("existing-key"), None)
            .unwrap()
            .saved;
        let mut file = store.load().unwrap();
        file.agents[0].profile.selected.push(Selection {
            id: "missing".into(),
            context_override: None,
            compact_percent: None,
        });
        store.persist(&file).unwrap();
        let disk = fs::read(store.config_path()).unwrap();
        assert!(matches!(store.list(), Err("所选模型或上下文大小无效")));
        assert!(
            store
                .set_enabled(Agent::Gpt, true, Some(saved.revision))
                .is_err()
        );
        assert_eq!(disk, fs::read(store.config_path()).unwrap());
    }

    #[test]
    fn local_gateway_credentials_and_routes_are_agent_scoped() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::for_test(root.path().to_owned());
        let mut profile = fixture_profile();
        profile.models.push(Model {
            id: "m".into(),
            name: "Model".into(),
            upstream_context: None,
        });
        profile.selected.push(Selection {
            id: "m".into(),
            context_override: None,
            compact_percent: None,
        });
        for (agent, key) in [
            (Agent::Gpt, "gpt-fixture"),
            (Agent::Claude, "claude-fixture"),
        ] {
            profile.agent = agent;
            store
                .save(profile.clone(), add_test_key(key), None)
                .unwrap();
            store.toggle(agent, true).unwrap();
            let guard = store.lock().unwrap();
            store.ensure_gateway_token(agent).unwrap();
            assert_ne!(store.gateway_token(agent).unwrap(), key);
            drop(guard);
        }
        assert_ne!(
            store.gateway_token(Agent::Claude).unwrap(),
            store.gateway_token(Agent::Gpt).unwrap()
        );
        let claude = store.harness_profile(Agent::Claude).unwrap();
        let gpt = store.harness_profile(Agent::Gpt).unwrap();
        let claude = &claude.models[0].alias;
        let gpt = &gpt.models[0].alias;
        assert_eq!(
            store.gateway_route(Agent::Claude, claude).unwrap().secret,
            "claude-fixture"
        );
        assert_eq!(
            store.gateway_route(Agent::Gpt, gpt).unwrap().secret,
            "gpt-fixture"
        );
        assert!(store.gateway_route(Agent::Claude, gpt).is_err());
        assert!(store.gateway_route(Agent::Gpt, "m").is_err());
        store.toggle(Agent::Claude, false).unwrap();
        assert!(store.gateway_route(Agent::Claude, claude).is_err());
        assert!(store.harness_profile(Agent::Claude).is_err());
    }

    fn fixture_profile() -> Profile {
        Profile {
            agent: Agent::Gpt,
            name: "Test provider".into(),
            base_url: "https://fixture.invalid/v1".into(),
            models: vec![],
            selected: vec![],
        }
    }

    fn add_test_key(value: &str) -> KeyChanges {
        KeyChanges {
            remove: vec![],
            add: vec![KeyInput {
                id: Uuid::new_v4(),
                secret: value.into(),
            }],
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn credential_writes_do_not_open_unmodified_ancestor_directories() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let parent = root.path().join("traverse-only");
        let owned = parent.join("owned");
        fs::create_dir_all(&owned).unwrap();
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o711 & !0o400)).unwrap();
        let store = Store::for_test(owned.join("anew"));
        let result = store.save(fixture_profile(), add_test_key("fixture"), None);
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(result.is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_linked_config_without_replacing_it_or_touching_its_target() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::for_test(directory.path().to_owned());
        let target = directory.path().join("linked.json");
        fs::write(&target, b"{\"agents\":[]}").unwrap();
        std::os::unix::fs::symlink(&target, store.config_path()).unwrap();
        assert!(matches!(store.list(), Err("Agent 配置文件不能是符号链接")));
        assert!(store.persist(&ConfigFile::default()).is_err());
        assert_eq!(fs::read_link(store.config_path()).unwrap(), target);
        assert_eq!(fs::read(&target).unwrap(), b"{\"agents\":[]}");
    }

    /// Verifies that local profiles and credential-free views round-trip independently.
    #[test]
    fn creates_reads_and_updates_multi_model_selection() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::for_test(directory.path().to_owned());
        let profile = serde_json::from_value(serde_json::json!({
            "agent": "claude", "name": "Demo", "baseUrl": "https://demo.invalid/v1/",
            "models": [{"id":"a","name":"Same name","upstreamContext":128000},{"id":"b","name":"Same name","upstreamContext":null}],
            "selected": [{"id":"a","contextOverride":null},{"id":"b","contextOverride":32000}]
        })).unwrap();
        let saved = store
            .save(
                profile,
                KeyChanges {
                    remove: vec![],
                    add: (b'a'..=b'g')
                        .map(|letter| KeyInput {
                            id: Uuid::new_v4(),
                            secret: format!(
                                "private-test-key-{}",
                                (letter as char).to_string().repeat(200)
                            ),
                        })
                        .collect(),
                },
                None,
            )
            .unwrap()
            .saved;
        let ids = saved.key_ids;
        assert_eq!(ids.len(), 7);
        assert_eq!(
            store.read_key(ids[0]).unwrap(),
            format!("private-test-key-{}", "a".repeat(200))
        );
        assert_eq!(
            store.read_key(ids[6]).unwrap(),
            format!("private-test-key-{}", "g".repeat(200))
        );
        let stored = fs::read_to_string(store.config_path()).unwrap();
        assert!(!stored.contains("private-test-key"));
        let mut profile = store.list().unwrap().pop().unwrap().profile;
        assert_eq!(profile.base_url, "https://demo.invalid/v1");
        assert_eq!(profile.selected.len(), 2);
        assert_eq!(profile.selected[0].context_override, None);
        assert_eq!(profile.selected[1].context_override, Some(32_000));
        profile.selected[1].context_override = Some(64_000);
        let saved = store
            .save(
                profile,
                KeyChanges {
                    remove: vec![ids[0]],
                    add: vec![],
                },
                Some(saved.revision),
            )
            .unwrap()
            .saved;
        assert!(saved.needs_restart);
        assert_eq!(saved.key_ids, ids[1..]);
        store.recover().unwrap();
        assert!(store.read_key(ids[0]).is_err());
        assert!(store.read_key(ids[1]).is_ok());
        assert_eq!(
            store.list().unwrap()[0].profile.selected[1].context_override,
            Some(64_000)
        );
        let view = serde_json::to_string(&saved).unwrap();
        assert!(!view.contains("credential_id") && !view.contains("private-test-key"));
        let mut invalid = saved.profile;
        invalid.selected[0].id = "not-listed".into();
        assert!(
            store
                .save(
                    invalid,
                    KeyChanges {
                        remove: vec![],
                        add: vec![],
                    },
                    Some(saved.revision),
                )
                .is_err()
        );
        let wrong_provider = store.fetch_current(
            Agent::Claude,
            "https://demo.invalid/another-provider/v1",
            KeyChanges {
                remove: vec![],
                add: vec![],
            },
            Instant::now() + Duration::from_secs(5),
        );
        assert!(matches!(wrong_provider, Err(error) if error.error == "请添加至少一把密钥"));
    }
}
