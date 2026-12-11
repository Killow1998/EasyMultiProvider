import { access, readFile, writeFile } from 'node:fs/promises';
import { createHash } from 'node:crypto';
import { join } from 'node:path';
import { test, expect, expectModule } from './modules-fixture.mjs';
import { dialog, serviceCard } from './ui.mjs';

const moduleActions = (page, name) => dialog(page)
  .getByRole('button', { name: `Configure ${name}`, exact: true }).locator('..');

async function openModules(page) {
  await page.getByRole('button', { name: /^(Modules|模组)$/ }).click();
  await expect(dialog(page).getByRole('heading', { name: 'Modules', exact: true })).toBeVisible();
}

test('A2-S13cfix confirms an API2 update for a disabled dual-protocol Gateway', async ({page, panelDevice, moduleRelease, responseGates}) => {
  const current = '0.1.0-beta';
  const next = moduleRelease.modules.get('gateway').version;
  const {emp, module} = await panelDevice('gateway', 3, {async prepareModules(directory) {
    const path = join(directory, 'modules.json');
    const installs = JSON.parse(await readFile(path, 'utf8'));
    const hello = JSON.stringify({module:'gateway', version:current, module_version:current, protocol:1, host_api:2});
    const executable = `#!/bin/sh\nprintf '%s\\n' '${hello}'\n`;
    const digest = createHash('sha256').update(executable).digest('hex');
    await writeFile(join(directory, 'gateway-' + digest), executable, {mode:0o700});
    Object.assign(installs.gateway, {enabled:false, artifact:{version:current, digest}});
    await writeFile(path, JSON.stringify(installs));
  }});
  await emp.login(page);
  await page.reload();
  await page.getByRole('button', {name:/^(Modules|Module updates available)$/}).click();
  await expect(dialog(page)).toHaveAccessibleName('Modules');
  const hint = dialog(page).locator('[data-module-id="gateway"][data-module-action="check_updates"]');
  await expect(hint).toHaveAccessibleName(`Version ${next} available. View release notes`);
  await hint.click();
  await expect(dialog(page)).toContainText(`${current} → ${next}`);
  const status = await responseGates('/api/modules');
  await dialog(page).getByRole('button', {name:'Install update', exact:true}).click();
  expect((await status.arrived).response.status()).toBe(200);
  await expect(page.locator('#modules_open')).not.toHaveClass(/has-update/);
  status.release();
  await expect(dialog(page)).toHaveAccessibleName('Modules');
  await expect(hint).toHaveAccessibleName('Check for updates');
  const row = (await emp.json('/api/modules')).modules.find(row => row.id === 'gateway');
  expect(row).toMatchObject({installed_version:module.version, api2_version:next, enabled:false, active:false});
  expect(moduleRelease.downloads.filter(row => row.id === 'gateway')).toHaveLength(1);
});

async function changeModule(page, id, name, action) {
  const saved = page.waitForResponse(response => new URL(response.url()).pathname === '/api/modules'
    && response.request().method() === 'POST' && response.request().postDataJSON()?.id === id
    && response.request().postDataJSON()?.action === action);
  const label = { install: 'Install', enable: 'Enable', disable: 'Disable', uninstall: 'Remove' }[action];
  await moduleActions(page, name).getByRole('button', { name: label, exact: true }).click();
  if (action === 'uninstall') await dialog(page).getByRole('button', { name: 'Remove', exact: true }).click();
  expect((await saved).status()).toBe(200);
  await expect(dialog(page).getByRole('heading', { name: 'Modules', exact: true })).toBeVisible();
}

function decisionOptions(upstreams) {
  return { config: {
    decision_provider: 'first',
    providers: upstreams.map((upstream, index) => ({ id: index ? 'second' : 'first',
      name: index ? 'Second API' : 'First API', base_url: upstream.url + '/v1',
      protocol: 'responses', auth_mode: 'api_key', api_key: index ? 'second-key' : 'first-key',
      decision_api: { protocol: 'openai', model: 'fixture-model' } })),
  } };
}

async function openDecision(page) {
  await moduleActions(page, 'Decision API').getByRole('button', { name: 'Configure Decision API', exact: true }).click();
  await expect(dialog(page).getByLabel('Default service', { exact: true })).toBeVisible();
}

test('U06 模组安装、启停、设置入口与卸载对应真实状态和进程', async ({ page, moduleEmpFactory, moduleRelease }) => {
  const emp = await moduleEmpFactory();
  const module = moduleRelease.modules.get('decision');
  await emp.login(page);
  await openModules(page);
  await expectModule(emp, module, { installed: false });
  await expect(moduleActions(page, 'Decision API').getByRole('button', { name: 'Configure Decision API', exact: true })).toBeDisabled();
  await changeModule(page, 'decision', 'Decision API', 'install');
  await expectModule(emp, module, { installed: true, enabled: true });
  expect(moduleRelease.downloads.filter(row => row.id === 'decision')).toHaveLength(1);
  await changeModule(page, 'decision', 'Decision API', 'disable');
  await expectModule(emp, module, { installed: true });
  await changeModule(page, 'decision', 'Decision API', 'enable');
  await expectModule(emp, module, { installed: true, enabled: true });
  await openDecision(page);
  await expectModule(emp, module, { installed: true, enabled: true });
  await dialog(page).getByRole('button', { name: 'Back to previous dialog', exact: true }).click();
  await changeModule(page, 'decision', 'Decision API', 'disable');
  await expectModule(emp, module, { installed: true });
  await expect(moduleActions(page, 'Decision API').getByRole('button', { name: 'Configure Decision API', exact: true })).toBeDisabled();
  await changeModule(page, 'decision', 'Decision API', 'uninstall');
  await expectModule(emp, module, { installed: false });
  await expect(moduleActions(page, 'Decision API').getByRole('button', { name: 'Install', exact: true })).toBeEnabled();
  await page.reload();
  await openModules(page);
  await expectModule(emp, module, { installed: false });
});

for (const protocol of [2, 3]) {
  test(`U06 API${protocol} Decision 面板保存所选服务和模型后真实请求切换上游`, async ({ page, context, panelDevice, moduleEmpFactory, moduleRelease, decisionUpstreams }) => {
    const {emp, module} = protocol === 2
      ? {emp:await moduleEmpFactory(decisionOptions(decisionUpstreams)), module:moduleRelease.modules.get('decision')}
      : await panelDevice('decision', protocol, decisionOptions(decisionUpstreams));
    await emp.login(page);
    await openModules(page);
    if (protocol === 2) await changeModule(page, 'decision', 'Decision API', 'install');
    await expectModule(emp, module, { installed: true, enabled: true });
    const { api_key: key } = await emp.json('/api/decisions/connection');
    expect(key).toEqual(expect.any(String));
    const call = async () => {
      const response = await fetch(emp.baseURL + '/v1/decisions', { method: 'POST',
        headers: { 'Content-Type': 'application/json', Authorization: 'Bearer ' + key },
        body: JSON.stringify({ state: 'U06 fixture', questions: {} }),
      });
      expect(response.status, await response.clone().text()).toBe(200);
      expect(await response.json()).toMatchObject({ status: 'completed' });
    };
    await call();
    expect(decisionUpstreams[0].requests.filter(row => row.method === 'POST')).toEqual([
      expect.objectContaining({ path: '/v1/decisions', authorization: 'Bearer first-key', model: 'fixture-model' }),
    ]);
    expect(decisionUpstreams[1].requests.filter(row => row.method === 'POST')).toEqual([]);
    await openDecision(page);
    await dialog(page).getByLabel('Default service', { exact: true }).selectOption({ label: 'Second API' });
    await expect(dialog(page).getByLabel('Decision model', { exact: true })).toBeEnabled();
    await dialog(page).getByLabel('Decision model', { exact: true }).selectOption('spare-model');
    await dialog(page).getByRole('button', {name:'Add service', exact:true}).click();
    await back(page);
    await expect(dialog(page).getByLabel('Default service', {exact:true})).toHaveValue('second');
    await expect(dialog(page).getByLabel('Decision model', {exact:true})).toHaveValue('spare-model');
    await dialog(page).locator('[data-decision-gateway]').click();
    await expect(dialog(page).locator('#decision_local_key')).toHaveValue(key);
    await back(page);
    await expect(dialog(page).getByLabel('Decision model', {exact:true})).toHaveValue('spare-model');
    await changeOtherSetting(context, emp);
    await dialog(page).getByRole('button', { name: 'Save', exact: true }).click();
    if (protocol === 2) {
      await expect(dialog(page).locator('#modal_status')).toContainText('Configuration changed elsewhere');
      await dialog(page).getByRole('button', { name: 'Save', exact: true }).click();
    }
    await expect(dialog(page).getByRole('heading', { name: 'Modules', exact: true })).toBeVisible();
    for (const config of [await emp.config(), await emp.storedConfig()]) {
      expect(config.auto_review_fallback).toBe(false);
      expect(config.decision_provider).toBe('second');
      expect(config.providers.find(row => row.id === 'second').decision_api)
        .toEqual({ protocol: 'openai', model: 'spare-model' });
    }
    await call();
    expect(decisionUpstreams[1].requests.filter(row => row.method === 'POST')).toEqual([
      expect.objectContaining({ path: '/v1/decisions', authorization: 'Bearer second-key', model: 'spare-model' }),
    ]);
    expect(decisionUpstreams[0].requests.filter(row => row.method === 'POST')).toHaveLength(1);
    await page.reload();
    await openModules(page);
    await openDecision(page);
    await expect(dialog(page).getByLabel('Default service', { exact: true })).toHaveValue('second');
    await expect(dialog(page).getByLabel('Decision model', { exact: true })).toHaveValue('spare-model');
  });
}

async function retireDecisionInOtherTab({ page, context, moduleEmpFactory, moduleRelease, decisionUpstreams }, action, beforeRetire = () => {}) {
  const emp = await moduleEmpFactory(decisionOptions(decisionUpstreams));
  const module = moduleRelease.modules.get('decision');
  await emp.login(page);
  await openModules(page);
  await changeModule(page, 'decision', 'Decision API', 'install');
  await expectModule(emp, module, { installed: true, enabled: true });
  await openDecision(page);
  const refresh = dialog(page).getByRole('button', { name: 'Refresh list', exact: true });
  await expect(refresh).toBeEnabled();
  const refreshed = page.waitForResponse(response => new URL(response.url()).pathname === '/api/decisions/models');
  await refresh.click();
  expect((await refreshed).status()).toBe(200);
  await expect(refresh).toBeEnabled();
  await beforeRetire(refresh);
  const controller = await context.newPage();
  try {
    await controller.goto(emp.baseURL);
    await openModules(controller);
    await changeModule(controller, 'decision', 'Decision API', 'disable');
    await expectModule(emp, module, { installed: true });
    if (action === 'uninstall') {
      await changeModule(controller, 'decision', 'Decision API', 'uninstall');
      await expectModule(emp, module, { installed: false });
    }
  } finally {
    await controller.close();
  }
  return { emp, refresh };
}

for (const action of ['disable', 'uninstall']) {
  const label = action === 'disable' ? '停用' : '卸载';
  test(`U06 ${label} Decision 后独立请求返回 module_disabled 且不到上游`, async ({ page, context, moduleEmpFactory, moduleRelease, decisionUpstreams }) => {
    const { emp } = await retireDecisionInOtherTab({ page, context, moduleEmpFactory, moduleRelease, decisionUpstreams }, action);
    const sent = decisionUpstreams.map(upstream => upstream.requests.length);
    const response = await emp.request('/api/decisions/models', { provider: 'first', protocol: 'openai' });
    expect(response.status).toBe(404);
    expect((await response.json()).error.code).toBe('module_disabled');
    expect(decisionUpstreams.map((upstream, index) => upstream.requests.slice(sent[index]))).toEqual([[], []]);
  });

  test(`U06 另一标签页${label}后旧 Decision 控件不产生请求`, async ({ page, context, moduleEmpFactory, moduleRelease, decisionUpstreams }) => {
    const requests = [], errors = [];
    const { refresh } = await retireDecisionInOtherTab({ page, context, moduleEmpFactory, moduleRelease, decisionUpstreams }, action, async control => {
      await control.evaluate(button => {
        window.retiredDecisionRefresh = () => button.click();
        const callback = button.onclick;
        window.retiredDecisionCallback = () => callback.call(button, new MouseEvent('click'));
      });
      page.on('request', request => {
        if (new URL(request.url()).pathname.startsWith('/api/decisions/')) requests.push(request.url());
      });
      page.on('pageerror', error => errors.push(error.message));
    });
    await expect(refresh).toHaveCount(0);
    await page.evaluate(() => window.retiredDecisionRefresh());
    await page.evaluate(() => window.retiredDecisionCallback());
    await page.evaluate(() => new Promise(resolve => requestAnimationFrame(() => resolve())));
    expect(requests).toEqual([]);
    expect(errors).toEqual([]);
  });
}

async function signInTeam(page, server, username) {
  await dialog(page).getByRole('button', { name: 'Sign in', exact: true }).click();
  await dialog(page).getByRole('button', { name: 'Set workspace manually', exact: true }).click();
  await dialog(page).getByLabel('Workspace address', { exact: true }).fill(server.url);
  await dialog(page).getByLabel('Username', { exact: true }).fill(username);
  await dialog(page).getByLabel('Password', { exact: true }).fill(server.password);
  await dialog(page).getByRole('button', { name: 'Sign in', exact: true }).click();
  await expect(dialog(page).getByRole('button', { name: 'Manage', exact: true })).toBeVisible();
}

