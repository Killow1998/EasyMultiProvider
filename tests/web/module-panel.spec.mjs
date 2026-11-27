import { createHash } from 'node:crypto';
import { mkdir, readFile, writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import { test, expect } from './fixtures.mjs';
import { dialog } from './ui.mjs';

const panelSource = await readFile(new URL('./fixtures/module-panel.mjs', import.meta.url), 'utf8');
const workerSource = await readFile(new URL('./fixtures/module-panel-worker.cjs', import.meta.url), 'utf8');
const asset = '/assets/module-decision.js';

test.use({empOptions:{
  config:{decision_provider:'first', providers:['first', 'second'].map(id => ({
    id, name:id, base_url:'http://127.0.0.1:9/v1', protocol:'responses', auth_mode:'api_key',
    api_key:'fixture-key', decision_api:{protocol:'openai', model:'fixture-model'}
  }))},
  async prepareModules(directory) {
    const version = '3.1.0';
    const manifest = {id:'decision', module_version:version, host_api:{major:3,min_minor:0}, contributions:[{
      type:'panel', id:'settings', format:'esm', entry:'panel.js', revision:'one',
      uses:{settings:true}, requests:[{kind:'settings.read'}, {kind:'settings.write'}]
    }]};
    const worker = `#!${process.execPath}\nconst manifest = ${JSON.stringify(manifest)};\nconst panelSource = ${JSON.stringify(panelSource)};\n${workerSource}`;
    const digest = createHash('sha256').update(worker).digest('hex');
    await mkdir(directory, {recursive:true, mode:0o700});
    await writeFile(join(directory, 'decision-' + digest), worker, {mode:0o700});
    await writeFile(join(directory, 'modules.json'), JSON.stringify({
      decision:{enabled:true, versions:{}, by_host_api:{3:{artifact:{digest, version}}}}
    }), {mode:0o600});
  }
}});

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
    const gate = await responseGates('/api/config');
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
    gate.release();
    const failure = await Promise.race([gate.cancelled, gate.finished.then(() => null)]);
    expect(failure?.errorText).toMatch(/ABORTED|CANCELLED/i);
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
