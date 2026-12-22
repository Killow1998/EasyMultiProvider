function createModuleSettings({api, openModal, notice, $, esc, tr, icon, getLanguage, onChange, onCommitted, openPanel}) {
  let rows = null, migrationAllowed = false;
  let aeroRemovedPairs = [];
  let offers = new Map(), updateCheck, checkedAt = 0;
  let statusRequest = 0, appliedStatus = 0;
  const rowFor = id => rows?.find(row => row.id === id);
  const waitingForMigration = row => row?.error === 'module_migration_pending';
  const missingFiles = row => row?.error === 'module_artifact_missing';
  const moduleError = error => {
    switch (error.payload?.error?.code) {
    case 'incompatible_module': return tr('modules.incompatible_version');
    case 'module_artifact_missing': return tr('modules.artifact_missing');
    default: return error.message;
    }
  };
  const moduleText = (id, suffix = '') => tr(rowFor(id).ui.copy_key + suffix);
  const active = id => rowFor(id)?.active === true;
  const configurable = id => rowFor(id)?.ui.panel?.settings === true;
  const offerFor = id => {
    const offer = offers.get(id);
    const row = rowFor(id);
    return offer && offer.current_version === (row?.api3_version ?? row?.installed_version) ? offer : null;
  };

  function renderUpdateHints() {
    const available = rows?.some(row => offerFor(row.id));
    const entry = $('modules_open');
    entry.classList.toggle('has-update', Boolean(available));
    entry.title = entry.ariaLabel = tr(available ? 'modules.updates_available' : 'modules.modules');
    for (const button of document.querySelectorAll('[data-module-action="check_updates"]')) {
      const offer = offerFor(button.dataset.moduleId);
      button.classList.toggle('has-update', Boolean(offer));
      button.title = button.ariaLabel = offer
        ? tr('modules.update_available', {version:offer.latest_version}) : tr('modules.check_updates');
    }
  }

  function checkUpdates(force = false) {
    if (updateCheck) return updateCheck;
    if (!force && Date.now() - checkedAt < 6 * 60 * 60 * 1000) return;
    checkedAt = Date.now();
    updateCheck = api('/api/modules', {method:'POST', body:JSON.stringify({action:'check_updates'})})
      .then(data => {
        offers = new Map(data.updates.map(offer => [offer.id, offer]));
        renderUpdateHints();
      }).finally(() => {updateCheck = null;});
    return updateCheck;
  }

  async function checkHint() { await checkUpdates()?.catch(() => {}); }

  async function openOptions(id, back) {
    const row = rowFor(id);
    if (!row?.ui?.panel?.settings) throw new Error(tr('modules.module_unavailable'));
    await openPanel(row, 'settings', back);
  }

  function editModel(id, modelId) {
    const row = rowFor(id);
    if (!row?.ui?.model_editor) return false;
    openPanel(row, 'catalog', undefined, {modelId}).catch(error => notice(error.message, true));
    return true;
  }

  function renderEntries() {
    document.querySelectorAll('[data-module-slot]').forEach(slot => {
      const entries = (rows || []).filter(row => row.ui?.panel && row.ui.toolbar?.slot === slot.dataset.moduleSlot);
      const labels = entries.map(row => tr(row.ui.toolbar.label));
      const signature = JSON.stringify(entries.map((row,index) => [row.id, labels[index]]));
      if (signature === slot.dataset.moduleEntries) return;
      slot.dataset.moduleEntries = signature;
      for (const previous of slot.parentElement.querySelectorAll('[data-module-entry]')) {
        if (previous.dataset.moduleEntry === slot.dataset.moduleSlot) previous.remove();
      }
      slot.before(...entries.map((row,index) => {
        const entry = row.ui.toolbar, button = document.createElement('button');
        button.id = entry.id;
        button.type = 'button';
        button.className = 'secondary';
        button.dataset.moduleEntry = entry.slot;
        button.dataset.icon = entry.icon;
        button.textContent = labels[index];
        button.onclick = () => openPanel(rowFor(row.id), 'toolbar').catch(error => notice(error.message, true));
        return button;
      }));
    });
  }

  async function refresh() {
    const request = ++statusRequest;
    const data = await api('/api/modules');
    if (request < appliedStatus) return;
    appliedStatus = request;
    const repaired = data.modules.filter(row => missingFiles(rowFor(row.id)) && !missingFiles(row));
    for (const row of repaired) offers.delete(row.id);
    const statusChanged = $('emp_modules') && data.modules.some(row =>
      waitingForMigration(row) !== waitingForMigration(rowFor(row.id)) || missingFiles(row) !== missingFiles(rowFor(row.id)));
    const noticeChanged = $('emp_modules') && Boolean(data.aero_removed_pairs?.length) !== Boolean(aeroRemovedPairs.length);
    if (rows && data.modules.some(row => row.installed_version && !rowFor(row.id)?.installed_version)) checkedAt = 0;
    rows = data.modules;
    aeroRemovedPairs = data.aero_removed_pairs ?? [];
    migrationAllowed = data.migration_allowed !== false;
    updateControls();
    onChange(rows);
    renderUpdateHints();
    if (statusChanged || noticeChanged) void open();
  }

  function committed(row, action) {
    return Promise.all([refresh(), onCommitted(row.ui, action)]);
  }

  async function changeModule(payload, row) {
    const request = api('/api/modules', {method:'POST', body:JSON.stringify(payload)});
    if (!['install','update'].includes(payload.action)) return request;
    const meter = document.createElement('div');
    meter.className = 'module-progress';
    meter.textContent = tr('modules.working');
    row.querySelector('.module-description').append(meter);
    let timer;
    async function readProgress() {
      if (!meter.isConnected) return;
      const info = await api('/api/updates').catch(() => null);
      if (!meter.isConnected) return;
      const download = info?.downloads?.[payload.id];
      if (download) {
        renderDownloadProgress(meter, download, tr, row);
      } else if (info && meter.firstElementChild) {
        row.style.setProperty('--received', '100%');
        meter.removeAttribute('role');
        meter.removeAttribute('aria-label');
        meter.removeAttribute('aria-valuenow');
        meter.removeAttribute('aria-valuetext');
        meter.textContent = tr('modules.installing');
      }
      timer = setTimeout(readProgress, 500);
    }
    timer = setTimeout(readProgress, 250);
    try { return await request; }
    finally {
      clearTimeout(timer);
      meter.remove();
      row.style.removeProperty('--received');
    }
  }

  async function openUpdates(id) {
    const title = tr('modules.check_updates') + ' · ' + moduleText(id);
    const navigation = {back:open};
    let offer = offerFor(id);
    if (!offer) {
      openModal(title, `<p role="status">${tr('transfers.checking')}</p>`, '', null, null, navigation);
      const owner = $('modal_body').firstElementChild;
      try { await checkUpdates(true); }
      catch (_) {
        if (owner.isConnected) owner.textContent = tr('modules.update_check_failed');
        return;
      }
      if (!owner.isConnected) return;
      offer = offerFor(id);
    }
    const row = rowFor(id);
    const repair = missingFiles(row);
    const current = esc(offer?.current_version ?? row.installed_version);
    if (!offer) {
      openModal(title, `<p class="muted">${current}</p><p>${tr(repair ? 'modules.no_installable_version' : 'modules.up_to_date')}</p>`, '', null, null, navigation);
      return;
    }
    const notes = releaseHistoryText(offer, getLanguage(), tr) || offer.release_notes.trim() || tr('modules.no_release_notes');
    openModal(title, `<div id="module_update" class="module-update">
      <div class="module-description"><p>${repair ? '' : current + ' → '}<strong>${esc(offer.latest_version)}</strong></p></div></div>
      <div class="update-notes"><h3>${tr('transfers.what_changed')}</h3><div class="update-notes-content" id="module_release_notes"></div></div>`,
      tr(repair ? 'modules.reinstall' : 'modules.install_update'), async () => {
        const owner = $('module_release_notes');
        try {
          await changeModule({id,action:'update',revision:offer.revision}, $('module_update'));
          offers.delete(id);
          renderUpdateHints();
          await committed(rowFor(id), 'update');
        } catch (error) {
          if (error.payload?.error?.code !== 'module_update_changed') throw new Error(moduleError(error));
          offers.delete(id);
          renderUpdateHints();
          throw new Error(tr('modules.update_changed'));
        }
        if (owner.isConnected) open();
      }, null, navigation);
    renderReleaseNotes($('module_release_notes'), notes);
  }

  function actionButton(attributes, glyph, label, enabled, hint = label) {
    return `<button type="button" class="secondary icon-only" ${attributes} ${enabled ? '' : 'disabled'} aria-label="${esc(label)}" title="${esc(hint)}">${icon(glyph)}</button>`;
  }

  function openInfo(id, back) {
    openModal(moduleText(id), `<p>${esc(moduleText(id, '_summary'))}</p>
      <p>${esc(moduleText(id, '_details'))}</p>`, '', null, null, {back, reopen:() => openInfo(id, back)});
  }

  async function openFresh() {
    openModal(tr('modules.modules'), `<p role="status">${tr('transfers.checking')}</p>`);
    const owner = $('modal_body').firstElementChild;
    try { await refresh(); }
    catch (error) {
      if (owner.isConnected) owner.textContent = error.message;
      return;
    }
    if (owner.isConnected) open();
  }

  function open() {
    const aeroNotice = aeroRemovedPairs.length ? `<section id="aero_removed_pairs" role="status">
      <p>${esc(tr('modules.aero_removed_pairs'))}</p>
      <ul>${aeroRemovedPairs.map(name => `<li>${esc(name)}</li>`).join('')}</ul>
      <button type="button" class="secondary" id="aero_removed_pairs_dismiss">${esc(tr('modules.aero_dismiss_removed_pairs'))}</button>
    </section>` : '';
    openModal(tr('modules.modules'), `${aeroNotice}<div class="settings-list" id="emp_modules">${rows.map(row => {
      const installed = Boolean(row.installed_version);
      const waiting = waitingForMigration(row);
      const repair = installed && row.enabled && row.error && !waiting;
      const installAction = !installed || repair ? 'install' : 'uninstall';
      const installLabel = !installed ? 'install' : repair ? 'reinstall' : 'uninstall';
      const toggleAction = row.enabled ? 'disable' : 'enable';
      const removeBlocked = installAction === 'uninstall' && (row.enabled || row.active || row.draining);
      const status = row.draining ? tr('modules.draining') : row.restart_required ? tr('modules.restart_emp_to_apply')
        : waiting ? tr('modules.migration_pending')
        : missingFiles(row) ? tr(row.active ? 'modules.artifact_missing_active' : 'modules.artifact_missing')
        : row.error === 'module_update_rolled_back' ? tr('modules.update_rolled_back')
        : row.error ? tr('modules.module_unavailable') : '';
      const name = moduleText(row.id);
      const info = esc(tr('modules.view_info', {name}));
      const id = esc(row.id);
      const action = kind => `data-module-id="${id}" data-module-action="${kind}"`;
      const installText = tr('modules.' + installLabel);
      return `<div class="setting-row module-row" data-module-row="${id}">
        <div class="module-identity"><span class="module-icon" ${row.active ? `data-active role="img" aria-label="${esc(tr('modules.enabled'))}"` : 'aria-hidden="true"'}>${icon(row.ui.icon)}</span>
          <div><strong>${esc(name)}</strong><div class="module-version">${esc(row.installed_version ?? '')}</div></div></div>
        <div class="module-description">
          <p>${esc(moduleText(row.id, '_summary'))}</p><button type="button" class="shadow-help" data-module-info="${id}" aria-label="${info}" title="${info}">?</button>
          ${status ? `<div class="setting-help">${status}</div>` : ''}</div>
        <div class="module-actions">
          ${actionButton(action(installAction), installAction === 'uninstall' ? 'trash' : 'download', installText, !removeBlocked, removeBlocked ? tr('modules.disable_to_remove') : installText)}
          ${actionButton(action(toggleAction), row.enabled ? 'pause' : 'play', tr('modules.' + toggleAction), installed && !row.draining)}
          ${actionButton(action('check_updates'), 'refresh', tr('modules.check_updates'), installed && !row.draining)}
          ${actionButton(`data-module-options="${id}"`, 'settings', tr('modules.configure', {name}), row.ui.panel?.settings)}
        </div></div>`;
    }).join('')}</div>`, '', null, null, {reopen:open});
    const form = $('emp_modules');
    const dismiss = $('aero_removed_pairs_dismiss');
    if (dismiss) dismiss.onclick = async () => {
      dismiss.disabled = true;
      try {
        await api('/api/modules/aero-pair-notice', {method:'POST', body:'{}'});
        await refresh();
      } catch (error) {
        if (form.isConnected) notice(error.message, true);
      } finally {
        dismiss.disabled = false;
      }
    };
    renderUpdateHints();
    void checkHint();
    if (rows.some(row => row.draining)) {
      const checkDrain = async () => {
        if (!form.isConnected) return;
        try {
          await refresh();
          if (!form.isConnected) return;
          if (rows.some(row => row.draining)) setTimeout(checkDrain, 1000);
          else open();
        } catch (error) {
          if (form.isConnected) notice(error.message, true);
        }
      };
      setTimeout(checkDrain, 1000);
    }
    form.querySelectorAll('[data-module-info]').forEach(button => {
      button.onclick = () => openInfo(button.dataset.moduleInfo, open);
    });
    form.querySelectorAll('[data-module-options]').forEach(button => {
      button.onclick = async () => {
        button.disabled = true;
        try { await openOptions(button.dataset.moduleOptions, open); }
        catch (error) { if (form.isConnected) notice(error.message, true); }
        finally { button.disabled = false; }
      };
    });
    const change = async button => {
      const actions = button.parentElement.querySelectorAll('button:not(:disabled)');
      actions.forEach(control => control.disabled = true);
      if (button.dataset.moduleAction === 'install') $('modal_status').textContent = '';
      else modalProgress(tr('modules.working'));
      try {
        await changeModule({id:button.dataset.moduleId, action:button.dataset.moduleAction}, button.closest('.module-row'));
        await committed(rowFor(button.dataset.moduleId), button.dataset.moduleAction);
        if (form.isConnected) open();
      } catch (error) {
        if (form.isConnected) $('modal_status').textContent = moduleError(error);
      } finally {
        actions.forEach(control => control.disabled = false);
        if (form.isConnected) updateControls();
      }
    };
    form.querySelectorAll('[data-module-action]').forEach(button => button.onclick = () => {
      if (button.dataset.moduleAction === 'check_updates') return openUpdates(button.dataset.moduleId);
      if (button.dataset.moduleAction !== 'uninstall') return change(button);
      const row = rowFor(button.dataset.moduleId);
      const copy = row.ui.uninstall_impact === 'signs_out_and_removes_synced_credentials'
        ? 'modules.uninstall_team_removes_credentials' : 'modules.uninstall_keeps_data';
      openModal(tr('modules.uninstall') + ' · ' + moduleText(row.id),
        `<p>${tr(copy)}</p>`, tr('modules.uninstall'), async () => {
          const owner = $('modal_body').firstElementChild;
          await api('/api/modules', {method:'POST',body:JSON.stringify({id:button.dataset.moduleId,action:'uninstall'})});
          await committed(row, 'uninstall');
          if (owner.isConnected) open();
        }, null, {back:open});
    });
  }
  function updateControls() {
    $('emp_modules')?.querySelectorAll('[data-module-options]').forEach(button => {
      button.disabled = !configurable(button.dataset.moduleOptions);
    });
  }
  return {rowFor, active, configurable, openOptions, editModel, renderEntries, migrationAllowed:() => migrationAllowed, refresh, openFresh, updateControls, checkHint};
}
