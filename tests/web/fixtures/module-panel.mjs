const revision = new URL(import.meta.url).searchParams.get('revision');
const record = event => {
  (window.panelFixtureLog ??= []).push([revision, event]);
  window.dispatchEvent(new Event('panel-fixture-record'));
};
record('evaluated');

export function mount(root, context) {
  record('mount');
  root.innerHTML = `<style>#panel-probe { color: rgb(1, 2, 3); background: var(--accent); }</style>
    <label>Panel draft <input id="panel-probe"></label>
    <button type="button" data-read>Read panel settings</button>
    <button type="button" data-write>Save panel settings</button>`;
  const draft = root.querySelector('input');
  const mode = window.panelFixtureMode;
  const view = title => root.dispatchEvent(new CustomEvent('emp-panel-view', {
    detail:{title, submitLabel:mode?.includes('submit') ? 'Submit panel' : undefined}
  }));
  view('Fixture panel ' + revision);
  window.addEventListener('panel-fixture-ping', () => record('ping'), {signal:context.signal});
  const timer = setInterval(() => record('tick'), 250);
  const report = error => record(error.name);
  root.querySelector('[data-read]').onclick = () => context.request('settings.read').then(settings => {
    record('read');
    draft.value = settings.decision_provider;
  }).catch(report);
  const write = () => context.request('settings.write', {
    id:'second', value:{protocol:'openai', model:draft.value}
  });
  root.querySelector('[data-write]').onclick = () => write().then(() => {
    record('write');
    view('Saved panel ' + revision);
  }).catch(report);
  root.addEventListener('emp-panel-submit', event => {
    const operation = write();
    if (mode === 'multi-submit') event.detail.waitUntil(Promise.reject(new Error('First operation failed')));
    if (event.detail) event.detail.waitUntil(operation);
    else void operation.catch(report);
  });
  let settings;
  window.panelFixture = {
    request:context.request,
    write,
    editProjection(model) { settings.providers.find(provider => provider.id === settings.decision_provider).decision_api.model = model; },
    navigate() {
      const data = {draft:{model:draft.value}};
      const navigation = context.request('navigation.open', {destination:'services.add', data});
      data.draft.model = 'edited after departure';
      return navigation;
    },
    refreshView:() => view('Updated panel ' + revision)
  };
  return {
    update(props) {
      settings = props.settings;
      root.dataset.defaultProvider = settings?.decision_provider;
      if (props.serviceId) draft.dataset.addedService = props.serviceId;
      if (props.draft) draft.value = props.draft.model;
      record('update');
    },
    dispose() { clearInterval(timer); record('dispose'); }
  };
}
export function startBackground(context) {
  void context.request('settings.read').then(value => { window.panelBackgroundSettings = value; });
  return {refresh() {}, dispose() {}};
}
