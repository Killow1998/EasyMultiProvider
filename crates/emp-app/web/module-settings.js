function createModuleSettings({api, openModal, notice, $, esc, tr, icon, getLanguage, onChange, onCommitted, openPanel}) {
  let rows = null, migrationAllowed = false;
  let aeroRemovedPairs = [];
  let offers = new Map(), updateCheck, checkedAt = 0;
  let statusRequest = 0, appliedStatus = 0;
  const transfers = new Map();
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
    const statusChanged = $('emp_modules') && data.modules.some(row => !transfers.has(row.id) && (
      waitingForMigration(row) !== waitingForMigration(rowFor(row.id)) || missingFiles(row) !== missingFiles(rowFor(row.id))));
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

  function changeModule(payload) {
    return api('/api/modules', {method:'POST', body:JSON.stringify(payload)});
  }

  function visibleRow(id) {
    return $('emp_modules')?.querySelector(`[data-module-row="${CSS.escape(id)}"]`);
  }

  function renderTransfer(id, transfer) {
    const row = visibleRow(id);
    if (!row) return;
    row.querySelectorAll('.module-actions button').forEach(button => button.disabled = true);
    const meter = row.querySelector('.module-progress');
    meter.hidden = false;
    if (transfer.download) {
      renderDownloadProgress(meter, transfer.download, tr, row);
      return;
    }
    if (transfer.installing) row.style.setProperty('--received', '100%');
    meter.setAttribute('role', 'status');
    meter.removeAttribute('aria-label');
    meter.removeAttribute('aria-valuenow');
    meter.removeAttribute('aria-valuetext');
    const message = tr(transfer.installing ? 'modules.installing' : 'modules.working');
    if (meter.textContent !== message) meter.textContent = message;
  }

  async function transferModule(payload, onStart) {
    const {id, action} = payload;
    if (transfers.has(id)) return;
    const transfer = {download:null, installing:false};
    transfers.set(id, transfer);
    let timer;
    async function readProgress() {
      const info = await api('/api/updates').catch(() => null);
      if (transfers.get(id) !== transfer) return;
      if (info) {
        const download = info.downloads?.[id];
        transfer.installing = !download && Boolean(transfer.download || transfer.installing);
        transfer.download = download;
        renderTransfer(id, transfer);
      }
      timer = setTimeout(readProgress, 500);
    }
    try {
      if (onStart) onStart();
      else {
        $('modal_status').textContent = '';
        renderTransfer(id, transfer);
      }
      timer = setTimeout(readProgress, 250);
      await changeModule(payload);
      if (action === 'update') offers.delete(id);
      await committed(rowFor(id), action);
      if ($('emp_modules')) void checkHint();
    } catch (error) {
      const changed = error.payload?.error?.code === 'module_update_changed';
      if (changed) offers.delete(id);
      const message = changed ? tr('modules.update_changed') : moduleError(error);
      if ($('emp_modules')) $('modal_status').textContent = message;
      else notice(message, true);
    } finally {
      clearTimeout(timer);
      transfers.delete(id);
      const row = visibleRow(id);
      if (row) {
        const focusInfo = row.contains(document.activeElement);
        row.outerHTML = moduleRowHtml(rowFor(id));
        if (focusInfo) visibleRow(id).querySelector('[data-module-info]').focus({preventScroll:true});
      }
      renderUpdateHints();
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
    openModal(title, `<div class="module-update">
      <div class="module-description"><p>${repair ? '' : current + ' → '}<strong>${esc(offer.latest_version)}</strong></p></div></div>
      <div class="update-notes"><h3>${tr('transfers.what_changed')}</h3><div class="update-notes-content" id="module_release_notes"></div></div>`,
      tr(repair ? 'modules.reinstall' : 'modules.install_update'),
      () => transferModule({id,action:'update',revision:offer.revision}, () => {
        open();
        visibleRow(id).scrollIntoView({block:'nearest'});
      }), null, navigation);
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

  function moduleRowHtml(row) {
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
        ${status ? `<div class="setting-help">${status}</div>` : ''}
        <div class="module-progress" hidden></div></div>
      <div class="module-actions">
        ${actionButton(action(installAction), installAction === 'uninstall' ? 'trash' : 'download', installText, !removeBlocked, removeBlocked ? tr('modules.disable_to_remove') : installText)}
        ${actionButton(action(toggleAction), row.enabled ? 'pause' : 'play', tr('modules.' + toggleAction), installed && !row.draining)}
        ${actionButton(action('check_updates'), 'refresh', tr('modules.check_updates'), installed && !row.draining)}
        ${actionButton(`data-module-options="${id}"`, 'settings', tr('modules.configure', {name}), row.ui.panel?.settings)}
      </div></div>`;
  }

  function open() {
    const aeroNotice = aeroRemovedPairs.length ? `<section id="aero_removed_pairs" role="status">
      <p>${esc(tr('modules.aero_removed_pairs'))}</p>
      <ul>${aeroRemovedPairs.map(name => `<li>${esc(name)}</li>`).join('')}</ul>
      <button type="button" class="secondary" id="aero_removed_pairs_dismiss">${esc(tr('modules.aero_dismiss_removed_pairs'))}</button>
    </section>` : '';
    openModal(tr('modules.modules'), `${aeroNotice}<div class="settings-list" id="emp_modules">${rows.map(moduleRowHtml).join('')}</div>`, '', null, null, {reopen:open});
    const form = $('emp_modules');
    for (const [id, transfer] of transfers) renderTransfer(id, transfer);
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
    form.onclick = async event => {
      const button = event.target.closest('button');
      if (!button || button.matches(':disabled')) return;
      const {moduleInfo, moduleOptions, moduleId:id, moduleAction:action} = button.dataset;
      if (moduleInfo) return openInfo(moduleInfo, open);
      if (moduleOptions) {
        button.disabled = true;
        try { await openOptions(moduleOptions, open); }
        catch (error) { if (form.isConnected) notice(error.message, true); }
        finally { button.disabled = false; }
        return;
      }
      if (action === 'check_updates') return openUpdates(id);
      if (action === 'install') return transferModule({id,action});
      if (action !== 'uninstall') return toggleModule(form, button, id, action);
      const row = rowFor(id);
      const copy = row.ui.uninstall_impact === 'signs_out_and_removes_synced_credentials'
        ? 'modules.uninstall_team_removes_credentials' : 'modules.uninstall_keeps_data';
      openModal(tr('modules.uninstall') + ' · ' + moduleText(id),
        `<p>${tr(copy)}</p>`, tr('modules.uninstall'), async () => {
          const owner = $('modal_body').firstElementChild;
          await changeModule({id,action});
          await committed(row, 'uninstall');
          if (owner.isConnected) open();
        }, null, {back:open});
    };
  }
  async function toggleModule(form, button, id, action) {
    const controls = button.parentElement.querySelectorAll('button:not(:disabled)');
    controls.forEach(control => control.disabled = true);
    modalProgress(tr('modules.working'));
    try {
      await changeModule({id,action});
      await committed(rowFor(id), action);
      if (form.isConnected) open();
    } catch (error) {
      if (form.isConnected) $('modal_status').textContent = moduleError(error);
    } finally {
      controls.forEach(control => control.disabled = false);
      if (form.isConnected) updateControls();
    }
  }
  function updateControls() {
    $('emp_modules')?.querySelectorAll('[data-module-options]').forEach(button => {
      const id = button.dataset.moduleOptions;
      button.disabled = transfers.has(id) || !configurable(id);
    });
  }
  return {rowFor, active, configurable, openOptions, editModel, renderEntries, migrationAllowed:() => migrationAllowed, refresh, openFresh, updateControls, checkHint, renderUpdateHints};
}
