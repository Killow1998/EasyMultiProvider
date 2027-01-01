import { test, expect } from './fixtures.mjs';
import { addAPIService, dialog, importSubscription } from './ui.mjs';

async function sendUsage(emp, upstream, model, session, path, omitUsage = false) {
  upstream.omitUsage = omitUsage;
  const response = await emp.request('/v1/responses', {
    model, input: 'Record browser billing usage', metadata: { session_id: session },
  });
  expect(response.status).toBe(200);
  const result = await response.json();
  expect(result.status).toBe('completed');
  if (omitUsage) expect(result).not.toHaveProperty('usage');
  else expect(result.usage).toMatchObject({ input_tokens: 10, output_tokens: 2 });
  expect(upstream.requests.at(-1)).toMatchObject({ method: 'POST', path, model: 'billing-model' });
  upstream.omitUsage = false;
}

function serviceRow(page, name) {
  return dialog(page).getByRole('row').filter({
    has: page.getByRole('cell', { name, exact: true }),
  });
}

function sessionBill(page, id) {
  return dialog(page).locator('details').filter({
    has: page.getByText(`Session ${id}`, { exact: true }),
  });
}

test('U04 真实请求的账号、服务和会话账单；未知费用、时间范围与刷新', async ({ page, empFactory, upstream }) => {
  const emp = await empFactory({
    catalog: [{ slug: 'billing-model', display_name: 'Billing model', context_window: 64000,
      visibility: 'list', supported_in_api: true }],
    config: {
      codex_base_url: upstream.url + '/v1',
      providers: ['first', 'second'].map(id => ({ id, name: `${id === 'first' ? 'First' : 'Second'} API`,
        base_url: `${upstream.url}/${id}/v1`, protocol: 'responses', auth_mode: 'api_key', api_key: `fixture-${id}-key` })),
      models: ['first', 'second'].map(id => ({ id: `${id}/billing-model`, provider: id,
        upstream_id: 'billing-model', context_window: 64000, enabled: true })),
    },
  });
  await emp.login(page);
  await importSubscription(page, 'Billing Account', {
    tokens: { account_id: 'billing-owner', access_token: 'synthetic-billing-token' },
  });
  const account = (await emp.config()).accounts.find(account => account.name === 'Billing Account');
  expect(account).toBeTruthy();
  await sendUsage(emp, upstream, `${account.id}/billing-model`, 'bill-account', '/v1/responses');
  await sendUsage(emp, upstream, 'first/billing-model', 'bill-first', '/first/v1/responses');
  await sendUsage(emp, upstream, 'first/billing-model', 'bill-first', '/first/v1/responses');
  await sendUsage(emp, upstream, 'second/billing-model', 'bill-missing', '/second/v1/responses', true);
  expect(upstream.requests.filter(request => request.method === 'POST')).toEqual([
    expect.objectContaining({ authorization: 'Bearer synthetic-billing-token' }),
    expect.objectContaining({ authorization: 'Bearer fixture-first-key' }),
    expect.objectContaining({ authorization: 'Bearer fixture-first-key' }),
    expect.objectContaining({ authorization: 'Bearer fixture-second-key' }),
  ]);
  await expect.poll(async () => (await emp.json('/api/usage?series=true&start=0&end=4102444800')).totals)
    .toMatchObject({ requests: 4, reported_requests: 3, input_tokens: 30, output_tokens: 6 });

  await page.getByRole('button', { name: /^Billing Account ·/ }).click();
  await expect(dialog(page).getByRole('heading', { name: 'Lifetime usage', exact: true })).toBeVisible();
  await expect(serviceRow(page, 'billing-model').getByRole('cell').nth(1)).toHaveText('10');
  await expect(serviceRow(page, 'billing-model').getByRole('cell').nth(2)).toHaveText('2');
  await dialog(page).getByRole('button', { name: 'Close', exact: true }).click();

  await page.getByRole('button', { name: 'Statistics', exact: true }).click();
  await dialog(page).getByRole('group', { name: 'View', exact: true })
    .getByRole('button', { name: 'Services', exact: true }).click();
  await expect(serviceRow(page, 'Billing Account').getByRole('cell').nth(1)).toHaveText('1');
  await expect(serviceRow(page, 'First API').getByRole('cell').nth(1)).toHaveText('2');
  await expect(serviceRow(page, 'First API').getByRole('cell').nth(2)).toHaveText('20');
  await expect(serviceRow(page, 'First API').getByRole('cell').nth(3)).toHaveText('4');
  const unknown = serviceRow(page, 'Second API').getByRole('cell');
  await expect(unknown.nth(1)).toHaveText('1');
  await expect(unknown.nth(2)).toHaveText('—');
  await expect(unknown.nth(3)).toHaveText('—');
  await expect(unknown.nth(5)).toHaveText('—');

  const localDate = value => new Date(value - new Date(value).getTimezoneOffset() * 60_000).toISOString().slice(0, 16);
  await dialog(page).getByLabel('From', { exact: true }).fill(localDate(Date.now() - 2 * 86_400_000));
  await dialog(page).getByLabel('Until', { exact: true }).fill(localDate(Date.now() - 86_400_000));
  await dialog(page).getByRole('button', { name: 'Apply', exact: true }).click();
  await expect(dialog(page).getByText('No usage in this period', { exact: true })).toBeVisible();
  await dialog(page).getByRole('button', { name: 'Last 7 days', exact: true }).click();
  await expect(serviceRow(page, 'First API').getByRole('cell').nth(1)).toHaveText('2');
  await sendUsage(emp, upstream, 'first/billing-model', 'bill-new', '/first/v1/responses');
  const refreshed = page.waitForResponse(response => {
    const url = new URL(response.url());
    return url.pathname === '/api/usage' && url.searchParams.get('series') === 'true';
  });
  await dialog(page).getByRole('button', { name: 'Refresh', exact: true }).click();
  expect((await refreshed).status()).toBe(200);
  await expect(serviceRow(page, 'First API').getByRole('cell').nth(1)).toHaveText('3');
  await expect(serviceRow(page, 'First API').getByRole('cell').nth(2)).toHaveText('30');

  await dialog(page).getByRole('combobox', { name: 'Service', exact: true }).selectOption({ label: 'Second API' });
  await expect(serviceRow(page, 'First API')).toHaveCount(0);
  await expect(unknown.nth(5)).toHaveText('—');
  await dialog(page).getByRole('button', { name: 'Session bills', exact: true }).click();
  const bill = sessionBill(page, 'bill-missing');
  await expect(bill.locator('summary')).toContainText('Records: 1');
  await expect(dialog(page).getByText('Session bill-first', { exact: true })).toHaveCount(0);
  await bill.locator('summary').click();
  await expect(bill.getByRole('code').filter({ hasText: 'bill-missing' })).toBeVisible();
  const missingModel = bill.getByRole('row').filter({ has: page.getByRole('cell', { name: 'billing-model', exact: true }) });
  await expect(missingModel.getByRole('cell').nth(1)).toHaveText('—');
  await expect(missingModel.getByRole('cell').last()).toHaveText('—');
  const missingReport = await emp.json('/api/usage?series=true&start=0&end=4102444800&provider=second&session=bill-missing');
  expect(missingReport.totals).toMatchObject({ requests: 1, reported_requests: 0, priced_requests: 0, unpriced_requests: 1 });

  await dialog(page).getByRole('combobox', { name: 'Service', exact: true }).selectOption({ label: 'Billing Account' });
  await expect(dialog(page).getByText('Session bill-account', { exact: true })).toBeVisible();
  await expect(sessionBill(page, 'bill-account').locator('summary')).toContainText('Records: 1');
  await expect(dialog(page).getByText('Session bill-missing', { exact: true })).toHaveCount(0);
  await dialog(page).getByRole('combobox', { name: 'Service', exact: true }).selectOption({ label: 'First API' });
  await expect(dialog(page).getByText('Session bill-first', { exact: true })).toBeVisible();
  await expect(dialog(page).getByText('Session bill-new', { exact: true })).toBeVisible();
  await expect(sessionBill(page, 'bill-first').locator('summary')).toContainText('Records: 2');
  await expect(sessionBill(page, 'bill-new').locator('summary')).toContainText('Records: 1');
  await sessionBill(page, 'bill-first').locator('summary').click();
  await expect(serviceRow(page, 'billing-model').getByRole('cell').nth(1)).toHaveText('20');
  await expect(serviceRow(page, 'billing-model').getByRole('cell').nth(2)).toHaveText('4');
  await dialog(page).getByLabel('Search session name or ID', { exact: true }).fill('bill-new');
  await expect(dialog(page).getByText('Session bill-first', { exact: true })).toHaveCount(0);
  await expect(dialog(page).getByText('Session bill-new', { exact: true })).toBeVisible();
});

