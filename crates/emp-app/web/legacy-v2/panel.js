const legacyTeamReadOperations = new Set([
  'status', 'notices', 'list_members', 'usage', 'overview', 'discover', 'backup',
  'profiles', 'profile', 'subscriptions', 'audit', 'shared_services', 'publish_source', 'join_code'
]);
const legacyTeamAccountWrites = new Set(['sync', 'logout', 'handover']);
const workspaceTutorials = ['team_overview','team_share','team_approve','team_members'];
const tutorials = {setTeam:joined => tutorialGuide.setVisibility(joined ? workspaceTutorials : [])};

function createLegacyModulePanels({current, show, accountsChanged, present, rememberNotices, props}) {
  const scripts = new Map();
  let workspace;
  const hasBackground = row => row.id === 'team' && row.ui.panel?.format === 'api2';

  function stopBackground(row) {
    if (workspace?.key !== modulePanelKey(row)) return;
    const previous = workspace;
    workspace = undefined;
    previous.reads.abort();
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
      key:modulePanelKey(row), reads:new AbortController(),
      resetReads() { this.reads.abort(); this.reads = new AbortController(); }
    };
    const live = () => workspace === session && current(row);
    const refresh = async () => {
      try {
        const signal = session.reads.signal;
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
        const signal = session.reads.signal, owner = session.owner;
        const deliver = () => live() && (read ? !signal.aborted : session.owner === owner);
        api(path, read ? {...options, signal} : options).then(async value => {
          if (operation === 'status' && deliver()) session.statusKnown = true;
          if (live() && (operation === 'logout' || operation === 'handover')) {
            session.resetReads();
            session.panel.dispose();
            present({});
          }
          if (legacyTeamAccountWrites.has(operation)) await accountsChanged();
          if (deliver()) resolve(value);
          else if (live() && ['login','logout','handover'].includes(operation)) {
            session.resetReads();
            void session.panel.refresh().catch(() => {});
          }
        }).catch(error => { if (deliver()) reject(error); });
      });
      session.panel = factory({api:ownedApi, openModal:(...args) => {
        if (live() && session.owner?.isConnected) {
          session.panel.stopInvite();
          show(session.owner, ...args);
        }
      }, notice:(...args) => { if (live()) notice(...args); }, $:legacyPanelElement, esc, tr,
        weeklyBudget:true, memberRemoval:true, getState:() => state,
        onChange:() => { if (live()) void moduleSettings.refresh().catch(() => {}); }, onSync:() => {}});
      void session.panel.refresh().catch(() => {});
    });
    void refresh();
    return session.loading.then(() => ({refresh}));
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
        else void session.panel.refresh().catch(() => {});
      };
      await session.panel.refresh();
      if (owner.isConnected && current(row)) {
        session.resetReads();
        session.panel.open(back);
      }
      return;
    }
    const factory = await load(row);
    if (!owner.isConnected || !current(row)) return;
    const active = () => owner.isConnected && current(row);
    for (const type of ['click', 'input', 'change']) {
      owner.addEventListener(type, event => {
        if (!active()) event.stopImmediatePropagation();
      }, true);
    }
    let returning = false;
    const resume = callback => (...args) => {
      if (!current(row)) return (back || closeModal)();
      returning = true;
      try { return callback(...args); }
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
      api:(...args) => active() ? api(...args) : Promise.reject(new DOMException('Panel closed', 'AbortError')),
      notice, getState:() => state, cloneState, persistState, $:element, esc, tr, help:shadowHelp, modelName:modelDisplayName,
      openModal:(...args) => {
        if (current(row) && (owner.isConnected || returning)) show(owner, ...args);
      },
      openGateway:back => settings.openDecisionConnection(resume(back), () => owner.isConnected && current(row)),
      addService:options => openServiceChooser({...options, back:resume(options.back), done:resume(options.done)})
    };
    const panel = factory(panelContext);
    if (modelId !== undefined) panel.editProfile(modelId);
    else return panel.open(back);
  }

  return {open, hasBackground, startBackground, stopBackground};
}
