export function mountRecapOverview(root, {year, report, summary, tr, esc, locale}) {
  const {days, activeDays, streak, models, totalTokens, partialTokens, cacheRate, partialCache} = summary;
  const counts = new Intl.NumberFormat(locale);
  const compact = new Intl.NumberFormat(locale, {notation:'compact', maximumFractionDigits:2});
  const percentage = new Intl.NumberFormat(locale, {style:'percent', minimumFractionDigits:1, maximumFractionDigits:1});
  const monthName = new Intl.DateTimeFormat(locale, {month:'long'});
  const dayName = new Intl.DateTimeFormat(locale, {month:'short', day:'numeric'});
  const showTokens = totalTokens > 0;
  const amount = day => showTokens ? day.tokens : day.requests;
  const months = Array(12).fill(0);
  for (const day of days) months[day.date.getMonth()] += amount(day);
  const highest = Math.max(...months);
  const bestMonth = monthName.format(new Date(year, months.indexOf(highest), 1));
  const bars = months.map((n, index) => {
    const label = monthName.format(new Date(year, index, 1)) + ' · ' +
      (showTokens ? counts.format(n) + ' Token' : tr('recap_stats.call_count', {count:counts.format(n)}));
    return `<span title="${esc(label)}" role="img" aria-label="${esc(label)}"><i style="--height:${n / (highest || 1)}"></i>${index+1}</span>`;
  }).join('');
  const metric = (label, value, hint, exact = value, help = '') =>
    `<div><span>${label}${help ? shadowHelp(help) : ''}</span><strong title="${esc(exact)}">${value}</strong><small>${hint}</small></div>`;
  const calls = report.totals.requests;
  const average = counts.format(Math.round(calls / (activeDays || 1)));
  const total = summary.hasTokens ? compact.format(totalTokens) : '—';
  const tokenHint = !summary.hasTokens ? tr('recap_stats.no_report') :
    partialTokens ? tr('recap_stats.reported') : tr('recap_stats.input_output');
  const tokenHelp = partialTokens ? tr('recap.partial_usage', {count:counts.format(calls - report.totals.reported_requests)}) :
    !summary.hasTokens ? tr('recap.missing_usage') : '';
  const scale = Array.from({length:6}, (_,i) => `<i data-heat="${i}"></i>`).join('');
  root.innerHTML = `
    <article class="annual-stats">
      <div class="annual-banner">
        <div>
          <div>${year} · ${tr('recap_stats.active')}</div>
          <b>${counts.format(activeDays)}</b>
          <div>${tr(streak.length === 1 ? 'recap_stats.streak_one' : 'recap_stats.streak',{count:streak.length})}${showTokens ? ' · ' + tr('recap_stats.best_month',{month:bestMonth}) : ''}</div>
        </div>
        <div class="annual-months" role="group" aria-label="${tr('recap_stats.monthly')}">${bars}</div>
      </div>
      <div class="annual-metrics">
        ${metric(tr('recap_stats.calls'), calls < 1000000 ? counts.format(calls) : compact.format(calls), tr('recap_stats.daily_average',{count:average}), counts.format(calls))}
        ${metric('Tokens', total, tokenHint, summary.hasTokens ? counts.format(totalTokens) : '—', tokenHelp)}
        ${metric(tr('recap_stats.cache'), cacheRate == null ? '—' : percentage.format(cacheRate), tr('recap_stats.cache_ratio'), undefined, partialCache ? tr('recap.partial_cache') : '')}
      </div>
      <section>
        <div class="annual-row">
          <h3>${showTokens ? tr('recap_stats.daily') : tr('recap_stats.daily_calls')}</h3>
          <div class="annual-scale" aria-hidden="true">${tr('recap_stats.less')}${scale}${tr('recap_stats.more')}</div>
        </div>
        <div class="annual-days" role="group" aria-label="${tr('recap_stats.day_keys')}"></div>
        <output aria-live="polite"></output>
      </section>
      ${showTokens ? `<section>
        <div class="annual-row">
          <h3>${tr('recap_stats.by_model')}</h3>
          <label><input type="checkbox" checked>${tr('recap_stats.show_models')}</label>
        </div>
        <div class="annual-models"></div>
      </section>` : ''}
      <div class="annual-row annual-end">
        <span>${tr('recap_stats.local')}</span>
        <button class="secondary" type="button">${tr('recap_stats.print')}</button>
      </div>
    </article>`;
  const calendar = root.querySelector('.annual-days');
  const peek = root.querySelector('output');
  const peak = Math.max(...days.map(amount));
  const offset = (days[0].date.getDay()+6)%7;
  calendar.style.setProperty('--weeks', Math.ceil((offset+days.length)/7));
  const cells = [];
  let current = days.findIndex(day => amount(day) === peak);
  for (const [i,day] of days.entries()) {
    const button = document.createElement('button');
    button.type = 'button';
    button.tabIndex = -1;
    if (!i) button.style.gridRowStart = String(offset+1);
    const value = amount(day);
    button.dataset.heat = value ? Math.ceil(Math.sqrt(value/peak)*5) : 0;
    const details = [dayName.format(day.date)];
    if (day.requests) {
      details.push(tr('recap_stats.call_count',{count:counts.format(day.requests)}));
      details.push(day.inputReports || day.outputReports ? counts.format(day.tokens) + ' Token' : tr('recap_stats.no_report'));
    } else {
      details.push(tr('recap_stats.no_records'));
    }
    button.setAttribute('aria-label',details.join(' · '));
    const show = () => { peek.textContent = button.getAttribute('aria-label'); };
    button.onpointerenter = show;
    button.onclick = show;
    button.onfocus = () => {
      cells[current].tabIndex = -1;
      current = i;
      button.tabIndex = 0;
      show();
    };
    button.onkeydown = event => {
      const step = {ArrowLeft:-7,ArrowRight:7,ArrowUp:-1,ArrowDown:1}[event.key];
      if (!step) return;
      event.preventDefault();
      event.stopPropagation();
      cells[i+step]?.focus();
    };
    cells.push(button);
    calendar.append(button);
  }
  cells[current].tabIndex = 0;
  peek.textContent = cells[current].getAttribute('aria-label');
  const toggle = root.querySelector('input');
  if (toggle) {
    const rank = root.querySelector('.annual-models');
    const showModels = () => {
      rank.innerHTML = models.map(({name,tokens},index) => {
        const label = toggle.checked && name ? name : tr('recap_stats.model',{count:index+1});
        const share = tokens / totalTokens;
        return `<div>
          <div class="annual-row"><b>${esc(label)}</b><span title="${counts.format(tokens)} Token">${percentage.format(share)}</span></div>
          <div class="annual-track"><i style="width:${share*100}%"></i></div>
        </div>`;
      }).join('');
    };
    toggle.onchange = showModels;
    showModels();
  }
  root.querySelector('.annual-end button').onclick = () => window.print();
}
