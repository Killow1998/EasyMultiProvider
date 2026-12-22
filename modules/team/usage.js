const teamCopy = {
  "modules.profile_activity": ["Token 活动", "Token activity"],
  "modules.profile_legacy": ["当前服务器只提供近 30 个 PST 自然日的活动。更新团队服务器后，可按时段比较用量。", "This server shows 30 PST calendar days. Update the workspace server to compare rolling periods."],
  "modules.team_sign_in_required": ["此设备的团队登录已过期，请重新登录。", "Team sign-in on this device has expired. Sign in again."],
  "modules.team_sign_in_validity": ["在这台设备上使用 Native、调用团队订阅或打开团队空间即可续期。连续 30 天未使用才需重新登录。", "Using Native or a team subscription, or opening Team Workspace, keeps this device signed in. Sign in again after 30 days of inactivity."],
  "modules.sync_removed": ["{count} 个订阅已停止共享。", "Subscriptions no longer shared: {count}."],
  "modules.sync_expired": ["{count} 个共享登录已过期，请联系订阅持有者更新。", "Expired shared logins: {count}. Ask the subscription owners to update them."],
  "modules.sync_invalid": ["{count} 个共享登录无法读取，请联系订阅持有者。", "Unreadable shared logins: {count}. Contact the subscription owners."],
  "modules.sync_conflicts": ["{count} 个订阅因本机账号或版本冲突未更新。", "Updates skipped due to local account or version conflicts: {count}."],
  "modules.sync_connection": ["无法连接团队服务器。请检查网络后重试。", "Could not reach the team server. Check your connection and try again."],
  "modules.sync_sign_in": ["团队登录已失效。请重新登录，或联系管理员确认成员资格。", "Sign in to Team Workspace again or ask an administrator to confirm your membership."],
  "modules.sync_permission": ["管理员尚未授予同步权限。", "A team administrator has not enabled syncing for you."],
  "modules.sync_snapshot": ["暂时无法读取完整的共享订阅清单。请稍后重试。", "The shared subscription list is temporarily unavailable. Try again later."]
};

function teamTokenTotal(row) {
  if (row?.requests === 0) return 0;
  const input = Number.isFinite(row?.input_tokens) ? row.input_tokens : null;
  const output = Number.isFinite(row?.output_tokens) ? row.output_tokens : null;
  return input == null && output == null ? null : (input ?? 0) + (output ?? 0);
}

function formatTeamTokens(value) {
  if (!Number.isFinite(value)) return {text:'—', title:'—', html:'—'};
  const exact = value.toLocaleString('en-US');
  const units = [[1e12,'t'],[1e9,'b'],[1e6,'m'],[1e3,'k']];
  const unit = units.find(([scale]) => value >= scale);
  if (!unit) return {text:exact, title:exact, html:exact};
  const short = (value / unit[0]).toLocaleString('en-US',{maximumFractionDigits:2}) + unit[1];
  return {text:`${short} (${exact})`, title:exact, html:`${short} <span class="team-exact">(${exact})</span>`};
}

