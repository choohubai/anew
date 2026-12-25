use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    fs::{self, File, OpenOptions},
    io::{self, BufReader},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use serde::{Deserialize, Serialize};
use url::Url;
use uuid::Uuid;

pub type ConfigResult<T> = Result<T, &'static str>;
pub type EditResult<T> = Result<T, EditError>;

#[derive(Debug, Serialize)]
pub struct EditError {
    error: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    key: Option<Uuid>,
}

impl From<&'static str> for EditError {
    /// Converts an existing configuration message to the panel's error shape.
    fn from(error: &'static str) -> Self {
        Self { error, key: None }
    }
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
pub struct Selection {
    pub id: String,
    pub context_override: Option<u64>,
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

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyChanges {
    #[serde(default)]
    pub remove: Vec<Uuid>,
    #[serde(default)]
    pub add: Vec<KeyInput>,
}

#[derive(Deserialize)]
pub struct KeyInput {
    id: Uuid,
    secret: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FetchResult {
    pub models: Vec<Model>,
    pub failures: Vec<KeyFailure>,
    pub successful_keys: usize,
}

#[derive(Serialize)]
pub struct KeyFailure {
    pub key: Uuid,
    pub reason: &'static str,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedProfile {
    pub profile: Profile,
    pub key_ids: Vec<Uuid>,
    pub enabled: bool,
    pub needs_restart: bool,
}

#[derive(Default, Deserialize, Serialize)]
struct ConfigFile {
    agents: Vec<SavedProfile>,
}

impl ConfigFile {
    /// Finds the only configuration for an Agent, independent of display name.
    fn index(&self, agent: Agent) -> Option<usize> {
        self.agents
            .iter()
            .position(|item| item.profile.agent == agent)
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveResult {
    pub saved: SavedProfile,
    pub warning: Option<&'static str>,
}

pub struct Store {
    directory: PathBuf,
    credential_service: &'static str,
    #[cfg(test)]
    test_vault: Option<std::sync::Mutex<BTreeMap<Uuid, Arc<keyring::Entry>>>>,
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

    /// Lists saved records without opening the credential vault.
    pub fn list(&self) -> ConfigResult<Vec<SavedProfile>> {
        Ok(self.load()?.agents)
    }

    /// Resolves the fixed Agent's credentials before requesting its model catalog.
    pub fn fetch(
        &self,
        agent: Agent,
        base_url: &str,
        changes: KeyChanges,
    ) -> EditResult<FetchResult> {
        let endpoint = model_url(base_url)?;
        let (retained_keys, added) = {
            let _guard = self.lock()?;
            let file = self.load()?;
            let previous = file.index(agent).map(|index| &file.agents[index]);
            let (retained, added) = key_changes(previous, &endpoint, changes)?;
            (self.read_keys(&retained), added)
        };
        validate_key_values(&retained_keys, &added)?;
        let keys = retained_keys
            .into_iter()
            .chain(added.into_iter().map(|key| (key.id, Ok(key.secret))));
        Ok(fetch_models(agent, &endpoint, keys))
    }

    /// Saves one Agent and publishes references before deleting removed credentials.
    pub fn save(&self, mut profile: Profile, changes: KeyChanges) -> EditResult<SaveResult> {
        let url = model_url(&profile.base_url)?;
        profile.base_url = url
            .as_str()
            .strip_suffix("/models")
            .expect("constructed models URL")
            .to_owned();
        profile.name = profile.name.trim().to_owned();
        if profile.name.is_empty() {
            return Err("请输入名称".into());
        }
        validate_selection(&profile)?;
        let _guard = self.lock()?;
        let mut file = self.load()?;
        let index = file.index(profile.agent);
        let previous = index.map(|index| &file.agents[index]);
        let (mut key_ids, added) = key_changes(previous, &url, changes)?;
        if !added.is_empty() {
            validate_key_values(&self.read_keys(&key_ids), &added)?;
        }
        if let Some(old) = previous
            .filter(|old| old.profile == profile && old.key_ids == key_ids && added.is_empty())
        {
            return Ok(SaveResult {
                saved: old.clone(),
                warning: None,
            });
        }
        let enabled = previous.is_some_and(|old| old.enabled);
        let created = self.stage_credentials(added)?;
        key_ids.extend(&created);
        let saved = SavedProfile {
            profile,
            key_ids,
            enabled,
            needs_restart: true,
        };
        let old = match index {
            Some(index) => Some(std::mem::replace(&mut file.agents[index], saved.clone())),
            None => {
                file.agents.push(saved.clone());
                None
            }
        };
        if self.persist(&file).is_err() {
            return Err(self
                .cleanup_failed_save(&created, "无法保存 Agent 配置")
                .into());
        }
        let removed = old
            .into_iter()
            .flat_map(|old| old.key_ids)
            .filter(|id| !saved.key_ids.contains(id));
        let warning = self.remove_credentials(removed).err();
        Ok(SaveResult { saved, warning })
    }

    /// Updates only availability and never starts or stops the target application.
    pub fn set_enabled(&self, agent: Agent, enabled: bool) -> ConfigResult<SavedProfile> {
        let _guard = self.lock()?;
        let mut file = self.load()?;
        let index = file.index(agent).ok_or("请先保存 Agent 配置")?;
        if file.agents[index].enabled != enabled {
            file.agents[index].enabled = enabled;
            self.persist(&file).map_err(|_| "无法保存 Agent 启用状态")?;
        }
        Ok(file.agents.swap_remove(index))
    }

    /// Serializes read-modify-write and credential staging across panel instances.
    fn lock(&self) -> ConfigResult<File> {
        let error = "无法锁定 Agent 配置";
        fs::create_dir_all(&self.directory).map_err(|_| error)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.directory.join("agents.lock"))
            .map_err(|_| error)?;
        file.lock().map_err(|_| error)?;
        Ok(file)
    }

    /// Writes each new secret to its own system credential without changing live entries.
    fn stage_credentials(&self, added: Vec<KeyInput>) -> ConfigResult<Vec<Uuid>> {
        let mut created = Vec::new();
        for key in added {
            let id = Uuid::new_v4();
            let result = self.credential(id).and_then(|entry| {
                entry
                    .set_secret(key.secret.as_bytes())
                    .map_err(|_| "无法写入系统凭据库")
            });
            if let Err(error) = result {
                return Err(self.cleanup_failed_save(&created, error));
            }
            created.push(id);
        }
        Ok(created)
    }

    /// Rolls back only newly staged credentials when the profile was not published.
    fn cleanup_failed_save(&self, created: &[Uuid], error: &'static str) -> &'static str {
        match self.remove_credentials(created.iter().copied()) {
            Ok(()) => error,
            Err(_) => "配置未保存，未能清理本次新增的系统凭据",
        }
    }

    /// Loads the complete JSON file; only a genuinely missing file is empty.
    fn load(&self) -> ConfigResult<ConfigFile> {
        let file = match File::open(self.config_path()) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(ConfigFile::default());
            }
            Err(_) => return Err("无法读取 Agent 配置"),
        };
        let config: ConfigFile =
            serde_json::from_reader(BufReader::new(file)).map_err(|_| "Agent 配置格式不正确")?;
        let agents: BTreeSet<_> = config
            .agents
            .iter()
            .map(|saved| saved.profile.agent)
            .collect();
        if agents.len() != config.agents.len() {
            return Err("Agent 配置包含重复的 Agent");
        }
        Ok(config)
    }

