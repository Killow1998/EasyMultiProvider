function createManagementGrants({api, openModal, setModalSubmit, $, esc, tr, copyText}) {
  const endpoint = '/api/management/grants';
  function errorText(error) {
    const key = {management_grants_unavailable:'grants.unavailable', management_grant_invalid:'grants.invalid', management_grant_not_found:'grants.not_found'}[error.payload?.error?.code];
    return key ? tr(key) : error.message;
  }
  async function send(method, data) {
    try { return await api(endpoint, {method, body:JSON.stringify(data)}); }
    catch (error) { throw new Error(errorText(error)); }
  }
  async function open(back) {
    const reopen = () => open(back);
    openModal(tr('grants.title'), `<div class="settings-list" aria-busy="true"><p role="status">${tr('grants.loading')}</p></div>`, '', null, null, {back,reopen});
    const view = $('modal_body').firstElementChild;
    let data;
    try { data = await api(endpoint); }
    catch (error) {
      if (!view.isConnected) return;
      view.setAttribute('aria-busy', 'false');
      view.innerHTML = `<p role="alert">${esc(errorText(error))}</p><button type="button" class="secondary">${tr('grants.retry')}</button>`;
      view.querySelector('button').onclick = reopen;
      return;
    }
    if (!view.isConnected) return;
    view.setAttribute('aria-busy', 'false');
    view.innerHTML = data.grants.map((grant, index) => `<div class="setting-row"><div><div class="setting-title">${esc(grant.name)}</div>
      <p class="setting-help">${esc(grant.scopes.map(scope => tr('grants.' + scope)).join(' · '))}</p></div>
      <button type="button" class="secondary" data-grant-index="${index}" aria-label="${esc(tr('grants.revoke_named', {name:grant.name}))}">${tr('grants.revoke')}</button></div>`).join('')
      || `<p>${tr('grants.empty')}</p>`;
    view.querySelectorAll('[data-grant-index]').forEach(button => button.onclick = () => revoke(data.grants[Number(button.dataset.grantIndex)], reopen));
    setModalSubmit(tr('grants.add'), () => issue(data.scopes, reopen));
  }
  function issue(scopes, back) {
    const fields = `<div class="settings-list"><label class="setting-title" for="management-grant-name">${tr('grants.name')}</label>
      <input id="management-grant-name" maxlength="80" required autocomplete="off">
      <fieldset class="settings-list"><legend>${tr('grants.permissions')}</legend>
      ${scopes.map(scope => `<label class="setting-row"><span>${esc(tr('grants.' + scope))}</span><input type="checkbox" value="${esc(scope)}"${scope === 'external_services.write' ? ' aria-describedby="management-grant-write-help"' : ''}></label>`).join('')}</fieldset>
      ${scopes.includes('external_services.write') ? `<p class="setting-help" id="management-grant-write-help">${tr('grants.write_help')}</p>` : ''}</div>`;
    openModal(tr('grants.add'), fields, tr('grants.add'), async () => {
      const view = $('modal_body').firstElementChild;
      const input = $('management-grant-name');
      if (!input.reportValidity()) return;
      const selected = [...view.querySelectorAll('input:checked')].map(checkbox => checkbox.value);
      if (!selected.length) throw new Error(tr('grants.select_permission'));
      const data = await send('POST', {name:input.value, scopes:selected});
      if (view.isConnected) showToken(data, back);
    }, null, {back});
    $('management-grant-name').focus();
  }
  function showToken({grant, token}, back) {
    openModal(tr('grants.token'), `<div class="settings-list"><p>${esc(tr('grants.token_hint', {name:grant.name}))}</p>
      <div class="input-action"><input id="management-grant-token" aria-label="${tr('grants.token')}" readonly autocomplete="off"><button type="button" class="secondary" data-copy-management-token>${tr('grants.copy')}</button></div></div>`,
    tr('grants.done'), back, null, {back});
    $('management-grant-token').value = token;
    $('modal_body').querySelector('[data-copy-management-token]').onclick = () => copyText(token, tr('grants.copied'));
  }
  function revoke(grant, back) {
    openModal(tr('grants.revoke_named', {name:grant.name}), `<p>${esc(tr('grants.revoke_hint', {name:grant.name}))}</p>`, tr('grants.revoke'), async () => {
      const view = $('modal_body').firstElementChild;
      await send('DELETE', {id:grant.id});
      if (view.isConnected) await back();
    }, null, {back,tone:'danger'});
  }
  return {open};
}