function createTeamProfiles({
  action, tr, scope, money, roleName, roleBadge, date, compact, compactSpend, planTag,
  failure, periodBar, pressPeriod, subscriptionHead, element, escapeHtml, open
}) {
  const periods = ['1d','7d','30d'];
  const cost = row => {
    if (row.requests === 0) return 0;
    return Number.isFinite(row.estimated_usd_nanos) ? row.estimated_usd_nanos : null;
  };

  async function directory(back, period = '30d', metric = 'tokens') {
    const reopen = () => directory(back, period, metric);
    open(tr('modules.member_profiles'), `<div id="team_profiles" class="team-profiles">${tr('modules.loading')}</div>`, {back,reopen});
    const panel = element('team_profiles');
    try {
      const data = await action('profiles');
      if (!panel.isConnected) return;
      const self = scope().id;
      const ranked = data.members.some(member => member.usage);
      panel.innerHTML = `${data.can_manage ? `<div class="setting-row team-profile-visibility">
          <strong>${tr('modules.profiles_visible')}</strong>
          <label class="team-switch"><input type="checkbox" role="switch" data-profiles-visible ${data.profiles_visible ? 'checked' : ''} aria-label="${escapeHtml(tr('modules.profiles_visible'))}"><span></span></label></div>` : ''}
        ${ranked ? `<div class="team-usage-toolbar">${periodBar(period,periods)}
          <div class="period-presets" role="group" aria-label="${tr('modules.token_spend')}">
            <button type="button" class="secondary" data-metric="tokens">Token</button>
            <button type="button" class="secondary" data-metric="usd">${tr('common.usd')}</button>
          </div></div>` : `<p class="setting-help">${tr('modules.profile_legacy')}</p>`}
        <div class="team-profile-list" aria-live="polite"></div>`;
      const toggle = panel.querySelector('[data-profiles-visible]');
      if (toggle) toggle.onchange = async () => {
        toggle.disabled = true;
        try { await action('profile_visibility',{visible:toggle.checked}); }
        catch (reason) {
          toggle.checked = !toggle.checked;
          if (panel.isConnected) element('modal_status').textContent = failure(reason);
        } finally { toggle.disabled = false; }
      };

      const filters = panel.querySelectorAll('[data-team-period]');
      const metrics = panel.querySelectorAll('[data-metric]');
      const list = panel.querySelector('.team-profile-list');
      function render() {
        pressPeriod(filters,period);
        metrics.forEach(button => {
          const active = button.dataset.metric === metric;
          button.classList.toggle('active',active);
          button.setAttribute('aria-pressed',String(active));
        });
        const rows = data.members.map(member => {
          const usage = member.usage?.[period];
          const value = usage ? (metric === 'tokens' ? teamTokenTotal(usage) : cost(usage)) : null;
          return {member, value};
        }).sort((a,b) => (b.value ?? -1) - (a.value ?? -1));
        const peak = Math.max(1,rows[0]?.value ?? 0);
        list.innerHTML = rows.map(({member,value}) => {
          const label = metric === 'tokens' ? formatTeamTokens(value).html : money(value);
          const width = (value ?? 0) * 100 / peak;
          return `<button type="button" class="team-profile-link" data-team-profile-member="${escapeHtml(member.member)}">
            ${roleBadge(member.role)}
            <span class="team-profile-name"><strong>${escapeHtml(member.name)}</strong>${member.member === self ? `<span class="team-self-tag">${tr('modules.my_profile')}</span>` : ''}</span>
            ${ranked ? `<span class="team-ranking" style="--share:${width}%">${label}</span>` : `<small>${roleName(member.role)} · ${tr('modules.joined_at')} ${date(member.joined_at)}</small>`}
          </button>`;
        }).join('');
        list.querySelectorAll('[data-team-profile-member]').forEach((button,index) => {
          button.onclick = () => profile(rows[index].member, reopen, period);
        });
      }
      filters.forEach(button => button.onclick = () => { period = button.dataset.teamPeriod; render(); });
      metrics.forEach(button => button.onclick = () => { metric = button.dataset.metric; render(); });
      render();
    } catch (reason) {
      if (panel.isConnected) panel.textContent = failure(reason);
    }
  }

  function chart({activity, day, start, end}, period) {
    const rows = new Map(activity.map(row => [row.day,row]));
    const rolling = Number.isFinite(start);
    const hourly = rolling && period === '1d';
    const size = hourly ? 24 : rolling && period === '7d' ? 7 : 30;
    const step = hourly ? 3600 : 86400;
    const first = rolling ? start : day - 29 * step;
    const stamp = at => new Date((at - 8 * 3600) * 1000).toISOString().slice(0,16).replace('T',' ');
    const peak = Math.max(1,...activity.map(row => teamTokenTotal(row) ?? 0));
    const bars = Array.from({length:size},(_,index) => {
      const at = first + index * step;
      const row = rows.get(at);
      const label = [rolling ? `${stamp(at)} – ${stamp(at + step)} PST` : date(at)];
      const used = row && teamTokenTotal(row);
      if (row) label.push(`Token · ${formatTeamTokens(used).text}`, `${tr('reports.api_estimate_usd')} · ${money(cost(row))}`);
      else label.push(tr(rolling ? 'modules.no_usage' : 'modules.activity_offline'));
      const height = used ? Math.max(2,used * 100 / peak) : 0;
      return `<div role="listitem" ${row ? 'class="seen" tabindex="0"' : ''} data-shadow-help="${escapeHtml(label.join('\n'))}" aria-label="${escapeHtml(label.join(' · '))}"><i style="--bar-height:${height}%"></i></div>`;
    }).join('');
    const reported = activity.filter(row => row.requests !== 0);
    const total = field => {
      if (!reported.length) return 0;
      const known = reported.map(field).filter(Number.isFinite);
      return known.length ? known.reduce((sum,value) => sum + value, 0) : null;
    };
    const estimate = total(cost);
    return `<div class="team-window-total">${formatTeamTokens(total(teamTokenTotal)).html} Token · ${estimate == null ? '—' : '≈ ' + money(estimate)}</div>
      <div class="team-token-activity" role="list" aria-label="${tr('modules.profile_activity')}">${bars}</div>
      <div class="team-activity-axis setting-help"><span>${rolling ? stamp(first) : date(first)}</span><span>${rolling ? stamp(end) : date(day)}</span></div>`;
  }

  async function profile(member, back, period) {
    const reopen = () => profile(member, back, period);
    open(tr('modules.member_profile'), `<div id="team_profile" class="team-profile">
      <div class="team-identity">${roleBadge(member.role)}
        <div><h3>${escapeHtml(member.name)}</h3><div class="setting-help">${roleName(member.role)} · ${tr('modules.joined_at')} ${date(member.joined_at)}</div></div>
      </div>
      <dl class="team-profile-metrics">
        <div><dt>${tr('modules.lifetime_tokens')}</dt><dd data-lifetime-tokens>—</dd></div>
        <div><dt>${tr('modules.lifetime_spend')}</dt><dd data-lifetime-spend>—</dd></div>
      </dl>
      <section class="team-card">
        <div class="team-usage-toolbar"><h3>${tr('modules.profile_activity')} (PST)</h3>${member.usage ? periodBar(period,periods) : ''}</div>
        <div data-activity aria-live="polite"></div>
      </section></div>`, {back,reopen});
    const panel = element('team_profile');
    const filters = panel.querySelectorAll('[data-team-period]');
    const activity = panel.querySelector('[data-activity]');
    let generation = 0;
    async function load(selected) {
      const request = ++generation;
      period = selected;
      pressPeriod(filters,period);
      activity.textContent = tr('modules.loading');
      try {
        const data = await action('profile',{member:member.member,period});
        if (!panel.isConnected || request !== generation) return;
        panel.querySelector('[data-lifetime-tokens]').innerHTML = formatTeamTokens(teamTokenTotal(data.lifetime)).html;
        panel.querySelector('[data-lifetime-spend]').innerHTML = compactSpend(data.lifetime);
        activity.innerHTML = chart(data, period);
      } catch (reason) {
        if (panel.isConnected && request === generation) activity.textContent = failure(reason);
      }
    }
    filters.forEach(button => button.onclick = () => load(button.dataset.teamPeriod));
    await load(period);
  }

  async function subscriptions(back) {
    open(tr('modules.workspace_subscriptions'), `<div id="team_subscriptions" class="team-subscription-list" aria-live="polite">${tr('modules.loading')}</div>`, {back, reopen: () => subscriptions(back)});
    const panel = element('team_subscriptions');
    try {
      const data = await action('subscriptions');
      if (!panel.isConnected) return;
      const state = row => row.status === 'available' ? 'share_valid' : row.status === 'review' ? 'share_review' : 'share_invalid';
      panel.innerHTML = data.subscriptions.length ? subscriptionHead('modules.status_column') + data.subscriptions.map(row => `<div class="setting-row team-subscription-row" data-workspace-subscription="${escapeHtml(row.share)}">
        <div class="team-subscription-owner"><span class="team-subscription-dot" data-valid="${row.status === 'available'}" aria-hidden="true"></span><strong>${escapeHtml(row.owner)}</strong>${planTag(row.plan)}</div>
        <span class="team-subscription-usage" title="${escapeHtml(tr('modules.token_spend'))}">${compact(row.usage)} / ${compactSpend(row.usage)}</span>
        <span class="team-subscription-status" data-valid="${row.status === 'available'}" data-status="${escapeHtml(row.status)}">${tr('modules.' + state(row))}</span></div>`).join('')
        : `<p class="setting-help">${tr('modules.no_workspace_subscriptions')}</p>`;
    } catch (reason) {
      if (panel.isConnected) panel.textContent = failure(reason);
    }
  }

  return {directory, subscriptions};
}
