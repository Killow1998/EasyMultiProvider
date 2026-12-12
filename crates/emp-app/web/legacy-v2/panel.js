function teamIdentityLost(error) {
  const code = error.payload?.error?.code;
  return !error.session && (code === 'workspace_login_required'
    || error.status === 401 && code === 'workspace_authentication_required');
}

const legacyTeamReadOperations = new Set([
  'status', 'notices', 'list_members', 'usage', 'overview', 'discover', 'backup',
  'profiles', 'profile', 'subscriptions', 'audit', 'shared_services', 'publish_source', 'join_code'
]);
const legacyTeamAccountWrites = new Set(['sync', 'logout', 'handover']);
const workspaceTutorials = ['team_overview','team_share','team_approve','team_members'];
const tutorials = {setTeam:joined => tutorialGuide.setVisibility(joined ? workspaceTutorials : [])};

function createLegacyModulePanels({current, show, accountsChanged, present, rememberNotices, props, observeWorkspaceStatus}) {
  const scripts = new Map();
  let workspace;
  const hasBackground = row => row.id === 'team' && row.ui.panel?.format === 'api2';

  function stopBackground(row) {
    if (workspace?.key !== modulePanelKey(row)) return;
    const previous = workspace;
    workspace = undefined;
    previous.reads.abort();
    previous.backgroundReads.abort();
    previous.panel?.stopInvite();
    previous.panel?.dispose();
    present({});
  }

  async function load(row) {
    const key = modulePanelKey(row), id = row.id;
    if (scripts.get(id)?.key === key) return scripts.get(id).pending;
    const pending = new Promise((resolve, reject) => {
      const script = document.createElement('script');
      script.src = row.ui.panel.url;
      script.onload = () => {script.remove(); resolve(row.id === 'team' ? createTeamWorkspace : window[row.ui.factory]);};
      script.onerror = () => {script.remove(); reject(new Error(tr('modules.module_unavailable')));};
      document.head.append(script);
    });
    scripts.set(id, {key, pending});
    try { return await pending; }
    catch (error) { if (scripts.get(id)?.pending === pending) scripts.delete(id); throw error; }
  }

  function startBackground(row) {
    const session = workspace = {
      key:modulePanelKey(row), reads:new AbortController(), backgroundReads:new AbortController(),
      resetReads() { this.reads.abort(); this.reads = new AbortController(); },
      resetBudgetReads() { this.backgroundReads.abort(); this.backgroundReads = new AbortController(); }
    };
    const live = () => workspace === session && current(row);
    const answered = new Map();
    const refreshStatus = session.refreshStatus = () => {
      if (session.statusKnown || session.statusRead) return;
      session.statusRead = session.panel.refresh().catch(() => {}).finally(() => { session.statusRead = null; });
    };
    const refresh = async () => {
      try {
        const signal = session.backgroundReads.signal;
        const entries = await api('/api/team/notices', {signal});
        if (!live() || signal.aborted) return;
        const currency = new Intl.NumberFormat(props().language,{style:'currency',currency:'USD'});
        rememberNotices(entries.map(entry => {
          const prefix = entry.kind === 'weekly_usd' ? 'modules.weekly_usd_notice_' : 'modules.budget_notice_';
          const remaining = currency.format(Math.max(0, entry.limit - entry.used) / 1e9);
          return {id:entry.id,time:entry.at * 1000,error:false,read:false,
            message:tr(prefix + (entry.reached ? 'reached' : 'near'),{remaining})};
        }));
      } catch {}
    };
    session.loading = load(row).then(factory => {
      if (!live()) return;
      const ownedApi = (path, options) => new Promise((resolve, reject) => {
        if (!live()) return;
        const operation = path.slice('/api/team/'.length);
        const read = legacyTeamReadOperations.has(operation);
        const approval = operation === 'member_access' || operation === 'reject_member';
        const signal = session.reads.signal, budgetSignal = session.backgroundReads.signal, owner = session.owner;
        const deliver = () => live() && (read ? !signal.aborted : approval || session.owner === owner);
        const observeStatus = operation === 'status' ? observeWorkspaceStatus(row, row.id + '.status') : undefined;
        api(path, read ? {...options, signal} : options).then(async value => {
          if (operation === 'login' && live()) session.resetBudgetReads();
          if (operation === 'status' && deliver()) {
            session.statusKnown = true;
            observeStatus?.(value);
            if (!value.joined) session.resetBudgetReads();
          }
          if (approval && live()) answered.set(JSON.parse(options.body).id, Date.now() + 30000);
          if (live() && (operation === 'logout' || operation === 'handover')) {
            session.resetBudgetReads();
            session.resetReads();
            session.panel.dispose();
            present({});
          }
          if (legacyTeamAccountWrites.has(operation)) void accountsChanged();
          if (deliver()) {
            if (operation === 'list_members') {
              const now = Date.now();
              for (const [id, expires] of answered) if (expires <= now) answered.delete(id);
              value.members = value.members.filter(member => !member.pending || !answered.has(member.id));
            }
            resolve(value);
          }
          else if (operation === 'status') reject(signal.reason);
          else if (live() && ['login','logout','handover'].includes(operation)) {
            session.resetReads();
            void session.panel.refresh().catch(() => {});
          }
        }).catch(error => {
          if (live() && !budgetSignal.aborted && teamIdentityLost(error)) {
            session.resetBudgetReads();
          }
          if (deliver() || operation === 'status') reject(error);
        });
      });
      session.panel = factory({api:ownedApi, openModal:(...args) => {
        if (live() && session.owner?.isConnected) {
          session.panel.stopInvite();
          show(session.owner, ...args);
        }
      }, notice:(...args) => { if (live()) notice(...args); }, $:legacyPanelElement, esc, tr,
        weeklyBudget:true, memberRemoval:true, getState:() => state,
        onChange:() => { if (live()) void moduleSettings.refresh().catch(() => {}); }, onSync:() => {}});
      refreshStatus();
    });
    void refresh();
    return session.loading.then(() => ({refresh, refreshStatus}));
  }

  async function open(owner, row, {modelId}, back) {
    owner.append(document.createElement('div'));
    if (hasBackground(row)) {
      const session = workspace;
      await session.loading;
      if (!owner.isConnected || !current(row)) return;
      session.owner = owner;
      session.resetReads();
      session.panel.watch();
      owner.legacyDispose = () => {
        owner.legacyDispose = null;
        if (workspace !== session) return;
        session.owner = null;
        session.resetReads();
        session.panel.stopInvite();
        if (session.statusKnown) session.panel.watch();
        else session.refreshStatus();
      };
      await session.panel.refresh();
      if (owner.isConnected && current(row)) {
        session.resetReads();
        session.panel.open(back);
      }
      return;
    }
    let reads;
    const resetReads = () => {
      reads = new AbortController();
      owner.legacyDispose = () => reads.abort();
    };
    resetReads();
    const factory = await load(row);
    if (!owner.isConnected || !current(row)) return;
    const active = () => owner.isConnected && current(row);
    const aggregate = row.id === 'aggregate';
    const decision = row.id === 'decision', wholeConfig = aggregate || decision;
    const decisionFields = new Map();
    let decisionProviderEdited = false;
    let aeroConfig, config, renderConfig, editId;
    if (row.id === 'aero') aeroConfig = await readPanelConfiguration(reads.signal);
    if (aggregate) await refreshPanelSettings(reads.signal);
    if (!active()) return;
    const renderFresh = callback => {
      renderConfig = wholeConfig ? draftFor() : undefined;
      try { return callback(); }
      finally { renderConfig = undefined; }
    };
    for (const type of ['click', 'input', 'change']) {
      owner.addEventListener(type, event => {
        if (!active()) event.stopImmediatePropagation();
        else if (aggregate && type === 'click') {
          const index = event.target.closest('[data-aggregate-edit]')?.dataset.aggregateEdit;
          if (index !== undefined) editId = config.snapshot.model_groups[index].id;
        } else if (decision && type === 'change') {
          const field = event.target.id;
          if (field === 'decision_provider') decisionProviderEdited = true;
          else if (['decision_api', 'decision_model', 'decision_custom_model'].includes(field)) {
            const id = owner.querySelector('#decision_provider').value;
            const fields = decisionFields.get(id) ?? new Set();
            fields.add(field === 'decision_api' ? 'protocol' : 'model');
            decisionFields.set(id, fields);
          }
        }
      }, true);
    }
    let returning = false;
    const resume = callback => (...args) => {
      if (!current(row)) return (back || closeModal)();
      if (!owner.isConnected) resetReads();
      returning = true;
      try { return renderFresh(() => callback(...args)); }
      finally { returning = false; }
    };
    const guarded = new WeakSet();
    const element = id => {
      const node = legacyPanelElement(id);
      if (!node || node === owner || !owner.contains(node) || guarded.has(node)) return node;
      guarded.add(node);
      for (const type of ['onclick', 'oninput', 'onchange']) {
        const {get, set} = Object.getOwnPropertyDescriptor(HTMLElement.prototype, type);
        Object.defineProperty(node, type, {
          configurable:true,
          get:() => get.call(node),
          set:handler => set.call(node, handler && function (...args) {
            if (active() && node.isConnected) return handler.apply(this, args);
          })
        });
      }
      return node;
    };
    const panelContext = {
      api:(path, options) => active() ? api(path, row.id === 'gateway' && !options?.method || path === '/api/decisions/models'
        ? {...options, signal:reads.signal} : options) : Promise.reject(new DOMException('Panel closed', 'AbortError')),
      notice, getState:() => aeroConfig ?? (renderConfig ?? config)?.snapshot ?? state,
      cloneState:() => config.copy(), $:element, esc, tr, help:shadowHelp, modelName:modelDisplayName,
      openModal:(title, body, label, submit, service, navigation) => {
        if (current(row) && (owner.isConnected || returning)) {
          config = renderConfig ?? config;
          if (aggregate && submit) {
            const leaveEdit = navigation.back;
            navigation = {...navigation, back:() => {
              renderFresh(leaveEdit);
              const rendered = owner.firstElementChild, {instance, revision} = config.snapshot;
              void refreshPanelSettings(reads.signal).then(snapshot => {
                if (active() && rendered.isConnected && (snapshot.instance !== instance || snapshot.revision !== revision)) {
                  renderFresh(leaveEdit);
                }
              }).catch(error => {
                if (active() && rendered.isConnected) $('modal_status').textContent = error.message;
              });
            }};
          } else if (aggregate) editId = undefined;
          show(owner, title, body, label, submit, service, navigation);
          if (aeroConfig !== state && owner.updateAeroConfiguration) queueMicrotask(owner.updateAeroConfiguration);
        }
      },
      openGateway:back => settings.openDecisionConnection(resume(back), active, reads.signal).catch(error => {
        if (active()) $('modal_status').textContent = error.message;
      }),
      addService:options => openServiceChooser({...options, back:resume(options.back), done:resume(options.done)})
    };
    if (aeroConfig) {
      panelContext.cloneState = () => structuredClone(aeroConfig);
      panelContext.persistState = async (message, candidate) => {
        const previous = aeroConfig.aero_profiles, next = candidate.aero_profiles;
        const changed = next.find(profile =>
          JSON.stringify(profile) !== JSON.stringify(previous.find(before => before.id === profile.id)));
        const {id, ...value} = changed ?? previous.find(profile => !next.some(after => after.id === profile.id)) ?? {};
        if (!id) { notice(message); return; }
        reads.signal.throwIfAborted();
        const stamp = await writePanelSettings(row, {id, value:changed ? value : null});
        applyPanelWrite(stamp, active() ? message : undefined);
        return stamp.snapshot;
      };
    }
    if (wholeConfig) {
      panelContext.persistState = async (message, candidate) => {
        const rendered = owner.firstElementChild, draft = config;
        const visible = () => active() && rendered.isConnected;
        const editing = aggregate && Boolean(owner.querySelector('#aggregate_sources'));
        const id = editId;
        if (aggregate) {
          const changes = new Map(candidate.model_groups.map(group => [group.id, group]));
          const groups = (draft.snapshot.model_groups ?? []).flatMap(group => {
            const updated = changes.get(group.id);
            changes.delete(group.id);
            return updated ? [updated] : [];
          });
          candidate.model_groups = [...groups, ...changes.values()];
        }
        await draft.save(message, candidate, {current:visible, reopen:() => {
          renderFresh(() => {
            if (!decision) return panel.open(back);
            const snapshot = renderConfig.snapshot;
            const providerId = decisionProviderEdited ? candidate.decision_provider : snapshot.decision_provider;
            const fields = decisionFields.get(providerId);
            const saved = snapshot.providers.find(provider => provider.id === providerId)?.decision_api;
            const submitted = candidate.providers.find(provider => provider.id === providerId)?.decision_api;
            const selections = new Map();
            if (submitted && fields) selections.set(providerId, saved ? {
              ...saved, ...Object.fromEntries([...fields].map(field => [field, submitted[field]]))
            } : submitted);
            panel.open(back, {providerId, selections});
          });
          if (editing) {
            const index = (config.snapshot.model_groups ?? []).findIndex(group => group.id === id);
            const selector = id ? `[data-aggregate-edit="${index}"]` : '[data-aggregate-add]';
            owner.querySelector(selector)?.click();
          }
        }});
        if (aggregate && visible()) renderFresh(() => panel.open(back));
      };
    }
    const panel = factory(panelContext);
    if (aeroConfig) owner.updateAeroConfiguration = () => {
      if (active() && aeroConfig !== state && owner.querySelector('[data-aero-add]')) {
        aeroConfig = state;
        panel.open(back);
      }
    };
    if (modelId !== undefined) panel.editProfile(modelId);
    else return renderFresh(() => panel.open(back));
  }

  return {open, hasBackground, startBackground, stopBackground};
}
