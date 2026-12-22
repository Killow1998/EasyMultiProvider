const escapeHtml = value => String(value ?? '').replace(/[&<>"']/g, character => ({
  '&':'&amp;', '<':'&lt;', '>':'&gt;', '"':'&quot;', "'":'&#39;'
})[character]);

const styles = `
  .gateway-device-row > strong { min-width:0; overflow-wrap:anywhere; }
  .gateway-usage-table table { display:table; min-width:0; overflow:visible; white-space:normal; }
  .gateway-usage-table :is(th,td) { overflow-wrap:anywhere; }
  .gateway-usage-table .gateway-device-toggle { height:auto; min-height:32px; white-space:normal; text-align:start; }
  @media (max-width:540px) {
    #gateway_usage_days { flex-wrap:wrap; gap:4px; border:0; overflow:visible; }
    #gateway_usage_days button { border:1px solid var(--border-strong); border-radius:6px; }
  }
`;

function formatUsage(value, usd = false) {
  if (value === null) return '—';
  const amount = Math.abs(value);
  const [unit, suffix] = amount >= 1e9 ? [1e9,'b'] : amount >= 1e6 ? [1e6,'m'] : amount >= 1e3 ? [1e3,'k'] : [1,''];
  const prefix = usd ? 'US$' : '';
  const format = (value, maximumFractionDigits) => value.toLocaleString('en-US', {maximumFractionDigits});
  return `<span title="${prefix}${format(value, 9)}">${prefix}${format(value / unit, usd && amount < 1 ? 9 : 2)}${suffix}</span>`;
}