for (const protocol of [2, 3]) {
test(`U06 API${protocol} Team 加入、管理员审核入口与成员同步获批共享订阅`, async ({page, context, teamDevice, teamServer, responseGates}) => {
  const claims = { exp: Math.floor(Date.now() / 1000) + 86400, 'https://api.openai.com/auth': {
    chatgpt_account_id: 'u06-subscription', chatgpt_plan_type: 'pro',
  } };
  const token = 'e30.' + Buffer.from(JSON.stringify(claims)).toString('base64url') + '.fixture';
  const {emp:admin, module} = await teamDevice(protocol, { catalog: teamServer.catalog, config: { codex_base_url: teamServer.url + '/v1' },
    nativeAuth: { tokens: { account_id: 'u06-subscription', access_token: token, id_token: token } } });
  const personalCatalog = teamServer.catalog.map(model => ({...model, slug:'u06-personal-model', display_name:'U06 personal model'}));
  const {emp:member} = await teamDevice(protocol, {catalog:personalCatalog, config:{codex_base_url:teamServer.url + '/v1'}});
  const memberPage = await context.newPage();
  try {
    for (const [emp, browserPage] of [[admin, page], [member, memberPage]]) {
      await emp.login(browserPage);
      await openModules(browserPage);
      if (protocol === 2) await changeModule(browserPage, 'team', 'Team Workspace', 'install');
      await expectModule(emp, module, { installed: true, enabled: true });
      await moduleActions(browserPage, 'Team Workspace').getByRole('button', { name: 'Configure Team Workspace', exact: true }).click();
      await expect(dialog(browserPage).getByRole('heading', { name: 'Join Workspace', exact: true })).toBeVisible();
    }
    await signInTeam(page, teamServer, 'manager');
    expect((await admin.json('/api/team/status')).identity.member.role).toBe('team_admin');
    await dialog(page).getByRole('button', { name: 'Manage', exact: true }).click();
    await expect(dialog(page).getByRole('tab', { name: 'Manage subscriptions', exact: true })).toBeVisible();

    await dialog(memberPage).getByRole('button', { name: 'Set workspace manually', exact: true }).click();
    await dialog(memberPage).getByLabel('Workspace address', { exact: true }).fill(teamServer.url);
    await dialog(memberPage).getByLabel('Seven-digit join code', { exact: true }).fill(teamServer.code);
    await dialog(memberPage).getByLabel('Nickname', { exact: true }).fill('U06 member');
    await dialog(memberPage).getByLabel('Username', { exact: true }).fill('researcher');
    await dialog(memberPage).getByLabel('Choose a password', { exact: true }).fill(teamServer.password);
    await dialog(memberPage).getByRole('button', { name: 'Request to join', exact: true }).click();
    await expect(dialog(memberPage).getByRole('heading', { name: 'Waiting for approval', exact: true })).toBeVisible();
    expect((await member.json('/api/team/status')).joined).toBe(false);
    await dialog(page).getByRole('button', { name: 'Back to previous dialog', exact: true }).click();
    await dialog(page).getByRole('button', { name: 'Manage', exact: true }).click();
    const pending = dialog(page).getByRole('row').filter({ hasText: 'U06 member' });
    await pending.getByRole('button', { name: 'Approve', exact: true }).click();
    await expect(dialog(memberPage).getByRole('button', { name: 'Sync', exact: true })).toBeVisible();
    const identity = await member.json('/api/team/status');
    expect(identity).toMatchObject({ joined: true, identity: { member: { role: 'member', sync: true } } });
    await expect(dialog(memberPage).getByRole('button', { name: 'Manage', exact: true })).toHaveCount(0);
    await expect(dialog(memberPage).getByRole('tab', { name: 'Manage subscriptions', exact: true })).toHaveCount(0);
    await expect(dialog(memberPage).getByRole('button', { name: 'Approve sharing', exact: true })).toHaveCount(0);

    await dialog(page).getByRole('button', { name: 'Back to previous dialog', exact: true }).click();
    await dialog(page).getByRole('button', { name: 'Upload', exact: true }).click();
    await expect(dialog(page).getByRole('button', { name: 'Upload', exact: true })).toBeEnabled();
    const published = page.waitForResponse(response => new URL(response.url()).pathname === '/api/team/publish');
    await dialog(page).getByRole('button', { name: 'Upload', exact: true }).click();
    const publication = await (await published).json();
    expect(publication.review_required).toBe(true);
    await expect(dialog(page).getByRole('button', { name: 'Manage', exact: true })).toBeVisible();
    await dialog(memberPage).getByRole('button', { name: 'Sync', exact: true }).click();
    await expect(dialog(memberPage).getByRole('button', { name: 'Sync', exact: true })).toBeEnabled();
    expect((await member.config()).accounts).toEqual([]);
    await dialog(page).getByRole('button', { name: 'Manage', exact: true }).click();
    await dialog(page).getByRole('tab', { name: 'Manage subscriptions', exact: true }).click();
    const approved = page.waitForResponse(response => new URL(response.url()).pathname === '/api/team/review_service');
    await dialog(page).getByRole('button', { name: 'Approve sharing', exact: true }).click();
    expect((await approved).status()).toBe(200);
    await expect(dialog(page).getByRole('button', { name: 'Stop sharing', exact: true })).toBeVisible();
    const synced = memberPage.waitForResponse(response => new URL(response.url()).pathname === '/api/team/sync');
    const syncedCatalog = memberPage.waitForResponse(response => new URL(response.url()).pathname === '/api/catalog/refresh');
    await dialog(memberPage).getByRole('button', { name: 'Sync', exact: true }).click();
    expect((await synced).status()).toBe(200);
    const accountID = 'team-' + publication.id;
    await expect.poll(async () => (await member.config()).accounts.map(row => row.id)).toEqual([accountID]);
    const account = (await member.config()).accounts.find(row => row.id === accountID);
    expect(account.credential_set).toBe(true);
    await expect(serviceCard(memberPage, account.name)).toBeVisible();
    expect((await syncedCatalog).status()).toBe(200);
    const shownCatalog = () => memberPage.evaluate(() => state.catalog_models);
    await expect.poll(shownCatalog).toEqual((await member.config()).catalog_models);
    const syncResult = () => dialog(memberPage).locator('[data-team-sync-result]');
    const syncButton = () => dialog(memberPage).getByRole('button', { name: 'Sync', exact: true });
    await syncButton().click();
    await expect(syncResult()).toHaveText('Sync complete. No shared subscriptions need updating.');
    await expect(memberPage.getByText('Sync complete. No shared subscriptions need updating.', {exact:true})).toHaveCount(1);

    const partial = async route => {
      const response = await route.fetch();
      await route.fulfill({ response, json: { ...await response.json(), invalid: 1 } });
    };
    await memberPage.route('**/api/team/sync', partial);
    await syncButton().click();
    await expect(syncResult()).toContainText('shared logins could not be read');
    await memberPage.unroute('**/api/team/sync', partial);
    await memberPage.keyboard.press('Escape');
    await expect(dialog(memberPage)).toHaveAccessibleName('Modules');
    await teamGear(memberPage).click();
    await expect(syncResult()).toBeHidden();
    await expect(syncResult()).toBeEmpty();

    const openProfile = async () => {
      await dialog(memberPage).getByRole('button', {name:'Profiles', exact:true}).click();
      await dialog(memberPage).locator('[data-team-profile-member]').click();
    };
    await openProfile();
    await expect(dialog(memberPage).getByRole('listitem', {name:/Token · 0 · API estimate · USD · .?0\.00$/})).toBeVisible();
    const back = () => dialog(memberPage).getByRole('button', {name:'Back to previous dialog', exact:true});
    await back().click();
    await back().click();
    let reportsEstimate = true;
    const dailyProfile = async route => {
      const response = await route.fetch();
      const profile = await response.json();
      const activity = profile.activity.map(({day, online_at}) => ({day, online_at,
        input_tokens:7, output_tokens:3,
        ...(reportsEstimate ? {requests:1, estimated_usd_nanos:420_000_000} : {})}));
      await route.fulfill({response, json:{...profile, activity}});
    };
    await memberPage.route('**/api/team/profile', dailyProfile);
    await openProfile();
    await expect(dialog(memberPage).getByRole('listitem', {name:/Token · 10 · API estimate · USD · .?0\.42$/})).toBeVisible();
    await back().click();
    await back().click();
    reportsEstimate = false;
    await openProfile();
    await expect(dialog(memberPage).getByRole('listitem', {name:/Token · 10 · API estimate · USD · —$/})).toBeVisible();
    await memberPage.unroute('**/api/team/profile', dailyProfile);
    await back().click();
    await back().click();

    const usage = await responseGates('/api/team/usage', 'POST', memberPage);
    await dialog(memberPage).locator('[data-team-usage-toggle]').click();
    expect((await usage.arrived).response.status()).toBe(200);
    await memberPage.keyboard.press('Escape');
    await expect(dialog(memberPage)).toHaveAccessibleName('Modules');
    await teamGear(memberPage).click();
    await expect(dialog(memberPage).locator('[data-team-breakdown]')).toBeHidden();
    usage.release();
    const closed = await Promise.race([usage.cancelled, usage.finished.then(() => null)]);
    expect(closed?.errorText).toMatch(/ABORTED|CANCELLED/i);
    await memberPage.reload();
    await expect(serviceCard(memberPage, account.name)).toBeVisible();
    expect((await member.storedConfig()).accounts.map(row => row.id)).toContain(accountID);
    await expectModule(admin, module, { installed: true, enabled: true });
    await expectModule(member, module, { installed: true, enabled: true });
    await openModules(memberPage);
    await teamGear(memberPage).click();
    await dialog(memberPage).getByRole('button', {name:'Sign out', exact:true}).click();
    const signedOut = memberPage.waitForResponse(response => new URL(response.url()).pathname === '/api/team/logout');
    const signedOutCatalog = memberPage.waitForResponse(response => new URL(response.url()).pathname === '/api/catalog/refresh');
    await dialog(memberPage).getByRole('button', {name:'Sign out', exact:true}).click();
    expect((await signedOut).status()).toBe(200);
    await expect(serviceCard(memberPage, account.name)).toHaveCount(0);
    expect((await signedOutCatalog).status()).toBe(200);
    await expect.poll(shownCatalog).toEqual((await member.config()).catalog_models);
    expect((await member.json('/api/team/status')).joined).toBe(false);

    await expect(dialog(memberPage).getByLabel('Username', {exact:true})).toBeVisible();
    await dialog(memberPage).getByLabel('Username', {exact:true}).fill('researcher');
    await dialog(memberPage).getByLabel('Password', {exact:true}).fill(teamServer.password);
    await dialog(memberPage).getByRole('button', {name:'Sign in', exact:true}).click();
    await expect(dialog(memberPage).getByRole('button', {name:'Sync', exact:true})).toBeVisible();

    const syncGate = await responseGates('/api/team/sync', 'POST', memberPage);
    await dialog(memberPage).getByRole('button', {name:'Sync', exact:true}).click();
    expect((await syncGate.arrived).response.status()).toBe(200);
    const saved = (await member.storedConfig()).accounts.find(row => row.id === accountID);
    await access(saved.auth_file);
    await releaseSyncAfterDisable(member, memberPage, context, syncGate);
    await moduleActions(memberPage, 'Team Workspace').getByRole('button', {name:'Remove', exact:true}).click();
    await expect(dialog(memberPage).getByText('Uninstalling signs out of the workspace and removes its synced credentials from this device.')).toBeVisible();
    await dialog(memberPage).getByRole('button', {name:'Remove', exact:true}).click();
    await expect(dialog(memberPage)).toHaveAccessibleName('Modules');
    await expectModule(member, module, {installed:false});
    await expect(serviceCard(memberPage, account.name)).toHaveCount(0);
    expect((await member.storedConfig()).accounts).toEqual([]);
    await expect(access(saved.auth_file)).rejects.toMatchObject({code:'ENOENT'});
    await dialog(page).getByRole('tab', {name:'Manage members', exact:true}).click();
    await dialog(page).getByRole('button', {name:'Transfer administrator role', exact:true}).click();
    await dialog(page).locator('#team_successor').selectOption({label:'U06 member'});
    const transferred = page.waitForResponse(response => new URL(response.url()).pathname === '/api/team/handover');
    await dialog(page).getByRole('button', {name:'Transfer administrator role', exact:true}).click();
    expect((await transferred).status()).toBe(200);
    await expect(dialog(page).getByRole('heading', {name:'Join Workspace', exact:true})).toBeVisible();
    await expect(page.getByRole('heading', {name:'EMP', exact:true})).toBeVisible();
    expect((await admin.json('/api/team/status')).joined).toBe(false);
  } finally {
    await Promise.all([admin.stop(), member.stop()]);
    await memberPage.close();
  }
});
}

for (const [id, name, control] of [
  ['gateway', 'Device Gateway', 'Device connections'],
  ['aggregate', 'Aggregate Routing', 'Add aggregate route'],
]) {
  test(`U06 ${name} opens through the API2 adapter`, async ({page, moduleEmpFactory, moduleRelease}) => {
    const emp = await moduleEmpFactory();
    await emp.login(page);
    await openModules(page);
    await changeModule(page, id, name, 'install');
    await expectModule(emp, moduleRelease.modules.get(id), {installed:true, enabled:true});
    await moduleActions(page, name).getByRole('button', {name:`Configure ${name}`, exact:true}).click();
    const panel = dialog(page).locator('emp-module-panel');
    await expect(panel.getByRole('button', {name:control, exact:true})).toBeVisible();
    expect(await panel.evaluate(node => node.shadowRoot)).toBeNull();
    await dialog(page).getByRole('button', {name:'Back to previous dialog', exact:true}).click();
    await expect(dialog(page)).toHaveAccessibleName('Modules');
  });
}

test('U06 a delayed enable response cannot restore the Aggregate gear or toolbar', async ({page, context, moduleEmpFactory, responseGates}) => {
  const emp = await moduleEmpFactory();
  const id = 'aggregate', name = 'Aggregate Routing';
  await emp.login(page);
  await openModules(page);
  await changeModule(page, id, name, 'install');
  await changeModule(page, id, name, 'disable');
  const gear = moduleActions(page, name).getByRole('button', {name:'Configure ' + name, exact:true});
  const toolbar = page.locator('#catalog_aggregate_open');
  const gate = await responseGates('/api/modules', 'POST');
  await moduleActions(page, name).getByRole('button', {name:'Enable', exact:true}).click();
  expect((await gate.arrived).response.status()).toBe(200);
  await expect(toolbar).toHaveCount(1);
  const controller = await context.newPage();
  try {
    await controller.goto(emp.baseURL);
    await openModules(controller);
    await changeModule(controller, id, name, 'disable');
    await expect(toolbar).toHaveCount(0);
    await expect(gear).toBeDisabled();
    gate.release();
    await gate.finished;
    await expect(dialog(page).locator('#modal_status')).toBeEmpty();
    await expect(gear).toBeDisabled();
    await expect(toolbar).toHaveCount(0);
  } finally {
    await controller.close();
  }
});

