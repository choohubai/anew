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
let current;
let editingAgent;
let loaded = false;
let editButton;
let catalog = [];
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
  const response = await fetch(path, payload === undefined ? undefined : {
    method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(payload),
  });
  const body = await response.json();
  if (!response.ok) {
    if (body.key) showKeyFailures([{ key: body.key, reason: body.error }]);
    throw new Error(body.error || '配置请求失败');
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
    if (dialog.open) status(error.message, true);
    else homeStatus(error.message, true);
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
function handleAvailability(agent, enabled) {
  perform(async () => {
    updateProfile(await request('/api/availability', { agent, enabled }));
    homeStatus(enabled ? '已启用。' : '已禁用，配置仍保留。');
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
  details.append(element('h2', title), element('p', !loaded ? '配置未加载' : saved ? `已选 ${saved.profile.selected.length} 个模型` : '未配置'));
  const actions = element('div', undefined, 'agent-actions');
  const toggle = element('button', saved?.enabled ? '禁用' : '启用');
  toggle.type = 'button';
  toggle.disabled = busy || !saved;
  toggle.setAttribute('aria-label', `${saved?.enabled ? '禁用' : '启用'} ${title}`);
  if (!saved) toggle.title = '请先保存配置';
  toggle.addEventListener('click', () => handleAvailability(id, !saved.enabled));
  const edit = element('button', '编辑');
  edit.type = 'button';
  edit.disabled = busy || !loaded;
  edit.dataset.edit = id;
  edit.setAttribute('aria-label', `编辑 ${title}`);
  edit.addEventListener('click', () => handleOpen(id, title, saved));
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
function handleOpen(id, title, saved) {
  editingAgent = id;
  editButton = id;
  current = saved?.profile;
  field('editor-title').textContent = `编辑 ${title}`;
  nameInput.value = current?.name || '';
  base.value = current?.baseUrl || '';
  catalog = current?.models || [];
  selected = new Map((current?.selected || []).map(({ id, contextOverride }) => [id, contextOverride]));
  removed = new Set();
  keys.replaceChildren();
  for (const [index, id] of (saved?.keyIds || []).entries()) addKey(id, index + 1);
  if (!saved) addKey();
  syncStoredKeys();
  status('');
  renderModels();
  dialog.showModal();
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

/** Determines whether stored credentials belong to the form’s endpoint. */
function canReuseKeys() {
  return current && URL.canParse(base.value) && new URL(base.value).origin === new URL(current.baseUrl).origin;
}

/** Hides credentials from a different origin rather than implying they will be sent. */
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
  context.add(new Option(upstream ? `上游 · ${number.format(upstream)} tokens` : `${defaultSize / 1000}K（默认）`, ''));
  for (const size of [...new Set([...sizes, ...(override ? [override] : [])])].sort((a, b) => a - b)) {
    if (size === defaultSize && size !== override) continue;
    const label = sizes.includes(size) ? `${size / 1000}K` : `${number.format(size)} tokens`;
    context.add(new Option(label, String(size)));
  }
  context.hidden = !checkbox.checked;
  context.value = override == null ? '' : String(override);
  checkbox.addEventListener('change', () => {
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
  field('model-count').textContent = `已选 ${selected.size} 个，可多选。`;
}

/** Refreshes the rows after a profile change or successful list request. */
function renderModels() {
  models.replaceChildren();
  if (catalog.length === 0) models.append(element('p', '暂无模型，填写 Base URL 和密钥后点击「获取模型」。', 'empty'));
  for (const model of catalog) models.append(modelRow(model));
  renderCount();
}

/** Clears stale model choices when the upstream endpoint or Agent type changes. */
function handleUpstreamChange() {
  syncStoredKeys();
  catalog = [];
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
  const next = new Map(result.models.map((model) => [model.id, model]));
  const unavailable = [];
  for (const model of catalog) {
    if (!selected.has(model.id) || next.has(model.id)) continue;
    if (result.failures.length) next.set(model.id, model);
    else {
      unavailable.push(model.name);
      selected.delete(model.id);
    }
  }
  catalog = [...next.values()];
  renderModels();
  return unavailable;
}

/** Requests a catalog and summarizes the outcome without losing its per-key attribution. */
function handleFetch() {
  if (!base.reportValidity()) return;
  perform(async () => {
    showKeyFailures([]);
    status('正在获取模型…');
    const result = await request('/api/models', {
      agent: editingAgent, baseUrl: base.value, keys: keyChanges(),
    });
    showKeyFailures(result.failures);
    const unavailable = applyCatalog(result);
    if (result.successfulKeys === 0) {
      status('未获取到模型，已保留原有选择。请查看各密钥的错误。', true);
      return;
    }
    const partial = result.failures.length ? ' 部分密钥获取失败，已保留此前选中的模型。' : '';
    const removedModels = unavailable.length ? ` 已取消不可用模型：${unavailable.join('、')}。` : '';
    status(`获取到 ${result.models.length} 个模型。${partial}${removedModels}`);
  });
}

/** Saves through the single Rust writer and discards the submitted key inputs. */
function handleSave(event) {
  event.preventDefault();
  perform(async () => {
    showKeyFailures([]);
    status('正在保存…');
    const { saved, warning } = await request('/api/profiles', {
      profile: {
        agent: editingAgent, name: nameInput.value, baseUrl: base.value,
        models: catalog, selected: [...selected].map(([id, contextOverride]) => ({ id, contextOverride })),
      },
      keys: keyChanges(),
    });
    updateProfile(saved);
    dialog.close();
    homeStatus(warning ? `配置已保存。${warning}` : '配置已保存。');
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
base.addEventListener('change', handleUpstreamChange);
editor.addEventListener('submit', handleSave);
perform(async () => {
  profiles = await request('/api/profiles');
  loaded = true;
});