export function mount(root, context) {
  const stylesheet = Object.assign(document.createElement('link'), {rel:'stylesheet', href:'/assets/style.css'});
  const style = Object.assign(document.createElement('style'), {textContent:styles});
  const body = document.createElement('div');
  root.append(stylesheet, style, body);
  const emit = (type, detail) => root.dispatchEvent(new CustomEvent('emp-panel-' + type, {detail}));
  const select = selector => body.querySelector(selector);
  const {signal, request} = context;
  let language, copy, view, activeRead;
  const tr = (key, values = {}) => (copy[key]?.[language === 'en' ? 1 : 0] ?? key)
    .replace(/\{([^{}]+)\}/g, (entry, name) => values[name] ?? entry);
  const read = (operation, data, signal) => request('management.read', {operation:'gateway.' + operation, data, signal});
  const write = (operation, data) => request('management.write', {operation:'gateway.' + operation, data});

  function show(title, html, {back, submit, submitLabel, tone, help} = {}) {
    activeRead?.abort();
    emit('status', '');
    body.innerHTML = html;
    view = {back, submit};
    emit('view', {title, back:Boolean(back), submitLabel, tone, help});
  }

  async function load(operation, data, render) {
    activeRead?.abort();
    const controller = activeRead = new AbortController();
    const current = () => activeRead === controller && !controller.signal.aborted && !signal.aborted;
    emit('status', tr('core.working'));
    try {
      const value = await read(operation, data, controller.signal);
      if (current()) render(value);
    } catch (error) {
      if (current()) emit('status', error.message);
    }
  }

  async function copyKey(key) {
    const owner = view;
    let message = tr('core.gateway_key_copied'), error = false;
    try { await navigator.clipboard.writeText(key); }
    catch (cause) { message = cause.message; error = true; }
    if (view === owner && !signal.aborted) await request('notification.show', {message, error});
  }

  const keyInput = (id, key, secret) => `<div class="input-action"><input id="${id}" ${secret ? 'type="password" autocomplete="off"' : ''} readonly value="${escapeHtml(key)}"><button type="button" class="secondary" data-icon="copy" data-gateway-copy aria-label="${escapeHtml(tr('core.gateway_copy_key'))}"></button></div>`;

  function connection() {
    show(tr('core.gateway_connection'), '');
    return load('connection', undefined, ({api_key}) => {
      show(tr('core.gateway_connection'), `<div class="routing-settings">
        <div class="setting-row routing-mode"><label class="setting-title" for="gateway_base_url">${tr('core.gateway_base_url')}</label><input id="gateway_base_url" readonly value="${escapeHtml(location.origin + '/v1')}"></div>
        <div class="setting-row routing-mode"><label class="setting-title" for="gateway_key">${tr('core.gateway_key')}</label>${keyInput('gateway_key', api_key, true)}</div>
        </div><div class="choice-grid gateway-choices"><button type="button" class="choice" data-icon="chevron-right" data-gateway-devices><strong>${tr('gateway.devices')}</strong></button><button type="button" class="choice" data-icon="chevron-right" data-gateway-usage><strong>${tr('gateway.usage')}</strong></button></div>`,
      {help:['core.gateway_forwarding_hint','gateway.clients_help','core.gateway_jev_hint'].map(key => tr(key)).join('\n\n')});
      select('[data-gateway-copy]').onclick = () => copyKey(api_key);
      select('[data-gateway-devices]').onclick = devices;
      select('[data-gateway-usage]').onclick = () => usage();
    });
  }

  function devices() {
    show(tr('gateway.devices'), '', {back:connection});
    return load('clients', undefined, ({clients}) => {
      show(tr('gateway.devices'), `<div class="section-tools"><span class="spacer"></span><button type="button" data-icon="plus" data-gateway-add>${tr('gateway.add_client')}</button></div><div class="settings-list">${clients.map(client => `<div class="setting-row gateway-device-row"><strong>${escapeHtml(client.name)}</strong><div class="aggregate-actions"><button type="button" class="secondary" data-icon="chevron-right" data-gateway-view="${escapeHtml(client.id)}" aria-label="${escapeHtml(tr('gateway.view_key'))}"></button><button type="button" class="secondary danger" data-icon="trash" data-gateway-remove="${escapeHtml(client.id)}" aria-label="${escapeHtml(tr('gateway.revoke'))}"></button></div></div>`).join('') || `<p class="muted">${tr('gateway.no_clients')}</p>`}</div>`,
        {back:connection});
      select('[data-gateway-add]').onclick = () => {
        show(tr('gateway.add_client'), `<div class="routing-settings"><div class="setting-row routing-mode"><label class="setting-title" for="gateway_client_name">${tr('gateway.client_name')}</label><input id="gateway_client_name" maxlength="64" autocomplete="off"></div></div>`, {
          back:devices, submitLabel:tr('gateway.create_key'),
          submit:async () => {
            const owner = view;
            const created = await write('create_client', {name:select('#gateway_client_name').value});
            if (view === owner) showKey(created);
          }
        });
      };
      for (const button of body.querySelectorAll('[data-gateway-view]')) {
        button.onclick = () => showKey(clients.find(client => client.id === button.dataset.gatewayView));
      }
      for (const button of body.querySelectorAll('[data-gateway-remove]')) {
        button.onclick = () => show(tr('gateway.revoke'), `<p>${tr('gateway.revoke_help')}</p>`, {
          back:devices, submitLabel:tr('services.remove'), tone:'danger',
          submit:async () => {
            const owner = view;
            await write('revoke_client', {id:button.dataset.gatewayRemove});
            if (view === owner) await devices();
          }
        });
      }
    });
  }

  function showKey(client) {
    const key = client.api_key;
    show(client.name, `<div id="gateway_client_details">${key
      ? `<label for="gateway_created_key">${tr('core.gateway_key')}</label>${keyInput('gateway_created_key', key, false)}`
      : `<p>${tr('gateway.legacy_key')}</p>`}</div>`, {
      back:devices,
      submitLabel:key ? undefined : tr('gateway.regenerate'),
      submit:async () => {
        const owner = view;
        const updated = await write('rotate_client', {id:client.id});
        if (view === owner) showKey(updated);
      }
    });
    if (key) select('[data-gateway-copy]').onclick = () => copyKey(key);
  }

  function usage(days = 1, expanded = new Set()) {
    if (days === 1 && !select('#gateway_usage_days')) show(tr('gateway.usage'), '', {back:connection});
    const end = Date.now() / 1000;
    return load('usage', {group:'device', start:end - days * 86400, end}, report => {
      const metrics = row => `<td>${row.calls}</td>
        <td title="${escapeHtml(tr('gateway.reported_calls', {reported:row.reported_calls, calls:row.calls}))}">
          ${formatUsage(row.input_tokens)} / ${formatUsage(row.output_tokens)}
        </td>
        <td title="${escapeHtml(tr('gateway.priced_calls', {priced:row.priced_calls, calls:row.calls}))}">
          ${formatUsage(row.cost_nanos === null ? null : row.cost_nanos / 1e9, true)}
        </td>`;
      const rows = report.rows.map((device, index) => {
        const name = escapeHtml(device.caller_name), detailsId = `gateway_device_models_${index}`;
        const open = expanded.has(device.caller_id);
        const label = device.models.length
          ? `<button type="button" class="gateway-device-toggle" data-icon="chevron-right" data-device-id="${escapeHtml(device.caller_id)}" aria-expanded="${open}" aria-controls="${detailsId}">${name}</button>`
          : `<span class="gateway-device-name">${name}</span>`;
        const summary = `<tbody><tr><th scope="row">${label}</th>${metrics(device)}</tr></tbody>`;
        if (!device.models.length) return summary;
        const models = device.models.map(model => `<tr><th scope="row">${escapeHtml(model.model || tr('reports.unknown_model'))}</th>${metrics(model)}</tr>`).join('');
        return summary + `<tbody id="${detailsId}" class="gateway-device-models" ${open ? '' : 'hidden'}>${models}</tbody>`;
      }).join('');
      const presets = [[1,'core.last_day'],[7,'core.last_7_days'],[15,'core.last_15_days'],[30,'core.last_30_days']];
      show(tr('gateway.usage'), `<div class="call-toolbar"><div class="period-presets" id="gateway_usage_days" role="group" aria-label="${escapeHtml(tr('gateway.period'))}">${presets.map(([value, label]) => `<button type="button" class="secondary${value === days ? ' active' : ''}" data-gateway-days="${value}" aria-pressed="${value === days}">${tr(label)}</button>`).join('')}</div></div><div class="usage-table gateway-usage-table"><table><thead><tr>${['gateway.device_or_model','reports.count','gateway.tokens','gateway.estimated_cost'].map(key => `<th scope="col">${tr(key)}</th>`).join('')}</tr></thead>${rows || `<tbody><tr><td colspan="4">${tr('gateway.no_clients')}</td></tr></tbody>`}</table></div>`,
        {back:connection, help:tr('gateway.usage_help')});
      for (const button of body.querySelectorAll('[data-gateway-days]')) {
        button.onclick = () => usage(Number(button.dataset.gatewayDays), expanded);
      }
      for (const button of body.querySelectorAll('[data-device-id]')) button.onclick = () => {
        const details = select('#' + button.getAttribute('aria-controls'));
        if (details.hidden) expanded.add(button.dataset.deviceId);
        else expanded.delete(button.dataset.deviceId);
        details.hidden = !details.hidden;
        button.setAttribute('aria-expanded', String(!details.hidden));
      };
    });
  }

  root.addEventListener('emp-panel-back', event => {
    if (!view?.back) return;
    event.preventDefault();
    view.back();
  }, {signal});
  root.addEventListener('emp-panel-submit', event => {
    const owner = view;
    event.detail.waitUntil(owner.submit().catch(error => {
      if (view === owner) throw error;
    }));
  }, {signal});
  return {
    update(props) {
      const first = !copy;
      ({language, copy} = props);
      if (first) void connection();
    },
    dispose() { activeRead?.abort(); }
  };
}
