const field = (id) => document.getElementById(id);
const editor = field('editor');
const dialog = field('profile-dialog');
const agentDialog = field('agent-dialog');
const agents = [['claude', 'Claude Desktop'], ['gpt', 'ChatGPT（Codex）']];
const nameInput = field('name');
const base = field('base-url');
const keys = field('keys');
const models = field('models');
const sizes = [274_000, 512_000, 1_024_000];
const number = new Intl.NumberFormat('zh-CN');
let profiles = [];
const changedAgentModels = new Set();
let suppliers = [];
let agentCurrent;
let agentSelected = new Map();
let agentLatest;
let agentConflicted = false;
let limits;
let current;
let latest;
let conflicted = false;
const utf8 = new TextEncoder();
let catalogProvider;
let editingSupplier;
let loaded = false;
let editButton;
let catalog = [];
let retainedModels = [];
let missingModels = [];
let selected = new Map();
let removed = new Set();
let busy = false;
let gateway;
let gatewayBusy = false;

/** Creates text-only elements, including all data received from suppliers. */
function element(tag, text, className) {
  const item = document.createElement(tag);
  if (text !== undefined) item.textContent = text;
  if (className) item.className = className;
  return item;
}

/** Reports a result without displaying API keys or upstream error bodies. */
function status(message, error = false) {
  field('status').textContent = message;
  field('status').dataset.error = String(error);
}

/** Calls the Rust configuration boundary on the current loopback origin. */
async function request(path, payload) {
  const data = payload === undefined ? undefined : JSON.stringify(payload);
  if (data !== undefined && limits && utf8.encode(data).length > limits.requestBytes) throw new Error('配置请求超过容量限制。');
  const response = await fetch(path, data === undefined ? undefined : {
    method: 'POST', headers: { 'Content-Type': 'application/json' }, body: data,
  });
  const body = await response.json();
  if (!response.ok) {
    if (body.key) showKeyFailures([{ key: body.key, reason: body.error }]);
    const error = new Error(body.error || '配置请求失败');
    error.conflict = response.status === 409 && body.conflict === true;
    throw error;
  }
  return body;
}

/** Prevents edits and profile switches while a request is in progress. */
async function perform(action) {
  if (busy) return;
  busy = true;
  field('fields').disabled = true;
  field('close-editor').disabled = field('agent-fields').disabled = field('close-agent-editor').disabled = true;
  renderHome();
  try {
    await action();
  } catch (error) {
    if (dialog.open) {
      if (error.conflict) showConflict();
      status(error.message, true);
    } else if (agentDialog.open) {
      if (error.conflict) showAgentConflict();
      agentStatus(error.message, true);
    } else {
      if (error.conflict) {
        try { await readConfig(); } catch { /* Keep the original conflict message. */ }
      }
      homeStatus(error.message, true);
    }
  } finally {
    busy = false;
    field('fields').disabled = false;
    field('close-editor').disabled = field('agent-fields').disabled = field('close-agent-editor').disabled = false;
    renderHome();
    restoreFocus();
  }
}

/** Shows save and availability results outside the editor. */
function homeStatus(message, error = false) {
  const feedback = field('home-status');
  feedback.textContent = message;
  feedback.dataset.error = String(error);
}

/** Remembers changes to saved model selections, including the default-model order. */
function replaceProfiles(next) {
  if (loaded) {
    for (const [id] of agents) {
      const before = profiles.find(({ agent }) => agent === id)?.selected ?? [];
      const after = next.find(({ agent }) => agent === id)?.selected ?? [];
      if (before.length !== after.length || before.some((ref, index) => refKey(ref) !== refKey(after[index]))) {
        changedAgentModels.add(id);
      }
    }
  }
  profiles = next;
}

/** Keeps one displayed record for each fixed Agent after a write. */
function updateProfiles(saved) {
  replaceProfiles([...profiles.filter(({ agent }) => !saved.some(item => item.agent === agent)), ...saved]);
}

/** Updates availability without changing configuration or restarting the app. */
function handleAvailability(saved) {
  perform(async () => {
    const { agent, revision } = saved;
    const enabled = !saved.enabled;
    const result = await request('/api/availability', { agent, enabled, revision });
    updateProfiles([result.saved]);
    const message = enabled ? '已启用。' : '已禁用，配置仍保留。';
    homeStatus(result.warning ? `${message}${result.warning}` : message);
  });
}

/** Explains what to fix before quitting, without treating an enabled Agent as launchable. */
function agentRestartAdvice(saved, unavailable) {
  const { selected, enabled } = saved;
  if (!selected.length) return '请先重新选模并启用 Agent。';
  if (unavailable) return '请先移除不可用的模型选择。';
  if (!enabled) return '请先启用 Agent，再通过 anew 重新启动客户端以应用变更。';
  return '请确认本地网关已启动，完全退出客户端，再通过 anew 重新启动以应用变更。';
}

