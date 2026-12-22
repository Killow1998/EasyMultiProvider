function createNativeLogin({getState,onImported}) {
  let timer=null, view=null;
  function stop() {clearTimeout(timer);view=null;}
  function active(owner) {return view===owner && owner.node.isConnected;}
  function manage({back=null}={}) {
    stop();
    const {native_account,accounts}=getState();
    const mode=native_account?.auth_mode||'missing';
    const other=accounts.filter(account=>account.credential_set);
    openModal(tr('login.change_method'),`<p>${tr('login.mode_'+mode)}</p><div class="choice-grid">${[
      ['subscription','login.subscription','login.subscription_help'],
      ['api_key','login.api_key','login.api_key_help'],
      ['other','login.existing_other',other.length?'login.existing_other_help':'login.no_other'],
      ['local_key','login.local_key','login.local_key_help']
    ].map(([method,title,description])=>`<button type="button" class="choice" data-native-method="${method}" ${method==='other'&&!other.length||method==='local_key'&&!['subscription','api_key'].includes(mode)?'disabled':''}><strong>${tr(title)}</strong><small>${tr(description)}</small></button>`).join('')}</div>`,'',null,null,{back,reopen:()=>manage({back})});
    const parent=()=>manage({back});
    $('modal_body').querySelector('[data-native-method=subscription]').onclick=()=>open({back:parent});
    $('modal_body').querySelector('[data-native-method=local_key]').onclick=()=>openLocalKey({back:parent});
    $('modal_body').querySelector('[data-native-method=api_key]').onclick=()=>{
      openModal(tr('login.api_key'),`<p>${tr('login.api_key_help')}</p><label><span class="form-label">${tr('login.api_key')}${shadowHelp(tr('login.native_help'))}</span><input id="native_api_key" type="password" autocomplete="new-password" required></label>`,tr('login.apply_method'),()=>saveCredential('use-api-key',{api_key:$('native_api_key').value},$('native_api_key')),null,{back:parent});
      $('native_api_key').focus();
    };
    $('modal_body').querySelector('[data-native-method=other]').onclick=()=>{
      openModal(tr('login.existing_other'),`<p>${tr('login.existing_other_help')}</p><label><span class="form-label">${tr('login.select_other')}${shadowHelp(tr('login.native_help'))}</span><select id="native_other_account">${other.map(account=>`<option value="${esc(account.id)}">${esc(account.name||account.id)}</option>`).join('')}</select></label>`,tr('login.apply_method'),()=>saveCredential('use-account',{account_id:$('native_other_account').value},$('native_other_account')),null,{back:parent});
    };
  }
  async function saveCredential(operation,body,owner) {
    try {
      const result=await api('/api/native/login/'+operation,{method:'POST',body:JSON.stringify(body)});
      await refreshConfiguration();if(owner.isConnected)closeModal();notice(tr(result.integration_updated?'login.credential_saved':'login.credential_integration_failed'),!result.integration_updated);
    } catch(error) {
      const key='login.'+(error.payload?.error?.code||error.message);
      throw new Error(tr(key)===key?error.message:tr(key));
    }
  }
  function openLocalKey({back=()=>openAccountDetails('@native')}={}) {
    stop();
    const subscription=state.native_account.auth_mode==='subscription';
    const choices=subscription?`<div class="choice-grid" role="radiogroup" aria-label="${esc(tr('login.switch_local_key'))}"><label class="choice native-key-choice"><input type="radio" name="native_key_action" value="keep" checked><span><strong>${tr('login.switch_keep')}</strong><small>${tr('login.switch_keep_help')}</small></span></label><label class="choice native-key-choice"><input type="radio" name="native_key_action" value="remove"><span><strong>${tr('login.switch_remove')}</strong><small>${tr('login.switch_remove_help')}</small></span></label></div>`:'';
    openModal(tr('login.switch_local_key'),`<div id="native_local_key"><p>${tr(subscription?'login.switch_explain':'login.switch_api_key_explain')}</p>${choices}<div class="native-key-actions"><button type="button" data-native-key-switch>${tr('login.switch_local_key')}</button></div></div>`,'',null,null,{back});
    const owner=$('native_local_key'), button=owner.querySelector('[data-native-key-switch]');
    button.onclick=async()=>{
      button.disabled=true;
      try {
        const result=await api('/api/native/login/use-local-key',{method:'POST',body:JSON.stringify({account_action:subscription?owner.querySelector('[name=native_key_action]:checked').value:'remove'})});
        await refreshConfiguration();if(owner.isConnected)closeModal();notice(tr(result.integration_updated?'login.switch_done':'login.switch_integration_failed'),!result.integration_updated);
      } catch(error) {
        if(owner.isConnected){const key='login.'+(error.payload?.error?.code||error.message);$('modal_status').textContent=tr(key)===key?error.message:tr(key);button.disabled=false;}
      }
    };
  }
  function open({importing=false,back=openServiceChooser,done}={}) {
    const mode=state.native_account?.auth_mode || 'missing';
    const nativeLabel=mode==='local_key'?'replace_local_key':mode==='api_key'?'replace_api_key':mode==='missing'?'use_native':'replace_native';
    const description=`<p>${tr('login.mode_'+mode)}</p><fieldset id="device_login_target" class="login-choice-group"><legend><span class="form-label">${tr('login.destination')}${shadowHelp('').replace('class="shadow-help"','id="device_login_help" class="shadow-help"')}</span></legend><div class="choice-grid">${[['other','use_other'],['native',nativeLabel]].map(([value,label])=>`<label class="choice native-key-choice"><input type="radio" name="device_login_target" value="${value}" ${(value==='other')===importing?'checked':''}><span><strong>${tr('login.'+label)}</strong></span></label>`).join('')}</div></fieldset><label id="device_account_fields">${tr('services.name')}<input id="device_account_name" maxlength="256" autocomplete="off" placeholder="${tr('services.for_example_work_account')}"></label>`;
    const methods=`<fieldset id="native_login_method" class="login-choice-group"><legend><span class="form-label">${tr('login.method')}${shadowHelp(tr('login.browser_help'))}</span></legend><div class="choice-grid">${['device','browser'].map(method=>`<label class="choice native-key-choice"><input type="radio" name="native_login_method" value="${method}" ${method==='device'?'checked':''}><span><strong>${tr('login.'+(method==='device'?'device_sign_in':'browser_sign_in'))}</strong></span></label>`).join('')}</div></fieldset>`;
    openModal(tr('login.subscription'),`<div id="native_login">${description}${methods}<div class="form-actions"><button type="button" data-native-login-start>${tr('login.sign_in')}</button>${!importing&&mode==='local_key'?`<button type="button" class="danger" data-native-key-remove>${tr('login.remove_key')}</button>`:''}</div><div id="native_login_progress" role="status" aria-live="polite"></div></div>`,'',null,null,{back});
    const owner={node:$('native_login'),done};view=owner;
    function selectDestination() {
      owner.importing=$('device_login_target').querySelector(':checked').value==='other';owner.signature=null;owner.attemptId=null;
      $('device_account_fields').hidden=!owner.importing;
      const remove=owner.node.querySelector('[data-native-key-remove]');if(remove)remove.hidden=owner.importing;
      {const hint=$('device_login_help'),text=tr(owner.importing?'login.other_help':'login.native_help');hint.dataset.shadowHelp=text;hint.setAttribute('aria-label',text);}
      $('native_login_progress').replaceChildren();
      void run(owner,'status');
    }
    $('device_login_target').onchange=selectDestination;
    owner.node.querySelector('[data-native-login-start]').onclick=()=>run(owner,'start');
    owner.node.querySelector('[data-native-key-remove]')?.addEventListener('click',async()=>{
      if(!confirm(tr('login.remove_confirm')))return;
      try {await api('/api/native/login/cancel',{method:'POST',body:'{}'});await api('/api/integration/restore',{method:'POST',body:JSON.stringify({confirm_reload:true})});await refreshConfiguration();if(active(owner))closeModal();notice(tr('login.removed'));}
      catch(error){if(active(owner))$('modal_status').textContent=error.message;}
    });
    selectDestination();
    if(importing)$('device_account_name').focus();
  }
  async function run(owner,operation,attemptId=owner.attemptId) {
    if(!active(owner))return;
    clearTimeout(timer);
    const request=owner.request=(owner.request||0)+1;
    if(operation!=='status')$('modal_status').textContent='';
    const button=owner.node.querySelector('[data-native-login-start]');button.disabled=true;
    const destination=owner.node.querySelector('#device_login_target');destination.disabled=true;
    const method=owner.node.querySelector('#native_login_method');method.disabled=true;
    const remove=owner.node.querySelector('[data-native-key-remove]');if(remove)remove.disabled=true;
    const endpoint=(owner.importing?'/api/accounts/login/':'/api/native/login/');
    try {
      const name=owner.node.querySelector('#device_account_name');
      if(operation==='start'&&owner.importing&&!name.value.trim())throw new Error(tr('login.login_name_required'));
      const result=await api(endpoint+operation,{method:'POST',body:JSON.stringify(operation==='start'?{method:method.querySelector(':checked').value,...(owner.importing?{name:name.value.trim()}:{})}:{attempt_id:attemptId ?? undefined})});
      if(!active(owner)||owner.request!==request)return;
      owner.pollError = null;
      const pending=['starting','pending'].includes(result.status);
      if(operation==='start'&&result.started)owner.attemptId=result.attempt_id;
      const owned=result.attempt_id!=null&&owner.attemptId===result.attempt_id;
      const completed=result.status==='completed'&&owned&&(owner.importing?result.account_id!=null:Object.hasOwn(result,'integration_updated'));
      button.disabled=pending;destination.disabled=pending;
      method.disabled=pending;
      if(remove)remove.disabled=pending;
      if(name)name.disabled=pending;
      if(pending)timer=setTimeout(()=>run(owner,'status'),1000);
      const signature=JSON.stringify([result.status,result.attempt_id,owned,result.user_code,result.verification_url,result.code]);
      if(owner.signature===signature&&!completed)return;
      owner.signature=signature;
      const box=$('native_login_progress');
      box.replaceChildren();
      if(result.status==='completed'&&!completed)return;
      if(result.status==='pending') {
        box.innerHTML=`${result.method==='browser'?`<p>${tr('login.browser_help')}</p>`:`<p>${tr('login.enter_code')}</p><p><strong class="device-code">${esc(result.user_code)}</strong> <button type="button" class="secondary" data-login-copy aria-label="${esc(tr('login.copy_code'))}">${uiIcon('copy')}</button></p>`}<p><a target="_blank" rel="noopener noreferrer" href="${esc(result.verification_url)}">${tr('login.open_page')}</a></p><p class="muted">${tr('login.expires',{time:new Date(result.expires_at*1000).toLocaleTimeString()})}</p><button type="button" class="secondary" data-login-cancel>${tr('login.cancel')}</button>`;
        box.querySelector('[data-login-copy]')?.addEventListener('click', () => copyText(result.user_code, tr('login.code_copied')));
      } else if(result.status==='starting') {
        box.innerHTML=`<p>${tr('login.starting')}</p><button type="button" class="secondary" data-login-cancel>${tr('login.cancel')}</button>`;
      } else if (result.status === 'failed' && owned) {
        notice(tr('login.' + result.code), true);
      } else if (result.status === 'cancelled' && (owned || operation === 'cancel')) {
        notice(tr('login.cancelled'));
      }
      if(pending&&!owned){
        const resume=document.createElement('button');
        resume.type='button';resume.className='secondary';resume.textContent=tr('login.continue_waiting');
        resume.onclick=()=>{owner.attemptId=result.attempt_id;void run(owner,'status');};
        box.append(resume);
      }
      box.querySelector('[data-login-cancel]')?.addEventListener('click',()=>run(owner,'cancel',result.attempt_id));
      if(completed){
        if (owner.importing) {
          await owner.done?.(result.account_id);
          void onImported().catch(panelRefreshFailed);
        } else {
          await refreshConfiguration();
          if (!active(owner) || owner.request !== request) return;
          if (remove) remove.hidden = state.native_account?.auth_mode !== 'local_key';
          await owner.done?.('@native');
        }
        void api(endpoint+'status',{method:'POST',body:JSON.stringify({attempt_id:result.attempt_id,confirm:true})}).catch(()=>{});
        const integrationFailed = !owner.importing && result.integration_updated === false;
        const key = owner.importing ? 'import_completed' : integrationFailed ? 'credential_integration_failed' : 'completed';
        notice(tr('login.' + key), integrationFailed);
      }
    } catch (error) {
      if (!active(owner) || owner.request !== request) return;
      const retrying = operation === 'status' && owner.attemptId && !error.status;
      if (retrying) timer = setTimeout(() => run(owner,'status'), 1000);
      const key = 'login.' + (error.payload?.error?.code || error.message);
      const message = tr(key) === key ? error.message : tr(key);
      if (!retrying || owner.pollError !== message) notice(message, true);
      owner.pollError = retrying ? message : null;
      button.disabled = destination.disabled = method.disabled = false;
      if (remove) remove.disabled = false;
    }
  }
  return {open,manage,openLocalKey,stop};
}