test('U04 长账单上滚动鼠标时账号详情一起滚动', async ({ page, empFactory }) => {
  const emp = await empFactory({
    nativeAuth: { tokens: { account_id: 'usage-owner', access_token: 'synthetic-usage-token' } },
  });
  await page.setViewportSize({ width: 960, height: 720 });
  const groups = Array.from({ length: 24 }, (_, index) => ({
    model: `usage-model-${index}`, requests: 1, reported_requests: 1,
    input_reports: 1, input_tokens: 1500000, output_reports: 1, output_tokens: 2000,
  }));
  await page.route(url => url.pathname === '/api/usage' && url.searchParams.has('account_id'),
    route => route.fulfill({ json: { groups } }));
  await emp.login(page);
  await page.getByRole('button', { name: /^Native ·/ }).click();
  const body = dialog(page).locator('#modal_body');
  await serviceRow(page, groups[0].model).hover();
  const initial = await body.evaluate(node => node.scrollTop);
  await page.mouse.wheel(0, 160);
  await expect.poll(() => body.evaluate(node => node.scrollTop)).toBeGreaterThan(initial);
});

test('U04 通知未读、历史重读与清空来自真实保存操作', async ({ page, emp, upstream }) => {
  await emp.login(page);
  await addAPIService(page, 'Notification API', upstream.url + '/v1');
  await expect(page.getByRole('button', { name: 'Notification inbox, 1 unread', exact: true })).toBeVisible();
  await page.reload();
  await page.getByRole('button', { name: 'Notification inbox, 1 unread', exact: true }).click();
  const inbox = page.getByRole('dialog', { name: 'Notifications', exact: true });
  await expect(inbox.getByRole('listitem')).toHaveCount(1);
  await expect(inbox.getByText('Service saved', { exact: true })).toBeVisible();
  await expect(page.getByRole('button', { name: 'Notification inbox', exact: true })).toBeVisible();
  await inbox.getByRole('button', { name: 'Close notification inbox', exact: true }).click();
  await page.reload();
  await expect(page.getByRole('button', { name: 'Notification inbox', exact: true })).toBeVisible();
  await addAPIService(page, 'Another notification API', upstream.url + '/v1');
  await page.getByRole('button', { name: 'Notification inbox, 1 unread', exact: true }).click();
  await expect(inbox.getByRole('listitem')).toHaveCount(2);
  await inbox.getByRole('button', { name: 'Clear notification history', exact: true }).click();
  await expect(inbox.getByText('No notifications yet', { exact: true })).toBeVisible();
  await expect(inbox.getByRole('listitem')).toHaveCount(0);
  await expect(inbox.getByRole('button', { name: 'Clear notification history', exact: true })).toBeDisabled();
  await inbox.getByRole('button', { name: 'Close notification inbox', exact: true }).click();
  await page.reload();
  await page.getByRole('button', { name: 'Notification inbox', exact: true }).click();
  await expect(inbox.getByText('No notifications yet', { exact: true })).toBeVisible();
  expect((await emp.config()).providers.map(provider => provider.name)).toEqual(['Notification API', 'Another notification API']);
  expect((await emp.storedConfig()).providers).toHaveLength(2);
});

