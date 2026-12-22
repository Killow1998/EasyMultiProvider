const copy = {
  'aero.model':['模型','Model'],
  'aero.unavailable':['模型暂不可用','Model unavailable'],
  'aero.aggregate':['聚合路由','Aggregate routing'],
  'aero.title':['上令下效','Lead & Execute'],
  'aero.add':['添加配对','Add pairing'],
  'aero.edit':['编辑配对','Edit pairing'],
  'aero.name':['配对名称','Pairing name'],
  'aero.planner':['统筹模型 · Orchestrator','Orchestrator'],
  'aero.executor':['执行模型 · Executor','Executor'],
  'aero.effort':['推理强度','Reasoning effort'],
  'aero.default_effort':['模型默认','Model default'],
  'aero.empty':['添加一组模型，开始规划、执行与复核。','Add a model pair for planning, execution and review.'],
  'aero.settings_changed':['配对设置或模型目录已有变化，请重新打开配对后再试。','Pairings or the model catalog changed. Reopen the pairing and try again.'],
  'aero.saved':['模型配对已保存','Model pairing saved'],
  'aero.invalid_name':['配对名称不能为空，且不能包含斜杠。','Enter a pairing name without slashes.'],
  'aero.duplicate_name':['该配对名称已被使用，请换一个名称。','This pairing name is already in use. Choose another name.'],
  'aero.choose_models':['请选择当前可用的统筹模型和执行模型。','Choose an available orchestrator and executor.'],
  'aero.invalid_effort':['请选择该模型支持的推理强度。','Choose a reasoning effort supported by this model.'],
  'aero.help':['统筹模型负责规划、只读检查和复核；执行模型使用 Codex 工具落实计划。\n可以选择 Native、其他订阅、外部服务和聚合路由，各角色保留独立的推理强度。\n保存后，在 Codex 模型选择器中选择 aero/配对名称。\n\n对话通过 HTTP 实时返回文字；支持直接工具、Code Mode 和延迟工具发现。\n压缩后保留当前计划与执行阶段；图片和音频沿用 EMP 的路由与额度。','The orchestrator plans, reads and reviews; the executor implements the plan using Codex tools.\nChoose Native, imported accounts, external services or aggregate routes, with independent role efforts.\nAfter saving, select aero/pairing name in Codex.\n\nText streams live over HTTP, with direct tools, Code Mode and deferred tool discovery.\nCompaction preserves the current plan and role; image and audio use EMP routing and quota.'],
};

const roles = ['planner', 'executor'];
const escapeHtml = value => String(value ?? '').replace(/[&<>"']/g, character => ({
  '&':'&amp;', '<':'&lt;', '>':'&gt;', '"':'&quot;', "'":'&#39;'
})[character]);
const styles = `
  .aero-panel-tools { display:flex; justify-content:flex-end; }
  .aero-editor, .aero-role { display:grid; gap:18px; }
  .aero-roles { display:grid; grid-template-columns:repeat(2,minmax(0,1fr)); gap:18px; }
  .aero-role { min-width:0; margin:0; border:1px solid var(--border); border-radius:8px; padding:18px; }
  .aero-role legend { padding:0 7px; font-weight:600; }
  .aero-editor .field { display:grid; gap:8px; }
  .aero-editor select, .aero-editor input { width:100%; min-width:0; }
  .aero-actions { display:flex; flex:none; gap:6px; }
  .aero-pair-summary { margin-bottom:0; white-space:normal; }
  .aero-model-preview, .aero-pair-info, .aero-pair-name { overflow-wrap:anywhere; }
  @media (max-width:620px) { .aero-roles { grid-template-columns:1fr; } }
  @media (max-width:500px) {
    .aero-pair-row { flex-direction:column; align-items:stretch; gap:8px; }
    .aero-actions { justify-content:flex-end; }
  }
`;

