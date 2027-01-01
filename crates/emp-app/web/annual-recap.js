import './copy-annual-recap.js';
import {drawRecapLandscape, recapMark} from './annual-recap-art.js';
import {buildRecapSummary} from './annual-recap-data.js';
import {saveAnnualRecapTicket} from './annual-recap-ticket.js';
import {loadRecapSeries} from './recap-calendar.js';
import {mountRecapOverview} from './recap-overview.js';

const recapStyles = new Map();
function loadStyles(href) {
  if (!recapStyles.has(href)) {
    recapStyles.set(href, new Promise((resolve, reject) => {
      const link = document.createElement('link');
      link.rel = 'stylesheet';
      link.href = href;
      link.onload = resolve;
      link.onerror = () => {
        link.remove();
        recapStyles.delete(href);
        reject(new Error(`Stylesheet unavailable: ${href}`));
      };
      document.head.append(link);
    }));
  }
  return recapStyles.get(href);
}
const arrow = direction => `<svg aria-hidden="true" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8"><path d="${direction === 'left' ? 'M20 12H4m7-7-7 7 7 7' : 'M4 12h16m-7-7 7 7-7 7'}"/></svg>`;
const playIcon = playing => `<svg aria-hidden="true" viewBox="0 0 20 20" fill="currentColor"><path d="${playing ? 'M4 3h4v14H4zM12 3h4v14h-4z' : 'M5 2l12 8-12 8z'}"/></svg>`;

