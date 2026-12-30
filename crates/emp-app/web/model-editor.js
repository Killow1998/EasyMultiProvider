function codexPoolPreview(model, profile = {}) {
  const explicit = field => ['advertised','observed'].includes(model.capability_sources?.[field]?.source);
  const preview = {...model, capability_sources:{...model.capability_sources}};
  if (profile.context_window) {
    const maximum = profile.max_context_window || profile.context_window;
    const advertised = explicit('context_window') && model.context_window;
    preview.max_context_window = Math.min(maximum, model.codex_max_context_window || advertised || maximum);
    preview.default_context_window = Math.min(profile.context_window, preview.max_context_window);
    preview.context_window = Math.min(model.codex_context_window || preview.default_context_window, preview.max_context_window);
  } else if (model.codex_max_context_window > 0) {
    preview.max_context_window = model.codex_max_context_window;
    preview.context_window = Math.min(model.codex_context_window || model.context_window || preview.max_context_window, preview.max_context_window);
  }
  if (model.supports_reasoning === false && (explicit('supports_reasoning') || model.capability_sources?.supports_reasoning?.source === 'manual')) {
    preview.reasoning_levels = [];
  } else if ((!explicit('reasoning_levels') || !model.reasoning_levels?.length) && profile.reasoning_levels?.length) {
    preview.reasoning_levels = profile.reasoning_levels;
    preview.capability_sources.reasoning_levels = {source:'official'};
  }
  return preview;
}

