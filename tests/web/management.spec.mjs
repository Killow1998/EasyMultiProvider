import { readFile } from 'node:fs/promises';
import { join } from 'node:path';
import { test, expect } from './fixtures.mjs';
import { addAPIService, dialog, importSubscription, serviceCard, tabTo } from './ui.mjs';

test('U01 bootstrap、键盘添加服务、模型请求、上游 401 与移除', async ({ page, emp, upstream }) => {
  upstream.models = ['fixture-model'];
  await emp.login(page);
  const token = new URL(emp.bootstrapURL).searchParams.get('bootstrap');
  const replay = await page.request.post(emp.baseURL + '/api/session', { headers: { 'X-EMP-Bootstrap': token }, data: {} });
  expect(replay.status()).toBe(401);
  await page.reload();
  await expect(page.getByRole('heading', { name: 'Services', exact: true })).toBeVisible();
  await page.getByRole('button', { name: '切换为简体中文', exact: true }).click();
  await expect(page.getByRole('heading', { name: '服务', exact: true })).toBeVisible();
  await page.getByRole('button', { name: 'Switch to English', exact: true }).click();
  await expect(page.getByRole('heading', { name: 'Services', exact: true })).toBeVisible();

  await addAPIService(page, 'Fixture API', upstream.url + '/v1');
  let config = await emp.config();
  const provider = config.providers.find(provider => provider.name === 'Fixture API');
  expect(provider).toMatchObject({ protocol: 'responses', auth_mode: 'api_key', api_key_set: true });
  const card = serviceCard(page, 'Fixture API');
  await card.getByRole('button', { name: 'Manage models', exact: true }).click();
  await dialog(page).getByRole('button', { name: 'Update model list', exact: true }).click();
  await expect(dialog(page).getByText('fixture-model', { exact: true }).first()).toBeVisible();
  expect(upstream.requests.filter(request => request.method === 'GET' && request.path === '/v1/models'))
    .toEqual([expect.objectContaining({ authorization: 'Bearer fixture-upstream-key' })]);
  await dialog(page).getByRole('button', { name: 'Show model', exact: true }).click();
  await expect(dialog(page).getByRole('button', { name: 'Hide model', exact: true })).toBeVisible();
  await expect(page.getByRole('complementary')).toContainText('fixture-model');
  config = await emp.config();
  const model = config.models.find(model => model.provider === provider.id);
  expect(model).toMatchObject({ upstream_id: 'fixture-model', enabled: true });

  const upstreamGate = upstream.gate('POST', '/v1/responses');
  const responseReady = page.waitForResponse(response => new URL(response.url()).pathname === '/v1/responses');
  await dialog(page).getByRole('button', { name: 'Test model', exact: true }).click();
  expect(await upstreamGate.entered).toMatchObject({ method: 'POST', path: '/v1/responses',
    authorization: 'Bearer fixture-upstream-key', model: 'fixture-model' });
  upstreamGate.release();
  const response = await responseReady;
  expect(response.status()).toBe(200);
  expect(await response.json()).toMatchObject({ status: 'completed' });
  expect(upstream.requests.filter(request => request.method === 'POST')).toEqual([
    expect.objectContaining({ path: '/v1/responses', authorization: 'Bearer fixture-upstream-key', model: 'fixture-model' }),
  ]);

  upstream.rejectResponses = true;
  const rejected = page.waitForResponse(response => new URL(response.url()).pathname === '/v1/responses');
  await dialog(page).getByRole('button', { name: 'Test model', exact: true }).click();
  expect((await rejected).status()).toBe(401);
  await page.reload();
  await expect(card).toBeVisible();
  expect((await emp.config()).models.find(item => item.id === model.id).enabled).toBe(true);
  await card.getByRole('button', { name: 'Manage models', exact: true }).focus();
  await page.keyboard.press('Enter');
  await tabTo(page, dialog(page).getByRole('button', { name: 'Hide model', exact: true }));
  await page.keyboard.press('Enter');
  await expect(dialog(page).getByRole('button', { name: 'Show model', exact: true })).toBeVisible();
  expect((await emp.config()).models.find(item => item.id === model.id).enabled).toBe(false);
  await page.keyboard.press('Escape');
  await expect(dialog(page)).toBeHidden();
  await expect(page.getByRole('complementary')).not.toContainText('fixture-model');

  await card.getByRole('button', { name: /^Fixture API · API · Model:/ }).click();
  const confirmation = page.waitForEvent('dialog');
  const removing = dialog(page).getByRole('button', { name: 'Remove', exact: true }).click();
  const prompt = await confirmation;
  expect(prompt.message()).toContain('Fixture API');
  await prompt.accept();
  await removing;
  await expect(card).toBeHidden();
  await page.reload();
  await expect(card).toBeHidden();
  config = await emp.config();
  expect(config.providers.some(item => item.id === provider.id)).toBe(false);
  expect(config.models.some(item => item.provider === provider.id)).toBe(false);
  const stored = await emp.storedConfig();
  expect(stored.providers.some(item => item.id === provider.id)).toBe(false);
  expect(stored.models.some(item => item.provider === provider.id)).toBe(false);
});