test('U04 在编辑中关闭通知信箱保留草稿', async ({ page, emp, upstream }) => {
  await emp.login(page);
  await addAPIService(page, 'Draft notification API', upstream.url + '/v1');
  await page.getByRole('button', { name: 'Service migration', exact: true }).click();
  await dialog(page).getByRole('button', { name: 'Import', exact: true }).click();
  const password = dialog(page).getByLabel('Migration password', {exact:true});
  await password.fill('unfinished-notification-draft');
  await page.getByRole('button', { name: /^Notification inbox/ }).click();
  const inbox = page.getByRole('dialog', { name: 'Notifications', exact: true });
  await expect(inbox.getByText('Service saved', { exact: true })).toBeVisible();
  await inbox.getByRole('button', { name: 'Close notification inbox', exact: true }).click();
  await expect(password).toHaveValue('unfinished-notification-draft');
  await page.getByRole('button', { name: /^Notification inbox/ }).click();
  await page.keyboard.press('Escape');
  await expect(inbox).toBeHidden();
  await expect(password).toHaveValue('unfinished-notification-draft');
});

test('Auto Review stays distinct from a conversation on the same CPA route', async ({ page, empFactory, upstream }) => {
  const provider = {id:'pool', name:'Fixture CPA', base_url:upstream.url+'/v1',
    protocol:'responses', cpa:'codex', auth_mode:'api_key', api_key:'fixture-upstream-key'};
  const model = {id:'pool/chat', provider:'pool', upstream_id:'chat', enabled:true};
  const emp = await empFactory({config:{providers:[provider],models:[model]}});
  await emp.login(page);
  const request = {model:model.id, input:'fixture', stream:false};
  await emp.json('/v1/responses', request);
  await emp.json('/v1/responses', {...request,client_metadata:{'x-openai-subagent':'guardian','x-codex-parent-thread-id':'fixture'}});
  for (const id of [model.id,'codex-auto-review']) {
    const query = new URLSearchParams({series:'true',start:'0',end:'4102444800',model:id});
    await expect.poll(async () => (await emp.json('/api/usage?' + query)).totals.requests).toBe(1);
  }
  await page.getByRole('button', {name:'Statistics',exact:true}).click();
  await page.locator('[data-stats-view="calls"]').click();
  const rows = page.locator('#presentation_stats_calls .call-model');
  await expect(rows).toHaveCount(2);
  const filter = page.locator('[data-stats-filter="model"]');
  await filter.selectOption('codex-auto-review');
  await expect(rows).toHaveCount(1);
  await expect(rows).toContainText('Auto Review');
  await expect(rows.locator('small')).toContainText('Fixture CPA');
  await filter.selectOption(model.id);
  await expect(rows).toHaveCount(1);
  await expect(rows).not.toContainText('Auto Review');
});

