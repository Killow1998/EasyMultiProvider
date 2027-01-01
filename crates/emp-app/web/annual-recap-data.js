export function buildRecapSummary(year, report) {
  const periods = new Map(report.periods.map(row => [row.start, row]));
  const days = [];
  const date = new Date(year, 0, 1);
  while (date.getFullYear() === year) {
    const start = date.getTime() / 1000;
    const period = periods.get(start);
    const {requests = 0, input_tokens = 0, output_tokens = 0, input_reports = 0, output_reports = 0} = period || {};
    days.push({date: new Date(date), start, requests, tokens: input_tokens + output_tokens,
      inputReports: input_reports, outputReports: output_reports});
    date.setDate(date.getDate() + 1);
    date.setHours(0, 0, 0, 0);
  }
  const active = days.filter(day => day.requests > 0);
  const tokenDays = days.filter(day => day.tokens > 0);
  const peakDay = tokenDays.reduce((best, day) => !best || day.tokens > best.tokens ? day : best, null);
  const peak = peakDay && {date: peakDay.date, tokens: peakDay.tokens, tied: tokenDays.filter(day => day.tokens === peakDay.tokens).length > 1};
  const streak = {length: 0, from: null, to: null};
  let run = 0;
  days.forEach((day, index) => {
    run = day.requests ? run + 1 : 0;
    if (run > streak.length) Object.assign(streak, {length: run, from: days[index - run + 1].date, to: day.date});
  });

  const totals = report.totals;
  const totalTokens = totals.input_tokens + totals.output_tokens;
  const hasTokens = totals.input_reports > 0 || totals.output_reports > 0;
  const partialTokens = hasTokens && totals.reported_requests < totals.requests;
  const partialCache = totals.input_reports < totals.requests || totals.cache_reports < totals.requests;
  const cacheRate = !partialCache && totals.input_tokens > 0 && totals.cached_input_tokens <= totals.input_tokens
    ? totals.cached_input_tokens / totals.input_tokens : null;
  const milestoneTokens = Array.from({length: 10}, (_, index) => 10 ** (index + 6))
    .flatMap(base => [base, base * 2, base * 5]).findLast(value => value <= totalTokens);
  let runningTokens = 0;
  const crossing = milestoneTokens && days.find(day => {
    runningTokens += day.tokens;
    return runningTokens >= milestoneTokens;
  });
  const milestone = crossing ? {date: crossing.date, elapsed: days.indexOf(crossing) + 1, tokens: milestoneTokens} : null;

  const byModel = new Map();
  for (const row of report.series) {
    const name = row.model || '';
    byModel.set(name, (byModel.get(name) || 0) + row.input_tokens + row.output_tokens);
  }
  const models = [...byModel].map(([name, tokens]) => ({name, tokens})).sort((left, right) => right.tokens - left.tokens);
  const quizOptions = models.filter(model => model.name && model.tokens > 0).slice(0, 4);
  const canQuiz = !partialTokens && quizOptions.length > 1 &&
    quizOptions[0].tokens > Math.max(quizOptions[1].tokens, byModel.get('') || 0);

  return {days, activeDays: active.length, firstActive: active[0]?.date, lastActive: active.at(-1)?.date,
    streak, peak, showPeak: tokenDays.length > 1, models, quizOptions: canQuiz ? quizOptions : [],
    totalTokens, hasTokens, partialTokens, cacheRate, partialCache, milestone};
}