test('U01 缺少订阅凭据时优先显示登录与恢复提示', async ({ page, empFactory }) => {
  const emp = await empFactory({config:{accounts:[
    {id:'personal', name:'Personal subscription', prefix:'personal'},
    {id:'shared', name:'Former Team subscription', prefix:'shared'},
  ]}});
  await page.route('**/api/accounts', async route => {
    const response = await route.fetch();
    const snapshot = await response.json();
    snapshot.accounts = snapshot.accounts.map(account => ({
      ...account, team_credentials_removed:account.id === 'shared',
    }));
    snapshot.refresh_errors = {personal:'quota_query_failed', shared:'quota_query_failed'};
    await route.fulfill({response, json:snapshot});
  });
  await emp.login(page);
  await page.evaluate(() => requestQuotaSync());

  const personal = serviceCard(page, 'Personal subscription');
  const shared = serviceCard(page, 'Former Team subscription');
  await expect(personal.getByRole('button', {name:/Sign-in needs attention: Not signed in/})).toBeVisible();
  await expect(shared.getByRole('button', {name:/Sign-in needs attention: This device no longer has credentials.*Sync from Team Workspace or import your own credentials/})).toBeVisible();
  for (const card of [personal, shared]) {
    await expect(card.getByRole('button', {name:'Refresh', exact:true})).toBeDisabled();
    await expect(card.getByRole('button', {name:/Quota refresh failed/})).toHaveCount(0);
  }
});

test('U01 待返回的别名保存不覆盖随后输入的草稿', async ({ page, empFactory, responseGates }) => {
  const emp = await empFactory({config:{accounts:[{id:'other', name:'Original alias', prefix:'other'}]}});
  await emp.login(page);
  await serviceCard(page, 'Original alias').getByRole('button', {name:'Original alias · View account details', exact:true}).click();
  const alias = dialog(page).locator('#account_alias');
  const save = dialog(page).locator('#account_alias_save');
  const first = await responseGates('/api/config', 'POST');
  await alias.fill('Saved alias');
  await save.click();
  try {
    expect((await first.arrived).response.status()).toBe(200);
    await alias.fill('New draft');
  } finally {
    first.release();
  }
  await expect(save).toBeEnabled();
  await expect(alias).toHaveValue('New draft');
  expect((await emp.storedConfig()).accounts[0].name).toBe('Saved alias');
  await save.click();
  await expect(serviceCard(page, 'New draft')).toBeVisible();
  expect((await emp.storedConfig()).accounts[0].name).toBe('New draft');
});

