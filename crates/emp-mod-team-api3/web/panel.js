const teamReads = new Set([
  'status', 'refresh_status', 'notices', 'overview', 'usage', 'backup', 'list_members', 'profiles',
  'profile', 'subscriptions', 'audit', 'shared_services', 'discover', 'publish_source', 'join_code'
]);
const workspaceLessons = ['team_overview', 'team_share', 'team_approve', 'team_members'];

const teamCopy = {
  "modules.team_sign_in_required": ["此设备的团队登录已过期，请重新登录。", "Team sign-in on this device has expired. Sign in again."],
  "modules.team_sign_in_validity": ["此设备的团队登录有效期为 7 天，到期后需重新登录。", "Team sign-in on this device lasts 7 days. Sign in again when it expires."],
  "modules.sync_removed": ["{count} 个订阅已停止共享。", "{count} subscriptions are no longer shared."],
  "modules.sync_expired": ["{count} 个共享登录已过期，请联系订阅持有者更新。", "{count} shared logins have expired. Ask their owners to update them."],
  "modules.sync_invalid": ["{count} 个共享登录无法读取，请联系订阅持有者。", "{count} shared logins could not be read. Contact their owners."],
  "modules.sync_conflicts": ["{count} 个订阅因本机账号或版本冲突未更新。", "{count} subscriptions could not be updated because of a local account or version conflict."],
  "modules.sync_connection": ["无法连接团队服务器。请检查网络后重试。", "Could not reach the team server. Check your connection and try again."],
  "modules.sync_sign_in": ["团队登录已失效。请重新登录，或联系管理员确认成员资格。", "Sign in to Team Workspace again or ask an administrator to confirm your membership."],
  "modules.sync_permission": ["管理员尚未授予同步权限。", "A team administrator has not enabled syncing for you."],
  "modules.sync_snapshot": ["暂时无法读取完整的共享订阅清单。请稍后重试。", "The shared subscription list is temporarily unavailable. Try again later."]
};

function translator({copy}) {
  return (key, values = {}) => {
    const zero = values.count === 0 || values.count === '0';
    const pair = (zero && copy[key + '.zero']) || teamCopy[key] || copy[key];
    const text = pair?.[document.documentElement.lang === 'en' ? 1 : 0] ?? key;
    return text.replace(/\{([A-Za-z][A-Za-z0-9_]*)\}/g, (match, name) =>
      Object.hasOwn(values, name) ? String(values[name]) : match);
  };
}

function escapeHtml(value) {
  return String(value ?? '').replace(/[&<>"']/g, character => ({
    '&':'&amp;', '<':'&lt;', '>':'&gt;', '"':'&quot;', "'":'&#39;'
  })[character]);
}

function shadowHelp(message) {
  const text = escapeHtml(message);
  return `<button type="button" class="shadow-help" data-shadow-help="${text}" aria-label="${text}">?</button>`;
}

function compactUsage(value) {
  if (value == null) return {text:'—',title:'',html:'—'};
  const magnitude = Math.abs(value);
  const [scale,suffix] = magnitude >= 1e9 ? [1e9,'b'] : magnitude >= 1e6 ? [1e6,'m'] : magnitude >= 1e3 ? [1e3,'k'] : [1,''];
  const text = (value / scale).toLocaleString('en-US',{maximumFractionDigits:2}) + suffix;
  const title = value.toLocaleString('en-US',{maximumFractionDigits:9});
  return {text,title,html:`<span title="${title}">${text}</span>`};
}

function management(context, kind, name, data, signal) {
  return context.request(kind, {operation:'team.' + name, data, signal});
}

let background, pendingAccount;

function identityLost(error) {
  const code = error.payload?.error?.code;
  return !error.session && (code === 'workspace_login_required'
    || error.status === 401 && code === 'workspace_authentication_required');
}
const membership = ({base, identity}) => JSON.stringify([base, identity?.workspace.id, identity?.member.id]);

