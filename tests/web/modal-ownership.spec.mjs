import { test, expect } from './fixtures.mjs';
import { dialog, field, serviceCard } from './ui.mjs';

test.use({ empOptions: { config: {
  providers: ['first', 'second'].map(id => ({ id, name: `${id} API`, base_url: 'http://127.0.0.1:9/v1',
    protocol: 'responses', auth_mode: 'api_key', api_key: `fixture-${id}-key` })),
  models: ['first', 'second'].map(id => ({ id: `${id}/${id}-model`, provider: id,
    upstream_id: `${id}-model`, context_window: 64000, enabled: true })),
} } });

test('U03 关闭模型窗口取消尚未完成的读请求', async ({ page, emp, responseGates }) => {
  await emp.login(page);
  const gate = await responseGates('/api/providers/first/models');
  await serviceCard(page, 'first API').getByRole('button', { name: 'Manage models', exact: true }).click();
  await gate.arrived;
  await expect(dialog(page).getByRole('button', { name: 'Update model list', exact: true })).toBeDisabled();
  await dialog(page).getByRole('button', { name: 'Close', exact: true }).click();
  expect((await gate.cancelled).errorText).toMatch(/ABORTED|CANCELLED/i);
  gate.release();
  await expect(dialog(page)).toBeHidden();
  await serviceCard(page, 'first API').getByRole('button', { name: 'Manage models', exact: true }).click();
  await expect(dialog(page).getByText('first-model', { exact: true }).first()).toBeVisible();
  await expect(dialog(page).getByRole('button', { name: 'Update model list', exact: true })).toBeEnabled();
});

test('U03 已完成的旧模型读取交付后保留新窗口和搜索草稿', async ({ page, emp }) => {
  await emp.login(page);
  await page.evaluate(path => {
    const url = new URL(path, location.href).href;
    const readText = Response.prototype.text;
    let captured, release, delivered;
    const released = new Promise(resolve => { release = resolve; });
    window.oldModelRead = {
      captured: new Promise(resolve => { captured = resolve; }),
      delivered: new Promise(resolve => { delivered = resolve; }),
      release,
    };
    Response.prototype.text = async function () {
      if (this.url !== url) return readText.call(this);
      Response.prototype.text = readText;
      const text = await readText.call(this);
      captured({ status: this.status, text });
      await released;
      requestAnimationFrame(() => delivered());
      return text;
    };
  }, '/api/providers/first/models');
  await serviceCard(page, 'first API').getByRole('button', { name: 'Manage models', exact: true }).click();
  const oldRead = await page.evaluate(() => window.oldModelRead.captured);
  expect(oldRead.status).toBe(200);
  expect(JSON.parse(oldRead.text).models).toEqual(expect.any(Array));
  await dialog(page).getByRole('button', { name: 'Close', exact: true }).click();
  await serviceCard(page, 'second API').getByRole('button', { name: 'Manage models', exact: true }).click();
  await expect(dialog(page).getByText('second-model', { exact: true }).first()).toBeVisible();
  const search = dialog(page).getByPlaceholder('Search model name or ID', { exact: true });
  await search.fill('second');
  await page.evaluate(async () => {
    window.oldModelRead.release();
    await window.oldModelRead.delivered;
  });
  await expect(dialog(page)).toHaveAccessibleName('Manage models · second API');
  await expect(search).toHaveValue('second');
  await expect(dialog(page).getByText('second-model', { exact: true }).first()).toBeVisible();
  await expect(dialog(page).getByText('first-model', { exact: true })).toHaveCount(0);
  await expect(dialog(page).getByRole('button', { name: 'Close', exact: true })).toBeEnabled();
});

test('U03 已提交写操作在关窗后完成；结果不关闭新窗口也不丢失', async ({ page, emp, responseGates }) => {
  await emp.login(page);
  await serviceCard(page, 'first API').getByRole('button', { name: /^first API · API · Model:/ }).click();
  await dialog(page).getByRole('button', { name: 'Connection settings', exact: true }).click();
  await field(page, 'Name', '#modal_provider_name').fill('Saved API');
  const gate = await responseGates('/api/config', 'POST');
  await dialog(page).getByRole('button', { name: 'Save service', exact: true }).click();
  const { response } = await gate.arrived;
  expect(response.status()).toBe(200);
  expect((await emp.storedConfig()).providers.find(provider => provider.id === 'first').name).toBe('Saved API');
  await expect(dialog(page).getByRole('button', { name: 'Working…', exact: true })).toBeDisabled();
  await page.keyboard.press('Escape');
  await expect(dialog(page).getByRole('button', { name: 'Connection settings', exact: true })).toBeVisible();
  await page.keyboard.press('Escape');
  await expect(dialog(page)).toBeHidden();
  await page.getByRole('button', { name: 'Add service', exact: true }).click();
  await dialog(page).getByRole('button', { name: /^Custom API/ }).click();
  await field(page, 'Name', '#modal_provider_name').fill('Keep this draft');
  await field(page, 'Base URL', '#modal_provider_base').fill('http://127.0.0.1:9/unsaved');
  gate.release();
  await gate.finished;
  await expect(serviceCard(page, 'Saved API')).toBeVisible();
  await expect(field(page, 'Name', '#modal_provider_name')).toHaveValue('Keep this draft');
  await expect(field(page, 'Base URL', '#modal_provider_base')).toHaveValue('http://127.0.0.1:9/unsaved');
  await expect(dialog(page).getByRole('button', { name: 'Save service', exact: true })).toBeEnabled();
  expect((await emp.config()).providers.find(provider => provider.id === 'first').name).toBe('Saved API');
  await page.keyboard.press('Escape');
  await page.keyboard.press('Escape');
  await expect(dialog(page)).toBeHidden();
  await page.reload();
  const saved = serviceCard(page, 'Saved API');
  await expect(saved).toBeVisible();
  await saved.getByRole('button', { name: /^Saved API · API · Model:/ }).click();
  await dialog(page).getByRole('button', { name: 'Connection settings', exact: true }).click();
  await expect(field(page, 'Name', '#modal_provider_name')).toHaveValue('Saved API');
  expect((await emp.config()).providers.some(provider => provider.name === 'Keep this draft')).toBe(false);
});