test.describe('U01 订阅导入与偏好', () => {
  test.use({ empOptions: {
    nativeAuth: { tokens: { account_id: 'native-owner', access_token: 'synthetic-native-token' } },
    catalog: [
      { slug: 'gpt-fixture', display_name: 'Fixture GPT', context_window: 272000,
        max_context_window: 872000, visibility: 'list', supported_in_api: true, base_instructions: 'fixture' },
      { slug: 'gpt-retained', display_name: 'Retained GPT', context_window: 272000,
        visibility: 'list', supported_in_api: true, _emp_catalog_retained: true },
    ],
    config: { native_model_context_windows: { 'gpt-retained': 180000 } },
  } });

  test('U01 auth.json 文件与粘贴合并到 Other；偏好取消、同步、保存并重读', async ({ page, emp, responseGates }) => {
    await emp.login(page);
    const authPath = join(emp.codexHome, 'auth.json');
    const nativeBefore = await readFile(authPath, 'utf8');
    const other = { tokens: { account_id: 'other-owner', access_token: 'synthetic-other-token' } };
    await importSubscription(page, 'File subscription', other, true);
    expect((await emp.config()).accounts).toHaveLength(1);
    await importSubscription(page, 'Pasted subscription', other);
    expect((await emp.config()).accounts).toHaveLength(1);
    expect(await readFile(authPath, 'utf8')).toBe(nativeBefore);

    const native = serviceCard(page, 'Native');
    await native.getByRole('button', { name: 'Manage models', exact: true }).click();
    const context = dialog(page).getByRole('spinbutton', { name: 'Maximum context window (tokens)', exact: true });
    await expect(context).toHaveCount(1);
    await context.fill('200000');
    await dialog(page).getByRole('button', { name: 'Sync visibility and context to other subscriptions', exact: true }).click();
    await page.keyboard.press('Escape');
    await expect(dialog(page)).toBeHidden();
    expect((await emp.config()).native_model_context_windows).toEqual({ 'gpt-retained': 180000 });
    expect((await emp.config()).accounts[0].model_context_windows || {}).not.toHaveProperty('gpt-fixture');

    await native.getByRole('button', { name: 'Manage models', exact: true }).click();
    await expect(context).toBeVisible();
    await context.fill('100000');
    await dialog(page).getByRole('button', { name: 'Sync visibility and context to other subscriptions', exact: true }).click();
    await dialog(page).getByRole('button', { name: 'Hide model', exact: true }).click();
    const refresh = dialog(page).getByRole('button', { name: 'Refresh model list', exact: true });
    const saving = await responseGates('/api/config', 'POST');
    await dialog(page).getByRole('button', { name: 'Save changes', exact: true }).click();
    const {response} = await saving.arrived;
    try {
      expect(response.status()).toBe(200);
      await expect(refresh).toBeDisabled();
    } finally {
      saving.release();
    }
    await expect(dialog(page)).toBeHidden();
    await expect(native.getByRole('button', { name: 'Manage models', exact: true })).toBeFocused();
    const config = await emp.config();
    expect(config.native_hidden_models).toContain('gpt-fixture');
    expect(config.native_model_context_windows).toEqual({ 'gpt-retained': 180000, 'gpt-fixture': 100000 });
    expect(config.accounts[0].hidden_models).toContain('gpt-fixture');
    expect(config.accounts[0].model_context_windows['gpt-fixture']).toBe(100000);
    expect((await emp.storedConfig()).native_model_context_windows).toEqual(config.native_model_context_windows);
    expect(await readFile(authPath, 'utf8')).toBe(nativeBefore);
    await page.reload();
    await native.getByRole('button', { name: 'Manage models', exact: true }).click();
    await expect(context).toHaveValue('100000');
    await expect(dialog(page).getByRole('button', { name: 'Show model', exact: true })).toBeVisible();
  });

  for (const status of [200, 503]) {
    test(`U01 订阅刷新返回 ${status} 时保留草稿并冻结保存`, async ({ page, emp }) => {
      await emp.login(page);
      const native = serviceCard(page, 'Native');
      const initial = page.waitForResponse(response => /\/api\/accounts\/[^/]+\/models$/.test(new URL(response.url()).pathname));
      await native.getByRole('button', { name: 'Manage models', exact: true }).click();
      const catalog = await (await initial).json();
      const editor = dialog(page);
      const context = editor.getByRole('spinbutton', { name: 'Maximum context window (tokens)', exact: true });
      const refresh = editor.getByRole('button', { name: 'Refresh model list', exact: true });
      const save = editor.getByRole('button', { name: 'Save changes', exact: true });
      await context.fill('120000');
      await editor.getByRole('button', { name: 'Hide model', exact: true }).click();

      const refreshPath = /\/api\/accounts\/[^/]+\/models\/refresh$/;
      let releaseRefresh;
      const refreshHeld = new Promise(resolve => { releaseRefresh = resolve; });
      await page.route(refreshPath, async route => {
        await refreshHeld;
        await route.fulfill({status, json:status === 200 ? {
          models: catalog.models.map(model => model.id === 'gpt-fixture'
            ? {...model, display_name: 'Refreshed GPT'} : model),
        } : {error:{message:'Fixture catalog unavailable'}}});
      }, {times:1});
      let refreshes = 0, saves = 0;
      page.on('request', request => {
        if (request.method() !== 'POST') return;
        const path = new URL(request.url()).pathname;
        if (refreshPath.test(path)) refreshes++;
        if (path === '/api/config') saves++;
      });
      try {
        const started = page.waitForRequest(request => refreshPath.test(new URL(request.url()).pathname));
        await refresh.click();
        await started;
        await expect(save).toBeDisabled();
        await expect(refresh).toBeDisabled();
        expect(await editor.locator('input[name="subscription_context"]').evaluate(input => {
          input.focus();
          return document.activeElement === input;
        })).toBe(false);
        await save.evaluate(button => button.click());
        expect((await emp.config()).native_model_context_windows).toEqual({'gpt-retained':180000});
        expect(saves).toBe(0);
      } finally {
        releaseRefresh();
      }
      await expect(save).toBeEnabled();
      await expect(context).toHaveValue('120000');
      await expect(editor.getByRole('button', { name: 'Show model', exact: true })).toBeVisible();
      if (status === 200) {
        await expect(editor.getByText('Refreshed GPT', {exact:true})).toBeVisible();
      } else {
        await expect(editor.getByText('Fixture catalog unavailable', {exact:true})).toBeVisible();
      }

      await save.click();
      await expect(editor).toBeHidden();
      expect(saves).toBe(1);
      expect(refreshes).toBe(1);
      const stored = await emp.storedConfig();
      expect(stored.native_model_context_windows).toEqual({'gpt-retained':180000,'gpt-fixture':120000});
      expect(stored.native_hidden_models).toContain('gpt-fixture');
    });
  }
});

