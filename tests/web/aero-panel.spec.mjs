import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { mkdir, readFile, writeFile } from 'node:fs/promises';
import { join, resolve } from 'node:path';
import { test, expect, moduleProcesses } from './modules-fixture.mjs';
import { dialog, field, serviceCard } from './ui.mjs';

const packages = {2:process.env.EMP_E2E_AERO_PACKAGE, 3:process.env.EMP_E2E_AERO_API3_PACKAGE};
const modelIds = ['first', 'second'].map(id => id + '/' + id + '-model');
const seedId = 'aero/seed-pair';
const pairingName = page => dialog(page).getByLabel('Pairing name', {exact:true});
const aeroEntry = page => page.locator('#aero_open');
const addPairing = page => dialog(page).getByRole('button', {name:'Add pairing', exact:true});

async function startAero(protocol, page, empFactory, extraPairs = []) {
  const path = resolve(packages[protocol]);
  const bytes = await readFile(path);
  const digest = createHash('sha256').update(bytes).digest('hex');
  let version;
  if (protocol === 2) {
    const hello = JSON.parse(execFileSync(path, {input:'', timeout:5000}));
    expect(hello).toMatchObject({module:'aero', protocol:1, host_api:2, module_version:expect.any(String)});
    version = hello.module_version;
  } else {
    const probe = JSON.parse(await readFile(path + '.probe.json', 'utf8'));
    expect(probe).toMatchObject({id:'aero', host_api:{major:3}, sha256:digest, module_version:expect.any(String)});
    version = probe.module_version;
  }
  const emp = await empFactory({
    config:{
      providers:['first', 'second'].map(id => ({id, name:id + ' API', base_url:'http://127.0.0.1:9/v1',
        protocol:'responses', auth_mode:'api_key', api_key:'fixture-' + id + '-key'})),
      models:modelIds.map(id => ({id, provider:id.split('/')[0], upstream_id:id.split('/')[1],
        context_window:64000, enabled:true, reasoning_levels:id === modelIds[0] ? ['low', 'high'] : ['low']})),
      aero_profiles:[{id:seedId, name:'Seed pair', planner:{model:modelIds[0]}, executor:{model:modelIds[1]}}, ...extraPairs]
    },
    async prepareModules(directory) {
      await mkdir(directory, {recursive:true, mode:0o700});
      await writeFile(join(directory, 'aero-' + digest), bytes, {mode:0o700});
      const artifact = {version, digest};
      await writeFile(join(directory, 'modules.json'), JSON.stringify({
        aero:{enabled:true, versions:{}, ...(protocol === 2 ? {artifact} : {by_host_api:{3:{artifact}}})}
      }), {mode:0o600});
    }
  });
  await emp.login(page);
  await expect.poll(async () => (await emp.json('/api/modules')).modules.find(row => row.id === 'aero'))
    .toMatchObject({active:true, enabled:true, installed_version:version, active_version:version, active_revision:digest});
  const executable = join(emp.root, 'state', 'modules', 'aero-' + digest);
  await expect.poll(() => moduleProcesses(emp, 'aero').map(row => row.command)).toContain(executable);
  await test.info().attach('aero-worker', {body:JSON.stringify({protocol, version, sha256:digest}), contentType:'application/json'});
  return emp;
}

function catalogPair(page, name) {
  return page.locator('#catalog_display_models .display-row').filter({hasText:'aero · ' + name});
}