test('迟到的模组状态不会顶掉用户随后打开的服务草稿', async ({ page, emp, responseGates }) => {
  await emp.login(page);
  const modules = page.locator('#modules_open');
  await modules.click();
  await expect(dialog(page).locator('#emp_modules')).toBeVisible();
  await page.keyboard.press('Escape');

  const status = await responseGates('/api/modules');
  await modules.click();
  expect((await status.arrived).response.status()).toBe(200);
  await page.keyboard.press('Escape');
  await page.getByRole('button', { name: 'Add service', exact: true }).click();
  await dialog(page).getByRole('button', { name: /^Custom API/ }).click();
  const name = field(page, 'Name', '#modal_provider_name');
  await name.fill('Keep this service draft');
  status.release();
  await status.finished;
  await page.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
  await expect(name).toHaveValue('Keep this service draft');
});

for (const {service, file, editor} of [
  {service:/^auth\.json/, file:'#a_auth_json', editor:'#modal_account_auth'},
  {service:/^Vertex AI/, file:'#modal_vertex_file', editor:'#modal_vertex_json'},
]) {
  test(`迟到的 ${file} 不会覆盖新的凭据文件或手工输入`, async ({ page, emp }) => {
    await emp.login(page);
    await page.getByRole('button', { name: 'Add service', exact: true }).click();
    await dialog(page).getByRole('button', { name: service }).click();
    if (file === '#modal_vertex_file') await page.locator('#modal_vertex_auth').selectOption('vertex_service_account');
    await page.evaluate(() => {
      const readText = File.prototype.text;
      window.fileReads = new Map();
      File.prototype.text = async function () {
        const content = await readText.call(this);
        if (!this.name.startsWith('delayed')) return content;
        await new Promise(resolve => window.fileReads.set(this.name, resolve));
        return content;
      };
    });
    const upload = (name, marker) => page.locator(file).setInputFiles({ name, mimeType:'application/json',
      buffer:Buffer.from(JSON.stringify({marker})) });
    const release = async name => {
      await expect.poll(() => page.evaluate(name => window.fileReads.has(name), name)).toBe(true);
      await page.evaluate(async name => {
        window.fileReads.get(name)();
        await new Promise(resolve => requestAnimationFrame(resolve));
      }, name);
    };
    const input = page.locator(editor);
    await upload('delayed-first.json', 'old-file');
    await upload('second.json', 'latest-file');
    await expect(input).toHaveValue(/latest-file/);
    await release('delayed-first.json');
    await expect(input).toHaveValue(/latest-file/);

    await upload('delayed-third.json', 'old-read');
    await input.fill('{"marker":"manual"}');
    await release('delayed-third.json');
    await expect(input).toHaveValue('{"marker":"manual"}');
    await expect(input).toBeFocused();
  });
}

test('重开登录页后取消的是界面所显示的尝试，不会认领或取消另一笔', async ({page, emp}) => {
  await page.clock.install();
  await emp.login(page);
  await page.clock.pauseAt(new Date(Date.now() + 1000));
  const pending = (attempt_id, user_code) => ({status:'pending', attempt_id, user_code,
    verification_url:'https://example.invalid/device', expires_at:1800000000});
  let current = pending('shown-attempt','SHOWN-CODE');
  await page.route('**/api/accounts/login/*', route => {
    const request = route.request();
    if (new URL(request.url()).pathname.endsWith('/cancel') &&
        (!request.postDataJSON().attempt_id || request.postDataJSON().attempt_id === current.attempt_id)) {
      current = {...current,status:'cancelled'};
    }
    return route.fulfill({json:current});
  });
  const open = async () => {
    await page.getByRole('button', {name:'Add service', exact:true}).click();
    await dialog(page).getByRole('button', {name:/Device-code sign-in/}).click();
    await expect(dialog(page).getByText('SHOWN-CODE')).toBeVisible();
  };
  await open();
  await page.keyboard.press('Escape');
  await page.keyboard.press('Escape');
  await open();

  const poll = page.waitForResponse(response => new URL(response.url()).pathname.endsWith('/login/status'));
  await page.clock.runFor(1000);
  expect((await poll).request().postDataJSON()).toEqual({});
  current = pending('new-attempt','NEW-CODE');
  const cancel = page.waitForRequest(request => new URL(request.url()).pathname.endsWith('/login/cancel'));
  await dialog(page).locator('[data-login-cancel]').click();
  expect((await cancel).postDataJSON()).toEqual({attempt_id:'shown-attempt'});
  await expect(dialog(page).getByText('NEW-CODE')).toBeVisible();
});