    /// Atomically replaces both Agents' settings after writing and flushing the full document.
    fn persist(&self, config: &ConfigFile) -> io::Result<()> {
        use io::Write;
        let mut file = tempfile::NamedTempFile::new_in(&self.directory)?;
        serde_json::to_writer_pretty(file.as_file_mut(), config)?;
        file.as_file_mut().write_all(b"\n")?;
        file.as_file().sync_all()?;
        file.persist(self.config_path())?;
        Ok(())
    }

    /// Resolves the single file shared by both Agent records.
    fn config_path(&self) -> PathBuf {
        self.directory.join("agents.json")
    }

    /// Opens exactly one OS-owned API key by its public, opaque reference.
    fn credential(&self, id: Uuid) -> ConfigResult<Arc<keyring::Entry>> {
        #[cfg(test)]
        if let Some(vault) = &self.test_vault {
            return Ok(Arc::clone(vault.lock().unwrap().entry(id).or_insert_with(
                || {
                    let item = keyring::mock::default_credential_builder()
                        .build(None, self.credential_service, &id.to_string())
                        .unwrap();
                    Arc::new(keyring::Entry::new_with_credential(item))
                },
            )));
        }
        keyring::Entry::new(self.credential_service, &id.to_string())
            .map(Arc::new)
            .map_err(|_| "无法访问系统凭据库")
    }

    /// Resolves retained references once so validation and fetching use the same values.
    fn read_keys(&self, ids: &[Uuid]) -> Vec<(Uuid, ConfigResult<String>)> {
        ids.iter().map(|&id| (id, self.read_key(id))).collect()
    }

    /// Reads only the selected key, keeping retrieval failures scoped to that row.
    fn read_key(&self, id: Uuid) -> ConfigResult<String> {
        let bytes = self
            .credential(id)?
            .get_secret()
            .map_err(|_| "无法读取已保存的密钥")?;
        String::from_utf8(bytes).map_err(|_| "系统凭据格式不正确")
    }