for (const leave of ['Back', 'Escape']) {
  test(`U06 ${leave} leaves Add Service after Decision is disabled from another tab`, async ({page, context, moduleEmpFactory, decisionUpstreams}) => {
    const emp = await moduleEmpFactory(decisionOptions(decisionUpstreams));
    await emp.login(page);
    await openModules(page);
    await changeModule(page, 'decision', 'Decision API', 'install');
    await openDecision(page);
    await dialog(page).locator('[data-decision-add-service]').click();
    const controller = await context.newPage();
    try {
      await controller.goto(emp.baseURL);
      await openModules(controller);
      await changeModule(controller, 'decision', 'Decision API', 'disable');
      await expect.poll(() => page.evaluate(() => moduleSettings.active('decision'))).toBe(false);
      if (leave === 'Back') await dialog(page).getByRole('button', {name:'Back to previous dialog'}).click();
      else await page.keyboard.press('Escape');
      await expect(dialog(page)).toHaveAccessibleName('Modules');
      await expect(moduleActions(page, 'Decision API').getByRole('button', {name:'Configure Decision API'})).toBeDisabled();
    } finally {
      await controller.close();
    }
  });
}

test('U06 a retired Team approval read cannot issue a notice or schedule another poll', async ({page, context, moduleEmpFactory, teamServer}) => {
  const emp = await moduleEmpFactory({catalog:teamServer.catalog});
  await emp.login(page);
  await page.clock.install();
  await page.clock.pauseAt(new Date(Date.now() + 1000));
  await openModules(page);
  await changeModule(page, 'team', 'Team Workspace', 'install');
  const gear = () => moduleActions(page, 'Team Workspace').getByRole('button', {name:'Configure Team Workspace', exact:true});
  await gear().click();
  await signInTeam(page, teamServer, 'manager');
  await page.keyboard.press('Escape');
  await page.evaluate(() => {
    const text = Response.prototype.text;
    const schedule = window.setTimeout;
    let release, captured;
    const held = new Promise(resolve => { release = resolve; });
    window.approvalRead = {
      release, captured:new Promise(resolve => { captured = resolve; }), scheduled:0
    };
    window.setTimeout = (callback, delay, ...args) => {
      if (delay === 10000 && callback.name === 'checkApprovals') window.approvalRead.scheduled++;
      return schedule(callback, delay, ...args);
    };
    Response.prototype.text = async function () {
      const body = await text.call(this);
      if (new URL(this.url).pathname !== '/api/team/list_members') return body;
      Response.prototype.text = text;
      captured(this.status);
      await held;
      return JSON.stringify({members:[{id:'retired-approval', name:'Retired member', pending:true}]});
    };
  });
  await page.clock.runFor(1500);
  expect(await page.evaluate(() => window.approvalRead.captured)).toBe(200);
  const controller = await context.newPage();
  try {
    await controller.goto(emp.baseURL);
    await openModules(controller);
    await changeModule(controller, 'team', 'Team Workspace', 'disable');
    await expect(gear()).toBeDisabled();
    await changeModule(controller, 'team', 'Team Workspace', 'enable');
    await expect(gear()).toBeEnabled();
    await gear().click();
    await expect(dialog(page).getByRole('button', {name:'Manage', exact:true})).toBeVisible();
    await page.keyboard.press('Escape');
    await page.evaluate(async () => {
      window.approvalRead.release();
      await new Promise(resolve => {
        const boundary = new MessageChannel();
        boundary.port1.onmessage = resolve;
        boundary.port2.postMessage(null);
      });
    });
    await expect(page.locator('[data-island-member-approve="retired-approval"]')).toHaveCount(0);
    expect(await page.evaluate(() => window.approvalRead.scheduled)).toBe(0);
    const nextPoll = page.waitForResponse(response => new URL(response.url()).pathname === '/api/team/list_members');
    await page.clock.runFor(1500);
    expect((await nextPoll).status()).toBe(200);
    await expect.poll(() => page.evaluate(() => window.approvalRead.scheduled)).toBe(1);
  } finally {
    await controller.close();
  }
});

function signalModulesChanged(page) {
  return page.evaluate(() => {
    const channel = new BroadcastChannel('emp-management-events');
    channel.postMessage(['modules-updated', '{}']);
    channel.close();
  });
}

const teamGear = page => moduleActions(page, 'Team Workspace')
  .getByRole('button', {name:'Configure Team Workspace', exact:true});
async function releaseSyncAfterDisable(emp, page, context, gate) {
  const controller = await context.newPage();
  try {
    await controller.goto(emp.baseURL);
    await openModules(controller);
    await changeModule(controller, 'team', 'Team Workspace', 'disable');
    await expect(teamGear(page)).toBeDisabled();
    const receipts = [];
    const capture = response => {
      const path = new URL(response.url()).pathname;
      if (['/api/config', '/api/catalog/refresh', '/api/integration'].includes(path)) receipts.push(path);
    };
    page.on('response', capture);
    try {
      gate.release();
      await gate.finished;
      await expect.poll(() => receipts).toEqual(expect.arrayContaining(['/api/config','/api/catalog/refresh','/api/integration']));
      await expect(dialog(page)).toHaveAccessibleName('Modules');
      await expect(dialog(page).getByRole('button', {name:'Sync', exact:true})).toHaveCount(0);
    } finally {
      page.off('response', capture);
    }
  } finally {
    await controller.close();
  }
}

test('U06 API2 Team finishes a committed sync after another tab disables the module', async ({page, context, teamDevice, teamServer, responseGates}) => {
  const {emp} = await teamDevice(2, {catalog:teamServer.catalog});
  await emp.login(page);
  await openModules(page);
  await changeModule(page, 'team', 'Team Workspace', 'install');
  await teamGear(page).click();
  await signInTeam(page, teamServer, 'manager');
  const gate = await responseGates('/api/team/sync', 'POST');
  await dialog(page).getByRole('button', {name:'Sync', exact:true}).click();
  expect((await gate.arrived).response.status()).toBe(200);
  await releaseSyncAfterDisable(emp, page, context, gate);
});

const approvalSelector = '[data-island-member-approve], [data-notification-action^="approve:"]';
const approvalButtons = page => page.locator(approvalSelector);

function teamRequests(page, operation) {
  const requests = [];
  page.on('request', request => {
    if (new URL(request.url()).pathname === '/api/team/' + operation) requests.push(request);
  });
  return requests;
}

for (const protocol of [2, 3]) {
  test(`U06 API${protocol} Team hands off approvals and cancels foreground reads`, async ({page, teamDevice, teamServer, responseGates}) => {
    const {emp} = await teamDevice(protocol, {catalog:teamServer.catalog});
    await page.clock.install();
    await page.emulateMedia({reducedMotion:'reduce'});
    await emp.login(page);
    await page.clock.pauseAt(new Date(Date.now() + 1000));
    await openModules(page);
    if (protocol === 2) await changeModule(page, 'team', 'Team Workspace', 'install');
    await teamGear(page).click();
    await teamServer.request('join', {name:'first-waiting', nickname:'First pending member',
      code:teamServer.code, password:teamServer.password});

    const overview = teamRequests(page, 'overview');
    const polls = teamRequests(page, 'list_members');
    const overviewGate = await responseGates('/api/team/overview', 'POST');
    await signInTeam(page, teamServer, 'manager');
    expect((await overviewGate.arrived).response.status()).toBe(200);
    const activePoll = await responseGates('/api/team/list_members', 'POST');
    await page.clock.runFor(1500);
    expect((await activePoll.arrived).response.status()).toBe(200);
    expect(polls).toHaveLength(1);
    await page.keyboard.press('Escape');
    await expect(dialog(page)).toHaveAccessibleName('Modules');
    for (const gate of [overviewGate, activePoll]) {
      expect((await gate.cancelled).errorText).toMatch(/ABORTED|CANCELLED/i);
      gate.release();
    }

    await page.clock.runFor(1500);
    await expect(approvalButtons(page)).toHaveCount(1);
    await page.evaluate(selector => {
      window.repeatedApproval = 0;
      const observer = new MutationObserver(changes => {
        for (const change of changes) for (const node of change.addedNodes) {
          if (node instanceof Element && node.querySelector(selector)) window.repeatedApproval++;
        }
      });
      observer.observe(document.getElementById('notification_stack'), {childList:true});
    }, approvalSelector);
    expect(polls).toHaveLength(2);
    const stale = await responseGates('/api/team/list_members', 'POST');
    await page.clock.runFor(10000);
    expect((await stale.arrived).response.status()).toBe(200);
    const accepted = page.waitForResponse(response => new URL(response.url()).pathname === '/api/team/member_access');
    await approvalButtons(page).click();
    expect((await accepted).status()).toBe(200);
    await expect(approvalButtons(page)).toHaveCount(0);
    stale.release();
    await stale.finished;
    await page.evaluate(() => new Promise(resolve => {
      const channel = new MessageChannel();
      channel.port1.onmessage = resolve;
      channel.port2.postMessage(null);
    }));
    const next = page.waitForResponse(response => new URL(response.url()).pathname === '/api/team/list_members');
    await page.clock.runFor(10000);
    expect((await next).status()).toBe(200);
    await expect(approvalButtons(page)).toHaveCount(0);
    expect(await page.evaluate(() => window.repeatedApproval)).toBe(0);
    expect(overview).toHaveLength(1);

    await changeModule(page, 'team', 'Team Workspace', 'disable');
    await expect(teamGear(page)).toBeDisabled();
    const remaining = polls.length;
    await page.clock.runFor(20000);
    expect(polls).toHaveLength(remaining);
    await expect(approvalButtons(page)).toHaveCount(0);
  });

  test(`U06 API${protocol} Team retires old actions while importing a new generation`, async ({page, teamDevice, teamServer, responseGates}) => {
    const {emp} = await teamDevice(protocol, {catalog:teamServer.catalog});
    await page.clock.install();
    await page.emulateMedia({reducedMotion:'reduce'});
    await emp.login(page);
    await page.clock.pauseAt(new Date(Date.now() + 1000));
    await openModules(page);
    if (protocol === 2) await changeModule(page, 'team', 'Team Workspace', 'install');
    await teamGear(page).click();
    await teamServer.request('join', {name:'waiting', nickname:'Pending member',
      code:teamServer.code, password:teamServer.password});
    await signInTeam(page, teamServer, 'manager');
    await page.keyboard.press('Escape');
    await page.clock.runFor(1500);
    await expect(approvalButtons(page)).toHaveCount(1);
    await expect(page.getByRole('heading', {name:'EMPT', exact:true})).toBeVisible();
    const status = await emp.json('/api/modules');
    status.modules.find(row => row.id === 'team').ui.panel.generation++;
    const script = await responseGates('/assets/module-team.js');
    await page.route('**/api/modules', route => route.request().method() === 'GET'
      ? route.fulfill({json:status}) : route.fallback());
    await signalModulesChanged(page);
    expect((await script.arrived).response.status()).toBe(200);
    await expect(approvalButtons(page)).toHaveCount(0);
    await expect(page.getByRole('heading', {name:'EMP', exact:true})).toBeVisible();
    script.release();
    await script.finished;
  });
}

test('U06 a successful module operation refreshes configuration after a newer status read wins', async ({page, moduleEmpFactory, upstream, responseGates}) => {
  const emp = await moduleEmpFactory({config:{
    providers:[{id:'provider', name:'Before module operation', base_url:upstream.url + '/v1',
      protocol:'responses', auth_mode:'api_key', api_key:'fixture-key'}]
  }});
  const toolbar = page.locator('#catalog_aggregate_open');
  const providerName = () => page.evaluate(() => state.providers[0].name);
  await emp.login(page);
  await openModules(page);
  await changeModule(page, 'aggregate', 'Aggregate Routing', 'install');
  await expect.poll(providerName).toBe('Before module operation');

  const committed = await responseGates('/api/modules', 'POST');
  await moduleActions(page, 'Aggregate Routing').getByRole('button', {name:'Disable', exact:true}).click();
  expect((await committed.arrived).response.status()).toBe(200);
  await expect(toolbar).toHaveCount(0);
  const config = await emp.config();
  config.providers[0].name = 'After module operation';
  expect((await emp.request('/api/config', config)).status).toBe(200);
  await expect.poll(providerName).toBe('Before module operation');
  const earlier = await responseGates('/api/modules');
  committed.release();
  expect((await earlier.arrived).response.status()).toBe(200);

  const newer = page.waitForResponse(response => response.request().method() === 'GET'
    && new URL(response.url()).pathname === '/api/modules');
  await signalModulesChanged(page);
  await (await newer).finished();
  await page.evaluate(() => new Promise(resolve => requestAnimationFrame(resolve)));
  earlier.release();
  await earlier.finished;
  await expect.poll(providerName).toBe('After module operation');
});

function browserTurn(page) {
  return page.evaluate(() => new Promise(resolve => {
    const channel = new MessageChannel();
    channel.port1.onmessage = resolve;
    channel.port2.postMessage(null);
  }));
}

const teamResponse = (page, operation) => page.waitForResponse(response =>
  new URL(response.url()).pathname === '/api/team/' + operation);

async function teamReviewDevice(page, teamDevice, teamServer, protocol) {
  const {emp} = await teamDevice(protocol, {catalog:teamServer.catalog});
  await page.clock.install();
  await page.emulateMedia({reducedMotion:'reduce'});
  await emp.login(page);
  await page.clock.pauseAt(new Date(Date.now() + 1000));
  await openModules(page);
  if (protocol === 2) await changeModule(page, 'team', 'Team Workspace', 'install');
  await teamGear(page).click();
  return emp;
}