export function mount(root, context) {
  const generation = background;
  const styles = ['/assets/style.css', '/assets/service-presentation.css'].map(href =>
    Object.assign(document.createElement('link'), {rel:'stylesheet', href}));
  const style = document.createElement('style');
  style.textContent = teamStyles;
  const body = document.createElement('div');
  root.append(...styles, style, body);
  let tr, submit, back, view, started = false;
  let reads = new AbortController();

  const emit = (type, detail) => root.dispatchEvent(new CustomEvent(type, {detail}));
  const status = {set textContent(value) { emit('emp-panel-status', value); }};
  const refreshView = () => emit('emp-panel-view', view);
  let submitControl;
  const element = id => {
    if (id === 'modal_body') return body;
    if (id === 'modal_status') return status;
    if (id === 'modal_submit') return submitControl;
    return body.querySelector('#' + CSS.escape(id));
  };
  const read = async (name, data, signal = reads.signal) => {
    const pending = name === 'status' && generation.pendingStatus(signal);
    if (pending) return pending;
    const statusRead = name === 'status' || name === 'refresh_status';
    const request = management(context, 'management.read', name, data, signal);
    const value = await (statusRead || name === 'list_members' ? generation.checkIdentity(request, signal) : request);
    if (statusRead) generation.setStatus(value);
    return value;
  };
  const write = async (name, data) => {
    const signal = reads.signal;
    const receipt = await management(context, 'management.write', name, data);
    signal.throwIfAborted();
    return receipt;
  };
  const workspace = createWorkspaceView({
    read, write, element, tr:(...args) => tr(...args),
    notice:(message, error) => { void context.request('notification.show', {message,error}).catch(() => {}); },
    writeForGeneration: generation.write,
    approveMember: generation.approveMember,
    recentlyAnswered: generation.recentlyAnswered,
    renderView(title, html, submitLabel, onSubmit, navigation = {}) {
      workspace.stopView();
      reads.abort();
      reads = new AbortController();
      body.innerHTML = html;
      status.textContent = '';
      view = {title, submitLabel, tone:navigation.tone, back:Boolean(navigation.back), help:navigation.help,
        wide:Boolean(body.querySelector('#team_manage,#team_audit,#team_shared_services')), disabled:false};
      const currentView = view;
      submitControl = {
        set disabled(disabled) {
          if (view === currentView && !context.signal.aborted) {
            view.disabled = disabled;
            refreshView();
          }
        },
        click:() => emit('emp-panel-request-submit')
      };
      back = navigation.back;
      submit = onSubmit;
      refreshView();
    }
  });
  const initialize = status => {
    if (!view && !context.signal.aborted) workspace.load(status);
  };
  const approvals = {read, initialize, update:workspace.approvals, removeApproval:workspace.removeApproval, revoke:workspace.revokeApprovals};
  root.addEventListener('emp-panel-submit', event => {
    event.detail.waitUntil(submit());
  }, {signal:context.signal});
  root.addEventListener('emp-panel-back', event => {
    if (!back) return;
    event.preventDefault();
    back();
  }, {signal:context.signal});
  return {
    update(next) {
      tr = translator(next);
      if (started) return;
      started = true;
      generation.attach(approvals);
      void read('status').then(initialize).catch(error => {
        if (error.name !== 'AbortError') status.textContent = error.message;
      });
    },
    dispose() {
      reads.abort();
      workspace.dispose();
      generation.detach(approvals);
    }
  };
}

