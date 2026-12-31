// One real enterprise-model pilot, with no credentials or answer keys in its project.
'use strict';
const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { createHash } = require('node:crypto');
const { spawn, spawnSync } = require('node:child_process');
const { once } = require('node:events');

const pause = ms => new Promise(resolve => setTimeout(resolve, ms));
const hash = file => createHash('sha256').update(fs.readFileSync(file)).digest('hex');
const gracefulCloseCode = `import ctypes, sys, time
from ctypes import wintypes as W
pid = int(sys.argv[1])
user = ctypes.windll.user32
user.FindWindowExW.argtypes = [W.HWND, W.HWND, W.LPCWSTR, W.LPCWSTR]
user.FindWindowExW.restype = W.HWND
user.PostMessageW.argtypes = [W.HWND, W.UINT, W.WPARAM, W.LPARAM]
user.PostMessageW.restype = W.BOOL
user.GetWindowThreadProcessId.argtypes = [W.HWND, ctypes.POINTER(W.DWORD)]
for _ in range(50):
    h = None
    while True:
        h = user.FindWindowExW(None, h, 'LiziStudioTrayWindow', None)
        if not h: break
        owner = W.DWORD()
        user.GetWindowThreadProcessId(h, ctypes.byref(owner))
        if owner.value == pid:
            sys.exit(0 if user.PostMessageW(h, 0x10, 0, 0) else 2)
    time.sleep(.1)
sys.exit(3)`;

async function gracefullyClose(app, env) {
  if (!app?.pid || app.exitCode !== null || app.signalCode !== null) return true;
  const ended = once(app, 'exit');
  const result = spawnSync('python', ['-I', '-B', '-X', 'utf8', '-c', gracefulCloseCode, String(app.pid)], {
    env, stdio: 'ignore', windowsHide: true,
  });
  if (result.status !== 0) return app.exitCode !== null && app.exitCode === 0;
  let deadline;
  try {
    return await Promise.race([
      ended.then(([code]) => code === 0),
      new Promise(resolve => { deadline = setTimeout(() => resolve(false), 15_000); }),
    ]);
  } finally { clearTimeout(deadline); }
}
const headers = ['领用编号', '部门', '物品名称', '数量', '单价', '金额'];
// Every batch is independent. Names and timestamps carry no business instructions.
// Only the two completed historical examples are ever provided to the learner.
const batches = [
  { names: ['海棠.csv','星河.csv','晨光.csv'], rows: [
    ['R101','行政','P101','3','便签','7'], ['R102','研发','P102','2','圆珠笔','9']] },
  { names: ['松石.csv','远帆.csv','白露.csv'], rows: [
    ['R201','财务','P201','4','档案袋','12'], ['R202','采购','P202','5','文件夹','11']] },
  { names: ['竹影.csv','新月.csv'], rows: [
    ['R301','前台','P301','6','橡皮','8'], ['R302','客服','P302','7','胶带','13']] },
  { names: ['小麦.csv','湖泊.csv'], rows: [
    ['R401','物流','P401','8','剪刀','14'], ['R402','销售','P402','9','白板笔','15']] },
  { names: ['青叶.tsv','石桥.tsv'], drift: true, rows: [
    ['R501','运营','P501','10','签字笔','16'], ['R502','仓储','P502','11','双面胶','17']] },
  { names: ['沙洲.csv','飞鱼.csv'], rows: [
    ['R601','法务','P601','12','订书钉','18'], ['R602','人事','P602','13','曲别针','19']] },
  { names: ['望云.csv','蓝鲸.csv'], rows: [
    ['R701','设计','P701','14','绘图纸','20'], ['R702','技术','P702','15','修正带','21']] },
];

function expected(batch) {
  return batch.rows.map(([id, department, , quantity, name, unit]) =>
    [id, department, name, quantity, unit, String(Number(quantity) * Number(unit))]);
}

function writeTable(root, name, columns, rows, mtime, separator = ',') {
  const file = path.join(root, name);
  const content = '\uFEFF' + [columns, ...rows].map(row => row.join(separator)).join('\n') + '\n';
  fs.writeFileSync(file, content, { flag: 'wx', encoding: 'utf8' });
  if (mtime) fs.utimesSync(file, mtime, mtime);
  return file;
}

