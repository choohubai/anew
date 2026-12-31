//! Native Codex configuration; history changes are limited to isolated homes.
use std::{
    fs::{self, File},
    io::{self, Write},
    path::{Path, PathBuf},
};

use ring::digest::SHA256;
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use toml_edit::{DocumentMut, Item, Table, value};
use uuid::Uuid;

use crate::{
    agent_config::{Agent, ConfigResult, EditResult, HarnessProfile, Store, check_writable},
    client_files::{lock, read, regular, remove, replace},
};

pub const CREDENTIAL_COMMAND: &str = "--codex-gateway-credential";
const ORIGINAL: &str = "openai";
const CATALOG: &str = "anew-models.json";
const CONFIG_RECORD: &str = "anew-config-change.json";
const HISTORY_RECORD: &str = "anew-history-change.json";
const CONFIG: &str = "config.toml";
const MAX_THREADS: usize = 64;
const ROOT_KEYS: [&str; 3] = ["model", "model_provider", "model_catalog_json"];
const DRIFT: &str = "Codex 配置已被外部修改，未覆盖；请核对当前设置";

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Isolated,
    #[cfg(windows)]
    StoreApp,
}

/// Applies native Codex settings that target only the configured local gateway.
pub fn launch<T>(
    store: &Store,
    home: &Path,
    target: Target,
    threads: Vec<Uuid>,
    check_closed: impl FnOnce() -> ConfigResult<()>,
    start: impl FnOnce() -> ConfigResult<T>,
) -> EditResult<T> {
    if target != Target::Isolated && !threads.is_empty() {
        return Err(
            "商店版启动只写模型配置；--import 仅支持独立 Codex 目录，未修改默认历史".into(),
        );
    }
    let _instance = store.lock()?;
    let saved = crate::gateway::launch_profile(store, Agent::Gpt)?;
    let executable = std::env::current_exe().map_err(|_| "无法定位 Codex 凭据助手")?;
    let directory = store.canonical_directory()?;
    let (provider, edit, catalog) = project(&saved, &executable, &directory, home, target)?;
    store.ensure_gateway_token(Agent::Gpt)?;
    if target != Target::Isolated && overlaps(home, &directory) {
        return Err("Codex 配置目录不能与 Agent 配置目录重叠".into());
    }
    let _target = if target != Target::Isolated && !home.is_dir() {
        check_closed()?;
        fs::create_dir(home).map_err(|_| "无法创建商店版 Codex 配置目录")?;
        lock(&home.join("anew-codex.lock"), true)?
    } else {
        let target_lock = lock(&home.join("anew-codex.lock"), true)?;
        check_closed()?;
        target_lock
    };
    let apply_settings = || apply(home, target, &provider, edit, catalog);
    if threads.is_empty() {
        apply_settings()?;
    } else {
        import(home, &threads, &provider, apply_settings)?;
    }
    Ok(start()?)
}

pub fn restore_settings(
    store: &Store,
    home: &Path,
    check_closed: impl FnOnce() -> ConfigResult<()>,
) -> EditResult<()> {
    if overlaps(home, &store.canonical_directory()?) {
        return Err("Codex 配置目录不能与 Agent 配置目录重叠".into());
    }
    with_target(store, home, || {
        check_closed()?;
        Ok(restore(home)?)
    })
}

pub fn undo_history(
    store: &Store,
    home: &Path,
    check_closed: impl FnOnce() -> ConfigResult<()>,
) -> EditResult<usize> {
    with_target(store, home, || {
        check_closed()?;
        Ok(undo_import(home)?)
    })
}

pub fn isolated_home(store: &Store, desktop_home: &Path, default: &Path) -> ConfigResult<PathBuf> {
    let supplied = std::env::var_os("ANEW_CODEX_HOME").ok_or("未设置隔离的 Codex 目录")?;
    let path = PathBuf::from(supplied);
    if !path.is_absolute() {
        return Err("隔离的 Codex 目录必须是绝对路径");
    }
    let path = path.canonicalize().map_err(|_| "隔离的 Codex 目录不存在")?;
    let own = store.canonical_directory()?;
    if !path.is_dir()
        || overlaps(&path, desktop_home)
        || overlaps(&path, default)
        || overlaps(&path, &own)
    {
        return Err("请使用独立的 Codex 目录，不能使用桌面 Codex 常用目录或 Agent 配置目录");
    }
    Ok(path)
}

pub fn default_home(profile: &Path) -> ConfigResult<PathBuf> {
    let default = profile
        .canonicalize()
        .map_err(|_| "无法解析默认 Codex 主目录")?
        .join(".codex");
    match default.canonicalize() {
        Ok(dir) if dir.is_dir() => Ok(dir),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(default),
        _ => Err("无法检查默认 Codex 目录"),
    }
}

