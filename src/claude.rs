use std::path::{Path, PathBuf};

use crate::{
    agent_config::{Agent, ConfigResult, EditResult, HarnessProfile, Store, check_writable},
    client_files::{lock, read, remove, replace},
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

pub const CREDENTIAL_COMMAND: &str = "--claude-gateway-credential";

const ID: &str = "0c01f2a8-e779-4674-9f0f-616e65773370";
const PROFILE: &str = "0c01f2a8-e779-4674-9f0f-616e65773370.json";
const META: &str = "_meta.json";
const RECORD: &str = "anew-claude-change.json";
const DRIFT: &str = "Claude Desktop 配置已被外部修改，未覆盖";

/// The local gateway settings read by Claude Desktop at launch.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaudeDesktopConfig {
    deployment_mode: String,
    inference_provider: String,
    inference_gateway_base_url: String,
    inference_gateway_auth_scheme: String,
    inference_credential_kind: String,
    #[cfg_attr(windows, serde(rename = "inferenceCredentialHelperWindows"))]
    inference_credential_helper: String,
    // Keep the old array readable so previously owned configurations can be replaced or restored.
    inference_credential_helper_args: Vec<String>,
    model_discovery_enabled: bool,
    inference_models: Vec<DesktopModel>,
    claude_ai_import: HistoryImport,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct HistoryImport {
    enabled: bool,
    banner_behavior: String,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct DesktopModel {
    name: String,
    label_override: String,
    #[serde(
        default,
        skip_serializing_if = "std::ops::Not::not",
        rename = "supports1m"
    )]
    supports_1m: bool,
    #[serde(
        default,
        skip_serializing_if = "std::ops::Not::not",
        rename = "prefer1m"
    )]
    prefer_1m: bool,
}

const MODE: &str = "claude_desktop_config.json";

#[derive(Serialize, Deserialize)]
struct Change {
    previous_id: Option<String>,
    previous_mode: Option<String>,
    had_mode_file: bool,
    had_meta_file: bool,
    profile: ClaudeDesktopConfig,
    pending_profile: Option<ClaudeDesktopConfig>,
}

/// Writes native settings that address only the local gateway before starting Claude Desktop.
pub fn launch<T>(
    store: &Store,
    home: &Path,
    check_closed: impl FnOnce() -> ConfigResult<()>,
    start: impl FnOnce() -> ConfigResult<T>,
) -> EditResult<T> {
    let _instance = store.lock()?;
    let saved = crate::gateway::launch_profile(store, Agent::Claude)?;
    let exe = std::env::current_exe().map_err(|_| "无法定位凭据助手")?;
    let profile = project(&saved, &exe, &store.canonical_directory()?)?;
    store.ensure_gateway_token(Agent::Claude)?;
    ensure_directory(home, true)?;
    let _target = lock(&home.join("anew-claude.lock"), true)?;
    check_closed()?;
    let library = home.join("configLibrary");
    ensure_directory(&library, true)?;
    apply(home, &library, profile)?;
    Ok(start()?)
}

pub fn restore(
    store: &Store,
    home: &Path,
    check_closed: impl FnOnce() -> ConfigResult<()>,
) -> EditResult<()> {
    let _instance = store.lock()?;
    ensure_directory(home, false)?;
    let _target = lock(&home.join("anew-claude.lock"), true)?;
    check_closed()?;
    let library = home.join("configLibrary");
    ensure_directory(&library, false)?;
    restore_in(home, &library)?;
    Ok(())
}

fn ensure_directory(path: &Path, create: bool) -> ConfigResult<()> {
    let error = "Claude Desktop 本地配置目录不可用";
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => Ok(()),
        Err(err) if create && err.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir(path).map_err(|_| error)
        }
        _ => Err(error),
    }
}

type JsonFile = (Option<Vec<u8>>, Map<String, Value>);

fn object(dir: &Path, name: &str) -> ConfigResult<JsonFile> {
    let bytes = read(dir, name)?;
    let object = bytes
        .as_deref()
        .map(serde_json::from_slice)
        .transpose()
        .map_err(|_| "Claude Desktop 配置不是有效的 JSON 对象")?
        .unwrap_or_default();
    Ok((bytes, object))
}

