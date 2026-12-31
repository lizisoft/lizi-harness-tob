const pilot = (() => {
  const labels = {
    observing: '观察中', found: '发现重复工作', working: '正在试做',
    preview: '试做完成，待确认', active: '已接手', repair: '格式变化，待重新确认',
    error: '需要处理', paused: '已暂停'
  };
  const seen = new Set();
  const sections = new Map();
  let projectId = null;
  let token = '';
  let state = null;
  let acceptedPreview = null;
  let generation = 0;
  let actionSerial = 0;
  let pending = '';
  let polling = false;
  let lastMessage = '';
  let returnToPilot = false;
  let returnAfterProject = false;
  let opener = null;
  let paused = false;

  const show = (id, yes) => $(id).classList.toggle('hidden', !yes);
  const enabled = (id, yes) => { $(id).disabled = !yes; };
  const string = value => String(value ?? '');
  const esc = value => rendering.escapeHtml(string(value));
  const selected = () => projects.find(p => p.id === activeProjectId);
  const opened = () => !$('pilotPanel').classList.contains('hidden');

  async function request(action, id, auth, extra = {}, keepalive = false, signal) {
    const res = await fetch('/api/pilot', {
      method: 'POST', headers: {'Content-Type':'application/json'}, keepalive, signal,
      body: JSON.stringify({ action, project_id:id, ...(auth ? {token:auth} : {}), ...extra })
    });
    const result = await res.json().catch(() => ({}));
    if (!res.ok) throw Object.assign(new Error(result.error || result.message || `请求未成功（${res.status}）`), {status:res.status});
    if (typeof result.active !== 'boolean') throw new Error('工作接手服务未返回有效状态');
    return result;
  }

  function invalidate() {
    const old = { project:projectId, auth:token };
    generation++;
    token = '';
    state = null;
    pending = '';
    polling = false;
    acceptedPreview = null;
    lastMessage = '';
    $('pilotConsent').checked = false;
    return old;
  }

  function endPrevious(old, keepalive = false) {
    if (!old.project || !old.auth) return Promise.resolve();
    return request('pause', old.project, old.auth, {}, keepalive);
  }

  function syncProject() {
    const next = activeProjectId || null;
    if (next !== projectId) {
      const old = invalidate();
      projectId = next;
      paused = false;
      endPrevious(old, true).catch(() => {});
      if (returnAfterProject && next) {
        returnAfterProject = false;
        $('pilotPanel').classList.remove('hidden');
      }
    }
    render();
  }

  function setSection(id, value, build) {
    const signature = JSON.stringify(value);
    if (sections.get(id) !== signature) {
      sections.set(id, signature);
      $(id).innerHTML = value ? build(value) : '';
    }
    show(id, Boolean(value));
  }

  function outputTable(output) {
    const columns = Array.isArray(output?.columns) ? output.columns : [];
    const rows = Array.isArray(output?.rows) ? output.rows : [];
    if (!columns.length) return '<p class="pilot-muted">该结果没有可显示的表格。</p>';
    return `<p class="pilot-table-count">${rows.length} 行 · ${columns.length} 列</p>
      <div class="pilot-table-wrap" tabindex="0" aria-label="可滚动查看试做表格"><table><thead><tr><th scope="col">行</th>${columns.map(c=>`<th scope="col">${esc(c)}</th>`).join('')}</tr></thead><tbody>${rows.map((r, i)=>`<tr><th scope="row">${i+1}</th>${columns.map((c,k)=>`<td>${esc(Array.isArray(r)?r[k]:r?.[c])}</td>`).join('')}</tr>`).join('')}</tbody></table></div>`;
  }

  function renderPreview(value) {
    const v = value.preview;
    const repair = v.mode === 'repair';
    const title = value.status === 'active' ? '最近成品' : repair ? '修复后试做结果' : '试做结果';
    const version = v.version ? `<span class="pilot-version">版本 ${esc(v.version)}</span>` : '';
    const prior = repair && value.previous && value.previous.version !== v.version ? `<details class="pilot-previous"><summary>查看此前版本 ${esc(value.previous.version)}</summary>${outputTable(value.previous.output)}</details>` : '';
    return `<div class="pilot-section-head"><h3>${title}</h3>${version}</div>
      ${v.summary?`<p class="pilot-summary">${esc(v.summary)}</p>`:''}
      ${v.inputs?.length?`<div class="pilot-inputs">输入文件 <span>${v.inputs.map(esc).join(' · ')}</span></div>`:''}
      ${repair && value.status!=='active'?`<div class="pilot-repair-note">发现文件格式变化，已试做新版本。请核对结果后重新确认。${value.previous?.version?` 上一版 ${esc(value.previous.version)} → 新版 ${esc(v.version)}`:''}</div>`:''}
      ${outputTable(v.output)}${prior}`;
  }

  function renderCandidate(candidate) {
    return `<div class="pilot-section-head"><h3>${esc(candidate.title || '发现的工作')}</h3><span class="pilot-version">${candidate.ready?'可以试做':'等待新一组材料'}</span></div>
      <p class="pilot-summary">从同一目录中发现了可能属于同一工作的历史输入和成品。</p>
      <ul class="pilot-example-list">${(candidate.examples||[]).map((example,i)=>`<li><span class="pilot-example-num">示例 ${i+1}</span><div class="pilot-example-files">${(example.inputs||[]).map(esc).join(' · ')}</div><span class="pilot-example-arrow" aria-hidden="true">→</span><div class="pilot-example-output">${esc(example.output || '等待试做')}</div></li>`).join('')}</ul>`;
  }

  function renderReceipts(receipts) {
    const mode = { initial:'首次接手', reuse:'自动处理', repair:'格式修复' };
    return `<div class="pilot-section-head"><h3>已交付成品</h3><span class="pilot-version">${receipts.length} 份</span></div>
      <ul class="pilot-receipt-list">${receipts.slice().reverse().map(receipt=>`<li><div><strong>${esc(receipt.path)}</strong><small>${esc(mode[receipt.mode] || receipt.mode)}${receipt.version?` · ${esc(receipt.version)}`:''}</small></div><span>已保存</span></li>`).join('')}</ul>`;
  }

  function render() {
    const project = selected();
    $('pilotProject').textContent = project?.name || '尚未选择文件夹';
    $('pilotProjectPath').textContent = project ? cleanPathDisplay(project.display_path || project.path) : '';
    const selector = $('pilotProjectSelect');
    const projectOptions = JSON.stringify(projects.map(p=>[p.id,p.name]));
    if (selector.dataset.options !== projectOptions) {
      selector.replaceChildren(new Option('选择已有项目',''), ...projects.map(p=>new Option(p.name,p.id)));
      selector.dataset.options = projectOptions;
    }
    selector.value = project?.id || '';
    enabled('pilotProjectSelect', Boolean(projects.length) && pending !== 'start');
    enabled('pilotPickFolder', pending !== 'start');

    const live = Boolean(token && state?.active);
    const status = state?.status || (paused ? 'paused' : '');
    const label = pending === 'start' ? '正在开启' : pending === 'try' ? '正在提交试做' : pending === 'accept' ? '正在确认' : labels[status] || '尚未开启';
    $('pilotStatusLabel').textContent = label;
    $('pilotStatus').dataset.status = status;
    $('pilotScan').textContent = state?.scanned != null ? `已扫描 ${state.scanned} 个文件` : '';
    $('pilotMessage').textContent = lastMessage || state?.message || (project ? '授权后，栗子将在这个文件夹中查找重复工作。' : '选择一个包含历史材料和成品的工作文件夹。');
    const badge = $('pilotNavBadge');
    badge.textContent = status === 'found' ? '有发现' : status === 'repair' ? '待确认' : status === 'preview' ? '待确认' : live ? labels[status] || '观察中' : '';
    show('pilotNavBadge', live);
    $('pilotHomeNote').textContent = live ? `${project?.name || '当前文件夹'} · ${labels[status] || '观察中'}` : '从已有的文件里发现重复工作，先试做，再接手。';
    const step = status === 'active' ? 'active' : ['preview','working','repair'].includes(status) || state?.preview ? 'preview' : 'discover';
    document.querySelectorAll('[data-pilot-step]').forEach(el=>el.classList.toggle('current', el.dataset.pilotStep === step));

    show('pilotSetup', !live && pending !== 'start');
    enabled('pilotConsent', Boolean(project) && !pending);
    show('pilotStart', !live);
    enabled('pilotStart', Boolean(project) && $('pilotConsent').checked && !pending);
    $('pilotStart').textContent = pending === 'start' ? '正在开启…' : paused ? '重新开启观察' : '开启观察';
    show('pilotPause', live || pending === 'start');
    enabled('pilotPause', live || pending === 'start');
    const canModel = state ? state.model_ready : Boolean(config && profileReady(activeProfile()) && !isMockProfile(activeProfile()));
    show('pilotModelNotice', !canModel && status !== 'active');
    const candidate = live && ['found','observing','error'].includes(status) ? state.candidate : null;
    const preview = live && state.preview ? { preview:state.preview, status, previous:acceptedPreview } : null;
    setSection('pilotPreview', preview, renderPreview);
    setSection('pilotReceipts', state?.receipts?.length ? state.receipts : null, renderReceipts);
    setSection('pilotCandidate', candidate, renderCandidate);
    setSection('pilotWarnings', state?.warnings?.length ? state.warnings : null, warnings=>`<ul>${warnings.map(w=>`<li>${esc(w)}</li>`).join('')}</ul>`);
    show('pilotDismiss', Boolean(candidate));
    enabled('pilotDismiss', Boolean(candidate) && !pending);
    show('pilotTry', Boolean(candidate));
    enabled('pilotTry', Boolean(candidate?.ready && canModel && !pending));
    $('pilotTry').textContent = pending === 'try' ? '正在试做…' : '查看试做';
    const waiting = !!(preview && ['preview','repair'].includes(status));
    show('pilotAccept', waiting);
    enabled('pilotAccept', waiting && !pending);
    $('pilotAccept').textContent = status === 'repair' ? '确认新版并继续接手' : '确认接手';
    $('pilotFootNote').textContent = live ? (status === 'active' ? '此文件夹内的新批次将按已确认的规则处理。' : '可随时暂停，关闭面板后仍会观察。') : '授权范围为当前文件夹，可随时暂停。';
  }

  function adopt(result, context) {
    if (context !== generation) return;
    if (result.active && !result.token && !token) throw new Error('工作接手服务缺少授权标识');
    if (token && result.token && result.token !== token) return;
    if (result.token) token = result.token;
    const unchanged = !lastMessage && JSON.stringify(result) === JSON.stringify(state);
    lastMessage = '';
    if (unchanged) return;
    if (!result.active) {
      token = '';
      paused = true;
      $('pilotConsent').checked = false;
    }
    if (result.status === 'active' && result.preview) acceptedPreview = result.preview;
    state = result;
    const candidate = result.active && result.candidate;
    if (result.status === 'found' && candidate) {
      const key = `${projectId}:${candidate.id}:${candidate.ready ? 'ready' : 'detected'}`;
      if (!seen.has(key)) {
        seen.add(key);
        if (!opened()) showToast('栗子发现了可能重复的表格工作，打开「工作接手」查看。');
      }
    }
    render();
  }

  async function perform(action, extra = {}) {
    if (pending || !projectId || (action !== 'start' && !token)) return;
    const context = generation;
    const id = projectId;
    const auth = token;
    actionSerial++;
    pending = action;
    lastMessage = '';
    render();
    try {
      const result = await request(action, id, auth, extra);
      if (context !== generation) {
        if (action === 'start' && result.active && result.token) await endPrevious({project:id,auth:result.token}, true);
        return;
      }
      adopt(result, context);
    } catch (err) {
      if (context === generation) {
        lastMessage = err.message;
        if (err.status === 401 || err.status === 403 || err.status === 409) {
          invalidate();
          paused = true;
          lastMessage = `${err.message}。请重新开启观察。`;
        }
      }
    } finally {
      if (context === generation) {
        pending = '';
        render();
      }
    }
  }

  async function poll() {
    if (activeProjectId !== projectId) syncProject();
    if (!token || !projectId || polling || pending) return;
    const context = generation;
    const serial = actionSerial;
    polling = true;
    const controller = new AbortController();
    const timeout = setTimeout(() => controller.abort(), 12000);
    try {
      const result = await request('status', projectId, token, {}, false, controller.signal);
      if (context === generation && serial === actionSerial && !pending) adopt(result, context);
    } catch (err) {
      if (context === generation && serial === actionSerial && !pending) {
        if ([400,401,403,404,409].includes(err.status)) {
          invalidate();
          paused = true;
          lastMessage = `${err.message}。请重新开启观察。`;
        } else {
          const detail = controller.signal.aborted ? '状态查询超时，稍后重新查询' : err.message;
          lastMessage = `观察连接暂时中断：${detail}`;
        }
        render();
      }
    } finally {
      clearTimeout(timeout);
      if (context === generation) polling = false;
    }
  }

  async function pause() {
    const old = invalidate();
    const context = generation;
    paused = true;
    lastMessage = '正在结束当前授权…';
    render();
    try {
      const result = await endPrevious(old);
      if (context !== generation) return;
      if (result) adopt({...result,token:''}, context);
      else lastMessage = '已结束当前授权，请手动重新开启观察。';
    } catch (err) {
      if (context === generation) lastMessage = `已停止发送观察请求，暂停回执未返回。${err.message}`;
    } finally {
      if (context === generation) render();
    }
  }

  function open() {
    if (!opened()) opener = document.activeElement;
    $('pilotPanel').classList.remove('hidden');
    syncProject();
    $('pilotClose').focus({preventScroll:true});
    poll();
  }

  function close(restore = true) {
    $('pilotPanel').classList.add('hidden');
    if (restore) opener?.focus?.({preventScroll:true});
  }

  async function chooseFolder() {
    returnAfterProject = true;
    close(false);
    await pickLocalProjectFolder();
    if (!$('addProjectForm').classList.contains('hidden')) {
      if (!$('btnExpandSidebar').classList.contains('hidden')) $('btnExpandSidebar').click();
      $('inputProjectPath').focus();
    } else {
      returnAfterProject = false;
      open();
    }
  }

  async function chooseProject() {
    const p = projects.find(p => p.id === $('pilotProjectSelect').value);
    if (p && p.id !== activeProjectId) await selectProject(p);
    syncProject();
  }

  async function tryWork() {
    const candidate = state?.candidate;
    if (!candidate?.ready || !state?.model_ready) return;
    const context = generation;
    const model = state.model;
    const modelBinding = state.model_binding;
    if (!modelBinding) {
      showToast('模型连接尚未确认，请刷新观察状态后再试。');
      await poll();
      return;
    }
    const allowed = await LiziConfirm({title:'允许试做', message:`栗子将把候选工作中的表格样本发送给模型管理所选接口（${model || '当前已选模型'}），试做并展示结果。后续发现格式变化时，允许使用相同接口试做修复，修复版本需重新确认。确认继续？`, confirmText:'允许并试做',cancelText:'暂不'});
    if (!allowed || context !== generation || candidate.id !== state?.candidate?.id) return;
    if (model !== state.model || modelBinding !== state.model_binding) {
      showToast('模型连接已变化，请重新确认试做。');
      await poll();
      return;
    }
    await perform('try', {id:candidate.id,confirm:true,model_binding:modelBinding});
  }

  async function acceptWork() {
    const preview = state?.preview;
    const context = generation;
    if (!preview || !['preview','repair'].includes(state.status)) return;
    const repaired = state.status === 'repair';
    const ok = await LiziConfirm({title:repaired?'确认新版':'确认接手',message:'确认预览中的业务结果符合你的要求后，栗子将处理当前文件夹中的新批次，保存新成品。格式变化时待你重新确认；可随时暂停。',confirmText:repaired?'确认新版':'确认接手',cancelText:'继续核对'});
    if (ok && context === generation && preview.id === state?.preview?.id) await perform('accept',{id:preview.id,confirm:true});
  }

  function finishFolderPick() {
    if (!returnAfterProject || !activeProjectId) return;
    returnAfterProject = false;
    open();
  }

  function returnFromSettings() {
    if (!returnToPilot) return;
    returnToPilot = false;
    open();
  }

  function bind() {
    for (const id of ['btnOpenPilot','btnPilotHome','btnPilotHeader']) $(id).addEventListener('click', open);
    $('pilotClose').addEventListener('click',()=>close());
    $('pilotPanel').addEventListener('click', event=>{ if(event.target === $('pilotPanel')) close(); });
    $('pilotPickFolder').addEventListener('click', chooseFolder);
    $('pilotProjectSelect').addEventListener('change', chooseProject);
    $('btnCancelAddProject').addEventListener('click',()=>{ if(returnAfterProject){returnAfterProject=false;open();} });
    $('pilotConsent').addEventListener('change', render);
    $('pilotStart').addEventListener('click',()=>{ if($('pilotConsent').checked) perform('start',{consent:true}); });
    $('pilotPause').addEventListener('click',pause);
    $('pilotTry').addEventListener('click',tryWork);
    $('pilotAccept').addEventListener('click',acceptWork);
    $('pilotDismiss').addEventListener('click',()=>perform('dismiss',{id:state?.candidate?.id}));
    $('pilotModelSettings').addEventListener('click',()=>{returnToPilot=true;close(false);openSettingsModal('connections');});
    document.addEventListener('keydown',event=>{
      if(event.key === 'Escape' && opened() && !document.querySelector('dialog[open]')) close();
    });
    window.addEventListener('pagehide',()=>{
      const old = invalidate();
      paused = true;
      endPrevious(old,true).catch(()=>{});
      render();
    });
    window.setInterval(poll, 5000);
    syncProject();
  }

  return { bind, syncProject, returnFromSettings, finishFolderPick };
})();
