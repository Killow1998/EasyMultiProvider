import { mkdir, readFile, rename, symlink, unlink, writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import { test, expect } from './fixtures.mjs';

for (const [lang, badge, detail] of [
  ['en', 'Native model list not saved', 'Could not save the native model list'],
  ['zh-CN', '原生模型目录未保存', '无法保存原生模型目录']
]) {
  test('U04 原生目录保存失败只通知一次，修正后刷新清除提示 ' + lang, async ({ page, empFactory }) => {
    const token = 'synthetic-native-token';
    const emp = await empFactory({
      nativeAuth: { tokens: { account_id: 'fixture', access_token: token } },
      catalog: [{ slug: 'native-fixture', visibility: 'list', display_name: 'Native' }]
    });
    await emp.login(page);
    if (lang === 'zh-CN') await page.getByRole('button', { name: '切换为简体中文' }).click();

    const folder = join(emp.root, 'easy-multi-provider');
    await mkdir(folder, { recursive: true });
    const target = join(folder, 'native-catalog.json');
    const outside = join(emp.root, 'untouched.txt');
    await writeFile(outside, 'untouched');
    await symlink(outside, target);

    const codexModels = () => fetch(emp.baseURL + '/v1/models?client_version=fixture', {
      headers: { Authorization: 'Bearer ' + token }
    });
    const failed = await codexModels();
    expect(failed.status).toBe(500);
    expect((await failed.json()).error.code).toBe('native_catalog_save_failed');
    await expect(page.locator('#integration_badge')).toHaveText(badge);
    await expect(page.locator('#notification')).toBeVisible();
    await expect(page.locator('#notification')).toContainText(detail);

    const source = join(emp.root, 'native-models.json');
    const offline = source + '.offline';
    await rename(source, offline);
    expect((await codexModels()).status).toBe(200);
    expect((await emp.json('/api/integration')).native_catalog_save_failed).toBe(true);
    await rename(offline, source);
    expect((await codexModels()).status).toBe(500);
    const refreshed = page.waitForResponse(response => new URL(response.url()).pathname === '/api/integration');
    await page.evaluate(() => window.dispatchEvent(new Event('focus')));
    expect((await refreshed).status()).toBe(200);
    await page.locator('#notification_mailbox').click();
    await expect(page.locator('#notification_history').getByText(detail, { exact: false })).toHaveCount(1);
    expect(await readFile(outside, 'utf8')).toBe('untouched');

    await unlink(target);
    await emp.json('/api/catalog/refresh', {});
    await expect(page.locator('#integration_badge')).toHaveText('Native');
    expect((await codexModels()).status).toBe(200);
    expect(JSON.parse(await readFile(target, 'utf8')).models[0].slug).toBe('native-fixture');
  });
}