fn entry() -> Value {
    json!({"id": ID, "name": "anew"})
}

fn entries(meta: &mut Map<String, Value>) -> ConfigResult<&mut Vec<Value>> {
    meta.get_mut("entries")
        .and_then(Value::as_array_mut)
        .ok_or("Claude Desktop 配置库缺少有效的 entries")
}

fn string(object: &Map<String, Value>, key: &str) -> ConfigResult<Option<String>> {
    match object.get(key) {
        Some(Value::String(value)) => Ok(Some(value.clone())),
        None => Ok(None),
        _ => Err("Claude Desktop 配置含有无法识别的值，未覆盖"),
    }
}

fn set(object: &mut Map<String, Value>, key: &str, value: Option<String>) {
    if let Some(value) = value {
        object.insert(key.into(), value.into());
    } else {
        object.remove(key);
    }
}

fn bytes(value: &impl Serialize) -> ConfigResult<Vec<u8>> {
    serde_json::to_vec_pretty(value).map_err(|_| "无法生成 Claude Desktop 配置")
}

fn matches_profile(raw: &[u8], profile: &ClaudeDesktopConfig) -> ConfigResult<bool> {
    // Ignore JSON whitespace/order, but not any externally added fields.
    let actual: Value = serde_json::from_slice(raw).map_err(|_| DRIFT)?;
    Ok(actual == serde_json::to_value(profile).map_err(|_| DRIFT)?)
}

fn owned_entries(meta: &mut Map<String, Value>) -> ConfigResult<Vec<Value>> {
    Ok(entries(meta)?
        .iter()
        .filter(|e| e.get("id").and_then(Value::as_str) == Some(ID))
        .cloned()
        .collect())
}

fn apply(home: &Path, library: &Path, profile: ClaudeDesktopConfig) -> ConfigResult<()> {
    let (meta_disk, mut meta) = object(library, META)?;
    let (mode_disk, mut mode) = object(home, MODE)?;
    let profile_disk = read(library, PROFILE)?;
    let record_disk = read(home, RECORD)?;
    let id = string(&meta, "appliedId")?;
    let selected_mode = string(&mode, "deploymentMode")?;
    if meta_disk.is_none() {
        meta.insert("entries".into(), json!([]));
    }
    let current_entries = owned_entries(&mut meta)?;
    let profile_bytes = bytes(&profile)?;
    let mut change: Change;
    if let Some(record) = &record_disk {
        change = serde_json::from_slice(record).map_err(|_| "Claude Desktop 操作记录损坏")?;
        if change.pending_profile.is_some()
            || id.as_deref() != Some(ID)
            || selected_mode.as_deref() != Some("3p")
            || current_entries != [entry()]
            || !matches_profile(profile_disk.as_deref().ok_or(DRIFT)?, &change.profile)?
        {
            return Err("Claude Desktop 配置已改变或操作未完成，请检查后执行还原");
        }
        if matches_profile(profile_disk.as_deref().ok_or(DRIFT)?, &profile)? {
            return Ok(());
        }
        change.pending_profile = Some(profile);
        let pending_record = bytes(&change)?;
        replace(home, RECORD, Some(record), &pending_record)?;
        replace(library, PROFILE, profile_disk.as_deref(), &profile_bytes)?;
        change.profile = change.pending_profile.take().ok_or(DRIFT)?;
        return replace(home, RECORD, Some(&pending_record), &bytes(&change)?);
    }
    if profile_disk.is_some() || !current_entries.is_empty() || id.as_deref() == Some(ID) {
        return Err("Claude Desktop 已存在同名配置，未覆盖");
    }
    if !matches!(selected_mode.as_deref(), None | Some("1p" | "3p" | "any")) {
        return Err("Claude Desktop 部署模式不受支持，未覆盖");
    }
    change = Change {
        previous_id: id,
        previous_mode: selected_mode,
        had_mode_file: mode_disk.is_some(),
        had_meta_file: meta_disk.is_some(),
        profile,
        pending_profile: None,
    };
    entries(&mut meta)?.push(entry());
    set(&mut meta, "appliedId", Some(ID.into()));
    set(&mut mode, "deploymentMode", Some("3p".into()));
    check_writable(&library.join(META))
        .and_then(|_| check_writable(&home.join(MODE)))
        .map_err(|_| "Claude Desktop 配置不可写")?;
    replace(home, RECORD, None, &bytes(&change)?)?;
    replace(library, PROFILE, None, &profile_bytes)?;
    replace(library, META, meta_disk.as_deref(), &bytes(&meta)?)?;
    replace(home, MODE, mode_disk.as_deref(), &bytes(&mode)?)
}

