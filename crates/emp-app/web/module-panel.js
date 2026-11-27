class EmpModulePanel extends HTMLElement {
  #lifecycle;
  #reads;
  #props;

  async open(row, props, host) {
    this.#props = props;
    if (row.ui.panel.format === 'api2') return host.legacy.open(this, row, props, host.back);
    const panel = row.ui.panel;
    const reads = this.#reads = new AbortController();
    const notices = new Set();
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
    const context = Object.freeze({
      signal: reads.signal,
      request: async (kind, payload = {}) => {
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
            if (kind === 'management.read') options.signal = reads.signal;
            const value = await host.api(path + query, options);
            if (kind === 'management.write') await host.managementWritten(request.operation);
            ensureCurrent();
            return value;
          }
          case 'settings.read': {
            const state = await host.api('/api/config', {signal:reads.signal});
            ensureCurrent();
            return projectPanelSettings(row.id, state);
          }
          case 'settings.write': {
            const {id, value} = payload;
            const receipt = await host.api('/api/modules/settings', {method:'POST', body:JSON.stringify({
              module:row.id, panel:panel.id, generation:panel.generation, id, value
            })});
            await host.settingsSaved();
            ensureCurrent();
            return receipt;
          }
          case 'navigation.open':
            return host.navigate(payload.destination, structuredClone(payload.data), current);
          case 'notification.show': {
            const id = host.showNotice(payload.message, payload.error, {
              persist:payload.persist, actions:payload.actions?.map(({id, label, primary}) => ({
                label, primary, run:() => {
                  if (current()) root.dispatchEvent(new CustomEvent('emp-panel-action', {detail:id}));
                }
              }))
            });
            notices.add(id);
            return id;
          }
          case 'notification.withdraw':
            if (notices.delete(payload.id)) host.withdrawNotice(payload.id);
        }
      }
    });
    this.#lifecycle = {dispose:() => {
      for (const id of notices) host.withdrawNotice(id);
    }};
    root.addEventListener('emp-panel-view', event => {
      if (current()) host.view(event.detail, type => {
        if (type === 'emp-panel-submit') {
          ensureCurrent();
          const operations = [];
          root.dispatchEvent(new CustomEvent(type, {detail:{waitUntil:operation => operations.push(operation)}}));
          return Promise.all(operations);
        }
        return current() && root.dispatchEvent(new Event(type, {cancelable:true}));
      });
    }, {signal:reads.signal});
    try {
      const {mount} = await import(`${panel.url}&generation=${panel.generation}`);
      if (!current()) return;
      const instance = mount(root, context);
      if (!current()) { instance.dispose(); return; }
      const cleanup = this.#lifecycle.dispose;
      this.#lifecycle = {update:instance.update.bind(instance), dispose:() => {
        cleanup();
        instance.dispose();
      }};
      this.#lifecycle.update(this.#props);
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
    try { lifecycle?.dispose(); }
    catch (error) { console.error(error); }
    finally { this.shadowRoot?.replaceChildren(); }
  }

  disconnectedCallback() { this.dispose(); }
}

function modulePanelKey(row) {
  const panel = row?.ui?.panel;
  return panel && JSON.stringify([row.id, panel.id, panel.digest, panel.revision, panel.generation]);
}

function projectPanelSettings(module, config) {
  const {catalog_models, catalog_families, providers = [], accounts = []} = config;
  const sources = [...providers, ...accounts].map(({id, name}) => ({id, name}));
  switch (module) {
    case 'aero': return {aero_profiles:config.aero_profiles ?? [], catalog_models, sources};
    case 'aggregate': return {model_groups:config.model_groups ?? [], catalog_models, catalog_families, sources};
    case 'decision': return {decision_provider:config.decision_provider, providers:providers
      .filter(row => row.enabled !== false && row.auth_mode === 'api_key' && row.execution_backend !== 'claude_cli')
      .map(({id, name, base_url, decision_api}) => ({id, name, base_url, decision_api}))};
    default: return {};
  }
}

customElements.define('emp-module-panel', EmpModulePanel);