for (const protocol of [2, 3]) {
  test.describe(`U06 API${protocol} Aero`, () => {
    test.skip(!packages[protocol], `Set the API${protocol} Aero package path from the module packager`);

    test('creates, edits by stable directory ID, and removes pairings without replacing another tab’s service', async ({page, context, empFactory, responseGates}) => {
      const emp = await startAero(protocol, page, empFactory);
      await page.locator('#modules_open').click();
      await dialog(page).getByRole('button', {name:'Configure Lead & Execute', exact:true}).click();
      await addPairing(page).click();
      await pairingName(page).fill('New pair');

      const other = await context.newPage();
      await other.goto(emp.baseURL);
      const second = serviceCard(other, 'second API');
      await second.getByRole('button', {name:/^second API · API · Model:/}).click();
      await dialog(other).getByRole('button', {name:'Connection settings', exact:true}).click();
      await field(other, 'Name', '#modal_provider_name').fill('Saved in another tab');
      await dialog(other).getByRole('button', {name:'Save service', exact:true}).click();
      await expect(serviceCard(other, 'Saved in another tab')).toBeVisible();
      await other.close();

      const write = await responseGates('/api/modules/settings', 'POST');
      await dialog(page).getByRole('button', {name:'Save', exact:true}).click();
      const {request, response} = await write.arrived;
      expect(response.status(), await response.text()).toBe(200);
      const {id, value, ...authority} = request.postDataJSON();
      expect(authority).toEqual({module:'aero', panel:'settings', generation:expect.any(Number)});
      expect(id).toMatch(/^aero\//);
      expect(Object.keys(value).filter(key => key !== 'id').sort()).toEqual(['executor', 'name', 'planner']);
      expect(value.name).toBe('New pair');
      expect((await emp.storedConfig()).providers.find(provider => provider.id === 'second').name).toBe('Saved in another tab');
      write.release();
      await write.finished;
      await expect(dialog(page).getByRole('button', {name:'Edit pairing New pair'})).toBeVisible();
      await page.keyboard.press('Escape');
      await expect(dialog(page)).toHaveAccessibleName('Modules');
      await page.keyboard.press('Escape');

      const added = catalogPair(page, 'New pair');
      await expect(added).toBeVisible();
      await added.getByRole('button', {name:'Edit model display'}).click();
      await expect(pairingName(page)).toHaveValue('New pair');
      await pairingName(page).fill('Renamed pair');
      await dialog(page).getByRole('button', {name:'Save', exact:true}).click();
      await expect(dialog(page).getByRole('button', {name:'Edit pairing Renamed pair'})).toBeVisible();
      await expect(added).toHaveCount(0);
      const saved = (await emp.storedConfig()).aero_profiles;
      expect(saved.map(({id, name}) => ({id, name}))).toEqual([
        {id:seedId, name:'Seed pair'}, {id, name:'Renamed pair'}
      ]);
      await expect(catalogPair(page, 'Renamed pair')).toBeVisible();

      await dialog(page).getByRole('button', {name:'Remove Renamed pair', exact:true}).click();
      await dialog(page).getByRole('button', {name:'Remove', exact:true}).click();
      await expect(dialog(page).getByRole('button', {name:'Edit pairing Seed pair'})).toBeVisible();
      await expect(catalogPair(page, 'Renamed pair')).toHaveCount(0);
      expect((await emp.storedConfig()).aero_profiles.map(profile => profile.id)).toEqual([seedId]);
    });

    for (const leave of ['close', 'replace']) {
      test(`cancels a panel settings read on ${leave} and keeps the new editor`, async ({page, empFactory, responseGates}) => {
        const emp = await startAero(protocol, page, empFactory);
        const read = await responseGates('/api/config');
        await aeroEntry(page).click();
        expect((await read.arrived).response.status()).toBe(200);
        if (leave === 'close') {
          await page.keyboard.press('Escape');
        } else {
          await emp.json('/api/modules', {action:'disable', id:'aero'});
          await expect(aeroEntry(page)).toHaveCount(0);
        }
        await expect(dialog(page)).toBeHidden();
        read.release();
        await read.finished;
        await expect(dialog(page)).toBeHidden();

        if (leave === 'replace') await emp.json('/api/modules', {action:'enable', id:'aero'});
        await page.evaluate(() => {
          const original = Response.prototype.text;
          let captured, delivered, release;
          const held = new Promise(resolve => { release = resolve; });
          window.aeroRead = {captured:new Promise(resolve => { captured = resolve; }),
            delivered:new Promise(resolve => { delivered = resolve; }), release};
          Response.prototype.text = async function () {
            if (new URL(this.url).pathname !== '/api/config') return original.call(this);
            Response.prototype.text = original;
            const content = await original.call(this);
            const owner = document.querySelector('emp-module-panel');
            window.aeroRead.oldRoot = owner.shadowRoot?.lastElementChild ?? owner;
            captured(this.status);
            await held;
            requestAnimationFrame(delivered);
            const config = JSON.parse(content);
            config.aero_profiles[0].name = 'Stale pairing from retired window';
            return JSON.stringify(config);
          };
        });
        await aeroEntry(page).click();
        expect(await page.evaluate(() => window.aeroRead.captured)).toBe(200);
        if (leave === 'close') {
          await page.keyboard.press('Escape');
        } else {
          await emp.json('/api/modules', {action:'disable', id:'aero'});
          await expect(aeroEntry(page)).toHaveCount(0);
          await emp.json('/api/modules', {action:'enable', id:'aero'});
        }
        await aeroEntry(page).click();
        await addPairing(page).click();
        await pairingName(page).fill('Keep this newer draft');
        const oldContents = await page.evaluate(async () => {
          window.aeroRead.release();
          await window.aeroRead.delivered;
          return window.aeroRead.oldRoot.textContent;
        });
        expect(oldContents).not.toContain('Stale pairing from retired window');
        await expect(pairingName(page)).toHaveValue('Keep this newer draft');
      });
    }
  });
}

test('API3 defaults only untouched sides of new pairings to high', async ({page, empFactory}) => {
  test.skip(!packages[3], 'Set the API3 Aero package path from the module packager');
  const emp = await startAero(3, page, empFactory);
  const {active_version:version} = (await emp.json('/api/modules')).modules.find(({id}) => id === 'aero');
  const [major, minor] = version.split('.').map(Number);
  const defaultEffort = major > 0 || minor >= 11 ? 'high' : '';
  await aeroEntry(page).click();
  await addPairing(page).click();
  for (const role of ['planner', 'executor']) {
    const route = page.locator('#aero_' + role);
    const effort = page.locator('#aero_' + role + '_effort');
    await route.selectOption(modelIds[0]);
    await expect(effort).toHaveValue(defaultEffort);
    await route.selectOption(modelIds[1]);
    await expect(effort).toHaveValue('');
    await effort.selectOption('low');
    await route.selectOption(modelIds[0]);
    await expect(effort).toHaveValue('low');
  }
  await page.keyboard.press('Escape');
  await dialog(page).getByRole('button', {name:'Edit pairing Seed pair'}).click();
  await expect(page.locator('#aero_planner_effort')).toHaveValue('');
  await page.locator('#aero_executor').selectOption(modelIds[0]);
  await expect(page.locator('#aero_executor_effort')).toHaveValue('');
  await dialog(page).getByRole('button', {name:'Save', exact:true}).click();
  await expect(dialog(page).getByRole('button', {name:'Edit pairing Seed pair'})).toBeVisible();
  expect((await emp.storedConfig()).aero_profiles[0]).toMatchObject({
    planner:{model:modelIds[0]}, executor:{model:modelIds[0]}
  });
  expect((await emp.storedConfig()).aero_profiles[0].planner).not.toHaveProperty('effort');
  expect((await emp.storedConfig()).aero_profiles[0].executor).not.toHaveProperty('effort');
});

test('reports removed pairings once and keeps a new same-model pairing after restart', async ({page, empFactory}) => {
  test.skip(!packages[3], 'Set the API3 Aero package path from the module packager');
  const emp = await startAero(3, page, empFactory, [
    {id:'aero/old', name:'Earlier pair <one>', planner:{model:modelIds[0]}, executor:{model:modelIds[0]}}
  ]);
  const {active_version:version} = (await emp.json('/api/modules')).modules.find(({id}) => id === 'aero');
  const [major, minor] = version.split('.').map(Number);
  const migrated = major > 0 || minor >= 11;
  await page.locator('#modules_open').click();
  const notice = dialog(page).locator('#aero_removed_pairs');
  if (migrated) {
    await expect(notice.getByRole('listitem')).toHaveText('Earlier pair <one>');
    await notice.getByRole('button', {name:'Dismiss'}).click();
  }
  await expect(notice).toHaveCount(0);
  await dialog(page).getByRole('button', {name:'Configure Lead & Execute'}).click();
  await expect(dialog(page).getByRole('button', {name:'Edit pairing Earlier pair <one>'})).toHaveCount(migrated ? 0 : 1);
  await dialog(page).getByRole('button', {name:'Edit pairing Seed pair'}).click();
  await pairingName(page).fill('Retained and edited');
  await dialog(page).getByRole('button', {name:'Save', exact:true}).click();
  await expect(dialog(page).getByRole('button', {name:'Edit pairing Retained and edited'})).toBeVisible();
  await addPairing(page).click();
  await pairingName(page).fill('New same-model pair');
  for (const role of ['planner', 'executor']) {
    await page.locator('#aero_' + role).selectOption(modelIds[0]);
    await page.locator('#aero_' + role + '_effort').selectOption('high');
  }
  await dialog(page).getByRole('button', {name:'Save', exact:true}).click();
  await expect(dialog(page).getByRole('button', {name:'Edit pairing New same-model pair'})).toBeVisible();

  const next = await emp.restart();
  await next.login(page);
  await page.locator('#modules_open').click();
  await expect(notice).toHaveCount(0);
  await dialog(page).getByRole('button', {name:'Configure Lead & Execute'}).click();
  await expect(dialog(page).getByRole('button', {name:'Edit pairing New same-model pair'})).toBeVisible();
  await expect(dialog(page).getByRole('button', {name:'Edit pairing Retained and edited'})).toBeVisible();
});

test.describe('S11cdfix Aero configuration ordering and receipts', () => {
  for (const protocol of [2, 3]) {
    test(`API${protocol} removes a committed pairing while refresh is pending and reports refresh failure`, async ({page, empFactory, responseGates}) => {
      test.skip(!packages[protocol], 'Set the Aero package path from the module packager');
      const emp = await startAero(protocol, page, empFactory);
      await aeroEntry(page).click();
      await dialog(page).getByRole('button', {name:'Remove Seed pair', exact:true}).click();
      const deletion = await responseGates('/api/modules/settings', 'POST');
      let release, reached;
      const pending = new Promise(resolve => { release = resolve; });
      const refreshing = new Promise(resolve => { reached = resolve; });
      await page.route('**/api/config', async route => {
        if (route.request().method() !== 'GET') return route.fallback();
        reached();
        await pending;
        await route.fulfill({status:503, json:{error:{message:'Pairing projection unavailable'}}});
      }, {times:1});
      await dialog(page).getByRole('button', {name:'Remove', exact:true}).click();
      const committed = await deletion.arrived;
      expect(committed.response.status()).toBe(200);
      const removed = await committed.response.json();
      expect((await emp.request('/api/catalog/context-preference', {catalog_show_context:false})).status).toBe(200);
      const accounts = await emp.json('/api/accounts');
      expect(accounts.revision).toBeGreaterThan(removed.revision);
      await expect.poll(() => page.evaluate(() => !quotaStateBusy)).toBe(true);
      const accountsRead = await responseGates('/api/accounts');
      const refresh = page.evaluate(() => refreshQuotaState());
      expect((await accountsRead.arrived).response.status()).toBe(200);
      accountsRead.release();
      await refresh;
      deletion.release();
      try {
        await refreshing;
        await expect(addPairing(page)).toBeVisible();
        await expect(dialog(page).getByRole('button', {name:'Edit pairing Seed pair'})).toHaveCount(0);
        expect((await emp.storedConfig()).aero_profiles).toEqual([]);
      } finally { release(); }
      await expect(page.locator('#status')).toContainText('Refresh failed: Pairing projection unavailable');
      await expect(dialog(page).getByRole('button', {name:'Edit pairing Seed pair'})).toHaveCount(0);
      await page.keyboard.press('Escape');
      await page.locator('button[onclick="openSettings()"]').click();
      await dialog(page).locator('[data-settings-category="general"]').click();
      const autostart = dialog(page).locator('[data-id="auto_enable_on_start"]');
      const saved = page.waitForResponse(response => new URL(response.url()).pathname === '/api/config'
        && response.request().method() === 'POST');
      await autostart.click();
      expect((await saved).status()).toBe(409);
      await expect(dialog(page).locator('#modal_status')).toContainText('Configuration changed elsewhere');
      const config = await emp.storedConfig();
      expect(config.aero_profiles).toEqual([]);
      expect(config.auto_enable_on_start).toBe(false);
    });
  }

  test('API3 keeps a pairing saved in another tab through a visibility refresh', async ({page, context, empFactory}) => {
    test.skip(!packages[3], 'Set the API3 Aero package path from the module packager');
    const emp = await startAero(3, page, empFactory);
    const other = await context.newPage();
    await other.goto(emp.baseURL);
    await aeroEntry(other).click();
    await addPairing(other).click();
    await pairingName(other).fill('Pair from another tab');
    await dialog(other).getByRole('button', {name:'Save', exact:true}).click();
    await expect(dialog(other).getByRole('button', {name:'Edit pairing Pair from another tab'})).toBeVisible();
    await aeroEntry(page).click();
    const pairing = dialog(page).getByRole('button', {name:'Edit pairing Pair from another tab'});
    await expect(pairing).toBeVisible();
    await page.bringToFront();
    const status = page.waitForResponse(response => new URL(response.url()).pathname === '/api/modules');
    await page.evaluate(() => document.dispatchEvent(new Event('visibilitychange')));
    expect((await status).status()).toBe(200);
    await expect.poll(() => page.evaluate(() => state.aero_profiles.map(profile => profile.name)))
      .toContain('Pair from another tab');
    await expect(pairing).toBeVisible();
  });

  test('API3 renders after the first settings read fails and host pushes configuration', async ({page, empFactory, responseGates}) => {
    test.skip(!packages[3], 'Set the API3 Aero package path from the module packager');
    await startAero(3, page, empFactory);
    await page.route('**/api/config', route => route.fulfill({
      status:503, json:{error:{message:'First pairing read failed'}}
    }), {times:1});
    await aeroEntry(page).click();
    await expect(dialog(page).locator('#modal_status')).toHaveText('First pairing read failed');
    const status = await responseGates('/api/modules');
    await page.evaluate(() => document.dispatchEvent(new Event('visibilitychange')));
    expect((await status.arrived).response.status()).toBe(200);
    status.release();
    await expect(dialog(page).getByRole('button', {name:'Edit pairing Seed pair'})).toBeVisible();
    await expect(dialog(page).locator('#modal_status')).toBeEmpty();
  });

  test('API3 hides an earlier editor error from the next editor', async ({page, empFactory, responseGates}) => {
    test.skip(!packages[3], 'Set the API3 Aero package path from the module packager');
    await startAero(3, page, empFactory);
    await aeroEntry(page).click();
    await dialog(page).getByRole('button', {name:'Edit pairing Seed pair'}).click();
    await pairingName(page).fill('Invalid/pair');
    const save = await responseGates('/api/modules/settings', 'POST');
    await dialog(page).getByRole('button', {name:'Save', exact:true}).click();
    expect((await save.arrived).response.status()).toBe(400);
    await page.keyboard.press('Escape');
    await addPairing(page).click();
    await pairingName(page).fill('Next editor');
    save.release();
    await expect(dialog(page).getByRole('button', {name:'Save', exact:true})).toBeEnabled();
    await expect(dialog(page).locator('#modal_status')).toBeEmpty();
    await expect(pairingName(page)).toHaveValue('Next editor');
  });
});

test('S11e API2 redraws edit buttons against the calibrated pairing order', async ({page, empFactory, responseGates}) => {
  test.skip(!packages[2], 'Set the API2 Aero package path from the module packager');
  const emp = await startAero(2, page, empFactory);
  const config = await emp.config();
  const [first] = config.aero_profiles;
  const second = {...first, id:'aero/pair-b', name:'Pair B'};
  const third = {...first, id:'aero/pair-c', name:'Pair C'};
  await emp.json('/api/config', {...config, aero_profiles:[first, second, third]});
  await aeroEntry(page).click();
  await expect(dialog(page).getByRole('button', {name:'Edit pairing Seed pair'})).toBeVisible();
  expect((await emp.request('/api/config', {...await emp.config(), aero_profiles:[second, third]})).status).toBe(200);
  await dialog(page).getByRole('button', {name:'Edit pairing Pair B'}).click();
  await pairingName(page).fill('Pair B renamed');
  const read = await responseGates('/api/config');
  await dialog(page).getByRole('button', {name:'Save', exact:true}).click();
  expect((await read.arrived).response.status()).toBe(200);
  await expect(dialog(page).getByRole('button', {name:'Edit pairing Pair B renamed'})).toBeVisible();
  const calibrated = page.waitForResponse(response => new URL(response.url()).pathname === '/api/catalog/refresh'
    && response.request().method() === 'POST');
  read.release();
  await (await calibrated).finished();
  await dialog(page).getByRole('button', {name:'Edit pairing Pair B renamed'}).click();
  await expect(pairingName(page)).toHaveValue('Pair B renamed');
  await page.keyboard.press('Escape');
  await expect(dialog(page).getByRole('button', {name:'Edit pairing Seed pair'})).toHaveCount(0);
});

test('S11e API3 deletion invalidates the reopened editor for that ID', async ({page, empFactory, responseGates}) => {
  test.skip(!packages[3], 'Set the API3 Aero package path from the module packager');
  const emp = await startAero(3, page, empFactory);
  await aeroEntry(page).click();
  await dialog(page).getByRole('button', {name:'Remove Seed pair', exact:true}).click();
  const deletion = await responseGates('/api/modules/settings', 'POST');
  await dialog(page).getByRole('button', {name:'Remove', exact:true}).click();
  const {response} = await deletion.arrived;
  expect(response.status()).toBe(200);
  await page.keyboard.press('Escape');
  await dialog(page).getByRole('button', {name:'Edit pairing Seed pair'}).click();
  await expect(pairingName(page)).toHaveValue('Seed pair');
  deletion.release();
  await expect(addPairing(page)).toBeVisible();
  await expect(dialog(page).getByRole('button', {name:'Save', exact:true})).toHaveCount(0);
  expect((await emp.storedConfig()).aero_profiles).toEqual([]);
});

test('S11efix API3 deletes a pairing being edited in a replacement panel', async ({page, empFactory}) => {
  test.skip(!packages[3], 'Set the API3 Aero package path from the module packager');
  const emp = await startAero(3, page, empFactory);
  await aeroEntry(page).click();
  await dialog(page).getByRole('button', {name:'Remove Seed pair', exact:true}).click();
  let release, arrived;
  const held = new Promise(resolve => { release = resolve; });
  const requested = new Promise(resolve => { arrived = resolve; });
  await page.route('**/api/modules/settings', async route => {
    arrived();
    await held;
    await route.continue();
  }, {times:1});
  const deletion = page.waitForResponse(response => new URL(response.url()).pathname === '/api/modules/settings');
  await dialog(page).getByRole('button', {name:'Remove', exact:true}).click();
  await requested;
  try {
    await page.keyboard.press('Escape');
    await page.keyboard.press('Escape');
    await expect(dialog(page)).toHaveCount(0);
    await aeroEntry(page).click();
    await dialog(page).getByRole('button', {name:'Edit pairing Seed pair'}).click();
    await expect(pairingName(page)).toHaveValue('Seed pair');
  } finally { release(); }
  expect((await deletion).status()).toBe(200);
  await expect(addPairing(page)).toBeVisible();
  await expect(dialog(page).getByRole('button', {name:'Save', exact:true})).toHaveCount(0);
  expect((await emp.storedConfig()).aero_profiles).toEqual([]);
});

test('S11e closing Aero does not discard the pending Team logout projection', async ({page, empFactory, responseGates}) => {
  test.skip(!packages[3], 'Set the API3 Aero package path from the module packager');
  const emp = await startAero(3, page, empFactory);
  const config = await emp.config();
  const account = {id:'old-team', name:'Previous workspace subscription', prefix:'old-team', enabled:true};
  const joined = {...config, revision:config.revision+1, accounts:[account]};
  await page.route('**/api/config', route => route.fulfill({json:joined}), {times:1});
  await page.evaluate(() => refreshConfiguration());
  await expect(serviceCard(page, account.name)).toBeVisible();
  const projection = await responseGates('/api/config', 'GET', page, {...config, revision:joined.revision+1});
  const logoutRefresh = page.evaluate(() => moduleAccountsChanged());
  expect((await projection.arrived).response.status()).toBe(200);
  const opening = await responseGates('/api/config', 'GET', page, joined);
  await aeroEntry(page).click();
  expect((await opening.arrived).response.status()).toBe(200);
  await page.keyboard.press('Escape');
  projection.release();
  await logoutRefresh;
  await expect(serviceCard(page, account.name)).toHaveCount(0);
  opening.release();
  await opening.finished;
  await expect(serviceCard(page, account.name)).toHaveCount(0);
});