fn restore_in(home: &Path, library: &Path) -> ConfigResult<()> {
    let record = read(home, RECORD)?.ok_or("没有待还原的 Claude Desktop 配置")?;
    let change: Change =
        serde_json::from_slice(&record).map_err(|_| "Claude Desktop 操作记录损坏")?;
    let (meta_disk, mut meta) = object(library, META)?;
    let (mode_disk, mut mode) = object(home, MODE)?;
    let profile_disk = read(library, PROFILE)?;
    let id = string(&meta, "appliedId")?;
    let selected_mode = string(&mode, "deploymentMode")?;
    if meta_disk.is_none() && !change.had_meta_file {
        meta.insert("entries".into(), json!([]));
    }
    let current_entries = owned_entries(&mut meta)?;
    if (id.as_deref() != Some(ID) && id != change.previous_id)
        || (!current_entries.is_empty() && current_entries != [entry()])
        || (selected_mode.as_deref() != Some("3p") && selected_mode != change.previous_mode)
    {
        return Err(DRIFT);
    }
    if let Some(raw) = &profile_disk {
        let mut known = matches_profile(raw, &change.profile)?;
        if let Some(pending) = &change.pending_profile {
            known |= matches_profile(raw, pending)?;
        }
        if !known {
            return Err(DRIFT);
        }
    }
    let restore_meta = id.as_deref() == Some(ID) || !current_entries.is_empty();
    if restore_meta
        && let Some(previous) = &change.previous_id
        && !entries(&mut meta)?
            .iter()
            .any(|entry| entry.get("id").and_then(Value::as_str) == Some(previous))
    {
        return Err("原 Claude Desktop 配置已不存在，未切换配置库");
    }
    if selected_mode != change.previous_mode {
        set(&mut mode, "deploymentMode", change.previous_mode);
        if mode.is_empty() && !change.had_mode_file {
            remove(home, MODE, mode_disk.as_deref())?;
        } else {
            replace(home, MODE, mode_disk.as_deref(), &bytes(&mode)?)?;
        }
    }
    if restore_meta {
        set(&mut meta, "appliedId", change.previous_id);
        entries(&mut meta)?.retain(|e| e.get("id").and_then(Value::as_str) != Some(ID));
        if !change.had_meta_file && meta.len() == 1 && entries(&mut meta)?.is_empty() {
            remove(library, META, meta_disk.as_deref())?;
        } else {
            replace(library, META, meta_disk.as_deref(), &bytes(&meta)?)?;
        }
    }
    remove(library, PROFILE, profile_disk.as_deref())?;
    remove(home, RECORD, Some(&record))
}

