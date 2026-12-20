function createReportQuery({api, onState, onResult}) {
  let revision = 0, controller = null, deferred = null;
  function whenIdle(callback) {
    if (controller) deferred = callback;
    else callback();
  }
  async function run(path, options = {}) {
    deferred = null;
    const selected = ++revision;
    controller?.abort();
    controller = new AbortController();
    onState(true, '');
    let error = '';
    try {
      const onProgress=progress=>{
        if (selected === revision && controller) onState(true, '', progress);
      };
      const result = await api(path, {...options, signal:controller.signal,onProgress});
      if (selected === revision) onResult(result);
    } catch (failure) {
      if (selected === revision && failure.name !== 'AbortError') error = failure.message;
    } finally {
      if (selected === revision) {
        controller = null;
        onState(false, error);
        const next = deferred;
        deferred = null;
        next?.();
      }
    }
  }
  function cancel() { deferred = null; revision++; controller?.abort(); controller = null; onState(false, ''); }
  return {run, cancel, whenIdle};
}

function setReportState(root, loading, error, tr, progress) {
  root.setAttribute('aria-busy', String(loading));
  const status = root.querySelector('[data-report-status]');
  const label=progress ? tr("reports.query_progress",{
    percent:progress.total ? Math.floor(progress.completed/progress.total*100) : 100,
  }) : tr("reports.loading");
  status.textContent = loading ? label : error;
  if (loading) {
    const bar=document.createElement('progress');
    if(progress){bar.max=progress.total || 1; bar.value=progress.total ? progress.completed : 1;}
    bar.setAttribute('aria-label',label);
    status.append(bar);
  }
  status.dataset.loading = String(loading);
  for (const button of root.querySelectorAll('[data-report-action]')) {
    button.disabled = loading;
    button.classList.toggle('report-loading', loading && button.dataset.reportAction === 'refresh');
  }
}