async function addPendingMember(teamServer) {
  await teamServer.request('join', {name:'review-member', nickname:'Review member',
    code:teamServer.code, password:teamServer.password});
}

test('S11bfix 01 module notification buttons only receive host-generated attributes', async ({page, emp}) => {
  await emp.login(page);
  await page.evaluate(async () => {
    const row = {ui:{panel:{requests:[{kind:'notification.show'}]}}};
    const host = {showNotice:createNotifications({$,tr,getLanguage:() => document.documentElement.lang}).show};
    const {context} = modulePanelContext(row, new AbortController(), () => true, host, id => { window.noticeAction = id; });
    await context.request('notification.show', {message:'Notice field boundary', persist:true, actions:[
      {id:'continue', label:'Continue', primary:true, attributes:{'data-extra':'discard','data-ui-action':''}}
    ]});
  });
  const button = page.locator('#notification').getByRole('button', {name:'Continue'});
  await expect(button).toBeVisible();
  expect(await button.evaluate(node => node.getAttributeNames().sort())).toEqual(['class','data-notification-action','type']);
  await button.click();
  expect(await page.evaluate(() => window.noticeAction)).toBe('continue');
});

for (const loss of ['another tab signs out', 'identity refresh returns 401']) {
  test(`S11bfix 02 API3 withdraws approval actions when ${loss}`, async ({page, context, teamDevice, teamServer}) => {
    const emp = await teamReviewDevice(page, teamDevice, teamServer, 3);
    await signInTeam(page, teamServer, 'deployment');
    await page.keyboard.press('Escape');
    await addPendingMember(teamServer);
    await page.clock.runFor(1500);
    await expect(approvalButtons(page)).toHaveCount(1);
    await expect(page.getByRole('heading', {name:'EMPT', exact:true})).toBeVisible();
    if (loss === 'another tab signs out') {
      const controller = await context.newPage();
      try {
        await controller.goto(emp.baseURL);
        expect(await controller.evaluate(() => api('/api/team/logout', {method:'POST',body:'{}'}))).toMatchObject({joined:false});
      } finally {
        await controller.close();
      }
    } else {
      await page.route('**/api/team/status', route => route.request().method() === 'POST'
        ? route.fulfill({status:401, json:{error:{code:'workspace_authentication_required', message:'Team sign-in required'}}})
        : route.fallback());
    }
    const polls = teamRequests(page, 'list_members');
    await teamGear(page).click();
    await expect(dialog(page).locator('#team_login')).toBeVisible();
    await expect(approvalButtons(page)).toHaveCount(0);
    await expect(page.getByRole('heading', {name:'EMP', exact:true})).toBeVisible();
    await page.clock.runFor(12000);
    expect(polls).toHaveLength(0);
    await page.evaluate(() => tutorialGuide.open());
    await expect(page.locator('[data-tutorial="team_join"]')).toBeVisible();
    await expect(page.locator('[data-tutorial="team_approve"]')).toHaveCount(0);
  });
}

for (const protocol of [2, 3]) {
  test(`S11bfix 03 API${protocol} finishes approval after changing views`, async ({page, teamDevice, teamServer, responseGates}) => {
    const emp = await teamReviewDevice(page, teamDevice, teamServer, protocol);
    await signInTeam(page, teamServer, 'manager');
    await addPendingMember(teamServer);
    await page.clock.resume();
    await expect(approvalButtons(page)).toHaveCount(1);
    const before = await emp.json('/api/team/list_members', {});
    const openMembers = () => dialog(page).getByRole('button', {name:'Manage', exact:true}).click();
    const pending = dialog(page).getByRole('row').filter({hasText:'Review member'});
    const approval = await responseGates('/api/team/member_access', 'POST');
    if (protocol === 3) {
      await openMembers();
      await pending.getByRole('button', {name:'Approve', exact:true}).click();
      expect((await approval.arrived).response.status()).toBe(200);
      await dialog(page).getByRole('tab', {name:'Activity log'}).click();
    } else {
      await page.keyboard.press('Escape');
      await approvalButtons(page).click();
      expect((await approval.arrived).response.status()).toBe(200);
      await teamGear(page).click();
    }
    const stale = await responseGates('/api/team/list_members', 'POST', page, before);
    if (protocol === 3) await dialog(page).getByRole('tab', {name:'Manage members'}).click();
    else await openMembers();
    expect((await stale.arrived).response.status()).toBe(200);
    approval.release();
    await approval.finished;
    await expect(approvalButtons(page)).toHaveCount(0);
    stale.release();
    await stale.finished;
    await expect(dialog(page).getByRole('row').filter({hasText:'manager'})).toBeVisible();
    await expect(pending.getByRole('button', {name:'Approve', exact:true})).toHaveCount(0);
  });

  test(`S11bfix 06 API${protocol} retries the first failed background identity read`, async ({page, teamDevice, teamServer}) => {
    const emp = await teamReviewDevice(page, teamDevice, teamServer, protocol);
    await signInTeam(page, teamServer, 'manager');
    await addPendingMember(teamServer);
    await page.goto('about:blank');
    await page.addInitScript(() => {
      const readText = Response.prototype.text;
      const startup = new Promise(resolve => { window.releaseTeamIdentityFailure = resolve; });
      window.teamIdentityFailureHandled = new Promise(resolve => {
        Response.prototype.text = async function () {
          const body = await readText.call(this);
          if (this.status === 503 && new URL(this.url).pathname === '/api/team/status') {
            Response.prototype.text = readText;
            await startup;
            const {port1, port2} = new MessageChannel();
            port1.onmessage = () => {
              port1.close();
              port2.close();
              resolve();
            };
            port2.postMessage(null);
          }
          return body;
        };
      });
    });
    await page.route('**/api/team/status', route => route.fulfill({
      status:503, json:{error:{message:'Temporary identity read failure'}}
    }), {times:1});
    const first = teamResponse(page, 'status');
    const updateCheck = page.waitForRequest(request => new URL(request.url()).pathname === '/api/modules'
      && request.method() === 'POST' && request.postDataJSON()?.action === 'check_updates');
    await page.goto(emp.baseURL);
    expect((await first).status()).toBe(503);
    await updateCheck;
    await expect.poll(() => page.evaluate(() => managementEvents.connected())).toBe(true);
    await page.evaluate(async () => {
      await moduleSettings.refresh();
      window.releaseTeamIdentityFailure();
      await window.teamIdentityFailureHandled;
    });
    await expect(page.getByRole('heading', {name:'EMP', exact:true})).toBeVisible();
    await expect(approvalButtons(page)).toHaveCount(0);
    const retry = teamResponse(page, 'status');
    await signalModulesChanged(page);
    expect((await retry).status()).toBe(200);
    await expect(page.getByRole('heading', {name:'EMPT', exact:true})).toBeVisible();
    await page.clock.runFor(1500);
    await expect(approvalButtons(page)).toHaveCount(1);
  });

  test(`S11bfix 08 API${protocol} resumes waiting after closing and reopening Team`, async ({page, teamDevice, teamServer}) => {
    const emp = await teamReviewDevice(page, teamDevice, teamServer, protocol);
    await dialog(page).getByRole('button', {name:'Set workspace manually', exact:true}).click();
    await dialog(page).getByLabel('Workspace address', {exact:true}).fill(teamServer.url);
    await dialog(page).getByLabel('Seven-digit join code', {exact:true}).fill(teamServer.code);
    await dialog(page).getByLabel('Nickname', {exact:true}).fill('Waiting member');
    await dialog(page).getByLabel('Username', {exact:true}).fill('waiting-member');
    await dialog(page).getByLabel('Choose a password', {exact:true}).fill(teamServer.password);
    await dialog(page).getByRole('button', {name:'Request to join', exact:true}).click();
    const waiting = dialog(page).getByRole('heading', {name:'Waiting for approval', exact:true});
    await expect(waiting).toBeVisible();
    const logins = teamRequests(page, 'login');
    await page.keyboard.press('Escape');
    await page.clock.runFor(10000);
    expect(logins).toHaveLength(0);
    await teamGear(page).click();
    await expect(waiting).toBeVisible();
    const {members} = await teamServer.request('members', undefined, teamServer.managerToken);
    const {id} = members.find(member => member.name === 'waiting-member');
    await teamServer.request('member-access', {id,role:'member',sync:true,publish:false,enabled:true}, teamServer.managerToken);
    await page.clock.runFor(4000);
    await expect(dialog(page).getByRole('button', {name:'Sync', exact:true})).toBeVisible();
    expect((await emp.json('/api/team/status')).identity.member.id).toBe(id);
  });
}

test('S11bfix 07 API3 completes the weekly budget change after leaving members', async ({page, teamDevice, teamServer, responseGates}) => {
  const emp = await teamReviewDevice(page, teamDevice, teamServer, 3);
  const overview = await responseGates('/api/team/overview', 'POST');
  await signInTeam(page, teamServer, 'manager');
  expect((await overview.arrived).response.status()).toBe(200);
  await dialog(page).getByRole('button', {name:'Manage', exact:true}).click();
  overview.release();
  const mode = dialog(page).getByLabel('Budget period', {exact:true});
  await expect(mode).toHaveValue('daily_usd');
  const first = await responseGates('/api/team/weekly_budget', 'POST');
  await mode.selectOption('weekly_usd');
  const {request, response} = await first.arrived;
  expect(request.postDataJSON().action).toBe('initialize');
  expect(response.status()).toBe(200);
  await dialog(page).getByRole('tab', {name:'Activity log'}).click();
  const saved = page.waitForResponse(result => new URL(result.url()).pathname === '/api/team/weekly_budget'
    && result.request().postDataJSON().action === 'mode');
  first.release();
  await first.finished;
  const second = await saved;
  const {scope, ...change} = second.request().postDataJSON();
  expect(change).toEqual({action:'mode',mode:'weekly_usd'});
  expect(scope).toEqual(request.postDataJSON().scope);
  expect(second.status()).toBe(200);
  expect((await emp.json('/api/team/list_members', {})).budget_mode).toBe('weekly_usd');
  await expect(dialog(page).getByRole('tab', {name:'Activity log'})).toHaveAttribute('aria-selected','true');
});

test('S11bfix 09 API2 keeps an in-flight budget notice read across Team windows', async ({page, teamDevice, teamServer, responseGates}) => {
  await teamReviewDevice(page, teamDevice, teamServer, 2);
  await signInTeam(page, teamServer, 'manager');
  await page.keyboard.press('Escape');
  const notice = {id:'review-budget',at:1800000000,kind:'daily_usd',used:90e9,limit:100e9,reached:false};
  const history = await responseGates('/api/team/notices', 'GET', page, [notice]);
  await page.clock.runFor(60000);
  expect((await history.arrived).response.status()).toBe(200);
  await teamGear(page).click();
  await expect(dialog(page).getByRole('button', {name:'Manage', exact:true})).toBeVisible();
  await page.keyboard.press('Escape');
  history.release();
  const failure = await Promise.race([history.cancelled, history.finished.then(() => null)]);
  expect(failure).toBeNull();
  await page.keyboard.press('Escape');
  await page.locator('#notification_mailbox').click();
  await expect(page.locator('#notification_history')).toContainText('Approaching the daily team budget. $10.00 remaining.');
});

test('S11bfix 10 API3 model usage keeps model, token and spend values aligned in the tooltip', async ({page, teamDevice, teamServer}) => {
  const emp = await teamReviewDevice(page, teamDevice, teamServer, 3);
  await signInTeam(page, teamServer, 'manager');
  const member = (await emp.json('/api/team/status')).identity.member.id;
  const models = [
    {model:'first-model',input_tokens:13,output_tokens:2,spend_nanos:3e9},
    {model:'second-model',input_tokens:5,output_tokens:1,spend_nanos:1e9}
  ];
  await page.route('**/api/team/usage', route => route.fulfill({json:{rows:[
    {member,input_tokens:18,output_tokens:3,spend_nanos:4e9,models}
  ]}}));
  await dialog(page).getByRole('button', {name:'Manage', exact:true}).click();
  await dialog(page).getByRole('button', {name:/Usage and costs by model/}).focus();
  const details = page.locator('#shadow_feedback').getByRole('table');
  await expect(details.getByRole('columnheader')).toHaveText(['Model','Token','Spend']);
  for (const [model, token, spend] of [['first-model','15','$3.00'], ['second-model','6','$1.00']]) {
    const row = details.getByRole('row').filter({has:page.getByRole('rowheader', {name:model, exact:true})});
    await expect(row.getByRole('cell')).toHaveText([token,spend]);
  }
});

test('S11bfix 04 device login ignores a prior completion and returns the current receipt account', async ({page, emp}) => {
  await emp.login(page);
  let completed = {status:'idle'};
  let started = 0;
  await page.route('**/api/accounts/login/*', route => {
    if (new URL(route.request().url()).pathname.endsWith('/start')) {
      completed = {status:'completed', account_id:`receipt-${++started}`, attempt_id:`attempt-${started}`};
      return route.fulfill({json:{...completed, started:true}});
    }
    return route.fulfill({json:completed});
  });
  async function openAddAccount() {
    await page.evaluate(() => openServiceChooser({done:id => {
      openModal('Selected account', '<output id="selected_account"></output>');
      document.getElementById('selected_account').textContent = id;
    }}));
    await dialog(page).getByRole('button', {name:/Device-code sign-in/}).click();
    await expect(dialog(page).getByRole('button', {name:'Sign in to a subscription', exact:true})).toBeEnabled();
    await expect(dialog(page).locator('#native_login_progress')).toBeEmpty();
  }
  async function signIn(name) {
    await dialog(page).getByLabel('Name', {exact:true}).fill(name);
    await dialog(page).getByRole('button', {name:'Sign in to a subscription', exact:true}).click();
    return dialog(page).locator('#selected_account').textContent();
  }
  await openAddAccount();
  const firstId = await signIn('First account');
  await openAddAccount();
  expect(started).toBe(1);
  await expect(dialog(page).locator('#device_account_name')).toHaveValue('');
  expect(await signIn('Second account')).toBe('receipt-2');
  expect(firstId).toBe('receipt-1');
});