test('Adding a service preserves a concurrent preference change but cannot replace another tab’s service', async ({ page, context, emp, upstream }) => {
  await emp.login(page);
  const other = await context.newPage();
  await other.goto(emp.baseURL);
  for (const tab of [page, other]) {
    await tab.getByRole('button', { name: 'Add service', exact: true }).click();
    await dialog(tab).getByRole('button', { name: /^OpenAI CPA/ }).click();
    await dialog(tab).locator('#modal_cpa_base').fill(upstream.url + '/v1');
    await dialog(tab).locator('#modal_cpa_key').fill(tab === page ? 'first-key' : 'other-key');
  }
  const showContext = !(await emp.config()).catalog_show_context;
  await emp.json('/api/catalog/context-preference', { catalog_show_context: showContext });
  await dialog(page).getByRole('button', { name: 'Save service', exact: true }).click();
  await expect(dialog(page)).toBeHidden();
  const saved = await emp.config();
  expect(saved.catalog_show_context).toBe(showContext);
  expect(saved.providers).toMatchObject([{ id: 'openai-cpa', api_key_set: true }]);

  await dialog(other).locator('#modal_cpa_name').fill('Different name, same ID');
  await dialog(other).getByRole('button', { name: 'Save service', exact: true }).click();
  await expect(dialog(other).locator('#modal_status')).not.toBeEmpty();
  expect((await emp.config()).providers).toEqual(saved.providers);
  await emp.json('/api/providers/discover', { provider: 'openai-cpa', cache_refresh: true });
  expect(upstream.requests.findLast(request => new URL(request.path, upstream.url).pathname === '/v1/models')?.authorization).toBe('Bearer first-key');
});

