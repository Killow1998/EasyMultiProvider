function createLegacyModulePanels({current, show, teamOwner}) {
  const scripts = new Map();
  let workspace, workspaceKey;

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
    if (workspaceKey !== key) {
      workspace?.stopInvite();
      workspace?.dispose?.();
      workspace = factory({api, openModal:(...args) => show(teamOwner(), ...args), notice, $:legacyPanelElement, esc, tr,
        weeklyBudget:true, memberRemoval:true, getState:() => state,
        onChange:() => { void moduleSettings.refresh().catch(() => {}); }, onSync:refreshImportedAccounts});
      workspaceKey = key;
    }
    return workspace;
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
    let returning = false;
    const resume = callback => (...args) => {
      if (!current(row)) return;
      returning = true;
      try { return callback(...args); }
      finally { returning = false; }
    };
    const panelContext = {
      api, notice, getState:() => state, cloneState, persistState, $:legacyPanelElement, esc, tr, help:shadowHelp, modelName:modelDisplayName,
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

  return {open, getTeam, stopInvite:() => workspace?.stopInvite(), disposeTeam:() => {
    workspace?.stopInvite();
    workspace?.dispose?.();
    workspace = workspaceKey = undefined;
  }};
}