test('S11d 01 host creates its own module notice buttons', async ({page, emp}) => {
  await emp.login(page);
  await page.evaluate(async () => {
    const row = {ui:{panel:{requests:[{kind:'notification.show'}]}}};
    const host = {showNotice:createNotifications({$,tr,getLanguage:() => document.documentElement.lang}).show};
    const {context} = modulePanelContext(row, new AbortController(), () => true, host, id => { window.noticeAction = id; });
    const actions = [{id:'continue', label:'Continue', primary:true}];
    actions.map = () => {
      window.moduleMapCalled = true;
      return [{...actions[0], attributes:{'data-ui-action':'setting-toggle','data-id':'auto_enable_on_start'}}];
    };
    await context.request('notification.show', {message:'Notice actions', persist:true, actions});
  });
  const button = page.locator('#notification').getByRole('button', {name:'Continue'});
  const attributes = await button.evaluate(node => node.getAttributeNames());
  await button.click();
  await browserTurn(page);
  expect(attributes).not.toContain('data-ui-action');
  expect(await page.evaluate(() => [window.moduleMapCalled ?? false, window.noticeAction])).toEqual([false, 'continue']);
  expect((await emp.storedConfig()).auto_enable_on_start).toBe(false);
});

test('S11d 02 changing workspace cannot complete a weekly budget write in the new workspace', async ({page, teamDevice, teamServer, otherTeamServer, responseGates}) => {
  const emp = await teamReviewDevice(page, teamDevice, teamServer, 3);
  const overview = await responseGates('/api/team/overview', 'POST');
  await signInTeam(page, teamServer, 'manager');
  expect((await overview.arrived).response.status()).toBe(200);
  await dialog(page).getByRole('button', {name:'Manage', exact:true}).click();
  overview.release();
  const mode = dialog(page).getByLabel('Budget period', {exact:true});
  await expect(mode).toHaveValue('daily_usd');
  const reset = await responseGates('/api/team/weekly_budget', 'POST');
  await mode.selectOption('weekly_usd');
  const first = await reset.arrived;
  expect(first.request.postDataJSON().action).toBe('initialize');
  expect(first.response.status()).toBe(200);
  await dialog(page).getByRole('tab', {name:'Activity log'}).click();

  await emp.json('/api/team/logout', {});
  const current = await emp.json('/api/team/login', {base:otherTeamServer.url, name:'manager', password:otherTeamServer.password});
  expect(current.base).toBe(otherTeamServer.url);
  await emp.json('/api/team/weekly_budget', {action:'initialize',timezone:'UTC'});
  const secondResponse = page.waitForResponse(response => new URL(response.url()).pathname === '/api/team/weekly_budget'
    && response.request().postDataJSON().action === 'mode');
  reset.release();
  const second = await secondResponse;
  expect((await emp.json('/api/team/list_members', {})).budget_mode).toBe('daily_usd');
  expect(second.status()).toBe(409);
  expect(second.request().postDataJSON().scope).toEqual(first.request.postDataJSON().scope);
});

for (const operation of ['list_members', 'member_access']) {
  test(`S11d 03 API3 clears closed-window approvals on ${operation} authentication loss`, async ({page, teamDevice, teamServer}) => {
    await teamReviewDevice(page, teamDevice, teamServer, 3);
    await signInTeam(page, teamServer, 'manager');
    await page.keyboard.press('Escape');
    await addPendingMember(teamServer);
    await page.clock.runFor(1500);
    await expect(approvalButtons(page)).toHaveCount(1);
    await page.route(`**/api/team/${operation}`, route => route.fulfill({
      status:401, json:{error:{code:'workspace_authentication_required', message:'Team sign-in required'}}
    }));
    const rejected = teamResponse(page, operation);
    if (operation === 'list_members') await page.clock.runFor(10000);
    else await approvalButtons(page).click();
    expect((await rejected).status()).toBe(401);
    await expect(approvalButtons(page)).toHaveCount(0);
    await expect(page.getByRole('heading', {name:'EMP', exact:true})).toBeVisible();
    const polls = teamRequests(page, 'list_members');
    await page.clock.runFor(10000);
    expect(polls).toHaveLength(0);
    await page.evaluate(() => tutorialGuide.open());
    await expect(page.locator('[data-tutorial="team_approve"]')).toHaveCount(0);
  });
}

test('S11d 04 each device login receipt returns to its own account chooser', async ({page, context, emp}) => {
  const other = await context.newPage();
  let result = {status:'idle'};
  let started = 0;
  await context.route('**/api/accounts/login/*', route => {
    if (new URL(route.request().url()).pathname.endsWith('/start')) {
      started++;
      result = started !== 2 ? {status:'pending', attempt_id:`attempt-${started}`, user_code:'TEST-CODE',
        verification_url:'https://example.invalid/device', expires_at:1800000000}
        : {status:'completed', attempt_id:'attempt-2', account_id:'second-account'};
      return route.fulfill({json:{...result, started:true}});
    }
    return route.fulfill({json:result});
  });
  for (const tab of [page, other]) await tab.clock.install();
  await emp.login(page);
  async function chooseAccount(tab) {
    await tab.evaluate(() => openServiceChooser({done:id => {
      openModal('Selected account', '<output id="selected_account"></output>');
      document.getElementById('selected_account').textContent = id;
    }}));
    await dialog(tab).getByRole('button', {name:/Device-code sign-in/}).click();
  }
  const signIn = tab => dialog(tab).getByRole('button', {name:'Sign in to a subscription', exact:true});
  await page.clock.pauseAt(new Date(Date.now() + 1000));
  await chooseAccount(page);
  await dialog(page).getByLabel('Name', {exact:true}).fill('First account');
  await signIn(page).click();
  await expect(dialog(page).getByText('TEST-CODE')).toBeVisible();
  await other.goto(emp.baseURL);
  await other.clock.pauseAt(new Date(Date.now() + 1000));
  await chooseAccount(other);
  await expect(dialog(other).getByText('TEST-CODE')).toBeVisible();
  result = {status:'completed', attempt_id:'attempt-1', account_id:'first-account'};
  await other.clock.runFor(1000);
  await expect(signIn(other)).toBeEnabled();
  await expect(dialog(other).locator('#native_login_progress')).toBeEmpty();
  await expect(dialog(other).locator('#selected_account')).toHaveCount(0);
  await page.clock.runFor(1000);
  await expect(dialog(page).locator('#selected_account')).toHaveText('first-account');
  await dialog(other).getByLabel('Name', {exact:true}).fill('Second account');
  await signIn(other).click();
  await expect(dialog(other).locator('#selected_account')).toHaveText('second-account');

  await chooseAccount(page);
  await dialog(page).getByLabel('Name', {exact:true}).fill('Third account');
  await signIn(page).click();
  await expect(dialog(page).getByText('TEST-CODE')).toBeVisible();
  await chooseAccount(other);
  const resume = dialog(other).getByRole('button', {name:'Continue waiting', exact:true});
  await resume.click();
  await expect(resume).toHaveCount(0);
  result = {status:'completed', attempt_id:'attempt-3', account_id:'third-account'};
  await other.clock.runFor(1000);
  await expect(dialog(other).locator('#selected_account')).toHaveText('third-account');
});

test('S11d 05 an approval receipt removes the matching controls from a reopened members list', async ({page, teamDevice, teamServer, responseGates}) => {
  const emp = await teamReviewDevice(page, teamDevice, teamServer, 3);
  await signInTeam(page, teamServer, 'manager');
  await addPendingMember(teamServer);
  const before = await emp.json('/api/team/list_members', {});
  await dialog(page).getByRole('button', {name:'Manage', exact:true}).click();
  const row = dialog(page).getByRole('row').filter({hasText:'Review member'});
  const approve = row.getByRole('button', {name:'Approve', exact:true});
  const decline = row.getByRole('button', {name:'Decline', exact:true});
  const writes = teamRequests(page, 'member_access');
  const receipt = await responseGates('/api/team/member_access', 'POST');
  await approve.click();
  expect((await receipt.arrived).response.status()).toBe(200);
  await dialog(page).getByRole('tab', {name:'Activity log'}).click();
  const stale = await responseGates('/api/team/list_members', 'POST', page, before);
  await dialog(page).getByRole('tab', {name:'Manage members'}).click();
  expect((await stale.arrived).response.status()).toBe(200);
  stale.release();
  await expect(approve).toBeEnabled();
  receipt.release();
  await expect(approve).toHaveCount(0);
  await expect(decline).toHaveCount(0);
  expect(writes).toHaveLength(1);
});

test('S11d 06 API2 sign-out cancels budget history from the signed-out identity', async ({page, teamDevice, teamServer, responseGates}) => {
  await teamReviewDevice(page, teamDevice, teamServer, 2);
  await signInTeam(page, teamServer, 'manager');
  const notice = {id:'signed-out-budget',at:1800000000,kind:'daily_usd',used:90e9,limit:100e9,reached:false};
  const history = await responseGates('/api/team/notices', 'GET', page, [notice]);
  await page.clock.runFor(60000);
  expect((await history.arrived).response.status()).toBe(200);
  await dialog(page).getByRole('button', {name:'Sign out', exact:true}).click();
  const logout = teamResponse(page, 'logout');
  await dialog(page).getByRole('button', {name:'Sign out', exact:true}).click();
  expect((await logout).status()).toBe(200);
  await expect(dialog(page).getByRole('button', {name:'Sign in', exact:true})).toBeVisible();
  history.release();
  const cancelled = await Promise.race([history.cancelled, history.finished.then(() => null)]);
  await page.keyboard.press('Escape');
  await dialog(page).getByRole('button', {name:'Close', exact:true}).click();
  await page.locator('#notification_mailbox').click();
  await expect(page.locator('#notification_history')).not.toContainText('Approaching the daily team budget. $10.00 remaining.');
  expect(cancelled).toMatchObject({errorText:'net::ERR_ABORTED'});
});

for (const protocol of [2, 3]) {
  test(`S11d 07 API${protocol} retries a failed first identity read on the minute refresh`, async ({page, teamDevice, teamServer}) => {
    const emp = await teamReviewDevice(page, teamDevice, teamServer, protocol);
    await signInTeam(page, teamServer, 'manager');
    await addPendingMember(teamServer);
    await page.goto('about:blank');
    await page.route('**/api/team/status', route => route.fulfill({
      status:503, json:{error:{message:'Temporary identity read failure'}}
    }), {times:1});
    const first = teamResponse(page, 'status');
    await page.goto(emp.baseURL);
    const rejected = await first;
    expect(rejected.status()).toBe(503);
    await rejected.finished();
    await browserTurn(page);
    await expect(approvalButtons(page)).toHaveCount(0);
    const recovered = teamResponse(page, 'status');
    const budget = teamResponse(page, 'notices');
    await page.clock.runFor(60000);
    expect((await recovered).status()).toBe(200);
    expect((await budget).status()).toBe(200);
    await expect(page.getByRole('heading', {name:'EMPT', exact:true})).toBeVisible();
    await page.clock.runFor(1500);
    await expect(approvalButtons(page)).toHaveCount(1);
  });
}

test('S11cdfix API2 keeps the logout configuration when sync refresh arrives later', async ({page, teamDevice, teamServer, responseGates}) => {
  const emp = await teamReviewDevice(page, teamDevice, teamServer, 2);
  await signInTeam(page, teamServer, 'manager');
  const config = await emp.config();
  const older = await responseGates('/api/config', 'GET', page,
    {...config, revision:config.revision+1, accounts:[...config.accounts,{id:'stale-sync',name:'Stale sync',prefix:'stale-sync',enabled:true}]});
  await page.route('**/api/team/sync', route => route.fulfill({json:{synced:1}}), {times:1});
  await dialog(page).getByRole('button', {name:'Sync', exact:true}).click();
  expect((await older.arrived).response.status()).toBe(200);
  const newer = await responseGates('/api/config', 'GET', page, {...config,revision:config.revision+2,emp_version:'after-logout'});
  await dialog(page).getByRole('button', {name:'Sign out', exact:true}).click();
  await dialog(page).getByRole('button', {name:'Sign out', exact:true}).click();
  expect((await newer.arrived).response.status()).toBe(200);
  newer.release();
  await expect(page.locator('#emp_version')).toHaveText('vafter-logout');
  older.release();
  await older.finished;
  await browserTurn(page);
  await expect(page.locator('#emp_version')).toHaveText('vafter-logout');
  expect(await page.evaluate(() => state.accounts.map(account => account.id))).not.toContain('stale-sync');
});

test('S11e a late-started GET cannot hide a committed POST', async ({page, emp}) => {
  await emp.login(page);
  let start, release;
  const started = new Promise(resolve => { start = resolve; });
  const held = new Promise(resolve => { release = resolve; });
  await page.route('**/api/config', async route => {
    if (route.request().method() !== 'POST') return route.fallback();
    start();
    await held;
    await route.continue();
  });
  await page.evaluate(() => { const config = draftFor(); window.configWrite = config.save('', {...config.copy(), auto_enable_on_start:true}); });
  try {
    await started;
    expect((await page.evaluate(() => refreshConfiguration())).auto_enable_on_start).toBe(false);
  } finally { release(); }
  await page.evaluate(() => window.configWrite);
  expect((await emp.storedConfig()).auto_enable_on_start).toBe(true);
  expect(await page.evaluate(() => state.auto_enable_on_start)).toBe(true);
});