test('SYNC16c OpenAI CPA routes model calls without a quota endpoint', async ({ page, emp, upstream }) => {
  upstream.models = ['fixture-model'];
  await emp.login(page);
  await page.getByRole('button', { name: 'Add service', exact: true }).click();
  await dialog(page).getByRole('button', { name: /^OpenAI CPA/ }).click();
  await dialog(page).locator('#modal_cpa_base').fill(upstream.url + '/v1');
  await dialog(page).locator('#modal_cpa_key').fill('fixture-upstream-key');
  await dialog(page).getByRole('button', { name: 'Save service', exact: true }).click();
  await expect(dialog(page)).toBeHidden();

  const provider = (await emp.config()).providers.find(provider => provider.name === 'OpenAI CPA');
  expect(provider).toMatchObject({ cpa:'codex', protocol:'responses', auth_mode:'api_key', execution_backend:'http' });
  const quota = await emp.json('/api/providers/' + provider.id + '/quota', {force:true});
  expect(quota.observation.error_code).toBe('cpa_quota_unsupported');
  const card = serviceCard(page, 'OpenAI CPA');
  await expect(card.getByRole('button', { name:'Trend', exact:true })).toHaveCount(0);
  await card.getByRole('button', { name:'Manage models', exact:true }).click();
  const editor = dialog(page);
  const refresh = editor.getByRole('button', { name:'Update model list', exact:true });
  await refresh.click();
  await expect(refresh).toBeEnabled();
  await editor.getByRole('button', { name:'Show model', exact:true }).click();
  await expect(editor.getByRole('button', { name:'Hide model', exact:true })).toBeVisible();
  const pending = page.waitForResponse(response => new URL(response.url()).pathname === '/v1/responses');
  await editor.getByRole('button', { name:'Test model', exact:true }).click();
  const response = await pending;
  expect(response.status()).toBe(200);
  expect(await response.json()).toMatchObject({status:'completed'});
  expect(upstream.requests).toContainEqual(expect.objectContaining({
    method:'POST',path:'/v1/responses',authorization:'Bearer fixture-upstream-key',model:'fixture-model',
  }));
});

test('SYNC16c CPA quota and history stay separate when the same connection changes family', async ({ page, emp, upstream }) => {
  const legacyProvider = {
    id:'same-cpa', name:'Fixture CPA', base_url:upstream.url+'/v1',
    execution_backend:'claude_cli', protocol:'anthropic_messages', auth_mode:'api_key', api_key:'fixture-upstream-key',
  };
  const codexProvider = {...legacyProvider, execution_backend:'http', protocol:'responses', cpa:'codex'};
  await emp.login(page);
  const saveProvider = async provider => {
    const config = await emp.config();
    await emp.json('/api/config', {...config,providers:[provider]});
  };
  const quotaPath = '/api/providers/same-cpa/quota';
  const historyPath = '/api/providers/same-cpa/quota-history?end=' + (Math.floor(Date.now()/1000) + 60);
  const resets = new Date(Date.now() + 3600_000).toISOString();
  const quotaReply = (family, account, remaining) => ({
    provider:family,scope:'shared_pool',accounts:[{id:account,enabled:true,stale:false,status:'ok',
      windows:{five_hour:{remaining_percent:remaining,resets_at:resets}}}],
  });

  upstream.poolQuota = quotaReply('claude','claude-fixture',70);
  await saveProvider(legacyProvider);
  const claude = await emp.json(quotaPath, {force:true});
  expect(claude.observation.quota.rate_limits_by_limit_id.claude.primary).toMatchObject({
    used_percent:30, resets_at:Math.floor(Date.parse(resets)/1000),
  });

  await saveProvider(codexProvider);
  expect((await emp.json(historyPath)).series).toEqual([]);
  const delayed = upstream.gate('GET', '/v1/quota');
  const earlier = emp.json(quotaPath, {force:true});
  await delayed.entered;
  upstream.poolQuota = quotaReply('codex','codex-fixture',40);
  const codex = await emp.json(quotaPath, {force:true});
  upstream.poolQuota = quotaReply('codex','codex-fixture',70);
  delayed.release();
  expect((await earlier).observation).toEqual(codex.observation);
  expect((await emp.json(quotaPath, {force:false})).observation).toEqual(codex.observation);
  upstream.poolQuota = quotaReply('codex','codex-fixture',40);
  expect(codex.identity).not.toBe(claude.identity);
  expect(codex.observation.quota.rate_limits_by_limit_id.codex.primary).toMatchObject({
    used_percent:60, resets_at:Math.floor(Date.parse(resets)/1000),
  });
  const codexHistory = await emp.json(historyPath);
  expect(codexHistory).toMatchObject({pool_limit_id:'codex', account_ids:['codex-fixture']});
  expect(codexHistory.series.map(series => series.limit_id).sort()).toEqual(['account:codex-fixture','codex']);
  for (const series of codexHistory.series) {
    expect(series.points.at(-1)).toMatchObject({remaining_percent:40});
  }

  await page.reload();
  await serviceCard(page, 'Fixture CPA').getByRole('button', {name:'Trend',exact:true}).click();
  const pool = dialog(page).getByRole('combobox', {name:'Account',exact:true});
  await expect(pool).toHaveValue('codex');
  await pool.selectOption('account:codex-fixture');
  await expect(dialog(page).locator('#quota_history_legend')).toContainText('40%');

  await saveProvider(legacyProvider);
  const claudeHistory = await emp.json(historyPath);
  expect(claudeHistory).toMatchObject({pool_limit_id:'claude', account_ids:['claude-fixture']});
  expect(claudeHistory.series.map(series => series.limit_id).sort()).toEqual(['account:claude-fixture','claude']);
  for (const series of claudeHistory.series) {
    expect(series.points.at(-1)).toMatchObject({remaining_percent:70});
  }
});

