const escapeHtml = value => String(value ?? '').replace(/[&<>"']/g, character => ({
  '&':'&amp;', '<':'&lt;', '>':'&gt;', '"':'&quot;', "'":'&#39;'
})[character]);

export function mount(root, context) {
  const stylesheet = Object.assign(document.createElement('link'), {rel:'stylesheet', href:'/assets/style.css'});
  const body = document.createElement('div');
  root.append(stylesheet, body);
  const {signal, request} = context;
  const emit = (type, detail) => root.dispatchEvent(new CustomEvent('emp-panel-' + type, {detail}));
  const element = id => body.querySelector('#' + id);
  let settings, copy, language, editing, removing;
  const tr = (key, values = {}) => (copy[key]?.[language === 'en' ? 1 : 0] ?? key)
    .replace(/\{([^{}]+)\}/g, (entry, name) => values[name] ?? entry);
  const help = key => `<details><summary aria-label="${escapeHtml(tr(key))}">?</summary><p>${escapeHtml(tr(key))}</p></details>`;
  const groupById = id => settings.model_groups.find(group => group.id === id);

  function modelFamilies() {
    const families = new Map();
    for (const model of settings.catalog_models) {
      if (model.source_type === 'aggregate') continue;
      const family = model.family_id || model.id.split('/').at(-1);
      if (!families.has(family)) families.set(family, []);
      families.get(family).push(model);
    }
    return families;
  }

  function list() {
    editing = undefined;
    const canAdd = [...modelFamilies().values()].some(models => models.length > 1);
    body.innerHTML = `${canAdd ? '' : `<p class="muted">${tr('aggregate.empty')}</p>`}<div class="section-tools"><span class="spacer"></span><button type="button" data-icon="plus" data-aggregate-add ${canAdd ? '' : 'disabled'}>${tr('aggregate.add')}</button></div><div class="settings-list">${settings.model_groups.map(group => {
      const name = settings.catalog_models.find(model => model.id === group.id)?.display_name || group.name || tr('aggregate.unavailable');
      return `<div class="setting-row"><div class="aggregate-info"><strong>${escapeHtml(name)}</strong><p class="setting-help">${tr('aggregate.' + group.policy)} · ${tr('aggregate.source_count',{count:group.sources.length})}</p></div><div class="aggregate-actions"><button type="button" class="secondary danger" data-icon="trash" data-aggregate-remove="${escapeHtml(group.id)}" aria-label="${escapeHtml(tr('services.remove'))} ${escapeHtml(name)}"></button><button type="button" class="secondary" data-icon="chevron-right" data-aggregate-edit="${escapeHtml(group.id)}" aria-label="${escapeHtml(tr('aggregate.edit'))}"></button></div></div>`;
    }).join('') || `<p class="muted">${tr('aggregate.no_groups')}</p>`}</div>`;
    emit('view', {title:tr('aggregate.title')});
    body.querySelector('[data-aggregate-add]').onclick = () => edit();
    for (const button of body.querySelectorAll('[data-aggregate-edit]')) {
      button.onclick = () => edit(groupById(button.dataset.aggregateEdit));
    }
    for (const button of body.querySelectorAll('[data-aggregate-remove]')) button.onclick = async () => {
      const owner = removing = button;
      const controls = [...body.querySelectorAll('button')].filter(control => !control.disabled);
      controls.forEach(control => { control.disabled = true; });
      emit('status', '');
      try {
        await request('settings.write', {id:button.dataset.aggregateRemove, value:null});
        if (owner.isConnected) {
          list();
          await request('notification.show', {message:tr('aggregate.saved')});
        }
      } catch (error) {
        if (owner.isConnected && !signal.aborted) emit('status', error.message);
      } finally {
        removing = undefined;
        controls.forEach(control => { control.disabled = false; });
      }
    };
  }

  function edit(group) {
    const id = group?.id || 'auto/' + crypto.randomUUID();
    const families = modelFamilies();
    const selectedFamily = [...families].find(([,models]) => models.some(model => group?.sources.includes(model.id)))?.[0]
      || [...families.keys()].find(key => families.get(key).length > 1) || '';
    body.innerHTML = `<div class="routing-settings aggregate-fields">
      <div class="setting-row routing-mode"><div class="collaboration-title"><label class="setting-title" for="aggregate_family">${tr('aggregate.model')}</label>${help('aggregate.models_help')}</div><select id="aggregate_family">${[...families].filter(([,models]) => models.length > 1).map(([family,models]) => {
        const name = settings.catalog_families.find(entry => entry.id === family)?.display_name || models[0].display_name;
        return `<option value="${escapeHtml(family)}" data-name="${escapeHtml(name)}" ${family === selectedFamily ? 'selected' : ''}>${escapeHtml(name)} · ${tr('aggregate.source_count',{count:models.length})}</option>`;
      }).join('')}</select></div>
      <div class="setting-row routing-mode"><label class="setting-title" for="aggregate_prefix">${tr('aggregate.prefix')}</label><div class="input-action aggregate-prefix-field"><input id="aggregate_prefix" maxlength="64" value="${escapeHtml(group?.name_prefix ?? 'auto')}"><output id="aggregate_name" for="aggregate_family"></output></div></div>
    </div>
    <fieldset class="login-choice-group aggregate-policy" id="aggregate_policy"><legend><span class="collaboration-title">${tr('aggregate.policy')} ${help('aggregate.help')}</span></legend><div class="choice-grid settings-choices">${['priority','balanced','round_robin'].map(value => `<label class="choice native-key-choice"><input type="radio" name="aggregate-policy" value="${value}" ${(group?.policy || 'priority') === value ? 'checked' : ''}><span><strong>${tr('aggregate.' + value)}</strong></span></label>`).join('')}</div></fieldset>
    <div class="section-tools"><strong>${tr('aggregate.sources_title')}</strong></div><div class="aggregate-sources" id="aggregate_sources"></div>`;
    editing = {id, owner:element('aggregate_sources')};
    emit('status', '');
    emit('view', {title:tr(group ? 'aggregate.edit' : 'aggregate.add'), submitLabel:tr('save_display'), back:true});

    function previewName() {
      element('aggregate_name').textContent = (element('aggregate_prefix').value ? '· ' : '') + (element('aggregate_family').selectedOptions[0]?.dataset.name || '');
    }
    function sources() {
      const family = element('aggregate_family').value, available = families.get(family) || [];
      const chosen = group && family === selectedFamily ? group.sources : available.map(model => model.id);
      const ordered = [...chosen.map(id => available.find(model => model.id === id) || {id,unavailable:true}), ...available.filter(model => !chosen.includes(model.id))];
      previewName();
      editing.owner.innerHTML = ordered.map(model => {
        const label = model.source_type === 'native' ? tr('common.native')
          : settings.sources.find(source => source.id === model.source_id)?.name || model.display_name || model.id;
        return `<div class="setting-row aggregate-source" data-aggregate-source="${escapeHtml(model.id)}"><label><input type="checkbox" ${chosen.includes(model.id) ? 'checked' : ''}> <span>${escapeHtml(label)}${model.unavailable ? `<small class="muted"> · ${tr('aggregate.unavailable')}</small>` : ''}</span></label><div class="aggregate-actions"><button type="button" class="secondary" data-icon="chevron-right" data-source-up aria-label="${escapeHtml(tr('aggregate.up'))}"></button><button type="button" class="secondary" data-icon="chevron-right" data-source-down aria-label="${escapeHtml(tr('aggregate.down'))}"></button></div></div>`;
      }).join('');
      for (const button of editing.owner.querySelectorAll('[data-source-up],[data-source-down]')) button.onclick = () => {
        const row = button.closest('[data-aggregate-source]');
        if (button.hasAttribute('data-source-up')) row.previousElementSibling?.before(row);
        else row.nextElementSibling?.after(row);
      };
    }
    element('aggregate_family').onchange = sources;
    element('aggregate_prefix').oninput = previewName;
    sources();
  }

  root.addEventListener('emp-panel-back', event => {
    if (!editing) return;
    event.preventDefault();
    emit('status', '');
    list();
  }, {signal});
  root.addEventListener('emp-panel-settings-saved', ({detail:{id,value}}) => {
    const groups = settings.model_groups;
    const index = groups.findIndex(group => group.id === id);
    if (value && index < 0) groups.push(value);
    else if (value) groups[index] = value;
    else if (index >= 0) groups.splice(index, 1);
  }, {signal});
  root.addEventListener('emp-panel-submit', event => {
    const {id, owner} = editing;
    const sources = [...owner.querySelectorAll('[data-aggregate-source]')].filter(row => row.querySelector('input').checked).map(row => row.dataset.aggregateSource);
    const value = {name_prefix:element('aggregate_prefix').value, policy:element('aggregate_policy').querySelector('input:checked').value, sources};
    const controls = [...body.querySelectorAll('input,select,button')].filter(control => !control.disabled);
    controls.forEach(control => { control.disabled = true; });
    event.detail.waitUntil(request('settings.write', {id, value}).then(() => {
      if (!owner.isConnected) return;
      list();
      return request('notification.show', {message:tr('aggregate.saved')});
    }, error => {
      if (owner.isConnected && !signal.aborted) throw error;
    }).finally(() => controls.forEach(control => { control.disabled = false; })));
  }, {signal});

  emit('settings-refresh');
  return {
    update(props) {
      const changed = language !== props.language || JSON.stringify(settings) !== JSON.stringify(props.settings);
      ({settings, copy, language} = props);
      if (changed && !editing && !removing) list();
    },
    dispose() {}
  };
}
