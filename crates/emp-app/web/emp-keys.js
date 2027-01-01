function createEmpKeys({api, openModal, setModalSubmit, $, esc, tr, copyText}) {
  const endpoint = '/api/keys';
  const keyName = key => (key.name || tr('keys.unnamed')) + ' · ' + key.id.slice(0, 8);
  function keyAccess(key) {
    const access = tr('keys.' + key.permission);
    return key.scopes?.length ? access + ' · ' + key.scopes.map(scope => tr('keys.' + scope)).join(' · ') : access;
  }
  function errorText(error) {
    const key = {emp_keys_unavailable:'keys.unavailable', emp_key_invalid:'keys.invalid', emp_key_not_found:'keys.not_found'}[error.payload?.error?.code];
    return key ? tr(key) : error.message;
  }
  async function send(method, data) {
    try { return await api(endpoint, {method, body:JSON.stringify(data)}); }
    catch (error) { throw new Error(errorText(error)); }
  }
  async function open(back) {
    const reopen = () => open(back);
    openModal(tr('keys.title'), `<div class="settings-list emp-keys" aria-busy="true"><p role="status">${tr('keys.loading')}</p></div>`, '', null, null, {back,reopen});
    const view = $('modal_body').firstElementChild;
    let data;
    try { data = await api(endpoint); }
    catch (error) {
      if (!view.isConnected) return;
      view.setAttribute('aria-busy', 'false');
      view.innerHTML = `<p role="alert">${esc(errorText(error))}</p><button type="button" class="secondary">${tr('keys.retry')}</button>`;
      view.querySelector('button').onclick = reopen;
      return;
    }
    if (!view.isConnected) return;
    view.setAttribute('aria-busy', 'false');
    const rows = data.keys.map((key, index) => `<div class="setting-row"><div><div class="setting-title">${esc(keyName(key))}</div>
      <p class="setting-help">${esc(keyAccess(key))}</p></div>
      <button type="button" class="secondary" data-key-index="${index}" aria-label="${esc(tr('keys.revoke_named', {name:keyName(key)}))} · ${esc(keyAccess(key))}">${tr('keys.revoke')}</button></div>`).join('');
    const note = data.unavailable_store
      ? `<p role="alert">${esc(tr('keys.unavailable_' + data.unavailable_store))}</p>`
      : `<p class="setting-help">${tr('keys.help')}</p>`;
    view.innerHTML = note + (rows || (data.unavailable_store ? '' : `<p>${tr('keys.empty')}</p>`));
    view.querySelectorAll('[data-key-index]').forEach(button => button.onclick = () => revoke(data.keys[Number(button.dataset.keyIndex)], reopen));
    if (data.unavailable_store !== 'keys') setModalSubmit(tr('keys.add'), () => issue(reopen));
  }
  function issue(back) {
    const fields = `<div class="grid emp-keys">
      <label class="setting-title wide" for="emp-key-name">${tr('keys.name')}
        <input id="emp-key-name" maxlength="80" autocomplete="off">
      </label>
      <div class="wide">
        <label class="setting-title" for="emp-key-permission">${tr('keys.permission')}
          <select id="emp-key-permission">
            <option value="model">${tr('keys.model')}</option>
            <option value="management_and_model">${tr('keys.management_and_model')}</option>
          </select>
        </label>
        <p class="setting-help" id="emp-key-management-hint" hidden>${tr('keys.management_hint')}</p>
      </div></div>`;
    openModal(tr('keys.add'), fields, tr('keys.add'), async () => {
      const view = $('modal_body').firstElementChild;
      const data = await send('POST', {name:$('emp-key-name').value, permission:$('emp-key-permission').value});
      if (view.isConnected) showKey(data.api_key, back);
    }, null, {back});
    const permission = $('emp-key-permission');
    permission.onchange = () => {
      const hint = $('emp-key-management-hint');
      hint.hidden = permission.value === 'model';
      if (hint.hidden) permission.removeAttribute('aria-describedby');
      else permission.setAttribute('aria-describedby', hint.id);
    };
    $('emp-key-name').focus();
  }
  function showKey(key, back) {
    openModal(tr('keys.secret'), `<div class="settings-list"><p>${tr('keys.secret_hint')}</p>
      <div class="input-action"><input id="emp-issued-key" aria-label="${tr('keys.secret')}" readonly autocomplete="off"><button type="button" class="secondary" data-copy-emp-key>${tr('keys.copy')}</button></div></div>`,
    tr('keys.done'), back, null, {back});
    $('emp-issued-key').value = key;
    $('modal_body').querySelector('[data-copy-emp-key]').onclick = () => copyText(key, tr('keys.copied'));
  }
  function revoke(key, back) {
    openModal(tr('keys.revoke_named', {name:keyName(key)}), `<p>${esc(keyAccess(key))}</p><p>${tr('keys.revoke_hint')}</p>`, tr('keys.revoke'), async () => {
      const view = $('modal_body').firstElementChild;
      await send('DELETE', {id:key.id});
      if (view.isConnected) await back();
    }, null, {back,tone:'danger'});
  }
  return {open};
}