/** Builds one of the two fixed Agent rows from its saved configuration. */
function agentRow(id, title) {
  const saved = profiles.find(({ agent }) => agent === id);
  const card = element('article', undefined, 'agent-card');
  card.dataset.agent = id;
  const icon = element('span', undefined, `agent-icon ${id}`);
  const logo = element('img');
  logo.src = `/icons/${id}.svg`;
  logo.alt = '';
  icon.append(logo);
  const details = element('div', undefined, 'agent-details');
  const unavailable = saved?.selected.filter(ref => !supplierModel(ref)).length ?? 0;
  details.append(element('h2', title), element('p', !loaded ? '配置未加载' : saved ? `已选 ${saved.selected.length} 个模型${unavailable ? ` · ${unavailable} 个不可用` : ''}` : '未配置'));
  if (changedAgentModels.has(id)) {
    details.append(element('p', `模型选择已变更。${agentRestartAdvice(saved, unavailable)}`));
  }
  const actions = element('div', undefined, 'agent-actions');
  const toggle = element('button', saved?.enabled ? '禁用' : '启用');
  toggle.type = 'button';
  toggle.disabled = busy || (!saved?.enabled && (!saved?.selected.length || unavailable > 0));
  toggle.setAttribute('aria-label', `${saved?.enabled ? '禁用' : '启用'} ${title}`);
  if (toggle.disabled && !busy) toggle.title = '请先选择可用模型';
  toggle.addEventListener('click', () => handleAvailability(saved));
  const edit = element('button', '编辑');
  edit.type = 'button';
  edit.disabled = busy || !loaded;
  edit.dataset.edit = id;
  edit.setAttribute('aria-label', `编辑 ${title}`);
  edit.addEventListener('click', () => openAgent(id, title));
  actions.append(toggle, edit);
  card.append(icon, details, actions);
  return card;
}

/** Reads one consistent configuration and notices changes made by another window. */
async function readConfig() {
  const config = await request('/api/config');
  suppliers = config.suppliers;
  replaceProfiles(config.agents);
}

function supplierModel({ supplierId, id }) {
  return suppliers.find(item => item.id === supplierId)?.supplier.selected.find(model => model.id === id);
}

function supplierRow(saved) {
  const { id, supplier, keyIds } = saved;
  const card = element('article', undefined, 'agent-card supplier-card');
  const details = element('div', undefined, 'agent-details');
  details.append(element('h2', supplier.name), element('p', supplier.baseUrl),
    element('p', `${supplier.selected.length} 个模型 · ${keyIds.length ? `${keyIds.length} 把密钥` : '请重新输入密钥'}`));
  const edit = element('button', '编辑');
  edit.type = 'button';
  edit.disabled = busy;
  edit.dataset.edit = id;
  edit.setAttribute('aria-label', `编辑供应商 ${supplier.name}`);
  edit.addEventListener('click', () => openSupplier(id));
  card.append(details, edit);
  return card;
}

function renderHome() {
  field('profiles').replaceChildren(...agents.map(([id, title]) => agentRow(id, title)));
  field('suppliers').replaceChildren(...(suppliers.length ? suppliers.map(supplierRow) :
    [element('p', loaded ? '还没有供应商。点击「添加供应商」开始配置。' : '供应商配置未加载。', 'empty')]));
  field('add-supplier').disabled = busy || !loaded;
}

function restoreFocus() {
  if (busy || dialog.open || agentDialog.open || !editButton) return;
  const title = document.querySelector(`main [data-edit="${editButton}"]`);
  (title ?? field('add-supplier')).focus();
  editButton = undefined;
}

function openSupplier(id) {
  perform(async () => {
    await readConfig();
    const saved = suppliers.find(item => item.id === id);
    if (id && !saved) throw new Error('此供应商已不存在。');
    editingSupplier = id ?? crypto.randomUUID();
    editButton = id ?? 'add-supplier';
    field('editor-title').textContent = saved ? `编辑供应商：${saved.supplier.name}` : '添加供应商';
    loadEditor(saved);
    dialog.showModal();
  });
}

function refKey({ supplierId, id }) { return JSON.stringify([supplierId, id]); }

function agentStatus(message, error = false) {
  const feedback = field('agent-editor-status');
  feedback.textContent = message;
  feedback.dataset.error = String(error);
}

function agentCount() {
  field('agent-model-count').textContent = `已选 ${agentSelected.size} 个，最多 ${limits.selected} 个。`;
}