test.describe('Annual recap', () => {
  test.use({timezoneId: 'Asia/Shanghai'});

  test('U04 annual recap opens in the January window, keeps Statistics filters, and blocks an expired entry', async ({ page, empFactory, upstream }) => {
    const emp = await empFactory({config:{
      providers: ['first', 'second'].map(id => ({ id, name: `Recap ${id}`, base_url: `${upstream.url}/${id}/v1`,
        protocol: 'responses', auth_mode: 'api_key', api_key: `fixture-${id}-key` })),
      models: ['first', 'second'].map(id => ({ id: `${id}/billing-model`, provider: id,
        upstream_id: 'billing-model', context_window: 64000, enabled: true })),
    }});
    const requests = [];
    page.on('request', request => requests.push(new URL(request.url())));
    await emp.login(page);
    await sendUsage(emp, upstream, 'first/billing-model', 'recap-dated', '/first/v1/responses');
    await sendUsage(emp, upstream, 'second/billing-model', 'recap-partial', '/second/v1/responses', true);
    const calendar = await page.evaluate(() => {
      const now = new Date();
      const year = now.getFullYear();
      const localInput = value => {
        const date = new Date(value);
        return new Date(value - date.getTimezoneOffset() * 60_000).toISOString().slice(0, 16);
      };
      const midnight = (year, date = 1) => new Date(year, 0, date).getTime();
      return {year, earlier: midnight(year - 1), start: midnight(year), open: midnight(year + 1),
        close: midnight(year + 1, 11), next: midnight(year + 2),
        from: localInput(now.getTime() - 3_600_000), until: localInput(now.getTime() + 3_600_000)};
    });
    const usageQuery = url => url.pathname === '/api/usage' && url.searchParams.get('series') === 'true';
    const range = (start, end) => url => usageQuery(url) &&
      Number(url.searchParams.get('start')) === start / 1000 && Number(url.searchParams.get('end')) === end / 1000;
    const recapRequests = () => requests.filter(url => /^\/assets\/(annual-recap|recap-|copy-annual-recap)/.test(url.pathname) ||
      (usageQuery(url) && Number(url.searchParams.get('end')) - Number(url.searchParams.get('start')) > 86_400 * 31));
    await expect.poll(async () => (await emp.json(`/api/usage?series=true&start=${calendar.start / 1000}&end=${calendar.open / 1000}`)).totals)
      .toMatchObject({requests: 2, reported_requests: 1, input_tokens: 10, output_tokens: 2});

    await page.clock.setFixedTime(calendar.open - 1);
    await page.getByRole('button', { name: 'Statistics', exact: true }).click();
    const stats = dialog(page);
    const entry = stats.locator('[data-stats-recap]');
    const from = stats.getByLabel('From', {exact: true});
    const until = stats.getByLabel('Until', {exact: true});
    await from.fill(calendar.from);
    await until.fill(calendar.until);
    await stats.getByRole('button', { name: 'Apply', exact: true }).click();
    const service = stats.getByRole('combobox', { name: 'Service', exact: true });
    await service.selectOption({ label: 'Recap first' });
    await stats.getByRole('group', { name: 'View', exact: true }).getByRole('button', { name: 'Services', exact: true }).click();
    await expect(serviceRow(page, 'Recap first').getByRole('cell').nth(1)).toHaveText('1');
    await expect(entry).toBeHidden();
    expect(recapRequests()).toHaveLength(0);

    await page.clock.setFixedTime(calendar.open);
    await page.evaluate(() => window.dispatchEvent(new Event('focus')));
    await expect(entry).toBeVisible();
    expect(recapRequests()).toHaveLength(0);
    const annualRead = page.waitForResponse(response => range(calendar.start, calendar.open)(new URL(response.url())));
    await entry.click();
    const recap = page.getByRole('dialog', { name: 'Annual recap', exact: true });
    expect((await annualRead).status()).toBe(200);
    const recapYear = recap.getByRole('spinbutton', { name: 'Recap year', exact: true });
    await expect(recapYear).toHaveValue(String(calendar.year));
    await expect(recapYear).toHaveAttribute('max', String(calendar.year));
    await recap.getByRole('button', { name: 'Skip the journey', exact: true }).click();
    const metrics = recap.locator('.annual-metrics strong');
    await expect(metrics.nth(0)).toHaveAttribute('title', '2');
    await expect(metrics.nth(1)).toHaveAttribute('title', '12');
    await expect(metrics.nth(2)).toHaveAttribute('title', '—');
    const columns = recap.locator('.annual-metrics > div');
    await expect(columns.nth(1).getByRole('button')).toHaveCount(1);
    await expect(columns.nth(2).getByRole('button')).toHaveCount(0);
    await recap.getByRole('button', { name: 'Previous stop', exact: true }).click();
    const file = page.waitForEvent('download');
    await recap.getByRole('button', { name: 'Save ticket', exact: true }).click();
    expect((await file).suggestedFilename()).toBe(`EMP-${calendar.year}-ticket.png`);

    await recapYear.fill(String(calendar.year + 1));
    await recap.getByRole('button', { name: 'Apply', exact: true }).click();
    await expect(recap.getByRole('button', { name: 'Save ticket', exact: true })).toBeVisible();
    const changeYear = page.waitForResponse(response => range(calendar.earlier, calendar.start)(new URL(response.url())));
    await recapYear.fill(String(calendar.year - 1));
    await recap.getByRole('button', { name: 'Apply', exact: true }).click();
    expect((await changeYear).status()).toBe(200);
    await expect(recap.locator('[data-recap-story]')).toHaveAttribute('aria-busy', 'false');
    expect((await emp.json(`/api/usage?series=true&start=${calendar.earlier / 1000}&end=${calendar.start / 1000}`)).totals.requests).toBe(0);
    await expect(recap.getByRole('button', { name: 'Save ticket', exact: true })).toHaveCount(0);
    expect(requests.some(range(calendar.open, calendar.next))).toBe(false);
    await page.keyboard.press('Escape');
    await expect(recap).toBeHidden();
    await expect(service).toHaveValue('provider:first');
    await expect(serviceRow(page, 'Recap first').getByRole('cell').nth(1)).toHaveText('1');
    await expect(from).toHaveValue(calendar.from);
    await expect(until).toHaveValue(calendar.until);

    await page.clock.setFixedTime(calendar.close - 1);
    await page.evaluate(() => window.dispatchEvent(new Event('focus')));
    await expect(entry).toBeVisible();
    const requestsBeforeExpiry = recapRequests().map(url => url.href);
    await page.clock.setFixedTime(calendar.close);
    await entry.evaluate(button => button.click());
    await expect(entry).toBeHidden();
    await expect(recap).toHaveCount(0);
    await stats.getByRole('button', { name: 'Refresh', exact: true }).click();
    await expect(serviceRow(page, 'Recap first').getByRole('cell').nth(1)).toHaveText('1');
    expect(recapRequests().map(url => url.href)).toEqual(requestsBeforeExpiry);
  });
});
