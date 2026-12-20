function sameSetting(left, right) {
  if (left === right) return true;
  if (!left || !right || typeof left !== 'object' || typeof right !== 'object') return false;
  if (Array.isArray(left) !== Array.isArray(right)) return false;
  const keys = Object.keys(left);
  return keys.length === Object.keys(right).length &&
    keys.every(key => Object.hasOwn(right, key) && sameSetting(left[key], right[key]));
}
function draftChanges(snapshot, candidate) {
  const tables = ['accounts', 'providers', 'models'];
  const dictionaries = ['catalog_presentations', 'catalog_family_presentations',
    'ultra_reasoning_efforts', 'pricing_aliases', 'native_model_context_windows'];
  const changes = {};
  for (const [key, value] of Object.entries(candidate)) {
    const before = snapshot[key];
    const table = tables.includes(key);
    if (!table && !dictionaries.includes(key)) {
      if (!sameSetting(before, value)) changes[key] = true;
      continue;
    }
    const entries = data => table ? data.map(row => [row.id, row]) : Object.entries(data || {});
    const previous = new Map(entries(before));
    const edits = Object.create(null);
    for (const [id, row] of entries(value)) {
      if (!previous.has(id)) edits[id] = 'add';
      else if (!sameSetting(previous.get(id), row)) edits[id] = 'edit';
      previous.delete(id);
    }
    for (const id of previous.keys()) edits[id] = 'remove';
    if (Object.keys(edits).length) changes[key] = edits;
  }
  return changes;
}

function draftFor(rebuild, source = state) {
  const snapshot = structuredClone(source);
  const {instance, revision} = snapshot;
  return {
    snapshot,
    copy:() => structuredClone(snapshot),
    async save(message, candidate, {current, reopen = rebuild} = {}) {
      const view = modalNavigation;
      const visible = current ?? (() => modalNavigation === view);
      try {
        const draft_changes = draftChanges(snapshot, candidate);
        await refreshConfiguration({method:'POST', body:JSON.stringify({...candidate, instance, revision, draft_changes})});
      } catch (error) {
        if (error.payload?.error?.code !== 'config_revision_conflict') throw error;
        try { await refreshConfiguration(); }
        catch (refreshError) {
          throw new Error(tr('core.config_revision_conflict_refresh_failed', {error:refreshError.message}), {cause:error});
        }
        const conflict = tr('core.config_revision_conflict');
        if (visible() && reopen) {
          if (await reopen() === false) {
            closeModal();
            notice(tr('core.config_object_removed'), true);
          } else $('modal_status').textContent = conflict;
        }
        throw new Error(conflict, {cause:error});
      }
      if (message) notice(message);
      void syncSavedCatalog();
    }
  };
}