function agentModelRow(ref, model, unavailable = false) {
  const row = element('label', undefined, 'model-row agent-model-row');
  const checkbox = element('input');
  const key = refKey(ref);
  checkbox.type = 'checkbox';
  checkbox.checked = agentSelected.has(key);
  const caption = modelCaption(model);
  if (unavailable) caption.append(element('small', '供应商未提供此模型，请取消选择。'));
  checkbox.addEventListener('change', () => {
    if (checkbox.checked && agentSelected.size >= limits.selected) {
      checkbox.checked = false;
      agentStatus(`最多选择 ${limits.selected} 个模型。`, true);
      return;
    }
    if (checkbox.checked) agentSelected.set(key, ref);
    else agentSelected.delete(key);
    if (unavailable && !checkbox.checked) row.remove();
    agentCount();
  });
  row.append(checkbox, caption);
  return row;
}

function renderAgentModels() {
  const list = field('agent-models');
  list.replaceChildren();
  for (const { id, supplier } of suppliers) {
    if (!supplier.selected.length) continue;
    const entries = new Map(supplier.models.map(model => [model.id, model]));
    const group = element('div', undefined, 'rows');
    for (const choice of supplier.selected) {
      const model = entries.get(choice.id);
      group.append(agentModelRow({ supplierId: id, id: choice.id }, model));
    }
    list.append(element('h3', supplier.name), group);
  }
  const missing = [...agentSelected.values()].filter(ref => !supplierModel(ref));
  if (missing.length) {
    const group = element('div', undefined, 'rows');
    for (const ref of missing) {
      const supplier = suppliers.find(item => item.id === ref.supplierId);
      const name = supplier ? `${supplier.supplier.name} · ${ref.id}` : ref.id;
      group.append(agentModelRow(ref, { name, id: ref.id }, true));
    }
    list.append(element('h3', '不可用的选择'), group);
  }
  if (!list.childElementCount) list.append(element('p', '暂无可选模型，请先在供应商页面添加模型。', 'empty'));
  agentCount();
}

/** Pauses Agent saves until the user chooses how to resolve the conflict. */
function showAgentConflict() {
  agentConflicted = true;
  agentLatest = undefined;
  showConflictReview('agent-conflict');
  field('save-agent').disabled = true;
}

/** Resets the comparison whenever the editor starts from a chosen revision. */
function clearAgentConflict() {
  agentConflicted = false;
  agentLatest = undefined;
  field('agent-conflict').hidden = true;
  field('save-agent').disabled = false;
}

/** Opens the current Agent selection as a new draft. */
function openAgent(id, title) {
  perform(async () => {
    await readConfig();
    agentCurrent = profiles.find(item => item.agent === id) ?? { agent: id, selected: [] };
    agentSelected = new Map(agentCurrent.selected.map(ref => [refKey(ref), ref]));
    editButton = id;
    clearAgentConflict();
    agentStatus('');
    field('agent-editor-title').textContent = `编辑 ${title}`;
    renderAgentModels();
    agentDialog.showModal();
  });
}

/** Reads the latest Agent revision for comparison without replacing the current draft. */
function reloadAgent() {
  perform(async () => {
    await readConfig();
    const id = agentCurrent.agent;
    agentLatest = profiles.find(item => item.agent === id) ?? { agent: id, selected: [] };
    const choices = agentLatest.selected.map(ref => {
      const supplier = suppliers.find(item => item.id === ref.supplierId);
      const model = supplier?.supplier.models.find(item => item.id === ref.id);
      const available = supplierModel(ref) ? '' : '（不可用）';
      return `${supplier?.supplier.name ?? ref.supplierId} / ${model?.name ?? ref.id} [${ref.id}]${available}`;
    });
    renderAgentModels();
    showConflictReview('agent-conflict', `最新模型选择：${choices.join('、') || '未选择模型'}。当前草稿仍保留在上方。`);
    agentStatus('');
  });
}

/** Resolves the conflict explicitly; keeping a draft adopts only the latest revision. */
function resolveAgentConflict(useLatest) {
  if (busy || !agentLatest) return;
  agentCurrent = agentLatest;
  if (useLatest) agentSelected = new Map(agentCurrent.selected.map(ref => [refKey(ref), ref]));
  clearAgentConflict();
  renderAgentModels();
  agentStatus(useLatest ? '已采用最新配置，旧草稿已放弃。' : '已保留草稿。请核对模型后再手动保存。');
}

