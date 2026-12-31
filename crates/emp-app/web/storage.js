function createStorage({api, openModal, $, esc, tr, copyText, notice, language}) {
  const groups = {
    executable:['program'],
    activity:['usage', 'usage_sidecars', 'quota'],
    media:['images'],
    records:['diagnostics', 'history_repair', 'feedback'],
    app_data:['modules', 'configuration', 'integration', 'guide', 'other'],
  };

  function size(bytes) {
    if (!Number.isFinite(bytes)) return '—';
    const units = ['B', 'KiB', 'MiB', 'GiB', 'TiB', 'PiB'];
    let unit = 0;
    while (bytes >= 1024 && unit < units.length - 1) {
      bytes /= 1024;
      unit++;
    }
    return new Intl.NumberFormat(language(), {maximumFractionDigits:unit ? 1 : 0}).format(bytes) + ' ' + units[unit];
  }

  function breakdown(categories) {
    return Object.entries(groups).map(([group, keys]) => {
      const items = keys.filter(key => Number.isFinite(categories[key]?.bytes)).map(key => [key, categories[key]]);
      return {group, items, bytes:items.reduce((sum, [, stat]) => sum + stat.bytes, 0)};
    }).filter(entry => entry.items.length);
  }

  function overview(inventory, entries) {
    const total = inventory.total?.bytes;
    const listed = entries.reduce((sum, entry) => sum + entry.bytes, 0);
    const legend = total > listed ? [...entries, {group:'unlisted', bytes:total - listed}] : entries;
    const segments = total > 0 && listed <= total
      ? legend.filter(entry => entry.bytes > 0).map(({group, bytes}) =>
        `<span data-storage-group="${group}" style="width:${bytes / total * 100}%"></span>`).join('')
      : '';
    return `<div class="storage-bar" aria-hidden="true">${segments}</div>
      ${legend.length ? `<ul class="storage-legend" role="list">${legend.map(({group, bytes}) => `<li data-storage-group="${group}">
        <span class="storage-swatch" aria-hidden="true"></span>
        <span>${tr('storage.group_' + group)}</span><strong>${size(bytes)}</strong>
      </li>`).join('')}</ul>` : ''}
      ${total === 0 ? `<p class="storage-note">${tr('storage.empty')}</p>` : ''}
      <p class="storage-note">${tr('storage.units_help')}</p>
      ${inventory.partial || inventory.skipped ? `<p class="storage-note storage-warning">${tr('storage.partial')}</p>` : ''}`;
  }

  function details(entries, expanded) {
    if (!entries.length) return '';
    const number = new Intl.NumberFormat(language());
    return `<details class="storage-details"${expanded ? ' open' : ''}>
      <summary>${tr('storage.breakdown')}</summary>
      <div class="storage-breakdown">${entries.map(({group, items}) => `<div data-storage-group="${group}">
        <h4><span class="storage-swatch" aria-hidden="true"></span>${tr('storage.group_' + group)}</h4>
        <dl>${items.map(([key, stat]) => `<div>
          <dt>${tr('storage.' + key)}</dt>
          <dd>${Number.isFinite(stat.files) ? `<span>${tr(stat.files === 1 ? 'storage.file_count_one' : 'storage.file_count', {count:number.format(stat.files)})}</span>` : ''}
            <strong>${size(stat.bytes)}</strong></dd>
        </div>`).join('')}</dl>
      </div>`).join('')}</div>
    </details>`;
  }

  function commandAvailable(data) {
    return Boolean(data.config && data.codex_home);
  }

  function maintenance(inventory, uninstall) {
    const cleanable = inventory.cleanable || {};
    const categories = inventory.categories || {};
    const cleanups = [
      ['previous_logs', cleanable.previous_logs?.files],
      ['tutorial_cache', cleanable.tutorial_cache?.files],
      ['history_repair_backups', categories.history_repair?.files],
    ];
    const buttons = cleanups.filter(([, files]) => files > 0).map(([category]) =>
      `<button type="button" class="secondary" data-storage-clean="${category}">${tr('storage.' + category)}</button>`);
    if (commandAvailable(uninstall)) {
      if (categories.usage) buttons.push(`<button type="button" class="secondary" data-storage-compact>${tr('storage.compact_ledger')}</button>`);
      buttons.push(`<button type="button" class="secondary" data-storage-uninstall>${tr('storage.uninstall')}</button>`);
    }
    if (!buttons.length) return '';
    return `<div class="storage-block">
      <h3>${tr('storage.maintenance')}</h3>
      <div class="storage-actions">${buttons.join('')}</div>
    </div>`;
  }

  function dataDirectory({config, platform}) {
    if (!config) return '';
    const slash = config.lastIndexOf('/');
    const separator = platform === 'windows' ? Math.max(slash, config.lastIndexOf('\\')) : slash;
    if (separator < 0) return '';
    const parent = config.slice(0, separator);
    if (!parent || (platform === 'windows' && /^[A-Za-z]:$/.test(parent))) return config.slice(0, separator + 1);
    return parent;
  }

  function locations(data, categories) {
    const paths = [
      ['data_directory', dataDirectory(data)],
      ['codex_home', (categories.integration || categories.history_repair) && data.codex_home],
    ].filter(([, path]) => path);
    if (!paths.length) return '';
    return `<div class="storage-block">
      <h3>${tr('storage.locations')}</h3>
      <div class="storage-locations">${paths.map(([key, path]) => {
        const name = tr('storage.' + key);
        return `<div class="storage-location">
          <div><div class="storage-location-label">${name}</div><code>${esc(path)}</code></div>
          <button type="button" class="secondary" data-icon="copy" data-storage-path="${esc(path)}"
            aria-label="${esc(tr('storage.copy_named_path', {name}))}">${tr('storage.copy_path')}</button>
        </div>`;
      }).join('')}</div>
    </div>`;
  }

  function open(back) {
    let expanded = false;
    const reopen = () => {
      openModal(tr('storage.title'), `<div class="storage-view" data-storage-view>
        <div class="storage-overview">
          <div class="storage-overview-head">
            <div><h3>${tr('storage.total')}</h3><strong data-storage-total aria-live="polite">—</strong></div>
            <button type="button" class="secondary" data-icon="refresh" data-storage-refresh>${tr('storage.refresh')}</button>
          </div>
          <p class="storage-message" role="status"></p>
          <p class="storage-message storage-error" role="alert"></p>
          <div data-storage-overview></div>
        </div>
        <div data-storage-content></div>
      </div>`, '', null, null, {back,reopen});

      const view = $('modal_body').firstElementChild;
      const button = view.querySelector('[data-storage-refresh]');
      const status = view.querySelector('[role="status"]');
      const errorMessage = view.querySelector('[role="alert"]');
      const chart = view.querySelector('[data-storage-overview]');
      const content = view.querySelector('[data-storage-content]');
      const refresh = async () => {
        if (button.hasAttribute('aria-disabled')) return;
        button.setAttribute('aria-disabled', 'true');
        status.textContent = tr('storage.loading');
        errorMessage.textContent = '';
        let data;
        try { data = await api('/api/storage'); }
        catch (error) { errorMessage.textContent = error.message; }
        finally {
          button.removeAttribute('aria-disabled');
          status.textContent = '';
        }
        if (!view.isConnected || !data) return;
        const {inventory = {}, uninstall = {}} = data;
        const categories = inventory.categories || {};
        const entries = breakdown(categories);
        view.querySelector('[data-storage-total]').textContent = size(inventory.total?.bytes);
        chart.innerHTML = overview(inventory, entries);
        content.innerHTML = details(entries, expanded) + locations(uninstall, categories) + maintenance(inventory, uninstall);

        const disclosure = content.querySelector('details');
        if (disclosure) disclosure.ontoggle = () => { expanded = disclosure.open; };
        const compact = content.querySelector('[data-storage-compact]');
        if (compact) compact.onclick = () => showCompaction(uninstall, reopen);
        const uninstallButton = content.querySelector('[data-storage-uninstall]');
        if (uninstallButton) uninstallButton.onclick = () => showUninstall(uninstall, reopen);
        for (const clean of content.querySelectorAll('[data-storage-clean]')) {
          clean.onclick = () => confirmClean(clean.dataset.storageClean, reopen);
        }
        for (const copy of content.querySelectorAll('[data-storage-path]')) {
          copy.onclick = () => copyText(copy.dataset.storagePath, tr('storage.path_copied'));
        }
      };
      button.onclick = refresh;
      return refresh();
    };

    return reopen();
  }

  function confirmClean(category, back) {
    openModal(tr('storage.' + category), `<p>${tr('storage.' + category + '_info')}</p>`,
    tr('storage.clean'), async () => {
      const view = $('modal_body').firstElementChild;
      const {removed, retained} = await api('/api/storage/clean', {
        method:'POST', body:JSON.stringify({category,confirm:true}),
      });
      if (!view.isConnected) return;
      await back();
      const message = tr(removed.files === 1 ? 'storage.cleaned_one' : 'storage.cleaned', {files:removed.files, size:size(removed.bytes)});
      notice(retained ? message + ' · ' + tr('storage.retained', {count:retained}) : message);
    }, null, {back, tone:'danger'});
  }

  function command(data, subcommand) {
    const windows = data.platform === 'windows';
    const quote = value => windows
      ? "'" + value.replaceAll("'", "''") + "'"
      : "'" + value.replaceAll("'", "'\\''") + "'";
    const prefix = windows
      ? '$env:CODEX_HOME = ' + quote(data.codex_home) + '; '
      : 'CODEX_HOME=' + quote(data.codex_home) + ' ';
    const executable = data.executable ? quote(data.executable) : 'EMP';
    return prefix + (windows ? '& ' : '') + executable + ' ' + subcommand + ' --config ' + quote(data.config);
  }

  function showCompaction(data, back) {
    openModal(tr('storage.compact_ledger'), `<div class="settings-list">
      <p>${tr('storage.compact_ledger_info')}</p>
      <button type="button" class="secondary" data-storage-copy>${tr('storage.compact_ledger_copy')}</button></div>`,
      '', null, null, {back});
    $('modal_body').querySelector('[data-storage-copy]').onclick = () => copyText(command(data, 'compact-ledger'), tr('storage.compact_ledger_copied'));
  }

  function showUninstall(data, back) {
    const pending = data.pending_team_reports;
    const message = !Number.isFinite(pending) ? tr('storage.pending_unknown') : (
      pending === 0 ? tr('storage.pending_none') : tr('storage.pending', {count:pending})
    );
    openModal(tr('storage.uninstall'), `<div class="settings-list" data-storage-removal>
      <p>${tr('storage.uninstall_preview')}</p><p role="status">${esc(message)}</p>
      <div class="setting-row"><div><div class="setting-title">${tr('storage.current_config')}</div><code style="overflow-wrap:anywhere">${esc(data.config)}</code></div></div>
      <div class="setting-row"><div><div class="setting-title">${tr('storage.codex_home')}</div><code style="overflow-wrap:anywhere">${esc(data.codex_home)}</code></div></div>
      <p class="setting-help">${tr('storage.uninstall_kept')}</p>
      <button type="button" class="secondary" data-storage-copy>${tr('storage.uninstall_copy')}</button></div>`,
      '', null, null, {back});
    $('modal_body').querySelector('[data-storage-copy]').onclick = () => copyText(command(data, 'uninstall'), tr('storage.uninstall_copied'));
  }

  return {open};
}