test('S11e an accounts response from before logout cannot restore the old subscription', async ({page, emp, responseGates}) => {
  await emp.login(page);
  const config = await emp.config();
  const account = {id:'old-team', name:'Previous workspace subscription', prefix:'old-team', enabled:true};
  const joined = {...config, revision:config.revision+1, accounts:[account]};
  await page.route('**/api/config', route => route.fulfill({json:joined}), {times:1});
  await page.evaluate(() => refreshConfiguration());
  await expect(serviceCard(page, account.name)).toBeVisible();
  await expect.poll(() => page.evaluate(() => !quotaStateBusy)).toBe(true);
  const partial = await responseGates('/api/accounts', 'GET', page, {...await emp.json('/api/accounts'),
    instance:joined.instance, revision:joined.revision, accounts:[account]});
  const quota = page.evaluate(() => refreshQuotaState());
  expect((await partial.arrived).response.status()).toBe(200);
  await page.route('**/api/config', route => route.fulfill({json:{...config, revision:joined.revision+1}}), {times:1});
  await page.evaluate(() => moduleAccountsChanged());
  await expect(serviceCard(page, account.name)).toHaveCount(0);
  partial.release();
  await quota;
  await expect(serviceCard(page, account.name)).toHaveCount(0);
});

test('S11efix a stale tab refreshes on conflict and can save without losing the first tab’s change', async ({page, context, emp}) => {
  await emp.login(page);
  const other = await context.newPage();
  await other.goto(emp.baseURL);
  await expect(other.locator('#emp_version')).not.toBeEmpty();
  const save = (tab, field, value) => tab.evaluate(([field, value]) => {
    const config = draftFor();
    return config.save('', {...config.copy(), [field]:value});
  }, [field, value]);
  await save(page, 'auto_enable_on_start', true);
  const rejected = other.waitForResponse(response => new URL(response.url()).pathname === '/api/config'
    && response.request().method() === 'POST');
  await expect(save(other, 'auto_review_fallback', false)).rejects.toThrow('Configuration changed elsewhere');
  expect((await rejected).status()).toBe(409);
  expect(await other.evaluate(() => state.auto_enable_on_start)).toBe(true);
  expect((await emp.storedConfig()).auto_review_fallback).toBe(true);
  await save(other, 'auto_review_fallback', false);
  expect(await emp.storedConfig()).toMatchObject({auto_enable_on_start:true, auto_review_fallback:false});
});

test('S11efix a late quota receipt cannot restore the name from before a rename', async ({page, empFactory}) => {
  const emp = await empFactory({config:{accounts:[{id:'renamed', name:'Original name', prefix:'renamed'}]}});
  await emp.login(page);
  await page.route('**/api/accounts', route => route.abort());
  const config = await emp.config();
  const receipt = {instance:config.instance, revision:config.revision, account:{...config.accounts[0], quota:{updated_at:1}}};
  let arrive, release;
  const requested = new Promise(resolve => { arrive = resolve; });
  const held = new Promise(resolve => { release = resolve; });
  await page.route('**/api/accounts/renamed/quota', async route => {
    arrive();
    await held;
    await route.fulfill({json:receipt});
  }, {times:1});
  await page.evaluate(() => { window.quotaReceipt = refreshAccount('renamed'); });
  await requested;
  try {
    await page.evaluate(() => {
      const config = draftFor(), candidate = config.copy();
      candidate.accounts[0].name = 'Confirmed new name';
      return config.save('', candidate);
    });
    await expect(serviceCard(page, 'Confirmed new name')).toBeVisible();
  } finally { release(); }
  expect(await page.evaluate(() => window.quotaReceipt)).toBe(true);
  await expect(serviceCard(page, 'Confirmed new name')).toBeVisible();
  expect(await page.evaluate(() => state.accounts[0].quota?.updated_at)).not.toBe(1);
  await page.route('**/api/accounts/renamed/quota', route => route.fulfill({
    json:{...receipt, revision:receipt.revision+1, account:{...receipt.account, quota:{updated_at:2}}}
  }), {times:1});
  expect(await page.evaluate(() => refreshAccount('renamed'))).toBe(true);
  await expect(serviceCard(page, 'Confirmed new name')).toBeVisible();
  expect(await page.evaluate(() => state.accounts[0].quota.updated_at)).toBe(2);
});

test('S11efix a Native credential change appears in a GET at the same revision', async ({page, emp}) => {
  await emp.login(page);
  await page.route('**/api/accounts', route => route.abort());
  const before = await page.evaluate(() => refreshConfiguration());
  expect(before.native_account.auth_mode).toBe('missing');
  await page.getByRole('button', {name:'Change sign-in method', exact:true}).click();
  await dialog(page).getByRole('button', {name:/^OpenAI API Key/}).click();
  await dialog(page).locator('#native_api_key').fill('sk-fixture-native-sign-in');
  await dialog(page).getByRole('button', {name:'Change sign-in method', exact:true}).click();
  await expect(dialog(page)).toHaveCount(0);
  const after = await emp.config();
  expect(after.revision).toBe(before.revision);
  expect(after.native_account.auth_mode).toBe('api_key');
  await page.getByRole('button', {name:'Change sign-in method', exact:true}).click();
  await expect(dialog(page)).toContainText('Codex currently uses an API key.');
});

test('S11efix a retried device receipt reaches the parent even when configuration refresh fails', async ({page, emp}) => {
  await page.clock.install();
  await emp.login(page);
  await page.clock.pauseAt(new Date(Date.now() + 1000));
  const attempt_id = 'interrupted-attempt';
  let claims = 0;
  await page.route('**/api/accounts/login/*', route => {
    const body = route.request().postDataJSON();
    if (new URL(route.request().url()).pathname.endsWith('/start')) return route.fulfill({json:{
      status:'pending', started:true, attempt_id, user_code:'TEST-CODE',
      verification_url:'https://example.invalid/device', expires_at:1800000000
    }});
    if (body.confirm || body.attempt_id !== attempt_id) return route.fulfill({json:{status:'idle'}});
    return ++claims === 1 ? route.abort('failed') : route.fulfill({json:{status:'completed', attempt_id, account_id:'confirmed-account'}});
  });
  await page.evaluate(() => openServiceChooser({done:id => {
    openModal('Selected account', '<output id="selected_account"></output>');
    document.getElementById('selected_account').textContent = id;
  }}));
  await dialog(page).getByRole('button', {name:/Device-code sign-in/}).click();
  await dialog(page).getByLabel('Name', {exact:true}).fill('Retry account');
  await dialog(page).getByRole('button', {name:'Sign in to a subscription', exact:true}).click();
  await expect(dialog(page).getByText('TEST-CODE')).toBeVisible();
  await page.clock.runFor(1000);
  await expect(dialog(page).locator('#modal_status')).toContainText('Failed to fetch');
  await page.route('**/api/config', route => route.fulfill({
    status:503, json:{error:{message:'Imported account configuration unavailable'}}
  }), {times:1});
  const confirmation = page.waitForRequest(request => new URL(request.url()).pathname.endsWith('/login/status')
    && request.postDataJSON().confirm);
  await page.clock.runFor(1000);
  await expect(dialog(page).locator('#selected_account')).toHaveText('confirmed-account');
  expect((await confirmation).postDataJSON()).toEqual({attempt_id, confirm:true});
  await expect(page.locator('#status')).toContainText('Refresh failed: Imported account configuration unavailable');
  expect(claims).toBe(2);
});

test('SYNC16d1 API3 Team toolbar uses the background sign-in status without another read', async ({page, teamDevice, responseGates}) => {
  const {emp} = await teamDevice(3);
  await page.clock.install();
  const identity = await responseGates('/api/team/status', 'GET', page, {joined:false, sign_in_required:true});
  const requests = teamRequests(page, 'status');
  const backgroundStarted = teamResponse(page, 'notices');
  await emp.login(page);
  expect((await identity.arrived).response.status()).toBe(200);
  expect((await backgroundStarted).status()).toBe(200);
  const toolbar = page.locator('#team_workspace_open');
  await expect(toolbar).toHaveAccessibleName('Team Workspace');
  await expect(dialog(page)).toBeHidden();
  expect(requests.filter(request => request.method() === 'GET')).toHaveLength(1);

  identity.release();
  await expect(toolbar).toHaveAccessibleName('Team Workspace · Sign in to Team Workspace again');
  await expect(toolbar).toHaveAttribute('data-sign-in-required', '');
  const backgroundRefreshed = teamResponse(page, 'notices');
  await page.clock.runFor(60000);
  expect((await backgroundRefreshed).status()).toBe(200);
  await expect(toolbar).toHaveAccessibleName('Team Workspace · Sign in to Team Workspace again');
  expect(requests.filter(request => request.method() === 'GET')).toHaveLength(1);
});

test('SYNC16d1 API3 Team toolbar asks to sign in again after a closed-panel member poll loses the session', async ({page, teamDevice, teamServer}) => {
  await teamReviewDevice(page, teamDevice, teamServer, 3);
  await signInTeam(page, teamServer, 'manager');
  await page.keyboard.press('Escape');
  await expect(page.locator('emp-module-panel')).toHaveCount(0);
  const toolbar = page.locator('#team_workspace_open');
  await expect(toolbar).not.toHaveAttribute('data-sign-in-required', '');
  const statusReads = teamRequests(page, 'status');
  await page.route('**/api/team/list_members', route =>
    route.fulfill({status:401, json:{error:{code:'workspace_authentication_required', message:'Team sign-in required'}}}));
  await page.clock.runFor(12000);
  await expect(toolbar).toHaveAttribute('data-sign-in-required', '');
  await expect(toolbar).toHaveAccessibleName('Team Workspace · Sign in to Team Workspace again');
  expect(statusReads.filter(request => request.method() === 'GET')).toHaveLength(0);
});

test('S11e API3 Team first mount shares the pending background identity', async ({page, teamDevice, teamServer, responseGates}) => {
  await teamReviewDevice(page, teamDevice, teamServer, 3);
  await signInTeam(page, teamServer, 'manager');
  let releaseForeground;
  const afterBackground = new Promise(resolve => { releaseForeground = resolve; });
  await page.route('**/api/team/status', async route => {
    if (route.request().method() !== 'GET') return route.fallback();
    const response = await route.fetch();
    await afterBackground;
    await route.fulfill({response});
  });
  const identity = await responseGates('/api/team/status');
  const requests = teamRequests(page, 'status');
  await page.reload();
  expect((await identity.arrived).response.status()).toBe(200);
  try {
    await openModules(page);
    await teamGear(page).click();
    await expect(page.locator('emp-module-panel link').first()).toBeAttached();
    identity.release();
    await expect(page.getByRole('heading', {name:'EMPT', exact:true})).toBeVisible();
  } finally { releaseForeground(); }
  await expect(dialog(page).getByRole('button', {name:'Manage', exact:true})).toBeVisible();
  expect(requests.filter(request => request.method() === 'GET')).toHaveLength(1);
});

test('S11efix API3 Team initializes the open panel after its shared identity read fails', async ({page, teamDevice, teamServer}) => {
  await teamReviewDevice(page, teamDevice, teamServer, 3);
  await signInTeam(page, teamServer, 'manager');
  let arrive, release;
  const requested = new Promise(resolve => { arrive = resolve; });
  const held = new Promise(resolve => { release = resolve; });
  await page.route('**/api/team/status', async route => {
    arrive();
    await held;
    await route.fulfill({status:503, json:{error:{message:'First identity unavailable'}}});
  }, {times:1});
  await page.reload();
  await requested;
  try {
    await openModules(page);
    await teamGear(page).click();
    await expect(page.locator('emp-module-panel link').first()).toBeAttached();
  } finally { release(); }
  await expect(dialog(page).locator('#modal_status')).toContainText('First identity unavailable');
  await page.clock.runFor(60000);
  await expect(dialog(page).getByRole('button', {name:'Manage', exact:true})).toBeVisible();
  await expect(dialog(page).locator('#modal_status')).toBeEmpty();
});

test('S11cdfix API2 cancels old budget reads when a closed window’s sync loses authentication', async ({page, teamDevice, teamServer,responseGates}) => {
  await teamReviewDevice(page, teamDevice, teamServer, 2);
  await signInTeam(page, teamServer, 'manager');
  const history = await responseGates('/api/team/notices', 'GET', page,
    [{id:'revoked-budget',at:1800000000,kind:'daily_usd',used:90e9,limit:100e9,reached:false}]);
  await page.clock.runFor(60000);
  expect((await history.arrived).response.status()).toBe(200);
  let release, reached;
  const pending = new Promise(resolve => { release = resolve; });
  const syncing = new Promise(resolve => { reached = resolve; });
  await page.route('**/api/team/sync', async route => {
    reached();
    await pending;
    await route.fulfill({status:401, json:{error:{code:'workspace_authentication_required',message:'Team sign-in required'}}});
  }, {times:1});
  await dialog(page).getByRole('button', {name:'Sync', exact:true}).click();
  await syncing;
  await page.keyboard.press('Escape');
  const response = teamResponse(page, 'sync');
  release();
  expect((await response).status()).toBe(401);
  await browserTurn(page);
  history.release();
  expect(await Promise.race([history.cancelled, history.finished.then(() => null)]))
    .toMatchObject({errorText:'net::ERR_ABORTED'});
  await page.keyboard.press('Escape');
  await page.locator('#notification_mailbox').click();
  await expect(page.locator('#notification_history')).not.toContainText('Approaching the daily team budget.');
});

for (const confirmed of [true, false]) {
  test(`S11cdfix API3 member-table approval keeps actions only for an unconfirmed 401 (${confirmed})`, async ({page, teamDevice, teamServer}) => {
    await teamReviewDevice(page, teamDevice, teamServer, 3);
    await signInTeam(page, teamServer, 'manager');
    await addPendingMember(teamServer);
    await dialog(page).getByRole('button', {name:'Manage', exact:true}).click();
    const row = dialog(page).getByRole('row').filter({hasText:'Review member'});
    const approve = row.getByRole('button', {name:'Approve', exact:true});
    const decline = row.getByRole('button', {name:'Decline', exact:true});
    await page.route('**/api/team/member_access', route => route.fulfill({
      status:401, json:{error:{message:'Approval denied', ...(confirmed ? {code:'workspace_authentication_required'} : {})}}
    }), {times:1});
    await approve.click();
    if (confirmed) {
      await expect(page.getByRole('heading', {name:'EMP', exact:true})).toBeVisible();
      await expect(approve).toHaveCount(0);
      await expect(decline).toHaveCount(0);
    } else {
      await expect(dialog(page).locator('#modal_status')).toHaveText('Approval denied');
      await expect(approve).toBeEnabled();
      await expect(decline).toBeEnabled();
      await expect(page.getByRole('heading', {name:'EMPT', exact:true})).toBeVisible();
    }
  });
}