function createModelEditor({getState, $, tr, esc, api, draftFor, openModal, closeModal, notice, help, contextHelp,
  upstreamErrorText, testModelAudio, testModelVision, movePresentation, format, reopen = null}) {
  const {visionStatus, modalityLabel, compactContext, usableContext} = format;
  const COMMON_MODALITIES = ['text','image'];
  let metadataController = null;
  function stop() { metadataController?.abort(); metadataController = null; }
  let modalReasoningLevels = null;
  let modalReasoningSupport = null;
  let modalReasoningSummarySupport = null;
  let poolProfile;
  let poolFast;
  let editingModelId = '';
  let modalityEvidence, imageEvidence, inspected, draftRoute;
  let modalModalitiesSource;
  let modalModalitiesEdited = false;
  let modalReasoningEdited = false;
  function modalityOption(value, checked, testable = false) {
    const test = testable && value === 'image' ? `<button type="button" class="secondary modality-test" data-editor-action="vision">${tr("models.test")}</button>` : '';
    return `<span class="modality-option"><label><input type="checkbox" data-modality value="${esc(value)}" ${checked ? 'checked' : ''} data-editor-change="modality">${esc(modalityLabel(value))}</label>${test}</span>`;
  }
  function modalityOptions(selected, testable) {
    const audio = testable ? `<button type="button" class="secondary modality-test" data-editor-action="audio">${tr("models.test_audio")}</button>` : '';
    return COMMON_MODALITIES.map(value => modalityOption(value, selected.includes(value), testable)).join('') + audio;
  }
  async function testModalAudio() {
    if (!editingModelId) return notice(tr("models.save_the_model_before_testing"), true);
    await testModelAudio(editingModelId);
  }
  async function testModalVision() {
    if (!editingModelId || manualModelRoute() !== editingModelId) return notice(tr("models.save_the_model_before_testing"), true);
    const root = $('model_editor');
    const route = manualModelRoute();
    if (!await testModelVision(editingModelId) || $('model_editor') !== root || manualModelRoute() !== route) return;
    imageEvidence = {supported:true,source:'observed'};
    if (modalModalitiesSource !== 'manual') {
      document.querySelector('[data-modality][value="image"]').checked = true;
      modalModalitiesEdited = true;
      modalModalitiesSource = 'observed';
    }
    showEvidence($('modal_model_vision_evidence'), visionEvidence());
  }
  function evidence(model, field) {
    return model?.capability_sources?.[field] || {};
  }
  function routeImage(model) {
    if (model.image_input) return model.image_input;
    const source = evidence(model,'input_modalities').source;
    const status = visionStatus(model);
    return ['advertised','observed'].includes(source) && status !== 'unknown'
      ? {supported:status === 'supported',source} : null;
  }
  function visionEvidence() {
    const status = imageEvidence ? (imageEvidence.supported ? 'supported' : 'unsupported') : 'unknown';
    const described = !imageEvidence && ['official','catalog'].includes(modalityEvidence.source) && modalityEvidence.vision !== 'unknown';
    const label = described ? 'models.model_vision_' + modalityEvidence.vision : 'models.route_vision_' + status;
    return {text:tr(label), evidence:imageEvidence || modalityEvidence};
  }
  function showEvidence(node, {text, evidence={}}) {
    if (!node) return;
    const source = ['manual','advertised','observed','official','catalog'].includes(evidence.source)
      ? evidence.source : 'unknown';
    node.textContent = text + ' · ';
    const label = tr('models.evidence_' + source);
    if (source === 'official' && /^https:\/\//i.test(evidence.reference_url || '')) {
      const link = document.createElement('a');
      link.href = evidence.reference_url;
      link.target = '_blank';
      link.rel = 'noopener noreferrer';
      link.textContent = label;
      node.append(link);
    } else {
      node.append(label);
    }
  }
  function openManualModelModal(modelId = '', preferredProviderId = '', navigation = {}) {
    const config = draftFor(reopen || (() => openManualModelModal(modelId, preferredProviderId, navigation)), getState());
    const existing = (config.snapshot.models || []).find(m => m.id === modelId) || {};
    const selectedProviderId = existing.provider || preferredProviderId || (getState().providers || [])[0]?.id || '';
    const selectedProvider = (getState().providers || []).find(provider => provider.id === selectedProviderId);
    const localClaude = selectedProvider?.auth_mode === 'claude_login';
    editingModelId = modelId;
    modalReasoningLevels = Array.isArray(existing.reasoning_levels) ? existing.reasoning_levels : null;
    modalReasoningSupport = typeof existing.supports_reasoning === 'boolean' ? existing.supports_reasoning : null;
    modalReasoningSummarySupport = typeof existing.supports_reasoning_summaries === 'boolean' ? existing.supports_reasoning_summaries : null;
    const options = (getState().providers || []).map(p => `<option value="${esc(p.id)}">${esc(p.name || tr("core.unnamed_service"))}</option>`).join('');
    const vision = visionStatus(existing);
    const inputModalities = (Array.isArray(existing.input_modalities) ? existing.input_modalities : ['text']).filter(value => value !== 'image').concat(vision === 'supported' ? ['image'] : []);
    const upstreamLabel = localClaude ? tr("models.model_alias_or_full_id") : tr("models.upstream_model_name");
    const upstreamPlaceholder = localClaude ? tr("models.enter_a_claude_code_model_alias_or_full_id") : tr("models.for_example_glm");
    modalityEvidence = {...evidence(existing,'input_modalities'),vision};
    imageEvidence = routeImage(existing);
    modalModalitiesSource = modalityEvidence.source;
    inspected = null;
    draftRoute = null;
    modalModalitiesEdited = false;
    modalReasoningEdited = false;
    const body = `<div class="grid">
      <div><div class="model-field-heading"><label for="modal_model_provider">${tr("common.provider")}</label></div><select id="modal_model_provider" data-editor-change="route">${options}</select></div>
      <div><div class="model-field-heading"><label id="modal_model_upstream_label" for="modal_model_upstream">${upstreamLabel}</label>${help(tr("models.set_the_model_name_and_context_label_in_model"))}</div><input id="modal_model_upstream" value="${esc(existing.upstream_id || '')}" placeholder="${upstreamPlaceholder}" data-editor-input="route"></div>
      <div class="wide"><label>${tr("models.maximum_context_window")} ${help('').replace('data-shadow-help=', 'id="modal_model_context_help" data-shadow-help=')}</label><div class="input-action"><input id="modal_model_context" type="text" inputmode="numeric" pattern="[0-9]*" value="${Number(existing.context_window || 0) || ''}" data-editor-input="context"><button id="modal_model_context_inspect" type="button" class="secondary" data-editor-action="inspect" ${localClaude ? 'hidden' : ''}>${tr("models.check_model_capabilities")}</button></div><small class="muted" id="modal_model_context_evidence"></small><small class="muted" id="modal_model_context_usable">${existing.context_window ? tr("models.codex_uses", {context:compactContext(usableContext(existing))}) : ''}</small></div>
      <div class="wide"><label for="modal_model_output">${tr('models.maximum_output')} ${help(tr('models.maximum_output_help'))}</label><input id="modal_model_output" type="text" inputmode="numeric" pattern="[0-9]*" value="${Number(existing.output_limit || 0) || ''}" placeholder="${tr('models.output_default')}"></div>
      <div class="wide"><label>${tr("models.available_reasoning_levels")} ${help(tr("models.choose_the_effort_when_selecting_a_model_in_codex"))}</label><div id="modal_model_reasoning" class="modality-options">${reasoningOptions(modalReasoningLevels || [])}</div></div>
      <div class="wide setting-row" id="modal_model_fast_row" hidden>
        <div><div class="setting-title" id="modal_model_fast_label">${tr("models.default_fast")}</div><small class="muted" id="modal_model_fast_hint">${tr("models.default_fast_hint")}</small></div>
        <button type="button" class="setting-switch" id="modal_model_fast" role="switch" aria-checked="false" aria-labelledby="modal_model_fast_label" aria-describedby="modal_model_fast_hint" data-editor-action="fast"></button>
      </div>
      <div class="wide"><label>${tr("models.input_modalities")}</label><div id="modal_model_modalities" class="modality-options">${modalityOptions(inputModalities, Boolean(modelId))}</div><small class="muted" id="modal_model_vision_evidence"></small></div>
      <code id="modal_model_route" hidden></code></div>`;
    openModal(modelId ? tr("models.edit_model") : tr("add_model"), `<div id="model_editor">${body}</div>`, tr("models.save_model"), async () => { const node = $('model_editor'); await saveManualModel(config); if ($('model_editor') === node) closeModal(); }, null, navigation);
    const root = $('model_editor');
    root.onchange = event => {
      const action = event.target.dataset.editorChange;
      if (action === 'route') updateManualModelRoute();
      else if (action === 'reasoning') modalReasoningEdited = true;
      else if (action === 'modality') { modalModalitiesEdited = true; modalModalitiesSource = 'manual'; }
    };
    root.oninput = event => {
      const input = event.target;
      if (input.dataset.editorInput === 'route') updateManualModelRoute();
      if (input.id === 'modal_model_context' || input.id === 'modal_model_output') {
        input.dataset.source = 'manual';
        if (input.id === 'modal_model_context') {
          input.value = input.value.replace(/\D/g,'');
        }
        previewModalContext();
      }
    };
    root.onclick = event => {
      const action = event.target.closest('[data-editor-action]')?.dataset.editorAction;
      if (action === 'fast') {
        const toggle = $('modal_model_fast');
        toggle.ariaChecked = String(toggle.ariaChecked !== 'true');
      } else if (action === 'inspect') inspectModalModel();
      else if (action === 'vision') testModalVision();
      else if (action === 'audio') testModalAudio();
    };
    if (selectedProviderId) $('modal_model_provider').value = selectedProviderId;
    updateManualModelRoute();
    showEvidence($('modal_model_vision_evidence'), visionEvidence());
  }
  function reasoningOptions(selected) {
    const levels = [...new Set(['low','medium','high','xhigh','max', ...selected])];
    return levels.map(level => `<span class="modality-option"><label><input type="checkbox" data-reasoning-level value="${esc(level)}" ${selected.includes(level) ? 'checked' : ''} data-editor-change="reasoning">${esc(level)}</label></span>`).join('');
  }
  function manualModelRoute() { const provider = $('modal_model_provider')?.value || ''; const entered = $('modal_model_upstream')?.value.trim() || ''; const prefix = provider + '/'; return provider && entered ? prefix + (entered.startsWith(prefix) ? entered.slice(prefix.length) : entered) : ''; }
  function updateManualModelRoute() {
    metadataController?.abort(); metadataController = null;
    const route = manualModelRoute();
    if (draftRoute !== null && route !== draftRoute) {
      inspected = null;
      imageEvidence = null;
      modalityEvidence = {};
      modalModalitiesSource = undefined;
      modalModalitiesEdited = false;
      modalReasoningLevels = modalReasoningSupport = modalReasoningSummarySupport = null;
      modalReasoningEdited = false;
      for (const id of ['modal_model_context','modal_model_output']) {
        const input = $(id);
        if (input && input.dataset?.source !== 'manual') {
          input.value = '';
          if (input.dataset) delete input.dataset.source;
        }
      }
      const modalities = $('modal_model_modalities');
      if (modalities) modalities.innerHTML = modalityOptions(['text'], route === editingModelId);
      $('modal_model_reasoning').innerHTML = reasoningOptions([]);
      showEvidence($('modal_model_vision_evidence'), visionEvidence());
    }
    draftRoute = route;
    if ($('modal_model_route')) $('modal_model_route').textContent = route || tr("models.generated_after_save");
    const state = getState();
    const provider = (state.providers || []).find(item => item.id === $('modal_model_provider')?.value);
    const localClaude = provider?.auth_mode === 'claude_login';
    const label = $('modal_model_upstream_label');
    const upstream = $('modal_model_upstream');
    const inspect = $('modal_model_context_inspect');
    if (label) label.textContent = localClaude ? tr("models.model_alias_or_full_id") : tr("models.upstream_model_name");
    if (upstream) upstream.placeholder = localClaude ? tr("models.enter_a_claude_code_model_alias_or_full_id") : tr("models.for_example_glm");
    const id = route.slice((provider?.id.length || 0) + 1);
    const profile = provider?.cpa === 'codex' ? state.codex_pool_models?.[id] : null;
    const model = state.models.find(item => item.id === route) || {};
    poolFast = provider?.cpa === 'codex' && (model.codex_priority ?? profile?.fast);
    $('modal_model_fast_row').hidden = !poolFast;
    $('modal_model_fast').ariaChecked = String(model.codex_default_fast === true);
    const input = $('modal_model_context');
    poolProfile = null;
    input.placeholder = '';
    if (profile?.reasoning_levels?.length || profile?.context_window) {
      const preview = codexPoolPreview(model, profile);
      poolProfile = {...profile, context_window:preview.default_context_window, max_context_window:preview.max_context_window};
      if (profile.context_window) {
        input.placeholder = poolProfile.context_window;
        input.value = model.codex_context_window ? preview.context_window : '';
        delete input.dataset.source;
      }
      if (profile.reasoning_levels.length) {
        const levels = preview.reasoning_levels.length ? preview.reasoning_levels.join(' / ') : tr('core.unavailable');
        $('modal_model_reasoning').textContent = levels;
      }
    }
    if (inspect) inspect.hidden = Boolean(localClaude || poolProfile);
    previewModalContext();
  }
  function previewModalContext() {
    const input = $('modal_model_context');
    const value = Number(input.value) || poolProfile?.context_window || 0;
    const existing = (getState().models || []).find(model => model.id === manualModelRoute()) || {};
    const model = {...existing, ...inspected, ...poolProfile};
    const options = {external:!poolProfile, custom:Boolean(input.value)};
    const source = input.dataset?.source === 'manual' || evidence(existing,'context_window').source === 'manual'
      ? {source:'manual'} : input.dataset?.source ? evidence(inspected,'context_window') : evidence(existing,'context_window');
    const preview = {...model, max_input_tokens: Number(inspected?.max_input_tokens ?? inspected?.input_token_limit) || Number(existing.max_input_tokens) || 0,
      output_limit: Number($('modal_model_output')?.value) || 0,
      capability_sources:{...model.capability_sources,context_window:source}};
    if (poolProfile?.context_window) {
      const maximum = poolProfile.max_context_window || poolProfile.context_window;
      const labels = [tr('models.catalog_limit')+compactContext(maximum), tr('models.default')+compactContext(poolProfile.context_window)];
      labels.push(tr('models.codex_uses', {context:compactContext(contextHelp.budget(preview,value,options)?.usable || 0)}));
      if (poolFast) labels.push('Fast');
      const hint = $('modal_model_context_evidence');
      hint.hidden = false;
      hint.textContent = labels.join(' · ');
    } else {
      const contextLabel = tr(value ? (source.input_only ? 'models.upstream_input_limit' : 'models.upstream_context') : 'models.context_unknown');
      showEvidence($('modal_model_context_evidence'), {text:poolFast ? contextLabel + ' · Fast' : contextLabel, evidence:source});
    }
    $('modal_model_context_usable').textContent = !poolProfile?.context_window && value ? tr('models.codex_uses', {context:compactContext(contextHelp.budget(preview,value,options)?.usable || 0)}) : '';
    const button = $('modal_model_context_help');
    if (button) { button.dataset.shadowHelp = contextHelp.describe(preview,value,options); button.setAttribute('aria-label',tr('models.context_compression_details')); }
  }
  async function inspectModalModel() {
    const provider = $('modal_model_provider').value, upstream = $('modal_model_upstream').value.trim();
    if (!provider || !upstream) return notice(tr("models.enter_a_provider_and_upstream_model_name"), true);
    if ((getState().providers || []).some(item => item.id === provider && item.auth_mode === 'claude_login')) return notice(tr("models.update_the_claude_code_model_list_in_model_settings"), true);
    metadataController?.abort(); metadataController = new AbortController();
    const controller = metadataController, root = $('model_editor');
    try {
      const result = await api('/api/models/metadata', {method:'POST',body:JSON.stringify({provider,model:upstream,include_evidence:true}),signal:controller.signal});
      if (controller.signal.aborted || $('model_editor') !== root) return;
      inspected = result;
      const existing = getState().models.find(model => model.id === manualModelRoute());
      for (const [node,field,value] of [[$('modal_model_context'),'context_window',result.context_window],
        [$('modal_model_output'),'output_limit',result.output_token_limit]]) {
        if (node.dataset.source === 'manual' || evidence(existing,field).source === 'manual') continue;
        if (Number(value) > 0) {
          node.value = value;
          node.dataset.source = evidence(result,field).source;
        }
      }
      previewModalContext();
      const route = routeImage(result);
      if (route && imageEvidence?.source !== 'observed') imageEvidence = route;
      const vision = visionStatus(result);
      if (Array.isArray(result.input_modalities) && vision !== 'unknown') {
        modalityEvidence = {...evidence(result,'input_modalities'),vision};
        if (!['manual','observed'].includes(modalModalitiesSource)) {
          $('modal_model_modalities').innerHTML = modalityOptions(result.input_modalities, manualModelRoute() === editingModelId);
          modalModalitiesSource = modalityEvidence.source;
          modalModalitiesEdited = true;
        }
      }
      showEvidence($('modal_model_vision_evidence'), visionEvidence());
      if (result.reasoning_levels?.length && !modalReasoningEdited && evidence(existing,'reasoning_levels').source !== 'manual') {
        modalReasoningLevels = result.reasoning_levels;
        $('modal_model_reasoning').innerHTML = reasoningOptions(modalReasoningLevels);
      }
      if (typeof result.supports_reasoning === 'boolean' && evidence(existing,'supports_reasoning').source !== 'manual') modalReasoningSupport = result.supports_reasoning;
      if (typeof result.supports_reasoning_summaries === 'boolean' && evidence(existing,'supports_reasoning_summaries').source !== 'manual') modalReasoningSummarySupport = result.supports_reasoning_summaries;
      notice(tr("models.capabilities_checked"));
    } catch (error) { if (!controller.signal.aborted && $('model_editor') === root) notice(tr("models.fetch_failed") + upstreamErrorText(error),true); }
  }
  async function saveManualModel(config) {
    const candidate = config.copy();
    const root = $('model_editor');
    const provider = $('modal_model_provider').value;
    const entered = $('modal_model_upstream').value.trim();
    if (!provider || !entered) throw new Error(tr("models.provider_and_upstream_model_name_are_required"));
    const prefix = provider + '/';
    const upstream = entered.startsWith(prefix) ? entered.slice(prefix.length) : entered;
    const id = prefix + upstream;
    const previous = candidate.models.find(m => m.id === editingModelId);
    const sameRoute = previous?.id === id;
    const discovered = inspected || getState().models.find(item => item.id === id);
    const contextSource = $('modal_model_context').dataset.source;
    const outputSource = $('modal_model_output').dataset.source;
    const contextWindow = Number($('modal_model_context').value) || 0;
    const maximum = poolProfile?.max_context_window || poolProfile?.context_window;
    if (maximum && contextWindow > maximum) throw new Error(tr('models.catalog_limit')+maximum);
    const outputText = $('modal_model_output').value.trim();
    const outputLimit = outputText ? Number(outputText) : 0;
    if (outputText && (!/^\d+$/.test(outputText) || !Number.isSafeInteger(outputLimit) || outputLimit<=0)) throw new Error(tr('models.invalid_output_limit'));
    const collision = candidate.models.find(m => m.id === id && m.id !== editingModelId);
    if (collision) throw new Error(tr("models.that_model_route_already_exists_and_cannot_overwrite_another"));
    const imageChecked = Boolean(document.querySelector('[data-modality][value="image"]:checked'));
    const kept = (inspected?.input_modalities || (sameRoute ? previous.input_modalities : []) || []).filter(value => !COMMON_MODALITIES.includes(value));
    const modalities = [...new Set([...document.querySelectorAll('[data-modality]:checked')].map(input => input.value).concat(kept))].filter(value => value !== 'image');
    if (modalities.length > 16 || modalities.some(value => !/^[a-z0-9][a-z0-9._:-]{0,63}$/.test(value) || value === 'image')) {
      throw new Error(tr("models.invalid_input_modality_use_the_vision_selector_for_images"));
    }
    if (imageChecked) modalities.push('image');
    if (!modalities.length) modalities.push('text');
    if (modalities.length > 16) throw new Error(tr("models.input_modalities_cannot_exceed_16_entries"));
    const levels = modalReasoningEdited ? [...document.querySelectorAll('[data-reasoning-level]:checked')].map(input => input.value) : (modalReasoningLevels || previous?.reasoning_levels || []);
    const support = levels.length ? true : (modalReasoningSupport ?? previous?.supports_reasoning ?? null);
    const summarySupport = typeof modalReasoningSummarySupport === 'boolean' ? modalReasoningSummarySupport : (previous?.supports_reasoning_summaries ?? null);
    const model = {
      ...(sameRoute ? previous : {}), id, provider, upstream_id:upstream,
      display_name:previous?.display_name || upstream, description:previous?.description || '',
      family_id:previous?.family_id || '', supports_reasoning:support,
      ...(typeof discovered?.codex_priority === 'boolean' ? {codex_priority:discovered.codex_priority} : {}),
      ...(discovered?.codex_max_context_window > 0 ? {codex_max_context_window:discovered.codex_max_context_window} : {}),
      supports_reasoning_summaries:summarySupport, reasoning_levels:levels,
      context_window:contextWindow,
      ...(Number(inspected?.max_input_tokens ?? inspected?.input_token_limit) > 0
        ? {max_input_tokens:Number(inspected.max_input_tokens ?? inspected.input_token_limit)} : {}),
      output_limit:outputLimit,
      input_modalities:!modalModalitiesEdited && sameRoute && previous.input_modalities ? previous.input_modalities : modalities, created_at:previous?.created_at || 0,
      ...(imageEvidence ? {image_input:imageEvidence} : {}),
      capability_sources:{...(sameRoute ? previous.capability_sources : {}),
        ...(contextSource && contextSource !== 'manual' ? {context_window:evidence(inspected,'context_window')} : {}),
        ...(inspected?.capability_sources?.max_input_tokens ? {max_input_tokens:evidence(inspected,'max_input_tokens')} : {}),
        ...(contextSource === 'manual' ? {context_window:{source:'manual'}} : {}),
        ...(outputSource ? {output_limit:outputSource === 'manual' ? {source:'manual'} : evidence(inspected,'output_limit')} : {}),
        ...(modalModalitiesEdited ? {input_modalities:['manual','observed'].includes(modalModalitiesSource) ? {source:modalModalitiesSource} : evidence(inspected,'input_modalities')} : {}),
        ...(modalReasoningEdited ? {reasoning_levels:{source:'manual'}, supports_reasoning:{source:'manual'}} :
          Object.fromEntries(['reasoning_levels','supports_reasoning','supports_reasoning_summaries']
            .filter(field => inspected?.capability_sources?.[field] && evidence(previous,field).source !== 'manual')
            .map(field => [field,evidence(inspected,field)])))},
      enabled:previous ? previous.enabled : true,
    };

    if (poolFast && $('modal_model_fast').ariaChecked === 'true') model.codex_default_fast = true;
    else delete model.codex_default_fast;
    if (poolProfile?.context_window) {
      model.context_window = sameRoute ? previous.context_window : 0;
      if (contextWindow) model.codex_context_window = contextWindow;
      else delete model.codex_context_window;
      if (sameRoute) model.capability_sources.context_window = evidence(previous,'context_window');
    }
    if (editingModelId && editingModelId !== id) {
      candidate.models = candidate.models.filter(m => m.id !== editingModelId);
      movePresentation(editingModelId, id, candidate);
    }
    const index = candidate.models.findIndex(m => m.id === id);
    if (index >= 0) candidate.models[index] = model; else candidate.models.push(model);
    await config.save(previous ? tr("models.model_updated") : tr("models.model_added"), candidate);
    if ($('model_editor') === root) {
      editingModelId = ''; modalReasoningLevels = null;
      modalReasoningSupport = null; modalReasoningSummarySupport = null;
    }
  }
  return {open:openManualModelModal, stop};
}
