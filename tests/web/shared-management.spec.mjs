import { createHash, randomUUID } from 'node:crypto';
import { mkdir, readFile, readdir, writeFile } from 'node:fs/promises';
import { get } from 'node:http';
import { dirname, join } from 'node:path';
import { test, expect } from './modules-fixture.mjs';
import { dialog, serviceCard } from './ui.mjs';

const management = '/api/management/v1';
const keys = '/api/keys';
const endpoint = management + '/external-services';
const storeFile = createHash('sha256').update('config.json').digest('hex') + '.json';

function record(grant, token) {
  return {grant:{id:randomUUID(), ...grant}, digest:[...createHash('sha256').update(token).digest()]};
}

async function writeStore(directory, store, text) {
  const root = join(dirname(directory), store);
  await mkdir(root, {recursive:true, mode:0o700});
  const path = join(root, storeFile);
  await writeFile(path, text, {mode:0o600});
  return path;
}

function request(emp, path, {token, method = 'GET', body, headers = {}} = {}) {
  return fetch(emp.baseURL + path, {
    method, headers: {'Content-Type':'application/json', ...(token ? {Authorization:'Bearer ' + token} : {}), ...headers},
    body:body === undefined ? undefined : JSON.stringify(body), redirect:'error',
  });
}

async function json(response, status = 200) {
  const reply = await response;
  expect(reply.status, new URL(reply.url).pathname).toBe(status);
  return reply.json();
}

async function openKeys(page) {
  await page.getByRole('button', {name:'Settings', exact:true}).click();
  await dialog(page).getByRole('button', {name:/^General/}).click();
  await dialog(page).getByRole('button', {name:'EMP Keys', exact:true}).click();
}

async function issue(page, name, permission) {
  const modal = dialog(page);
  await modal.getByRole('button', {name:'Create Key', exact:true}).click();
  if (name) await modal.getByLabel('Label (optional)').fill(name);
  if (permission) await modal.getByLabel('Access').selectOption(permission);
  await modal.getByRole('button', {name:'Create Key', exact:true}).click();
  const field = modal.getByRole('textbox', {name:'EMP Key'});
  await expect(field).not.toBeEmpty();
  const key = await field.inputValue();
  await modal.getByRole('button', {name:'Done', exact:true}).click();
  await expect(field).toHaveCount(0);
  return key;
}