export function mount(root, context) {
  const stylesheet = Object.assign(document.createElement('link'), {rel:'stylesheet', href:'/assets/style.css'});
  const style = Object.assign(document.createElement('style'), {textContent:styles});
  const body = document.createElement('div');
  root.append(stylesheet, style, body);

  const signal = context.signal;
  const emit = (type, detail) => root.dispatchEvent(new CustomEvent(type, {detail}));
  const element = id => body.querySelector('#' + id);
  let language, sharedCopy, settings, revision, modelId, readFailed = false, editor, removing;
  const tr = key => (copy[key] ?? sharedCopy[key])?.[language === 'en' ? 1 : 0] ?? key;
  const model = id => settings.catalog_models.find(candidate => candidate.id === id);
  const label = candidate => {
    if (!candidate) return tr('aero.unavailable');
    const {display_name:name, source_type:type, source_id:sourceId} = candidate;
    const source = type === 'native' ? 'Native' : type === 'aggregate' ? tr('aero.aggregate')
      : settings.sources.find(source => source.id === sourceId)?.name;
    return source && !name.startsWith(source + ' · ') ? `${source} · ${name}` : name;
  };

  function openEditor(profile) {
    const models = settings.catalog_models;
    editor = {
      id:profile?.id ?? 'aero/' + crypto.randomUUID(),
      existing:Boolean(profile),
      name:profile?.name ?? '',
      customName:Boolean(profile?.name),
      planner:{model:models[0]?.id, ...profile?.planner},
      executor:{model:models.at(-1)?.id, ...profile?.executor}
    };
    if (!editor.customName) editor.name = roles.map(role => model(editor[role].model)?.display_name || '').join(' → ');
    render();
  }

  function render() {
    const {aero_profiles:profiles, catalog_models:models} = settings;
    if (editor) {
      body.innerHTML = `<div class="aero-editor"><label class="field">${tr('aero.name')}
        <input id="aero_name" maxlength="64" value="${escapeHtml(editor.name)}" required></label>
        <div class="aero-roles">${roles.map(role => {
          const selected = editor[role].model;
          return `<fieldset class="aero-role"><legend>${tr('aero.' + role)}</legend>
            <label class="field">${tr('aero.model')}<select id="aero_${role}">
              ${models.map(candidate => `<option value="${escapeHtml(candidate.id)}"${selected === candidate.id ? ' selected' : ''}>${escapeHtml(label(candidate))}</option>`).join('')}
              ${selected && !model(selected) ? `<option value="${escapeHtml(selected)}" selected disabled>${tr('aero.unavailable')}</option>` : ''}
            </select></label>
            <label class="field">${tr('aero.effort')}<select id="aero_${role}_effort"></select></label></fieldset>`;
        }).join('')}</div><output class="muted aero-model-preview" id="aero_preview"></output></div>`;
      const name = element('aero_name');
      const preview = () => { element('aero_preview').textContent = 'aero/' + editor.name.trim(); };
      name.oninput = () => { editor.name = name.value; editor.customName = true; preview(); };
      for (const role of roles) {
        const choice = editor[role];
        const selector = element('aero_' + role), effort = element('aero_' + role + '_effort');
        const updateEffort = (routeChanged = false) => {
          const levels = model(choice.model)?.reasoning_levels ?? [];
          if (!editor.existing && !choice.effortEdited) {
            choice.effort = levels.includes('high') ? 'high' : '';
          } else if (routeChanged && !levels.includes(choice.effort)) {
            choice.effort = '';
          }
          const options = choice.effort && !levels.includes(choice.effort) ? [...levels, choice.effort] : levels;
          effort.innerHTML = `<option value="">${tr('aero.default_effort')}</option>` + options.map(value =>
            `<option value="${escapeHtml(value)}" ${value === choice.effort ? 'selected' : ''}>${escapeHtml(value)}</option>`).join('');
          effort.disabled = !levels.length;
        };
        selector.onchange = () => {
          choice.model = selector.value;
          updateEffort(true);
          if (!editor.customName) {
            name.value = editor.name = roles.map(key => model(editor[key].model)?.display_name || '').join(' → ');
            preview();
          }
        };
        effort.onchange = () => { choice.effort = effort.value; choice.effortEdited = true; };
        updateEffort();
      }
      preview();
      emit('emp-panel-view', {title:tr(editor.existing ? 'aero.edit' : 'aero.add'), submitLabel:tr('save_display'), back:true});
    } else if (removing) {
      body.innerHTML = `<p class="aero-pair-name">${escapeHtml(removing.name)}</p>`;
      emit('emp-panel-view', {title:tr('services.remove'), submitLabel:tr('services.remove'), back:true});
    } else {
      body.innerHTML = `<div class="section-tools aero-panel-tools"><button type="button" data-aero-add ${models.length ? '' : 'disabled'}>${tr('aero.add')}</button></div>
        <div class="settings-list">${profiles.map(profile => `<div class="setting-row aero-pair-row">
          <div class="aero-pair-info"><strong>${escapeHtml(profile.name)}</strong><p class="setting-help aero-pair-summary">
            <span>${escapeHtml(label(model(profile.planner.model)))}</span><span aria-hidden="true">→</span><span>${escapeHtml(label(model(profile.executor.model)))}</span></p></div>
          <div class="aero-actions"><button type="button" class="secondary danger" data-aero-remove="${escapeHtml(profile.id)}" aria-label="${escapeHtml(tr('services.remove') + ' ' + profile.name)}">${tr('services.remove')}</button>
            <button type="button" class="secondary" data-aero-edit="${escapeHtml(profile.id)}" aria-label="${escapeHtml(tr('aero.edit') + ' ' + profile.name)}">${tr('aero.edit')}</button></div></div>`).join('') || `<p class="muted">${tr('aero.empty')}</p>`}</div>`;
      body.querySelector('[data-aero-add]').onclick = () => openEditor();
      for (const button of body.querySelectorAll('[data-aero-edit]')) {
        button.onclick = () => openEditor(profiles.find(profile => profile.id === button.dataset.aeroEdit));
      }
      for (const button of body.querySelectorAll('[data-aero-remove]')) {
        button.onclick = () => { removing = profiles.find(profile => profile.id === button.dataset.aeroRemove); render(); };
      }
      emit('emp-panel-view', {title:tr('aero.title'), help:tr('aero.help')});
    }
  }

  root.addEventListener('emp-panel-back', event => {
    if (!editor && !removing) return;
    event.preventDefault();
    editor = removing = undefined;
    emit('emp-panel-status', '');
    render();
  }, {signal});
  root.addEventListener('emp-panel-submit', event => {
    const current = editor ?? removing;
    const value = editor ? {name:editor.name.trim(), ...Object.fromEntries(roles.map(role => {
      const {model, effort} = editor[role];
      return [role, effort ? {model, effort} : {model}];
    }))} : null;
    event.detail.waitUntil(context.request('settings.write', {id:current.id, value}).then(() => {
      if (value ? current !== editor : current.id !== (editor ?? removing)?.id) return;
      editor = removing = undefined;
      render();
      return context.request('notification.show', {message:tr('aero.saved')});
    }, error => {
      if (current !== (editor ?? removing)) return;
      const message = tr(error.message);
      throw message === error.message ? error : new Error(message, {cause:error});
    }));
  }, {signal});

  function applySettings(next, languageChanged = false) {
    const first = !settings;
    const changed = JSON.stringify(settings) !== JSON.stringify(next);
    settings = next;
    if (editor?.existing && !settings.aero_profiles.some(profile => profile.id === editor.id)) {
      editor = undefined;
      emit('emp-panel-status', '');
    }
    if (first) {
      emit('emp-panel-status', '');
      const profile = settings.aero_profiles.find(profile => profile.id === modelId);
      if (profile) { openEditor(profile); return; }
    }
    if (changed || languageChanged) render();
  }

  return {
    update(props) {
      const languageChanged = language !== props.language;
      language = props.language;
      sharedCopy = props.copy;
      if (revision === undefined) {
        revision = props.configurationRevision;
        modelId = props.modelId;
        void context.request('settings.read').then(next => {
          if (!settings) applySettings(next);
        }).catch(error => {
          if (!settings && !signal.aborted) {
            readFailed = true;
            emit('emp-panel-status', tr(error.message));
          }
        });
      } else if (revision !== props.configurationRevision || readFailed && !settings) {
        revision = props.configurationRevision;
        applySettings(props.settings, languageChanged);
      } else if (settings && languageChanged) render();
    },
    dispose() {}
  };
}
