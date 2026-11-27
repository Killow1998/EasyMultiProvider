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
  const view = title => root.dispatchEvent(new CustomEvent('emp-panel-view', {detail:{title}}));
  view('Fixture panel ' + revision);
  window.addEventListener('panel-fixture-ping', () => record('ping'), {signal:context.signal});
  const timer = setInterval(() => record('tick'), 250);
  const report = error => record(error.name);
  root.querySelector('[data-read]').onclick = () => context.request('settings.read').then(settings => {
    record('read');
    draft.value = settings.decision_provider;
  }).catch(report);
  root.querySelector('[data-write]').onclick = () => context.request('settings.write', {
    id:'second', value:{protocol:'openai', model:draft.value}
  }).then(() => {
    record('write');
    view('Saved panel ' + revision);
  }).catch(report);
  return {
    update(props) { root.dataset.defaultProvider = props.settings.decision_provider; },
    dispose() { clearInterval(timer); record('dispose'); }
  };
}