test('shared Core retains legacy permissions and gateway device attribution', async ({page, panelDevice, upstream}) => {
  const nativeConfig = '# Isolated native Codex configuration\n';
  const reader = 'emp_mgmt_fixture-reader', writer = 'emp_mgmt_fixture-writer';
  const {emp: original} = await panelDevice('gateway', {
    async prepareModules(directory) {
      await writeStore(directory, 'management-grants', JSON.stringify([
        record({name:'Inventory app', scopes:['services.read','models.read']}, reader),
        record({name:'Inventory app', scopes:['services.read','external_services.write']}, writer),
      ]));
    },
    nativeConfig,
    catalog:[{slug:'connector/native-only', display_name:'Native fixture', supported_in_api:true, visibility:'list'}],
    config:{providers:[
      {id:'claude-local', auth_mode:'claude_login', execution_backend:'claude_cli', protocol:'anthropic_messages'},
      {id:'secondary', base_url:upstream.url + '/v1'},
    ], models:[{id:'secondary/model',provider:'secondary',upstream_id:'spare-model'}]},
  });
  let emp = original;
  const instance = await json(request(emp, '/api/instance'));
  expect(instance).toEqual({product:'EMP', version:expect.stringMatching(/^\d+\.\d+\.\d+/), skill:'/skill/SKILL.md', management:{
    version:1, base_path:management, authorization:'emp_key', capabilities:['services.read','models.read','external_services.write'],
  }});
  expect(await json(request(emp, '/healthz'))).toEqual({status:'ok'});
  expect((await request(emp, '/api/instance', {headers:{Origin:'https://outside.invalid'}})).status).toBe(403);
  expect((await request(emp, instance.skill, {headers:{Origin:'https://outside.invalid'}})).status).toBe(403);
  const externalHost = await new Promise((resolve, reject) => {
    get(emp.baseURL + '/api/instance', {headers:{Host:'outside.invalid'}}, response => {
      response.resume();
      resolve(response.statusCode);
    }).once('error', reject);
  });
  expect(externalHost).toBe(403);

  await emp.login(page);
  const oldAdmin = emp.session;
  const {id:gatewayId, api_key:gatewayKey} = await emp.json('/api/gateway/clients', {name:'Fixture device'});
  await openKeys(page);
  const list = await emp.json(keys);
  expect(list.keys.map(key => key.name)).toEqual(['Inventory app','Inventory app']);
  expect(list.keys.every(key => key.permission === 'legacy_management')).toBe(true);
  expect((await emp.request('/api/management/grants', {name:'Old issuer',scopes:['services.read']})).status).toBe(404);

  const services = token => json(request(emp, management + '/services', {token}));
  const change = (token, path, body, method = 'POST') => request(emp, path, {token, method, body});
  const callModel = token => change(token, '/v1/responses', {model:'connector/fixture-model', input:'Local fixture request', stream:false});
  const getStamp = async () => {
    const {instance, revision} = await services(writer);
    return {instance, revision};
  };
  const stamp = await getStamp();
  const initialKey = 'synthetic-upstream-key-initial', newKey = 'synthetic-upstream-key-rotated';
  const fields = {...stamp, id:'connector', name:'Connector API', base_url:upstream.url + '/v1',
    protocol:'responses', api_key:initialKey, models:[{id:'connector/fixture-model', upstream_id:'fixture-model'}]};
  expect((await json(change(reader, endpoint, fields), 403)).error.code).toBe('management_scope_required');
  expect((await json(change(writer, endpoint, {...fields, models:[{id:'connector/native-only ', upstream_id:'unexpected'}]}), 400)).error.code)
    .toBe('external_model_id_invalid');
  const created = await json(change(writer, endpoint, fields));
  expect(created.service).toMatchObject({id:'connector', status:'configured', editable:true});
  expect(JSON.stringify(created).includes(initialKey)).toBe(false);
  expect(JSON.stringify(await emp.storedConfig()).includes(initialKey)).toBe(false);

  expect((await services(reader)).services).toEqual(expect.arrayContaining([
    expect.objectContaining({id:'connector',status:'configured'}), expect.objectContaining({id:'claude-local',editable:false}),
  ]));
  const models = () => json(request(emp, management + '/models', {token:reader}));
  expect((await models()).models).toContainEqual(expect.objectContaining({id:'connector/fixture-model',available:true,upstream_id:'fixture-model'}));
  expect((await json(request(emp, management + '/models', {token:writer}), 403)).error.code).toBe('management_scope_required');
  for (const token of ['invalid-token', gatewayKey]) {
    expect((await json(request(emp, management + '/services', {token}), 401)).error.code).toBe('management_token_invalid');
  }
  expect((await request(emp, management + '/services', {token:reader, headers:{'X-EMP-Session':oldAdmin}})).status).toBe(400);
  expect((await request(emp, management + '/services', {token:reader, headers:{Origin:'https://outside.invalid'}})).status).toBe(403);
  for (const [path, method] of [['/api/config','GET'], [keys,'GET'], [keys,'POST'], [keys,'DELETE'],
    ['/api/gateway/clients','GET'], ['/api/quit','POST'], ['/api/migration/export','POST']]) {
    expect((await request(emp, path, {token:writer,method,body:method === 'GET' ? undefined : {}})).status, path).toBe(401);
  }
  expect((await callModel(writer)).status).toBe(401);

  expect((await json(change(writer, endpoint + '/connector', {...stamp,name:'Stale name'}, 'PATCH'), 409)).error.code)
    .toBe('config_revision_conflict');
  const current = await getStamp();
  expect((await json(change(writer, endpoint + '/connector', {...current, base_url:upstream.url + '/other/v1'}, 'PATCH'), 400)).error.code)
    .toBe('replacement_key_required');
  expect((await json(change(writer, endpoint + '/claude-local', {...current, enabled:false}, 'PATCH'), 403)).error.code)
    .toBe('external_service_not_editable');
  expect((await json(change(writer, endpoint + '/connector', {...current, models:[{id:'secondary/model', upstream_id:'unexpected'}]}, 'PATCH'), 400)).error.code)
    .toBe('external_model_id_invalid');
  expect((await json(change(writer, endpoint + '/connector', {...current, gateway_key:'denied'}, 'PATCH'), 400)).error.code)
    .toBe('management_request_invalid');

  const gate = upstream.gate('POST', '/v1/responses');
  const inFlight = callModel(gatewayKey);
  try {
    const observed = await Promise.race([gate.entered, inFlight.then(response => {
      throw new Error(`Model request completed before reaching the fixture upstream: HTTP ${response.status}`);
    })]);
    expect(observed.authorization === 'Bearer ' + initialKey).toBe(true);
    const [updated, readDuringCall] = await Promise.all([
      json(change(writer, endpoint + '/connector', {...current, name:'Updated connector', api_key:newKey,
        models:[{id:'connector/fixture-model', display_name:'Main fixture'}, {id:'connector/spare',upstream_id:'spare-model',enabled:false}]}, 'PATCH')),
      services(reader),
    ]);
    expect(updated.service.name).toBe('Updated connector');
    expect(JSON.stringify(updated).includes(newKey)).toBe(false);
    expect(readDuringCall.services.some(service => service.id === 'connector')).toBe(true);
  } finally { gate.release(); }
  expect((await json(inFlight)).status).toBe('completed');
  expect((await json(callModel(gatewayKey))).status).toBe('completed');
  expect(upstream.requests.filter(item => item.path === '/v1/responses').at(-1).authorization === 'Bearer ' + newKey).toBe(true);
  expect((await models()).models).toContainEqual(expect.objectContaining({id:'connector/spare', enabled:false, available:false}));

  emp = await emp.restart();
  expect((await services(reader)).services).toContainEqual(expect.objectContaining({id:'connector',name:'Updated connector'}));
  expect((await services(writer)).services.some(service => service.id === 'connector')).toBe(true);
  expect((await json(callModel(gatewayKey))).status).toBe('completed');
  await emp.login(page);
  expect(emp.session === oldAdmin).toBe(false);
  expect((await request(emp, '/api/config', {headers:{'X-EMP-Session':oldAdmin}})).status).toBe(401);
  await expect(serviceCard(page, 'Updated connector')).toBeVisible();
  await openKeys(page);
  const revokeWriter = dialog(page).getByRole('button', {name:/Revoke Inventory app.*Edit API services/i});
  await revokeWriter.click();
  await dialog(page).getByRole('button', {name:'Revoke', exact:true}).click();
  await expect(revokeWriter).toHaveCount(0);
  expect((await json(request(emp, management + '/services', {token:writer}), 401)).error.code).toBe('management_token_invalid');
  expect((await change(writer, endpoint + '/connector', {...current,name:'Unauthorized'}, 'PATCH')).status).toBe(401);
  expect((await services(reader)).services.some(service => service.name === 'Updated connector')).toBe(true);
  expect((await json(callModel(gatewayKey))).status).toBe('completed');
  expect((await emp.json(keys)).keys.map(key => key.name)).toEqual(['Inventory app']);
  const usage = await emp.json('/api/gateway/usage?group=device');
  expect(usage.rows).toContainEqual(expect.objectContaining({caller_id:gatewayId, calls:4}));
  await json(emp.request('/api/gateway/clients', {id:gatewayId}, {method:'DELETE'}));
  expect((await callModel(gatewayKey)).status).toBe(401);
  expect((await services(reader)).services.some(service => service.id === 'connector')).toBe(true);
  expect(await readFile(join(emp.codexHome, 'config.toml'), 'utf8')).toBe(nativeConfig);
});