test('CPA quota renders even when the former presentation script is unavailable', async ({ page, emp, upstream }) => {
  const id = 'codex-quota';
  const name = 'OpenAI quota fixture';
  upstream.poolQuota = {provider:'codex', scope:'shared_pool', accounts:[{
    id:'fixture', enabled:true, stale:false, status:'ok',
    windows:{five_hour:{remaining_percent:64, resets_at:new Date(Date.now() + 3_600_000).toISOString()}},
  }]};
  await emp.login(page);
  const config = await emp.config();
  await emp.json('/api/config', {...config, providers:[{
    id, name, base_url:upstream.url+'/v1', cpa:'codex', protocol:'responses',
    auth_mode:'api_key', api_key:'synthetic-fixture',
  }]});
  const result = await emp.json('/api/providers/'+id+'/quota', {force:true});
  expect(result.observation.quota.rate_limits_by_limit_id.codex.primary.used_percent).toBe(36);

  await page.route(url => url.pathname === '/assets/presentation.js', route => route.abort('failed'));
  await page.goto(emp.baseURL);
  await expect(serviceCard(page,name).locator('.service-quota')).toContainText('64%');
});

test('CPA quota preserves historical readings and independent authorization and rate-limit states', async ({ page, emp, upstream }, testInfo) => {
  const id = 'claude-quota';
  const path = '/api/providers/' + id + '/quota';
  const asOf = new Date(Date.now() - 86_400_000).toISOString();
  const retryAt = new Date(Date.now() + 300_000).toISOString();
  const resetsAt = new Date(Date.now() + 3_600_000).toISOString();
  const account = (id, remaining, stale, extra = {}) => ({
    id, enabled:true, stale, status:'ok', ...extra,
    windows:{five_hour:{remaining_percent:remaining,resets_at:resetsAt}},
  });
  const healthy = account('working',50,false);
  const legacy = account('older-endpoint',70,true);
  const reply = (...accounts) => ({provider:'claude',scope:'shared_pool',accounts});
  const update = async value => {
    upstream.poolQuota = value;
    const before = upstream.requests.filter(request => request.path === '/v1/quota').length;
    const result = await emp.json(path, {force:true});
    expect(upstream.requests.filter(request => request.path === '/v1/quota')).toHaveLength(before + 1);
    expect(result.observation.error_code).toBeNull();
    return result.observation.quota;
  };
  const restricted = account('reauthorize-and-limited',10,true,{
    quota_auth_status:'reauthorize', reason:'upstream_http_429', retry_at:retryAt, as_of:asOf,
  });
  upstream.poolQuota = reply(healthy,legacy,restricted);
  await emp.login(page);
  await page.goto('about:blank');
  const config = await emp.config();
  await emp.json('/api/config', {...config,providers:[{
    id,name:'Claude quota fixture',base_url:upstream.url+'/v1',
    execution_backend:'claude_cli',protocol:'anthropic_messages',auth_mode:'api_key',api_key:'synthetic-fixture',
  }]});
  const quota = await update(reply(healthy,legacy,restricted));
  expect(quota.accounts).toEqual([healthy,legacy,restricted]);
  expect(quota.rate_limits_by_limit_id.claude.primary.used_percent).toBe(50);

  await page.goto(emp.baseURL);
  await serviceCard(page,'Claude quota fixture').locator('.service-quota[data-shadow-help]').focus();
  await expect(page.locator('#shadow_feedback')).toBeVisible();
  await testInfo.attach('cpa-quota-auth-and-limit', {body:await page.screenshot(),contentType:'image/png'});

  const afterAuth = account(restricted.id,10,true,{
    quota_auth_status:'ok',reason:'quota_backoff',retry_at:retryAt,as_of:asOf,
  });
  const backingOff = await update(reply(healthy,legacy,afterAuth));
  expect(backingOff.accounts[2]).toEqual(afterAuth);
  expect(backingOff.rate_limits_by_limit_id.claude.primary.used_percent).toBe(50);

  const fresh = account(restricted.id,90,false,{as_of:new Date().toISOString()});
  const restored = await update(reply(healthy,legacy,fresh));
  expect(restored.accounts[2]).toEqual(fresh);
  expect(restored.rate_limits_by_limit_id.claude.primary.used_percent).toBe(30);
});