export function startBackground(context, initialProps) {
  let current = {joined:false}, front, timer, polling, statusRead, statusKnown = false;
  let session = 0;
  const tr = translator(initialProps);
  const approvals = new Map(), resolved = new Map();
  const read = (name, data, signal) => management(context, 'management.read', name, data, signal);
  const write = (name, data) => management(context, 'management.write', name, data);
  const notify = (kind, data) => context.request('notification.' + kind, data);
  const canApprove = () => current.joined && ['team_admin','vps_admin'].includes(current.identity?.member?.role);
  const recentlyAnswered = id => Date.now() - (resolved.get(id) || 0) < 30000;
  async function checkIdentity(request, signal = context.signal) {
    const requestedIn = session;
    const ensureSession = () => {
      context.signal.throwIfAborted();
      signal.throwIfAborted();
      if (requestedIn !== session) throw new DOMException('Team session changed', 'AbortError');
    };
    const value = await request.catch(error => {
      ensureSession();
      if (identityLost(error)) setStatus({joined:false,sign_in_required:true}, true);
      throw error;
    });
    ensureSession();
    return value;
  }
  function withdraw(memberId) {
    const approval = approvals.get(memberId);
    approvals.delete(memberId);
    if (approval) void notify('withdraw', {id:approval.id}).catch(() => {});
  }
  function answered(memberId) {
    resolved.set(memberId, Date.now());
    front?.removeApproval(memberId);
    withdraw(memberId);
  }
  async function approveMember(id, approve) {
    const data = approve ? {id, role:'member', publish:false, sync:true, enabled:true} : {id};
    await checkIdentity(write(approve ? 'member_access' : 'reject_member', data));
    answered(id);
  }
  function reschedule() {
    clearTimeout(timer);
    polling?.abort();
    if (context.signal.aborted) return;
    if (canApprove()) {
      polling = new AbortController();
      const {signal} = polling;
      timer = setTimeout(() => void checkApprovals(signal), 1500);
    } else {
      for (const id of approvals.keys()) withdraw(id);
      resolved.clear();
    }
  }
  async function checkApprovals(signal) {
    if (signal.aborted) return;
    try {
      if (!document.hidden) {
        const {members} = await (front ? front.read('list_members', {}, signal)
          : checkIdentity(read('list_members', {}, signal), signal));
        if (signal.aborted) return;
        const waiting = members.filter(member => member.pending && member.can_manage !== false && !recentlyAnswered(member.id));
        for (const id of resolved.keys()) if (!recentlyAnswered(id)) resolved.delete(id);
        for (const id of approvals.keys()) if (!waiting.some(member => member.id === id)) withdraw(id);
        let arrived = false;
        const workspace = current.identity.workspace.name || tr('modules.team_workspace');
        for (const member of waiting) {
          if (approvals.has(member.id) || recentlyAnswered(member.id)) continue;
          const name = member.nickname || member.name;
          const id = await notify('show', {
            message:tr('modules.join_request',{name,workspace}), persist:true, group:'team-join',
            actions:[
              {id:'approve:' + member.id, label:tr('modules.accept_member'), primary:true},
              {id:'decline:' + member.id, label:tr('modules.decline_member')}
            ]
          });
          if (signal.aborted || recentlyAnswered(member.id)) {
            await notify('withdraw',{id});
            if (signal.aborted) return;
            continue;
          }
          approvals.set(member.id, {id,member});
          arrived = true;
        }
        if (arrived) front?.update({quiet:true});
      }
    } catch {}
    if (!signal.aborted) timer = setTimeout(() => void checkApprovals(signal), 10000);
  }
  async function decide(action) {
    const [verb, id] = action.split(':');
    const member = approvals.get(id)?.member;
    if (!member) return;
    const approve = verb === 'approve';
    const name = member.nickname || member.name;
    try {
      await approveMember(member.id, approve);
      const message = tr(approve ? 'modules.member_accepted' : 'modules.member_declined',{name});
      if (approvals.size) await notify('remember',{entries:[{id:`team-${member.id}-${Date.now()}`, message, time:Date.now()}]});
      else await notify('show',{message});
      front?.update();
    } catch (error) {
      if (context.signal.aborted || error.name === 'AbortError') return;
      const code = error.payload?.error?.code;
      if (code === 'workspace_member_not_pending' || code === 'workspace_member_not_found') {
        answered(member.id);
        front?.update();
      }
      await notify('show',{message:teamFailure(tr,error), error:true}).catch(() => {});
    }
  }
  function setStatus(status, sessionChanged = false) {
    if (sessionChanged || membership(status) !== membership(current)) {
      session++;
      front?.revoke();
      for (const id of approvals.keys()) withdraw(id);
      resolved.clear();
    }
    current = status;
    statusKnown = true;
    if (status.joined) pendingAccount = undefined;
    front?.initialize(status);
    void context.request('presentation.update', {
      logo:current.joined ? 'EMPT' : 'EMP',
      tutorials:current.joined ? workspaceLessons : [],
      sign_in_required:current.sign_in_required === true
    }).catch(() => {});
    reschedule();
  }
  function refreshStatus() {
    if (statusKnown) return;
    statusRead ??= checkIdentity(read('status')).then(setStatus)
      .catch(error => { if (!statusKnown) throw error; })
      .finally(() => { statusRead = undefined; });
    void statusRead.catch(() => {});
    return statusRead;
  }
  async function refresh(props) {
    try {
      const entries = await read('notices');
      const currency = new Intl.NumberFormat(props.language,{style:'currency',currency:'USD'});
      await notify('remember',{entries:entries.map(entry => {
        const prefix = entry.kind === 'weekly_usd' ? 'modules.weekly_usd_notice_' : 'modules.budget_notice_';
        const remaining = currency.format(Math.max(0, entry.limit - entry.used) / 1e9);
        return {id:entry.id,time:entry.at * 1000,error:false,read:false,
          message:tr(prefix + (entry.reached ? 'reached' : 'near'),{remaining})};
      })});
    } catch {}
  }
  background = {
    attach(owner) { front = owner; reschedule(); },
    detach(owner) { if (front === owner) { front = null; reschedule(); } },
    pendingStatus(signal) {
      return statusRead?.then(() => {
        context.signal.throwIfAborted();
        signal.throwIfAborted();
        return current;
      });
    },
    approveMember, recentlyAnswered, checkIdentity, setStatus, write, refreshStatus,
    action:action => void decide(action),
    refresh,
    written(operation, value) {
      if (['team.login','team.logout','team.handover'].includes(operation)) setStatus(value, true);
    },
    dispose() { clearTimeout(timer); polling?.abort(); pendingAccount = background = undefined; }
  };
  refreshStatus();
  void refresh(initialProps);
  return background;
}