function saveAgent(event) {
  event.preventDefault();
  if (agentConflicted) return;
  perform(async () => {
    if ([...agentSelected.values()].some(ref => !supplierModel(ref))) throw new Error('请先取消不可用的模型。');
    const { saved, warning } = await request('/api/agents', {
      agent: agentCurrent.agent, revision: agentCurrent.revision ?? null, selected: [...agentSelected.values()],
    });
    updateProfiles([saved]);
    agentDialog.close();
    homeStatus(warning ? `模型选择已保存。${warning}` : '模型选择已保存。');
  });
}

/** Loads a supplier draft and resets any removal confirmation. */
function loadEditor(saved) {
  current = saved;
  const profile = saved?.supplier;
  nameInput.value = profile?.name || '';
  base.value = profile?.baseUrl || '';
  catalogProvider = providerAddress(base.value);
  catalog = [];
  retainedModels = profile?.models || [];
  missingModels = [];
  selected = new Map((profile?.selected || []).map(({ id, contextOverride, compactPercent }) => [id, { contextOverride, compactPercent: compactPercent ?? null }]));
  missingModels = unavailableModels();
  removed = new Set();
  keys.replaceChildren();
  renderStoredKeys();
  if (!saved?.keyIds.length) addKey();
  base.setCustomValidity('');
  field('remove-supplier').hidden = !current;
  clearConflict();
  status('');
  renderModels();
}

function renderStoredKeys() {
  for (const row of keys.querySelectorAll('[data-stored]')) row.remove();
  for (const [index, id] of (current?.keyIds || []).entries()) {
    if (!removed.has(id)) addKey(id, index + 1);
  }
  syncStoredKeys();
}

/** Shows the same read-then-choose controls in both editors. */
function showConflictReview(id, summary) {
  const review = field(id);
  review.hidden = false;
  review.querySelector('.conflict-summary').textContent = summary ?? '请读取最新配置。当前草稿会保留，不会自动写入。';
  for (const button of review.querySelectorAll('[data-conflict-choice]')) button.hidden = summary === undefined;
}

/** Pauses supplier writes and catalog requests until a revision is chosen. */
function showConflict() {
  conflicted = true;
  latest = undefined;
  showConflictReview('conflict');
  setRemovalConfirmation(false);
  field('fetch').disabled = true;
}

/** Resumes writes against the chosen supplier revision. */
function clearConflict() {
  conflicted = false;
  latest = undefined;
  field('conflict').hidden = true;
  setRemovalConfirmation(false);
  field('fetch').disabled = false;
}

/** Toggles the separate confirmation without saving or discarding the draft. */
function setRemovalConfirmation(open) {
  field('supplier-removal').hidden = !open;
  field('remove-supplier').disabled = conflicted || open;
  field('save').disabled = conflicted || open;
}

/** Identifies the saved supplier and explains what the confirmed removal changes. */
function handleRemoveSupplier() {
  if (busy || conflicted || !current) return;
  field('supplier-removal-summary').textContent = `移除「${current.supplier.name}」及其本地密钥，并清除 Claude Desktop 和 ChatGPT（Codex）中对该供应商的模型选择。没有剩余模型的 Agent 会被禁用。未保存的编辑将丢弃。`;
  setRemovalConfirmation(true);
  field('cancel-supplier-removal').focus();
}

/** Closes the confirmation without changing configuration. */
function handleCancelSupplierRemoval() {
  setRemovalConfirmation(false);
  field('remove-supplier').focus();
}

/** Applies the committed removal and the affected Agent snapshots returned by Rust. */
function handleConfirmSupplierRemoval() {
  if (conflicted || !current || field('supplier-removal').hidden) return;
  perform(async () => {
    const { id, revision } = current;
    const { saved, warning } = await request('/api/suppliers/remove', { id, revision });
    suppliers = suppliers.filter(item => item.id !== id);
    // The removal result includes changes from the committed snapshot, even if this window was stale.
    for (const { agent } of saved) changedAgentModels.add(agent);
    updateProfiles(saved);
    dialog.close();
    const message = saved.length ? '供应商已移除，受影响的 Agent 模型选择已更新。请在 Agent 页查看重启提示。' : '供应商已移除。';
    homeStatus(warning ? `${message}${warning}` : message);
  });
}

