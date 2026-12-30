import { mkdir, readFile, symlink, writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import { test, expect } from './fixtures.mjs';
import { dialog } from './ui.mjs';

test('storage only deletes the confirmed EMP category and keeps uninstall local', async ({page, empFactory}, testInfo) => {
  const emp = await empFactory();
  const logs = join(emp.root, 'state', 'logs');
  const images = join(emp.root, 'state', 'generated_images');
  const oldLog = 'emp-20260101T040506Z-0-0123456789abcdef-p001.jsonl';
  const linkLog = 'emp-20260101T040506Z-0-0123456789abcdef-p002.jsonl';
  const unrelated = join(emp.root, 'user file.txt');
  await mkdir(images);
  await writeFile(unrelated, 'outside state');
  await writeFile(join(logs, oldLog), 'old diagnostic data');
  await symlink(unrelated, join(logs, linkLog));
  await writeFile(join(images, 'user-work.png'), 'generated work');

  expect((await emp.request('/api/storage')).status).toBe(401);
  expect((await emp.request('/api/storage/clean', {category:'previous_logs',confirm:true})).status).toBe(401);
  await emp.login(page);
  await emp.json('/api/calls');
  expect((await emp.request('/api/storage', undefined, {headers:{Origin:'https://outside.invalid'}})).status).toBe(403);
  expect((await emp.request('/api/storage/clean', {category:'previous_logs',confirm:false})).status).toBe(409);
  expect((await emp.request('/api/storage/clean', {category:'../../',confirm:true})).status).toBe(400);
  expect((await emp.request('/api/storage/uninstall', {confirm:true})).status).toBe(404);
  const before = await emp.json('/api/storage');
  expect(before.inventory.cleanable.previous_logs).toEqual({files:1, bytes:19});
  expect(before.inventory.categories.images).toEqual({files:1,bytes:14});
  expect(before.inventory.skipped).toBeGreaterThan(0);

  await page.getByRole('button', {name:'Settings', exact:true}).click();
  await dialog(page).getByRole('button', {name:/^Storage/}).click();
  await dialog(page).getByRole('button', {name:'Clean previous-run logs'}).click();
  await dialog(page).getByRole('button', {name:'Back to previous dialog', exact:true}).click();
  expect(await readFile(join(logs, oldLog), 'utf8')).toBe('old diagnostic data');
  await dialog(page).getByRole('button', {name:'Clean previous-run logs'}).click();
  const cleanResponse = page.waitForResponse(response => new URL(response.url()).pathname === '/api/storage/clean');
  await dialog(page).getByRole('button', {name:'Clean up', exact:true}).click();
  expect(await (await cleanResponse).json()).toMatchObject({removed:{files:1, bytes:19}});
  expect(await readFile(join(images, 'user-work.png'), 'utf8')).toBe('generated work');
  expect(await readFile(join(logs, linkLog), 'utf8')).toBe('outside state');
  await expect(dialog(page).getByRole('button', {name:'Clean previous-run logs'})).toHaveCount(0);

  await dialog(page).getByRole('button', {name:'Compact usage ledger', exact:true}).click();
  await expect(dialog(page).getByRole('button', {name:'Copy compaction command'})).toBeVisible();
  await dialog(page).getByRole('button', {name:'Back to previous dialog', exact:true}).click();
  await dialog(page).getByRole('button', {name:'Uninstall EMP', exact:true}).click();
  await expect(dialog(page).getByRole('button', {name:'Copy preview command'})).toBeVisible();
  await page.screenshot({path:testInfo.outputPath('storage-uninstall.png')});
  await dialog(page).getByRole('button', {name:'Back to previous dialog', exact:true}).click();
  await expect(dialog(page).getByRole('button', {name:'Uninstall EMP', exact:true})).toBeVisible();
  await page.screenshot({path:testInfo.outputPath('storage.png')});
});