    /// Attempts cleanup of every unreferenced key, even if one removal fails.
    fn remove_credentials(&self, ids: impl IntoIterator<Item = Uuid>) -> ConfigResult<()> {
        let mut result = Ok(());
        for id in ids {
            let removed = self
                .credential(id)
                .and_then(|entry| match entry.delete_credential() {
                    Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
                    Err(_) => Err("未能清理旧的系统凭据"),
                });
            if removed.is_err() {
                result = removed;
            }
        }
        result
    }
}

/// Resolves an edit against its own profile and origin before any credential access.
fn key_changes(
    previous: Option<&SavedProfile>,
    endpoint: &Url,
    changes: KeyChanges,
) -> ConfigResult<(Vec<Uuid>, Vec<KeyInput>)> {
    let reusable = previous
        .map(|profile| {
            model_url(&profile.profile.base_url).map(|url| url.origin() == endpoint.origin())
        })
        .transpose()?
        .unwrap_or(false);
    let known = previous
        .filter(|_| reusable)
        .map(|profile| profile.key_ids.as_slice())
        .unwrap_or_default();
    let removals: BTreeSet<_> = changes.remove.into_iter().collect();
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
        if !ids.insert(key.id)
            || key.secret.is_empty()
            || !key.secret.bytes().all(|byte| byte.is_ascii_graphic())
        {
            return Err("密钥行重复，或密钥为空、包含空白字符");
        }
        added.push(key);
    }
    if retained.is_empty() && added.is_empty() {
        return Err("请添加至少一把密钥");
    }
    Ok((retained, added))
}

/// Rejects equal normalized values before any upstream requests or credential writes.
fn validate_key_values(
    retained: &[(Uuid, ConfigResult<String>)],
    added: &[KeyInput],
) -> EditResult<()> {
    let mut seen = BTreeSet::new();
    for (id, secret) in retained {
        match secret {
            Ok(secret) if !seen.insert(secret.trim()) => {
                return Err(EditError {
                    error: "这把密钥已存在",
                    key: Some(*id),
                });
            }
            // Without the retained value, uniqueness of new keys cannot be established.
            Err(error) if !added.is_empty() => {
                return Err(EditError {
                    error,
                    key: Some(*id),
                });
            }
            _ => {}
        }
    }
    for key in added {
        if !seen.insert(key.secret.as_str()) {
            return Err(EditError {
                error: "这把密钥已存在",
                key: Some(key.id),
            });
        }
    }
    Ok(())
}

/// Uses Magpie's installed-directory convention, isolated under anew's name.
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

/// Verifies that each chosen model belongs to this catalog and has a valid override.
fn validate_selection(profile: &Profile) -> ConfigResult<()> {
    let catalog: BTreeSet<_> = profile.models.iter().map(|model| &model.id).collect();
    if catalog.len() != profile.models.len() || catalog.iter().any(|id| id.trim().is_empty()) {
        return Err("模型列表包含重复或无效的 ID");
    }
    let mut selected = BTreeSet::new();
    for model in &profile.selected {
        if !catalog.contains(&model.id)
            || !selected.insert(&model.id)
            || model.context_override == Some(0)
        {
            return Err("所选模型或上下文大小无效");
        }
    }
    Ok(())
}

#[derive(Deserialize)]
struct ModelPage {
    data: Vec<UpstreamModel>,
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

/// Builds a models URL without ever placing credentials in the request URL.
fn model_url(base_url: &str) -> ConfigResult<Url> {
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
    let path = if path.is_empty() {
        "/v1/models".to_owned()
    } else {
        format!("{path}/models")
    };
    url.set_path(&path);
    Ok(url)
}

/// Lists models with each key and merges successful results by their exact upstream ID.
fn fetch_models(
    agent: Agent,
    endpoint: &Url,
    keys: impl IntoIterator<Item = (Uuid, ConfigResult<String>)>,
) -> FetchResult {
    let client: ureq::Agent = ureq::Agent::config_builder()
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(15)))
        .build()
        .into();
    let mut models: BTreeMap<String, Model> = BTreeMap::new();
    let mut failures = Vec::new();
    let mut successful_keys = 0;
    for (key, secret) in keys {
        match secret.and_then(|secret| fetch_for_key(&client, agent, endpoint, &secret)) {
            Ok(available) => {
                successful_keys += 1;
                for model in available {
                    models
                        .entry(model.id.clone())
                        .and_modify(|existing| {
                            existing.upstream_context =
                                match (existing.upstream_context, model.upstream_context) {
                                    (Some(first), Some(second)) => Some(first.min(second)),
                                    (first, second) => first.or(second),
                                };
                            if existing.name == existing.id {
                                existing.name.clone_from(&model.name);
                            }
                        })
                        .or_insert(model);
                }
            }
            Err(reason) => failures.push(KeyFailure { key, reason }),
        }
    }
    FetchResult {
        models: models.into_values().collect(),
        failures,
        successful_keys,
    }
}

