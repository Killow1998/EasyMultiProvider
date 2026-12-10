import { createHash } from 'node:crypto';
import { mkdir, readFile, writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import { test, expect } from './fixtures.mjs';
import { dialog } from './ui.mjs';

const panelSource = await readFile(new URL('./fixtures/module-panel.mjs', import.meta.url), 'utf8');
const workerSource = await readFile(new URL('./fixtures/module-panel-worker.cjs', import.meta.url), 'utf8');
const asset = '/assets/module-decision.js';

const settingsRequests = [{kind:'settings.read'}, {kind:'settings.write'}];
function panelOptions({requests = settingsRequests, uses = {settings:true}, background = false} = {}) {
  return {
    config:{decision_provider:'first', providers:['first', 'second'].map(id => ({
      id, name:id, base_url:'http://127.0.0.1:9/v1', protocol:'responses', auth_mode:'api_key',
      api_key:'fixture-key', decision_api:{protocol:'openai', model:'fixture-model'}
    }))},
    async prepareModules(directory) {
      const version = '3.1.0';
      const id = 'decision';
      const manifest = {
        id, module_version:version, host_api:{major:3,min_minor:0}, capabilities:{lifecycle:1},
        contributions:[{
          type:'panel', id:'settings', format:'esm', entry:'panel.js', revision:'one',
          uses:{...uses, background}, requests
        }]
      };
      const worker = `#!${process.execPath}\nconst manifest = ${JSON.stringify(manifest)};\nconst panelSource = ${JSON.stringify(panelSource)};\n${workerSource}`;
      const digest = createHash('sha256').update(worker).digest('hex');
      await mkdir(directory, {recursive:true, mode:0o700});
      await writeFile(join(directory, id + '-' + digest), worker, {mode:0o700});
      await writeFile(join(directory, 'modules.json'), JSON.stringify({
        [id]:{enabled:true, versions:{}, by_host_api:{3:{artifact:{digest, version}}}}
      }), {mode:0o600});
    }
  };
}

test.use({empOptions:panelOptions()});

test.describe('background configuration', () => {
  test.use({empOptions:panelOptions({background:true})});
  test('S11e a background panel can read the host settings projection', async ({page, emp}) => {
    await emp.login(page);
    await expect.poll(() => page.evaluate(() => window.panelBackgroundSettings)).toMatchObject({decision_provider:'first'});
  });
});

async function openPanel(page) {
  await page.getByRole('button', {name:/^(Modules|模组)$/}).click();
  await dialog(page).getByRole('button', {name:'Configure Decision API', exact:true}).click();
}

const draft = page => dialog(page).getByRole('textbox', {name:'Panel draft'});
const title = revision => 'Fixture panel ' + revision;

function record(page, revision, ...names) {
  return page.evaluate(([revision, names]) => new Promise(resolve => {
    function observed() {
      const match = window.panelFixtureLog?.find(([version,event]) => version === revision && names.includes(event));
      if (!match) return;
      window.removeEventListener('panel-fixture-record', observed);
      resolve(match[1]);
    }
    window.addEventListener('panel-fixture-record', observed);
    observed();
  }), [revision, names]);
}

async function controlRevision(page, revision) {
  await page.route(url => url.pathname === asset && url.searchParams.get('revision') === revision,
    route => route.fulfill({contentType:'text/javascript', body:panelSource}));
  await page.route(url => url.pathname === '/api/modules', async route => {
    if (route.request().method() !== 'GET') return route.fallback();
    const response = await route.fetch();
    const status = await response.json();
    const panel = status.modules.find(row => row.id === 'decision').ui.panel;
    panel.url = panel.url.replace('revision=one', 'revision=' + revision);
    panel.revision = revision;
    panel.generation++;
    await route.fulfill({response, json:status});
  });
  await page.evaluate(() => document.dispatchEvent(new Event('visibilitychange')));
  await expect(dialog(page)).toHaveAccessibleName(title(revision));
}

for (const leave of ['back', 'other tab']) {
  test(`S11a ${leave} tears down panel reads, subscriptions and timers`, async ({page, context, emp, responseGates}) => {
    await emp.login(page);
    await page.clock.install();
    await openPanel(page);
    await expect(dialog(page)).toHaveAccessibleName(title('one'));
    const gate = await responseGates('/api/config', 'GET', page, {...await emp.config(), emp_version:'config-after-abort'});
    await dialog(page).getByRole('button', {name:'Read panel settings'}).click();
    expect((await gate.arrived).response.status()).toBe(200);
    if (leave === 'back') {
      await page.keyboard.press('Escape');
    } else {
      const controller = await context.newPage();
      await controller.goto(emp.baseURL);
      await controller.getByRole('button', {name:/^(Modules|模组)$/}).click();
      const actions = dialog(controller).getByRole('button', {name:'Configure Decision API', exact:true}).locator('..');
      await actions.getByRole('button', {name:'Disable', exact:true}).click();
      await expect(actions.getByRole('button', {name:'Enable', exact:true})).toBeEnabled();
      await controller.close();
    }
    await expect(dialog(page)).toHaveAccessibleName('Modules');
    try {
      await record(page, 'one', 'AbortError');
    } finally {
      gate.release();
    }
    await gate.finished;
    await expect(page.locator('#emp_version')).toHaveText('vconfig-after-abort');
    await record(page, 'one', 'dispose');
    const before = await page.evaluate(() => window.panelFixtureLog.filter(([, event]) => ['ping','tick'].includes(event)));
    await page.evaluate(() => window.dispatchEvent(new Event('panel-fixture-ping')));
    await page.clock.runFor(500);
    expect(await page.evaluate(() => window.panelFixtureLog.filter(([, event]) => ['ping','tick'].includes(event)))).toEqual(before);
  });
}

test('S11a an already received read cannot deliver data after replacement', async ({page, emp}) => {
  await emp.login(page);
  await openPanel(page);
  await expect(draft(page)).toBeVisible();
  await page.evaluate(() => {
    const original = Response.prototype.text;
    let captured, release;
    const held = new Promise(resolve => { release = resolve; });
    window.panelRead = {captured:new Promise(resolve => { captured = resolve; }), release};
    Response.prototype.text = async function () {
      if (new URL(this.url).pathname !== '/api/config') return original.call(this);
      Response.prototype.text = original;
      const answer = await original.call(this);
      captured(this.status);
      await held;
      return answer;
    };
  });
  await dialog(page).getByRole('button', {name:'Read panel settings'}).click();
  expect(await page.evaluate(() => window.panelRead.captured)).toBe(200);
  await controlRevision(page, 'two');
  await draft(page).fill('Kept draft');
  await page.evaluate(() => window.panelRead.release());
  expect(await record(page, 'one', 'read', 'AbortError')).toBe('AbortError');
  await expect(draft(page)).toHaveValue('Kept draft');
});

test('S11a a late ESM import cannot mount after a revision change', async ({page, emp, responseGates}) => {
  await emp.login(page);
  const gate = await responseGates(asset);
  await openPanel(page);
  expect((await gate.arrived).response.status()).toBe(200);
  await controlRevision(page, 'two');
  await draft(page).fill('New revision draft');
  gate.release();
  await gate.finished;
  await record(page, 'one', 'evaluated');
  await page.evaluate(() => new Promise(resolve => requestAnimationFrame(resolve)));
  expect(await page.evaluate(() => window.panelFixtureLog.filter(([, event]) => event === 'mount'))).toEqual([['two', 'mount']]);
  await expect(draft(page)).toHaveValue('New revision draft');
});

test('S11a reactivated bytes are imported after the previous instance had a failed load', async ({page, emp}) => {
  await emp.login(page);
  const failedLoad = page.waitForResponse(response => new URL(response.url()).pathname === asset && response.status() === 404);
  await page.route(url => url.pathname === asset, route => route.fulfill({status:404}), {times:1});
  await openPanel(page);
  const previous = new URL((await failedLoad).url());
  await expect(dialog(page).locator('#modal_status')).toHaveText(/.+/);
  await page.keyboard.press('Escape');
  const gear = dialog(page).getByRole('button', {name:'Configure Decision API', exact:true});
  await emp.json('/api/modules', {id:'decision', action:'disable'});
  await expect(gear).toBeDisabled();
  await emp.json('/api/modules', {id:'decision', action:'enable'});
  const loaded = page.waitForResponse(response => new URL(response.url()).pathname === asset && response.status() === 200);
  await gear.click();
  const next = new URL((await loaded).url());
  expect(next.searchParams.get('digest')).toBe(previous.searchParams.get('digest'));
  expect(next.searchParams.get('revision')).toBe(previous.searchParams.get('revision'));
  expect(next.searchParams.get('generation')).not.toBe(previous.searchParams.get('generation'));
  await expect(dialog(page)).toHaveAccessibleName(title('one'));
});

test('S11a committed settings write survives replacement and leaves the new draft owned by its panel', async ({page, emp, responseGates}) => {
  await emp.login(page);
  await openPanel(page);
  await draft(page).fill('saved-panel-model');
  const gate = await responseGates('/api/modules/settings', 'POST');
  await dialog(page).getByRole('button', {name:'Save panel settings'}).click();
  expect((await gate.arrived).response.status()).toBe(200);
  const committed = (await emp.storedConfig()).providers.find(row => row.id === 'second');
  expect(committed.decision_api.model).toBe('saved-panel-model');
  await controlRevision(page, 'two');
  await draft(page).fill('New revision draft');
  gate.release();
  await gate.finished;
  expect(await record(page, 'one', 'AbortError', 'write')).toBe('AbortError');
  await expect(dialog(page)).toHaveAccessibleName(title('two'));
  await expect(draft(page)).toHaveValue('New revision draft');
  expect((await emp.config()).decision_provider).toBe('second');
});

test('S11a the panel inherits the theme, isolates selectors and participates in modal keyboard navigation', async ({page, emp}) => {
  await emp.login(page);
  await page.addStyleTag({content:'#panel-probe { color: rgb(200, 201, 202) !important; }'});
  await page.evaluate(() => {
    const probe = document.createElement('span');
    probe.id = 'panel-probe';
    document.body.append(probe);
  });
  await openPanel(page);
  const back = dialog(page).getByRole('button', {name:'Back to previous dialog', exact:true});
  const save = dialog(page).getByRole('button', {name:'Save panel settings'});
  await expect(draft(page)).toHaveCSS('color', 'rgb(1, 2, 3)');
  await expect(page.locator('body > #panel-probe')).toHaveCSS('color', 'rgb(200, 201, 202)');
  const background = () => draft(page).evaluate(node => getComputedStyle(node).backgroundColor);
  const before = await background();
  await page.evaluate(() => document.documentElement.dataset.theme =
    document.documentElement.dataset.theme === 'dark' ? 'light' : 'dark');
  expect(await background()).not.toBe(before);
  await back.focus();
  await page.keyboard.press('Shift+Tab');
  await expect(save).toBeFocused();
  await page.keyboard.press('Tab');
  await expect(back).toBeFocused();
  await page.keyboard.press('Escape');
  await expect(dialog(page)).toHaveAccessibleName('Modules');
  await dialog(page).getByRole('button', {name:'Configure Decision API', exact:true}).click();
  await expect(draft(page)).toBeVisible();
  await back.click();
  await expect(dialog(page)).toHaveAccessibleName('Modules');
});

test.describe('write-only Decision panel', () => {
  test.use({empOptions:panelOptions({requests:[{kind:'settings.write'}]})});
  test('saving returns only the successful generation receipt', async ({page, emp}) => {
    await emp.login(page);
    await openPanel(page);
    await draft(page).fill('write-only-model');
    const status = await emp.json('/api/modules');
    const generation = status.modules.find(row => row.id === 'decision').ui.panel.generation;
    expect(await page.evaluate(() => window.panelFixture.write())).toEqual({status:'ok', generation});
    expect((await emp.storedConfig()).providers.find(row => row.id === 'second').decision_api.model).toBe('write-only-model');
    await expect(page.evaluate(() => window.panelFixture.request('settings.read'))).rejects.toThrow('Unsupported panel request');
  });
});

test('editing the Decision projection cannot leak into another settings save', async ({page, emp}) => {
  await emp.login(page);
  await openPanel(page);
  await draft(page).fill('saved-model');
  await page.evaluate(async () => {
    const write = await window.panelFixture.write();
    const projection = write.providers ? write : await window.panelFixture.request('settings.read');
    projection.providers.find(row => row.id === projection.decision_provider).decision_api.model = 'unsaved-write-response';
    window.panelFixture.editProjection('unsaved-props');
    const draft = draftFor(), config = draft.copy();
    config.providers.find(row => row.id === 'second').name = 'Unrelated rename';
    await draft.save('', config);
  });
  const {providers} = await emp.storedConfig();
  expect(providers.find(row => row.id === 'second').name).toBe('Unrelated rename');
  expect(providers.find(row => row.id === 'first').decision_api.model).toBe('fixture-model');
  expect(providers.find(row => row.id === 'second').decision_api.model).toBe('saved-model');
});

test('S11c2fix settings.read without a selection projects only default Decision settings', async ({page, emp}) => {
  await emp.login(page);
  await openPanel(page);
  await expect(draft(page)).toBeVisible();
  const projection = await page.evaluate(() => window.panelFixture.request('settings.read'));
  expect(projection.decision_provider).toBe('first');
  expect(projection.providers.filter(provider => Object.hasOwn(provider, 'decision_api')).map(provider => provider.id)).toEqual(['first']);
});

test.describe('Decision panel navigation and ESM status entries', () => {
  test.use({empOptions:panelOptions({
    requests:[...settingsRequests, {kind:'navigation.open'}],
    uses:{settings:true, toolbar:'model-routes', catalog_edit:true}
  })});

  test('adding a service returns the original draft and the new service ID', async ({page, emp}) => {
    await emp.login(page);
    const {modules} = await emp.json('/api/modules');
    const row = modules.find(row => row.id === 'decision');
    expect(row.ui).toMatchObject({model_editor:true, factory:null, toolbar:{slot:'model-routes', id:'decision_open'}});
    await openPanel(page);
    await draft(page).fill('unsaved navigation draft');
    await page.evaluate(() => window.panelFixture.navigate());
    await dialog(page).getByRole('button', {name:/^Custom API/}).click();
    await dialog(page).locator('#modal_provider_name').fill('New Decision service');
    await dialog(page).locator('#modal_provider_base').fill('http://127.0.0.1:9/v1');
    await dialog(page).locator('#modal_provider_key').fill('fixture-new-key');
    await dialog(page).getByRole('button', {name:'Save service', exact:true}).click();
    await expect(draft(page)).toHaveValue('unsaved navigation draft');
    const added = (await emp.storedConfig()).providers.find(row => row.name === 'New Decision service');
    await expect(draft(page)).toHaveAttribute('data-added-service', added.id);
  });

  for (const [choice, nameInput] of [['Local subscription', '#modal_local_claude_name'], ['CPA', '#modal_cpa_name']]) {
    test(`creating a Claude ${choice} service returns its ID and the ESM draft`, async ({page, emp}) => {
      await emp.login(page);
      await openPanel(page);
      await draft(page).fill('unsaved Claude navigation draft');
      await page.evaluate(() => window.panelFixture.navigate());
      await dialog(page).getByRole('button', {name:new RegExp('^' + choice)}).click();
      await dialog(page).locator(nameInput).fill('New Claude service');
      if (choice === 'CPA') {
        await dialog(page).locator('#modal_cpa_base').fill('http://127.0.0.1:9');
        await dialog(page).locator('#modal_cpa_key').fill('fixture-cpa-key');
      }
      await dialog(page).getByRole('button', {name:'Save service', exact:true}).click();
      await expect(draft(page)).toHaveValue('unsaved Claude navigation draft');
      const added = (await emp.storedConfig()).providers.find(row => row.name === 'New Claude service');
      expect(added.execution_backend).toBe('claude_cli');
      await expect(draft(page)).toHaveAttribute('data-added-service', added.id);
    });
  }

  test('Escape leaves the service chooser when its Decision owner was revoked', async ({page, emp}) => {
    await emp.login(page);
    await openPanel(page);
    await draft(page).fill('unsaved navigation draft');
    await page.evaluate(() => window.panelFixture.navigate());
    const desired = page.waitForResponse(async response => {
      if (new URL(response.url()).pathname !== '/api/modules' || response.request().method() !== 'GET') return false;
      return !(await response.json()).modules.find(row => row.id === 'decision').active;
    });
    await emp.json('/api/modules', {id:'decision', action:'disable'});
    await desired;
    await expect(page.locator('#decision_open')).toHaveCount(0);
    await page.keyboard.press('Escape');
    await expect(dialog(page)).toHaveAccessibleName('Modules');
    await expect(dialog(page).getByRole('button', {name:'Configure Decision API'})).toBeDisabled();
  });

  test('returning to the tab does not restore the navigation draft a second time', async ({page, context, emp}) => {
    await emp.login(page);
    await openPanel(page);
    await draft(page).fill('Before choosing a service');
    await page.evaluate(() => window.panelFixture.navigate());
    await dialog(page).getByRole('button', {name:'Back to previous dialog'}).click();
    await expect(draft(page)).toHaveValue('Before choosing a service');
    await draft(page).fill('Continued after returning');
    const updates = () => page.evaluate(() => window.panelFixtureLog.filter(([, event]) => event === 'update').length);
    const before = await updates();
    const other = await context.newPage();
    await other.bringToFront();
    await page.bringToFront();
    await page.evaluate(() => document.dispatchEvent(new Event('visibilitychange')));
    await expect.poll(updates).toBeGreaterThan(before);
    await expect(draft(page)).toHaveValue('Continued after returning');
    await other.close();
  });
});

test.describe('write receipts and configuration refresh', () => {
  const operations = ['sync', 'logout', 'handover'].map(operation => 'team.' + operation);
  test.use({empOptions:panelOptions({requests:[
    ...settingsRequests, ...operations.map(operation => ({kind:'management.write', operation}))
  ]})});

  for (const operation of ['settings.write', ...operations]) {
    test(`${operation} returns its receipt even when refreshing configuration fails`, async ({page, emp}) => {
      await emp.login(page);
      await openPanel(page);
      await draft(page).fill('committed-before-refresh');
      const settings = operation === 'settings.write';
      const expected = {status:'ok', fixture:operation};
      if (!settings) {
        await page.route('**/api/' + operation.replace('.', '/'), route => route.fulfill({json:expected}), {times:1});
      }
      let release, started;
      const hold = new Promise(resolve => { release = resolve; });
      const refreshing = new Promise(resolve => { started = resolve; });
      await page.route('**/api/config', async route => {
        if (route.request().method() !== 'GET') return route.fallback();
        started();
        await hold;
        await route.fulfill({status:503, json:{error:{message:'Fixture configuration unavailable'}}});
      });
      await page.evaluate(([operation, settings]) => {
        const write = settings ? window.panelFixture.write() : window.panelFixture.request('management.write', {operation});
        void write.then(value => { window.panelReceipt = value; });
      }, [operation, settings]);
      const received = () => page.evaluate(() => window.panelReceipt);
      try {
        await refreshing;
        if (settings) {
          const app = await emp.storedConfig();
          expect(app.providers.find(row => row.id === 'second').decision_api.model).toBe('committed-before-refresh');
          const {modules} = await emp.json('/api/modules');
          await expect.poll(received).toEqual({status:'ok', generation:modules.find(row => row.id === 'decision').ui.panel.generation});
          await expect.poll(() => page.evaluate(() => state.decision_provider)).toBe('second');
        } else {
          await expect.poll(received).toEqual(expected);
        }
      } finally { release(); }
      await expect(page.locator('#status')).toContainText('Refresh failed: Fixture configuration unavailable');
      await expect(dialog(page).locator('#modal_status')).toBeEmpty();
    });
  }
});

test('S11efix Decision receipts apply the normalized saved model', async ({page, emp, responseGates}) => {
  await emp.login(page);
  await openPanel(page);
  await draft(page).fill(' model-a ');
  const saved = await responseGates('/api/modules/settings', 'POST');
  await dialog(page).getByRole('button', {name:'Save panel settings'}).click();
  const {response} = await saved.arrived;
  await page.route('**/api/config', route => route.fulfill({status:503, json:{error:{message:'Config unavailable'}}}), {times:1});
  saved.release();
  expect(response.status()).toBe(200);
  expect((await emp.storedConfig()).providers.find(provider => provider.id === 'second').decision_api.model).toBe('model-a');
  expect((await response.json()).decision.value.model).toBe('model-a');
  await expect.poll(() => page.evaluate(() => state.providers.find(provider => provider.id === 'second').decision_api.model)).toBe('model-a');
});

test('panel submit waits for its write, including after a view update, and displays failures', async ({page, emp, responseGates}) => {
  await page.addInitScript(() => { window.panelFixtureMode = 'submit'; });
  await emp.login(page);
  await openPanel(page);
  await draft(page).fill('panel-submit-model');
  const gate = await responseGates('/api/modules/settings', 'POST');
  const writes = [];
  page.on('request', request => {
    if (new URL(request.url()).pathname === '/api/modules/settings') writes.push(request);
  });
  const submit = dialog(page).locator('#modal_submit');
  await submit.click();
  expect((await gate.arrived).response.status()).toBe(200);
  await page.evaluate(() => window.panelFixture.refreshView());
  await submit.evaluate(button => button.click());
  await expect(submit).toBeDisabled();
  gate.release();
  await gate.finished;
  await expect(submit).toBeEnabled();
  expect(writes).toHaveLength(1);
  await page.route('**/api/modules/settings', route => route.fulfill({status:409, json:{
    error:{code:'fixture_write_failed', message:'Fixture rejected the write'}
  }}), {times:1});
  await submit.click();
  await expect(dialog(page).locator('#modal_status')).toHaveText('Fixture rejected the write');
  await expect(submit).toBeEnabled();
});

test('panel submit keeps waiting for an in-flight write after another operation fails', async ({page, emp, responseGates}) => {
  await page.addInitScript(() => { window.panelFixtureMode = 'multi-submit'; });
  await emp.login(page);
  await openPanel(page);
  await draft(page).fill('multiple-operation-model');
  const gate = await responseGates('/api/modules/settings', 'POST');
  const submit = dialog(page).locator('#modal_submit');
  await submit.click();
  expect((await gate.arrived).response.status()).toBe(200);
  await expect(submit).toBeDisabled();
  await expect(dialog(page).locator('#modal_status')).toBeEmpty();
  gate.release();
  await gate.finished;
  await expect(dialog(page).locator('#modal_status')).toHaveText('First operation failed');
  await expect(submit).toBeEnabled();
});

test.describe('Team management operations', () => {
  const operations = [
    ...['profiles', 'profile', 'subscriptions'].map(operation => ({kind:'management.read', operation:'team.' + operation})),
    ...['profile_visibility', 'members', 'subscription_reminder'].map(operation => ({kind:'management.write', operation:'team.' + operation}))
  ];
  test.use({empOptions:panelOptions({requests:operations})});

  test('the Team manifest accepts profiles, subscriptions and visibility, and aborts POST reads on close', async ({page, emp, responseGates}) => {
    await emp.login(page);
    const {modules} = await emp.json('/api/modules');
    expect(modules.find(row => row.id === 'decision').ui.panel.requests).toEqual(
      operations.map(request => ({...request, method:'POST', path:'/api/' + request.operation.replace('.', '/')}))
    );
    await openPanel(page);
    await expect(draft(page)).toBeVisible();
    const gate = await responseGates('/api/team/profile', 'POST');
    await page.evaluate(() => {
      window.profileRead = window.panelFixture.request('management.read', {
        operation:'team.profile', data:{member:'fixture'}
      }).then(() => 'delivered', error => error.name);
    });
    const {request} = await gate.arrived;
    expect(request.postDataJSON()).toEqual({member:'fixture'});
    await dialog(page).getByRole('button', {name:'Back to previous dialog'}).click();
    gate.release();
    const failure = await Promise.race([gate.cancelled, gate.finished.then(() => null)]);
    expect(failure?.errorText).toMatch(/ABORTED|CANCELLED/i);
    expect(await page.evaluate(() => window.profileRead)).toBe('AbortError');
  });
});
