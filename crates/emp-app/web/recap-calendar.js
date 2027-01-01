export async function loadRecapSeries(api, year, options) {
  const midnight = day => new Date(year, 0, day).getTime() / 1000;
  const dayStart = seconds => new Date(seconds * 1000).setHours(0, 0, 0, 0) / 1000;
  const start = midnight(1);
  const end = new Date(year + 1, 0, 1).getTime() / 1000;
  const days = new Map();
  const series = [];
  const totals = {};
  let from = start;
  let previous = start;
  for (let day = 2; previous < end; day++) {
    const until = midnight(day);
    const regularDay = until - previous === 86400;
    previous = until;
    if ((regularDay && until < end) || until === from) continue;
    options.signal.throwIfAborted();
    const params = new URLSearchParams({series:true, start:from, end:until});
    const report = await api('/api/usage?' + params, options);
    const fields = Object.keys(report.totals);
    for (const field of fields) totals[field] = (totals[field] ?? 0) + report.totals[field];
    for (const row of report.periods) {
      const date = dayStart(row.start);
      const existing = days.get(date);
      if (existing) {
        for (const field of fields) existing[field] += row[field];
      } else {
        days.set(date, {...row, start:date});
      }
    }
    for (const row of report.series) {
      const entry = {start:dayStart(row.start), model:row.model};
      for (const field of fields) entry[field] = row[field];
      series.push(entry);
    }
    from = until;
  }
  return {start, end, series, periods:[...days.values()], totals};
}
