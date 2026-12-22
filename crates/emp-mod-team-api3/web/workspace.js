function teamFailure(tr, error) {
  const code = error.payload?.error?.code;
  return ['workspace_join_pending', 'workspace_join_code_invalid', 'workspace_join_limited',
    'workspace_member_exists', 'workspace_discovery_unavailable', 'workspace_discovery_requires_https',
    'workspace_share_version_conflict','workspace_subscription_sign_in_required',
    'workspace_subscription_selection_required','workspace_subscription_selection_invalid',
    'workspace_only_native_subscription', 'workspace_handover_required',
    'workspace_handover_successor_required','workspace_backup_too_large',
    'workspace_login_failed','workspace_login_limited','workspace_join_rejected',
    'workspace_member_not_pending','workspace_member_pending','workspace_member_not_found','workspace_weekly_reset_not_configured'].includes(code)
    ? tr('modules.' + code) : error.message;
}

function createWorkspaceView({read, write, renderView, notice, element, tr, writeForGeneration, approveMember, recentlyAnswered}) {
  const periodPresetLabel = id => tr(({all:'core.all_history','1d':'core.last_day','7d':'core.last_7_days','30d':'core.last_30_days'})[id] || id);
  const subscriptionPlanLabel = value => {
    const normalized = value.trim().toLowerCase().replace(/[\s-]+/g,'_');
    const aliases = {pro_lite:'prolite',lite_pro:'prolite',pro_max:'promax',chatgpt_plus:'plus',chatgpt_pro:'pro',team:'business',enterprise:'business',edu:'business'};
    const key = 'plan.' + (aliases[normalized] || normalized);
    const label = tr(key);
    return label === key ? value.replace(/[_-]+/g,' ').replace(/\b\w/g, letter => letter.toUpperCase()) : label;
  };
  let current = {joined:false}, summaryTick, inviteTick, pendingTick;
  const title = () => tr('modules.team_workspace');
  let membersView = null;
  const roleName = role => ({
    member:tr('modules.member'),
    team_admin:tr('modules.team_administrator'),
    vps_admin:tr('modules.vps_administrator')
  })[role] || '';
  const roleIcons = {
    member:'<circle cx="12" cy="8" r="3.3"/><path d="M5 20v-1.4a5 5 0 0 1 5-5h4a5 5 0 0 1 5 5V20"/>',
    team_admin:'<path d="M12 3.5 4.5 6v5c0 4.6 3.1 7.3 7.5 9.5 4.4-2.2 7.5-4.9 7.5-9.5V6L12 3.5Z"/><path d="m8.8 11.9 2.1 2.1 4.3-4.3"/>',
    vps_admin:'<rect x="4" y="5" width="16" height="5.5" rx="1.6"/><rect x="4" y="13.5" width="16" height="5.5" rx="1.6"/><path d="M7.5 7.75h.5m-.5 8.5h.5m7-8.5h2m-2 8.5h2"/>'
  };
  const roleSvg = role => `<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.65" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">${roleIcons[role] || ''}</svg>`;
  const roleBadge = role => `<span class="team-role-icon team-role-${escapeHtml(role)}" role="img" aria-label="${escapeHtml(roleName(role))}" title="${escapeHtml(roleName(role))}">${roleSvg(role)}</span>`;
  const action = (name, body) => teamReads.has(name) ? read(name,body) : write(name,body);
  const failure = error => teamFailure(tr, error);
  const showError = (owner, error) => { if (owner.isConnected && error.name !== 'AbortError') element('modal_status').textContent = failure(error); };
  const locale = () => document.documentElement.lang;
  const finite = value => Number.isFinite(value) ? value : null;
  const money = (nanos, currency = true) => finite(nanos) == null ? '—' : new Intl.NumberFormat(locale(), {
    style:currency ? 'currency' : 'decimal',currency:'USD',minimumFractionDigits:2,maximumFractionDigits:2
  }).format(nanos / 1e9);
  const budgetDisplay = (nanos, format = money) => finite(nanos) == null ? `<span class="team-unlimited" role="img" aria-label="${escapeHtml(tr('modules.no_daily_limit'))}" title="${escapeHtml(tr('modules.no_daily_limit'))}">∞</span>` : escapeHtml(format(nanos));
  const dashboardMoney = nanos => money(nanos,false);
  const spendLimit = (row, limit) => `${escapeHtml(dashboardMoney(spend(row)))} / ${budgetDisplay(limit,dashboardMoney)}`;
  const number = value => Number.isFinite(value) ? value.toLocaleString(locale()) : '—';
  const weeklyResetDefault = (save = write) => save('weekly_budget', {
    action:'initialize',timezone:Intl.DateTimeFormat().resolvedOptions().timeZone
  });
  const weekday = value => new Intl.DateTimeFormat(locale(),{weekday:'long',timeZone:'UTC'})
    .format(Date.UTC(1970,0,4 + value));
  const hour = value => `${String(value).padStart(2,'0')}:00`;
  const utcOffset = (timeZone, at = Date.now()) => new Intl.DateTimeFormat('en-US',{timeZone,timeZoneName:'shortOffset'})
    .formatToParts(at).find(part => part.type === 'timeZoneName').value.replace('GMT','UTC');
  const periods = ['today','1d','7d','30d','lifetime'];
  const periodLabel = id => id === 'lifetime' ? periodPresetLabel('all') : id === 'today' ? tr('modules.today_utc') : periodPresetLabel(id);
  const periodBar = (period, options = periods) => `<div class="period-presets" role="group" aria-label="${escapeHtml(tr('core.period'))}">${options.map(id =>
    `<button class="secondary ${id === period ? 'active' : ''}" type="button" data-team-period="${id}" aria-pressed="${id === period}">${escapeHtml(periodLabel(id))}</button>`).join('')}</div>`;
  const pressPeriod = (buttons, period) => buttons.forEach(button => {
    const active = button.dataset.teamPeriod === period;
    button.classList.toggle('active',active);
    button.setAttribute('aria-pressed',String(active));
  });
  const scope = () => current.identity?.member;
  const date = seconds => finite(seconds) == null ? '—' : new Date((seconds - 8 * 3600) * 1000).toISOString().slice(0,10);
  const compact = row => formatTeamTokens(teamTokenTotal(row)).html;
  const spend = row => finite(row?.spend_nanos) ?? (row?.requests === 0 ? 0 : null);
  const compactSpend = row => escapeHtml(money(spend(row)));
  const subscriptionHead = last => `<div class="team-subscription-head"><span>${tr('modules.subscription_column')}</span><span>${tr('modules.subscription_usage')} ${shadowHelp(tr('modules.subscription_usage_help'))}</span><span>${tr(last)}</span></div>`;
  const planTag = plan => plan ? `<span class="team-plan">${escapeHtml(subscriptionPlanLabel(plan))}</span>` : '';
  const profiles = createTeamProfiles({
    action, tr, scope, periodBar, pressPeriod, money, roleName, roleBadge, date, compact,
    compactSpend, planTag, failure, subscriptionHead, element, escapeHtml,
    open: (title, html, navigation) => renderView(title,html,'',null,navigation)
  });
  const summaryCell = (label, value) => `<div><dt>${tr(label)}</dt><dd>${value}</dd></div>`;

  function load(status) {
    current = status;
    open();
  }

  function open(back) {
    if (!current.joined) return pendingAccount ? pending(back, pendingAccount) : join(back, current.sign_in_required || current.recovery_required);
    remember(current.base, current.identity?.workspace?.name);
    const member = scope();
    const workspace = current.identity.workspace.name;
    const loginInfo = JSON.stringify({workspace,base:current.base,name:member.name});
    const manage = member.role !== 'member';
    const vps = member.role === 'vps_admin';
    const button = (attributes, label, hint = '') => {
      const html = `<button type="button" class="secondary" ${attributes} ${hint ? 'disabled' : ''}>${escapeHtml(tr(label))}</button>`;
      return hint ? `<span class="team-disabled-hint" title="${escapeHtml(hint)}">${html}</span>` : html;
    };
    const actions = manage ? [button('data-team-choice="manage"','modules.manage')] : [button('data-team-subscriptions','modules.workspace_subscriptions')];
    if (vps) actions.push(button('data-team-backup','modules.backup'));
    else actions.push(
      button('data-team-choice="publish"','modules.upload',member.publish ? '' : tr('modules.upload_requires_permission')),
      button('data-team-choice="sync"','modules.sync',member.sync ? '' : tr('modules.sync_requires_permission')));
    actions.push(button('data-team-copy-login data-icon="copy"','modules.copy_team_login'),
      `<button type="button" class="danger team-leave" data-team-leave>${escapeHtml(tr('modules.sign_out'))}</button>`);
    renderView(title(), `<div id="team_home">
      <div class="team-overview-row">
        <div class="team-identity">
          <span class="team-role-icon team-role-${escapeHtml(member.role)}" aria-hidden="true">${roleSvg(member.role)}</span>
          <div><h3>${escapeHtml(member.nickname || member.name)}</h3><div class="setting-help">${roleName(member.role)}</div></div>
          <dl class="team-meta">
            <div><dt>${tr('modules.workspace_name')}</dt><dd>${escapeHtml(workspace)}</dd></div>
            <div><dt>${tr('modules.workspace_created')}</dt><dd data-team-created>—</dd></div>
            <div><dt>${tr('modules.joined_at')}</dt><dd data-team-joined>—</dd></div>
          </dl>
        </div>
        <div class="team-overview-actions">${actions.join('')}</div>
      </div>
      <section class="team-card team-home-usage" aria-labelledby="team_usage_title">
        <div class="team-card-heading">
          <h3 id="team_usage_title">${tr(manage ? 'modules.team_usage' : 'modules.my_usage')}</h3>
          <div class="team-card-actions">
            <button type="button" class="secondary" data-icon="user" data-team-profiles>${tr('modules.member_profiles')}</button>
            <button type="button" class="secondary team-usage-toggle" data-team-usage-toggle data-icon="chevron-right" aria-expanded="false" aria-controls="team_usage_detail" title="${escapeHtml(tr('modules.expand_usage'))}" aria-label="${escapeHtml(tr('modules.expand_usage'))}"></button>
          </div>
        </div>
        <dl class="team-usage-summary" aria-busy="true">
          ${summaryCell(manage ? 'modules.team_member_count' : 'modules.today_spend_limit',manage ? '<span data-team-member-count>—</span>' : '<span data-team-today>—</span>')}
          ${summaryCell('modules.today_tokens','<span data-team-today-tokens>—</span>')}
          ${summaryCell('modules.lifetime_tokens','<span data-team-lifetime-tokens>—</span>')}
          ${summaryCell('modules.lifetime_spend','<span data-team-lifetime-usd>—</span>')}
        </dl>
        ${manage ? `<div class="team-usage-mine"><h4>${tr('modules.my_usage')}</h4><dl class="team-usage-summary" data-team-mine aria-busy="true">
          ${summaryCell('modules.today_spend_limit','<span data-team-mine-today>—</span>')}
          ${summaryCell('modules.today_tokens','<span data-team-mine-today-tokens>—</span>')}
          ${summaryCell('modules.lifetime_tokens','<span data-team-mine-lifetime-tokens>—</span>')}
          ${summaryCell('modules.lifetime_spend','<span data-team-mine-lifetime-usd>—</span>')}
        </dl></div>` : ''}
        <div class="team-weekly-usage" data-team-weekly hidden>
          <span class="team-weekly-next" data-team-weekly-next></span>
        </div>
        <div id="team_usage_detail" class="team-usage-detail" hidden><div class="team-usage-toolbar">${periodBar('today')}${manage ? `<div class="period-presets team-usage-scope" role="group" aria-label="${escapeHtml(tr('modules.usage_scope'))}"><button class="secondary active" type="button" data-team-scope="team" aria-pressed="true">${escapeHtml(tr('modules.scope_team'))}</button><button class="secondary" type="button" data-team-scope="mine" aria-pressed="false">${escapeHtml(tr('modules.scope_mine'))}</button></div>` : ''}</div><div data-team-breakdown aria-live="polite"></div></div>
      </section>
    </div>`, '', null, {back,help:tr('modules.budget_mode_help')});
    const home = () => open(back);
    const view = element('team_home');
    view.querySelector('[data-team-copy-login]').onclick = async () => {
      try {
        await navigator.clipboard.writeText(loginInfo);
        if (view.isConnected) notice(tr('modules.team_login_copied'));
      } catch (error) {
        showError(view,error);
      }
    };
    view.querySelector('[data-team-leave]').onclick = () => confirmLeave(home,false,async () => {
      current = await action('logout');
      if (element('team_leave_confirm')) join(back,true);
    });
    bindUsageDetails(view,member);
    view.querySelector('[data-team-profiles]').onclick = () => profiles.directory(home);
    if (vps) {
      view.querySelector('[data-team-backup]').onclick = event => downloadBackup(event.currentTarget);
    } else {
      view.querySelector('[data-team-choice=publish]').onclick = () => publish(home);
      view.querySelector('[data-team-choice=sync]').onclick = event => sync(event.currentTarget);
    }
    if (manage) view.querySelector('[data-team-choice=manage]').onclick = () => openManagement(home);
    else view.querySelector('[data-team-subscriptions]').onclick = () => profiles.subscriptions(home);
    action('refresh_status').then(result => {
      const prior = scope();
      current = result;
      if (!current.joined) {
        if (view.isConnected) join(back, current.sign_in_required || current.recovery_required);
        return;
      }
      if (prior.role !== scope().role || prior.publish !== scope().publish || prior.sync !== scope().sync) {
        if (view.isConnected) home();
      }
    }).catch(error => {
      if (!view.isConnected) return;
      if (identityLost(error)) {
        current = {joined:false,base:current.base,sign_in_required:true};
        join(back, true);
      } else showError(view,error);
    });
    const refreshSummary = async () => {
      if (!view.isConnected) return;
      if (!document.hidden) await loadSummary(view,member);
      if (view.isConnected) summaryTick = setTimeout(refreshSummary,15000);
    };
    void refreshSummary();
  }

  async function loadSummary(view, member) {
    try {
      let summary = await action('overview');
      if (view.isConnected && member.role !== 'member' && summary.weekly_reset === null) {
        await weeklyResetDefault();
        summary = await action('overview');
      }
      const {joined_at,created_at,members,budget_nanos,today,lifetime,weekly_budget} = summary;
      if (!view.isConnected) return;
      const activeWeek = weekly_budget;
      const renderBudget = (target, day) => {
        target.parentElement.previousElementSibling.textContent = tr(activeWeek ? 'modules.weekly_usd_usage' : 'modules.today_spend_limit');
        target.innerHTML = activeWeek ? `${escapeHtml(money(activeWeek.used,false))} / ${budgetDisplay(activeWeek.limit,dashboardMoney)}` : spendLimit(day,budget_nanos);
      };
      view.querySelector('[data-team-created]').textContent = date(created_at);
      view.querySelector('[data-team-joined]').textContent = date(joined_at);
      if (member.role === 'member') {
        renderBudget(view.querySelector('[data-team-today]'),today);
      } else view.querySelector('[data-team-member-count]').textContent = number(members);
      view.querySelector('[data-team-today-tokens]').innerHTML = compact(today);
      view.querySelector('[data-team-lifetime-tokens]').innerHTML = compact(lifetime);
      view.querySelector('[data-team-lifetime-usd]').innerHTML = compactSpend(lifetime);
      const weekly = view.querySelector('[data-team-weekly]');
      weekly.hidden = !activeWeek;
      if (!weekly.hidden) {
        const {reset,reset_at} = activeWeek;
        const instant = reset_at * 1000;
        const when = new Intl.DateTimeFormat(locale(),{
          timeZone:reset.timezone,weekday:'short',hour:'numeric',minute:'2-digit',hourCycle:'h23'
        }).format(instant);
        weekly.querySelector('[data-team-weekly-next]').textContent =
          tr('modules.weekly_reset_at',{when:`${when} (${utcOffset(reset.timezone,instant)})`});
      }

      if (member.role !== 'member') {
        let mine = summary.mine;
        if (!mine) {
          const own = async period => (await action('usage',{period})).rows.find(row => row.member === member.id) || idle;
          const [today, lifetime] = await Promise.all([own('today'), own('lifetime')]);
          if (!view.isConnected) return;
          mine = {today,lifetime};
        }
        renderBudget(view.querySelector('[data-team-mine-today]'),mine.today);
        view.querySelector('[data-team-mine-today-tokens]').innerHTML = compact(mine.today);
        view.querySelector('[data-team-mine-lifetime-tokens]').innerHTML = compact(mine.lifetime);
        view.querySelector('[data-team-mine-lifetime-usd]').innerHTML = compactSpend(mine.lifetime);
      }
    } catch (error) {
      showError(view,error);
    } finally {
      view.querySelectorAll('.team-usage-summary').forEach(list => list.removeAttribute('aria-busy'));
    }
  }

  const idle = {requests:0,input_tokens:0,output_tokens:0,spend_nanos:0,models:[]};
  function usageFor(rows, member, only = false) {
    if (member.role === 'member' || only) return rows.find(row => row.member === member.id) || idle;
    const totals = {member:'workspace',models:[]};
    const models = new Map();
    const fields = ['input_tokens','output_tokens','spend_nanos'];
    const add = (target, values) => {
      for (const key of fields) if (Number.isFinite(values[key])) target[key] = (target[key] ?? 0) + values[key];
    };
    for (const row of rows) {
      add(totals,row);
      for (const model of row.models) {
        if (!models.has(model.model)) models.set(model.model,{model:model.model});
        add(models.get(model.model),model);
      }
    }
    totals.models = [...models.values()];
    return totals;
  }

  function bindUsageDetails(view, member) {
    const button = view.querySelector('[data-team-usage-toggle]');
    const detail = element('team_usage_detail');
    const data = detail.querySelector('[data-team-breakdown]');
    const filters = [...detail.querySelectorAll('[data-team-period]')];
    const scopes = [...detail.querySelectorAll('[data-team-scope]')];
    let selected = 'today', mineOnly = false, generation = 0;
    scopes.forEach(control => control.onclick = () => {
      mineOnly = control.dataset.teamScope === 'mine';
      scopes.forEach(other => { const on = other === control; other.classList.toggle('active',on); other.setAttribute('aria-pressed',String(on)); });
      void load(selected);
    });
    async function load(period) {
      const request = ++generation;
      selected = period;
      pressPeriod(filters,period);
      data.textContent = tr('modules.loading');
      try {
        const report = await action('usage',{period});
        if (!data.isConnected || request !== generation) return;
        const row = usageFor(report.rows,member,mineOnly);
        data.innerHTML = row?.models.length ? modelUsage(row) : escapeHtml(tr('modules.no_usage'));
      } catch (error) {
        if (data.isConnected && request === generation) data.textContent = failure(error);
      }
    }
    filters.forEach(control => control.onclick = () => load(control.dataset.teamPeriod));
    button.onclick = () => {
      detail.hidden = !detail.hidden;
      button.setAttribute('aria-expanded',String(!detail.hidden));
      button.ariaLabel = button.title = tr(detail.hidden ? 'modules.expand_usage' : 'modules.collapse_usage');
      if (!detail.hidden) void load(selected);
    };
    view.querySelector('#team_usage_title').onclick = () => button.click();
  }

  async function downloadBackup(button) {
    button.disabled = true;
    try {
      const backup = await action('backup');
      const url = URL.createObjectURL(new Blob([JSON.stringify(backup)],{type:'application/json'}));
      const link = document.createElement('a');
      link.href = url;
      link.download = 'EMP-team-' + new Date().toISOString().slice(0,10) + '.empteam';
      link.click();
      setTimeout(() => URL.revokeObjectURL(url),1000);
    } catch (error) {
      showError(button,error);
    } finally {
      button.disabled = false;
    }
  }

  async function confirmLeave(home, manage, leave) {
    const select = manage ? `<div class="team-handover"><label for="team_successor">${tr('modules.workspace_successor')}</label><select id="team_successor" disabled></select></div>` : '';
    const title = manage ? 'modules.workspace_handover' : 'modules.sign_out';
    renderView(tr(title), `<div id="team_leave_confirm"><p>${tr(manage ? 'modules.workspace_handover_required' : 'modules.leave_removes_credentials')}</p>${select}</div>`, tr(title), async () => {
      const successor = manage ? element('team_successor').value : '';
      if (manage && !successor) return;
      await leave(successor);
    }, {back:home,tone:'danger'});
    if (!manage) return;
    const input = element('team_successor');
    const submit = element('modal_submit');
    submit.disabled = true;
    try {
      const {members} = await action('list_members');
      if (!input.isConnected) return;
      const eligible = members.filter(member => member.role === 'member' && member.enabled && !member.pending);
      input.add(new Option(tr(eligible.length ? 'modules.choose_successor' : 'modules.no_successor'), ''));
      for (const member of eligible) input.add(new Option(member.nickname || member.name,member.id));
      input.disabled = !eligible.length;
      input.onchange = () => {submit.disabled = !input.value;};
    } catch (error) {
      showError(input,error);
    }
  }

  const rememberKey = 'emp.team.workspace';
  const remembered = () => { try { return JSON.parse(localStorage.getItem(rememberKey)) || {}; } catch { return {}; } };
  const remember = (base, name) => {
    if (!base) return;
    const prior = remembered();
    try { localStorage.setItem(rememberKey, JSON.stringify({base, name:name || (prior.base === base ? prior.name : '')})); } catch {}
  };
  const parseInvitation = text => {
    const code = text.match(/(?<!\d)\d{7}(?!\d)/)?.[0];
    const base = text.match(/https?:\/\/[^\s，。、」”)]+/)?.[0];
    const name = text.match(/[「“]([^」”]{1,80})[」”]/)?.[1];
    return {code, base, name};
  };

  function parseLoginInfo(text) {
    try {
      const {workspace,base,name} = JSON.parse(text);
      if (typeof workspace !== 'string' || typeof base !== 'string' || typeof name !== 'string' ||
          !/^[a-zA-Z0-9_.@-]{1,64}$/.test(name)) return null;
      const url = new URL(base.includes('://') ? base : 'https://' + base);
      const local = url.protocol === 'http:' && ['127.0.0.1','[::1]'].includes(url.hostname);
      if ((!local && url.protocol !== 'https:') || url.href !== url.origin + '/') return null;
      return {name,base:url.origin,workspace};
    } catch {
      return null;
    }
  }

  function join(back, signingIn = false, preset = {}) {
    stopPending();
    const saved = remembered();
    const known = preset.base || current.base || saved.base || '';
    const knownName = preset.workspace || (known === saved.base ? saved.name : '') || current.identity?.workspace?.name || '';
    const field = (id, label, input, help = '') => `<div class="team-field"><div class="team-field-label"><label for="${id}">${label}</label>${help ? shadowHelp(help) : ''}</div>${input}</div>`;
    const iconButton = (id, icon, label, extra = '') => `<button type="button" class="secondary team-icon-button" id="${id}" data-icon="${icon}" title="${escapeHtml(label)}" aria-label="${escapeHtml(label)}" ${extra}></button>`;
    renderView(tr(signingIn ? 'modules.sign_in' : 'modules.join_workspace'), `<form id="team_login" class="team-form" novalidate>
      ${current.recovery_required ? `<p class="setting-help">${tr('modules.recover_team_services')}</p>`
        : current.sign_in_required ? `<p class="setting-help">${tr('modules.team_sign_in_required')}</p>` : ''}
      <div class="team-origin">
        <div class="team-origin-head"><span>${tr('modules.workspace')}</span>
          <span class="team-origin-tools">${iconButton('team_discover','refresh',tr('modules.find_nearby_workspace'))}${iconButton('team_origin_settings','settings',tr('modules.enter_address'),'aria-expanded="false" aria-controls="team_base_field"')}</span></div>
        <div id="team_nearby" class="team-origin-choices"></div>
        <p id="team_origin_status" class="team-origin-status" role="status" aria-live="polite"></p>
        <div id="team_base_field" class="team-base-field" hidden>
          <div class="team-field-label"><label for="team_base">${tr('modules.workspace_url')}</label>${shadowHelp(tr('modules.workspace_url_help'))}</div>
          <input id="team_base" type="url" inputmode="url" placeholder="https://workspace.example.org" value="${escapeHtml(known)}" required>
        </div>
      </div>
      ${signingIn ? '' : `<div class="team-form-pair">
        ${field('team_join_code',tr('modules.join_code'),'<input id="team_join_code" class="team-code-input" inputmode="numeric" pattern="[0-9]{7}" maxlength="7" autocomplete="one-time-code" placeholder="0000000" required>',tr('modules.join_code_help'))}
        ${field('team_nickname',tr('modules.nickname'),'<input id="team_nickname" autocomplete="nickname" maxlength="48" required>',tr('modules.nickname_help'))}
      </div>`}
      <div class="team-form-pair">
        ${field('team_name',tr('modules.username'),`<input id="team_name" autocomplete="username" value="${escapeHtml(preset.name || '')}" maxlength="64" required>`, signingIn ? tr('modules.paste_team_login_at_username') : '')}
        ${field('team_password',tr(signingIn ? 'modules.password' : 'modules.set_password'),
          signingIn ? '<input id="team_password" type="password" autocomplete="current-password" required>' : '<input id="team_password" type="password" minlength="12" maxlength="256" autocomplete="new-password" required>',
          signingIn ? '' : tr('modules.password_help'))}
      </div>
      <p class="setting-help">${tr('modules.team_sign_in_validity')}</p>
      <p class="team-form-switch">${tr(signingIn ? 'modules.no_account_yet' : 'modules.already_member')}<button type="button" id="team_switch_entry">${tr(signingIn ? 'modules.join_workspace' : 'modules.sign_in')}</button></p>
      <button type="submit" hidden></button>
    </form>`, tr(signingIn ? 'modules.sign_in' : 'modules.request_to_join'), async () => {
      const form = element('team_login');
      const invalid = [...form.querySelectorAll('input')].find(input => !input.checkValidity());
      if (invalid) {
        if (invalid.id === 'team_base') manual(true);
        invalid.reportValidity();
        return;
      }
      const account = {base:element('team_base').value.trim(),name:element('team_name').value.trim(),password:element('team_password').value};
      const nickname = signingIn ? preset.nickname : element('team_nickname').value.trim();
      const workspace = selectedName();
      try {
        if (signingIn) {
          current = await action('login', account);
          remember(account.base, current.identity?.workspace?.name || workspace);
          if (form.isConnected) open(back);
        } else {
          await action('join', {...account,nickname,code:element('team_join_code').value});
          remember(account.base, workspace);
          if (form.isConnected) pending(back, {...account,nickname,workspace});
        }
      } catch (error) {
        if (!form.isConnected) return;
        if (signingIn && error.payload?.error?.code === 'workspace_join_pending') return pending(back, {...account,nickname,workspace});
        element('modal_status').textContent = failure(error);
      }
    }, {back});
    const form = element('team_login');
    const input = element('team_base');
    const baseField = element('team_base_field');
    const choices = element('team_nearby');
    const status = element('team_origin_status');
    const discoverButton = element('team_discover');
    const settingsButton = element('team_origin_settings');
    let originSelection = 0;
    form.onsubmit = event => { event.preventDefault(); element('modal_submit').click(); };
    element('team_switch_entry').onclick = () => join(back, !signingIn, {base:input.value.trim(),workspace:selectedName(),name:element('team_name').value.trim()});
    function selectedName() {
      return choices.querySelector('[data-team-origin][aria-pressed=true]')?.dataset.teamName || '';
    }
    function manual(open) {
      baseField.hidden = !open;
      settingsButton.setAttribute('aria-expanded',String(open));
      if (open) status.textContent = '';
    }
    function render(workspaces, selected) {
      choices.innerHTML = workspaces.map(({name,base,source}) => `<button type="button" class="team-origin-choice" data-team-origin="${escapeHtml(base)}" data-team-name="${escapeHtml(name || '')}" aria-pressed="${base === selected}" title="${escapeHtml(base)}">
        <strong>${escapeHtml(name || tr('modules.workspace_unnamed'))}</strong><small>${source === 'login' ? escapeHtml(base) : tr('modules.workspace_source_' + source)}</small></button>`).join('');
      choices.querySelectorAll('[data-team-origin]').forEach(choice => choice.onclick = () => {
        choose(choice.dataset.teamOrigin);
        (signingIn ? element('team_name') : element('team_join_code')).focus();
      });
    }

    function missing() {
      status.innerHTML = `<span>${tr('modules.no_nearby_workspace')}</span>${shadowHelp(tr('modules.no_nearby_workspace_auto'))}`;
    }
    function choose(origin) {
      originSelection++;
      input.value = origin;
      choices.querySelectorAll('[data-team-origin]').forEach(choice => choice.setAttribute('aria-pressed',String(choice.dataset.teamOrigin === origin)));
      status.textContent = '';
    }
    async function discover(automatic) {
      const selection = originSelection;
      status.dataset.busy = '';
      status.textContent = tr('modules.searching_nearby');
      discoverButton.disabled = true;
      try {
        const {workspaces} = await action('discover');
        if (!form.isConnected || selection !== originSelection) return;
        if (!workspaces.length) {
          if (!choices.children.length) missing();
          else if (automatic) status.textContent = ''; else missing();
          return;
        }
        const keep = [...choices.querySelectorAll('[data-team-origin]')].map(choice => ({base:choice.dataset.teamOrigin,name:choice.dataset.teamName,source:'saved'}))
          .filter(item => !workspaces.some(found => found.base === item.base));
        render([...workspaces.map(item => ({...item,source:'nearby'})),...keep], input.value.trim());
        if (!automatic || !input.value.trim()) choose(workspaces[0].base);
        status.textContent = '';
      } catch (error) {
        if (!form.isConnected || selection !== originSelection) return;
        if (choices.children.length && automatic) status.textContent = ''; else if (automatic) missing(); else status.textContent = failure(error);
      } finally {
        delete status.dataset.busy;
        discoverButton.disabled = false;
      }
    }
    discoverButton.onclick = () => discover(false);
    settingsButton.onclick = () => {
      const open = baseField.hidden;
      manual(open);
      if (open) input.focus();
    };
    input.oninput = () => {
      originSelection++;
      status.textContent = '';
      choices.querySelectorAll('[data-team-origin]').forEach(choice => choice.setAttribute('aria-pressed',String(choice.dataset.teamOrigin === input.value.trim())));
    };
    if (signingIn) element('team_name').onpaste = event => {
      const info = parseLoginInfo(event.clipboardData?.getData('text/plain') || '');
      if (!info) return;
      event.preventDefault();
      delete status.dataset.busy;
      element('modal_status').textContent = '';
      render([{base:info.base,name:info.workspace,source:'login'}], info.base);
      choose(info.base);
      manual(false);
      element('team_name').value = info.name;
      const password = element('team_password');
      password.value = '';
      password.focus();
    };
    const code = element('team_join_code');
    if (code) code.onpaste = event => {
      const invitation = parseInvitation(event.clipboardData?.getData('text') || '');
      if (!invitation.code && !invitation.base) return;
      event.preventDefault();
      if (invitation.code) code.value = invitation.code;
      if (invitation.base) {
        render([{base:invitation.base,name:invitation.name,source:'invite'}], invitation.base);
        choose(invitation.base);
        manual(false);
      }
      element('team_nickname').focus();
    };
    if (known) {
      render([{base:known,name:knownName,source:'saved'}], known);
      if (!signingIn) void discover(true);
    } else void discover(true);
    (signingIn ? element('team_name') : code).focus({preventScroll:true});
  }

  function pending(back, account) {
    pendingAccount = account;
    const signIn = () => {
      pendingAccount = undefined;
      join(back, true, {base:account.base,workspace:account.workspace,name:account.name,nickname:account.nickname});
    };
    renderView(tr('modules.join_workspace'), `<div id="team_pending" class="team-pending" role="status">
      <span class="team-pending-spinner" aria-hidden="true"></span>
      <h3>${tr('modules.waiting_for_approval')}</h3>
      <p>${tr('modules.waiting_for_approval_detail',{name:`<span class="team-pending-name">${escapeHtml(account.nickname || account.name)}</span>`})}</p>
      <p class="setting-help">${tr('modules.waiting_auto_sign_in')}</p>
      <p class="team-form-switch"><button type="button" id="team_pending_cancel">${tr('modules.cancel_waiting')}</button></p>
    </div>`, '', null, {back});
    const view = element('team_pending');
    element('team_pending_cancel').onclick = signIn;
    const poll = async () => {
      if (!view.isConnected) return;
      try {
        const signedIn = await writeForGeneration('login', account);
        if (!view.isConnected) return;
        current = signedIn;
        open(back);
        notice(tr('modules.join_approved'));
      } catch (error) {
        if (!view.isConnected) return;
        const code = error.payload?.error?.code;
        if (code === 'workspace_join_pending' || code === 'workspace_login_limited' || !error.status || error.status >= 500) {
          pendingTick = setTimeout(poll, 5000);
        } else if (code === 'workspace_join_rejected') {
          pendingAccount = undefined;
          join(back, false, {base:account.base,workspace:account.workspace,name:account.name,nickname:account.nickname});
          notice(failure(error), true);
        } else {
          signIn();
          element('modal_status').textContent = failure(error);
        }
      }
    };
    pendingTick = setTimeout(poll, 4000);
  }

  function stopPending() {
    clearTimeout(pendingTick);
  }

  async function publish(home) {
    let source;
    renderView(tr('modules.upload_a_service'), `<div id="team_upload_form" class="team-form">
      <p class="setting-help">${tr('modules.working')}</p></div>`, tr('modules.upload'), async () => {
        const form = element('team_upload_form');
        const selected = form.querySelector('#team_upload_subscription')?.value || source?.id;
        try {
          const result = await action('publish', selected ? {account_id:selected} : {});
          if (form.isConnected) {
            home();
            notice(tr(result.review_required === false ? 'modules.share_refreshed' : 'modules.uploaded_for_review'));
          }
        } catch (error) {
          showError(form,error);
        }
      }, {back:home});
    const form = element('team_upload_form');
    const submit = element('modal_submit');
    submit.disabled = true;
    try {
      const details = await read('publish_source');
      if (!form.isConnected) return;
      source = details.source;
      if (source) {
        form.innerHTML = `<div class="team-upload"><span class="team-role-icon" aria-hidden="true">${roleSvg('member')}</span>
          <div><strong>${escapeHtml(source.name)}</strong> ${planTag(source.plan)} ${shadowHelp(tr('modules.authorized_teammates_can_sync_native'))}</div></div>`;
        submit.disabled = false;
      } else if (details.choices?.length) {
        form.innerHTML = `<label for="team_upload_subscription">${tr('modules.upload_choose_subscription')}</label>
          <select id="team_upload_subscription" required>
            <option value="">${tr('modules.upload_select_subscription')}</option>
            ${details.choices.map(account => `<option value="${escapeHtml(account.id)}">${escapeHtml(account.name)}${account.plan ? ` · ${escapeHtml(subscriptionPlanLabel(account.plan))}` : ''}</option>`).join('')}
          </select>`;
        const select = form.querySelector('select');
        select.onchange = () => { submit.disabled = !select.value; };
      } else {
        form.innerHTML = `<p class="team-form-warning">${tr('modules.workspace_subscription_sign_in_required')}</p>`;
      }
    } catch (error) {
      if (!form.isConnected) return;
      form.replaceChildren();
      showError(form,error);
    }
  }

  async function sync(button) {
    const label = button.textContent;
    button.disabled = true;
    button.textContent = tr('modules.working');
    element('modal_status').textContent = '';
    try {
      const result = await writeForGeneration('sync');
      const details = [];
      if (result.synced > 0) details.push(tr('modules.synced_count',{count:number(result.synced)}));
      for (const [field,key] of [['removed','sync_removed'], ['expired','sync_expired'],
        ['invalid','sync_invalid'], ['conflicts','sync_conflicts']]) {
        if (result[field] > 0) details.push(tr('modules.' + key,{count:number(result[field])}));
      }
      notice(details.join(' ') || tr('modules.synced_count.zero'));
    } catch (error) {
      if (error.name === 'AbortError') return;
      const code = error.payload?.error?.code;
      const key = {workspace_timeout:'sync_connection',workspace_connection_failed:'sync_connection',
        workspace_login_required:'sync_sign_in',workspace_authentication_required:'sync_sign_in',
        workspace_permission_required:'sync_permission',invalid_workspace_reply:'sync_snapshot',
        workspace_share_unavailable:'sync_snapshot'}[code];
      notice(key ? tr('modules.' + key) : failure(error), true);
    } finally {
      button.textContent = label;
      button.disabled = false;
    }
  }

  function tokenDetails(row) {
    const total = formatTeamTokens(teamTokenTotal(row));
    const cost = ` / ${compactSpend(row)}`;
    if (!row?.models?.length) return total.html + cost;
    const id = escapeHtml('team_models_' + row.member);
    const text = `${formatTeamTokens(row.input_tokens).text} / ${formatTeamTokens(row.output_tokens).text}`;
    return `<button type="button" class="secondary team-token-detail" data-shadow-help="" data-shadow-help-template="${id}" aria-label="${escapeHtml(tr('modules.view_model_usage') + ' · ' + total.title)}" aria-haspopup="dialog" aria-expanded="false" aria-controls="shadow_feedback">${total.html}${cost}</button>
      <template id="${id}"><strong>${tr('modules.view_model_usage')}</strong><p>${tr('modules.input_output')} · ${escapeHtml(text)}</p>${modelUsage(row)}</template>`;
  }

  function modelUsage(row) {
    const models = [...row.models].sort((left, right) => (teamTokenTotal(right) ?? 0) - (teamTokenTotal(left) ?? 0));
    return `<table class="team-model-usage">
      <thead><tr><th scope="col">${tr('modules.model')}</th><th scope="col">Token</th><th scope="col">${tr('modules.spend')}</th></tr></thead>
      <tbody>${models.map(model => `<tr><th scope="row">${escapeHtml(model.model)}</th><td>${compact(model)}</td><td>${escapeHtml(money(spend(model)))}</td></tr>`).join('')}</tbody>
      <tfoot><tr><th scope="row">${tr('modules.total')}</th><td>${compact(row)}</td><td>${escapeHtml(money(spend(row)))}</td></tr></tfoot>
    </table>`;
  }

  const managementTabs = [['members','data-team-manage-members','modules.manage_members'],
    ['subscriptions','data-team-manage-subscriptions','modules.manage_subscriptions'],
    ['audit','data-team-audit','modules.audit']];

  function openManagement(home, tab = 'members') {
    stopInvite();
    if (tab === 'subscriptions') return reviewServices(home);
    if (tab === 'audit') return openAudit(home);
    return openMembers(home);
  }

  function management(home, tab, body) {
    renderView(tr('modules.workspace_management'), `<div class="tabs team-management-tabs" role="tablist" aria-label="${escapeHtml(tr('modules.workspace_management'))}">${managementTabs.map(([id,attribute,label]) =>
      `<button type="button" role="tab" ${attribute} aria-selected="${id === tab}" tabindex="${id === tab ? 0 : -1}">${escapeHtml(tr(label))}</button>`).join('')}</div>
      <div role="tabpanel">${body}</div>`, '', null, {back:home});
    const tabs = [...element('modal_body').querySelectorAll('.tabs [role=tab]')];
    tabs.forEach((button, index) => {
      const id = managementTabs[index][0];
      button.onclick = () => { if (id !== tab) openManagement(home, id); };
      button.onkeydown = event => {
        const step = {ArrowRight:1,ArrowLeft:-1}[event.key];
        if (!step) return;
        event.preventDefault();
        const next = managementTabs[(index + step + tabs.length) % tabs.length][0];
        openManagement(home, next);
        element('modal_body').querySelector(`.tabs [${managementTabs.find(([key]) => key === next)[1]}]`)?.focus();
      };
    });
  }

  function openMembers(home, initial = 'today') {
    let selected = initial, generation = 0, members, weeklyMode = false;
    const reopen = () => openMembers(home,selected);
    management(home, 'members', `<div id="team_manage">
      <div class="team-members-toolbar">
        ${periodBar(selected)}
        <div class="team-members-actions">
          <select data-team-budget-mode hidden aria-label="${escapeHtml(tr('modules.budget_mode'))}" title="${escapeHtml(tr('modules.budget_mode_help'))}">
            <option value="daily_usd">${tr('modules.budget_mode_daily')}</option><option value="weekly_usd">${tr('modules.budget_mode_weekly')}</option>
          </select>
          <button type="button" class="secondary" data-team-weekly-reset hidden>${tr('modules.weekly_reset')}</button>
          ${scope().role === 'team_admin' ? `<button type="button" class="secondary" data-team-handover>${tr('modules.workspace_handover')}</button>` : ''}
          <button type="button" data-member-add>${tr('modules.add_member')}</button>
        </div>
      </div>
      <div data-team-usage-table>${tr('modules.loading')}</div></div>`);
    const panel = element('team_manage');
    const handover = panel.querySelector('[data-team-handover]');
    if (handover) handover.onclick = () => confirmLeave(reopen, true, async successor => {
      current = await action('handover',{successor});
      if (element('team_leave_confirm')) home();
    });

    const updateMembers = membersView = ({quiet = false} = {}) => { if (panel.isConnected && !(quiet && panel.contains(panel.getRootNode().activeElement) && panel.getRootNode().activeElement.matches('input,textarea'))) reopen(); };
    const table = panel.querySelector('[data-team-usage-table]');
    const modePicker = panel.querySelector('[data-team-budget-mode]');
    const resetButton = panel.querySelector('[data-team-weekly-reset]');
    const periodButtons = [...panel.querySelectorAll('[data-team-period]')];
    const chip = (member, id, label, editable) => `<label class="team-chip"><input type="checkbox" data-team-permission="${id}" ${member[id] ? 'checked' : ''} ${editable ? '' : 'disabled'}>${escapeHtml(label)}</label>`;
    async function load(period) {
      const request = ++generation;
      selected = period;
      pressPeriod(periodButtons,period);
      table.setAttribute('aria-busy','true');
      try {
        const [list,report] = await Promise.all([members ? null : action('list_members'),action('usage',{period})]);
        if (!table.isConnected || membersView !== updateMembers || request !== generation) return;
        const byId = new Map(report.rows.map(row => [row.member,row]));
        if (members) {
          for (const row of table.querySelectorAll('[data-team-member]')) {
            row.querySelector('[data-member-usage]').innerHTML = tokenDetails(byId.get(row.dataset.teamMember));
          }
          return;
        }
        members = list.members.filter(member => !member.pending || !recentlyAnswered(member.id));
        const hasRemoval = members.some(member => Object.hasOwn(member,'can_remove'));
        const hasModes = Object.hasOwn(list,'budget_mode');
        weeklyMode = hasModes && list.budget_mode === 'weekly_usd';
        modePicker.hidden = !hasModes;
        modePicker.value = list.budget_mode || 'daily_usd';
        modePicker.onchange = async () => {
          if (!panel.isConnected) return;
          const mode = modePicker.value;
          modePicker.disabled = true;
          try {
            const save = (command, data) => writeForGeneration(command, {...data,scope:list.budget_scope});
            if (mode === 'weekly_usd' && !list.weekly_reset) await weeklyResetDefault(save);
            await save('weekly_budget',{action:'mode',mode});
            if (panel.isConnected) reopen();
          } catch (error) {
            modePicker.value = list.budget_mode;
            showError(panel,error);
          } finally {
            modePicker.disabled = false;
          }
        };
        resetButton.hidden = !weeklyMode;
        resetButton.onclick = async () => {
          resetButton.disabled = true;
          try {
            const reset = list.weekly_reset ?? (await weeklyResetDefault()).weekly_reset;
            if (panel.isConnected) openWeeklyReset(reopen,reset);
          } catch (error) {
            showError(panel,error);
          } finally {
            resetButton.disabled = false;
          }
        };
        const budgetLabel = tr(weeklyMode ? 'modules.weekly_usd_limit' : 'modules.daily_usd_limit');
        const budgetHelp = tr(weeklyMode ? 'modules.weekly_usd_limit_help' : 'modules.resets_daily_in_utc_budget_alerts');
        const columns = [tr('modules.member'),budgetLabel + ' ' + shadowHelp(budgetHelp),
          tr('modules.permissions') + ' ' + shadowHelp(tr('modules.member_permissions_help')),tr('modules.account_enabled') + ' ' + shadowHelp(tr('modules.account_enabled_help')),tr('modules.token_spend')];
        if (hasRemoval) columns.push(tr('modules.action_column'));
        const fieldLabel = label => `<span class="team-member-field-label" aria-hidden="true">${escapeHtml(label)}</span>`;
        const rows = members.map(member => {
          const name = member.nickname || member.name;
          const editable = member.can_manage && !member.pending;
          const editRole = editable && scope().role === 'vps_admin';
          const role = member.pending ? tr('modules.pending_approval') : roleName(member.role);
          const changeRole = editRole ? tr('modules.change_role') + ' · ' + role : role;
          const rolePicker = editRole
            ? `<select class="team-role-select" data-team-member-role title="${escapeHtml(changeRole)}" aria-label="${escapeHtml(tr('modules.change_role') + ' · ' + name)}">${['member','team_admin'].map(option => `<option value="${option}" ${option === member.role ? 'selected' : ''}>${roleName(option)}</option>`).join('')}</select>` : '';
          const identity = `<th scope="row" role="rowheader"><div class="team-member-name"><span class="team-role-icon team-role-${escapeHtml(member.role)}" title="${escapeHtml(changeRole)}" ${editRole ? 'data-editable-role' : `role="img" aria-label="${escapeHtml(role)}"`}>${roleSvg(member.role)}${rolePicker}</span><span>${escapeHtml(name)}</span></div></th>`;
          if (member.pending) {
            return `<tr role="row" data-team-member="${escapeHtml(member.id)}" class="team-member-pending">${identity}<td role="cell"></td>
              <td role="cell" class="team-member-permissions"><span class="team-pending-actions"><span>${tr('modules.join_request_label')}</span><button type="button" data-member-approve="${escapeHtml(member.id)}">${tr('modules.accept_member')}</button><button type="button" class="secondary" data-member-decline="${escapeHtml(member.id)}">${tr('modules.decline_member')}</button></span></td><td role="cell"></td><td role="cell" data-member-usage>—</td>${hasRemoval ? '<td role="cell"></td>' : ''}</tr>`;
          }
          const nanos = finite(weeklyMode ? member.weekly_usd_limit : member.budget_nanos);
          const budget = member.can_budget
            ? `<label class="team-budget"><span aria-hidden="true">$</span><input data-member-budget type="number" min="0" max="1000000" step="any" value="${nanos == null ? '' : escapeHtml(nanos/1e9)}" placeholder="∞" title="${escapeHtml(tr('modules.budget_input_help'))}" aria-label="${escapeHtml(budgetLabel + ' · ' + name)}"></label>`
            : budgetDisplay(nanos);
          const reset = member.role !== 'member';
          const chips = [chip(member,'fast','Fast',editable),chip(member,'ultrafast','Ultrafast',editable),
            chip(member,'publish',tr('modules.upload'),editable),chip(member,'sync',tr('modules.sync'),editable),
            `<label class="team-chip team-chip-static" title="${escapeHtml(tr('modules.reset_policy'))}"><input type="checkbox" ${reset ? 'checked' : ''} disabled aria-label="${escapeHtml(tr('modules.reset_permission') + ' · ' + tr(reset ? 'modules.reset_can_use' : 'modules.reset_view_only'))}">${tr('modules.reset_short')}</label>`].join('');
          return `<tr role="row" data-team-member="${escapeHtml(member.id)}">${identity}
            <td role="cell" class="team-member-budget">${fieldLabel(budgetLabel)}${budget}</td>
            <td role="cell" class="team-member-permissions">${fieldLabel(tr('modules.permissions'))}<div class="team-chips">${chips}</div></td>
            <td role="cell">${fieldLabel(tr('modules.account_enabled'))}<label class="team-switch" title="${escapeHtml(tr('modules.account_enabled_help'))}"><input type="checkbox" role="switch" data-team-permission="enabled" ${member.enabled ? 'checked' : ''} ${editable ? '' : 'disabled'} aria-label="${escapeHtml(tr('modules.account_enabled') + ' · ' + name)}"><span></span></label></td>
            <td role="cell" data-member-usage>${fieldLabel(tr('modules.token_spend'))}${tokenDetails(byId.get(member.id))}</td>
            ${hasRemoval ? `<td role="cell" class="team-member-actions">${member.can_remove ? `<button type="button" class="secondary danger team-member-remove" data-member-remove="${escapeHtml(member.id)}" aria-label="${escapeHtml(tr('modules.remove_member') + ' · ' + name)}">${tr('modules.remove_member')}</button>` : ''}</td>` : ''}</tr>`;
        }).join('');
        table.innerHTML = `<div class="team-members-scroll"><table class="team-usage-table" role="table">
          <thead role="rowgroup"><tr role="row">${columns.map(label => `<th scope="col" role="columnheader">${label}</th>`).join('')}</tr></thead>
          <tbody role="rowgroup">${rows}</tbody></table></div>`;
      } catch (error) {
        if (table.isConnected && request === generation && error.name !== 'AbortError') {
          if (members) showError(table,error);
          else table.textContent = failure(error);
        }
      } finally {
        if (request === generation) table.removeAttribute('aria-busy');
      }
    }
    for (const button of periodButtons) button.onclick = () => load(button.dataset.teamPeriod);
    void load(selected);
    bindInvitation(panel.querySelector('[data-member-add]'));
    table.onclick = async event => {
      const remove = event.target.closest('[data-member-remove]');
      if (remove) {
        const member = members.find(item => item.id === remove.dataset.memberRemove);
        const title = tr('modules.remove_team_member');
        renderView(title, `<p id="team_remove_member">${escapeHtml(tr('modules.remove_team_member_confirm',{name:member.nickname || member.name}))}</p>`,
          tr('modules.remove_member'), async () => {
            const confirmation = element('team_remove_member');
            await action('remove_member',{id:member.id});
            if (confirmation.isConnected) reopen();
          }, {back:reopen,tone:'danger'});
        return;
      }
      const button = event.target.closest('[data-member-approve],[data-member-decline]');
      const approve = button?.hasAttribute('data-member-approve');
      const member = members?.find(item => item.id === (approve ? button.dataset.memberApprove : button?.dataset.memberDecline));
      if (!member || !table.isConnected) return;
      button.disabled = true;
      try {
        await approveMember(member.id, approve);
        if (panel.isConnected) reopen();
      } catch (error) {
        if (error.name === 'AbortError' || !button.isConnected) return;
        showError(panel,error);
        button.disabled = false;
      }
    };
    table.onkeydown = event => {
      if (event.key !== 'Enter' || !event.target.matches('[data-member-budget]')) return;
      event.preventDefault();
      event.target.blur();
    };
    table.onchange = async event => {
      const control = event.target;
      const isBudget = control.matches('[data-member-budget]');
      const isRole = control.matches('[data-team-member-role]');
      const permission = control.dataset.teamPermission;
      if (!isBudget && !isRole && !permission) return;
      const row = control.closest('tr');
      const member = members.find(item => item.id === row.dataset.teamMember);
      if (isBudget && !control.checkValidity()) {
        control.reportValidity();
        return;
      }
      const controls = row.querySelectorAll('input:not(:disabled),select:not(:disabled)');
      controls.forEach(input => input.disabled = true);
      element('modal_status').textContent = '';
      try {
        if (isBudget) {
          const value = control.value === '' ? null : Math.round(control.valueAsNumber*1e9);
          if (weeklyMode) {
            await action('weekly_budget',{action:'member_limit',member:member.id,usd_nanos:value});
            member.weekly_usd_limit = value;
          } else {
            await action('budget',{member:member.id,daily_usd_nanos:value});
            member.budget_nanos = value;
          }
        } else if (permission === 'fast' || permission === 'ultrafast') {
          await action('member_tiers',{id:member.id,fast:member.fast,ultrafast:member.ultrafast,[permission]:control.checked});
          member[permission] = control.checked;
        } else {
          const access = {id:member.id,role:member.role,publish:member.publish,sync:member.sync,enabled:member.enabled};
          if (isRole) access.role = control.value;
          else access[permission] = control.checked;
          await action('member_access',access);
          Object.assign(member,access);
          if (isRole && panel.isConnected) reopen();
        }
      } catch (error) {
        if (isBudget) {
          const nanos = finite(weeklyMode ? member.weekly_usd_limit : member.budget_nanos);
          control.value = nanos == null ? '' : nanos/1e9;
        }
        else if (isRole) control.value = member.role;
        else control.checked = member[permission];
        showError(panel,error);
      } finally {
        controls.forEach(input => input.disabled = false);
      }
    };
  }

  function openWeeklyReset(back, reset) {
    const options = (length, selected, display) => Array.from({length},(_, index) =>
      `<option value="${index}" ${index === selected ? 'selected' : ''}>${escapeHtml(display(index))}</option>`).join('');
    const title = tr('modules.weekly_reset');
    renderView(title, `<div id="team_weekly_reset" class="team-form">
      <p class="setting-help">${escapeHtml(reset.timezone)} · ${escapeHtml(utcOffset(reset.timezone))}</p>
      <div class="team-reset-fields">
        <label>${tr('modules.weekly_reset_weekday')}<select data-weekly-weekday>${options(7,reset.weekday,weekday)}</select></label>
        <label>${tr('modules.weekly_reset_hour')}<select data-weekly-hour>${options(24,reset.hour,hour)}</select></label>
      </div></div>`, tr('modules.save'), async () => {
      const form = element('team_weekly_reset');
      await action('weekly_budget',{action:'reset',weekday:Number(form.querySelector('[data-weekly-weekday]').value),
        hour:Number(form.querySelector('[data-weekly-hour]').value)});
      if (form.isConnected) back();
    }, {back});
  }

  function openAudit(home) {
    const columns = ['time','actor','action','target'].map(key => `<th scope="col">${tr('modules.audit_' + key)}</th>`).join('');
    management(home, 'audit', `<div id="team_audit"><table class="team-audit-table" hidden><thead><tr>${columns}</tr></thead><tbody></tbody></table>
      <p class="setting-help" data-audit-status role="status"></p><button type="button" class="secondary" data-audit-more hidden>${tr('modules.audit_more')}</button></div>`, () => openAudit(home));
    const panel = element('team_audit');
    const table = panel.querySelector('table');
    const status = panel.querySelector('[data-audit-status]');
    const more = panel.querySelector('[data-audit-more]');
    const labels = {role:tr('modules.role'),publish:tr('modules.upload'),sync:tr('modules.sync'),enabled:tr('modules.account_enabled'),fast:'Fast',ultrafast:'Ultrafast'};
    const description = ({kind,details}) => {
      if (kind === 'share_review') return tr(details.shared ? 'modules.audit_share_started' : 'modules.audit_share_stopped');
      if (kind === 'share_refreshed') return tr(details.review_required === false ? 'modules.audit_share_refreshed' : 'modules.audit_share_resubmitted');
      if (kind === 'profile_visibility') return tr(details.visible ? 'modules.audit_profiles_visible' : 'modules.audit_profiles_private');
      const label = tr('modules.audit_' + kind);
      if (kind === 'budget') return label + ' · ' + (finite(details.daily_usd_nanos) == null ? tr('modules.no_daily_limit') : money(details.daily_usd_nanos));
      if (kind === 'weekly_usd_limit') return label + ' · ' + (details.usd_nanos == null ? tr('modules.no_daily_limit') : money(details.usd_nanos));
      if (kind === 'budget_mode') return label + ' · ' + tr(details.mode === 'weekly_usd' ? 'modules.budget_mode_weekly' : 'modules.budget_mode_daily');
      if (kind === 'weekly_reset') return `${label} · ${weekday(details.weekday)} ${hour(details.hour)}`;
      const changes = Object.entries(details).filter(([key]) => Object.hasOwn(labels,key)).map(([key,value]) =>
        key === 'role' ? roleName(value) : labels[key] + ' ' + tr(value ? 'modules.audit_on' : 'modules.audit_off'));
      return [label,...changes].join(' · ');
    };
    let before;
    async function load() {
      more.disabled = true;
      status.textContent = tr('modules.loading');
      try {
        const page = await action('audit',{before});
        if (!panel.isConnected) return;
        for (const entry of page.entries) {
          const row = table.tBodies[0].insertRow();
          const identity = (label, login) => label === login ? label : `${label} (${login})`;
          for (const value of [new Date(entry.at * 1000).toLocaleString(locale()),identity(entry.actor,entry.actor_login),
            description(entry),entry.target === null ? tr('modules.team_workspace') : identity(entry.target,entry.target_login)]) {
            row.insertCell().textContent = value;
          }
        }
        before = page.before;
        table.hidden = !table.tBodies[0].rows.length;
        status.textContent = table.hidden ? tr('modules.audit_empty') : '';
        more.hidden = before == null;
        more.textContent = tr('modules.audit_more');
      } catch (error) {
        if (panel.isConnected) {
          status.textContent = failure(error);
          more.hidden = false;
          more.textContent = tr('modules.audit_retry');
        }
      } finally {
        more.disabled = false;
      }
    }
    more.onclick = load;
    void load();
  }

  async function reviewServices(home) {
    const reopen = () => reviewServices(home);
    management(home, 'subscriptions', `<div class="team-subscription-list team-subscription-admin" id="team_shared_services">${tr('modules.loading')}</div>`);
    const panel = element('team_shared_services');
    try {
      const {services} = await action('shared_services');
      if (!panel.isConnected) return;
      panel.innerHTML = services.length ? subscriptionHead('modules.action_column') + services.map(service => {
        const status = escapeHtml(tr(service.valid ? 'modules.share_valid' : 'modules.share_invalid'));
        const usable = service.shared || service.available;
        return `<div class="setting-row team-subscription-row">
        <div class="team-subscription-owner"><span class="team-subscription-dot" data-valid="${service.valid === true}" role="img" aria-label="${status}" title="${status}"></span><strong>${escapeHtml(service.owner)}</strong>${planTag(service.plan)}${service.shared ? '' : `<span class="team-pending-tag">${tr('modules.share_review')}</span>`}</div>
        <span class="team-subscription-usage" title="${escapeHtml(tr('modules.token_spend'))}">${compact(service.usage)} / ${compactSpend(service.usage)}</span>
        <div class="team-subscription-actions">
          <button type="button" class="${service.shared ? 'secondary' : ''}" data-review-service="${escapeHtml(service.id)}" ${usable ? '' : 'disabled'}>${tr(service.shared ? 'modules.stop_sharing' : 'modules.share_service')}</button>
          <button type="button" class="secondary danger" data-icon="trash" data-remove-service="${escapeHtml(service.id)}" title="${escapeHtml(tr('modules.remove_shared_service'))}" aria-label="${escapeHtml(tr('modules.remove_shared_service'))}"></button>
        </div></div>`;
      }).join('')
        : `<p class="setting-help">${escapeHtml(tr('modules.no_uploaded_services'))}</p>`;
      panel.querySelectorAll('[data-review-service]').forEach(button => button.onclick = async () => {
        const service = services.find(row => row.id === button.dataset.reviewService);
        button.disabled = true;
        try {
          await action('review_service',{id:service.id,version:service.version,shared:!service.shared});
          if (panel.isConnected) reopen();
        } catch (error) {
          showError(panel,error);
          button.disabled = false;
        }
      });
      panel.querySelectorAll('[data-remove-service]').forEach(button => button.onclick = () => {
        const service = services.find(row => row.id === button.dataset.removeService);
        const title = tr('modules.remove_shared_service');
        renderView(title, `<p id="team_remove_shared_service">${escapeHtml(tr('modules.remove_shared_service_confirm',{owner:service.owner}))}</p>`, title, async () => {
          const confirmation = element('team_remove_shared_service');
          try {
            await action('remove_service',{id:service.id,version:service.version});
            if (confirmation.isConnected) reopen();
          } catch (error) {
            showError(confirmation,error);
          }
        }, {back:reopen,tone:'danger'});
      });
    } catch (error) {
      if (panel.isConnected) panel.textContent = failure(error);
    }
  }

  function stopInvite() {
    clearTimeout(inviteTick);
    stopPending();
  }

  function bindInvitation(button) {
    let invite = null;
    const reset = () => {
      stopInvite();
      invite = null;
      button.classList.remove('team-invite-active');
      button.removeAttribute('aria-label');
      button.removeAttribute('title');
      button.textContent = tr('modules.add_member');
    };
    function show({code, expires_in:seconds, lifetime}) {
      if (!button.isConnected || !code) return;
      invite = {code, deadline:performance.now() + seconds * 1000};
      button.classList.add('team-invite-active');
      button.ariaLabel = button.title = tr('modules.copy_team_code') + ' · ' + code;
      button.innerHTML = `<code>${escapeHtml(code)}</code><span class="team-invite-timer" aria-hidden="true"><span></span></span>`;
      const timer = button.lastElementChild;
      function update() {
        if (!button.isConnected) return;
        const remaining = invite.deadline - performance.now();
        if (remaining <= 0) return reset();
        const seconds = Math.ceil(remaining / 1000);
        timer.firstElementChild.textContent = Math.floor(seconds / 60) + ':' + String(seconds % 60).padStart(2,'0');
        timer.style.setProperty('--invite-progress', Math.min(1,remaining / (lifetime * 1000)) * 360 + 'deg');
        inviteTick = setTimeout(update, 200);
      }
      stopInvite();
      update();
    }
    button.onclick = async () => {
      if (invite && performance.now() < invite.deadline) {
        try {
          await navigator.clipboard.writeText(current.base ? tr('modules.invite_text',{name:current.identity?.workspace?.name || '',code:invite.code,base:current.base}) : invite.code);
          if (button.isConnected) notice(tr('modules.team_code_copied'));
        } catch (error) {
          if (button.isConnected) notice(error.message, true);
        }
        return;
      }
      button.disabled = true;
      try {
        show(await action('issue_invite'));
      } catch (error) {
        showError(button,error);
      } finally {
        button.disabled = false;
      }
    };
    button.disabled = true;
    action('join_code').then(show).catch(error => showError(button,error)).finally(() => {button.disabled = false;});
  }

  function stopView() {
    clearTimeout(summaryTick);
    stopInvite();
  }

  return {load, stopView, approvals:options => membersView?.(options), removeApproval(id) {
    element('team_manage')?.querySelector(`[data-team-member="${CSS.escape(id)}"] .team-pending-actions`)?.remove();
  }, revokeApprovals() {
    membersView = null;
    element('team_manage')?.querySelectorAll('.team-pending-actions').forEach(actions => actions.remove());
  }, dispose() {
    stopView();
    membersView = null;
  }};
}
