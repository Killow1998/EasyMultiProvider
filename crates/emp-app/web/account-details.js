function createAccountDetails({getState, $, tr, esc, api, services, serviceUsage, draftFor,
  uiIcon, renderInfo, confirmRemoval, notice,
  onRemoved, closeModal, syncSavedCatalog}) {
  let current = null;
  const removing = new Set();
  const usage = new Map(), maxAge = 60_000;
  let revision = 0;
  function stop() { current = null; }
  function findAccount(id) { return [getState().native_account, ...(getState().accounts || [])].filter(Boolean).find(account => account.id === id); }
  const identity = account => JSON.stringify([account?.auth_mode, account?.credential_set, account?.credential_status, account?.quota?.account_label]);
  function discard(id) { usage.get(id)?.controller?.abort(); usage.delete(id); }
  function entryFor(id) {
    for (const [key, entry] of usage) {
      const account = findAccount(key);
      if (!account || entry.identity !== identity(account)) discard(key);
    }
    if (!findAccount(id)) return null;
    if (!usage.has(id)) usage.set(id, {id, identity:identity(findAccount(id)), data:null, at:0, revision:-1, pending:null});
    return usage.get(id);
  }
  function ownsView(entry) {
    return current?.entry === entry && $('account_usage') === current.node && usage.get(entry.id) === entry && entry.identity === identity(findAccount(entry.id));
  }
  function paintUsage(entry) {
    if (ownsView(entry) && entry.data) current.node.innerHTML = serviceUsage.render(entry.data);
  }
  function readUsage(entry) {
    if (entry.pending) return entry.pending;
    const startedRevision = revision;
    entry.progress=null;
    if(ownsView(entry))serviceUsage.loading(current.node,null,entry.data);
    entry.controller = new AbortController();
    entry.pending = (async () => {
      let succeeded = false;
      try {
        const data = await api('/api/usage?lifetime=true&account_id='+encodeURIComponent(entry.id), {signal:entry.controller.signal,onProgress:progress=>{entry.progress=progress;if(ownsView(entry))serviceUsage.loading(current.node,progress,entry.data);}});
        if (usage.get(entry.id) !== entry || entry.identity !== identity(findAccount(entry.id))) return;
        entry.data = {groups:data.groups, first_record_at:data.first_record_at};
        entry.at = Date.now(); entry.revision = startedRevision; succeeded = true;
        paintUsage(entry);
      } catch (error) {
        if ([401,403,404].includes(error.status)) entry.data = null;
        if (ownsView(entry)) {
          serviceUsage.failed(current.node,error,()=>void readUsage(entry),entry.data);
        }
      } finally {
        entry.pending = null;
        if (succeeded && ownsView(entry) && startedRevision !== revision) void readUsage(entry);
      }
    })();
    return entry.pending;
  }
  function showUsage() {
    if (!current || $('account_usage') !== current.node) return;
    const entry = entryFor(current.id);
    if (!entry) return;
    if (current.entry !== entry) {
      serviceUsage.loading(current.node,entry.progress);
      current.entry = entry;
      paintUsage(entry);
    }
    if (!entry.data || entry.revision !== revision || Date.now() - entry.at >= maxAge) return readUsage(entry);
  }
  function refreshAccountDetailsUsage() { revision++; return showUsage(); }
  function reset() { for (const id of usage.keys()) discard(id); }
  async function openAccountDetails(id, navigation = {}) {
    const config = draftFor(() => openAccountDetails(id, navigation));
    const {native_account, accounts} = config.snapshot;
    const account = native_account?.id === id ? native_account : accounts.find(account => account.id === id);
    if (!account) return false;
    services.open(id, 'account', 'details', renderInfo(account), '', null, navigation);
    current = {id, node:$('account_usage'), config, navigation};
    await showUsage();
  }
  async function saveAccountAlias(element) {
    const view = current, candidate = view.config.copy(), account = candidate.accounts.find(item => item.id === view.id);
    if (!account) return;
    const node = $('account_alias'), submitted = node.value, name = submitted.trim();
    if (!name) { $('modal_status').textContent = tr("services.enter_a_name"); return; }
    account.name = name; element.disabled = true;
    try {
      await view.config.save(tr("services.name_saved"), candidate);
      if (current === view) {
        view.config = draftFor(() => openAccountDetails(view.id, view.navigation));
        if (node.value === submitted) node.value = view.config.snapshot.accounts.find(item => item.id === view.id)?.name ?? name;
        services.mount({id:view.id, kind:'account', active:'details'});
        element.innerHTML = uiIcon('check');
      }
    }
    catch (error) { if ($('account_alias') === node) $('modal_status').textContent = error.message; }
    finally { element.disabled = false; }
  }
  async function remove(id, button) {
    const account=findAccount(id);
    if(!account || account.native || removing.has(id) || !confirmRemoval(tr("services.remove_account", {name:account.name || id})))return;
    const owner=current, label=button?.textContent;
    removing.add(id);
    if(button){button.disabled=true;button.textContent=tr("services.removing");}
    try {
      await api('/api/accounts/'+encodeURIComponent(id),{method:'DELETE'});
      discard(id);
      await onRemoved();
      if(current===owner && owner?.id===id)closeModal();
      notice(tr("services.account_removed"));
      void syncSavedCatalog();
    } catch(error) {notice(error.message,true);}
    finally {
      removing.delete(id);
      if(button?.isConnected){button.disabled=false;button.textContent=label;}
    }
  }
  return {open:openAccountDetails, refresh:refreshAccountDetailsUsage, sync:showUsage, reset, saveAlias:saveAccountAlias, remove, stop};
}