fn overlaps(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

/// Keeps Codex session identity stable across upstream and listen-address edits.
fn provider_id(directory: &Path) -> String {
    use std::fmt::Write as _;
    let mut identity = ring::digest::Context::new(&SHA256);
    identity.update(directory.as_os_str().as_encoded_bytes());
    let mut id = String::from("anew-");
    for byte in identity.finish().as_ref() {
        write!(id, "{byte:02x}").expect("writing to a String cannot fail");
    }
    id
}

fn with_target<T>(
    store: &Store,
    home: &Path,
    action: impl FnOnce() -> EditResult<T>,
) -> EditResult<T> {
    // Same lock order for launch preparation, restore and history changes.
    let _instance = store.lock()?;
    let _target = lock(&home.join("anew-codex.lock"), true)?;
    action()
}

/// Emits the local Codex gateway token in the native helper format.
pub fn credential(directory: PathBuf) -> ConfigResult<()> {
    let token = Store::credential_helper(directory)?.gateway_token(Agent::Gpt)?;
    // Codex command authentication expects only a bearer token, unlike Claude Desktop.
    writeln!(io::stdout().lock(), "{}", token.trim()).map_err(|_| "无法返回 Codex 凭据")
}

/// Builds the catalog and native connection settings without exposing upstream credentials.
fn project(
    saved: &HarnessProfile,
    exe: &Path,
    directory: &Path,
    home: &Path,
    target: Target,
) -> ConfigResult<(String, DocumentMut, Vec<u8>)> {
    let path = |p: &Path| -> ConfigResult<String> {
        p.to_str()
            .filter(|_| p.is_absolute())
            .map(str::to_owned)
            .ok_or("无法表示凭据助手的绝对路径")
    };
    let id = provider_id(directory);
    let mut models: Vec<Value> = Vec::new();
    for (priority, model) in saved.models.iter().enumerate() {
        let context = model
            .context_override
            .or(model.upstream_context)
            .unwrap_or(274_000);
        if context == 0 || context > i64::MAX as u64 {
            return Err("所选模型的上下文大小不能写入 Codex 目录");
        }
        // Native ModelsResponse schema. Tool and modality capabilities beyond
        // the base Responses contract are not inferred from a /models entry.
        models.push(json!({
            "slug": model.alias, "display_name": model.name, "description": model.name,
            "base_instructions": "You are a coding assistant. Help the user with their software engineering task.",
            "default_reasoning_level": null, "supported_reasoning_levels": [],
            "shell_type": "unified_exec", "visibility": "list", "supported_in_api": true,
            "priority": priority, "context_window": context,
            "effective_context_window_percent": 95,
            "support_verbosity": false, "default_verbosity": null,
            "apply_patch_tool_type": "freeform", "supports_parallel_tool_calls": false,
            "supports_reasoning_summaries": false, "supports_reasoning_summary_parameter": false,
            "experimental_supported_tools": [], "input_modalities": ["text"],
            "node_repl_auto_review_required": false, "node_repl_disabled": false,
            "truncation_policy": {"mode": "tokens", "limit": 10000}
        }));
    }
    let first = saved.models.first().ok_or("请先保存至少一个已选模型")?;
    let mut edit = DocumentMut::new();
    edit["model"] = value(&first.alias);
    edit["model_provider"] = value(&id);
    // The Windows Store launch uses a catalog path relative to CODEX_HOME.
    edit["model_catalog_json"] = if target == Target::Isolated {
        value(path(&home.join(CATALOG))?)
    } else {
        value(CATALOG)
    };
    let mut provider = Table::new();
    // Prefix the display name to avoid selecting a built-in auth mode by name.
    provider["name"] = value("anew 本地网关");
    provider["base_url"] = value(format!("http://{}/v1", saved.address));
    provider["wire_api"] = value("responses");
    let mut auth = Table::new();
    auth["command"] = value(path(exe)?);
    let mut args = toml_edit::Array::new();
    args.push(CREDENTIAL_COMMAND);
    args.push(path(directory)?);
    auth["args"] = value(args);
    auth["timeout_ms"] = value(5000);
    auth["refresh_interval_ms"] = value(0);
    provider["auth"] = Item::Table(auth);
    edit["model_providers"][&id] = Item::Table(provider);
    let catalog = serde_json::to_vec_pretty(&json!({"models": models}))
        .map_err(|_| "无法生成 Codex 模型目录")?;
    Ok((id, edit, catalog))
}

/// Contains only settings owned by anew, never the complete client config or auth.
#[derive(Deserialize, Serialize)]
struct ConfigChange {
    provider: String,
    original_exists: bool,
    had_providers: bool,
    before: String,
    applied: String,
    catalog: Vec<u8>,
    pending: Option<PendingConfig>,
}

#[derive(Deserialize, Serialize)]
struct PendingConfig {
    applied: String,
    catalog: Vec<u8>,
}

fn owned(doc: &DocumentMut, id: &str) -> DocumentMut {
    let mut part = DocumentMut::new();
    for key in ROOT_KEYS {
        if let Some(item) = doc.get(key) {
            part[key] = item.clone();
        }
    }
    if let Some(provider) = doc.get("model_providers").and_then(|p| p.get(id)) {
        part["model_providers"][id] = provider.clone();
    }
    part
}

fn merge(
    doc: &mut DocumentMut,
    section: &DocumentMut,
    id: &str,
    keep_provider_table: bool,
) -> ConfigResult<()> {
    for key in ROOT_KEYS {
        if let Some(value) = section.get(key) {
            doc[key] = value.clone();
        } else {
            doc.remove(key);
        }
    }
    if let Some(provider) = section.get("model_providers").and_then(|p| p.get(id)) {
        if !doc.contains_key("model_providers") {
            doc["model_providers"] = Item::Table(Table::new());
        }
        doc["model_providers"]
            .as_table_like_mut()
            .ok_or("Codex model_providers 不是可编辑的表")?
            .insert(id, provider.clone());
    } else if let Some(providers) = doc
        .get_mut("model_providers")
        .and_then(Item::as_table_like_mut)
    {
        providers.remove(id);
        if !keep_provider_table && providers.is_empty() {
            doc.remove("model_providers");
        }
    }
    Ok(())
}

impl ConfigChange {
    fn is_applied(&self, home: &Path, doc: &DocumentMut) -> ConfigResult<bool> {
        Ok(self.pending.is_none()
            && owned(doc, &self.provider).to_string() == self.applied
            && read(home, CATALOG)?.as_deref() == Some(self.catalog.as_slice()))
    }
}

fn check_sqlite_home(doc: &DocumentMut) -> ConfigResult<()> {
    if doc.contains_key("sqlite_home") {
        return Err("隔离 Codex 配置不能设置 sqlite_home；启动与历史操作必须使用同一目录");
    }
    Ok(())
}

fn check_active_files(home: &Path, config: Option<&[u8]>, catalog: &[u8]) -> ConfigResult<()> {
    if read(home, CONFIG)?.as_deref() != config || read(home, CATALOG)?.as_deref() != Some(catalog)
    {
        return Err(DRIFT);
    }
    Ok(())
}

fn apply(
    home: &Path,
    target: Target,
    id: &str,
    edit: DocumentMut,
    catalog: Vec<u8>,
) -> ConfigResult<()> {
    let (before_disk, mut doc) = config(home)?;
    if target == Target::Isolated {
        check_sqlite_home(&doc)?;
    }
    if [
        "profile",
        "profiles",
        "model_context_window",
        "model_max_context_window",
        "model_auto_compact_token_limit",
    ]
    .iter()
    .any(|key| doc.contains_key(key))
    {
        return Err("Codex 已有配置档或全局上下文设置，未覆盖");
    }
    let record_disk = read(home, CONFIG_RECORD)?;
    if let Some(record_disk) = &record_disk {
        let mut change: ConfigChange = parse_record(record_disk)?;
        if !change.is_applied(home, &doc)? {
            return Err("Codex 配置已改变或操作未完成，请检查后执行还原");
        }
        if change.provider != id {
            return Err("Codex 仍使用旧的供应商身份；请撤销已有历史导入并还原配置后再接入本地网关");
        }
        merge(&mut doc, &edit, id, change.had_providers)?;
        let text = doc.to_string();
        let applied = owned(&parse(&text)?, id).to_string();
        if change.applied == applied && change.catalog == catalog {
            return check_active_files(home, before_disk.as_deref(), &catalog);
        }
        let changed_config = change.applied != applied;
        if !changed_config {
            check_active_files(home, before_disk.as_deref(), &change.catalog)?;
        }
        change.pending = Some(PendingConfig { applied, catalog });
        let pending_record = serde_json::to_vec(&change).map_err(|_| "无法生成 Codex 操作记录")?;
        replace(home, CONFIG_RECORD, Some(record_disk), &pending_record)?;
        let next = change.pending.take().ok_or(DRIFT)?;
        if change.catalog != next.catalog {
            replace(home, CATALOG, Some(&change.catalog), &next.catalog)?;
        }
        let expected_config = if changed_config {
            replace(home, CONFIG, before_disk.as_deref(), text.as_bytes())?;
            Some(text.as_bytes())
        } else {
            before_disk.as_deref()
        };
        check_active_files(home, expected_config, &next.catalog)?;
        change.applied = next.applied;
        change.catalog = next.catalog;
        let complete = serde_json::to_vec(&change).map_err(|_| "无法生成 Codex 操作记录")?;
        return replace(home, CONFIG_RECORD, Some(&pending_record), &complete);
    }
    if target != Target::Isolated && doc.contains_key("model_catalog_json") {
        return Err("Codex 已有自定义模型目录，未覆盖");
    }
    if doc.get("model_providers").and_then(|p| p.get(id)).is_some()
        || read(home, CATALOG)?.is_some()
    {
        return Err("Codex 已存在同名供应商或模型目录，未覆盖");
    }
    if doc
        .get("model_provider")
        .is_some_and(|item| item.as_str() != Some(ORIGINAL))
    {
        return Err("Codex 已有其他供应商，未覆盖");
    }
    if ROOT_KEYS
        .iter()
        .any(|key| doc.get(key).is_some_and(|item| item.as_str().is_none()))
    {
        return Err("Codex 模型配置不是字符串，未覆盖");
    }
    let had_providers = doc.contains_key("model_providers");
    let before = owned(&doc, id).to_string();
    merge(&mut doc, &edit, id, had_providers)?;
    let next = doc.to_string();
    // Snapshot the serialized form, since TOML inserts formatting on output.
    let next_doc = parse(&next)?;
    let change = ConfigChange {
        provider: id.into(),
        original_exists: before_disk.is_some(),
        had_providers,
        before,
        applied: owned(&next_doc, id).to_string(),
        catalog,
        pending: None,
    };
    check_writable(&home.join(CONFIG)).map_err(|_| "Codex 配置不可写")?;
    record(home, CONFIG_RECORD, &change)?;
    replace(home, CATALOG, None, &change.catalog)?;
    replace(home, CONFIG, before_disk.as_deref(), next.as_bytes())?;
    check_active_files(home, Some(next.as_bytes()), &change.catalog)
}

fn restore(home: &Path) -> ConfigResult<()> {
    if read(home, HISTORY_RECORD)?.is_some() {
        return Err("请先撤销历史导入，再还原 Codex 配置");
    }
    let record = read(home, CONFIG_RECORD)?.ok_or("没有待还原的 Codex 配置")?;
    let change: ConfigChange = parse_record(&record)?;
    let (disk, mut doc) = config(home)?;
    let id = &change.provider;
    let current = owned(&doc, id).to_string();
    let catalog = read(home, CATALOG)?;
    let pending_config = change
        .pending
        .as_ref()
        .is_some_and(|next| current == next.applied);
    if catalog.as_ref().is_some_and(|bytes| {
        *bytes != change.catalog
            && !change
                .pending
                .as_ref()
                .is_some_and(|next| *bytes == next.catalog)
    }) || (current != change.applied && current != change.before && !pending_config)
    {
        return Err(DRIFT);
    }
    // Before/after matching allows recovery after a stopped worker, including a
    // crash between publishing the catalog and publishing config.toml.
    if current != change.before {
        merge(&mut doc, &parse(&change.before)?, id, change.had_providers)?;
        let text = doc.to_string();
        if !change.original_exists && text.is_empty() {
            remove(home, CONFIG, disk.as_deref())?;
        } else {
            replace(home, CONFIG, disk.as_deref(), text.as_bytes())?;
        }
    }
    if let Some(catalog) = catalog {
        remove(home, CATALOG, Some(&catalog))?;
    }
    remove(home, CONFIG_RECORD, Some(&record))
}

#[derive(Deserialize, Serialize)]
struct HistoryChange {
    provider: String,
    threads: Vec<Uuid>,
}

pub fn parse_threads(args: impl Iterator<Item = String>) -> ConfigResult<Vec<Uuid>> {
    let ids = args
        .take(MAX_THREADS + 1)
        .map(|arg| Uuid::parse_str(&arg).map_err(|_| "Codex 会话 ID 无效"))
        .collect::<Result<Vec<_>, _>>()?;
    validate_threads(&ids)?;
    Ok(ids)
}

fn validate_threads(ids: &[Uuid]) -> ConfigResult<()> {
    if ids.is_empty()
        || ids.len() > MAX_THREADS
        || ids.iter().collect::<std::collections::BTreeSet<_>>().len() != ids.len()
        || ids.iter().any(Uuid::is_nil)
    {
        return Err("请输入 1 至 64 个不重复的有效 Codex 会话 ID");
    }
    Ok(())
}

fn import(
    home: &Path,
    ids: &[Uuid],
    provider: &str,
    apply_settings: impl FnOnce() -> ConfigResult<()>,
) -> ConfigResult<()> {
    validate_threads(ids)?;
    if read(home, HISTORY_RECORD)?.is_some() {
        return Err("已有一批历史导入记录，请先撤销该批次");
    }
    check_sqlite_home(&config(home)?.1)?;
    let _coordination = idle_threads(home, ids)?;
    let mut db = history_db(home)?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| "Codex 会话库正在使用或无法开启事务")?;
    for id in ids {
        let current = history_provider(&tx, *id)?.ok_or("隔离目录中找不到所选 Codex 会话")?;
        if current != ORIGINAL {
            return Err("所选会话不属于 OpenAI 供应商，未导入");
        }
        retag(&tx, *id, ORIGINAL, provider)?;
    }
    // An invalid or busy batch cannot publish settings, and a failed settings
    // apply rolls back the uncommitted changes to the history database.
    apply_settings()?;
    record(
        home,
        HISTORY_RECORD,
        &HistoryChange {
            provider: provider.into(),
            threads: ids.to_vec(),
        },
    )?;
    tx.commit()
        .map_err(|_| "未能确认历史导入，记录已保留以便撤销")
}

