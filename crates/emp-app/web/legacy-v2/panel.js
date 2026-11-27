function createLegacyModulePanels({current, show, teamOwner}) {
  const scripts = new Map();
  let workspace;

  function disposeTeam() {
    if (!workspace) return;
    const {controller, panel} = workspace;
    workspace = undefined;
    controller.abort();
    panel.stopInvite();
    panel.dispose();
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

  async function getTeam(row) {
    const factory = await load(row);
    if (!current(row)) throw new Error(tr('modules.module_unavailable'));
    const key = modulePanelKey(row);
    if (workspace?.key !== key) {
      disposeTeam();
      const controller = new AbortController();
      const live = () => !controller.signal.aborted && current(row);
      const ownedApi = (path, options) => new Promise((resolve, reject) => {
        if (!live()) return;
        const read = !options?.method || path === '/api/team/list_members';
        api(path, read ? {...options, signal:controller.signal} : options).then(
          value => { if (live()) resolve(value); },
          error => { if (live()) reject(error); }
        );
      });
      const panel = factory({api:ownedApi, openModal:(...args) => { if (live()) show(teamOwner(), ...args); },
        notice:(...args) => { if (live()) notice(...args); }, $:legacyPanelElement, esc, tr,
        weeklyBudget:true, memberRemoval:true, getState:() => state,
        onChange:() => { if (live()) void moduleSettings.refresh().catch(() => {}); },
        onSync:() => { if (live()) return refreshImportedAccounts(); }});
      workspace = {key, controller, panel};
    }
    return workspace.panel;
  }

  async function open(owner, row, {modelId}, back) {
    owner.append(document.createElement('div'));
    if (row.id === 'team') {
      const workspace = await getTeam(row);
      await workspace.refresh();
      if (owner.isConnected && current(row)) workspace.open(back);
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
    const panelContext = {
      api:(...args) => active() ? api(...args) : Promise.reject(new DOMException('Panel closed', 'AbortError')),
      notice, getState:() => state, cloneState, persistState, $:legacyPanelElement, esc, tr, help:shadowHelp, modelName:modelDisplayName,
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

  return {open, getTeam, stopInvite:() => workspace?.panel.stopInvite(), disposeTeam};
}