for (const broken of ['emp-keys', 'management-grants']) {
  test(`The operator can revoke the other store's key when ${broken} is unreadable`, async ({page, empFactory}) => {
    const legacy = broken === 'emp-keys';
    const token = legacy ? 'emp_mgmt_active' : 'emp_key_active';
    const entry = record(legacy ? {name:'Worker', scopes:['services.read']} :
      {name:'Worker', permission:'management_and_model'}, token);
    let damaged;
    const emp = await empFactory({
      async prepareModules(directory) {
        damaged = await writeStore(directory, broken, 'truncated');
        await writeStore(directory, legacy ? 'management-grants' : 'emp-keys', JSON.stringify([entry]));
      },
    });
    const services = () => request(emp, management + '/services', {token});
    await emp.login(page);
    expect((await services()).status).toBe(200);
    const list = await emp.json(keys);
    expect(list.unavailable_store).toBe(legacy ? 'keys' : 'legacy');
    expect(list.keys.map(key => key.id)).toEqual([entry.grant.id]);
    await openKeys(page);
    await dialog(page).getByRole('button', {name:/^Revoke Worker/}).click();
    await dialog(page).getByRole('button', {name:'Revoke', exact:true}).click();
    await expect.poll(async () => (await services()).status).toBe(401);
    expect(await readFile(damaged, 'utf8')).toBe('truncated');
  });
}