fn undo_import(home: &Path) -> ConfigResult<usize> {
    let record = read(home, HISTORY_RECORD)?.ok_or("没有待撤销的 Codex 历史导入")?;
    let change: HistoryChange = parse_record(&record)?;
    validate_threads(&change.threads)?;
    check_sqlite_home(&config(home)?.1)?;
    let _coordination = idle_threads(home, &change.threads)?;
    let mut db = history_db(home)?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| "Codex 会话库正在使用或无法开启事务")?;
    let mut changed = 0;
    for id in change.threads {
        match history_provider(&tx, id)?.as_deref() {
            Some(current) if current == change.provider => {
                retag(&tx, id, &change.provider, ORIGINAL)?;
                changed += 1;
            }
            // Already removed by the user, or never committed by the import.
            None | Some(ORIGINAL) => {}
            Some(_) => return Err("会话供应商已被外部修改，未撤销该批次"),
        }
    }
    tx.commit().map_err(|_| "未能确认历史撤销，记录已保留")?;
    remove(home, HISTORY_RECORD, Some(&record))?;
    Ok(changed)
}

// The native rollout coordinator takes a home lock before taking any thread
// writer lock. Hold it through the SQLite commit; a probe alone would race.
fn idle_threads(home: &Path, ids: &[Uuid]) -> ConfigResult<File> {
    let dir = home.join("thread-writer-locks");
    if !fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir()) {
        return Err("客户端未提供可识别的会话锁，未修改历史");
    }
    let coordination = lock(&dir.join(".coordination.lock"), false)?;
    for id in ids {
        let path = dir.join(format!("{id}.lock"));
        if regular(&path)? {
            lock(&path, false).map_err(|_| "所选会话仍在使用中，请完全退出客户端后重试")?;
        }
    }
    Ok(coordination)
}

