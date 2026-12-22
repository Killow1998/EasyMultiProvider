function createServiceConnections({getState,getLanguage=()=> 'en',draftFor,$,tr,esc,api,openModal,closeModal,notice,presets,protocolLabel,authLabel,randomId,confirmRemoval}) {
function normalizedIdentity(value) { return String(value || '').trim().toLocaleLowerCase(); }
function providerIdentityTaken(id) {
  const identity = normalizedIdentity(id);
  if (!identity) return false;
  const accounts = [getState().native_account, ...(getState().accounts || [])].filter(Boolean);
  return (getState().providers || []).some(provider => normalizedIdentity(provider.id) === identity)
    || accounts.some(account => [account.id, account.prefix].some(value => normalizedIdentity(value) === identity));
}
function providerNameTaken(name) {
  const identity = normalizedIdentity(name);
  if (!identity) return false;
  const accounts = [getState().native_account, ...(getState().accounts || [])].filter(Boolean);
  return (getState().providers || []).some(provider => normalizedIdentity(provider.name || provider.id) === identity)
    || accounts.some(account => normalizedIdentity(account.name || account.id) === identity);
}
function defaultProviderIdentity(idBase, nameBase) {
  for (let suffix = 1; ; suffix++) {
    const id = suffix === 1 ? idBase : `${idBase}-${suffix}`;
    const name = suffix === 1 ? nameBase : `${nameBase} ${suffix}`;
    if (!providerIdentityTaken(id) && !providerNameTaken(name)) return {id, name};
  }
}
function openClaudeConnectionChooser(existing = {}, navigation = {}) {
  const editing = Boolean(existing.id);
  const id = esc(existing.id || '');
  const switching = editing ? `<p class="muted">${tr("services.choose_a_connection_method_and_save_existing_models_stay")}</p>` : '';
  openModal(editing ? tr("services.choose_claude_connection") : tr("services.claude_connection"), `${switching}<div class="choice-grid"><button class="choice" data-ui-action="claude-local-choose" data-id="${id}"><strong>${tr("transfers.local_claude_subscription")}</strong><small>${tr("services.connect_local_claude_code_2")}</small></button><button class="choice" data-ui-action="claude-cpa-choose" data-id="${id}"><strong>CPA</strong><small>${tr("services.enter_an_address_and_api_key")}</small></button></div>`, '', null, null, {...navigation, reopen:() => openClaudeConnectionChooser(existing, navigation)});
  $('modal_submit').style.display = 'none';
}
function providerProtocolOptions() {
  const options = [['auto', tr("core.auto_detect")], ['chat_completions', 'Chat Completions'], ['responses', 'Responses'], ['anthropic_messages', 'Anthropic Messages']];
  return options.map(([value, label]) => `<option value="${value}">${label}</option>`).join('');
}
async function refreshClaudeCliAvailability() {
  const status = $('modal_claude_cli_status');
  if (!status) return;
  status.textContent = tr("services.checking_claude_code_cli");
  try {
    const result = await api('/api/runtime/claude-cli');
    if (!status.isConnected) return;
    const guidance = typeof result.guidance === 'string' ? result.guidance.trim() : '';
    status.textContent = getLanguage() === 'en' && guidance ? guidance
      : tr(result.available ? 'services.cli_available' : 'services.cli_unavailable');
  } catch (_) {
    if (!status.isConnected) return;
    status.textContent = tr("services.could_not_check_claude_code_cli_availability_reload_this");
  }
}
function apiKeyField(id, saved) {
  return `<label>${tr("common.api_key")}<input id="${id}" type="text" placeholder="${saved ? '******' : ''}" onfocus="this.placeholder=''" autocomplete="off" spellcheck="false" autocapitalize="off"></label>`;
}
function openCpaForm(family, existing = {}, serviceContext = null, navigation = {}) {
  serviceContext ||= existing.id ? {id:existing.id, kind:'provider', active:'edit'} : null;
  const editing = Boolean(existing.id);
  const codex = family === 'codex';
  const identity = editing ? {} : defaultProviderIdentity(codex ? 'openai-cpa' : 'claude-cpa', codex ? 'OpenAI CPA' : 'Claude CPA');
  const config = draftFor(reopenProvider(existing, openCpaForm.bind(null, family), serviceContext, navigation));
  const switchingFromLocal = existing.auth_mode === 'claude_login';
  const switchButton = editing && !codex ? `<button type="button" class="secondary" data-ui-action="claude-change-connection" data-id="${esc(existing.id)}">${tr("services.change_connection_method")}</button>` : '';
  const quotaHelp = `<button type="button" class="shadow-help" data-cpa-quota-help data-shadow-help="" data-shadow-help-template="cpa_quota_help" aria-label="${esc(tr('services.cpa_quota_integration'))}" aria-haspopup="dialog" aria-expanded="false" aria-controls="shadow_feedback">?</button><template id="cpa_quota_help"><div class="collaboration-comparison"><strong>${tr('services.cpa_quota_integration')}</strong>${tr('services.cpa_quota_api_help', {family}).split('\n\n').map(text=>`<p>${esc(text)}</p>`).join('')}<a href="https://github.com/Killow1998/EasyMultiProvider/blob/main/docs/usage-accounting.md#cpa-operator-integration" target="_blank" rel="noopener">${tr('services.cpa_quota_api_docs')}</a></div></template>`;
  const connectionSettings = codex
    ? `<div><label>${tr("reports.protocol")}<select id="modal_cpa_protocol"><option value="responses">Responses</option><option value="chat_completions" ${existing.protocol === 'chat_completions' ? 'selected' : ''}>Chat Completions</option></select></label></div>`
    : `<div class="wide"><p id="modal_claude_cli_status" class="muted" role="status" aria-live="polite">${tr("services.checking_claude_code_cli")}</p>${switchButton}</div>`;
  const body = `<p class="muted">${tr(codex ? "services.connect_openai_cpa" : "services.connect_cpa_models_through_local_claude_code")}</p><div class="grid"><div><label>${tr("services.name")}<input id="modal_cpa_name" value="${esc(existing.name || identity.name || '')}" placeholder="${tr("services.leave_blank_to_use_the_default_name")}"></label></div><div class="wide"><label>CPA Base URL ${quotaHelp}<input id="modal_cpa_base" type="url" value="${esc(existing.base_url || '')}" placeholder="https://cpa.example.com/v1" required></label></div><div class="wide">${apiKeyField('modal_cpa_key', existing.api_key_set)}</div>${connectionSettings}</div>`;
  const title = codex
    ? tr(editing ? "services.edit_openai_cpa" : "services.add_openai_cpa")
    : tr(editing ? "services.edit_claude_cpa" : "services.add_claude_cpa");
  openModal(title, body, tr("services.save_service"), async () => {
    const id = existing.id || identity.id;
    const baseUrl = $('modal_cpa_base').value.trim();
    const apiKey = $('modal_cpa_key').value.trim();
    if (!id || !baseUrl) throw new Error(tr("services.cpa_base_url_is_required"));
    if (!editing && providerIdentityTaken(id)) throw new Error(tr("services.service_reference_conflict_reopen_this_dialog"));
    if (!apiKey && !existing.api_key_set) throw new Error(tr("services.enter_the_cpa_api_key"));
    const protocol = codex ? $('modal_cpa_protocol').value : existing.protocol || 'anthropic_messages';
    await saveAndClose(config, {
      id,
      name:$('modal_cpa_name').value.trim() || existing.name || identity.name,
      base_url:baseUrl,
      protocol,
      auth_mode:!codex && editing && !switchingFromLocal ? existing.auth_mode : 'api_key',
      execution_backend:codex ? 'http' : 'claude_cli',
      api_key:apiKey,
      ...(codex ? {cpa:family} : {})
    }, navigation.done);
  }, serviceContext, navigation);
  if (!codex) void refreshClaudeCliAvailability();
}
function openLocalClaudeSubscriptionForm(existing = {}, serviceContext = null, navigation = {}) {
  serviceContext ||= existing.id ? {id:existing.id, kind:'provider', active:'edit'} : null;
  const editing = Boolean(existing.id);
  const config = draftFor(reopenProvider(existing, openLocalClaudeSubscriptionForm, serviceContext, navigation));
  const identity = editing ? {} : defaultProviderIdentity('claude', 'Claude Subscription');
  const protocol = ['auto', 'anthropic_messages'].includes(existing.protocol) ? existing.protocol : 'anthropic_messages';
  const switchButton = editing ? `<button type="button" class="secondary" data-ui-action="claude-change-connection" data-id="${esc(existing.id)}">${tr("services.change_connection_method")}</button>` : '';
  const body = `<p class="muted">${tr("services.connect_your_local_claude_code_subscription")}</p><p class="muted">${tr("services.update_the_list_and_select_models_in_model_settings")}</p><div class="grid"><div><label>${tr("services.name")}<input id="modal_local_claude_name" value="${esc(existing.name || identity.name)}" placeholder="${tr("services.leave_blank_to_use_the_default_name")}"></label></div><div class="wide"><p id="modal_claude_cli_status" class="muted" role="status" aria-live="polite">${tr("services.checking_claude_code_cli")}</p>${switchButton}</div></div>`;
  openModal(editing ? tr("services.edit_local_claude_subscription") : tr("transfers.local_claude_subscription"), body, tr("services.save_service"), async () => {
    const id = existing.id || identity.id;
    if (!id) throw new Error(tr("services.unable_to_create_a_service_reopen_this_dialog"));
    if (!editing && providerIdentityTaken(id)) throw new Error(tr("services.service_reference_conflict_reopen_this_dialog"));
    await saveAndClose(config, {
      id,
      name:$('modal_local_claude_name').value.trim() || existing.name || identity.name,
      execution_backend:'claude_cli',
      auth_mode:'claude_login',
      protocol,
      base_url:'',
      api_key:'',
      api_key_file:''
    }, navigation.done);
  }, serviceContext, navigation);
  void refreshClaudeCliAvailability();
}
function editClaudeProvider(provider, serviceContext = null, navigation = {}) {
  return provider.auth_mode === 'claude_login'
    ? openLocalClaudeSubscriptionForm(provider, serviceContext, navigation)
    : openCpaForm('claude', provider, serviceContext, navigation);
}
function chooseOfficialProvider(key, serviceContext = null, navigation = {}) {
  const preset = presets[key]; const existing = (getState().providers || []).find(p => p.id === preset.id);
  if (existing?.execution_backend === 'claude_cli') return editClaudeProvider(existing, serviceContext, navigation);
  const config = draftFor(() => chooseOfficialProvider(key, serviceContext, navigation));
  const keyField = preset.auth_mode === 'forward' ? `<p class="muted">${tr("services.use_codex_sign_in")}</p>` : apiKeyField('modal_provider_key', existing?.api_key_set);
  openModal(tr("services.configure") + preset.name, `${keyField}<details class="provider-connection-details"><summary>${tr("services.connection_details")}</summary><p class="muted">${tr("common.base_url")}: <code>${esc(preset.base_url)}</code><br>${tr("reports.protocol")}: ${esc(protocolLabel(preset.protocol))}<br>${tr("services.authentication")}: ${esc(authLabel(preset.auth_mode))}</p></details>`, tr("services.save_service"), async () => {
    const keyValue = preset.auth_mode === 'forward' ? '' : $('modal_provider_key').value.trim(); if (preset.auth_mode !== 'forward' && !keyValue && !(existing && existing.api_key_set)) throw new Error(tr("services.enter_an_api_key"));
    await saveAndClose(config, Object.assign({}, preset, {api_key:keyValue}), navigation.done);
  }, serviceContext, navigation);
}
function openVertexProvider(existing = {}, serviceContext = null, navigation = {}) {
  const editing = Boolean(existing.id);
  serviceContext ||= editing ? {id:existing.id, kind:'provider', active:'edit'} : null;
  const config = draftFor(reopenProvider(existing, openVertexProvider, serviceContext, navigation));
  let defaultName = 'Vertex AI';
  for (let suffix = 2; !editing && providerNameTaken(defaultName); suffix++) defaultName = `Vertex AI ${suffix}`;
  const body = `<div class="grid">
    <div><label>${tr('services.name')}<input id="modal_vertex_name" value="${esc(existing.name || defaultName)}"></label></div>
    <div><label>${tr('services.vertex_auth')}<select id="modal_vertex_auth"><option value="vertex_api_key">${tr('services.vertex_api_key')}</option><option value="vertex_adc">${tr('services.vertex_adc')}</option><option value="vertex_service_account">${tr('services.vertex_service_account')}</option></select></label></div>
    <div id="modal_vertex_project_group"><label><span id="modal_vertex_project_label">${tr('services.vertex_project')}</span><input id="modal_vertex_project" value="${esc(existing.vertex?.project || '')}"></label></div>
    <div id="modal_vertex_location_group"><label>${tr('services.vertex_region')}<input id="modal_vertex_location" value="${esc(existing.vertex?.location || 'global')}"></label></div>
    <div class="wide" id="modal_vertex_api_key_group">${apiKeyField('modal_vertex_api_key', existing.auth_mode === 'vertex_api_key' && existing.api_key_set)}</div>
    <div class="wide" id="modal_vertex_json_group"><label>${tr('services.vertex_service_account')}<textarea id="modal_vertex_json" rows="5" spellcheck="false" placeholder="${existing.auth_mode === 'vertex_service_account' && existing.api_key_set ? '******' : ''}"></textarea></label><input type="file" id="modal_vertex_file" accept=".json,application/json"></div>
    <p class="muted wide" id="modal_vertex_help"></p></div>`;
  openModal(editing ? tr('services.configure')+'Vertex AI' : 'Vertex AI', body, tr('services.save_service'), async () => {
    const mode = $('modal_vertex_auth').value;
    const project = $('modal_vertex_project').value.trim();
    const key = mode === 'vertex_api_key' ? $('modal_vertex_api_key').value.trim()
      : mode === 'vertex_service_account' ? $('modal_vertex_json').value.trim() : '';
    const savedForMode = existing.auth_mode === mode && existing.api_key_set;
    if (mode !== 'vertex_api_key' && !project) throw new Error(tr('services.vertex_project_required'));
    if (mode !== 'vertex_adc' && !key && !savedForMode) throw new Error(tr('services.vertex_key_or_json'));
    if (mode === 'vertex_service_account' && key) {
      let parsed;
      try { parsed = JSON.parse(key); } catch (_) { throw new Error(tr('services.vertex_json_invalid')); }
      if (parsed.type !== 'service_account' || !parsed.private_key || !parsed.client_email) throw new Error(tr('services.vertex_json_invalid'));
    }
    await saveAndClose(config, {id:existing.id || 'service-'+randomId().slice(0,8),
      name:$('modal_vertex_name').value.trim() || defaultName, base_url:'https://aiplatform.googleapis.com/v1',
      protocol:'auto', auth_mode:mode, api_key:key,
      vertex:{project, location:$('modal_vertex_location').value.trim() || 'global'}}, navigation.done);
  }, serviceContext, navigation);
  const auth = $('modal_vertex_auth');
  const form = $('modal_body').firstElementChild;
  const credentialsInput = $('modal_vertex_json');
  const projectInput = $('modal_vertex_project');
  let fileRead = 0;
  auth.value = existing.auth_mode?.startsWith('vertex_') ? existing.auth_mode : 'vertex_api_key';
  function updateFields() {
    const mode = auth.value;
    const express = mode === 'vertex_api_key' && !$('modal_vertex_project').value.trim();
    $('modal_vertex_location_group').hidden = express;
    $('modal_vertex_project_group').classList.toggle('wide', express);
    $('modal_vertex_project_label').textContent = tr(mode === 'vertex_api_key' ? 'services.vertex_project_optional' : 'services.vertex_project');
    $('modal_vertex_api_key_group').hidden = mode !== 'vertex_api_key';
    $('modal_vertex_json_group').hidden = mode !== 'vertex_service_account';
    $('modal_vertex_help').textContent = tr(mode === 'vertex_adc' ? 'services.vertex_adc_help' : mode === 'vertex_api_key' ? 'services.vertex_key_help' : 'services.vertex_json_help');
  }
  auth.addEventListener('change', () => { fileRead++; updateFields(); });
  $('modal_vertex_project').addEventListener('input', updateFields); updateFields();
  function fillProjectFromJson() {
    if (projectInput.value.trim()) return;
    try { const project = JSON.parse(credentialsInput.value).project_id; if (project) { projectInput.value = project; updateFields(); } } catch (_) {}
  }
  credentialsInput.addEventListener('input', () => { fileRead++; fillProjectFromJson(); });
  $('modal_vertex_file').addEventListener('change', async event => {
    const file = event.target.files[0];
    const request = ++fileRead;
    if (file) {
      const content = await file.text();
      if (!form.isConnected || request !== fileRead) return;
      credentialsInput.value = content;
      fillProjectFromJson();
    }
  });
}
function openCustomProviderForm(existing, serviceContext = null, navigation = {}) {
  existing = existing || {};
  if (existing.execution_backend === 'claude_cli') return editClaudeProvider(existing, serviceContext, navigation);
  const config = draftFor(reopenProvider(existing, openCustomProviderForm, serviceContext, navigation));
  const forwardAuthOption = existing.auth_mode === 'forward' ? `<option value="forward">Forward Codex auth</option>` : '';
  openModal(existing.id ? tr("services.edit_custom_provider") : tr("services.add_custom_provider"), `<div class="grid"><div><label>${tr("services.name")}</label><input id="modal_provider_name" value="${esc(existing.name || '')}" placeholder="${tr("services.for_example_work_service")}"></div><div class="wide"><label>${tr("common.base_url")}</label><input id="modal_provider_base" value="${esc(existing.base_url || '')}" placeholder="https://api.example.com"></div><div><label>${tr("reports.protocol")}</label><select id="modal_provider_protocol"></select></div><div><label>${tr("services.authentication")}</label><select id="modal_provider_auth"><option value="api_key">Bearer API Key</option><option value="anthropic_api_key">Anthropic API Key</option>${forwardAuthOption}</select></div><div class="wide">${apiKeyField('modal_provider_key', existing.api_key_set)}</div></div>`, tr("services.save_service"), async () => {
    const id = existing.id || 'service-'+randomId().slice(0,8); const base = $('modal_provider_base').value.trim(); if (!base) throw new Error(tr("services.base_url_is_required")); const keyValue = $('modal_provider_key').value.trim();
    const protocolValue = $('modal_provider_protocol').value; const authMode = $('modal_provider_auth').value;
    if (authMode !== 'forward' && !keyValue && !existing.api_key_set) throw new Error(tr("services.enter_an_api_key"));
    await saveAndClose(config, {id, name:$('modal_provider_name').value.trim() || tr("services.api_service"), base_url:base, protocol:protocolValue, auth_mode:authMode, api_key:keyValue}, navigation.done);
  }, serviceContext, navigation);
  const protocol = $('modal_provider_protocol'); protocol.innerHTML = providerProtocolOptions(); protocol.value = existing.protocol || 'auto';
  if (existing.auth_mode) $('modal_provider_auth').value = existing.auth_mode;
}
const reopenProvider = (existing, open, serviceContext, navigation) =>
  existing.id ? () => editProvider(existing.id, navigation) : () => open({}, serviceContext, navigation);
function editProvider(id, navigation = {}) {
  const provider = (getState().providers || []).find(p => p.id === id); if (!provider) return false;
  const context = {id, kind:'provider', active:'edit'};
  if (provider.vertex) openVertexProvider(provider, context, navigation);
  else if (provider.cpa === 'codex') openCpaForm('codex', provider, context, navigation);
  else if (provider.execution_backend === 'claude_cli') editClaudeProvider(provider, context, navigation);
  else openCustomProviderForm(provider, context, navigation);
  return true;
}
async function saveAndClose(config, provider, done) {
  const owner=$('modal_body').firstElementChild;
  await saveProvider(config, provider);
  if(owner?.isConnected)done ? done(provider.id) : closeModal();
}
async function saveProvider(config, provider) {
  const candidate = config.copy();
  const index = candidate.providers.findIndex(p => p.id === provider.id);
  const old = candidate.providers[index];
  const localLogin = provider.execution_backend === 'claude_cli' && provider.auth_mode === 'claude_login';
  const vertexAdc = provider.auth_mode === 'vertex_adc';
  const authChanged = old && (old.vertex || provider.vertex) && old.auth_mode !== provider.auth_mode;
  const apiKey = localLogin || vertexAdc ? '' : provider.api_key || (old && old.api_key_set && !authChanged ? '••••••••' : '');
  const next = Object.assign({}, old || {}, provider, {api_key:apiKey, enabled:true});
  if (localLogin) { next.base_url = ''; next.api_key = ''; next.api_key_file = ''; delete next.api_key_set; }
  if (old) candidate.providers[index] = next;
  else candidate.providers.push(next);
  await config.save('', candidate);
  const saved = (getState().providers || []).find(p => p.id === provider.id);
  if (!saved || (!['forward', 'claude_login', 'vertex_adc'].includes(saved.auth_mode) && !saved.api_key_set)) throw new Error(tr("services.the_api_key_was_not_saved_enter_it_again"));
  notice(tr("services.service_saved"));
}
async function removeProvider(id, config) {
  const name=config.snapshot.providers.find(p=>p.id===id)?.name||tr("core.unnamed_service");
  if(!confirmRemoval(tr("services.remove_service_and_its_models", {name:name})))return;
  const owner=$('modal_body').firstElementChild,candidate=config.copy();
  candidate.providers=candidate.providers.filter(p=>p.id!==id);
  candidate.models=candidate.models.filter(m=>m.provider!==id);
  try {
    await config.save(tr("services.service_removed"),candidate);
    if(owner?.isConnected)closeModal();
  } catch(error) { notice(error.message,true); }
}


return {openClaudeConnectionChooser,openCpaForm,openLocalClaudeSubscriptionForm,chooseOfficialProvider,openVertexProvider,openCustomProviderForm,editProvider,removeProvider};
}
