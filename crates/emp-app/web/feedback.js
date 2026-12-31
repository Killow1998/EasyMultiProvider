function createFeedback({api, $, esc, openModal, closeModal, notifications, getLanguage, isSignedIn, onDisabled}) {
  let state = {enabled:false, deliveries:[]}, introduction = null, visited = false;
  let editor = null, modal = null, steps = [], serial = 0;
  const acknowledged = new Set();
  const toolbar = $('feedback_open'), dot = $('feedback_unread'), invitation = $('feedback_invitation');
  const channel = typeof BroadcastChannel === 'function' ? new BroadcastChannel('emp-feedback-v1') : null;
  const zh = () => getLanguage() !== 'en';
  const text = (chinese, english) => zh() ? chinese : english;
  const strings = {
    recent:['最近问题','Recent problems'], title:['反馈问题','Send feedback'],
    diagnostics:['诊断记录','Diagnostics'],
    direct:['反馈当前页面','Report the current page'], report:['反馈','Report'],
    participate:['参与问题反馈','Participate in problem feedback'],
    closeInfo:['关闭后会清除本机反馈摘要和反馈用的操作记录，并取消尚未发出的报告。已送达的报告和已导出的文件不受影响。','Turning this off clears local problem summaries and feedback activity, and cancels unsent reports. Delivered reports and exported files are unaffected.'],
    participationInfo:['异常摘要在本机最多保留 30 天。操作步骤只保留在当前网页，刷新后清空。只有逐份确认的报告才会上传。','Problem summaries stay on this device for up to 30 days. Page steps are cleared when the tab reloads. Nothing is uploaded without your confirmation for each report.'],
    used:['使用须知与免责声明','Usage notice and disclaimer'],
    readMore:['查看完整免责防御性龙语','Read the full disclaimer'],
    done:['完成','Done'], clear:['清除本机问题','Clear local problems'], empty:['暂无问题记录。','No problems recorded.'],
    fallback:['此问题的本机摘要已不可用。','The local summary for this problem is no longer available.'],
    unavailable:['私密接收端尚未配置。你仍可本地导出或生成公开草稿。','The private receiver is not configured. You can still export locally or create a public draft.'],
    privacy:['自动诊断不含对话、账号、地址或文件路径。报告在本机加密，仅维护者可解密，云端副本 7 天后删除。','Automatic diagnostics exclude conversations, accounts, addresses and file paths. The report is encrypted on this device; only maintainers can decrypt it. The cloud copy expires after 7 days.'],
    allowance:['按随机安装标识限制次数，不读取账号或硬件号。私密反馈每天最多 3 份（北京时间），导出和公开草稿不计。','A random installation ID limits submissions; account and hardware IDs are not used. Up to three private reports per Beijing calendar day; exports and public drafts do not count.'],
    category:['反馈类别','Category'], problem:['故障','Problem'], feature:['功能建议','Feature request'],
    other:['其他','Other'], page:['相关页面','Page'], edit:['修改反馈','Edit feedback'],
    note:['补充说明（选填）','Additional details (optional)'],
    noteHint:['请勿填写账号、密钥或对话内容。','Do not include account details, credentials or conversation content.'],
    attachment:['截图（选填）','Screenshot (optional)'],
    attachHint:['选择图片，或在这里按 Ctrl+V / ⌘V 粘贴一张截图；请先遮挡敏感内容。','Choose an image or paste one here with Ctrl+V / ⌘V. Hide sensitive content before attaching it.'],
    screenshotError:['无法使用这张截图，请尝试较小的图片。','This screenshot could not be attached. Try a smaller image.'],
    remove:['移除','Remove'], includeSteps:['附上这几步网页操作','Include these recent page actions'],
    contact:['允许维护者就此问题联系我','Allow maintainers to contact me about this report'],
    email:['邮箱','Email'], preview:['预览反馈','Preview report'],
    inspect:['查看完整报告内容','View the full report'], receiver:['收件人','Recipient'],
    maintainer:['EMP 维护者','EMP maintainers'], send:['私密发送给维护者','Send privately to maintainers'],
    export:['导出脱敏 ZIP','Export redacted ZIP'], public:['预览公开 Issue','Preview public issue'],
    publicInfo:['仅含可公开的摘要，不含补充说明、邮箱、编号或附件。EMP 不会发布这份草稿。','Includes only the public summary, not notes, email, IDs, or attachments. EMP does not publish this draft.'],
    copy:['复制草稿','Copy draft'], copied:['已复制','Copied'],
    queued:['已选择联网后发送，最多等待 7 天。','Queued to send when online, for up to 7 days.'],
    queue:['联网后自动发送','Send automatically when online'], cancel:['取消待发送','Cancel queued report'],
    pending:['报告可能已发出，尚未收到存储确认。先核对回执，不要重新提交。','The report may have been sent, but storage is not confirmed. Check the receipt before trying again.'],
    offline:['这次明确没有发出。你可以重试、导出，或为这份报告选择联网后发送。','This report was not sent. You can retry, export it, or explicitly queue this report.'],
    check:['核对回执','Check receipt'], notFound:['接收端确认未找到这份报告。','The receiver did not find this report.'],
    retry:['重试','Retry'], rejected:['接收端没有接受这份报告。草稿还在，可以导出。','The receiver did not accept this report. You can still export the draft.'],
    sent:['已提交，报告编号：','Submitted. Report ID: '],
    updated:['操作已恢复','Operation recovered'], failed:['失败','Failed'], partial:['部分完成','Partially completed'],
    sameOperation:['再次操作成功','A later attempt succeeded'], automatic:['自动恢复','Recovered automatically'],
    unknown:['结果未知','Outcome unknown'], network:['网络故障','Network failure'],
    signIn:['需要重新登录','Sign-in required'], exhausted:['额度不足或请求受限','Quota or rate limit reached'],
    expected:['有明确处理办法','Action available'], unexpected:['意外错误','Unexpected error'],
    unclassified:['原因尚未确认','Cause not established'],
    refreshAfterReset:['重置已完成，未取得新额度。请刷新额度，不要再次重置。','The reset completed but the new quota could not be fetched. Refresh quota; do not reset again.'],
    feedback_invalid_report:['报告内容无效，请检查说明和邮箱。','Check the report details and email address.'],
    feedback_invalid_screenshot:['截图无效或过大。','The screenshot is invalid or too large.'],
    feedback_storage_unavailable:['无法访问本机反馈存储。','Local feedback storage is unavailable.'],
    feedback_not_found:['草稿或本机记录已不可用。','The draft or local record is no longer available.'],
    feedback_disabled:['问题反馈未开启。','Problem feedback is off.'],
    feedback_participation_changed:['反馈设置已变化，请重新打开反馈。','Feedback preferences have changed. Reopen feedback.'],
    feedback_receiver_unavailable:['私密接收端尚未配置。','The private receiver is not configured.'],
    feedback_busy:['正在处理另一份反馈，请稍后再试。','Another report is being processed. Try again shortly.']
  };
  const word = key => strings[key]?.[zh() ? 0 : 1] ?? key;
  const labels = dictionary => Object.fromEntries(Object.entries(dictionary).map(([id, pair]) => [id,pair[zh() ? 0 : 1]]));
  const pages = () => labels({overview:['概览','Overview'],settings:['设置','Settings'],services:['服务','Services'],account:['订阅详情','Account'],modules:['模组','Modules'],calls:['调用记录','Calls'],statistics:['统计','Statistics'],migration:['数据迁移','Migration'],updates:['更新','Updates'],other:['其他','Other']});
  const actionNames = () => labels({open_settings:['打开设置','Open settings'],open_services:['打开服务','Open services'],open_account:['打开订阅详情','Open subscription details'],show_quota:['查看额度','View quota'],expand_usage:['展开用量','Expand usage'],change_period:['切换时间范围','Change time range'],open_modules:['打开模组','Open modules'],open_calls:['查看调用记录','View calls'],open_statistics:['打开统计','Open statistics'],open_migration:['打开数据迁移','Open migration'],check_updates:['检查更新','Check updates']});
  const operations = () => labels({
    quota_read:['刷新额度','Refresh quota'],quota_reset:['重置额度','Reset quota'],quit:['退出 EMP','Quit EMP'],
    responses:['模型调用','Model call'],compaction:['压缩历史','Compact history'],chat_completions:['模型调用','Chat completion'],
    composer_predictions:['输入框预测','Composer predictions'],sidechat:['侧聊','Side Chat'],
    messages:['模型调用','Messages'],images:['图像请求','Image request'],integration_enable:['接入 Codex','Connect Codex'],
    integration_restore:['恢复原生','Restore Codex'],integration_reload:['检查 Codex','Check Codex'],integration_verify:['验证 Codex 接入','Verify Codex integration'],
    catalog_refresh:['刷新模型列表','Refresh model catalog'],subscription_catalog_refresh:['刷新订阅模型','Refresh subscription models'],
    model_metadata:['检查模型信息','Check model metadata'],model_discovery:['发现模型','Discover models'],
    configuration_update:['保存设置','Save settings'],catalog_preference:['保存模型显示设置','Save catalog settings'],
    account_import:['导入账号','Import account'],account_delete:['移除账号','Remove account'],
    migration_export:['导出迁移包','Export migration bundle'],migration_import:['导入迁移包','Import migration bundle'],
    migration_preview:['检查迁移包','Review migration bundle'],provider_balance:['查询服务余额','Read service balance'],
    claude_pool_quota:['查询 Claude CPA 池额度','Read Claude CPA pool quota'],
    codex_pool_quota:['查询 Codex CPA 池额度','Read Codex CPA pool quota']
  });
  const causes = {network:'network',sign_in_required:'signIn',quota_exhausted:'exhausted',expected:'expected',unexpected:'unexpected',unclassified:'unclassified'};
  const outcomes = {failed:'failed',partial:'partial',automatic_recovery:'automatic',succeeded_later:'sameOperation',unknown:'unknown'};
  const call = (action, data = {}) => api('/api/feedback',{method:'POST',body:JSON.stringify({action,...data})});
  const failure = error => word(error?.payload?.error?.code || error.message);
  const status = message => { $('modal_status').textContent = message; };
  const makeButton = (key, attributes = '', type = 'secondary') => `<button type="button" class="${type}" ${attributes}>${esc(word(key))}</button>`;
  const view = (kind, title, content, back = null) => {
    openModal(title,`<div class="feedback-panel" data-feedback-view="${kind}">${content}</div>`,'',null,null,{back});
    modal = $('modal_body').firstElementChild;
    return modal;
  };

  function apply(data) {
    const previous = state;
    state = {...state,...data};
    toolbar.hidden = !state.enabled;
    dot.hidden = !state.unread;
    toolbar.ariaLabel = toolbar.title = state.unread
      ? text('反馈问题 · 有未查看的错误','Feedback · unviewed problems') : word('title');
    toolbar.querySelector('.header-focus-hint').textContent = toolbar.title;
    if (previous.enabled && (!state.enabled || previous.participation_generation !== state.participation_generation)) {
      steps = [];
      onDisabled();
      editor = null;
      if (modal?.isConnected) closeModal();
      for (const node of document.querySelectorAll('[data-feedback-shortcut],[data-notification-action="feedback"]')) node.remove();
    }
    for (const button of document.querySelectorAll('[data-feedback-toggle]')) button.setAttribute('aria-checked',String(state.enabled));
    renderInvitation();
    const history = modal?.isConnected && modal.querySelector('[data-feedback-history]');
    if (history && JSON.stringify(previous.deliveries) !== JSON.stringify(state.deliveries)) {
      renderHistory(history);
    }
    if (['queued','pending'].includes(editor?.delivery?.state) && modal?.isConnected && modal.dataset.feedbackView === 'preview') {
      const task = state.deliveries.find(task => task.id === editor.draft);
      if (task?.phase !== editor.delivery.state) {
        editor.delivery = task ? {state:task.phase, receipt:task.receipt} : null;
        renderPreview(editor);
      }
    }
    for (const task of state.deliveries) {
      if (!task.automatic || task.phase !== 'sent' || !task.receipt || acknowledged.has(task.id)) continue;
      acknowledged.add(task.id);
      call('acknowledge',{draft:task.id}).then(() => {
        notifications.show(word('sent')+task.receipt.id);
      }).catch(() => acknowledged.delete(task.id));
    }
  }

  async function refresh() {
    if (!visited || window.EMP_PREVIEW) return;
    const request = ++serial;
    const data = await api('/api/feedback');
    if (request === serial) apply(data);
  }

  async function visit() {
    if (visited || document.hidden || window.EMP_PREVIEW || !isSignedIn()) return;
    visited = true;
    try {
      const data = await call('visit');
      introduction = data.introduction;
      apply(data);
    } catch (_) { visited = false; }
  }

  async function setEnabled(enabled) {
    ++serial;
    apply(await call('set_enabled',{enabled}));
    channel?.postMessage('changed');
  }

  function toggleHtml(help) {
    const title = esc(word('participate'));
    const info = word('closeInfo');
    const label = help
      ? `<div class="setting-title collaboration-title"><span>${title}</span>${help(info)}</div>`
      : `<div><div class="setting-title">${title}</div><p class="setting-help">${esc(info)}</p></div>`;
    return `<div class="setting-row feedback-setting">${label}<button type="button" class="setting-switch" role="switch" data-feedback-toggle aria-label="${title}" aria-checked="${Boolean(state.enabled)}"></button></div>`;
  }

  function disclaimer() {
    return `<div class="feedback-disclaimer"><h2>${esc(word('used'))}</h2>
      <p>${esc(text('EMP 是独立的第三方工具，并非 OpenAI 或其他模型服务商的官方产品。','EMP is an independent third-party tool, not an official product of OpenAI or another model provider.'))}</p>
      <p><strong>${esc(text('EMP 不保证你的账号不会被限流、暂停使用或永久封禁。','EMP does not guarantee that your account will not be rate-limited, suspended, or permanently banned.'))}</strong> ${esc(text('请仅使用你有权使用的账号和服务，并遵守相应的服务条款。','Only use accounts and services you are authorized to use, and follow their terms.'))}</p>
      <p>${esc(text('接入后，EMP 会修改本机 Codex 的连接设置。你选择的服务可能收到对话历史、工具结果和附件，并按其规则收费。','When connected, EMP changes local Codex connection settings. Your selected services may receive conversation history, tool results and attachments, and may charge for them.'))}</p>
      <details><summary>${esc(word('readMore'))}</summary>
      <p><strong>${esc(text('账号与服务。','Accounts and services.'))}</strong> ${esc(text('账号验证、使用限制、订阅权益及封禁由相应服务商决定。通过 EMP 接入、切换或共享服务，不代表你已取得服务商的授权，也不免除你在相关协议下的义务。','Providers determine verification, usage limits, subscription benefits and enforcement. Using, switching or sharing a service in EMP does not grant provider authorization or remove your obligations under its agreements.'))}</p>
      <p><strong>${esc(text('数据与费用。','Data and charges.'))}</strong> ${esc(text('切换服务前，请确认当前会话中的内容可以发送给新服务。EMP 的费用估算仅供参考，实际扣费以服务商账单为准。点击「恢复原生」可还原 Codex 接入设置，但不能撤回已发送的数据、撤销已产生的费用或解除账号限制。','Before switching services, make sure the current conversation may be sent to the new service. EMP cost estimates are for reference; actual charges are determined by provider bills. Restore Codex restores connection settings, not data already sent, charges already incurred or account restrictions.'))}</p>
      <p><strong>${esc(text('保证与责任。','Warranty and liability.'))}</strong> ${esc(text('EMP 按现状提供。开发者不对第三方服务的持续可用性、兼容性或模型输出的准确性作出明示或默示保证。在适用法律允许的范围内，开发者不对因第三方服务变更、账号限制或未经授权的使用所致损失承担责任。本声明不排除或限制依法不得排除或限制的责任。','EMP is provided as is. Developers give no express or implied warranty for continued third-party availability, compatibility or accuracy of model outputs. To the extent permitted by law, developers are not liable for losses from third-party changes, account restrictions or unauthorized use. This notice does not exclude or limit liability that cannot lawfully be excluded or limited.'))}</p>
      </details></div>`;
  }

  function renderInvitation() {
    invitation.hidden = !introduction;
    if (!introduction) { invitation.replaceChildren(); return; }
    const language = getLanguage();
    if (invitation.dataset.rendered === introduction + language && invitation.firstElementChild) return;
    invitation.dataset.rendered = introduction + language;
    const expanded = invitation.querySelector('details')?.open;
    invitation.innerHTML = `${introduction === 'usage' ? disclaimer() : ''}${toggleHtml()}<p class="muted">${esc(word('participationInfo'))}</p><p class="muted">${esc(word('allowance'))}</p><div class="feedback-actions">${makeButton('done','data-feedback-done')}</div>`;
    if (expanded && invitation.querySelector('details')) invitation.querySelector('details').open = true;
    invitation.querySelector('[data-feedback-done]').onclick = () => { introduction = null; renderInvitation(); };
  }

  function localized(issue) {
    if (!issue) return '';
    const summary = issue.summary;
    return [operations()[summary.operation] || summary.operation,word(outcomes[summary.outcome]),word(causes[summary.cause])].join(' · ');
  }

  function resetAt(seconds) {
    return new Intl.DateTimeFormat(zh() ? 'zh-CN' : 'en-GB',{
      dateStyle:'medium',timeStyle:'short',timeZone:'Asia/Shanghai',hourCycle:'h23'
    }).format(new Date(seconds*1000));
  }

  function quotaMessage(reset) {
    return text(`今日私密反馈次数已用完。北京时间 ${resetAt(reset)} 恢复。`,`Today's private report limit is reached. It resets at ${resetAt(reset)} Beijing time.`);
  }

  function reportTime(value) {
    return new Intl.DateTimeFormat(getLanguage(),{dateStyle:'medium',timeStyle:'short'}).format(value*1000);
  }

  function taskHtml(task) {
    if (task.phase === 'queued') return `<li><span>${esc(word('queued'))}</span>${makeButton('cancel',`data-feedback-cancel="${esc(task.id)}"`)}</li>`;
    if (task.phase === 'pending') return `<li><span>${esc(word('pending'))}</span>${state.recipient ? makeButton('check',`data-feedback-check="${esc(task.id)}"`) : ''}</li>`;
    if (task.phase === 'not_found') return `<li><span>${esc(word('notFound'))}</span></li>`;
    if (task.phase === 'sent' && task.receipt) return `<li><span>${esc(word('sent')+task.receipt.id)}</span></li>`;
    return '';
  }

  function renderHistory(history) {
    history.hidden = state.deliveries.length === 0;
    history.querySelector('.feedback-tasks').innerHTML = state.deliveries.map(taskHtml).join('');
  }

  async function recent({page = null, preserve = false, showDiagnostics = false} = {}) {
    if (!state.enabled) return;
    const entryPage = page ?? currentPage();
    if (!preserve) discard();
    const panel = view('recent',word('recent'),`<p class="muted" role="status">${esc(text('正在读取…','Loading…'))}</p>`);
    try {
      const [{problems, diagnostics = []}] = await Promise.all([call('recent'),refresh()]);
      if (!panel.isConnected) return;
      const issueList = issues => `<ul class="feedback-items">${issues.map(issue => `<li><button type="button" class="secondary feedback-item" data-feedback-issue="${esc(issue.id)}"><strong>${issue.unread ? '<span class="feedback-mark" aria-hidden="true"></span>' : ''}${esc(localized(issue))}</strong><small>${esc(reportTime(issue.updated_at))}${issue.summary.occurrences > 1 ? ' · ×'+issue.summary.occurrences : ''}</small></button></li>`).join('')}</ul>`;
      panel.innerHTML = `${issueList(problems)}
        ${problems.length ? '' : `<p class="muted">${esc(word('empty'))}</p>`}
        ${diagnostics.length ? `<details class="feedback-diagnostics"${showDiagnostics ? ' open' : ''}><summary>${esc(word('diagnostics'))}</summary>${issueList(diagnostics)}</details>` : ''}
        <div class="feedback-actions">${makeButton('direct','data-feedback-manual','primary')}${problems.length || diagnostics.length ? makeButton('clear','data-feedback-clear') : ''}</div>
        <section data-feedback-history><h3>${esc(text('发送记录','Delivery history'))}</h3><ul class="feedback-tasks"></ul></section>`;
      panel.querySelector('[data-feedback-manual]').onclick = () => startEditor(null,entryPage,() => recent({page:entryPage}));
      for (const button of panel.querySelectorAll('[data-feedback-issue]')) {
        button.onclick = () => openIssue(button.dataset.feedbackIssue,entryPage,() => recent({
          page:entryPage, showDiagnostics:Boolean(button.closest('.feedback-diagnostics')),
        }));
      }
      panel.querySelector('[data-feedback-clear]')?.addEventListener('click',async () => {
        try { await call('clear'); channel?.postMessage('changed'); await recent({page:entryPage}); }
        catch (error) { status(failure(error)); }
      });
      const history = panel.querySelector('[data-feedback-history]');
      renderHistory(history);
      history.onclick = async event => {
        const button = event.target.closest('[data-feedback-cancel],[data-feedback-check]');
        if (!button) return;
        button.disabled = true;
        try {
          const action = button.hasAttribute('data-feedback-cancel') ? 'cancel' : 'check';
          const result = await call(action,{draft:button.dataset.feedbackCancel || button.dataset.feedbackCheck});
          await refresh();
          if (panel.isConnected && result.state === 'pending') status(word('pending'));
        } catch (error) {
          await refresh().catch(() => {});
          if (panel.isConnected) status(failure(error));
        } finally { button.disabled = false; }
      };
    } catch (error) { if (panel.isConnected) panel.textContent = failure(error); }
  }

  function discard() {
    const previous = editor;
    editor = null;
    if (previous?.draft) void call('discard',{draft:previous.draft}).catch(() => {});
  }

  async function openIssue(id, page, back) {
    if (!state.enabled) return;
    try {
      const issue = await call('view',{issue:id});
      void refresh().catch(() => {});
      channel?.postMessage('changed');
      startEditor(issue,page,back);
    } catch (error) { notifications.show(failure(error),true); }
  }

  async function openReference(reference) {
    if (!state.enabled) return;
    try {
      const issue = await call('find',{reference});
      if (issue) return await openIssue(issue.id,'calls',() => recent({page:'calls'}));
      startEditor(null,'calls',() => recent({page:'calls'}));
      status(word('fallback'));
    } catch (error) { notifications.show(failure(error),true); }
  }

  function startEditor(issue, page = currentPage(), back = null) {
    if (!state.enabled) return;
    discard();
    editor = {
      issue, page, back, generation:state.participation_generation,
      category:issue ? 'problem' : 'feature', note:'', email:'',
      contact:false, includeSteps:!issue && steps.length > 0, steps:[...steps], screenshot:null, draft:null
    };
    renderEditor(editor);
  }

  function renderEditor(draft) {
    const hasSteps = !draft.issue && draft.steps.length > 0;
    const options = (choices, selected) => Object.entries(choices).map(([id,label]) => `<option value="${esc(id)}" ${id === selected ? 'selected' : ''}>${esc(label)}</option>`).join('');
    const panel = view('edit',word('title'),`
      ${draft.issue ? `<p><strong>${esc(localized(draft.issue))}</strong></p>` : ''}
      ${draft.issue?.summary.stage === 'refresh_after_reset' && draft.issue.summary.outcome === 'partial' ? `<p>${esc(word('refreshAfterReset'))}</p>` : ''}
      <div class="feedback-fields"><label>${esc(word('category'))}<select name="category">${options({problem:word('problem'),feature:word('feature'),other:word('other')},draft.category)}</select></label>
      <label>${esc(word('page'))}<select name="page">${options(pages(),draft.page)}</select></label></div>
      <label>${esc(word('note'))}<textarea rows="3" maxlength="4096" name="note" placeholder="${esc(word('noteHint'))}">${esc(draft.note)}</textarea></label>
      ${hasSteps ? `<label class="feedback-checkbox"><input type="checkbox" name="steps" ${draft.includeSteps ? 'checked' : ''}>${esc(word('includeSteps'))}</label><p class="muted">${esc(draft.steps.map(step => actionNames()[step]).join(' → '))}</p>` : ''}
      <div class="feedback-screenshot"><label>${esc(word('attachment'))}<input type="file" name="screenshot" accept="image/png,image/jpeg,image/webp"></label><p class="muted">${esc(word('attachHint'))}</p><div class="feedback-shot-preview"></div></div>
      <label class="feedback-checkbox"><input type="checkbox" name="contact" ${draft.contact ? 'checked' : ''}>${esc(word('contact'))}</label>
      <label data-feedback-email ${draft.contact ? '' : 'hidden'}>${esc(word('email'))}<input type="email" name="email" maxlength="254" value="${esc(draft.email)}" autocomplete="off"></label>
      <p class="muted">${esc(state.recipient ? word('receiver') + ': ' + word('maintainer') + ' · ' + word('privacy') : word('unavailable'))}</p>
      <div class="feedback-actions">${makeButton('preview','data-feedback-preview','primary')}</div>`,draft.back);
    const field = name => panel.querySelector(`[name="${name}"]`);
    function showShot() {
      const shot = panel.querySelector('.feedback-shot-preview');
      shot.replaceChildren();
      if (!draft.screenshot) return;
      const image = document.createElement('img');
      image.src = draft.screenshot; image.alt = word('attachment');
      const remove = document.createElement('button');
      remove.type = 'button'; remove.className = 'secondary'; remove.textContent = word('remove');
      remove.onclick = () => { draft.screenshot = null; field('screenshot').value = ''; showShot(); };
      shot.append(image,remove);
    }
    showShot();
    field('contact').onchange = () => { panel.querySelector('[data-feedback-email]').hidden = !field('contact').checked; };
    async function attach(file) {
      if (!file) return;
      try {
        const encoded = await prepareScreenshot(file);
        if (!panel.isConnected || editor !== draft) return;
        draft.screenshot = encoded;
        showShot();
      } catch (_) { if (panel.isConnected) status(word('screenshotError')); }
    }
    field('screenshot').onchange = () => void attach(field('screenshot').files[0]);
    panel.onpaste = event => {
      const image = Array.from(event.clipboardData?.files || []).find(file => ['image/png','image/jpeg','image/webp'].includes(file.type));
      if (!image) return;
      event.preventDefault(); void attach(image);
    };
    panel.querySelector('[data-feedback-preview]').onclick = async event => {
      const button = event.currentTarget;
      draft.category = field('category').value; draft.page = field('page').value;
      draft.note = field('note').value; draft.contact = field('contact').checked;
      draft.email = draft.contact ? field('email').value : '';
      draft.includeSteps = Boolean(field('steps')?.checked);
      if (draft.contact && (!draft.email || !field('email').checkValidity())) {
        field('email').required = true; field('email').reportValidity(); return;
      }
      button.disabled = true;
      try {
        const data = await call('prepare',{input:{issue:draft.issue?.id || null,participation_generation:draft.generation,category:draft.category,page:draft.page,
          viewport:[Math.min(window.innerWidth,65535),Math.min(window.innerHeight,65535)],
          steps:draft.includeSteps ? draft.steps : [],note:draft.note,email:draft.email || null,
          screenshot:draft.screenshot?.split(',')[1] || null}});
        if (!panel.isConnected || editor !== draft) { void call('discard',{draft:data.draft}).catch(() => {}); return; }
        draft.draft = data.draft; draft.report = data.report; draft.delivery = null;
        renderPreview(draft);
      } catch (error) { if (panel.isConnected) status(failure(error)); }
      finally { button.disabled = false; }
    };
  }

  async function prepareScreenshot(file) {
    if (file.size > 12*1024*1024) throw new Error('image too large');
    const bitmap = await createImageBitmap(file);
    try {
      const canvas = document.createElement('canvas'), context = canvas.getContext('2d');
      const size = Math.max(bitmap.width,bitmap.height);
      for (const edge of [1600,1200,900,650]) {
        const scale = Math.min(1,edge/size);
        canvas.width = Math.max(1,Math.round(bitmap.width*scale));
        canvas.height = Math.max(1,Math.round(bitmap.height*scale));
        context.drawImage(bitmap,0,0,canvas.width,canvas.height);
        const encoded = canvas.toDataURL('image/png');
        if (encoded.length < 1_700_000) return encoded;
      }
      throw new Error('image too large');
    } finally { bitmap.close(); }
  }

  function renderPreview(draft) {
    const result = draft.delivery, phase = result?.state;
    const canSend = state.recipient && !['pending','queued','sent'].includes(phase);
    const exhausted = phase === 'limited' ? result.reset_at : state.quota?.remaining === 0 ? state.quota.reset_at : null;
    const limit = exhausted > Date.now()/1000 ? exhausted : null;
    const destination = state.recipient ? `<p><strong>${esc(word('receiver'))}:</strong> ${esc(word('maintainer'))} · <small class="feedback-destination">${esc(state.recipient)}</small></p>` : `<p class="muted">${esc(word('unavailable'))}</p>`;
    const message = phase === 'sent' ? word('sent')+result.receipt.id : limit ? quotaMessage(limit)
      : phase === 'not_found' ? word('notFound') : word(phase || '');
    const back = () => {
      if (draft.draft) void call('discard',{draft:draft.draft}).catch(() => {});
      draft.draft = null; draft.delivery = null;
      renderEditor(draft);
    };
    const panel = view('preview',word('preview'),`
      ${draft.issue ? `<p><strong>${esc(localized(draft.issue))}</strong></p>` : ''}
      <p>${esc(word('category'))}: ${esc(word(draft.category))} · ${esc(pages()[draft.page])}</p>${destination}
      <details><summary>${esc(word('inspect'))}</summary><pre>${esc(JSON.stringify(draft.report,null,2))}</pre>
      ${draft.screenshot ? `<img class="feedback-image" src="${esc(draft.screenshot)}" alt="${esc(word('attachment'))}">` : ''}</details>
      <p class="muted">${esc(word('privacy'))}</p><p class="muted">${esc(word('allowance'))}</p>
      ${state.quota && !limit ? `<p class="muted">${esc(text(`今日剩余 ${state.quota.remaining} 次`,`${state.quota.remaining} remaining today`))}</p>` : ''}
      ${message ? `<p role="status">${esc(message)}</p>` : ''}
      <div class="feedback-actions">
        ${phase === 'sent' ? makeButton('done','data-feedback-done','primary') : ''}
        ${phase === 'pending' && state.recipient ? makeButton('check','data-feedback-command="check"','primary') : ''}
        ${phase === 'offline' ? makeButton('queue','data-feedback-command="queue"') : ''}
        ${phase === 'queued' ? makeButton('cancel','data-feedback-command="cancel"') : ''}
        ${canSend && !limit ? makeButton(phase === 'offline' || phase === 'not_found' ? 'retry' : 'send','data-feedback-command="send"','primary') : ''}
      </div>
      ${phase === 'sent' ? '' : `<details><summary>${esc(text('其他方式','Other options'))}</summary><div class="feedback-actions">${makeButton('export','data-feedback-export')}${makeButton('public','data-feedback-public')}</div></details>`}`,
      ['pending','queued','sent'].includes(phase) ? () => recent({page:draft.page}) : back);
    panel.querySelector('[data-feedback-done]')?.addEventListener('click',() => void recent({page:draft.page}));
    for (const button of panel.querySelectorAll('[data-feedback-command]')) {
      button.onclick = async () => {
        for (const control of panel.querySelectorAll('button')) control.disabled = true;
        try {
          const action = button.dataset.feedbackCommand;
          const result = await call(action,{draft:draft.draft});
          draft.delivery = action === 'cancel' ? null : result;
          await refresh().catch(() => {});
          if (panel.isConnected && editor === draft) renderPreview(draft);
        } catch (error) {
          await refresh().catch(() => {});
          if (panel.isConnected) status(failure(error));
        }
        finally { for (const control of panel.querySelectorAll('button')) control.disabled = false; }
      };
    }
    panel.querySelector('[data-feedback-export]')?.addEventListener('click',async () => {
      try {
        const {zip} = await call('export',{draft:draft.draft});
        if (!panel.isConnected) return;
        const url = URL.createObjectURL(new Blob([Uint8Array.from(atob(zip),character => character.charCodeAt(0))],{type:'application/zip'}));
        const link = document.createElement('a');
        link.href = url; link.download = 'emp-feedback.zip'; link.click();
        setTimeout(() => URL.revokeObjectURL(url),1000);
      } catch (error) { if (panel.isConnected) status(failure(error)); }
    });
    panel.querySelector('[data-feedback-public]')?.addEventListener('click',async () => {
      try {
        const {markdown} = await call('public',{draft:draft.draft,chinese:zh()});
        if (!panel.isConnected) return;
        const publicView = view('public',word('public'),`<p>${esc(word('publicInfo'))}</p><textarea rows="8" readonly aria-label="${esc(word('public'))}">${esc(markdown)}</textarea><div class="feedback-actions">${makeButton('copy','data-feedback-copy')}</div>`,() => renderPreview(draft));
        publicView.querySelector('[data-feedback-copy]').onclick = async () => {
          try { await navigator.clipboard.writeText(markdown); status(word('copied')); }
          catch (_) { publicView.querySelector('textarea').select(); }
        };
      } catch (error) { if (panel.isConnected) status(failure(error)); }
    });
  }

  function currentPage() {
    if ($('modal_backdrop').classList.contains('hidden')) return 'overview';
    const body = $('modal_body');
    if (body.querySelector('[data-settings-section], .settings-choices')) return 'settings';
    if (body.querySelector('[data-call-id]')) return 'calls';
    if (body.querySelector('#service_usage, [data-provider-balance]')) return 'services';
    if (body.querySelector('[data-account-details], .quota-stack')) return 'account';
    return 'other';
  }

  const tracked = [
    ['[data-icon="settings"],[data-settings-category]','open_settings'],['[data-ui-action="provider-details"]','open_services'],
    ['[data-ui-action="account-details"]','open_account'],['[data-ui-action="account-quota-history"],[data-ui-action="account-refresh"],#refresh_all','show_quota'],
    ['.usage-model > summary','expand_usage'],['[data-ui-action="period-preset"],[data-ui-action="period-apply"]','change_period'],
    ['#modules_open,[data-module-entry]','open_modules'],['[data-usage-action="calls"],[data-stats-view="calls"]','open_calls'],
    ['[data-icon="activity"]','open_statistics'],['#shadow_migration_open','open_migration'],['#check_update','check_updates']
  ];
  document.addEventListener('click',event => {
    const toggle = event.target.closest('[data-feedback-toggle]');
    if (toggle) {
      toggle.disabled = true;
      setEnabled(!state.enabled).catch(error => notifications.show(failure(error),true)).finally(() => { toggle.disabled = false; });
      return;
    }
    const shortcut = event.target.closest('[data-feedback-shortcut]');
    if (shortcut && state.enabled) {
      event.preventDefault();
      if (shortcut.dataset.feedbackIssue) void openIssue(shortcut.dataset.feedbackIssue,currentPage(),() => recent());
      else if (shortcut.dataset.feedbackReference) void openReference(shortcut.dataset.feedbackReference);
      return;
    }
    if (!state.enabled) return;
    const action = tracked.find(([selector]) => event.target.closest(selector))?.[1];
    if (action && steps.at(-1) !== action) steps = [...steps.slice(-5),action];
  },true);

  toolbar.onclick = () => void recent();
  channel?.addEventListener('message',() => void refresh().catch(() => {}));
  document.addEventListener('visibilitychange',() => {
    if (!document.hidden) void (visited ? refresh() : visit()).catch(() => {});
  });
  window.addEventListener('focus',() => void refresh().catch(() => {}));
  setInterval(() => { if (!document.hidden && visited) void refresh().catch(() => {}); },15_000);

  return {
    visit, refresh, toggleHtml, isEnabled:() => state.enabled, reportLabel:() => word('report'),
    render:() => apply({}),
    closed() { if (modal?.isConnected) discard(); },
    shortcut(id, reference = false) {
      if (!state.enabled || !id) return '';
      const field = reference ? 'reference' : 'issue';
      return makeButton('report',`data-feedback-shortcut data-feedback-${field}="${esc(id)}"`);
    },
    notificationAction(issue) {
      if (!issue || !state.enabled) return null;
      void refresh().catch(() => {});
      return {id:'feedback',label:word('report'),run:() => void openIssue(issue,currentPage(),() => recent())};
    }
  };
}