/// Uses the selected Agent's standard authentication and follows Anthropic model pagination.
fn fetch_for_key(
    client: &ureq::Agent,
    agent: Agent,
    endpoint: &Url,
    key: &str,
) -> ConfigResult<Vec<Model>> {
    let mut url = endpoint.clone();
    let mut models = Vec::new();
    let mut cursors = BTreeSet::new();
    for _ in 0..25 {
        let request = client.get(url.as_str());
        let request = match agent {
            Agent::Claude => request
                .header("x-api-key", key)
                .header("anthropic-version", "2023-06-01"),
            Agent::Gpt => request.header("Authorization", format!("Bearer {key}")),
        };
        let mut response = request.call().map_err(|_| "无法连接模型列表接口")?;
        if !response.status().is_success() {
            return Err(match response.status().as_u16() {
                401 | 403 => "上游拒绝这把密钥",
                429 => "上游限制了请求频率",
                _ => "上游模型列表请求失败",
            });
        }
        let page: ModelPage = response
            .body_mut()
            .with_config()
            .limit(4 * 1024 * 1024)
            .read_json()
            .map_err(|_| "上游模型列表格式不正确")?;
        for model in page.data {
            if model.id.trim().is_empty() {
                continue;
            }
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
            models.push(Model {
                id: model.id,
                name,
                upstream_context,
            });
        }
        if agent == Agent::Gpt || !page.has_more {
            return Ok(models);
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
        let endpoint = model_url(&base).unwrap();
        let rejected_id = Uuid::new_v4();
        let result = fetch_models(
            Agent::Gpt,
            &endpoint,
            [
                (Uuid::new_v4(), Ok("first".into())),
                (Uuid::new_v4(), Ok("second".into())),
                (rejected_id, Ok("failure".into())),
            ],
        );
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

    /// Checks Claude auth, pagination, and failure redaction when all keys fail.
    #[test]
    fn follows_claude_pages_and_reports_total_failure() {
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
                        .any(|entry| entry.field.equiv("x-api-key") && entry.value.as_str() == key)
                );
                assert!(
                    request
                        .headers()
                        .iter()
                        .any(|entry| entry.field.equiv("anthropic-version")
                            && entry.value.as_str() == "2023-06-01")
                );
                request
                    .respond(Response::from_string(body).with_status_code(status))
                    .unwrap();
            }
        });
        let endpoint = model_url(&base).unwrap();
        let models = fetch_models(
            Agent::Claude,
            &endpoint,
            [(Uuid::new_v4(), Ok("demo".into()))],
        )
        .models;
        let failed = fetch_models(
            Agent::Claude,
            &endpoint,
            [(Uuid::new_v4(), Ok("bad".into()))],
        );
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
            )
            .unwrap()
            .saved;
        let result = store
            .fetch(
                Agent::Gpt,
                &base_url,
                KeyChanges {
                    remove: vec![saved.key_ids[0]],
                    add: vec![],
                },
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
        store.set_enabled(Agent::Claude, true).unwrap();
        let before = fs::read(&config_path).unwrap();
        assert!(
            !before
                .windows(b"-fixture".len())
                .any(|window| window == b"-fixture")
        );
        // A deliberately old timestamp distinguishes a skipped write from identical JSON.
        File::open(&config_path)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_000_000))
            .unwrap();
        let modified = fs::metadata(&config_path).unwrap().modified().unwrap();
        let saved = store
            .save(make_profile(Agent::Claude), no_key_changes())
            .unwrap()
            .saved;
        assert!(saved.enabled && !saved.needs_restart);
        assert_eq!(
            fs::metadata(&config_path).unwrap().modified().unwrap(),
            modified
        );
        assert_eq!(fs::read(&config_path).unwrap(), before);
        let mut edited = make_profile(Agent::Claude);
        edited.name = "Changed provider".into();
        assert!(
            store
                .save(edited, no_key_changes())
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
                .save(make_profile(Agent::Claude), no_key_changes())
                .is_err()
        );
        assert!(store.set_enabled(Agent::Gpt, true).is_err());
        assert_eq!(fs::read(&config_path).unwrap(), damaged);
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
            )
            .unwrap()
            .saved;
        assert!(saved.needs_restart);
        assert_eq!(saved.key_ids, ids[1..]);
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
                        add: vec![]
                    }
                )
                .is_err()
        );
        assert!(
            store
                .fetch(
                    Agent::Claude,
                    "https://other.invalid/v1",
                    KeyChanges {
                        remove: vec![],
                        add: vec![]
                    }
                )
                .is_err()
        );
    }
}
