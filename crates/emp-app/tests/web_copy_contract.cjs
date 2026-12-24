const {assert,fs,path,vm,web,translate,esc,feature} = require('./web_fixture.cjs');
const {test} = require('node:test');

test('all shipped copy has both locales and matching substitution names', () => {
  const entries = new Map();
  const context = vm.createContext({registerUiCopy(values) {
    for (const [key,pair] of Object.entries(values)) {
      assert.equal(entries.has(key),false,`duplicate copy key: ${key}`);
      entries.set(key,pair);
    }
  }});
  const parameters = text => [...new Set([...text.matchAll(/\{([A-Za-z][A-Za-z0-9_]*)\}/g)].map(match=>match[1]))].sort();
  for (const file of fs.readdirSync(web).filter(name=>/^copy-.*\.js$/.test(name))) {
    vm.runInContext(fs.readFileSync(path.join(web,file),'utf8'),context,{filename:file});
  }
  for (const [key,pair] of entries) {
    assert.equal(pair.length,2,key);
    assert.ok(pair.every(value=>typeof value==='string' && value.length),key);
    assert.deepEqual(parameters(pair[0]),parameters(pair[1]),key);
  }
  for (const file of fs.readdirSync(web).filter(name=>/\.(js|html)$/.test(name)&&!/^copy-/.test(name))) {
    const source=fs.readFileSync(path.join(web,file),'utf8');
    for (const match of source.matchAll(/\b(?:tr|t)\(\s*(['"])([a-zA-Z0-9_.]+)\1\s*[,)]/g)) {
      if(file==='recovery.html') continue;
      assert.ok(entries.has(match[2]),`${file}: missing copy ${match[2]}`);
    }
    assert.doesNotMatch(source,/\btr\(\s*['"`][^\n]*[\u3400-\u9fff]/,`${file}: inline translated copy`);
  }
});

test('copy substitutions retain literal user values and locale-specific wording', () => {
  assert.equal(translate('en')('core.active_request',{count:1}),'1 active request');
  assert.equal(translate('zh-CN')('core.active_requests',{count:2}),'2 个请求正在进行');
  // An arbitrary value must not become a second round of template substitution.
  const literal='$& {count} <img>';
  assert.equal(translate('en')('models.catalog_context_help',{tokens:literal,percent:95,usable:1}).includes(literal),true);
  assert.equal(translate('en')('unknown.key'),'unknown.key');
});

test('module file loss shows availability and offers to reinstall the quoted version', async () => {
  for (const [language, unavailable, available] of [
    ['zh-CN', /文件缺失，暂不可用.*模组 → 检查更新.*重新安装最新版/, /仍可用.*模组 → 检查更新/],
    ['en', /files are missing.*unavailable.*Modules → Check for updates.*reinstall the latest version/, /still available.*Modules → Check for updates/],
  ]) {
    for (const active of [false, true]) {
      const tr = translate(language);
      const button = {dataset:{moduleAction:'check_updates',moduleId:'gateway'},matches:() => false};
      const meter = {setAttribute(){},removeAttribute(){}};
      const visibleRow = {querySelector:() => meter,querySelectorAll:() => [],scrollIntoView(){},contains:() => false};
      const form = {querySelector:() => visibleRow,querySelectorAll:() => []};
      const nodes = {modal_body:{firstElementChild:{isConnected:true}},emp_modules:form,
        modules_open:{classList:{toggle(){}}},module_release_notes:{}};
      const row = {id:'gateway',enabled:true,active,installed_version:'3.1.0',api3_version:'3.1.0',
        error:'module_artifact_missing',ui:{copy_key:'modules.gateway',icon:'gateway'}};
      const offer = {current_version:'3.1.0',latest_version:'3.1.0',revision:'emp-mod-gateway-api3-v3.1.0:digest',release_notes:''};
      const create = feature('module-settings.js','createModuleSettings',{
        setTimeout,clearTimeout,CSS:{escape:value => value},document:{querySelectorAll:() => []},
        releaseHistoryText:() => '',renderReleaseNotes(){},
      });
      let modal, submitted;
      const settings = create({$:id => nodes[id],tr,esc,icon:() => '',getLanguage:() => language,onChange(){},onCommitted(){},
        api:async (_path, options) => {
          const request = options && JSON.parse(options.body);
          if (request?.action === 'check_updates') return {updates:[{...offer,id:row.id}]};
          if (request) submitted = request;
          return {modules:[row]};
        },
        openModal(_title, body, label, confirm) { modal = {body,label,confirm}; },
      });
      await settings.openFresh();
      assert.match(modal.body, active ? available : unavailable);
      await settings.checkHint();
      await form.onclick({target:{closest:() => button}});
      assert.equal(modal.label,tr('modules.reinstall'));
      assert.match(modal.body, /3\.1\.0/);
      await modal.confirm();
      assert.deepEqual(submitted,{action:'update',id:row.id,revision:offer.revision});
    }
  }
});