test('SYNC16c model editor keeps the official source and preserves a manual override on refresh', async ({ page, emp, upstream, responseGates }) => {
  upstream.models = ['gpt-5.6-sol'];
  await emp.login(page);
  await addAPIService(page, 'Model evidence', upstream.url + '/v1');
  await serviceCard(page, 'Model evidence').getByRole('button', {name:'Manage models',exact:true}).click();
  const editor = dialog(page);
  const refresh = editor.getByRole('button', {name:'Update model list', exact:true});
  await refresh.click();
  await expect(refresh).toBeEnabled();
  await editor.getByRole('button', {name:'Show model', exact:true}).click();
  await expect(editor.getByRole('button', {name:'Hide model', exact:true})).toBeVisible();
  await editor.getByRole('button', {name:'Edit model', exact:true}).click();
  const context = editor.locator('#modal_model_context');
  await expect(context).toHaveValue('1050000');
  const metadata = await responseGates('/api/models/metadata', 'POST');
  await editor.getByRole('button', {name:'Check model capabilities',exact:true}).click();
  const {response} = await metadata.arrived;
  expect(await response.json()).toMatchObject({
    context_window:1050000,capability_sources:{context_window:{source:'official'}},
  });
  await expect(editor.locator('#modal_model_context_evidence').getByRole('link', {name:'Official model reference',exact:true})).toHaveAttribute(
    'href', 'https://developers.openai.com/api/docs/models/gpt-5.6-sol',
  );
  await context.fill('110000');
  metadata.release();
  await expect(page.locator('#notification')).toContainText('Model metadata checked. Manual settings were kept.');
  await expect(context).toHaveValue('110000');
  const saved = page.waitForResponse(response => new URL(response.url()).pathname === '/api/config'
    && response.request().method() === 'POST');
  await editor.getByRole('button', {name:'Save model',exact:true}).click();
  expect((await saved).status()).toBe(200);
  await refresh.click();
  await expect(refresh).toBeEnabled();
  await editor.getByRole('button', {name:'Edit model',exact:true}).click();
  await expect(context).toHaveValue('110000');
  const configured = (await emp.config()).models.find(model => model.upstream_id === 'gpt-5.6-sol');
  expect(configured).toMatchObject({context_window:110000,capability_sources:{context_window:{source:'manual'}}});
});