test('Revoking a legacy token near the file limit preserves the remaining original grants', async ({empFactory}) => {
  const grants = Array.from({length:4100}, (_, i) => record({name:'Inventory app', scopes:['services.read']}, 'emp_mgmt_' + i));
  let path;
  let emp = await empFactory({
    async prepareModules(directory) {
      path = await writeStore(directory, 'management-grants', JSON.stringify(grants));
    },
  });
  await emp.authenticate();
  const [first] = grants;
  await json(emp.request(keys, {id:first.grant.id}, {method:'DELETE'}));
  expect(JSON.parse(await readFile(path, 'utf8'))).toEqual(grants.slice(1));
  emp = await emp.restart();
  expect((await request(emp, management + '/services', {token:'emp_mgmt_0'})).status).toBe(401);
  expect((await request(emp, management + '/services', {token:'emp_mgmt_1'})).status).toBe(200);
});

test('Core issues optional EMP Keys without a gateway and revokes both uses of the same key', async ({page, empFactory, upstream}) => {
  const providerKey = 'synthetic-provider-key';
  let emp = await empFactory({config:{
    providers:[{id:'external',name:'Fixture',base_url:upstream.url + '/v1',
      protocol:'responses',auth_mode:'api_key',api_key:providerKey}],
    models:[{id:'external/fixture-model',provider:'external',upstream_id:'fixture-model',enabled:true}],
  }});
  await emp.login(page);
  expect((await emp.json('/api/modules')).modules.every(module => !module.active)).toBe(true);
  await openKeys(page);
  const modelOnly = await issue(page);
  const admin = await issue(page, 'Trusted client', 'management_and_model');
  const listed = await emp.json(keys);
  expect(listed.keys).toEqual([
    {id:expect.any(String),name:null,permission:'model'},
    {id:expect.any(String),name:'Trusted client',permission:'management_and_model'},
  ]);
  const directory = join(emp.root, 'state', 'emp-keys');
  const [file] = await readdir(directory);
  const persisted = await readFile(join(directory, file), 'utf8');
  const browserStorage = await page.evaluate(() => JSON.stringify({local:{...localStorage}, session:{...sessionStorage}}));
  for (const token of [modelOnly, admin]) {
    expect(JSON.stringify(listed).includes(token) || persisted.includes(token) || browserStorage.includes(token)).toBe(false);
  }

  const call = token => request(emp, '/v1/responses', {token, method:'POST',
    body:{model:'external/fixture-model',input:'Local fixture request',stream:false}});
  for (const token of [modelOnly, admin]) {
    expect((await request(emp, '/v1/models', {token})).status).toBe(200);
    expect((await json(call(token))).status).toBe('completed');
  }
  expect(upstream.requests.filter(item => item.path === '/v1/responses')
    .map(item => item.authorization === 'Bearer ' + providerKey)).toEqual([true,true]);
  expect((await request(emp, '/api/config', {token:modelOnly})).status).toBe(403);
  expect((await request(emp, keys, {token:admin})).status).toBe(401);
  expect((await request(emp, keys, {token:admin, method:'POST', body:{}})).status).toBe(401);
  expect((await request(emp, '/api/config', {token:admin, headers:{Origin:'https://outside.invalid'}})).status).toBe(403);
  expect((await request(emp, '/api/config', {token:admin, headers:{'X-EMP-Session':emp.session}})).status).toBe(400);
  const config = await json(request(emp, '/api/config', {token:admin}));
  config.models.find(model => model.id === 'external/fixture-model').display_name = 'Edited with EMP Key';
  config.draft_changes = {models:{'external/fixture-model':'edit'}};
  await json(request(emp, '/api/config', {token:admin, method:'POST', body:config}));
  expect((await emp.config()).models).toContainEqual(expect.objectContaining({display_name:'Edited with EMP Key'}));

  emp = await emp.restart();
  expect((await request(emp, '/api/config', {token:admin})).status).toBe(200);
  expect((await json(call(admin))).status).toBe('completed');
  await emp.login(page);
  await openKeys(page);
  await dialog(page).getByRole('button', {name:/^Revoke Trusted client/}).click();
  await dialog(page).getByRole('button', {name:'Revoke', exact:true}).click();
  await expect(dialog(page).getByRole('button', {name:'Revoke Trusted client'})).toHaveCount(0);
  expect((await request(emp, '/api/config', {token:admin})).status).toBe(401);
  expect((await request(emp, '/v1/models', {token:admin})).status).toBe(401);
  expect((await call(admin)).status).toBe(401);
  expect((await json(call(modelOnly))).status).toBe('completed');
});