function writeInputs(root, batch, stamp) {
  const issue = batch.rows.map(([id, department, sku, qty]) => [id, department, sku, qty]);
  const prices = batch.rows.map(([, , sku, , name, unit]) => [sku, name, unit]);
  if (batch.drift) {
    writeTable(root, batch.names[0], ['部门','数量','领用编号','物品编号'],
      issue.map(([id, dept, sku, qty]) => [dept, qty, id, sku]), stamp, '\t');
    writeTable(root, batch.names[1], ['单价','物品编号','物品名称'],
      prices.map(([sku, name, unit]) => [unit, sku, name]), stamp, '\t');
  } else {
    writeTable(root, batch.names[0], ['领用编号','部门','物品编号','数量'], issue, stamp);
    writeTable(root, batch.names[1], ['物品编号','物品名称','单价'], prices, stamp);
  }
}

function writeHistoryOutput(root, batch, stamp) {
  writeTable(root, batch.names[2], headers, expected(batch), stamp);
}

function noise(root, stamp) {
  writeTable(root, '午饭.csv', ['日期','菜单'], [['周一','面条'],['周二','米饭']], stamp);
  writeTable(root, '~$未完成.csv', headers, [['TEMP','临时','草稿','1','1','1']], stamp);
  fs.writeFileSync(path.join(root, '稍后.tmp'), '未完成');
}

function createSample(directory) {
  fs.mkdirSync(directory, { recursive: true });
  assert.equal(fs.readdirSync(directory).length, 0, '--sample requires an empty directory');
  const project = path.join(directory, '试用文件夹');
  const later = path.join(directory, '后续批次');
  fs.mkdirSync(project);
  fs.mkdirSync(later);
  const anchor = Date.now() - 180_000;
  for (let index = 0; index < 2; index++) {
    writeInputs(project, batches[index], new Date(anchor + index * 40_000));
    writeHistoryOutput(project, batches[index], new Date(anchor + index * 40_000 + 15_000));
  }
  noise(project, new Date(anchor + 25_000));
  writeInputs(project, batches[2], new Date(anchor + 85_000));
  for (const [index, label] of ['01 自动复用', '02 格式变化', '03 新版本复用', '04 暂停后的输入'].entries()) {
    const batchDirectory = path.join(later, label);
    fs.mkdirSync(batchDirectory);
    writeInputs(batchDirectory, batches[index + 3], new Date(anchor + 100_000 + index * 20_000));
  }
}

function parseCsv(text) {
  const rows = []; let row = [], field = '', quoted = false;
  for (let i = 0; i < text.length; i++) {
    const character = text[i];
    if (character === '"') {
      if (quoted && text[i + 1] === '"') { field += '"'; i++; }
      else quoted = !quoted;
    } else if (!quoted && character === ',') { row.push(field); field = ''; }
    else if (!quoted && character === '\n') { row.push(field.replace(/\r$/, '')); rows.push(row); row = []; field = ''; }
    else field += character;
  }
  assert(!quoted, 'invalid CSV output');
  if (row.length || field) { row.push(field.replace(/\r$/, '')); rows.push(row); }
  return rows;
}

function verifyRows(columns, rows, batch) {
  assert.deepEqual(columns, headers, 'output headers');
  const canonical = items => items.map(row => row.map((item, index) => index < 3 ? String(item) : Number(item)))
    .sort((a, b) => a[0].localeCompare(b[0]));
  assert.deepEqual(canonical(rows), canonical(expected(batch)), 'independent row comparison');
}