/// Projects a local gateway origin and a supplier-qualified model catalog.
fn project(
    saved: &HarnessProfile,
    executable: &Path,
    directory: &Path,
) -> ConfigResult<ClaudeDesktopConfig> {
    let mut inference_models = Vec::with_capacity(saved.models.len());
    for model in &saved.models {
        if model.context_override.is_some() {
            return Err("Claude Desktop 不支持所选的逐模型上下文覆盖，请将所选模型改为自动");
        }
        // Native Claude Desktop can express 1M, not arbitrary token counts.
        let one_million = model.upstream_context == Some(1_000_000);
        inference_models.push(DesktopModel {
            name: model.alias.clone(),
            label_override: model.name.clone(),
            supports_1m: one_million,
            prefer_1m: one_million,
        });
    }
    let executable = executable
        .to_str()
        .filter(|_| executable.is_absolute())
        .ok_or("无法表示凭据助手的绝对路径")?;
    let directory = directory
        .to_str()
        .filter(|dir| {
            !dir.chars()
                .any(|ch| ch == '"' || ch == '%' || ch.is_control())
        })
        .ok_or("Agent 配置目录包含 Claude Desktop 凭据助手不支持的字符")?;
    Ok(ClaudeDesktopConfig {
        deployment_mode: "3p".into(),
        inference_provider: "gateway".into(),
        inference_gateway_base_url: format!("http://{}", saved.address),
        inference_gateway_auth_scheme: "x-api-key".into(),
        inference_credential_kind: "helper-script".into(),
        inference_credential_helper: executable.into(),
        inference_credential_helper_args: vec![CREDENTIAL_COMMAND.into(), directory.into()],
        model_discovery_enabled: false,
        inference_models,
        // Let the native importer offer a user-reviewed copy.
        // Automatic 3P import is broader than history (e.g. scheduled tasks).
        claude_ai_import: HistoryImport {
            enabled: true,
            banner_behavior: "detect".into(),
        },
    })
}

