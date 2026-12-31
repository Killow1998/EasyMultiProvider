import { readdir, readFile } from 'node:fs/promises';
import { get } from 'node:http';
import { join } from 'node:path';
import { test, expect } from './modules-fixture.mjs';
import { dialog, serviceCard } from './ui.mjs';

const management = '/api/management/v1';
const grants = '/api/management/grants';
const endpoint = management + '/external-services';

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

async function openGrants(page) {
  await page.getByRole('button', {name:'Settings', exact:true}).click();
  await dialog(page).getByRole('button', {name:/^General/}).click();
  await dialog(page).getByRole('button', {name:'App authorizations', exact:true}).click();
}

async function issue(page, name, scopes) {
  await dialog(page).getByRole('button', {name:'Authorize an app', exact:true}).click();
  await dialog(page).getByLabel('App name').fill(name);
  for (const scope of scopes) await dialog(page).getByLabel(scope, {exact:true}).check();
  await dialog(page).getByRole('button', {name:'Authorize an app', exact:true}).click();
  const field = dialog(page).getByRole('textbox', {name:'Management token'});
  await expect(field).not.toBeEmpty();
  const token = await field.inputValue();
  await dialog(page).getByRole('button', {name:'Done', exact:true}).click();
  await expect(field).toHaveCount(0);
  return token;
}

test('shared Core keeps admin, scoped app grants and a gateway device independent', async ({page, panelDevice, upstream}) => {
  const nativeConfig = '# Isolated native Codex configuration\n';
  const {emp: original} = await panelDevice('gateway', {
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
    version:1, base_path:management, authorization:'webui', capabilities:['services.read','models.read','external_services.write'],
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
  await openGrants(page);
  const reader = await issue(page, 'Inventory app', ['View services and their status','View models and their availability']);
  const writer = await issue(page, 'Service app', ['View services and their status','Add or edit API-key services, replace provider keys, and configure their models']);
  expect(reader === writer).toBe(false);
  const listGrants = await emp.json(grants);
  expect(listGrants.grants.map(grant => grant.name)).toEqual(['Inventory app','Service app']);
  const grantsDirectory = join(emp.root, 'state', 'management-grants');
  const [grantFile] = await readdir(grantsDirectory);
  const vaultProjection = await readFile(join(grantsDirectory, grantFile), 'utf8');
  const browserStorage = await page.evaluate(() => JSON.stringify({local:{...localStorage}, session:{...sessionStorage}}));
  for (const secret of [reader, writer]) {
    expect(JSON.stringify(listGrants).includes(secret) || vaultProjection.includes(secret) || browserStorage.includes(secret)).toBe(false);
  }
  expect(JSON.parse(vaultProjection).every(record => record.digest.length === 32)).toBe(true);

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
  for (const [path, method] of [['/api/config','GET'], [grants,'GET'], [grants,'POST'], [grants,'DELETE'],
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
  await openGrants(page);
  await dialog(page).getByRole('button', {name:'Revoke access for Service app', exact:true}).click();
  await dialog(page).getByRole('button', {name:'Revoke', exact:true}).click();
  await expect(dialog(page).getByRole('button', {name:'Revoke access for Service app'})).toHaveCount(0);
  expect((await json(request(emp, management + '/services', {token:writer}), 401)).error.code).toBe('management_token_invalid');
  expect((await change(writer, endpoint + '/connector', {...current,name:'Unauthorized'}, 'PATCH')).status).toBe(401);
  expect((await services(reader)).services.some(service => service.name === 'Updated connector')).toBe(true);
  expect((await json(callModel(gatewayKey))).status).toBe('completed');
  expect((await emp.json(grants)).grants.map(grant => grant.name)).toEqual(['Inventory app']);
  const usage = await emp.json('/api/gateway/usage?group=device');
  expect(usage.rows).toContainEqual(expect.objectContaining({caller_id:gatewayId, calls:4}));
  await json(emp.request('/api/gateway/clients', {id:gatewayId}, {method:'DELETE'}));
  expect((await callModel(gatewayKey)).status).toBe(401);
  expect((await services(reader)).services.some(service => service.id === 'connector')).toBe(true);
  expect(await readFile(join(emp.codexHome, 'config.toml'), 'utf8')).toBe(nativeConfig);
});
