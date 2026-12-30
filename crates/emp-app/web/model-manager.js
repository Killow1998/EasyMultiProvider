function createProviderModelManager({getState,draftFor,$,tr,esc,api,openModal,notice,modelSort,compactContext,capabilitySummary,uiIcon,testModel,createEditor,isPreview,onRefresh}) {
  let active=null, editor=null;
  function stop(){active?.controller.abort();active=null;editor?.stop();editor=null;}
  function current(view){return active===view && $('shadow_model_manager')===view.node;}
  function rows(view,state=view.config.snapshot){
    const configured=(state.models||[]).filter(model=>model.provider===view.id);
    const combined=new Map(view.models.map(model=>[model.upstream_id,model]));
    for(const model of configured){
      const listed=combined.get(model.upstream_id);
      const merged={...listed,...model,capability_sources:{...model.capability_sources}};
      if(listed){
        for(const [field,evidence] of Object.entries(listed.capability_sources||{})){
          const old=merged.capability_sources[field]?.source;
          if(!['catalog','official','advertised'].includes(evidence.source) || ['manual','observed','advertised'].includes(old) || (old==='official' && evidence.source==='catalog'))continue;
          if(listed[field]!==undefined){merged[field]=listed[field];merged.capability_sources[field]=evidence;}
        }
      }
      combined.set(model.upstream_id,merged);
    }
    return [...combined.values()].map(model=>({...model,enabled:configured.some(item=>item.upstream_id===model.upstream_id&&item.enabled!==false)}))
      .sort((a,b)=>Number(b.enabled)-Number(a.enabled)||modelSort(a,b));
  }
  function button(action,model,glyph,label,pressed=''){
    return `<button type="button" class="secondary shadow-model-action" data-manager-action="${action}" data-upstream="${esc(model.upstream_id)}" ${['eye','eye-off'].includes(glyph)?'':`data-icon="${glyph}"`} aria-label="${esc(label)}" title="${esc(label)}" ${pressed}>${['eye','eye-off'].includes(glyph)?uiIcon(glyph):''}</button>`;
  }
  function render(view){
    if(!current(view))return;
    view.config=draftFor(()=>render(view));
    const query=view.query.toLowerCase().trim(), all=rows(view), visible=all.filter(model=>((model.display_name||'')+' '+model.upstream_id).toLowerCase().includes(query));
    $('shadow_model_count').textContent=tr("models.visible_matches", {count:all.filter(model=>model.enabled).length, count2:all.length, count3:visible.length});
    const pool = view.provider.cpa === 'codex' ? view.config.snapshot.codex_pool_models : null;
    $('shadow_managed_models').innerHTML=visible.map(item=>{
      const profile = pool && Object.hasOwn(pool, item.upstream_id) ? pool[item.upstream_id] : null;
      const fast = view.provider.cpa === 'codex' && (item.codex_priority ?? profile?.fast);
      const model = view.provider.cpa === 'codex' ? codexPoolPreview(item, profile || undefined) : item;
      const summary = capabilitySummary(model);
      const speed = model.codex_default_fast ? tr('models.default_fast') : 'Fast';
      return `<div class="shadow-managed-model ${model.enabled?'':'is-hidden'}" data-managed-model="${esc(model.upstream_id)}" data-visible="${model.enabled}">
      <div><strong>${esc(model.display_name||model.upstream_id)}</strong><small>${esc(model.upstream_id)}${model.context_window>0?' · '+tr("models.context")+compactContext(model.context_window):''}${summary?' · '+summary:''}${fast ? ' · '+speed : ''}</small></div>
      <div class="shadow-model-actions">${button('toggle',model,model.enabled?'eye':'eye-off',model.enabled?tr("models.hide_model"):tr("models.show_model"),`aria-pressed="${model.enabled}"`)}${button('edit',model,'edit',tr("models.edit_model"))}${button('test',model,'test',tr("models.test_model"))}</div></div>`;
    }).join('')||`<p class="muted">${tr("models.no_matching_models_read_the_list_or_add_one")}</p>`;
  }
  async function open(id,query='',navigation={}){
    const provider=getState().providers.find(item=>item.id===id);if(!provider)return;
    const view={id,provider,query,navigation,models:[],controller:new AbortController()};
    openModal(tr("models.manage_models")+' · '+(provider.name||id),`<div id="shadow_model_manager">
      ${provider.vertex ? `<p class="muted">${tr(provider.auth_mode==='vertex_api_key'?(provider.vertex.project?'services.vertex_google_catalog_hint':'services.vertex_express_catalog_hint'):'services.vertex_catalog_hint')}</p>` : ''}
      <div class="toolbar"><input type="search" id="shadow_model_search" placeholder="${tr("models.search_model_name_or_id")}" value="${esc(query)}"><button type="button" class="secondary" data-manager-action="refresh" data-icon="refresh">${tr("models.update_model_list")}</button><button type="button" class="secondary" data-manager-action="add" data-icon="plus">${tr("models.add_manually")}</button></div>
      <p id="shadow_model_count" class="muted" role="status"></p><div id="shadow_managed_models">${tr("models.loading_model_list")}</div></div>`,'',null,null,{...navigation,reopen:()=>open(id,view.query,navigation)});
    active=view;view.node=$('shadow_model_manager');
    $('shadow_model_search').oninput=event=>{view.query=event.target.value;render(view);};
    view.node.onclick=async event=>{
      const control=event.target.closest('[data-manager-action]');if(!control||!current(view)||control.disabled)return;
      const action=control.dataset.managerAction;
      if(action==='refresh'){
        control.disabled=true;
        try {
          await api('/api/providers/discover',{method:'POST',body:JSON.stringify({provider:id,cache_refresh:true,refresh_configured:true}),signal:view.controller.signal});
          if (current(view)) await onRefresh?.(view.controller.signal);
          if (current(view)) await load(view);
        } catch(error) {
          if(current(view))$('modal_status').textContent=error.message;
        } finally {
          if(control.isConnected)control.disabled=false;
        }
        return;
      }
      if(action==='add')return edit(view,null);
      const model=rows(view).find(item=>item.upstream_id===control.dataset.upstream);if(!model)return;
      if(action==='test'){if(isPreview()){notice(tr("models.the_shadow_page_does_not_send_real_model_requests"));return;}const route=(getState().models||[]).find(item=>item.provider===id&&item.upstream_id===model.upstream_id);if(!route){notice(tr("models.add_the_model_before_testing_its_connection"),true);return;}return testModel(route.id);}
      if(action==='edit')return edit(view,model);
      control.disabled=true;
      const config=view.config,visible=()=>current(view)&&view.config===config;
      try{
        const candidate=config.copy(),saved=candidate.models.find(item=>item.provider===id&&item.upstream_id===model.upstream_id);
        if(saved)saved.enabled=!model.enabled;
        else candidate.models.push({...model,id:id+'/'+model.upstream_id,provider:id,enabled:true});
        await config.save('',candidate,{current:visible});
        if(visible())render(view);
      }catch(error){if(visible())$('modal_status').textContent=error.message;}
      finally{if(control.isConnected)control.disabled=false;}
    };
    await load(view);
  }
  async function load(view){
    if(view.loading)return;view.loading=true;
    const refresh=view.node.querySelector('[data-manager-action=refresh]');refresh.disabled=true;
    try{
      const result=await api('/api/providers/'+encodeURIComponent(view.id)+'/models',{signal:view.controller.signal});
      if(current(view)){view.models=result.models||[];$('modal_status').textContent='';render(view);}
    }catch(error){if(current(view)&&!view.controller.signal.aborted){$('modal_status').textContent=error.message;render(view);}}
    finally{view.loading=false;refresh.disabled=false;}
  }
  function edit(view,model){
    const id=view.id, query=view.query, route=model ? model.id||id+'/'+model.upstream_id : '';
    const back=()=>open(id,query,view.navigation);
    const instance=createEditor({getState:()=>{
      const state=getState();
      const selected=model&&rows(view,state).find(item=>item.upstream_id===model.upstream_id);
      if(!selected)return state;
      const draft={...selected,id:route,provider:id};
      const existing=state.models.some(item=>item.id===route);
      return {...state,models:existing?state.models.map(item=>item.id===route?draft:item):[...state.models,draft]};
    },closeModal:back,reopen:()=>edit(view,model)});
    instance.open(route,id,{back});editor=instance;
    $('modal_model_provider').disabled=true;
  }
  return {open,stop};
}
