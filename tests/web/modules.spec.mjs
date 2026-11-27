import { access } from 'node:fs/promises';
import { test, expect, expectModule } from './modules-fixture.mjs';
import { dialog, serviceCard } from './ui.mjs';

const moduleActions = (page, name) => dialog(page)
  .getByRole('button', { name: `Configure ${name}`, exact: true }).locator('..');

async function openModules(page) {
  await page.getByRole('button', { name: /^(Modules|模组)$/ }).click();
  await expect(dialog(page).getByRole('heading', { name: 'Modules', exact: true })).toBeVisible();
}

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

test('U06 Decision 面板保存所选服务和模型后真实请求切换上游', async ({ page, moduleEmpFactory, moduleRelease, decisionUpstreams }) => {
  const emp = await moduleEmpFactory(decisionOptions(decisionUpstreams));
  const module = moduleRelease.modules.get('decision');
  await emp.login(page);
  await openModules(page);
  await changeModule(page, 'decision', 'Decision API', 'install');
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
  await dialog(page).getByRole('button', { name: 'Save', exact: true }).click();
  await expect(dialog(page).getByRole('heading', { name: 'Modules', exact: true })).toBeVisible();
  for (const config of [await emp.config(), await emp.storedConfig()]) {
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

const approvalButtons = page => page.locator('[data-island-member-approve]');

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
      gate.release();
      const failure = await Promise.race([gate.cancelled, gate.finished.then(() => null)]);
      expect(failure?.errorText).toMatch(/ABORTED|CANCELLED/i);
    }

    await page.clock.runFor(1500);
    await expect(approvalButtons(page)).toHaveCount(1);
    await page.evaluate(() => {
      window.repeatedApproval = 0;
      const observer = new MutationObserver(changes => {
        for (const change of changes) for (const node of change.addedNodes) {
          if (node instanceof Element && node.querySelector('[data-island-member-approve]')) window.repeatedApproval++;
        }
      });
      observer.observe(document.getElementById('notification_stack'), {childList:true});
    });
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
    const script = await responseGates('/assets/module-team.js');
    const swap = async route => {
      if (route.request().method() !== 'GET') return route.fallback();
      const response = await route.fetch();
      const status = await response.json();
      status.modules.find(row => row.id === 'team').ui.panel.generation++;
      await route.fulfill({response, json:status});
    };
    await page.route('**/api/modules', swap);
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