/// Emits the local Claude gateway token in the native helper format.
pub fn credential(directory: PathBuf) -> ConfigResult<()> {
    let token = Store::credential_helper(directory)?.gateway_token(Agent::Claude)?;
    #[derive(Serialize)]
    struct HelperReply<'a> {
        token: &'a str,
    }
    // stdout is the credential-helper protocol. This is not a panel response.
    serde_json::to_writer(
        std::io::stdout().lock(),
        &HelperReply {
            token: token.trim(),
        },
    )
    .map_err(|_| "无法返回 Claude Desktop 凭据")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_config::{HarnessModel, Model, Profile, Selection};
    use uuid::Uuid;

    fn profile() -> Profile {
        Profile {
            agent: Agent::Claude,
            name: "fixture".into(),
            base_url: "https://demo.invalid/team/v1".into(),
            models: ["claude-sonnet-5", "claude-opus-4-8", "unselected"]
                .into_iter()
                .map(|id| Model {
                    id: id.into(),
                    name: id.into(),
                    upstream_context: Some(200_000),
                })
                .collect(),
            selected: ["claude-opus-4-8", "claude-sonnet-5"]
                .into_iter()
                .map(|id| Selection {
                    id: id.into(),
                    context_override: None,
                    compact_percent: None,
                })
                .collect(),
        }
    }

    #[test]
    fn writes_native_claude_settings_before_start_and_restores_other_profiles() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::for_test(root.path().join("agent"));
        let home = root.path().join("Claude-3p");
        let library = home.join("configLibrary");
        std::fs::create_dir_all(&library).unwrap();
        let other = json!({"id":"other", "name":"Existing profile"});
        std::fs::write(
            library.join(META),
            bytes(&json!({"entries":[other], "appliedId":"other"})).unwrap(),
        )
        .unwrap();
        std::fs::write(
            home.join(MODE),
            br#"{"deploymentMode":"1p","unowned":true}"#,
        )
        .unwrap();
        let key = Uuid::new_v4();
        let first = store
            .save(
                profile(),
                serde_json::from_value(json!({"add":[{"id": key, "secret":"test-only-token"}]}))
                    .unwrap(),
                None,
            )
            .unwrap()
            .saved;
        assert!(
            launch(
                &store,
                &home,
                || Ok(()),
                || -> ConfigResult<()> { panic!("disabled profile started") }
            )
            .is_err()
        );
        assert!(!library.join(PROFILE).exists());
        let _gateway = crate::gateway::test_listener(&store);
        let address = store.gateway().unwrap().settings.address();
        let saved = store
            .set_enabled(Agent::Claude, true, Some(first.revision))
            .unwrap()
            .saved;
        assert!(
            launch(
                &store,
                &home,
                || Err("client is busy"),
                || -> ConfigResult<()> { panic!("busy client started") }
            )
            .is_err()
        );
        assert!(!library.join(PROFILE).exists());
        launch(
            &store,
            &home,
            || Ok(()),
            || {
                let (_, meta) = object(&library, META).unwrap();
                let (_, mode) = object(&home, MODE).unwrap();
                let (raw, current) = object(&library, PROFILE).unwrap();
                assert_eq!(meta["appliedId"], ID);
                assert_eq!(meta["entries"], json!([other, entry()]));
                assert_eq!(mode["deploymentMode"], "3p");
                assert_eq!(
                    current["inferenceGatewayBaseUrl"],
                    format!("http://{address}")
                );
                assert_eq!(current["inferenceGatewayAuthScheme"], "x-api-key");
                let models = current["inferenceModels"].as_array().unwrap();
                assert_eq!(models.len(), 2);
                assert_eq!(models[0]["labelOverride"], "fixture / claude-opus-4-8");
                assert_eq!(models[1]["labelOverride"], "fixture / claude-sonnet-5");
                assert!(models.iter().all(|model| {
                    model["name"]
                        .as_str()
                        .unwrap()
                        .starts_with("anthropic/anew-")
                }));
                assert_ne!(models[0]["name"], models[1]["name"]);
                assert_eq!(
                    current["claudeAiImport"],
                    json!({"enabled":true,"bannerBehavior":"detect"})
                );
                let args = current["inferenceCredentialHelperArgs"].as_array().unwrap();
                assert_eq!(args.len(), 2);
                assert_eq!(args[0], CREDENTIAL_COMMAND);
                let raw = String::from_utf8(raw.unwrap()).unwrap();
                assert!(!raw.contains("demo.invalid"));
                assert!(!raw.contains(&store.gateway_token(Agent::Claude).unwrap()));
                Ok(())
            },
        )
        .unwrap();
        let mut edited = profile();
        edited.selected.reverse();
        store
            .save(
                edited,
                serde_json::from_value(json!({})).unwrap(),
                Some(saved.revision),
            )
            .unwrap();
        launch(
            &store,
            &home,
            || Ok(()),
            || {
                let (_, current) = object(&library, PROFILE).unwrap();
                assert_eq!(
                    current["inferenceModels"][0]["labelOverride"],
                    "fixture / claude-sonnet-5"
                );
                Ok(())
            },
        )
        .unwrap();
        let (original, mut managed) = object(&library, PROFILE).unwrap();
        managed.insert("foreignEdit".into(), json!(true));
        let edited = bytes(&managed).unwrap();
        std::fs::write(library.join(PROFILE), &edited).unwrap();
        assert!(restore(&store, &home, || Ok(())).is_err());
        assert_eq!(std::fs::read(library.join(PROFILE)).unwrap(), edited);
        std::fs::write(library.join(PROFILE), original.unwrap()).unwrap();
        restore(&store, &home, || Ok(())).unwrap();
        let (_, meta) = object(&library, META).unwrap();
        let (_, mode) = object(&home, MODE).unwrap();
        assert_eq!(meta["appliedId"], "other");
        assert_eq!(meta["entries"], json!([other]));
        assert_eq!(mode["deploymentMode"], "1p");
        assert_eq!(mode["unowned"], true);
        assert!(!library.join(PROFILE).exists());
        assert!(!home.join(RECORD).exists());
    }

    #[test]
    fn projects_native_one_million_mode_and_rejects_arbitrary_overrides() {
        let mut saved = HarnessProfile {
            address: "127.0.0.1:47124".parse().unwrap(),
            models: vec![HarnessModel {
                alias: "anthropic/anew-example".into(),
                name: "fixture".into(),
                upstream_context: Some(1_000_000),
                context_override: None,
            }],
        };
        let executable = std::env::current_exe().unwrap();
        let config = project(&saved, &executable, executable.parent().unwrap()).unwrap();
        assert_eq!(config.inference_gateway_base_url, "http://127.0.0.1:47124");
        assert_eq!(
            serde_json::to_value(&config.inference_models[0]).unwrap(),
            json!({"name":"anthropic/anew-example","labelOverride":"fixture","supports1m":true,"prefer1m":true})
        );
        saved.models[0].context_override = Some(274_000);
        assert!(
            matches!(project(&saved, &executable, executable.parent().unwrap()), Err(reason) if reason.contains("上下文"))
        );
    }
}
