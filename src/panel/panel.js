const field = (id) => document.getElementById(id);
const editor = field('editor');
const dialog = field('profile-dialog');
const agents = [['claude', 'Claude Desktop'], ['gpt', 'ChatGPT']];
const nameInput = field('name');
const base = field('base-url');
const keys = field('keys');
const models = field('models');
const sizes = [274_000, 512_000, 1_024_000];
const number = new Intl.NumberFormat('zh-CN');
let profiles = [];
let limits;
let current;
let latest;
let conflicted = false;
const utf8 = new TextEncoder();
let catalogProvider;
let editingAgent;
let loaded = false;
let editButton;
let catalog = [];
let retainedModels = [];
let selected = new Map();
let removed = new Set();
let busy = false;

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
  if (data !== undefined && utf8.encode(data).length > limits.requestBytes) throw new Error('配置请求超过容量限制。');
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
  field('close-editor').disabled = true;
  renderProfiles();
  try {
    await action();
  } catch (error) {
    if (dialog.open) {
      if (error.conflict) showConflict();
      status(error.message, true);
    } else {
      if (error.conflict) {
        try { profiles = await request('/api/profiles'); } catch { /* Keep the original conflict message. */ }
      }
      homeStatus(error.message, true);
    }
  } finally {
    busy = false;
    field('fields').disabled = false;
    field('close-editor').disabled = false;
    renderProfiles();
    if (!dialog.open && editButton) {
      field('profiles').querySelector(`[data-edit="${editButton}"]`)?.focus();
      editButton = undefined;
    }
  }
}

/** Shows save and availability results outside the editor. */
function homeStatus(message, error = false) {
  const feedback = field('home-status');
  feedback.textContent = message;
  feedback.dataset.error = String(error);
}

/** Keeps one displayed record for each fixed Agent. */
function updateProfile(saved) {
  profiles = [...profiles.filter(({ profile }) => profile.agent !== saved.profile.agent), saved];
}

/** Updates availability without changing configuration or restarting the app. */
function handleAvailability(saved) {
  perform(async () => {
    const { profile: { agent }, revision } = saved;
    const enabled = !saved.enabled;
    const result = await request('/api/availability', { agent, enabled, revision });
    updateProfile(result.saved);
    const message = enabled ? '已启用。' : '已禁用，配置仍保留。';
    homeStatus(result.warning ? `${message}${result.warning}` : message);
  });
}

/** Builds one of the two fixed Agent rows from its saved configuration. */
function agentRow(id, title) {
  const saved = profiles.find(({ profile }) => profile.agent === id);
  const card = element('article', undefined, 'agent-card');
  card.dataset.agent = id;
  const icon = element('span', undefined, `agent-icon ${id}`);
  const logo = element('img');
  logo.src = `/icons/${id}.svg`;
  logo.alt = '';
  icon.append(logo);
  const details = element('div', undefined, 'agent-details');
  details.append(element('h2', title), element('p', !loaded ? '配置未加载' : saved ? `已选 ${saved.profile.selected.length} 个模型${saved.keyIds.length ? '' : ' · 请重新输入密钥'}` : '未配置'));
  const actions = element('div', undefined, 'agent-actions');
  const toggle = element('button', saved?.enabled ? '禁用' : '启用');
  toggle.type = 'button';
  toggle.disabled = busy || !saved?.keyIds.length;
  toggle.setAttribute('aria-label', `${saved?.enabled ? '禁用' : '启用'} ${title}`);
  if (!saved?.keyIds.length) toggle.title = '请先保存 API 密钥';
  toggle.addEventListener('click', () => handleAvailability(saved));
  const edit = element('button', '编辑');
  edit.type = 'button';
  edit.disabled = busy || !loaded;
  edit.dataset.edit = id;
  edit.setAttribute('aria-label', `编辑 ${title}`);
  edit.addEventListener('click', () => handleOpen(id, title));
  actions.append(toggle, edit);
  if (saved?.needsRestart) {
    const restart = element('button', '重启');
    restart.type = 'button';
    restart.disabled = true;
    restart.title = '配置已保存。实际应用和重启将在第四步接入。';
    restart.setAttribute('aria-label', `重启 ${title}（尚未接入）`);
    actions.append(restart);
    details.append(element('span', '待应用', 'pending'));
  }
  card.append(icon, details, actions);
  return card;
}

/** Renders both Agent cards even when no configuration has been saved. */
function renderProfiles() {
  field('profiles').replaceChildren(...agents.map(([id, title]) => agentRow(id, title)));
}

