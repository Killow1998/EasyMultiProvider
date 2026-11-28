const escapeHtml = value => String(value ?? '').replace(/[&<>"']/g, character => ({
  '&':'&amp;', '<':'&lt;', '>':'&gt;', '"':'&quot;', "'":'&#39;'
})[character]);

export function mount(root, context) {
  const stylesheet = Object.assign(document.createElement('link'), {rel:'stylesheet', href:'/assets/style.css'});
  const body = document.createElement('div');
  root.append(stylesheet, body);
  const emit = (type, detail) => root.dispatchEvent(new CustomEvent('emp-panel-' + type, {detail}));
  const element = id => body.querySelector('#' + id);
  const {signal, request} = context;
  const catalogs = new Map();
  let settings, copy, language, selected, selectedDraft, activeRead, selections = new Map();
  const tr = (key, values = {}) => (copy[key]?.[language === 'en' ? 1 : 0] ?? key)
    .replace(/\{([^{}]+)\}/g, (entry, name) => values[name] ?? entry);
  const help = key => `<details><summary aria-label="${escapeHtml(tr(key))}">?</summary><p>${escapeHtml(tr(key))}</p></details>`;
  const provider = () => settings.providers.find(provider => provider.id === selected);
  const preference = () => {
    const service = provider();
    if (!service) return;
    const protocol = ({'api.openai.com':'openai', 'api.typesafe.ai':'systemone'})[new URL(service.base_url).hostname] ?? 'openrouter';
    return {protocol, model:'', ...service.decision_api, ...selections.get(selected)};
  };
  const edit = patch => selections.set(selected, {...selections.get(selected), ...patch});

  function view(disabled) {
    emit('view', {title:tr('core.decision_models'), submitLabel:tr('save_display'), disabled});
  }

  async function fill(refresh = false) {
    activeRead?.abort();
    const service = provider(), model = element('decision_model'), custom = element('decision_custom_model');
    const protocol = element('decision_api'), status = element('decision_catalog_status');
    const endpoint = path => location.origin + '/v1/' + path;
    element('decision_api_row').hidden = element('decision_model_row').hidden = !service;
    element('decision_custom_row').hidden = true;
    status.textContent = '';
    model.disabled = true;
    if (!service) {
      element('decision_endpoint').innerHTML = settings.providers.length
        ? [tr('core.decision_explicit_service_hint'), tr('core.decision_endpoint_decisions', {url:endpoint('decisions')}), tr('core.decision_endpoint_systemone', {url:endpoint('systemone')})].map(escapeHtml).join('<br>') : '';
      view(false);
      return;
    }
    const choice = preference();
    protocol.value = choice.protocol;
    custom.value = choice.model;
    element('decision_endpoint').textContent = tr('core.decision_endpoint', {url:endpoint(choice.protocol === 'systemone' ? 'systemone' : 'decisions')});
    model.innerHTML = `<option value="">${tr('core.decision_model_placeholder')}</option>`;
    const controller = activeRead = new AbortController();
    const current = () => !controller.signal.aborted && !signal.aborted;
    const key = JSON.stringify([service.id, choice.protocol]);
    const refreshButton = element('decision_refresh');
    refreshButton.disabled = true;
    status.textContent = tr('core.decision_loading');
    view(true);
    let models = catalogs.get(key);
    try {
      if (refresh || !models) {
        ({models} = await request('management.read', {
          operation:'decision.models', data:{provider:service.id, protocol:choice.protocol}, signal:controller.signal
        }));
        if (!current()) return;
        catalogs.set(key, models);
      }
      status.textContent = models.length ? '' : tr('core.decision_empty');
    } catch (error) {
      if (!current()) return;
      models ||= [];
      status.textContent = tr('core.decision_load_failed', {error:error.message.replace(/[。.]\s*$/u, '')});
    }
    model.innerHTML += models.map(model => `<option value="${escapeHtml(model.id)}">${escapeHtml(model.name)}</option>`).join('') + `<option value="@custom">${tr('core.decision_custom')}</option>`;
    const isCustom = choice.model && !models.some(model => model.id === choice.model);
    model.value = isCustom ? '@custom' : choice.model;
    element('decision_custom_row').hidden = !isCustom;
    model.disabled = refreshButton.disabled = false;
    view(false);
  }

  function render() {
    const providers = settings.providers;
    const options = providers.map(provider => `<option value="${escapeHtml(provider.id)}">${escapeHtml(provider.name || provider.id)}</option>`).join('');
    const missing = selected && !provider();
    const addButton = (label = '') => `<button type="button" class="${label ? '' : 'secondary'}" data-icon="plus" data-decision-add-service aria-label="${escapeHtml(tr('add_provider'))}">${label}</button>`;
    body.innerHTML = `<div class="routing-settings" id="decision_settings">
      <div class="setting-row routing-mode"><div class="setting-title collaboration-title"><label for="decision_provider">${tr('core.decision_service')}</label>${help('core.decision_hint')}</div><div class="input-action"><select id="decision_provider"><option value="">${tr('core.decision_no_default')}</option>${missing ? `<option value="${escapeHtml(selected)}" disabled>${escapeHtml(selected)} · ${tr('core.unavailable')}</option>` : ''}${options}</select>${providers.length ? addButton() : ''}</div></div>
      <div class="setting-row routing-mode" id="decision_api_row"><div class="setting-title collaboration-title"><label for="decision_api">${tr('core.decision_api')}</label>${help('core.decision_api_help')}</div><select id="decision_api">${['openai','openrouter','systemone'].map(protocol => `<option value="${protocol}">${tr('core.decision_api_' + protocol)}</option>`).join('')}</select></div>
      <div class="setting-row routing-mode" id="decision_model_row"><label class="setting-title" for="decision_model">${tr('core.decision_model')}</label><div class="input-action"><select id="decision_model"></select><button type="button" class="secondary" data-icon="refresh" id="decision_refresh" aria-label="${escapeHtml(tr('core.decision_refresh'))}"></button></div></div>
      <p class="muted" id="decision_catalog_status" role="status"></p>
      <div class="setting-row routing-mode" id="decision_custom_row" hidden><label class="setting-title" for="decision_custom_model">${tr('core.decision_custom_model')}</label><input id="decision_custom_model" autocomplete="off" placeholder="${escapeHtml(tr('core.decision_custom_placeholder'))}"></div>
      <p class="muted" id="decision_endpoint"></p>
      ${providers.length ? '' : `<div class="setting-row"><p class="muted">${tr('core.decision_add_service_hint')}</p>${addButton(tr('add_provider'))}</div>`}
      <div class="setting-row"><div class="setting-title collaboration-title"><span>${tr('core.gateway_connection')}</span>${help('core.decision_gateway_help')}</div><button type="button" class="secondary" data-icon="chevron-right" data-decision-gateway aria-label="${escapeHtml(tr('core.gateway_connection'))}"></button></div>
    </div>`;
    const selector = element('decision_provider');
    selector.value = selected;
    selector.onchange = () => {
      selectedDraft = selector.value;
      emit('status', '');
      emit('settings-select', selectedDraft);
    };
    element('decision_api').onchange = () => {
      edit({protocol:element('decision_api').value, model:''});
      emit('status', '');
      void fill();
    };
    element('decision_model').onchange = () => {
      const model = element('decision_model').value;
      element('decision_custom_row').hidden = model !== '@custom';
      edit({model:model === '@custom' ? element('decision_custom_model').value.trim() : model});
    };
    element('decision_custom_model').oninput = () => edit({model:element('decision_custom_model').value.trim()});
    element('decision_refresh').onclick = () => void fill(true);
    const navigate = async destination => {
      const owner = element('decision_settings');
      const id = selected;
      try {
        await request('navigation.open', {destination, data:{draft:{selected:selectedDraft, selections}, presets:['openai','openrouter']}});
      } catch (error) {
        if (owner.isConnected && id === selected && !signal.aborted) emit('status', error.message);
      }
    };
    body.querySelector('[data-decision-gateway]').onclick = () => navigate('decision.connection');
    body.querySelector('[data-decision-add-service]').onclick = () => navigate('services.add');
    void fill();
  }

  root.addEventListener('emp-panel-settings-saved', ({detail:{id,value}}) => {
    settings.decision_provider = id;
    if (id) settings.providers = settings.providers.map(service => service.id === id ? {...service, decision_api:value} : service);
  }, {signal});
  root.addEventListener('emp-panel-submit', event => {
    const owner = element('decision_settings'), id = selected;
    const value = id ? preference() : null;
    event.detail.waitUntil((async () => {
      if (id && !provider()) throw new Error(tr('core.decision_service_required'));
      if (id && !value?.model) throw new Error(tr('core.decision_model_required'));
      const controls = [...owner.querySelectorAll('select,input,button')].map(control => [control,control.disabled]);
      controls.forEach(([control]) => { control.disabled = true; });
      try {
        await request('settings.write', {id, value});
        if (owner.isConnected) emit('done', tr('core.decision_saved'));
      } catch (error) {
        if (owner.isConnected && id === selected && !signal.aborted) throw error;
      } finally {
        controls.forEach(([control, disabled]) => { control.disabled = disabled; });
      }
    })());
  }, {signal});

  const summaries = ({providers}) => JSON.stringify(providers.map(({id,name,base_url}) => [id,name,base_url]));
  emit('settings-refresh');
  return {
    update(props) {
      const first = !settings, previous = selected, choice = first ? undefined : preference();
      const rerender = first || language !== props.language || summaries(settings) !== summaries(props.settings);
      ({settings, copy, language} = props);
      if (first) {
        selections = props.draft?.selections ?? selections;
        selectedDraft = settings.providers.some(provider => provider.id === props.serviceId)
          ? props.serviceId : props.draft?.selected;
        if (selectedDraft !== undefined) {
          emit('settings-select', selectedDraft);
          return;
        }
      }
      selected = selectedDraft ?? settings.decision_provider ?? '';
      if (rerender || !element('decision_settings')) render();
      else {
        const next = preference();
        if (previous !== selected || choice?.protocol !== next?.protocol || choice?.model !== next?.model) {
          element('decision_provider').value = selected;
          void fill();
        }
      }
    },
    dispose() { activeRead?.abort(); }
  };
}