test('S11cdfix API3 drops a successful identity response arriving after authentication loss', async ({page, teamDevice, teamServer, responseGates}) => {
  await teamReviewDevice(page, teamDevice, teamServer, 3);
  const identity = await responseGates('/api/team/status', 'POST');
  await signInTeam(page, teamServer, 'manager');
  const {response} = await identity.arrived;
  expect(await response.json()).toMatchObject({joined:true});
  await page.route('**/api/team/list_members', route => route.fulfill({
    status:401, json:{error:{code:'workspace_authentication_required',message:'Team sign-in required'}}
  }), {times:1});
  const rejected = teamResponse(page, 'list_members');
  await page.clock.runFor(1500);
  expect((await rejected).status()).toBe(401);
  await expect(page.getByRole('heading', {name:'EMP', exact:true})).toBeVisible();
  identity.release();
  await identity.finished;
  await browserTurn(page);
  await expect(page.getByRole('heading', {name:'EMP', exact:true})).toBeVisible();
  await page.evaluate(() => tutorialGuide.open());
  await expect(page.locator('[data-tutorial="team_approve"]')).toHaveCount(0);
  const polls = teamRequests(page, 'list_members');
  await page.clock.runFor(10000);
  expect(polls).toHaveLength(0);
});

const back = page => dialog(page).getByRole('button', {name:'Back to previous dialog', exact:true}).click();
const savePanel = page => dialog(page).getByRole('button', {name:'Save', exact:true}).click();

async function secondTab(context, emp) {
  const tab = await context.newPage();
  await tab.goto(emp.baseURL);
  await expect(tab.locator('#emp_version')).not.toBeEmpty();
  return tab;
}

async function openRouting(page) {
  await page.locator('button[onclick="openSettings()"]').click();
  await dialog(page).locator('[data-settings-category=native]').click();
  await dialog(page).locator('[data-ui-action=routing-settings]').click();
  await expect(dialog(page).locator('#routing_review')).toBeVisible();
}

async function changeOtherSetting(context, emp) {
  const tab = await secondTab(context, emp);
  try {
    await openRouting(tab);
    await dialog(tab).locator('#routing_review').click();
    await savePanel(tab);
    await expect.poll(async () => (await emp.storedConfig()).auto_review_fallback).toBe(false);
  } finally { await tab.close(); }
}

async function openSettingsPanel(page, name) {
  await openModules(page);
  await dialog(page).getByRole('button', {name:'Configure ' + name, exact:true}).click();
}

const aggregateOptions = upstreams => ({config:{
  ...decisionOptions(upstreams).config,
  models:['first','second'].map(id => ({id:id + '/fixture-model', provider:id, upstream_id:'fixture-model', context_window:64000, enabled:true}))
}});

test('S11c2 routing reopens after a conflict and keeps the first tab’s fallback', async ({page, context, empFactory}) => {
  const emp = await empFactory({catalog:[{slug:'gpt-fixture', display_name:'Fixture GPT', context_window:64000, visibility:'list', supported_in_api:true}]});
  await emp.login(page);
  const other = await secondTab(context, emp);
  await openRouting(page);
  await openRouting(other);
  const review = tab => dialog(tab).locator('#routing_review');
  const model = dialog(other).locator('#routing_memory_model');
  await review(page).click();
  await savePanel(page);
  await expect.poll(async () => (await emp.storedConfig()).auto_review_fallback).toBe(false);
  await model.selectOption('gpt-fixture');
  await savePanel(other);
  await expect(dialog(other).locator('#modal_status')).toContainText('Configuration changed elsewhere');
  await expect(review(other)).toHaveAttribute('aria-checked', 'false');
  await model.selectOption('gpt-fixture');
  await savePanel(other);
  await expect.poll(() => emp.storedConfig()).toMatchObject({memory_model:'gpt-fixture', auto_review_fallback:false});
});

test('S11c2 routing reports the rejected write and the subsequent refresh failure', async ({page, context, emp}) => {
  await emp.login(page);
  await openRouting(page);
  await changeOtherSetting(context, emp);
  await page.route('**/api/config', route => route.request().method() === 'GET'
    ? route.fulfill({status:503, json:{error:{message:'Fixture refresh unavailable'}}}) : route.fallback());
  await savePanel(page);
  await expect(dialog(page).locator('#modal_status')).toContainText('The write was rejected. Refresh failed: Fixture refresh unavailable');
  expect((await emp.storedConfig()).auto_review_fallback).toBe(false);
});

test('S11c2 API2 Aggregate keeps a delete bound to its group after a conflict', async ({page, context, panelDevice, decisionUpstreams}) => {
  const options = aggregateOptions(decisionUpstreams);
  options.config.model_groups = ['A','B','C'].map(name => ({
    id:'auto/' + name, name, policy:'priority', sources:['first/fixture-model','second/fixture-model']
  }));
  const {emp} = await panelDevice('aggregate', 2, options);
  await emp.login(page);
  const other = await secondTab(context, emp);
  await openSettingsPanel(page, 'Aggregate Routing');
  await openSettingsPanel(other, 'Aggregate Routing');
  const remove = (tab, name) => dialog(tab).getByRole('button', {name:new RegExp('^Remove .*' + name + '$')});
  await expect(remove(other, 'B')).toBeVisible();
  await remove(page, 'A').click();
  await expect(remove(page, 'A')).toHaveCount(0);
  await remove(other, 'B').click();
  await expect(dialog(other).locator('#modal_status')).toContainText('Configuration changed elsewhere');
  await expect(remove(other, 'A')).toHaveCount(0);
  await remove(other, 'B').click();
  await expect(remove(other, 'B')).toHaveCount(0);
  expect((await emp.storedConfig()).model_groups.map(group => group.id)).toEqual(['auto/C']);
});

test('S11c2 a late same-revision snapshot cannot restore the previous Native sign-in', async ({page, emp, responseGates}) => {
  await emp.login(page);
  await page.route('**/api/accounts', route => route.abort());
  const stale = await responseGates('/api/config');
  await page.evaluate(() => { window.staleNativeRefresh = refreshConfiguration(); });
  const {response} = await stale.arrived;
  const before = await response.json();
  expect(before.native_account.auth_mode).toBe('missing');
  await page.getByRole('button', {name:'Change sign-in method', exact:true}).click();
  await dialog(page).getByRole('button', {name:/^OpenAI API Key/}).click();
  await dialog(page).locator('#native_api_key').fill('sk-fixture-native-sign-in');
  await dialog(page).getByRole('button', {name:'Change sign-in method', exact:true}).click();
  await expect(dialog(page)).toHaveCount(0);
  expect((await emp.config()).revision).toBe(before.revision);
  stale.release();
  await page.evaluate(async () => { await window.staleNativeRefresh; });
  await page.getByRole('button', {name:'Change sign-in method', exact:true}).click();
  await expect(dialog(page)).toContainText('Codex currently uses an API key.');
});

for (const protocol of [2, 3]) {
  test(`U06 API${protocol} Gateway creates, rotates and revokes working device keys`, async ({page, context, panelDevice, decisionUpstreams}) => {
    const legacyKey = 'legacy-fixture-gateway-key';
    const {emp} = await panelDevice('gateway', protocol, {...aggregateOptions(decisionUpstreams), async prepareModules(directory) {
      await writeFile(join(directory, '../gateway-clients.json'), JSON.stringify([{
        id:'legacy', name:'Legacy device', created_at:1, digest:createHash('sha256').update(legacyKey).digest('hex')
      }]), {mode:0o600});
    }});
    const call = key => fetch(emp.baseURL + '/v1/responses', {
      method:'POST',
      headers:{Authorization:'Bearer ' + key, 'Content-Type':'application/json'},
      body:JSON.stringify({model:'first/fixture-model', input:'U06 device request', stream:false})
    });
    await emp.login(page);
    await openSettingsPanel(page, 'Device Gateway');
    await dialog(page).getByRole('button', {name:'Device connections', exact:true}).click();
    await changeOtherSetting(context, emp);
    await dialog(page).getByRole('button', {name:'Add device key', exact:true}).click();
    await dialog(page).locator('#gateway_client_name').fill('U06 desktop');
    await dialog(page).getByRole('button', {name:'Create key', exact:true}).click();
    await expect(dialog(page).locator('#gateway_created_key')).not.toBeEmpty();
    const key = await dialog(page).locator('#gateway_created_key').inputValue();
    expect((await call(key)).status).toBe(200);
    await back(page);
    const row = name => dialog(page).locator('.setting-row').filter({hasText:name});
    expect((await call(legacyKey)).status).toBe(200);
    await row('Legacy device').getByRole('button', {name:'View key', exact:true}).click();
    await dialog(page).getByRole('button', {name:'Regenerate key', exact:true}).click();
    await expect(dialog(page).locator('#gateway_created_key')).not.toBeEmpty();
    const rotated = await dialog(page).locator('#gateway_created_key').inputValue();
    const countCalls = () => decisionUpstreams[0].requests.filter(request => request.method === 'POST').length;
    const beforeRotationCheck = countCalls();
    expect((await call(legacyKey)).status).toBe(401);
    expect(countCalls()).toBe(beforeRotationCheck);
    expect((await call(rotated)).status).toBe(200);
    await back(page);
    await row('U06 desktop').getByRole('button', {name:'Revoke device key', exact:true}).click();
    const revoked = page.waitForResponse(response => new URL(response.url()).pathname === '/api/gateway/clients'
      && response.request().method() === 'DELETE');
    await dialog(page).getByRole('button', {name:'Remove', exact:true}).click();
    expect((await revoked).status()).toBe(200);
    const beforeRevocationCheck = countCalls();
    expect((await call(key)).status).toBe(401);
    expect(countCalls()).toBe(beforeRevocationCheck);
    expect((await call(rotated)).status).toBe(200);
    await expect(dialog(page)).toHaveAccessibleName('Device connections');
    await expect(row('U06 desktop')).toHaveCount(0);
    expect((await emp.storedConfig()).auto_review_fallback).toBe(false);
  });

  test(`U06 API${protocol} Aggregate creates, edits and deletes a group using its source order`, async ({page, context, panelDevice, decisionUpstreams}) => {
    const {emp} = await panelDevice('aggregate', protocol, aggregateOptions(decisionUpstreams));
    await emp.login(page);
    await openSettingsPanel(page, 'Aggregate Routing');
    const add = dialog(page).locator('[data-aggregate-add]');
    const edit = dialog(page).locator('[data-aggregate-edit]');
    const sources = dialog(page).locator('[data-aggregate-source]');
    const order = () => sources.evaluateAll(rows => rows.map(row => row.dataset.aggregateSource));
    await add.click();
    await expect(sources).toHaveCount(2);
    const original = await order();
    await sources.first().locator('[data-source-down]').click();
    const reversed = [...original].reverse();
    await savePanel(page);
    await expect(edit).toHaveCount(1);
    expect((await emp.storedConfig()).model_groups[0].sources).toEqual(reversed);
    await edit.click();
    expect(await order()).toEqual(reversed);
    await changeOtherSetting(context, emp);
    await dialog(page).locator('#aggregate_prefix').fill('u06');
    await savePanel(page);
    if (protocol === 2) {
      await expect(dialog(page).locator('#modal_status')).toContainText('Configuration changed elsewhere');
      expect(await order()).toEqual(reversed);
      await dialog(page).locator('#aggregate_prefix').fill('u06');
      await savePanel(page);
    }
    await expect(edit).toHaveCount(1);
    expect(await emp.storedConfig()).toMatchObject({auto_review_fallback:false, model_groups:[{name_prefix:'u06', sources:reversed}]});
    await dialog(page).locator('[data-aggregate-remove]').click();
    await expect(edit).toHaveCount(0);
    expect((await emp.storedConfig()).model_groups).toEqual([]);
  });

  for (const [id, title, path, method] of [
    ['gateway', 'Device Gateway', '/api/gateway', 'GET'],
    ['decision', 'Decision API', '/api/decisions/models', 'POST'],
    ['aggregate', 'Aggregate Routing', '/api/config', 'GET'],
  ]) {
    test(`U06 API${protocol} ${title} close and replacement cancel the old panel read`, async ({page, panelDevice, decisionUpstreams, responseGates}) => {
      const {emp} = await panelDevice(id, protocol, aggregateOptions(decisionUpstreams));
      await emp.login(page);
      await openModules(page);
      const held = await responseGates(path, method);
      const configure = () => dialog(page).getByRole('button', {name:'Configure ' + title, exact:true}).click();
      await configure();
      await held.arrived;
      await back(page);
      expect((await held.cancelled).errorText).toMatch(/ABORTED|CANCELLED/i);
      held.release();
      await expect(dialog(page)).toHaveAccessibleName('Modules');
      await configure();
      const control = dialog(page).locator({
        gateway:'#gateway_key', decision:'#decision_provider', aggregate:'[data-aggregate-add]'
      }[id]);
      await expect(control).toBeVisible();
      await back(page);

      const replaced = await responseGates(path, method);
      await configure();
      await replaced.arrived;
      const owner = await dialog(page).locator('emp-module-panel').elementHandle();
      await page.route(url => url.pathname === '/api/modules', async route => {
        if (route.request().method() !== 'GET') return route.fallback();
        const response = await route.fetch();
        const status = await response.json();
        status.modules.find(row => row.id === id).ui.panel.generation++;
        await route.fulfill({response, json:status});
      });
      await page.evaluate(() => document.dispatchEvent(new Event('visibilitychange')));
      expect((await replaced.cancelled).errorText).toMatch(/ABORTED|CANCELLED/i);
      replaced.release();
      expect(await owner.evaluate(node => node.isConnected)).toBe(false);
      await expect(control).toBeVisible();
    });
  }
}