/** Opens the existing form for the Agent selected on the home page. */
function handleOpen(id, title) {
  perform(async () => {
    profiles = await request('/api/profiles');
    editingAgent = id;
    editButton = id;
    field('editor-title').textContent = `编辑 ${title}`;
    loadEditor(profiles.find(({ profile }) => profile.agent === id));
    dialog.showModal();
  });
}

function loadEditor(saved) {
  current = saved;
  const profile = saved?.profile;
  nameInput.value = profile?.name || '';
  base.value = profile?.baseUrl || '';
  catalogProvider = providerAddress(base.value);
  catalog = [];
  retainedModels = profile?.models || [];
  selected = new Map((profile?.selected || []).map(({ id, contextOverride }) => [id, contextOverride]));
  removed = new Set();
  keys.replaceChildren();
  renderStoredKeys();
  if (!saved?.keyIds.length) addKey();
  base.setCustomValidity('');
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

function showConflict() {
  conflicted = true;
  latest = undefined;
  field('conflict').hidden = false;
  field('conflict-summary').textContent = '请读取最新配置。当前草稿会保留，不会自动写入。';
  field('use-latest').hidden = field('keep-draft').hidden = true;
  field('save').disabled = field('fetch').disabled = true;
}

function clearConflict() {
  conflicted = false;
  latest = undefined;
  field('conflict').hidden = true;
  field('save').disabled = field('fetch').disabled = false;
}

function readLatest() {
  perform(async () => {
    profiles = await request('/api/profiles');
    latest = profiles.find(({ profile }) => profile.agent === editingAgent) ?? null;
    const profile = latest?.profile;
    const rows = new Map((profile?.models || []).map(model => [model.id, model]));
    const choices = (profile?.selected || []).map(({ id, contextOverride }) =>
      `${rows.get(id)?.name ?? id} [${id}] · ${contextOverride == null ? '自动' : number.format(contextOverride) + ' tokens'}`);
    field('conflict-summary').textContent = latest ?
      `最新：${profile.name} · ${profile.baseUrl} · ${latest.keyIds.length} 把密钥 · ${choices.length ? choices.join('、') : '未选择模型'}。保留草稿会保留当前名称、地址和模型选择，并使用最新版的已保存密钥（仅地址相同）。` :
      '最新：此 Agent 尚未配置。可保留当前草稿继续。';
    field('use-latest').hidden = field('keep-draft').hidden = false;
  });
}

function rebaseDraft() {
  if (latest === undefined) return;
  const sameProvider = latest && providerAddress(latest.profile.baseUrl) === catalogProvider;
  removed = new Set(sameProvider ? latest.keyIds.filter(id => removed.has(id)) : []);
  current = latest ?? undefined;
  renderStoredKeys();
  clearConflict();
  status('已保留草稿并读取最新版。请核对模型和已保存密钥，再手动保存。');
}

/** Switches between the Agent list and the display-only proxy page. */
function handleMenu(proxy) {
  field('profiles').hidden = proxy;
  field('home-status').hidden = proxy;
  field('proxy-page').hidden = !proxy;
  field('page-title').textContent = proxy ? '代理' : 'Agent';
  field('agent-menu').setAttribute('aria-current', proxy ? 'false' : 'page');
  field('proxy-menu').setAttribute('aria-current', proxy ? 'page' : 'false');
}

/** Adds a credential row with an identity that doesn't change when another row is removed. */
function addKey(storedId, label) {
  if (storedId === undefined && keys.querySelectorAll('input').length >= limits.keys) {
    status(`每个 Agent 最多保存 ${limits.keys} 把密钥。`, true);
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
  return !!current && upstream !== null && upstream === providerAddress(current.profile.baseUrl);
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
  if (retained + changes.add.length > limits.keys) throw new Error(`每个 Agent 最多保存 ${limits.keys} 把密钥。`);
  if (changes.add.some(({ secret }) => utf8.encode(secret).length > limits.keyBytes)) {
    throw new Error(`每把密钥最多 ${limits.keyBytes} 字节。`);
  }
  return changes;
}

/** Displays one selectable model and optionally its per-model context control. */
function modelRow(model) {
  const row = element('div', undefined, 'model-row');
  const label = element('label');
  const checkbox = element('input');
  checkbox.type = 'checkbox';
  checkbox.checked = selected.has(model.id);
  const caption = element('span', model.name);
  if (model.name !== model.id) caption.append(element('small', model.id));
  label.append(checkbox, caption);
  const context = element('select');
  context.setAttribute('aria-label', `${model.name}（${model.id}）上下文大小`);
  const upstream = model.upstreamContext;
  const override = selected.get(model.id) ?? null;
  const defaultSize = upstream ?? sizes[0];
  // The empty value means automatic, not a numeric override of this catalog's default.
  context.add(new Option(upstream ? `自动 · 上游 ${number.format(upstream)} tokens` : `自动 · ${defaultSize / 1000}K`, ''));
  for (const size of [...new Set([...sizes, ...(override ? [override] : [])])].sort((a, b) => a - b)) {
    const label = sizes.includes(size) ? `${size / 1000}K` : `${number.format(size)} tokens`;
    context.add(new Option(`固定 · ${label}`, String(size)));
  }
  context.hidden = !checkbox.checked;
  context.value = override == null ? '' : String(override);
  checkbox.addEventListener('change', () => {
    if (checkbox.checked && selected.size >= limits.selected) {
      checkbox.checked = false;
      status(`最多选择 ${limits.selected} 个模型，请先取消其他模型。`, true);
      return;
    }
    if (checkbox.checked) selected.set(model.id, null);
    else selected.delete(model.id);
    context.value = '';
    context.hidden = !checkbox.checked;
    renderCount();
  });
  context.addEventListener('change', () => selected.set(model.id, context.value ? Number(context.value) : null));
  row.append(label, context);
  return row;
}

/** Updates the model selection count without rebuilding focused controls. */
function renderCount() {
  field('model-count').textContent = selected.size > limits.selected
    ? `已选 ${selected.size} 个，超过 ${limits.selected} 个上限；请取消多余选择后再保存。`
    : `已选 ${selected.size} 个，最多 ${limits.selected} 个。`;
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
  if (catalog.length) {
    const rows = element('div', undefined, 'rows');
    rows.append(...catalog.map(modelRow));
    models.append(element('h3', `本次目录 · ${catalog.length} 个模型`), rows);
  } else if (!retainedModels.length) {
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
  const missing = [...retainedModels, ...catalog].filter(({ id }) => selected.has(id) && !next.has(id));
  if (!result.failures.length) {
    for (const model of missing) selected.delete(model.id);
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
      agent: editingAgent, baseUrl: base.value, keys: checkedKeyChanges(), revision: current?.revision ?? null,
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
  if (conflicted) return;
  handleUpstreamChange();
  if (!base.reportValidity()) return;
  perform(async () => {
    showKeyFailures([]);
    status('正在写入本地配置…');
    const name = nameInput.value.trim();
    if (!name || utf8.encode(name).length > limits.nameBytes) throw new Error(`请输入名称（最多 ${limits.nameBytes} 字节）。`);
    if (selected.size > limits.selected) throw new Error(`最多选择 ${limits.selected} 个模型，请取消多余选择。`);
    const { saved, warning } = await request('/api/profiles', {
      revision: current?.revision ?? null,
      profile: {
        agent: editingAgent, name, baseUrl: catalogProvider,
        models: [...retainedModels, ...catalog].filter(({ id }) => selected.has(id)),
        selected: [...selected].map(([id, contextOverride]) => ({ id, contextOverride })),
      },
      keys: checkedKeyChanges(),
    });
    updateProfile(saved);
    dialog.close();
    homeStatus(warning ? `配置已保存到本地文件。${warning}` : '配置已保存到本地文件。');
  });
}

field('agent-menu').addEventListener('click', () => handleMenu(false));
field('proxy-menu').addEventListener('click', () => handleMenu(true));
field('close-editor').addEventListener('click', () => dialog.close());
dialog.addEventListener('cancel', (event) => { if (busy) event.preventDefault(); });
dialog.addEventListener('close', () => {
  editor.reset();
  keys.replaceChildren();
  if (!busy && editButton) {
    field('profiles').querySelector(`[data-edit="${editButton}"]`)?.focus();
    editButton = undefined;
  }
});
field('add-key').addEventListener('click', () => addKey());
field('fetch').addEventListener('click', handleFetch);
field('load-latest').addEventListener('click', readLatest);
field('use-latest').addEventListener('click', () => { if (!busy && latest !== undefined) loadEditor(latest ?? undefined); });
field('keep-draft').addEventListener('click', () => { if (!busy) rebaseDraft(); });
base.addEventListener('input', () => base.setCustomValidity(''));
base.addEventListener('change', handleUpstreamChange);
editor.addEventListener('submit', handleSave);
perform(async () => {
  [limits, profiles] = await Promise.all([request('/api/limits'), request('/api/profiles')]);
  loaded = true;
});
