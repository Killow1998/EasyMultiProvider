function createCallReports({api, getActivity, getState, openModal, $, esc, tr, modelDisplayName, serviceName, getLanguage, periodPickerHtml, registerPeriodPicker, feedbackShortcut = () => ''}) {
  let current = null, timer = null, disposeOutcomes = () => {};
  const n = value => typeof value === 'number' && Number.isFinite(value) && value >= 0 ? value : null;
  const number = value => n(value) === null ? '—' : value.toLocaleString();
  const seconds = value => n(value) === null ? '—' : (value / 1000).toFixed(2) + ' s';
  const tps = value => n(value) === null ? '—' : value.toFixed(1) + ' token/s';
  const tier = value => {
    if (['default','standard'].includes(value)) return tr('reports.tier_standard');
    if (value === 'ultrafast') return tr('reports.tier_ultrafast');
    if (['priority','fast'].includes(value)) return tr('reports.tier_fast');
    return value && value !== 'unknown' ? value : tr('reports.tier_unconfirmed');
  };
  const effort = value => {
    if (['missing','null'].includes(value)) return tr('reports.not_specified');
    return value && !['unknown','invalid_type'].includes(value) ? value : tr('reports.not_reported');
  };
  const rate = (cached, input) => n(cached) !== null && n(input) > 0 && cached <= input ? (cached / input * 100).toFixed(1) + '%' : '—';
  const status = value => ({active:tr("reports.responding"),completed:tr("reports.completed_2"),failed:tr("reports.failed_2"),cancelled:tr("reports.cancelled"),interrupted:tr("reports.interrupted_2"),disconnected:tr("reports.disconnected_2"),recovery_required:tr("reports.history_resend_requested"),unknown:tr("reports.outcome_not_recorded")})[value] || '—';
  const evidence = value => ({same:tr("reports.names_match"),mapped:tr("reports.configured_mapping"),different:tr("reports.names_differ"),conflict:tr("reports.conflicting_declarations"),missing:tr("reports.not_reported")})[value] || tr("reports.not_reported");
  const time = value => n(value) === null ? '—' : new Date(value * 1000).toLocaleString(getLanguage() === 'en' ? 'en-US' : 'zh-CN', {hour12:false});
  const {outcomes,bindOutcomes,errorSource} = createCallOutcomes({esc,tr,number,time});
  const definition = label => label === 'TTFT' ? tr("reports.time_to_first_content") : label === tr("reports.generation_tps") ? tr("reports.generation_speed_definition") : label === tr("reports.turn_tool_time") ? tr("reports.turn_tool_time_definition") : label === tr("reports.end_to_end_tps") ? tr("reports.output_tokens_divided_by_the_full_operation_duration_including") : '';
  const field = (label, value, outcome = false, exact = '') => `<div class="call-fact"${outcome ? ' data-call-outcomes tabindex="0"' : ''}><span title="${esc(definition(label))}">${esc(label)}</span><strong${exact ? ` title="${esc(exact)}"` : ''}>${esc(value)}</strong></div>`;
  const usageField = (label,value,usd=false) => {
    const formatted=compactUsage(value,usd);
    return field(label,formatted.text,false,formatted.title);
  };
  function resultText(row) {
    if (row.state === 'recovery_required' && row.recovery_request_id) return tr('reports.history_resend_completed');
    const attempts = n(row.attempts), retries = attempts === null ? null : Math.max(0,attempts-1);
    if (row.state === 'completed') return retries > 0 ? tr(retries === 1 ? "reports.completed_after_one_retry" : "reports.completed_after_retry",{count:number(retries)}) : '';
    if (!['failed','interrupted','cancelled'].includes(row.state)) return '';
    if (row.output_emitted === true || row.tool_activity === true) return tr("reports.output_arrived_before_interruption_check_the_task_before_retrying");
    const wait = n(row.retry_after_seconds);
    const sent = retries === null ? '' : retries > 0 ? tr("reports.retries_sent",{count:number(retries)}) : tr("reports.no_retry_sent");
    if (wait !== null) return [tr("reports.upstream_retry_after",{seconds:number(wait)}),sent].filter(Boolean).join(' ');
    if (row.failure_reason === 'quota_exhausted') return [tr('reports.quota_exhausted'),sent].filter(Boolean).join(' ');
    if (row.error_class === 'rate_limit') return [tr("reports.the_upstream_is_rate_limiting_requests_check_quota_and"),sent].filter(Boolean).join(' ');
    return retries > 0 ? sent : '';
  }
  const reviewModel = 'codex-auto-review';
  function callModel(row) {
    return row.session_kind === 'review' || row.upstream_model === reviewModel ? reviewModel : row.model_id;
  }
  function recordHtml(row) {
    const sessionId = row.thread_id || row.session_id || '';
    const caller = row.caller_name || (['local','shared'].includes(row.caller_id) ? tr('gateway.source_'+row.caller_id) : '');
    const client = [caller,row.client_kind].filter(Boolean).join(' · ');
    const session = row.session_name || sessionId.slice(0,12) || row.caller_name || row.client_kind || tr('reports.api_call');
    const selected = modelDisplayName(row.selected_name || row.client_model || row.model_id);
    const operation = ({composer_predictions:tr('reports.composer_predictions'),sidechat:tr('reports.bill_sidechat')})[row.session_kind]
      || ({image_generation:tr("reports.image_generation"),image_edit:tr("reports.image_edit"),agent_task_recovery:tr("reports.agent_task_recovery"),history_summary:tr('reports.history_summary'),memory_extraction:tr('reports.memory_extraction'),memory_consolidation:tr('reports.memory_consolidation')})[row.route];
    const returned = row.response_model || (row.state === 'active' ? tr("reports.awaiting_response") : '—');
    const review = callModel(row) === reviewModel;
    const subtitle = review
      ? [selected, serviceName(row.account_id || row.provider_id, row.provider_name)].filter(Boolean).join(' · ')
      : (operation ? operation + ' · ' : '') + tr("reports.reported") + ': ' + returned;
    const selectedLabel = ['image_generation','image_edit'].includes(row.route) ? 'reports.image_model'
      : operation ? 'reports.operation_model' : 'reports.selected_in_codex';
    const models = [operation ? field(tr("reports.operation"),operation) : '',field(tr(selectedLabel), selected),field(tr("reports.sent_upstream"),row.upstream_model || '—'),field(tr("reports.reported_upstream"),returned),field(tr('reports.requested_effort'),effort(row.requested_effort)),field(tr('reports.reported_effort'),effort(row.reported_effort)),field(tr('reports.requested_tier'),row.requested_service_tier === null ? tr('reports.not_specified') : row.requested_service_tier === undefined ? tr('reports.not_reported') : tier(row.requested_service_tier)),field(tr('reports.reported_tier'),tier(row.reported_service_tier))].join('');
    const inputs = n(row.input_tokens), outputs = n(row.output_tokens), cached = n(row.cached_input_tokens), written = n(row.cache_write_tokens), cost = row.pricing?.price_issue ? null : n(row.pricing?.cost_nanos);
    const uncached = inputs !== null && cached !== null && written !== null && cached + written <= inputs ? inputs - cached - written : null;
    const estimateLabel = tr('reports.api_estimate_usd');
    const estimate = row.pricing?.price_issue === 'composer_prediction_no_api_estimate'
      ? field(estimateLabel,tr('reports.composer_prediction_no_api_estimate'))
      : usageField(estimateLabel,cost === null ? null : cost/1e9,true);
    const usage = [usageField(tr("reports.input_tokens"),inputs),usageField(tr("reports.output_tokens"),outputs),usageField(tr("reports.cache_read"),cached),usageField(tr("reports.cache_write"),written),usageField(tr("reports.uncached_input"),uncached),usageField(tr("reports.reasoning_tokens"),n(row.reasoning_tokens)),field(tr("reports.input_cache_rate"),rate(cached,inputs)),field(tr("reports.output_cache_rate"),tr("reports.not_applicable")),estimate].join('');
    const performance = [field(tr("reports.duration"),seconds(row.duration_ms)),field('TTFT',seconds(row.first_content_ms)),field(tr("reports.end_to_end_tps"),tps(row.tokens_per_second)),field(tr("reports.generation_tps"),tps(row.generation_tokens_per_second)),field(tr("reports.turn_tool_time"),n(row.turn_tool_ms) === null ? esc(tr("reports.timing_unavailable")) : seconds(row.turn_tool_ms)),field(tr("reports.attempts"),number(row.attempts))].join('');
    const declarations = (row.model_declarations || []).map(item => `<li><code>${esc(/^service-[a-f0-9]{8}\//i.test(item.model) ? modelDisplayName(item.model) : item.model)}</code> · ${esc(item.source)}${item.terminal ? ' · '+tr("reports.terminal") : ''}</li>`).join('');
    const retries = (row.retries || []).map(item => {
      const wait = n(item.retry_after_seconds) !== null ? tr("reports.upstream_retry_after",{seconds:number(item.retry_after_seconds)}) : n(item.delay_ms) > 0 ? tr("reports.retry_wait_planned",{duration:seconds(item.delay_ms)}) : '';
      return `<li>${esc(time(item.at))} · ${esc(item.reason)} · ${esc(item.status)}${wait ? ' · '+esc(wait) : ''}</li>`;
    }).join('');
    const blockedAnswer = row.route === 'history_summary' && row.answer_not_sent === true;
    const feedback = ['failed','interrupted','recovery_required'].includes(row.state) ? feedbackShortcut(row.request_id) : '';
    const result = [blockedAnswer ? tr('reports.summary_blocked_answer') : '', resultText(row)].filter(Boolean).join(' ');
    return `<details class="call-record" data-call-id="${esc(row.request_id+':'+(row.route || 'responses'))}"><summary><span class="call-session">${esc(session)}<small>${esc(time(row.started_at))}</small></span><span class="call-model">${esc(review ? tr('reports.bill_review') : selected)}<small>${esc(subtitle)}</small></span><span>${esc(status(row.state))}</span><span>${compactUsage(inputs).html} / ${compactUsage(outputs).html}<small>${tr("reports.input_output")}</small></span><span>${rate(cached,inputs)}<small>${tr("reports.cache_rate")}</small></span><span>${seconds(row.duration_ms)}<small>TTFT ${seconds(row.first_content_ms)} · TPS ${tps(row.generation_tokens_per_second)}</small></span></summary><section class="call-detail">${feedback}${result ? '<p class="call-result">'+esc(result)+'</p>' : ''}<h3>${tr("reports.session_and_models")}</h3><div class="call-facts">${client ? field(tr("reports.client"),client) : ''}${field(tr("reports.session"),row.session_name || (sessionId ? session : tr("reports.session_not_provided")))}${field(tr("reports.session_id"),sessionId || '—')}${field(tr("reports.parent_session"),row.parent_thread_id || '—')}${field(tr("reports.turn"),row.turn_id || '—')}${models}${field(tr("reports.model_declaration"),evidence(row.model_name_status))}</div><h3>${tr("usage")}</h3><div class="call-facts">${usage}</div><h3>${tr("diagnostics")}</h3><div class="call-facts">${performance}</div><details class="call-technical"><summary>${tr("reports.technical_details")}</summary><div class="call-facts">${field(tr("reports.request_id"),row.request_id)}${field(tr("reports.service"),serviceName(row.account_id || row.provider_id, row.provider_name))}${field(tr("reports.transport"),row.transport || '—')}${field(tr("reports.protocol"),row.resolved_protocol || '—')}${field(tr("reports.upstream_status"),row.response_status || status(row.state))}${field(tr("reports.delivery"),row.delivery?.delivery || '—')}${field(tr("reports.error_source"),errorSource(row.error_origin))}${field(tr("reports.failure_reason"),row.failure_reason || row.error_code || row.error_class || '—')}</div>${declarations ? '<ul>'+declarations+'</ul>' : ''}${retries ? '<h3>'+tr("reports.retries")+'</h3><ol>'+retries+'</ol>' : ''}</details></section></details>`;
  }
  function modelOptions(state, label) {
    const choices = [[reviewModel,tr('reports.bill_review')]];
    for (const row of state.models || []) {
      if (row.id !== reviewModel) choices.push([row.id,label(row)]);
    }
    return choices;
  }
  function toolbar() {
    const state = getState() || {};
    const services = [['',tr("reports.all_services")],['account:@native','Native'],...(state.accounts || []).filter(row => !row.native).map(row => ['account:'+row.id,row.name || serviceName(row.id)]),...(state.providers || []).map(row => ['provider:'+row.id,row.name || serviceName(row.id)])];
    const models = modelOptions(state, row => row.upstream_id || row.id);
    if (current.filters.model && !models.some(([id]) => id === current.filters.model)) models.push([current.filters.model,current.filters.model]);
    const options = values => values.map(([value,label]) => `<option value="${esc(value)}">${esc(label)}</option>`).join('');
    return `${periodPickerHtml('calls', ['1d','7d','30d'])}<div class="call-toolbar"><select data-call-filter="service" aria-label="${tr("reports.service")}">${options(services)}</select><select data-call-filter="category" aria-label="${tr("reports.source")}">${options([['',tr("reports.all_sources")],['native','Native'],['subscription',tr("services.subscription")],['external','API'],['unknown',tr("reports.unlinked")]])}</select><select data-call-filter="model" aria-label="${tr("reports.model")}">${options([['',tr("reports.all_models")],...models])}</select><select data-call-filter="state" aria-label="${tr("reports.status")}">${options([['',tr("reports.all_states")],['completed',tr("reports.completed_2")],['failed',tr("reports.failed_2")],['interrupted',tr("reports.interrupted_2")],['cancelled',tr("reports.disconnected_2")],['recovery_required',tr("reports.history_resend_requested")],['unknown',tr("reports.outcome_not_recorded")]])}</select><input data-call-filter="session" placeholder="${tr("reports.session_id")}" aria-label="${tr("reports.session_id")}"></div><div class="report-tabs" role="group" aria-label="${tr("reports.view")}">${current.performance ? ['overview','models','calls'].map((view,index) => `<button type="button" class="secondary" data-call-view="${view}">${[tr("reports.overview"),tr("models_routes"),tr("reports.calls")][index]}</button>`).join('') : ''}</div><div class="report-status" data-report-status role="status" aria-live="polite"></div><div data-call-content></div>`;
  }
  const performance = createPerformanceView({esc,tr,getLanguage,number,seconds,tps,rate,outcomes,bindOutcomes,definition});
  function summaryHtml(report) { return performance.html(report,current?.metric || 'calls'); }
  function modelHtml(report) {
    const rows = (report.models || []).map(row => `<tr><td><code>${esc(row.upstream_model || (row.model_id || '—'))}</code><small>${esc(serviceName(row.account_id || row.provider_id))} · ${esc(tier(row.speed_mode))} · ${esc(effort(row.requested_effort))}${row.reported_effort && row.reported_effort !== row.requested_effort ? ' → '+esc(effort(row.reported_effort)) : ''}</small></td><td>${number(row.calls)}</td><td>${seconds(row.duration_ms)}</td><td>${seconds(row.ttft_ms)}</td><td>${tps(row.tokens_per_second)}</td></tr>`).join('');
    return `<div class="usage-table"><table><thead><tr>${[['model',tr("reports.model_service")],['calls',tr("reports.calls")],['duration',tr("reports.mean_duration")],['ttft','TTFT'],['tps','TPS']].map(([key,label]) => '<th><button type="button" class="secondary" data-call-sort="'+key+'">'+label+(current.modelsSort === key ? (key === 'model' ? ' ↑' : ' ↓') : '')+'</button></th>').join('')}</tr></thead><tbody>${rows}</tbody></table></div><div class="call-pages"><button type="button" class="secondary" data-call-action="models-previous" ${report.models_offset ? '' : 'disabled'}>‹</button><span>${number(report.models_total)} ${tr("reports.groups")}</span><button type="button" class="secondary" data-call-action="models-next" ${report.models_offset + report.models_limit < report.models_total ? '' : 'disabled'}>›</button></div>`;
  }
  function matches(row, filters) {
    return (!filters.category || row.usage_category === filters.category) && (!filters.provider || row.provider_id === filters.provider) && (!filters.account || row.account_id === filters.account) && (!filters.model || callModel(row) === filters.model) && (!filters.models?.length || filters.models.includes(row.model_id)) && (!filters.session || (row.thread_id || row.session_id) === filters.session) && (!filters.state || row.state === filters.state);
  }
  function render(target, report) {
    if (target.ownerDocument.querySelector('.call-outcome-dialog[open]')) return;
    const focused = target.ownerDocument?.activeElement;
    const focus = focused && target.contains(focused) && ['callMetric','callSort'].find(key => focused.dataset[key]);
    const open = new Set([...target.querySelectorAll('details[data-call-id][open]')].map(node => node.dataset.callId));
    const scrollLeft = target.querySelector('.call-records')?.scrollLeft || 0;
    const active = current.offset === 0 ? (getActivity()?.requests || []).filter(row => row.state === 'active' && matches(row,current.filters) && row.started_at >= report.start && row.started_at <= report.end) : [];
    const ids = new Set(active.map(row => row.request_id));
    const rows = [...active,...(report.records || []).filter(row => !ids.has(row.request_id))];
    const pages = `<div class="call-pages"><button type="button" class="secondary" data-call-action="previous" ${report.offset ? '' : 'disabled'}>‹</button><span>${number(report.total)} ${tr("reports.records")}</span><button type="button" class="secondary" data-call-action="next" ${report.offset + report.limit < report.total ? '' : 'disabled'}>›</button></div>`;
    $(current.id).querySelectorAll('[data-call-view]').forEach(button => {
      const active = button.dataset.callView === current.view;
      button.classList.toggle('active', active);
      button.setAttribute('aria-pressed', String(active));
    });
    const content = current.view === 'models' ? modelHtml(report) : current.view === 'overview' ? summaryHtml(report) : `<div class="call-records">${rows.map(recordHtml).join('')}</div>` + pages;
    disposeOutcomes();
    performance.stop();
    target.innerHTML = (rows.length || current.view !== 'calls' ? content : `<p class="muted">${tr("reports.no_calls_recorded")}</p>${pages}`);
    const records = target.querySelector('.call-records'); if (records) records.scrollLeft = scrollLeft;
    disposeOutcomes = () => {};
    if(current.view === 'overview') performance.bind(target,report,current.metric || 'calls');
    target.querySelectorAll('details[data-call-id]').forEach(node => { node.open = open.has(node.dataset.callId); });
    if (focus) target.querySelectorAll('button').forEach(button => {
      if (button.dataset[focus] === focused.dataset[focus]) button.focus();
    });
  }
  function load() {
    if (!current || !$(current.id)) return;
    const {models,...filters} = current.filters;
    const query = new URLSearchParams({...filters,offset:current.offset,limit:50,models_offset:current.modelsOffset,models_sort:current.modelsSort});
    for (const model of models || []) query.append('models',model);
    return current.query.run('/api/calls?'+query);
  }
  function refresh() {
    if (!current || !$(current.id) || timer !== null) return;
    timer = setTimeout(() => { timer = null; current?.query.whenIdle(load); },200);
  }
  function live() { if (current?.report && $(current.id)) render($(current.id).querySelector('[data-call-content]'),current.report); }
  function stop() { performance.stop(); disposeOutcomes(); disposeOutcomes = () => {}; current?.query.cancel(); current = null; if (timer !== null) clearTimeout(timer); timer = null; }
  function mount(id, filters = {}, performance = false, report = null) {
    if (report && current?.id === id) {
      if (JSON.stringify(current.filters) !== JSON.stringify(filters)) {
        current.query.cancel();
        current.filters = {...filters}; current.offset = 0; current.modelsOffset = 0;
      }
      if (current.offset === 0) {
        current.report = report;
        render($(id).querySelector('[data-call-content]'),report);
      } else if (current.seedReport !== report) current.query.whenIdle(load);
      current.seedReport = report;
      return;
    }
    stop();
    const root = $(id); if (!root) return;
    current = {id,filters:{...filters},offset:0,modelsOffset:0,modelsSort:'calls',view:performance ? 'overview' : 'calls',performance};
    root.innerHTML = report ? '<div class="report-status" data-report-status role="status" aria-live="polite"></div><div data-call-content></div>' : toolbar();
    const selected = current;
    current.query = createReportQuery({api,
      onState:(loading,error,progress) => setReportState(root,loading,error,tr,progress),
      onResult:report => { selected.report = report; render(root.querySelector('[data-call-content]'),report); },
    });
    if (!report) {
      for (const field of ['model','state','session','category']) { if (filters[field]) root.querySelector(`[data-call-filter="${field}"]`).value = filters[field]; }
      root.querySelector('[data-call-filter="service"]').value = filters.provider ? 'provider:'+filters.provider : filters.account ? 'account:'+filters.account : '';
    }
    root.onchange = event => {
      if (!current || current.id !== id) return;
      const field = event.target.dataset.callFilter; if (!field) return;
      const value = event.target.value;
      current.offset = 0; current.modelsOffset = 0;
      if (field === 'service') { delete current.filters.provider; delete current.filters.account; if (value) { const index = value.indexOf(':'); current.filters[value.slice(0,index)] = value.slice(index+1); } }
      else if (value) current.filters[field] = value; else delete current.filters[field];
      void load();
    };
    root.onclick = event => {
      const button = event.target.closest('[data-call-action],[data-call-view],[data-call-metric],[data-call-sort]'); if (!button || !current) return;
      if (button.dataset.callSort) { current.modelsSort=button.dataset.callSort; current.modelsOffset=0; void load(); return; }
      if (button.dataset.callMetric) { current.metric = button.dataset.callMetric; if (current.report) render(root.querySelector('[data-call-content]'),current.report); return; }
      if (button.dataset.callView) { current.view = button.dataset.callView; if (current.report) render(root.querySelector('[data-call-content]'),current.report); return; }
      if (button.dataset.callAction === 'models-next') current.modelsOffset += 50;
      if (button.dataset.callAction === 'models-previous') current.modelsOffset = Math.max(0,current.modelsOffset-50);
      if (button.dataset.callAction === 'next') current.offset += 50;
      if (button.dataset.callAction === 'previous') current.offset = Math.max(0,current.offset-50);
      void load();
    };
    if (report) { current.report = report; current.seedReport = report; render(root.querySelector('[data-call-content]'),report); return; }
    const range = filters.start !== undefined || filters.end !== undefined
      ? {start:filters.start ?? 0,end:filters.end ?? Date.now()/1000} : null;
    registerPeriodPicker('calls','1d', period => {
      current.filters.start = period.start; current.filters.end = period.end;
      current.offset = 0; current.modelsOffset = 0;
      return load();
    },range);
  }
  function open(filters = {}, navigation = {}) { openModal(tr("reports.call_details"),'<div id="call_report"></div>','',null,null,navigation); mount('call_report',filters); }
  function openActivity(element) {
    const id = element.dataset.activityId || '';
    const kind = element.dataset.activityKind;
    const filters = kind === 'provider' ? {provider:id} : kind === 'account' ? {account:id} : {model:id};
    if (kind === 'models') {
      let ids = [];
      try { ids = JSON.parse(element.dataset.activityModels || '[]'); } catch (_) {}
      filters.models = Array.isArray(ids) ? ids.slice(0,64).filter(id => typeof id === 'string') : [];
      delete filters.model;
    }
    open(filters);
  }
  function normalize(value) {
    if (!Array.isArray(value)) return [];
    return value.slice(0,128).filter(record => record && typeof record.model_id === 'string' && typeof record.request_id === 'string')
      .map(record => ({...record,retries:Array.isArray(record.retries) ? record.retries.slice(0,16) : []}));
  }
  return {open,openActivity,modelOptions,normalize,mount,refresh,live,stop,recordHtml,number,seconds,tps,rate,outcomes,bindOutcomes};
}
