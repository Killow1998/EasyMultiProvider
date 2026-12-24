function createProviderBalances({getState,api,esc,tr,notice,render}) {
  const pending = new Set();
  const record = id => getState().provider_balances?.[id];
  const isBusy = id => pending.has(record(id)?.identity);
  const errorText = code => tr('services.' + code);
  function status(id) {
    const entry = record(id);
    if (!entry) return null;
    const observed = entry.observation;
    const amount = (observed?.balance?.amounts || []).map(({currency,available}) =>
      new Intl.NumberFormat(document.documentElement.lang,{style:'currency',currency,maximumFractionDigits:2}).format(available)).join(' · ');
    const busy = entry.refreshable && (isBusy(id) || !observed);
    const error = observed?.error_code ? errorText(observed.error_code) : observed?.error_message;
    const lastSuccess = observed?.balance_at ?? (amount && !error ? observed?.observed_at : null);
    const checked = lastSuccess ? tr('services.balance_last_success',{time:new Date(lastSuccess * 1000).toLocaleString(document.documentElement.lang)}) : '';
    const activity = busy ? tr(amount ? 'services.balance_refreshing' : 'services.balance_loading') : '';
    const label = amount || activity || tr(entry.refreshable || error ? 'services.balance_unavailable' : 'services.provider_billing');
    const title = [activity, checked, error].filter(Boolean).join('\n') || tr(entry.refreshable ? 'services.account_balance' : 'services.balance_in_console');
    return {label, title, checked, error, busy, billingUrl:entry.billing_url};
  }
  function indicators(view) {
    return (view.busy ? '<span class="balance-spinner" aria-hidden="true"></span>' : '')
      + (view.error ? '<span class="balance-warning" aria-hidden="true">!</span>' : '');
  }
  function segment(id) {
    const view = status(id);
    if (!view) return '';
    return `<span class="account-segment account-credit service-balance" title="${esc(view.title)}"><span class="credit-mark" aria-hidden="true">C</span><strong>${esc(view.label)}</strong>${indicators(view)}</span>`;
  }
  function updateDetails(node) {
    if (!node) return;
    const view = status(node.dataset.providerBalance);
    const html = view ? `<div class="provider-balance-details"><div><strong class="service-balance" title="${esc(view.title)}">${esc(view.label)}${indicators(view)}</strong>${view.checked ? `<small class="muted">${esc(view.checked)}</small>` : ''}${view.error ? `<small class="balance-warning">${esc(view.error)}</small>` : ''}</div><a class="button secondary" href="${esc(view.billingUrl)}" target="_blank" rel="noopener noreferrer">${tr('services.official_billing')} ↗</a></div>` : '';
    if (node.dataset.balanceMarkup !== html) {
      node.dataset.balanceMarkup = html;
      node.innerHTML = html;
    }
  }
  function project(previous, next) {
    if (!next) return next;
    return Object.fromEntries(Object.entries(next).map(([id, entry]) => {
      const old = previous?.[id];
      if (old?.identity === entry.identity && old.observation && (!entry.observation || old.observation.observed_at > entry.observation.observed_at)) {
        return [id,{...entry, observation:old.observation}];
      }
      return [id,entry];
    }));
  }
  async function refresh(id,announce=true,force=true) {
    const entry = record(id);
    if (!entry?.refreshable || isBusy(id)) return false;
    const {identity, observation} = entry, {instance} = getState();
    pending.add(identity);
    render();
    try {
      const result = await api('/api/providers/' + encodeURIComponent(id) + '/balance',{method:'POST',body:JSON.stringify({force})});
      const current = record(id);
      if (getState().instance !== instance || current?.identity !== identity || result.identity !== identity) return false;
      if (current.observation?.observed_at > result.observation.observed_at) return !current.observation.error_code;
      current.observation = result.observation;
      const failed = result.observation.error_code;
      if (announce) notice(failed ? errorText(failed) : tr('services.balance_refreshed'), Boolean(failed), result.feedbackIssue);
      return !failed;
    } catch (error) {
      const current = record(id);
      if (getState().instance !== instance || current?.identity !== identity) return false;
      const old = current.observation;
      if (old !== observation && old?.observed_at > (observation?.observed_at ?? 0)) return false;
      const balance_at = old?.balance_at ?? (old?.balance ? old.observed_at : null);
      current.observation = {...old, balance_at, observed_at:old?.observed_at ?? 0, error_code:null, error_message:error.message};
      if (announce) notice(error.message,true);
      return false;
    } finally {
      pending.delete(identity);
      render();
    }
  }
  function sync() {
    for (const [id,entry] of Object.entries(getState().provider_balances || {})) {
      if (entry.refreshable && !isBusy(id) && Date.now() / 1000 - (entry.observation?.observed_at || 0) >= 60) void refresh(id,false,false);
    }
  }
  function description(id) {
    const view = status(id);
    return view ? [view.label,view.title].join(' · ') : '';
  }
  return {segment,description,updateDetails,project,refresh,sync,isBusy,canRefresh:id=>Boolean(record(id)?.refreshable)};
}