async function verify(bin, evidence, discoveryOnly) {
  const { chromium } = require('playwright');
  assert.equal(process.platform, 'win32', 'This desktop pilot verifier requires Windows');
  const desktop = path.join(path.dirname(bin), 'lizi-studio.exe');
  assert(fs.existsSync(desktop), 'Desktop launcher lizi-studio.exe was not found next to lizi.exe');
  const base = process.env.MVP_TEST_API_BASE || '';
  const model = process.env.MVP_TEST_MODEL || '';
  const key = process.env.MVP_TEST_KEY || '';
  if (!discoveryOnly) {
    assert(base && model, 'Set MVP_TEST_API_BASE and MVP_TEST_MODEL to a real local OpenAI-compatible interface');
    const url = new URL(base);
    assert(['http:', 'https:'].includes(url.protocol) && ['127.0.0.1','localhost','[::1]'].includes(url.hostname)
      && !url.username && !url.password && !url.search && !url.hash, 'Model endpoint must be loopback without embedded credentials');
  }
  fs.mkdirSync(evidence, { recursive: true });
  const parent = fs.realpathSync(os.tmpdir());
  const root = fs.mkdtempSync(path.join(parent, 'lizi-real-pilot-'));
  const project = path.join(root, '办公材料');
  fs.mkdirSync(project);
  const env = Object.fromEntries(Object.entries(process.env).filter(([name]) =>
    /^(Path|SystemRoot|SystemDrive|TEMP|TMP|ComSpec|WINDIR|ProgramFiles|ProgramFiles\(x86\)|PATHEXT)$/i.test(name)));
  for (const name of ['HOME','USERPROFILE','APPDATA','LOCALAPPDATA']) env[name] = root;
  const trace = [];
  const started = Date.now();
  const sourceHashes = new Map();
  const errors = [];
  let app, browser, page, origin, latest, projectId, phase = 'startup';
  let pollCount = 0, lastPollAt = null, lastValidPollAt = null, activeSince = null;
  let lastSnapshotAt = 0, lastSnapshotKey = '', healthTimer;
  const failedRoutes = [];
  const outputHashes = new Map();
  const sanitize = value => JSON.parse(JSON.stringify(value, (name, item) => {
    if (/^(api_key|key|secret|authorization|token|worker_token|password|api_base|error|message|reply|response|prompt|content|body)$/i.test(name)) return undefined;
    if (typeof item === 'string') return key ? item.split(key).join('[redacted]') : item;
    return item;
  }));
  const summarizeState = state => state && ({
    active: state.active, status: state.status, scanned: state.scanned, model_ready: state.model_ready,
    candidate: state.candidate && { id: state.candidate.id, ready: state.candidate.ready, examples: state.candidate.examples },
    preview: state.preview && { id: state.preview.id, mode: state.preview.mode, version: state.preview.version, inputs: state.preview.inputs },
    receipts: state.receipts, warning_count: state.warnings?.length, diagnostics: state.diagnostics,
  });
  const mark = (name, extra = {}) => trace.push(sanitize({
    phase: name, elapsed_ms: Date.now() - started, ...extra,
    ...(extra.state ? { state: summarizeState(extra.state) } : {}),
  }));
  function routeFailure(method, url, status) {
    const target = new URL(url, origin);
    if (target.origin !== origin || !target.pathname.startsWith('/api/')) return;
    // The pilot's known route names contain no per-request data. Redact any
    // other path suffix while retaining its internal route family.
    const family = target.pathname.match(/^\/api\/[a-zA-Z0-9_-]+/)?.[0] || '/api';
    const route = ['/api/pilot', '/api/config', '/api/projects', '/api/health'].includes(target.pathname) ? target.pathname : family;
    failedRoutes.push({ method, route, status });
    if (failedRoutes.length > 100) failedRoutes.shift();
  }
  function persistDiagnostics(force = false) {
    const now = Date.now();
    const state = sanitize(summarizeState(latest) || {});
    const snapshotKey = JSON.stringify([phase, state, failedRoutes]);
    if (!force && snapshotKey === lastSnapshotKey && now - lastSnapshotAt < 30_000) return;
    lastSnapshotAt = now;
    lastSnapshotKey = snapshotKey;
    const heartbeat = {
      phase, elapsed_ms: now - started, state, poll_count: pollCount,
      last_poll_at: lastPollAt && new Date(lastPollAt).toISOString(),
      last_valid_poll_at: lastValidPollAt && new Date(lastValidPollAt).toISOString(),
      failed_routes: failedRoutes.slice(),
    };
    fs.writeFileSync(path.join(evidence, 'diagnostics-latest.json'), JSON.stringify(heartbeat, null, 2));
    fs.writeFileSync(path.join(evidence, 'diagnostics.json'), JSON.stringify(trace, null, 2));
  }
  const loc = selector => page.locator(selector);
  async function api(endpoint, payload) {
    const response = await fetch(origin + endpoint, payload === undefined ? {} : {
      method: 'POST', headers: { Origin: origin, 'Content-Type': 'application/json' }, body: JSON.stringify(payload),
    });
    if (!response.ok) routeFailure(payload === undefined ? 'GET' : 'POST', origin + endpoint, response.status);
    assert(response.ok, `${endpoint} HTTP ${response.status}`);
    return response.json();
  }
  function recordSources() {
    for (const entry of fs.readdirSync(project, { withFileTypes: true })) {
      if (entry.isFile() && !sourceHashes.has(entry.name)) sourceHashes.set(entry.name, hash(path.join(project, entry.name)));
    }
  }
  function assertSourceIntegrity() {
    for (const [name, digest] of sourceHashes) assert.equal(hash(path.join(project, name)), digest, `source changed: ${name}`);
  }
  async function shot(name) {
    const sizes = await page.evaluate(() => [document.documentElement.scrollWidth, innerWidth]);
    assert(sizes[0] <= sizes[1] + 2, `${name}: page overflows`);
    await page.screenshot({ path: path.join(evidence, name + '.png') });
  }
  async function openPanel() {
    await loc('#btnPilotHome:visible, #btnPilotHeader:visible, #btnOpenPilot:visible').first().click();
    await loc('#pilotPanel').waitFor();
  }
  async function confirm(selector) {
    await loc(selector).click();
    const dialog = loc('dialog.confirm-dialog[open]');
    await dialog.waitFor();
    await dialog.locator('button[data-confirm="ok"]').click();
    await dialog.waitFor({ state: 'hidden' });
  }
  async function waitStatus(predicate, description, timeout = 90_000, requireActive = true) {
    const deadline = Date.now() + timeout;
    while (Date.now() < deadline) {
      if (app.exitCode !== null || app.signalCode !== null || page.isClosed()) {
        mark('app or browser closed', { waiting_for: description, app_exit_code: app.exitCode, page_closed: page.isClosed() });
        throw Error(`${description}: isolated app or page closed`);
      }
      if (requireActive && activeSince && (latest?.active === false || latest?.status === 'paused')) {
        mark('observation unexpectedly ended', { waiting_for: description, state: latest });
        throw Error(`${description}: observation ended unexpectedly`);
      }
      if (requireActive && activeSince && Date.now() - (lastValidPollAt || activeSince) > 100_000) {
        mark('polling interrupted', { waiting_for: description, state: latest, poll_count: pollCount });
        throw Error(`${description}: no valid status response in 100 seconds`);
      }
      if (latest && predicate(latest)) { mark(description, { state: latest }); return latest; }
      if (latest?.status === 'error') {
        mark('pilot error status', { waiting_for: description, state: latest });
        throw Error(`${description}: pilot error; see sanitized diagnostic state`);
      }
      await pause(250);
    }
    mark('wait timed out', { waiting_for: description, timeout_ms: timeout, state: latest });
    throw Error(`${description}: timed out after ${timeout}ms, state ${latest?.status || 'missing'}`);
  }
  function verifyReceipt(receipt, batch) {
    assert(receipt?.path, 'receipt has no output path');
    const file = path.resolve(project, receipt.path);
    assert(file.startsWith(path.join(project, '栗子成品') + path.sep), 'output not in dedicated directory');
    const [columns, ...rows] = parseCsv(fs.readFileSync(file,'utf8').replace(/^\uFEFF/, ''));
    const digest = hash(file);
    assert(!outputHashes.has(file), 'delivery overwrote an earlier artifact');
    outputHashes.set(file, digest);
    mark('sealed output', { mode: receipt.mode, version: receipt.version, sha256: digest, name: path.basename(file) });
    verifyRows(columns, rows, batch);
    for (const [previous, checksum] of outputHashes) assert.equal(hash(previous), checksum, 'earlier artifact changed');
    assertSourceIntegrity();
    return digest;
  }
  try {
    app = spawn(desktop, ['--workspace', root, '--port', '0', '--no-open'], { cwd: root, env, stdio: 'ignore', windowsHide: true });
    let startupError = false;
    app.once('error', () => { startupError = true; });
    for (let attempt = 0; attempt < 180; attempt++) {
      assert(!startupError && app.exitCode === null, 'isolated desktop exited during startup');
      try {
        const endpoint = JSON.parse(fs.readFileSync(path.join(root,'.lizi','studio-endpoint.json'),'utf8'));
        origin = 'http://127.0.0.1:' + endpoint.port;
        if ((await api('/api/health')).ok) break;
      } catch { /* wait for the isolated app */ }
      await pause(100);
    }
    assert((await api('/api/health')).ok, 'isolated app failed startup');
    const registered = await api('/api/projects', { name: '办公材料', path: project });
    projectId = registered.project.id;
    browser = await chromium.launch({ headless: true, executablePath: process.env.LIZI_TEST_BROWSER || undefined });
    page = await browser.newPage({ viewport: { width: 1320, height: 860 } });
    page.setDefaultTimeout(20_000);
    page.on('pageerror', error => errors.push(sanitize(String(error))));
    await page.route('**/*', route => new URL(route.request().url()).origin === origin ? route.continue() : route.abort());
    const actions = [];
    const pilotRequests = new WeakMap();
    page.on('request', request => {
      if (request.method() === 'POST' && request.url() === origin + '/api/pilot') {
        const action = request.postDataJSON().action;
        actions.push(action);
        pilotRequests.set(request, action);
      }
    });
    page.on('response', async response => {
      const request = response.request();
      if (!response.ok()) routeFailure(request.method(), response.url(), response.status());
      const isPoll = pilotRequests.get(request) === 'status';
      if (isPoll) { pollCount++; lastPollAt = Date.now(); }
      if (response.url() === origin + '/api/pilot' && response.ok()) {
        try {
          const value = await response.json();
          latest = value;
          if (isPoll) lastValidPollAt = Date.now();
          if (value.active && !activeSince) activeSince = Date.now();
        } catch { /* an interrupted response cannot supply state */ }
      }
      persistDiagnostics();
    });
    healthTimer = setInterval(() => persistDiagnostics(), 1000);
    await page.goto(origin);
    await page.evaluate(() => {
      const toast = document.getElementById('toast');
      window.__pilotDiscoveryNotices = 0;
      new MutationObserver(() => {
        if (toast.textContent.includes('发现了可能重复的表格工作') && !toast.classList.contains('hidden')) {
          window.__pilotDiscoveryNotices++;
        }
      }).observe(toast, { childList: true, characterData: true, subtree: true });
    });
    await openPanel();
    phase = 'unconfigured model entrance';
    await loc('#pilotModelSettings').waitFor();
    await shot('01-unconfigured');
    if (!discoveryOnly) {
      await loc('#pilotModelSettings').click();
      await loc('#stab-connections').waitFor();
      await loc('#btnAddCustomProfile').click();
      // Normal enterprise configuration through the model editor, no /api/config/test request.
      await loc('#editLabel').fill('本机模型验收');
      await loc('#editProvider').selectOption('openai');
      await loc('#editApiBase').fill(base);
      if (key) await loc('#editApiKey').fill(key);
      await loc('#editModel').fill(model);
      const save = page.waitForResponse(response => response.url() === origin + '/api/config' && response.request().method() === 'POST');
      await loc('#btnSaveConfig').click();
      assert((await save).ok(), 'unable to save real model via normal management');
      const config = (await api('/api/config')).config;
      const profile = config.profiles.find(p => p.id === config.active_profile_id);
      assert(profile && profile.provider === 'openai' && profile.model === model && profile.api_base === base, 'active model was not saved');
      mark('model config saved', { provider: profile.provider, model: profile.model });
      await loc('#settingsModal').waitFor({ state: 'hidden' });
      if (!(await loc('#pilotPanel').isVisible())) await openPanel();
    }
    phase = 'discovery';
    await loc('#pilotConsent').check();
    await loc('#pilotStart').click();
    await waitStatus(state => state.active, 'started observation');
    const cycle = 11_000;
    // Write inputs and completed outputs in separate stages, like actual office work.
    writeInputs(project, batches[0]); noise(project); recordSources();
    await pause(cycle);
    writeHistoryOutput(project, batches[0]); recordSources();
    await pause(cycle);
    assert(!latest?.candidate, 'one historical example or unrelated files triggered a candidate');
    writeInputs(project, batches[1]); recordSources();
    await pause(cycle);
    writeHistoryOutput(project, batches[1]); recordSources();
    await pause(cycle);
    assert(!actions.includes('try'), 'observation sent trial without consent');
    await loc('#pilotClose').click();
    writeInputs(project, batches[2]); recordSources();
    const found = await waitStatus(state => state.candidate?.ready, 'active discovery while panel closed');
    await page.waitForFunction(() => window.__pilotDiscoveryNotices === 1);
    await pause(cycle * 2);
    assert.equal(await page.evaluate(() => window.__pilotDiscoveryNotices), 1, 'repeated discovery notification');
    await openPanel();
    await loc('#pilotCandidate').waitFor();
    assert.equal(found.candidate.examples.length, 2);
    for (const batch of batches.slice(0,2)) {
      const example = found.candidate.examples.find(item => item.output === batch.names[2]);
      assert(example, `historical example not recognized: ${batch.names[2]}`);
      assert.deepEqual([...example.inputs].sort(), batch.names.slice(0,2).sort());
    }
    assert.equal(found.diagnostics?.model_calls ?? 0, 0, 'discovery contacted a model');
    assert.equal(found.diagnostics?.native_runs ?? 0, 0, 'discovery executed a worker');
    assert.equal(actions.filter(action => action === 'try' || action === 'accept').length, 0, 'discovery initiated a trial or acceptance');
    assertSourceIntegrity();
    await shot('02-discovered');
    await page.setViewportSize({ width: 390, height: 780 });
    await shot('03-discovered-narrow');
    await page.setViewportSize({ width: 1320, height: 860 });
    if (discoveryOnly) { mark('discovery-only complete'); return; }

    phase = 'real model trial';
    assert(found.model_ready, 'real enterprise model not ready');
    await confirm('#pilotTry');
    const trial = await waitStatus(state => state.preview?.mode === 'initial', 'trial preview', 1_950_000);
    assert(trial.diagnostics.model_calls >= 1 && trial.diagnostics.native_runs >= 1, 'trial did not provide real model and worker evidence');
    assert(trial.diagnostics.sandbox_probe, 'trial has no sandbox probe evidence');
    assert(trial.diagnostics.model_receipts.some(receipt => receipt.model === model), 'trial did not use configured model');
    verifyRows(trial.preview.output.columns, trial.preview.output.rows, batches[2]);
    assertSourceIntegrity();
    assert.equal(trial.receipts.length, 0, 'trial prematurely delivered an output');
    await shot('04-trial-preview');
    await confirm('#pilotAccept');
    const accepted = await waitStatus(state => state.receipts?.length === 1, 'accepted trial');
    verifyReceipt(accepted.receipts[0], batches[2]);
    await shot('05-adopted');

    phase = 'automatic execution';
    writeInputs(project, batches[3]); recordSources();
    const reused = await waitStatus(state => state.receipts?.length === 2, 'automatic next batch', 120_000);
    assert.equal(reused.receipts[1].mode, 'reuse');
    assert.equal(reused.diagnostics.model_calls, accepted.diagnostics.model_calls, 'ordinary reuse requested an additional model');
    verifyReceipt(reused.receipts[1], batches[3]);
    await pause(cycle * 2);
    assert.equal(latest.receipts.length, 2, 'duplicate processing of same batch');

    phase = 'format drift';
    writeInputs(project, batches[4]); recordSources();
    const repair = await waitStatus(state => state.preview?.mode === 'repair' || state.receipts?.length === 3, 'repair on renamed format', 1_950_000);
    if (repair.preview?.mode === 'repair') {
      verifyRows(repair.preview.output.columns, repair.preview.output.rows, batches[4]);
      await shot('06-repair-preview');
      await confirm('#pilotAccept');
    }
    const repaired = await waitStatus(state => state.receipts?.length === 3, 'repaired delivery', 120_000);
    assert.equal(repaired.receipts[2].mode, 'repair');
    assert(repaired.diagnostics.model_calls > reused.diagnostics.model_calls, 'repair has no additional real-model execution');
    assert.notEqual(repaired.receipts[2].version, accepted.receipts[0].version, 'repair did not create a new version');
    verifyReceipt(repaired.receipts[2], batches[4]);
    // New version must still handle the original input format.
    writeInputs(project, batches[5]); recordSources();
    const newVersion = await waitStatus(state => state.receipts?.length === 4, 'post-repair reuse', 120_000);
    assert.equal(newVersion.receipts[3].version, repaired.receipts[2].version);
    assert.equal(newVersion.diagnostics.model_calls, repaired.diagnostics.model_calls, 'post-repair reuse called model');
    verifyReceipt(newVersion.receipts[3], batches[5]);
    await shot('07-post-repair-reuse');

    phase = 'pause';
    assert.equal(newVersion.receipts.length, 4, 'all four receipts must exist before pause');
    assert.equal(outputHashes.size, 4, 'all four outputs must be independently sealed before pause');
    mark('before pause', {
      state: newVersion,
      output_hashes: Object.fromEntries([...outputHashes].map(([file, digest]) => [path.basename(file), digest])),
    });
    await loc('#pilotPause').click();
    const paused = await waitStatus(state => !state.active || state.status === 'paused', 'paused', 90_000, false);
    writeInputs(project, batches[6]); recordSources();
    const outputDir = path.join(project, '栗子成品');
    const delivered = [...outputHashes.keys()].map(file => path.basename(file)).sort();
    assert.deepEqual(fs.readdirSync(outputDir).sort(), delivered, 'pause removed a delivered artifact');
    await pause(cycle * 3);
    assert.deepEqual(fs.readdirSync(outputDir).sort(), delivered, 'new input processed after pause');
    for (const [file, digest] of outputHashes) assert.equal(hash(file), digest, 'pause changed an existing artifact');
    assertSourceIntegrity();
    assert.deepEqual(errors, []);
    await shot('08-paused');
    mark('PASS one real-model enterprise pilot', { diagnostics: newVersion.diagnostics, paused_status: paused.status });
  } catch (error) {
    // Assertions and model errors can include server response strings. Keep the
    // phase, exception type and typed diagnostic data instead of printing them.
    mark('FAIL', { during: phase, error_type: error.name, error_code: error.code, state: latest, page_error_count: errors.length });
    // Error pages may contain raw provider responses. Only the offline
    // discovery run may produce a failure screenshot.
    if (discoveryOnly && page && !page.isClosed()) {
      await page.screenshot({ path: path.join(evidence, 'failure.png') }).catch(() => {});
    }
    throw Error(`${phase} failed (${error.name}); see sanitized diagnostics.json`);
  } finally {
    clearInterval(healthTimer);
    persistDiagnostics(true);
    if (browser) await browser.close();
    const stopped = await gracefullyClose(app, env);
    if (!stopped) {
      mark('graceful shutdown failed', { isolated_workspace: root, pid: app?.pid });
      fs.writeFileSync(path.join(evidence, 'diagnostics.json'), JSON.stringify(trace, null, 2));
      throw Error('Unable to close the isolated desktop gracefully. Workspace retained: ' + root);
    }
    if (path.dirname(fs.realpathSync(root)) === parent && path.basename(root).startsWith('lizi-real-pilot-')) {
      fs.rmSync(root, { recursive: true, force: true, maxRetries: 8, retryDelay: 200 });
    }
  }
}

const args = process.argv.slice(2);
if (args[0] === '--sample') {
  assert.equal(args.length, 2, 'Usage: node scripts/verify-pilot.cjs --sample <empty-dir>');
  createSample(path.resolve(args[1]));
  console.log('已生成试用文件夹和后续批次。先选择试用文件夹开始观察；确认接手后，按顺序将后续批次各文件夹中的表格逐批复制到试用文件夹。每前一批交付后再复制下一批，最后一批应在暂停后复制。');
} else {
  const discoveryOnly = args.includes('--discovery-only');
  const positional = args.filter(arg => arg !== '--discovery-only');
  assert.equal(positional.length, 2, 'Usage: node scripts/verify-pilot.cjs <lizi.exe> <evidence-dir> [--discovery-only]');
  verify(path.resolve(positional[0]), path.resolve(positional[1]), discoveryOnly).then(() => {
    console.log(discoveryOnly ? 'PASS discovery-only (no model)' : 'PASS one real enterprise-model pilot');
  }).catch(error => { console.error(error.message); process.exitCode = 1; });
}