/** Reads the supplier revision without replacing its draft or unsaved keys. */
function readLatest() {
  perform(async () => {
    await readConfig();
    latest = suppliers.find(({ id }) => id === editingSupplier) ?? null;
    const profile = latest?.supplier;
    const rows = new Map((profile?.models || []).map(model => [model.id, model]));
    const choices = (profile?.selected || []).map(({ id, contextOverride, compactPercent }) =>
      `${rows.get(id)?.name ?? id} [${id}] · ${contextOverride == null ? '自动' : number.format(contextOverride) + ' tokens'} · ${compactPercent == null ? '默认压缩阈值' : compactPercent + '%'}`);
    showConflictReview('conflict', latest ?
      `最新：${profile.name} · ${profile.baseUrl} · ${latest.keyIds.length} 把密钥 · ${choices.length ? choices.join('、') : '未选择模型'}。保留草稿会保留当前名称、地址和模型选择，并使用最新版的已保存密钥（仅地址相同）。` :
      '最新：此供应商尚未配置。可保留当前草稿继续。');
  });
}

/** Rebases the draft and does not offer removal for an already removed supplier. */
function rebaseDraft() {
  if (latest === undefined) return;
  const sameProvider = latest && providerAddress(latest.supplier.baseUrl) === catalogProvider;
  removed = new Set(sameProvider ? latest.keyIds.filter(id => removed.has(id)) : []);
  current = latest ?? undefined;
  field('remove-supplier').hidden = !current;
  renderStoredKeys();
  clearConflict();
  status('已保留草稿并读取最新版。请核对模型和已保存密钥，再手动保存。');
}

/** Shows one settings page without discarding any draft. */
function handleMenu(page) {
  const titles = { supplier: '供应商', agent: 'Agent', proxy: '代理', gateway: '网关' };
  field('profiles').hidden = page !== 'agent';
  field('suppliers').hidden = field('add-supplier').hidden = page !== 'supplier';
  field('home-status').hidden = page !== 'agent' && page !== 'supplier';
  homeStatus('');
  field('proxy-page').hidden = page !== 'proxy';
  field('gateway-page').hidden = page !== 'gateway';
  field('page-title').textContent = titles[page];
  for (const name of Object.keys(titles)) {
    field(`${name}-menu`).setAttribute('aria-current', page === name ? 'page' : 'false');
  }
  if (page === 'gateway' && !gateway) loadGateway();
  if (page === 'agent' && loaded) perform(readConfig);
}

/** Sets the form from the server's saved revision, not from duplicated defaults. */
function showGateway(saved) {
  gateway = saved;
  field('gateway-host').value = saved.settings.host;
  field('gateway-port').value = saved.settings.port;
  field('gateway-reload').hidden = true;
}

/** Keeps failed saves editable and never adopts another window's revision implicitly. */
async function gatewayOperation(action) {
  if (gatewayBusy) return;
  gatewayBusy = true;
  const feedback = field('gateway-status');
  const reload = field('gateway-reload');
  field('gateway-fields').disabled = field('gateway-save').disabled = reload.disabled = true;
  feedback.textContent = '';
  feedback.dataset.error = 'false';
  try {
    await action(feedback);
  } catch (error) {
    feedback.textContent = error.message;
    feedback.dataset.error = 'true';
    reload.hidden = false;
  } finally {
    gatewayBusy = false;
    reload.disabled = false;
    field('gateway-fields').disabled = field('gateway-save').disabled = !gateway;
  }
}

/** Separates the active listener from the editable, saved address. */
function showGatewayRuntime(runtime) {
  field('gateway-save').textContent = runtime ? '保存并重启' : '保存配置';
  const status = field('gateway-running');
  const listener = runtime?.address ? `正在监听 ${runtime.address}` : '未监听';
  status.textContent = runtime ? [listener, runtime.error].filter(Boolean).join('。') : '请在桌面 App 内运行或重启网关。';
  status.dataset.error = String(Boolean(runtime?.error));
  const indicator = field('gateway-indicator');
  indicator.dataset.running = String(Boolean(runtime?.address));
  indicator.textContent = runtime?.address ? `网关 ${runtime.address}` : '网关未启动';
}

/** Reads the live state without using the saved endpoint as a health signal. */
async function refreshGatewayRuntime() {
  showGatewayRuntime(await request('/api/gateway/status'));
}

/** Reloads saved settings and listener state without restarting it. */
function loadGateway() {
  return gatewayOperation(async () => {
    await refreshGatewayRuntime();
    showGateway(await request('/api/gateway'));
  });
}

/** Saves and applies the listener in desktop mode; the browser only saves. */
function saveGateway(event) {
  event.preventDefault();
  if (!gateway) return;
  const settings = {
    host: field('gateway-host').value.trim(),
    port: field('gateway-port').valueAsNumber,
  };
  return gatewayOperation(async (feedback) => {
    const result = await request('/api/gateway', { settings, revision: gateway.revision });
    showGateway(result.saved);
    showGatewayRuntime(result.runtime);
    feedback.textContent = result.warning || (result.runtime ? '网关配置已保存并生效。' : '网关配置已保存。');
    feedback.dataset.error = String(Boolean(result.warning));
  });
}

