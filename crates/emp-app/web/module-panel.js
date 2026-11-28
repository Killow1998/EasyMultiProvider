class EmpModulePanel extends HTMLElement {
  #lifecycle;
  #reads;
  #props;

  async open(row, props, host) {
    this.#props = props;
    if (row.ui.panel.format === 'api2') return host.legacy.open(this, row, props, host.back);
    const reads = this.#reads = new AbortController();
    const current = () => this.isConnected && !reads.signal.aborted && host.current(row);
    const ensureCurrent = () => {
      if (!current()) throw new DOMException('Panel closed', 'AbortError');
    };
    const root = document.createElement('div');
    const style = document.createElement('style');
    style.textContent = `:host { display: block; color: var(--text); }
      button, input, select, textarea { font: inherit; }
      :is(button, input, select, textarea):focus-visible { outline: 2px solid var(--accent); outline-offset: 2px; }`;
    this.attachShadow({mode:"open"}).append(style, root);
    const {context, dispose} = modulePanelContext(row, reads, current, host, id => {
      root.dispatchEvent(new CustomEvent('emp-panel-action', {detail:id}));
    }, receipt => {
      root.dispatchEvent(new CustomEvent('emp-panel-settings-saved', {detail:receipt}));
    });
    this.#lifecycle = {dispose};
    root.addEventListener('emp-panel-status', event => {
      if (current()) host.status(event.detail);
    }, {signal:reads.signal});
    root.addEventListener('emp-panel-request-submit', () => {
      if (current()) host.submit();
    }, {signal:reads.signal});
    root.addEventListener('emp-panel-done', event => {
      if (current()) host.done(event.detail);
    }, {signal:reads.signal});
    root.addEventListener('emp-panel-settings-select', event => {
      if (current()) this.update(host.selectSettings(event.detail));
    }, {signal:reads.signal});
    root.addEventListener('emp-panel-settings-refresh', () => {
      if (current() && row.ui.panel.requests.some(request => request.kind === 'settings.read')) {
        void host.refreshSettings(reads.signal).catch(error => { if (current()) host.error(error); });
      }
    }, {signal:reads.signal});
    root.addEventListener('emp-panel-view', event => {
      if (current()) host.view(event.detail, type => {
        if (type === 'emp-panel-submit') {
          ensureCurrent();
          const operations = [];
          root.dispatchEvent(new CustomEvent(type, {detail:{waitUntil:operation => operations.push(operation)}}));
          return Promise.allSettled(operations).then(outcomes => {
            const failure = outcomes.find(outcome => outcome.status === 'rejected');
            if (failure) throw failure.reason;
          });
        }
        return current() && root.dispatchEvent(new Event(type, {cancelable:true}));
      });
    }, {signal:reads.signal});
    try {
      const {mount} = await importModulePanel(row);
      if (!current()) return;
      const instance = mount(root, context);
      if (!current()) { instance.dispose(); return; }
      const cleanup = this.#lifecycle.dispose;
      this.#lifecycle = {update:instance.update.bind(instance), dispose:() => {
        cleanup();
        instance.dispose();
      }};
      this.#lifecycle.update({...props, ...this.#props});
    } catch (error) {
      if (current()) host.error(error);
    }
  }

  update(props) {
    this.#props = props;
    this.#lifecycle?.update?.(props);
  }

  dispose() {
    const lifecycle = this.#lifecycle;
    this.#lifecycle = null;
    this.#reads?.abort();
    try { lifecycle?.dispose(); this.legacyDispose?.(); }
    catch (error) { console.error(error); }
    finally { this.shadowRoot?.replaceChildren(); }
  }

  disconnectedCallback() { this.dispose(); }
}

function modulePanelKey(row) {
  const panel = row?.ui?.panel;
  return panel && JSON.stringify([row.id, panel.id, panel.digest, panel.revision, panel.generation]);
}

function importModulePanel({ui:{panel}}) {
  return import(`${panel.url}&generation=${panel.generation}`);
}

function writePanelSettings(api, row, {id, value}) {
  const panel = row.ui.panel;
  return api('/api/modules/settings', {method:'POST', body:JSON.stringify({
    module:row.id, panel:panel.id, generation:panel.generation, id, value
  })});
}