fn history_db(home: &Path) -> ConfigResult<Connection> {
    let path = home.join("state_5.sqlite");
    if !regular(&path)? {
        return Err("找不到受支持的 Codex 会话库 state_5.sqlite");
    }
    for file in [
        "state_5.sqlite-wal",
        "state_5.sqlite-shm",
        "state_5.sqlite-journal",
    ] {
        regular(&home.join(file))?;
    }
    let db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|_| "无法打开 Codex 会话库")?;
    db.busy_timeout(std::time::Duration::ZERO)
        .map_err(|_| "无法设置 Codex 会话库锁")?;
    Ok(db)
}

fn history_provider(db: &Connection, id: Uuid) -> ConfigResult<Option<String>> {
    let row: Option<(String, String)> = db
        .query_row(
            "SELECT model_provider, history_mode FROM threads WHERE id = ?1",
            [id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|_| "Codex 会话库格式不受支持，未修改历史")?;
    match row {
        Some((provider, mode)) if mode == "paginated" => Ok(Some(provider)),
        Some(_) => Err("仅支持分页存储的 Codex 会话，未修改旧格式历史"),
        None => Ok(None),
    }
}

fn retag(db: &Connection, id: Uuid, from: &str, to: &str) -> ConfigResult<()> {
    match db.execute(
        "UPDATE threads SET model_provider = ?1 WHERE id = ?2 AND model_provider = ?3 AND history_mode = 'paginated'",
        params![to, id.to_string(), from],
    ) {
        Ok(1) => Ok(()),
        _ => Err("会话供应商已变更或不可写，未提交历史事务"),
    }
}

fn parse(text: &str) -> ConfigResult<DocumentMut> {
    text.parse().map_err(|_| "Codex 配置 TOML 无法解析，未覆盖")
}

fn config(home: &Path) -> ConfigResult<(Option<Vec<u8>>, DocumentMut)> {
    let bytes = read(home, CONFIG)?;
    let text = std::str::from_utf8(bytes.as_deref().unwrap_or_default())
        .map_err(|_| "Codex 配置不是 UTF-8，未覆盖")?;
    let doc = parse(text)?;
    Ok((bytes, doc))
}

fn parse_record<T: DeserializeOwned>(bytes: &[u8]) -> ConfigResult<T> {
    serde_json::from_slice(bytes).map_err(|_| "Codex 操作记录损坏或格式不受支持，未改动客户端")
}

fn record(home: &Path, name: &str, entry: &impl Serialize) -> ConfigResult<()> {
    let bytes = serde_json::to_vec(entry).map_err(|_| "无法生成 Codex 操作记录")?;
    replace(home, name, None, &bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_config::{Model, Profile, SavedProfile, Selection};

    const SECRET: &str = "codex-fixture-secret";

    fn fixture(
        root: &Path,
    ) -> (
        Store,
        PathBuf,
        SavedProfile,
        (crate::gateway::Gateway, tokio::runtime::Runtime),
    ) {
        let home = root.join("isolated-codex");
        fs::create_dir(&home).unwrap();
        let store = Store::for_test(root.join("agent-store"));
        let models = [
            ("vendor/two", Some(202_000)),
            ("vendor/one", None),
            ("not-selected", None),
        ];
        let profile = Profile {
            agent: Agent::Gpt,
            name: "Provider with quote \" and 中文".into(),
            base_url: "https://fixture.invalid/team/v1".into(),
            models: models
                .into_iter()
                .map(|(id, upstream_context)| Model {
                    id: id.into(),
                    name: id.to_uppercase(),
                    upstream_context,
                })
                .collect(),
            selected: vec![
                Selection {
                    id: "vendor/two".into(),
                    context_override: None,
                    compact_percent: None,
                },
                Selection {
                    id: "vendor/one".into(),
                    context_override: Some(512_000),
                    compact_percent: None,
                },
            ],
        };
        let saved = store
            .save(
                profile,
                serde_json::from_value(json!({"add": [{"id": Uuid::new_v4(), "secret": SECRET}]}))
                    .unwrap(),
                None,
            )
            .unwrap()
            .saved;
        let saved = store
            .set_enabled(Agent::Gpt, true, Some(saved.revision))
            .unwrap()
            .saved;
        let gateway = crate::gateway::test_listener(&store);
        (store, home, saved, gateway)
    }

    fn first_alias(store: &Store) -> String {
        store
            .harness_profile(Agent::Gpt)
            .unwrap()
            .models
            .remove(0)
            .alias
    }

    fn launch_in(store: &Store, home: &Path, threads: Vec<Uuid>) -> EditResult<()> {
        launch(store, home, Target::Isolated, threads, || Ok(()), || Ok(()))
    }

    fn test_db(home: &Path) -> (Connection, [Uuid; 3]) {
        let locks = home.join("thread-writer-locks");
        fs::create_dir(&locks).unwrap();
        File::create(locks.join(".coordination.lock")).unwrap();
        let db = Connection::open(home.join("state_5.sqlite")).unwrap();
        db.execute_batch("CREATE TABLE threads (id TEXT PRIMARY KEY, model_provider TEXT, history_mode TEXT, preview TEXT, creator_account_id TEXT); INSERT INTO threads VALUES ('unrelated','other','paginated','untouched','external');").unwrap();
        let ids = [Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4()];
        for (index, id) in ids.iter().enumerate() {
            db.execute(
                "INSERT INTO threads VALUES (?1, 'openai', ?2, 'synthetic history', 'account')",
                params![
                    id.to_string(),
                    if index == 2 { "legacy" } else { "paginated" }
                ],
            )
            .unwrap();
        }
        (db, ids)
    }

    /// Rejects a browser-saved address until this store's gateway is actually listening there.
    #[test]
    fn rejects_unapplied_or_other_stores_gateway_before_writing() {
        let root = tempfile::tempdir().unwrap();
        let (store, home, _, _old_gateway) = fixture(root.path());
        let other = Store::for_test(root.path().join("other-store"));
        let other_gateway = crate::gateway::test_listener(&other);
        let other_address = other.gateway().unwrap().settings;
        store
            .save_gateway(other_address, store.gateway().unwrap().revision)
            .unwrap();
        for expected_listener in [true, false] {
            if !expected_listener {
                // The browser can also save an address with no listener at all.
                let vacant = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
                let settings = serde_json::from_value(json!({
                    "host":"127.0.0.1", "port":vacant.local_addr().unwrap().port()
                }))
                .unwrap();
                store
                    .save_gateway(settings, store.gateway().unwrap().revision)
                    .unwrap();
            }
            let error = launch(
                &store,
                &home,
                Target::Isolated,
                vec![],
                || Ok(()),
                || -> ConfigResult<()> { panic!("client started without its gateway") },
            )
            .unwrap_err();
            assert!(error.to_string().contains("未在"), "{error}");
            assert!(fs::read_dir(&home).unwrap().next().is_none());
            assert!(store.gateway_token(Agent::Gpt).is_err());
        }
        drop(other_gateway);
        let _new_gateway = crate::gateway::test_listener(&store);
        launch_in(&store, &home, vec![]).unwrap();
        let address = store.gateway().unwrap().settings.address();
        let provider = provider_id(&store.canonical_directory().unwrap());
        assert_eq!(
            config(&home).unwrap().1["model_providers"][&provider]["base_url"].as_str(),
            Some(format!("http://{address}/v1").as_str())
        );
    }

    /// The catalog can use multiple keys, but none may be picked implicitly for inference.
    #[test]
    fn rejects_multi_key_inference_before_writing() {
        let root = tempfile::tempdir().unwrap();
        let (store, home, saved, _gateway) = fixture(root.path());
        let ambiguous = store
            .save(
                saved.profile,
                serde_json::from_value(
                    json!({"add":[{"id":Uuid::new_v4(),"secret":"second-fixture-key"}]}),
                )
                .unwrap(),
                Some(saved.revision),
            )
            .unwrap()
            .saved;
        let error = launch(
            &store,
            &home,
            Target::Isolated,
            vec![],
            || Ok(()),
            || -> ConfigResult<()> { panic!("client started with ambiguous keys") },
        )
        .unwrap_err();
        assert!(error.to_string().contains("恰好配置一把"), "{error}");
        assert!(fs::read_dir(&home).unwrap().next().is_none());
        assert!(store.gateway_token(Agent::Gpt).is_err());
        store
            .save(
                ambiguous.profile,
                serde_json::from_value(json!({"remove":[ambiguous.key_ids[1]]})).unwrap(),
                Some(ambiguous.revision),
            )
            .unwrap();
        launch_in(&store, &home, vec![]).unwrap();
    }

    #[test]
    fn prepares_codex_before_start_and_reuses_provider_when_models_change() {
        let root = tempfile::tempdir().unwrap();
        let (store, home, saved, _gateway) = fixture(root.path());
        let id = provider_id(&store.canonical_directory().unwrap());
        let (db, [first, second, legacy]) = test_db(&home);
        assert!(
            launch(
                &store,
                &home,
                Target::Isolated,
                vec![first],
                || Err("client is busy"),
                || -> ConfigResult<()> { panic!("busy client started") }
            )
            .is_err()
        );
        assert!(!home.join(CONFIG).exists());
        assert!(
            launch(
                &store,
                &home,
                Target::Isolated,
                vec![first, legacy],
                || Ok(()),
                || -> ConfigResult<()> { panic!("invalid history started client") }
            )
            .is_err()
        );
        for file in [CONFIG, CATALOG, CONFIG_RECORD, HISTORY_RECORD] {
            assert!(!home.join(file).exists(), "invalid batch wrote {file}");
        }
        assert_eq!(
            history_provider(&db, first).unwrap().as_deref(),
            Some(ORIGINAL)
        );
        launch(
            &store,
            &home,
            Target::Isolated,
            vec![first],
            || Ok(()),
            || {
                let (_, doc) = config(&home).unwrap();
                assert_eq!(doc["model"].as_str(), Some(first_alias(&store).as_str()));
                assert_eq!(
                    doc["model_catalog_json"].as_str(),
                    home.join(CATALOG).to_str()
                );
                assert_eq!(
                    history_provider(&db, first).unwrap().as_deref(),
                    Some(id.as_str())
                );
                assert_eq!(
                    history_provider(&db, second).unwrap().as_deref(),
                    Some(ORIGINAL)
                );
                Ok(())
            },
        )
        .unwrap();
        let mut profile = saved.profile;
        profile.selected.reverse();
        let new = store
            .save(
                profile.clone(),
                serde_json::from_value(json!({})).unwrap(),
                Some(saved.revision),
            )
            .unwrap()
            .saved;
        launch(
            &store,
            &home,
            Target::Isolated,
            vec![],
            || Ok(()),
            || {
                let (_, doc) = config(&home).unwrap();
                assert_eq!(doc["model"].as_str(), Some(first_alias(&store).as_str()));
                assert_eq!(doc["model_provider"].as_str(), Some(id.as_str()));
                assert_eq!(
                    history_provider(&db, first).unwrap().as_deref(),
                    Some(id.as_str())
                );
                Ok(())
            },
        )
        .unwrap();
        profile.base_url = "https://different.invalid/v1".into();
        store
            .save(
                profile,
                serde_json::from_value(
                    json!({"add":[{"id":Uuid::new_v4(),"secret":"new-fixture-key"}]}),
                )
                .unwrap(),
                Some(new.revision),
            )
            .unwrap();
        launch_in(&store, &home, vec![]).unwrap();
        assert_eq!(
            config(&home).unwrap().1["model_provider"].as_str(),
            Some(id.as_str())
        );
        assert_eq!(undo_history(&store, &home, || Ok(())).unwrap(), 1);
        restore_settings(&store, &home, || Ok(())).unwrap();
        assert!(!home.join(CONFIG).exists());
    }

    #[cfg(windows)]
    #[test]
    fn store_launch_checks_readiness_before_creating_the_config_directory() {
        let root = tempfile::tempdir().unwrap();
        let (store, _, _, _gateway) = fixture(root.path());
        let home = root.path().join(".codex");
        for error in ["package not installed", "client is busy"] {
            let result = launch(
                &store,
                &home,
                Target::StoreApp,
                vec![],
                || Err(error),
                || -> ConfigResult<()> { panic!("unready Store app was activated") },
            );
            assert_eq!(result.unwrap_err().to_string(), error);
            assert!(!home.exists());
        }
        assert!(
            launch(
                &store,
                &home,
                Target::StoreApp,
                vec![Uuid::new_v4()],
                || panic!("Store history must be rejected before checking the client"),
                || -> ConfigResult<()> { panic!("Store history must not start the client") },
            )
            .is_err()
        );
        assert!(!home.exists());
        launch(
            &store,
            &home,
            Target::StoreApp,
            vec![],
            || Ok(()),
            || {
                assert!(home.join(CONFIG).is_file());
                Ok(())
            },
        )
        .unwrap();
        restore_settings(&store, &home, || Ok(())).unwrap();
        assert!(!home.join(CONFIG).exists());
    }

    #[cfg(windows)]
    #[test]
    fn store_config_is_ready_before_activation_and_restores_only_owned_settings() {
        let root = tempfile::tempdir().unwrap();
        let (store, _, _, _gateway) = fixture(root.path());
        let home = root.path().join(".codex");
        fs::create_dir(&home).unwrap();
        let before = b"model = 'original'\nsqlite_home = 'C:/fixture/history'\n";
        fs::write(home.join(CONFIG), before).unwrap();
        fs::write(home.join("auth.json"), b"synthetic login").unwrap();
        fs::write(home.join("state_5.sqlite"), b"not a database").unwrap();
        let result = launch(
            &store,
            &home,
            Target::StoreApp,
            vec![],
            || Ok(()),
            || -> ConfigResult<()> {
                let (bytes, doc) = config(&home).unwrap();
                assert_eq!(doc["model"].as_str(), Some(first_alias(&store).as_str()));
                assert_eq!(doc["model_catalog_json"].as_str(), Some(CATALOG));
                assert_eq!(doc["sqlite_home"].as_str(), Some("C:/fixture/history"));
                assert!(!String::from_utf8(bytes.unwrap()).unwrap().contains(SECRET));
                let catalog: Value =
                    serde_json::from_slice(&fs::read(home.join(CATALOG)).unwrap()).unwrap();
                assert_eq!(catalog["models"].as_array().unwrap().len(), 2);
                assert_eq!(catalog["models"][0]["slug"], first_alias(&store));
                assert_eq!(
                    catalog["models"][1]["slug"],
                    store.harness_profile(Agent::Gpt).unwrap().models[1].alias
                );
                assert!(home.join(CONFIG_RECORD).exists());
                assert!(!home.join(HISTORY_RECORD).exists());
                Err("simulated activation failure")
            },
        );
        assert_eq!(
            result.unwrap_err().to_string(),
            "simulated activation failure"
        );
        restore_settings(&store, &home, || Ok(())).unwrap();
        assert_eq!(fs::read(home.join(CONFIG)).unwrap(), before);
        assert_eq!(
            fs::read(home.join("auth.json")).unwrap(),
            b"synthetic login"
        );
        assert_eq!(
            fs::read(home.join("state_5.sqlite")).unwrap(),
            b"not a database"
        );
        assert!(!home.join(CATALOG).exists());
        assert!(!home.join(CONFIG_RECORD).exists());
    }

    #[test]
    fn updating_or_reusing_the_catalog_requires_the_active_config_and_catalog() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path();
        fs::write(home.join(CONFIG), "model_provider = 'anew-old'\n").unwrap();
        fs::write(home.join(CATALOG), b"catalog").unwrap();
        let old = b"model_provider = 'anew-old'\n";
        assert!(check_active_files(home, Some(old), b"catalog").is_ok());
        fs::write(home.join(CONFIG), "model_provider = 'openai'\n").unwrap();
        assert_eq!(check_active_files(home, Some(old), b"catalog"), Err(DRIFT));
        fs::write(home.join(CONFIG), old).unwrap();
        fs::write(home.join(CATALOG), b"external catalog").unwrap();
        assert_eq!(check_active_files(home, Some(old), b"catalog"), Err(DRIFT));
    }

    #[test]
    fn injects_into_an_inline_provider_map_without_replacing_other_providers() {
        let root = tempfile::tempdir().unwrap();
        let (store, home, _, _gateway) = fixture(root.path());
        let path = home.join(CONFIG);
        let original = "model = 'original'\nmodel_providers = { other = { name = 'Other', base_url = 'https://other.invalid/v1' } }\n";
        fs::write(&path, original).unwrap();
        let id = provider_id(&store.canonical_directory().unwrap());
        launch_in(&store, &home, vec![]).unwrap();
        launch_in(&store, &home, vec![]).unwrap();
        let (_, doc) = config(&home).unwrap();
        let providers = doc["model_providers"].as_inline_table().unwrap();
        assert!(providers.contains_key(&id));
        assert_eq!(
            doc["model_providers"]["other"]["name"].as_str(),
            Some("Other")
        );
        let applied = fs::read_to_string(&path).unwrap();
        fs::write(&path, applied.replace("'Other'", "'Updated'")).unwrap();
        restore_settings(&store, &home, || Ok(())).unwrap();
        let restored = config(&home).unwrap().1;
        assert_eq!(restored["model"].as_str(), Some("original"));
        let providers = restored["model_providers"].as_inline_table().unwrap();
        assert!(!providers.contains_key(&id));
        assert_eq!(
            restored["model_providers"]["other"]["name"].as_str(),
            Some("Updated")
        );
    }

    #[test]
    fn replacing_upstream_credentials_keeps_the_local_provider_identity() {
        let root = tempfile::tempdir().unwrap();
        let (store, home, saved, _gateway) = fixture(root.path());
        let (db, [first, _, _]) = test_db(&home);
        let provider = provider_id(&store.canonical_directory().unwrap());
        launch_in(&store, &home, vec![first]).unwrap();
        let token = store.gateway_token(Agent::Gpt).unwrap();
        store.save(
            saved.profile,
            serde_json::from_value(json!({"remove":[saved.key_ids[0]],"add":[{"id":Uuid::new_v4(),"secret":"replacement-fixture-key"}]})).unwrap(),
            Some(saved.revision),
        ).unwrap();
        launch_in(&store, &home, vec![]).unwrap();
        assert_eq!(store.gateway_token(Agent::Gpt).unwrap(), token);
        assert_eq!(
            config(&home).unwrap().1["model_provider"].as_str(),
            Some(provider.as_str())
        );
        assert_eq!(
            history_provider(&db, first).unwrap().as_deref(),
            Some(provider.as_str())
        );
    }

    #[test]
    fn applies_only_the_saved_models_and_restores_owned_fields() {
        let root = tempfile::tempdir().unwrap();
        let (store, home, _, _gateway) = fixture(root.path());
        let path = home.join(CONFIG);
        fs::write(&path, "# retain this header\nmodel = 'original' # before\n[model_providers.other]\nname = 'other'\n").unwrap();
        let auth = home.join("auth.json");
        fs::write(&auth, b"untouched").unwrap();
        launch_in(&store, &home, vec![]).unwrap();
        launch_in(&store, &home, vec![]).unwrap();
        let written = fs::read_to_string(&path).unwrap();
        let doc = parse(&written).unwrap();
        let id = provider_id(&store.canonical_directory().unwrap());
        assert_eq!(doc["model"].as_str(), Some(first_alias(&store).as_str()));
        assert_eq!(doc["model_provider"].as_str(), Some(id.as_str()));
        let address = store.gateway().unwrap().settings.address();
        assert_eq!(
            doc["model_providers"][&id]["base_url"].as_str(),
            Some(format!("http://{address}/v1").as_str())
        );
        assert_eq!(
            doc["model_providers"][&id]["wire_api"].as_str(),
            Some("responses")
        );
        assert_eq!(
            doc["model_providers"][&id]["auth"]["args"]
                .as_array()
                .unwrap()
                .get(0)
                .unwrap()
                .as_str(),
            Some(CREDENTIAL_COMMAND)
        );
        assert!(!written.contains(SECRET));
        assert!(
            !fs::read_to_string(home.join(CONFIG_RECORD))
                .unwrap()
                .contains(SECRET)
        );
        let catalog: Value =
            serde_json::from_slice(&fs::read(home.join(CATALOG)).unwrap()).unwrap();
        assert_eq!(catalog["models"].as_array().unwrap().len(), 2);
        assert_eq!(catalog["models"][0]["slug"], first_alias(&store));
        assert_eq!(catalog["models"][0]["context_window"], 202000);
        assert_eq!(catalog["models"][1]["context_window"], 512000);
        // These fields are required booleans in the native ModelInfo schema.
        #[derive(Deserialize)]
        struct NativeRequiredFields {
            node_repl_auto_review_required: bool,
            node_repl_disabled: bool,
        }
        for model in catalog["models"].as_array().unwrap() {
            let native: NativeRequiredFields = serde_json::from_value(model.clone()).unwrap();
            assert!(!native.node_repl_auto_review_required);
            assert!(!native.node_repl_disabled);
        }
        // An unrelated edit survives rollback, but a managed edit is not overwritten.
        let drift = written.replacen(&first_alias(&store), "foreign-model", 1);
        fs::write(&path, &drift).unwrap();
        assert!(restore_settings(&store, &home, || Ok(())).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), drift);
        fs::write(
            &path,
            written.replace("name = 'other'", "name = 'external edit'"),
        )
        .unwrap();
        restore_settings(&store, &home, || Ok(())).unwrap();
        let restored = fs::read_to_string(&path).unwrap();
        assert!(restored.contains("model = 'original' # before"));
        assert!(restored.contains("name = 'external edit'"));
        assert!(!restored.contains("[model_providers.anew-"));
        assert_eq!(fs::read(auth).unwrap(), b"untouched");
        assert!(!home.join(CATALOG).exists());
        assert!(!home.join(CONFIG_RECORD).exists());
    }

    #[test]
    fn recovers_an_interrupted_apply_without_overwriting_unowned_changes() {
        let root = tempfile::tempdir().unwrap();
        let (store, home, _, _gateway) = fixture(root.path());
        launch_in(&store, &home, vec![]).unwrap();
        // Catalog published, config not yet published.
        fs::remove_file(home.join(CONFIG)).unwrap();
        fs::write(
            home.join(CONFIG),
            "# external edit\nnotify = ['local-command']\n",
        )
        .unwrap();
        restore_settings(&store, &home, || Ok(())).unwrap();
        assert_eq!(
            fs::read_to_string(home.join(CONFIG)).unwrap(),
            "# external edit\nnotify = ['local-command']\n"
        );
        assert!(!home.join(CATALOG).exists());
        assert!(!home.join(CONFIG_RECORD).exists());
    }

    #[test]
    fn migrates_only_selected_closed_paginated_threads_and_undoes_exactly_that_batch() {
        let root = tempfile::tempdir().unwrap();
        let (store, home, _, _gateway) = fixture(root.path());
        let (db, [first, second, legacy]) = test_db(&home);
        let provider = provider_id(&store.canonical_directory().unwrap());
        let migration = |threads| launch_in(&store, &home, threads);
        let initial = history_provider(&db, first).unwrap();
        let lock_path = home
            .join("thread-writer-locks")
            .join(format!("{first}.lock"));
        let held = lock(&lock_path, true).unwrap();
        assert!(migration(vec![first]).is_err());
        drop(held);
        assert!(migration(vec![first, legacy]).is_err());
        assert!(migration(vec![first, first]).is_err());
        assert_eq!(history_provider(&db, first).unwrap(), initial);
        assert!(!home.join(HISTORY_RECORD).exists());
        let rollout = home.join("synthetic-rollout.jsonl");
        fs::write(&rollout, b"original synthetic messages\n").unwrap();
        migration(vec![first]).unwrap();
        assert_eq!(
            history_provider(&db, first).unwrap().as_deref(),
            Some(provider.as_str())
        );
        assert_eq!(
            history_provider(&db, second).unwrap().as_deref(),
            Some(ORIGINAL)
        );
        assert!(restore_settings(&store, &home, || Ok(())).is_err());
        assert!(migration(vec![second]).is_err());
        assert_eq!(
            fs::read(&rollout).unwrap(),
            b"original synthetic messages\n"
        );
        let preview: (String, String) = db
            .query_row(
                "SELECT preview, creator_account_id FROM threads WHERE id=?1",
                [first.to_string()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(preview, ("synthetic history".into(), "account".into()));
        undo_history(&store, &home, || Ok(())).unwrap();
        assert_eq!(
            history_provider(&db, first).unwrap().as_deref(),
            Some(ORIGINAL)
        );
        restore_settings(&store, &home, || Ok(())).unwrap();
        assert!(!home.join(CONFIG).exists());
    }

    #[test]
    fn rejects_database_and_context_overrides_before_writing_settings() {
        let root = tempfile::tempdir().unwrap();
        let (store, home, _, _gateway) = fixture(root.path());
        let path = home.join(CONFIG);
        let sqlite_override = "sqlite_home = '../different-codex'\n";
        fs::write(&path, sqlite_override).unwrap();
        let error = launch_in(&store, &home, vec![]).unwrap_err();
        assert!(error.to_string().contains("sqlite_home"));
        assert_eq!(fs::read_to_string(&path).unwrap(), sqlite_override);
        assert!(!home.join(CONFIG_RECORD).exists());
        fs::remove_file(&path).unwrap();
        launch_in(&store, &home, vec![]).unwrap();
        let written = fs::read_to_string(&path).unwrap();
        let record = fs::read(home.join(CONFIG_RECORD)).unwrap();
        for override_setting in [
            sqlite_override,
            "model_context_window = 128000\n",
            "model_auto_compact_token_limit = 120000\n",
        ] {
            let changed = format!("{override_setting}{written}");
            fs::write(&path, &changed).unwrap();
            assert!(launch_in(&store, &home, vec![]).is_err());
            assert_eq!(fs::read_to_string(&path).unwrap(), changed);
            assert_eq!(fs::read(home.join(CONFIG_RECORD)).unwrap(), record);
        }
    }

    #[test]
    fn reapplying_same_gateway_after_restore_recovers_its_session_identity() {
        let root = tempfile::tempdir().unwrap();
        let (store, home, saved, _gateway) = fixture(root.path());
        let (db, [thread, _, _]) = test_db(&home);
        launch_in(&store, &home, vec![]).unwrap();
        let provider = config(&home).unwrap().1["model_provider"]
            .as_str()
            .unwrap()
            .to_owned();
        retag(&db, thread, ORIGINAL, &provider).unwrap();
        restore_settings(&store, &home, || Ok(())).unwrap();
        let mut profile = saved.profile.clone();
        profile.selected.reverse();
        store
            .save(
                profile,
                serde_json::from_value(json!({})).unwrap(),
                Some(saved.revision),
            )
            .unwrap();
        launch_in(&store, &home, vec![]).unwrap();
        let (_, doc) = config(&home).unwrap();
        assert_eq!(doc["model"].as_str(), Some(first_alias(&store).as_str()));
        assert_eq!(doc["model_provider"].as_str(), Some(provider.as_str()));
        assert_eq!(
            history_provider(&db, thread).unwrap().as_deref(),
            Some(provider.as_str())
        );
        assert_ne!(provider_id(&root.path().join("another-config")), provider);
    }

    #[test]
    fn history_undo_leaves_a_deleted_thread_deleted_and_restores_the_rest() {
        let root = tempfile::tempdir().unwrap();
        let (store, home, _, _gateway) = fixture(root.path());
        let (db, [first, second, _]) = test_db(&home);
        launch_in(&store, &home, vec![first, second]).unwrap();
        db.execute("DELETE FROM threads WHERE id = ?1", [second.to_string()])
            .unwrap();
        assert_eq!(undo_history(&store, &home, || Ok(())).unwrap(), 1);
        assert_eq!(
            history_provider(&db, first).unwrap().as_deref(),
            Some(ORIGINAL)
        );
        assert_eq!(history_provider(&db, second).unwrap(), None);
        assert!(!home.join(HISTORY_RECORD).exists());
        restore_settings(&store, &home, || Ok(())).unwrap();
    }

    #[test]
    fn history_undo_does_not_overwrite_external_provider_changes() {
        let root = tempfile::tempdir().unwrap();
        let (db, [first, second, _]) = test_db(root.path());
        let provider = provider_id(root.path());
        import(root.path(), &[first, second], &provider, || Ok(())).unwrap();
        db.execute(
            "UPDATE threads SET model_provider = 'external' WHERE id = ?1",
            [second.to_string()],
        )
        .unwrap();
        assert!(undo_import(root.path()).is_err());
        assert_eq!(
            history_provider(&db, first).unwrap().as_deref(),
            Some(provider.as_str())
        );
        assert_eq!(
            history_provider(&db, second).unwrap().as_deref(),
            Some("external")
        );
        assert!(root.path().join(HISTORY_RECORD).exists());
    }
}