/** Adds a credential row with an identity that doesn't change when another row is removed. */
function addKey(storedId, label) {
  if (storedId === undefined && keys.querySelectorAll('input').length >= limits.keys) {
    status(`每个供应商最多保存 ${limits.keys} 把密钥。`, true);
    return;
  }
  const row = element('div', undefined, 'key-row');
  row.dataset.key = storedId ?? crypto.randomUUID();
  if (storedId === undefined) {
    const input = element('input');
    input.type = 'password';
    input.placeholder = '输入 API 密钥';
    input.setAttribute('aria-label', 'API 密钥');
    input.autocomplete = 'off';
    input.spellcheck = false;
    row.append(input);
  } else {
    row.dataset.stored = '';
    row.append(element('span', `已保存的密钥 ${label} · ••••••••`));
  }
  const button = element('button', '移除', 'small');
  button.type = 'button';
  button.addEventListener('click', () => {
    if (storedId !== undefined) removed.add(storedId);
    row.remove();
  });
  row.append(button);
  keys.append(row);
}

/** Mirrors the store's canonical provider URL, including the path. */
function providerAddress(value) {
  let url;
  try { url = new URL(value.trim()); } catch { return null; }
  const local = ['localhost', '127.0.0.1', '[::1]'].includes(url.hostname);
  if ((url.protocol !== 'https:' && !(url.protocol === 'http:' && local)) || !url.hostname ||
      url.username || url.password || url.href.includes('?') || url.href.includes('#')) return null;
  url.pathname = url.pathname.replace(/\/+$/, '') || '/v1';
  return utf8.encode(url.href).length <= limits.urlBytes ? url.href : null;
}

/** Determines whether stored credentials belong to the form’s provider. */
function canReuseKeys() {
  const upstream = providerAddress(base.value);
  return !!current && upstream !== null && upstream === providerAddress(current.supplier.baseUrl);
}

/** Hides credentials belonging to a different provider. */
function syncStoredKeys() {
  const reusable = canReuseKeys();
  for (const row of keys.querySelectorAll('[data-stored]')) row.hidden = !reusable;
  field('key-origin').hidden = !current || reusable;
}

/** Returns key changes only for deliberate fetch and save actions. */
function keyChanges() {
  return {
    remove: canReuseKeys() ? [...removed] : [],
    add: [...keys.querySelectorAll('input')].map((input) => ({
      id: input.closest('.key-row').dataset.key, secret: input.value.trim(),
    })).filter(({ secret }) => secret),
  };
}

function checkedKeyChanges() {
  const changes = keyChanges();
  const retained = canReuseKeys() ? current.keyIds.length - changes.remove.length : 0;
  if (retained + changes.add.length > limits.keys) throw new Error(`每个供应商最多保存 ${limits.keys} 把密钥。`);
  if (changes.add.some(({ secret }) => utf8.encode(secret).length > limits.keyBytes)) {
    throw new Error(`每把密钥最多 ${limits.keyBytes} 字节。`);
  }
  return changes;
}

function modelCaption(model) {
  const caption = element('span', model.name);
  if (model.name !== model.id) caption.append(element('small', model.id));
  return caption;
}

/** Displays one provider model and its settings when selected. */
function modelRow(model) {
  const row = element('div', undefined, 'model-row supplier-model-row');
  const label = element('label', undefined, 'model-choice');
  const checkbox = element('input');
  checkbox.type = 'checkbox';
  checkbox.checked = selected.has(model.id);
  label.append(checkbox, modelCaption(model));
  const settings = element('div', undefined, 'model-settings');
  const context = element('select');
  const config = selected.get(model.id);
  const override = config?.contextOverride ?? null;
  const upstream = model.upstreamContext;
  const defaultSize = upstream ?? sizes[0];
  context.add(new Option(upstream ? `自动 · 上游 ${number.format(upstream)} tokens` : `自动 · ${defaultSize / 1000}K`, ''));
  for (const size of [...new Set([...sizes, ...(override ? [override] : [])])].sort((a, b) => a - b)) {
    context.add(new Option(`固定 · ${sizes.includes(size) ? `${size / 1000}K` : `${number.format(size)} tokens`}`, String(size)));
  }
  context.value = override == null ? '' : String(override);
  const compact = element('input');
  compact.type = 'number';
  compact.min = 1;
  compact.max = 100;
  compact.step = 1;
  compact.placeholder = '客户端默认';
  compact.value = config?.compactPercent ?? '';
  for (const [title, control] of [['上下文大小', context], ['自动压缩触发阈值（%）', compact]]) {
    const inputLabel = element('label');
    inputLabel.append(element('span', title), control);
    control.setAttribute('aria-label', `${model.name} ${title}`);
    settings.append(inputLabel);
  }
  function syncSettings() {
    settings.hidden = context.disabled = compact.disabled = !checkbox.checked;
  }
  syncSettings();
  checkbox.addEventListener('change', () => {
    if (checkbox.checked && selected.size >= limits.selected) {
      checkbox.checked = false;
      status(`最多选择 ${limits.selected} 个模型，请先取消其他模型。`, true);
      return;
    }
    if (checkbox.checked) selected.set(model.id, { contextOverride: null, compactPercent: null });
    else {
      selected.delete(model.id);
      missingModels = missingModels.filter(item => item.id !== model.id);
    }
    context.value = compact.value = '';
    syncSettings();
    renderCount();
  });
  context.addEventListener('change', () => { selected.get(model.id).contextOverride = context.value ? Number(context.value) : null; });
  compact.addEventListener('input', () => { selected.get(model.id).compactPercent = compact.value ? compact.valueAsNumber : null; });
  row.append(label, settings);
  return row;
}