export async function openAnnualRecap(parent, {api, tr, esc, language, signal}) {
  await Promise.all(['/assets/annual-recap.css', '/assets/recap-overview.css'].map(loadStyles));
  const latestYear = latestAnnualRecapYear();
  if (signal.aborted || !parent.isConnected || latestYear === null) return;
  const locale = language === 'en' ? 'en' : 'zh-CN';
  const fullNumber = new Intl.NumberFormat(locale);
  const compactNumber = new Intl.NumberFormat(locale, {notation: 'compact', maximumFractionDigits: 2});
  const percentage = new Intl.NumberFormat(locale, {style: 'percent', maximumFractionDigits: 1});
  const dateFormatter = new Intl.DateTimeFormat(locale, {month: 'long', day: 'numeric'});
  const dateText = date => dateFormatter.format(date);
  const formatNumber = value => value >= 100000 ? compactNumber.format(value) : fullNumber.format(value);
  const copy = (key, values) => esc(tr(key, values));
  const richText = (key, values) => tr(key, {br: '<br>', ...values});
  const emphasis = text => `<em>${esc(text)}</em>`;
  const daysText = count => tr(count === 1 ? 'recap.one_day' : 'recap.days', {count: fullNumber.format(count)});
  const element = document.createElement('dialog');
  element.className = 'annual-recap';
  element.setAttribute('aria-label', tr('reports.annual_recap'));
  element.innerHTML = `<header class="recap-header">
    <div class="recap-brand"><svg viewBox="0 0 85 25" role="img" aria-label="EMP">${recapMark}</svg><span>${copy('reports.annual_recap')}</span></div>
    <form class="recap-year">
      <input name="year" type="number" min="1970" max="${latestYear}" step="1" required value="${latestYear}" aria-label="${copy('recap.year')}">
      <button type="submit" aria-label="${copy('core.apply')}" title="${copy('core.apply')}">${arrow('right')}</button>
    </form>
    <div class="recap-actions">
      <button type="button" data-recap-play aria-pressed="false" hidden></button>
      <button type="button" data-recap-skip hidden>${copy('recap.skip')}</button>
      <button type="button" data-recap-close autofocus>${copy('recap.return')}</button>
    </div>
  </header>
  <div class="recap-stage" data-page="0">
    <svg class="recap-art" data-recap-sky preserveAspectRatio="none" aria-hidden="true"></svg>
    <svg class="recap-art" data-recap-land preserveAspectRatio="none" aria-hidden="true"></svg>
    <div class="recap-shade"></div>
    <div class="recap-story" data-recap-story>
      <p class="report-status" data-report-status role="status" aria-live="polite"></p>
      <button type="button" class="secondary" data-recap-retry hidden>${copy('recap.retry')}</button>
      <div class="recap-kicker" data-recap-kicker></div>
      <h1 data-recap-title aria-live="polite"></h1>
      <p data-recap-description></p><p data-recap-note class="recap-note"></p>
      <div class="recap-choices" data-recap-choices hidden></div>
    </div>
    <article class="recap-ticket" data-recap-ticket hidden aria-label="${copy('recap.ticket')}"></article>
  </div>
  <div data-recap-overview hidden></div>
  <footer class="recap-footer" data-recap-footer hidden>
    <div class="recap-rail" data-recap-rail><span class="recap-stop-count" aria-hidden="true"></span>
      <div class="recap-stops" role="group" aria-label="${copy('recap.stops')}"></div>
    </div>
    <div class="recap-navigation">
      <button type="button" class="recap-prev" aria-label="${copy('recap.previous')}" title="${copy('recap.previous')}">${arrow('left')}</button>
      <button type="button" class="recap-step"></button>
    </div>
  </footer>`;
  const select = selector => element.querySelector(selector);
  const stage = select('.recap-stage'), story = select('[data-recap-story]');
  const ticket = select('[data-recap-ticket]'), overview = select('[data-recap-overview]');
  const title = select('[data-recap-title]'), description = select('[data-recap-description]'), note = select('[data-recap-note]');
  const choices = select('[data-recap-choices]'), kicker = select('[data-recap-kicker]');
  const yearForm = select('.recap-year'), yearInput = yearForm.elements.year;
  const play = select('[data-recap-play]'), skip = select('[data-recap-skip]');
  const next = select('.recap-step'), previous = select('.recap-prev'), rail = select('[data-recap-rail]');
  const stopList = select('.recap-stops'), stopCount = select('.recap-stop-count');
  const retry = select('[data-recap-retry]');
  let year = latestYear, report = null, summary = null, chapters = [], position = 0;
  let guess, playing = false, timer, resize, resumeOverview = false;
  let touchStart;

  const query = createReportQuery({
    api: (year, options) => loadRecapSeries(api, year, options),
    onState: (loading, error, progress) => {
      setReportState(story, loading, error ? tr('recap.failure') : '', tr, progress);
      retry.hidden = !error;
    },
    onResult(result) {
      summary = buildRecapSummary(year, result);
      report = result;
      stopList.replaceChildren();
      if (result.totals.requests) {
        chapters = [
          ['outbound', 0], summary.streak.length > 1 && ['streak', 1], summary.milestone && ['milestone', 2],
          summary.quizOptions.length > 0 && ['quiz', 3], summary.showPeak && ['peak', 4], ['ticket', 5], ['overview', 5],
        ].filter(Boolean);
        chapters.forEach(([key], index) => {
          const button = document.createElement('button');
          button.type = 'button';
          button.setAttribute('aria-label', tr(`recap.${key}`));
          button.title = tr(`recap.${key}`);
          button.onclick = () => go(index);
          stopList.append(button);
        });
      }
      position = resumeOverview && chapters.length ? chapters.length - 1 : 0;
      render();
    },
  });

  function load(selectedYear, keepOverview = false) {
    if (latestAnnualRecapYear() === null) return element.close();
    year = selectedYear;
    resumeOverview = keepOverview;
    report = null;
    summary = null;
    chapters = [];
    position = 0;
    guess = undefined;
    playing = false;
    overview.replaceChildren();
    render();
    void query.run(year);
  }

  function rangeText(from, to) {
    return `${dateText(from)} — ${dateText(to)}`;
  }

  function coverageNotes() {
    const totals = report.totals;
    const notes = [];
    if (summary.partialTokens) notes.push(tr('reports.bill_missing_usage', {count: fullNumber.format(totals.requests - totals.reported_requests)}));
    else if (!summary.hasTokens) notes.push(tr('recap.missing_usage'));
    if (summary.partialCache && summary.hasTokens) notes.push(tr('recap.partial_cache'));
    return notes;
  }

  function ticketData() {
    const metrics = [[formatNumber(report.totals.requests), tr('recap.calls')]];
    if (summary.hasTokens) metrics.push([formatNumber(summary.totalTokens), tr(summary.partialTokens ? 'recap.known_tokens' : 'recap.tokens')]);
    if (summary.cacheRate !== null) metrics.push([percentage.format(summary.cacheRate), tr('recap.cache_rate')]);
    const from = summary.firstActive, to = summary.lastActive;
    const range = from.getTime() === to.getTime() ? tr('recap.recorded_on', {date: dateText(from)})
      : tr('recap.recorded_between', {from: dateText(from), to: dateText(to)});
    const streak = tr(summary.streak.length === 1 ? 'recap_stats.streak_one' : 'recap_stats.streak', {count: summary.streak.length});
    return {year, metrics, range, streak, coverage: coverageNotes(), label: tr('recap.ticket'), source: tr('recap.local'),
      title: tr('recap.ticket_title', {days: daysText(summary.activeDays)})};
  }

  function drawTicket() {
    const data = ticketData();
    ticket.innerHTML = `<div class="recap-ticket-line"><strong>EMP · ${year} · ${esc(data.label)}</strong></div>
      <h1>${esc(data.title)}</h1><p>${esc(data.range)}</p>
      <div class="recap-ticket-numbers">${data.metrics.map(([value, label]) => `<div><b>${esc(value)}</b>${esc(label)}</div>`).join('')}</div>
      ${data.coverage.map(message => `<p>${esc(message)}</p>`).join('')}
      <div class="recap-ticket-stub recap-ticket-line"><span class="recap-barcode" aria-hidden="true"></span>
        <button type="button" class="recap-save" title="${copy('recap.saved_notice')}">${copy('recap.save')}</button>
      </div><p class="recap-save-message" role="status"></p>`;
    ticket.querySelector('button').onclick = async () => {
      try { await saveAnnualRecapTicket(data); }
      catch { ticket.querySelector('.recap-save-message').textContent = tr('recap.save_error'); }
    };
  }

  function storyContent(stop) {
    const {activeDays, firstActive, lastActive, streak, milestone, quizOptions, peak, totalTokens, partialTokens} = summary;
    let line = '', headline = '', detail = '', caption = '';
    if (stop === 'outbound') {
      line = `${year} / ${tr('recap.local')}`;
      headline = richText('recap.outbound_title', {days: emphasis(daysText(activeDays))});
      detail = tr(activeDays === 1 ? 'recap.outbound_single' : 'recap.outbound_desc', {
        days: fullNumber.format(activeDays), calls: fullNumber.format(report.totals.requests),
      });
      caption = firstActive.getTime() === lastActive.getTime() ? tr('recap.recorded_on', {date: dateText(firstActive)})
        : tr('recap.recorded_between', {from: dateText(firstActive), to: dateText(lastActive)});
    } else if (stop === 'streak') {
      line = `${tr('recap.streak')} / ${rangeText(streak.from, streak.to)}`;
      headline = richText('recap.streak_title', {days: emphasis(daysText(streak.length))});
      detail = tr('recap.streak_desc');
    } else if (stop === 'milestone') {
      line = `${tr('recap.milestone')} / ${dateText(milestone.date)}`;
      const tokens = tr('recap.token_count', {tokens: compactNumber.format(milestone.tokens)});
      headline = richText('recap.milestone_title', {tokens: emphasis(tokens)});
      detail = tr('recap.milestone_desc', {days: daysText(milestone.elapsed)});
    } else if (stop === 'quiz') {
      line = tr('recap.quiz');
      if (guess === undefined) return [line, richText('recap.quiz_title'), '', ''];
      const leader = quizOptions[0];
      const model = `<em class="recap-model" title="${esc(leader.name)}">${esc(leader.name)}</em>`;
      headline = richText(guess === leader.name ? 'recap.quiz_correct' : 'recap.quiz_other', {model});
      detail = tr('recap.quiz_desc', {share: percentage.format(leader.tokens / totalTokens)});
    } else if (stop === 'peak') {
      line = tr('recap.peak');
      headline = richText('recap.peak_title', {date: emphasis(dateText(peak.date))});
      detail = tr(peak.tied ? 'recap.peak_tied' : 'recap.peak_desc', {tokens: tr('recap.token_count', {tokens: fullNumber.format(peak.tokens)})});
      if (milestone?.date.getTime() === peak.date.getTime()) {
        const tokens = tr('recap.token_count', {tokens: compactNumber.format(milestone.tokens)});
        detail += ' ' + tr('recap.peak_crossing', {tokens});
      }
    }
    if (partialTokens && (stop === 'milestone' || stop === 'peak')) caption = coverageNotes()[0];
    return [line, headline, detail, caption];
  }

  function drawStory(stop) {
    const [line, headline, detail, caption] = stop ? storyContent(stop) : [
      `${year} / ${tr('recap.local')}`, report ? copy('recap.empty') : '', report ? tr('recap.empty_hint') : '', '',
    ];
    kicker.textContent = line;
    title.innerHTML = headline;
    description.textContent = detail;
    note.textContent = caption;
    choices.hidden = stop !== 'quiz' || guess !== undefined;
    choices.replaceChildren();
    if (choices.hidden) return;
    const options = summary.quizOptions;
    const first = year % options.length;
    [...options.slice(first), ...options.slice(0, first)].forEach(({name}) => {
      const button = document.createElement('button');
      button.type = 'button';
      button.textContent = button.title = name;
      button.onclick = () => { guess = name; render(); next.focus({preventScroll: true}); };
      choices.append(button);
    });
  }

  function schedule() {
    clearTimeout(timer);
    const stop = chapters[position]?.[0];
    play.hidden = !stop || stop === 'ticket' || stop === 'overview';
    if (play.hidden) playing = false;
    play.innerHTML = playIcon(playing) + copy(playing ? 'recap.pause' : 'recap.play');
    play.setAttribute('aria-pressed', String(playing));
    element.toggleAttribute('data-playing', playing);
    if (playing) timer = setTimeout(advance, stop === 'quiz' && guess === undefined ? 9500 : 7400);
  }

  function render() {
    const [stop, scene] = chapters[position] || ['', 0];
    const onOverview = stop === 'overview', onTicket = stop === 'ticket';
    const focused = document.activeElement;
    element.dataset.page = stage.dataset.page = scene;
    element.toggleAttribute('data-overview', onOverview);
    stage.hidden = onOverview;
    overview.hidden = !onOverview;
    story.hidden = onTicket;
    ticket.hidden = !onTicket;
    select('[data-recap-footer]').hidden = !stop;
    skip.hidden = !stop || onOverview;
    rail.hidden = onOverview;
    previous.hidden = position === 0;
    next.innerHTML = copy(onOverview ? 'recap.replay' : onTicket ? 'recap.overview' : stop === 'outbound' ? 'recap.start'
      : stop === 'quiz' && guess === undefined ? 'recap.quiz_answer' : 'recap.next') + arrow('right');
    stopCount.textContent = `${String(position + 1).padStart(2, '0')} / ${String(chapters.length).padStart(2, '0')}`;
    [...stopList.children].forEach((button, index) => {
      if (position === index) button.setAttribute('aria-current', 'step');
      else button.removeAttribute('aria-current');
      button.classList.toggle('recap-ahead', index > position);
    });
    if (onOverview) {
      if (!overview.firstChild) mountRecapOverview(overview, {year, report, summary, tr, esc, locale});
    } else {
      if (onTicket) drawTicket();
      else drawStory(stop);
      drawRecapLandscape(stage, scene);
    }
    schedule();
    if (stop && (!focused.isConnected || (element.contains(focused) && focused.closest('[hidden]')))) {
      next.focus({preventScroll: true});
    }
  }

  function go(index) {
    position = index;
    render();
    element.scrollTop = 0;
    if (!overview.hidden) {
      overview.tabIndex = -1;
      overview.focus({preventScroll: true});
    }
  }

  function advance() {
    const stop = chapters[position]?.[0];
    if (!stop) return;
    if (stop === 'quiz' && guess === undefined) {
      guess = null;
      render();
    } else if (stop === 'overview') {
      guess = undefined;
      go(0);
    } else go(position + 1);
  }

  function back() {
    if (chapters[position]?.[0] === 'quiz' && guess !== undefined) {
      guess = undefined;
      render();
    } else if (position > 0) go(position - 1);
  }

  function pause() { playing = false; schedule(); }

  yearForm.onsubmit = event => {
    event.preventDefault();
    const newYear = yearInput.valueAsNumber;
    if (newYear !== year || (!report && !retry.hidden)) load(newYear, !overview.hidden || resumeOverview);
  };
  retry.onclick = () => load(year, resumeOverview);
  previous.onclick = back;
  next.onclick = advance;
  skip.onclick = () => go(chapters.length - 1);
  play.onclick = () => { playing = !playing; schedule(); };
  select('[data-recap-close]').onclick = () => element.close();
  element.addEventListener('keydown', event => {
    event.stopPropagation();
    if (event.defaultPrevented || event.altKey || event.ctrlKey || event.metaKey || !overview.hidden ||
      event.target.closest('input, select, textarea, [contenteditable]')) return;
    if (event.key === 'ArrowRight' || event.key === 'ArrowLeft') {
      event.preventDefault();
      if (event.key === 'ArrowRight') advance();
      else back();
    }
  });
  stage.addEventListener('touchstart', event => {
    touchStart = event.target.closest('button, input') || event.touches.length !== 1 ? null : event.touches[0];
  }, {passive: true});
  stage.addEventListener('touchend', event => {
    if (!touchStart) return;
    const {clientX, clientY} = event.changedTouches[0];
    const dx = clientX - touchStart.clientX, dy = clientY - touchStart.clientY;
    touchStart = null;
    if (Math.abs(dx) < 55 || Math.abs(dy) > 58) return;
    if (dx < 0) advance();
    else back();
  }, {passive: true});
  stage.addEventListener('touchcancel', () => { touchStart = null; }, {passive: true});
  const onVisibility = () => { if (document.hidden) pause(); };
  document.addEventListener('visibilitychange', onVisibility);
  const observer = new ResizeObserver(() => {
    cancelAnimationFrame(resize);
    resize = requestAnimationFrame(() => drawRecapLandscape(stage, Number(stage.dataset.page)));
  });
  observer.observe(stage);
  document.body.append(element);
  element.showModal();
  load(year);

  return new Promise(resolve => {
    const finish = () => {
      clearTimeout(timer);
      cancelAnimationFrame(resize);
      observer.disconnect();
      document.removeEventListener('visibilitychange', onVisibility);
      signal.removeEventListener('abort', finish);
      query.cancel();
      element.removeEventListener('close', finish);
      if (element.open) element.close();
      element.remove();
      resolve();
    };
    element.addEventListener('close', finish, {once: true});
    signal.addEventListener('abort', finish, {once: true});
  });
}