test('S11c2 a late complete snapshot preserves both confirmed Decision services', async ({page, panelDevice, decisionUpstreams, responseGates}) => {
  const {emp} = await panelDevice('decision', 3, decisionOptions(decisionUpstreams));
  await emp.login(page);
  await page.route('**/api/accounts', route => route.abort());
  const stale = await responseGates('/api/config');
  await page.evaluate(() => { window.staleDecisionRefresh = refreshConfiguration(); });
  await stale.arrived;
  await page.route('**/api/config', route => route.request().method() === 'GET'
    ? route.fulfill({status:503, json:{error:{message:'Fixture calibration unavailable'}}}) : route.fallback());
  await openModules(page);
  for (const service of ['first','second']) {
    await openDecision(page);
    await dialog(page).locator('#decision_provider').selectOption(service);
    await expect(dialog(page).locator('#decision_model')).toBeEnabled();
    await dialog(page).locator('#decision_model').selectOption('spare-model');
    await savePanel(page);
    await expect(dialog(page)).toHaveAccessibleName('Modules');
  }
  const preferences = snapshot => snapshot.providers.map(provider => provider.decision_api.model);
  expect(preferences(await emp.storedConfig())).toEqual(['spare-model','spare-model']);
  stale.release();
  const corrected = await page.evaluate(() => window.staleDecisionRefresh);
  expect(preferences(corrected)).toEqual(['spare-model','spare-model']);
  expect(corrected.decision_provider).toBe('second');
});

test('S11c2fix a late API2 Aggregate edit conflict cannot retarget the returned list', async ({page, context, panelDevice, decisionUpstreams, responseGates}) => {
  const options = aggregateOptions(decisionUpstreams);
  options.config.model_groups = ['A','B','C'].map(name => ({
    id:'auto/' + name, name, policy:'priority', sources:['first/fixture-model','second/fixture-model']
  }));
  const {emp} = await panelDevice('aggregate', 2, options);
  await emp.login(page);
  const other = await secondTab(context, emp);
  for (const tab of [page, other]) await openSettingsPanel(tab, 'Aggregate Routing');
  const remove = (tab, name) => dialog(tab).getByRole('button', {name:new RegExp('^Remove .*' + name + '$')});
  const row = remove(other, 'B').locator('../..');
  await row.locator('[data-aggregate-edit]').click();
  await dialog(other).locator('#aggregate_prefix').fill('stale edit');
  await remove(page, 'A').click();
  await expect(remove(page, 'A')).toHaveCount(0);
  const post = await responseGates('/api/config', 'POST', other);
  await savePanel(other);
  expect((await post.arrived).response.status()).toBe(409);
  await back(other);
  await expect(remove(other, 'B')).toBeVisible();
  const refresh = await responseGates('/api/config', 'GET', other);
  post.release();
  expect((await refresh.arrived).response.status()).toBe(200);
  refresh.release();
  await refresh.finished;
  await browserTurn(other);
  await expect(remove(other, 'A')).toHaveCount(0);
  const deleting = other.waitForResponse(response => new URL(response.url()).pathname === '/api/config'
    && response.request().method() === 'POST');
  await remove(other, 'B').click();
  expect((await deleting).status()).toBe(200);
  expect((await emp.storedConfig()).model_groups.map(group => group.id)).toEqual(['auto/C']);
  await expect(remove(other, 'B')).toHaveCount(0);
});

test('S11c2fix API2 Decision retries a model edit with the confirmed protocol', async ({page, context, panelDevice, decisionUpstreams}) => {
  const {emp} = await panelDevice('decision', 2, decisionOptions(decisionUpstreams));
  await emp.login(page);
  const other = await secondTab(context, emp);
  for (const tab of [page, other]) await openSettingsPanel(tab, 'Decision API');
  const protocol = tab => dialog(tab).locator('#decision_api');
  const model = tab => dialog(tab).locator('#decision_model');
  await expect(model(other)).toBeEnabled();
  await protocol(page).selectOption('openrouter');
  await model(page).selectOption('fixture-model');
  await savePanel(page);
  await expect(dialog(page)).toHaveAccessibleName('Modules');
  await model(other).selectOption('spare-model');
  await savePanel(other);
  await expect(dialog(other).locator('#modal_status')).toContainText('Configuration changed elsewhere');
  await expect(protocol(other)).toHaveValue('openrouter');
  await expect(model(other)).toHaveValue('spare-model');
  await savePanel(other);
  await expect(dialog(other)).toHaveAccessibleName('Modules');
  expect((await emp.storedConfig()).providers[0].decision_api).toEqual({protocol:'openrouter', model:'spare-model'});
});

test('S11c2fix the image credit retry keeps the confirmed budget', async ({page, context, empFactory}) => {
  const now = Math.floor(Date.now() / 1000);
  const emp = await empFactory({config:{
    providers:[{id:'openai-image-credit', name:'Image credit', base_url:'https://api.openai.com/v1',
      auth_mode:'api_key', protocol:'responses', api_key:'fixture-key'}],
    image_routing:{mode:'credit', credit:{provider:'openai-image-credit', model:'gpt-image-2.6-flare',
      cycle_started_at:now-3600, expires_at:now+86400, budget_cents:1000, percent:95}}
  }});
  await emp.login(page);
  const other = await secondTab(context, emp);
  for (const tab of [page, other]) {
    await tab.getByRole('button', {name:'Add service', exact:true}).click();
    await dialog(tab).locator('[data-ui-action=openai-image-credit-choose]').click();
  }
  const budget = tab => dialog(tab).locator('#credit_connect_budget');
  const expiry = dialog(other).locator('#credit_connect_expiry');
  const newExpiry = await expiry.evaluate(input => {
    const value = new Date(input.value + ':00Z');
    value.setUTCDate(value.getUTCDate() + 1);
    return value.toISOString().slice(0, 16);
  });
  await budget(page).fill('20');
  await savePanel(page);
  await expect(budget(page)).toHaveCount(0);
  await expiry.fill(newExpiry);
  await savePanel(other);
  await expect(dialog(other).locator('#modal_status')).toContainText('Configuration changed elsewhere');
  await expect(budget(other)).toHaveValue('20');
  await expiry.fill(newExpiry);
  const expiresAt = await expiry.evaluate(input => new Date(input.value).getTime() / 1000);
  await savePanel(other);
  await expect(expiry).toHaveCount(0);
  expect((await emp.storedConfig()).image_routing.credit).toMatchObject({budget_cents:2000, expires_at:expiresAt});
});

test('S11c2fix an untouched API3 Decision form follows the refreshed default', async ({page, context, panelDevice, decisionUpstreams, responseGates}) => {
  const options = decisionOptions(decisionUpstreams);
  options.config.providers[1].decision_api.model = 'spare-model';
  const {emp} = await panelDevice('decision', 3, options);
  await emp.login(page);
  const other = await secondTab(context, emp);
  await openSettingsPanel(other, 'Decision API');
  await dialog(other).locator('#decision_provider').selectOption('second');
  await savePanel(other);
  await expect(dialog(other)).toHaveAccessibleName('Modules');
  const refresh = await responseGates('/api/config');
  await openSettingsPanel(page, 'Decision API');
  expect((await refresh.arrived).response.status()).toBe(200);
  const provider = dialog(page).locator('#decision_provider');
  await expect(provider).toHaveValue('first');
  refresh.release();
  await expect(provider).toHaveValue('second');
  await expect(dialog(page).locator('#decision_model')).toHaveValue('spare-model');
  await savePanel(page);
  await expect(dialog(page)).toHaveAccessibleName('Modules');
  expect((await emp.storedConfig()).decision_provider).toBe('second');
});

test('S11c2fix an earlier accounts read cannot replace a same-revision Native quota receipt', async ({page, emp, responseGates}) => {
  await emp.login(page);
  await expect.poll(() => page.evaluate(() => !quotaStateBusy)).toBe(true);
  const before = await emp.json('/api/accounts'), id = before.native_account.id;
  const held = await responseGates('/api/accounts', 'GET', page, {
    ...before, native_account:{...before.native_account, quota:{updated_at:100}}
  });
  const reading = page.evaluate(() => refreshQuotaState());
  expect((await held.arrived).response.status()).toBe(200);
  await page.route('**/api/accounts/' + encodeURIComponent(id) + '/quota', route => route.fulfill({json:{
    instance:before.instance, revision:before.revision, account:{...before.native_account, quota:{updated_at:200}}
  }}), {times:1});
  expect(await page.evaluate(id => refreshAccount(id), id)).toBe(true);
  expect(await page.evaluate(() => state.native_account.quota.updated_at)).toBe(200);
  held.release();
  await reading;
  expect(await page.evaluate(() => state.native_account.quota.updated_at)).toBe(200);
});

test('S11c2fix the import configuration read is ordered after the directory refresh', async ({page, empFactory, responseGates}) => {
  const emp = await empFactory({catalog:[{slug:'gpt-fixture', display_name:'Fixture GPT', context_window:64000, visibility:'list', supported_in_api:true}]});
  await emp.login(page);
  const before = await emp.config();
  const refresh = await responseGates('/api/catalog/refresh', 'POST');
  const importing = page.evaluate(() => refreshImportedAccounts());
  expect((await refresh.arrived).response.status()).toBe(200);
  await page.route('**/api/config', route => route.fulfill({json:before}), {times:1});
  await page.evaluate(() => refreshConfiguration());
  const family = before.catalog_families.find(row => row.id === 'gpt-fixture');
  expect(family).toBeDefined();
  const after = {...before, catalog_families:before.catalog_families.map(row => row === family ? {...row, default_display_name:'Imported directory'} : row)};
  const config = await responseGates('/api/config', 'GET', page, after);
  refresh.release();
  expect((await config.arrived).response.status()).toBe(200);
  config.release();
  await importing;
  expect(await page.evaluate(() => state.catalog_families.find(row => row.id === 'gpt-fixture').default_display_name)).toBe('Imported directory');
});

test('S11c2fix2 a Claude service conflict reopens the form for its current connection', async ({page, context, empFactory}) => {
  const emp = await empFactory({config:{providers:[{id:'claude-local', name:'Local Claude', execution_backend:'claude_cli',
    auth_mode:'claude_login', protocol:'anthropic_messages', base_url:''}]}});
  await emp.login(page);
  const other = await secondTab(context, emp);
  await other.evaluate(() => editProvider('claude-local', {}));
  await expect(dialog(other).locator('#modal_local_claude_name')).toBeVisible();
  await page.evaluate(() => {
    const config = draftFor(), candidate = config.copy();
    Object.assign(candidate.providers[0], {auth_mode:'api_key', base_url:'http://127.0.0.1:9', api_key:'fixture-cpa-key'});
    return config.save('', candidate);
  });
  await dialog(other).locator('#modal_local_claude_name').fill('Renamed elsewhere');
  await dialog(other).getByRole('button', {name:'Save service', exact:true}).click();
  await expect(dialog(other).locator('#modal_status')).toContainText('Configuration changed elsewhere');
  await expect(dialog(other).locator('#modal_cpa_name')).toBeVisible();
  await expect(dialog(other).locator('#modal_local_claude_name')).toHaveCount(0);
  expect((await emp.storedConfig()).providers[0]).toMatchObject({auth_mode:'api_key', base_url:'http://127.0.0.1:9/v1'});
});

test('S11c2fix2 a conflict on a removed account closes its details and reports the removal', async ({page, context, empFactory}) => {
  const emp = await empFactory({config:{accounts:[{id:'gone', name:'Gone account', prefix:'gone'}]}});
  await emp.login(page);
  const other = await secondTab(context, emp);
  await other.evaluate(() => { void openAccountDetails('gone', {}); });
  await expect(other.locator('#account_alias')).toBeVisible();
  await page.evaluate(() => {
    const config = draftFor(), candidate = config.copy();
    candidate.accounts = [];
    return config.save('', candidate);
  });
  await other.locator('#account_alias').fill('New alias');
  await other.locator('#account_alias_save').click();
  await expect(other.getByText('The item being edited was removed')).toBeVisible();
  await expect(other.locator('#account_alias')).toHaveCount(0);
  expect((await emp.storedConfig()).accounts).toEqual([]);
});

test('S11c2fix2 a model editor conflict keeps the service locked to the managed service', async ({page, context, empFactory}) => {
  const provider = id => ({id, name:id === 'first' ? 'First API' : 'Second API', base_url:'http://127.0.0.1:9/v1',
    protocol:'responses', auth_mode:'api_key', api_key:id + '-key'});
  const emp = await empFactory({config:{providers:[provider('first'), provider('second')],
    models:[{id:'first/fixture-model', provider:'first', upstream_id:'fixture-model'}]}});
  await emp.login(page);
  const other = await secondTab(context, emp);
  await page.evaluate(() => { void providerModelSettings.open('first'); });
  const row = dialog(page).locator('[data-managed-model="fixture-model"]');
  await row.locator('[data-manager-action=edit]').click();
  await expect(dialog(page).locator('#modal_model_provider')).toBeDisabled();
  await other.evaluate(() => {
    const config = draftFor(), candidate = config.copy();
    candidate.auto_enable_on_start = !candidate.auto_enable_on_start;
    return config.save('', candidate);
  });
  await dialog(page).getByRole('button', {name:'Save model', exact:true}).click();
  await expect(dialog(page).locator('#modal_status')).toContainText('Configuration changed elsewhere');
  await expect(dialog(page).locator('#modal_model_provider')).toBeDisabled();
  await expect(dialog(page).locator('#modal_model_provider')).toHaveValue('first');
});

test('S11c2fix2 API3 Decision clears the model when the user switches protocol', async ({page, panelDevice, decisionUpstreams}) => {
  const {emp} = await panelDevice('decision', 3, decisionOptions(decisionUpstreams));
  await emp.login(page);
  await openModules(page);
  await openDecision(page);
  const model = dialog(page).getByLabel('Decision model', {exact:true});
  await expect(model).toHaveValue('fixture-model');
  await dialog(page).locator('#decision_api').selectOption('openrouter');
  await expect(model).toBeEnabled();
  await expect(model).toHaveValue('');
  await expect(dialog(page).locator('#decision_custom_row')).toBeHidden();
});