/** Updates the model selection count without rebuilding focused controls. */
function renderCount() {
  field('model-count').textContent = selected.size > limits.selected
    ? `已选 ${selected.size} 个，超过 ${limits.selected} 个上限；请取消多余选择后再保存。`
    : `已选 ${selected.size} 个，最多 ${limits.selected} 个。`;
}

/** Models that are still selected but no longer present in the saved catalog. */
function unavailableModels() {
  const known = new Set([...retainedModels, ...catalog].map(({ id }) => id));
  return [...selected.keys()].filter(id => !known.has(id)).map(id => ({ id, name: id }));
}

/** Refreshes the rows after a profile change or successful list request. */
function renderModels() {
  models.replaceChildren();
  if (retainedModels.length) {
    const heading = element('h3', catalog.length ? '已选但未在本次目录确认' : '此前已选模型');
    const rows = element('div', undefined, 'rows');
    rows.append(...retainedModels.map(modelRow));
    models.append(heading, rows);
  }
  if (missingModels.length) {
    const rows = element('div', undefined, 'rows');
    rows.append(...missingModels.map(model => {
      const row = modelRow(model);
      row.querySelector('.model-choice')?.append(element('small', '供应商已不再提供此模型，保存时会移除该选择。'));
      return row;
    }));
    models.append(element('h3', '供应商已不再提供（不可用）'), rows);
  }
  if (catalog.length) {
    const rows = element('div', undefined, 'rows');
    rows.append(...catalog.map(modelRow));
    models.append(element('h3', `本次目录 · ${catalog.length} 个模型`), rows);
  } else if (!retainedModels.length && !missingModels.length) {
    models.append(element('p', '暂无模型，填写 Base URL 和密钥后点击「获取模型」。', 'empty'));
  }
  renderCount();
}

/** Keeps the catalog attached to its canonical upstream, not the raw input text. */
function handleUpstreamChange() {
  syncStoredKeys();
  const upstream = providerAddress(base.value);
  base.setCustomValidity(upstream === null ? '请输入有效的供应商 Base URL（本机可用 HTTP）' : '');
  if (upstream === null || upstream === catalogProvider) return;
  // An entered key belongs to the address at which it was entered, just like a saved key.
  if (catalogProvider !== null) {
    for (const input of keys.querySelectorAll('input')) input.value = '';
    showKeyFailures([]);
  }
  catalogProvider = upstream;
  catalog = [];
  retainedModels = [];
  missingModels = [];
  selected.clear();
  renderModels();
  status('供应商设置已更改，请重新获取模型。');
}

/** Associates catalog errors with the exact credential rows that produced them. */
function showKeyFailures(failures) {
  const reasons = new Map(failures.map(({ key, reason }) => [key, reason]));
  for (const row of keys.children) {
    row.querySelector('.key-error')?.remove();
    const reason = reasons.get(row.dataset.key);
    if (reason) {
      const notice = element('p', reason, 'key-error');
      notice.setAttribute('role', 'status');
      row.append(notice);
    }
  }
}

/** Reconciles selection against a complete catalog, without assuming failed keys lost their models. */
function applyCatalog(result) {
  if (result.successfulKeys === 0) return [];
  const next = new Set(result.models.map(({ id }) => id));
  const known = new Map([...missingModels, ...retainedModels, ...catalog].map(model => [model.id, model]));
  const missing = [...known.values()].filter(({ id }) => selected.has(id) && !next.has(id));
  if (!result.failures.length) {
    for (const model of missing) selected.delete(model.id);
    missingModels = [];
  } else {
    missingModels = missing;
  }
  retainedModels = result.failures.length ? missing : [];
  catalog = result.models;
  renderModels();
  return result.failures.length ? [] : missing.map(({ name }) => name);
}