function modulePanelContext(row, reads, current, host, onAction, onSaved) {
  const panel = row.ui.panel, notices = new Set();
  let presented = false;
  const ensureCurrent = () => {
    if (!current()) throw new DOMException('Panel closed', 'AbortError');
  };
  const context = Object.freeze({
    signal:reads.signal,
    request:async (kind, payload = {}) => {
      ensureCurrent();
      const request = panel.requests.find(request => request.kind === kind
        && (!request.operation || request.operation === payload.operation));
      if (!request) throw new TypeError('Unsupported panel request');
      switch (kind) {
        case 'management.read':
        case 'management.write': {
          const {method, path} = request;
          const data = request.operation === 'gateway.create_client' ? {name:payload.data?.name}
            : request.operation === 'gateway.rotate_client' ? {id:payload.data?.id} : payload.data;
          const options = method === 'GET' ? {} : {method, body:JSON.stringify(data ?? {})};
          const query = method === 'GET' && data ? '?' + new URLSearchParams(data) : '';
          if (kind === 'management.read') options.signal = payload.signal
            ? AbortSignal.any([reads.signal, payload.signal]) : reads.signal;
          const value = await host.api(path + query, options);
          if (kind === 'management.write') await host.managementWritten(row, request, value);
          options.signal?.throwIfAborted();
          ensureCurrent();
          return value;
        }
        case 'settings.read': {
          const state = await host.readSettings(reads.signal);
          ensureCurrent();
          return structuredClone(projectPanelSettings(row.id, state));
        }
        case 'settings.write': {
          const receipt = await writePanelSettings(host.api, row, payload);
          host.settingsSaved(receipt, () => {
            const change = receipt.decision ?? receipt.aggregate;
            if (change && current()) onSaved?.(structuredClone(change));
          });
          ensureCurrent();
          const {status, generation} = receipt;
          return {status, generation};
        }
        case 'navigation.open':
          return host.navigate(payload.destination, structuredClone(payload.data), current, reads.signal);
        case 'notification.show': {
          const actions = [], supplied = payload.actions;
          if (Array.isArray(supplied)) for (let index = 0; index < supplied.length; index++) {
            const {id, label, primary} = supplied[index] ?? {};
            if (typeof id === 'string' && typeof label === 'string') {
              actions.push({id, label, primary:primary === true, run:() => { if (current()) onAction(id); }});
            }
          }
          const id = host.showNotice(payload.message, payload.error, {
            persist:payload.persist, group:payload.group, actions
          });
          notices.add(id);
          return id;
        }
        case 'notification.withdraw':
          if (notices.delete(payload.id)) host.withdrawNotice(payload.id);
          break;
        case 'notification.remember':
          host.rememberNotices(payload.entries);
          break;
        case 'presentation.update':
          presented = true;
          host.present(payload);
      }
    }
  });
  return {context, dispose() {
    reads.abort();
    for (const id of notices) host.withdrawNotice(id);
    if (presented) host.present({});
  }};
}

function createModuleBackgrounds(host, legacy) {
  const active = new Map();
  function sync(rows) {
    const desired = new Map(rows.filter(row => row.ui.panel?.background || legacy.hasBackground(row))
      .map(row => [row.id, row]));
    for (const [id, owner] of active) {
      if (owner.key === modulePanelKey(desired.get(id))) continue;
      active.delete(id);
      owner.dispose();
    }
    for (const [id, row] of desired) {
      const previous = active.get(id);
      if (previous) {
        previous.instance?.refreshStatus?.();
        continue;
      }
      const reads = new AbortController(), owner = {key:modulePanelKey(row)};
      const current = () => active.get(id) === owner;
      const {context, dispose} = modulePanelContext(row, reads, current, host, action => owner.instance.action(action));
      owner.dispose = () => {
        dispose();
        if (row.ui.panel.format === 'api2') legacy.stopBackground(row);
        else owner.instance?.dispose();
      };
      active.set(id, owner);
      const start = row.ui.panel.format === 'api2' ? legacy.startBackground(row)
        : importModulePanel(row).then(entry => current() && entry.startBackground(context, host.props()));
      owner.ready = start.then(instance => {
        if (current()) owner.instance = instance;
        else instance?.dispose?.();
      }).catch(() => { if (current()) { active.delete(id); owner.dispose(); } });
    }
  }
  return {
    sync,
    refresh() {
      for (const {instance} of active.values()) {
        instance?.refreshStatus?.();
        instance?.refresh(host.props());
      }
    },
    written(row, operation, value) {
      const owner = active.get(row.id);
      if (owner?.key === modulePanelKey(row)) {
        return owner.ready.then(() => owner.instance?.written?.(operation, value));
      }
    }
  };
}

function projectPanelSettings(module, config, selection) {
  const {catalog_models, catalog_families, providers = [], accounts = []} = config;
  const sources = [...providers, ...accounts].map(({id, name}) => ({id, name}));
  switch (module) {
    case 'aero': return {aero_profiles:config.aero_profiles ?? [], sources,
      catalog_models:catalog_models.filter(model => model.source_type !== 'aero').map(model => ({
        id:model.id, display_name:modelDisplayName(model.display_name || model.id),
        source_type:model.source_type, source_id:model.source_id, reasoning_levels:model.reasoning_levels
      }))};
    case 'aggregate': return {model_groups:config.model_groups ?? [], sources,
      catalog_models:catalog_models.map(({id, display_name, family_id, source_type, source_id}) => ({
        id, display_name, family_id, source_type, source_id
      })),
      catalog_families:catalog_families.map(({id, display_name}) => ({id, display_name}))};
    case 'decision': return {decision_provider:config.decision_provider, providers:providers
      .filter(row => row.enabled !== false && row.auth_mode === 'api_key' && row.execution_backend !== 'claude_cli')
      .map(({id, name, base_url, decision_api}) => ({id, name, base_url,
        ...(!selection || id === (selection.id ?? config.decision_provider) ? {decision_api} : {})
      }))};
    default: return {};
  }
}

customElements.define('emp-module-panel', EmpModulePanel);