/** Requests a catalog and summarizes the outcome without losing its per-key attribution. */
function handleFetch() {
  if (conflicted) return;
  handleUpstreamChange();
  if (!base.reportValidity()) return;
  perform(async () => {
    showKeyFailures([]);
    status('正在获取模型…');
    const result = await request('/api/models', {
      id: editingSupplier, baseUrl: base.value, keys: checkedKeyChanges(), revision: current?.revision ?? null,
    });
    showKeyFailures(result.failures);
    const unavailable = applyCatalog(result);
    if (result.successfulKeys === 0) {
      status('未获取到模型，已保留原有选择。请查看各密钥的错误。', true);
      return;
    }
    const partial = result.failures.length ? ` 部分目录不完整，另保留 ${retainedModels.length} 个此前选中的模型。` : '';
    const removedModels = unavailable.length ? ` 已取消不可用模型：${unavailable.join('、')}。` : '';
    status(`获取到 ${result.models.length} 个模型。${partial}${removedModels}`);
  });
}

/** Saves through the single Rust writer and discards the submitted key inputs. */
function handleSave(event) {
  event.preventDefault();
  if (conflicted || !field('supplier-removal').hidden) return;
  handleUpstreamChange();
  if (!base.reportValidity()) return;
  perform(async () => {
    showKeyFailures([]);
    status('正在写入本地配置…');
    const name = nameInput.value.trim();
    if (!name || utf8.encode(name).length > limits.nameBytes) throw new Error(`请输入名称（最多 ${limits.nameBytes} 字节）。`);
    if (selected.size > limits.selected) throw new Error(`最多选择 ${limits.selected} 个模型，请取消多余选择。`);
    const { saved, warning } = await request('/api/suppliers', {
      id: editingSupplier,
      revision: current?.revision ?? null,
      supplier: {
        name, baseUrl: catalogProvider,
        models: [...retainedModels, ...catalog].filter(({ id }) => selected.has(id)),
        selected: [...selected].map(([id, settings]) => ({ id, ...settings })),
      },
      keys: checkedKeyChanges(),
    });
    const index = suppliers.findIndex(item => item.id === saved.id);
    if (index === -1) suppliers.push(saved);
    else suppliers[index] = saved;
    dialog.close();
    homeStatus(warning ? `供应商配置已保存。${warning}` : '供应商配置已保存。');
  });
}

for (const page of ['supplier', 'agent', 'proxy', 'gateway']) {
  field(`${page}-menu`).addEventListener('click', () => handleMenu(page));
}
field('add-supplier').addEventListener('click', () => openSupplier());
field('close-agent-editor').addEventListener('click', () => agentDialog.close());
field('agent-editor').addEventListener('submit', saveAgent);
field('reload-agent').addEventListener('click', reloadAgent);
field('use-latest-agent').addEventListener('click', () => resolveAgentConflict(true));
field('keep-agent-draft').addEventListener('click', () => resolveAgentConflict(false));
agentDialog.addEventListener('cancel', (event) => { if (busy) event.preventDefault(); });
agentDialog.addEventListener('close', restoreFocus);
field('gateway-page').addEventListener('submit', saveGateway);
field('gateway-reload').addEventListener('click', loadGateway);
field('close-editor').addEventListener('click', () => dialog.close());
dialog.addEventListener('cancel', (event) => { if (busy) event.preventDefault(); });
dialog.addEventListener('close', () => {
  editor.reset();
  keys.replaceChildren();
  restoreFocus();
});
field('add-key').addEventListener('click', () => addKey());
field('fetch').addEventListener('click', handleFetch);
field('remove-supplier').addEventListener('click', handleRemoveSupplier);
field('cancel-supplier-removal').addEventListener('click', handleCancelSupplierRemoval);
field('confirm-supplier-removal').addEventListener('click', handleConfirmSupplierRemoval);
field('load-latest').addEventListener('click', readLatest);
field('use-latest').addEventListener('click', () => { if (!busy && latest !== undefined) loadEditor(latest ?? undefined); });
field('keep-draft').addEventListener('click', () => { if (!busy) rebaseDraft(); });
base.addEventListener('input', () => base.setCustomValidity(''));
base.addEventListener('change', handleUpstreamChange);
editor.addEventListener('submit', handleSave);
perform(async () => {
  [limits] = await Promise.all([request('/api/limits'), readConfig()]);
  loaded = true;
  await refreshGatewayRuntime();
});
