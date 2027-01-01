const {test} = require('node:test');
const assert = require('node:assert/strict');

test('annual usage reanchors daily buckets after DST and merges the last hour of a 25-hour day', async t => {
  const {loadRecapSeries} = await import('../web/recap-calendar.js');
  const original = process.env.TZ;
  t.after(() => {
    if (original === undefined) delete process.env.TZ;
    else process.env.TZ = original;
  });
  process.env.TZ = 'America/New_York';
  const seconds = iso => Date.parse(iso) / 1000;
  const ranges = [];
  async function api(path) {
    const params = new URL(path, 'http://localhost').searchParams;
    const start = Number(params.get('start')), end = Number(params.get('end'));
    ranges.push([start, end]);
    const periods = [
      '2024-02-29T00:00:00-05:00',
      '2024-03-11T00:00:00-04:00',
      '2024-11-03T00:00:00-04:00',
      '2024-11-03T23:00:00-05:00',
      '2024-11-04T00:00:00-05:00',
    ].map(seconds).filter(time => time >= start && time < end)
      .map(start => ({start, requests:1, input_tokens:10, output_tokens:1}));
    const n = periods.length;
    const series = periods.map(period => ({...period, model:'demo', owner:'private'}));
    return {periods, series, totals:{requests:n,input_tokens:n*10,output_tokens:n}};
  }
  const report = await loadRecapSeries(api, 2024, {signal:new AbortController().signal});
  const jan = seconds('2024-01-01T00:00:00-05:00'), spring = seconds('2024-03-11T00:00:00-04:00');
  const fall = seconds('2024-11-04T00:00:00-05:00'), end = seconds('2025-01-01T00:00:00-05:00');
  assert.deepEqual(ranges, [[jan,spring],[spring,fall],[fall,end]]);
  assert.deepEqual(report.periods.map(row => row.requests), [1,1,2,1]);
  assert.equal(report.periods[2].input_tokens, 20);
  assert.equal(report.periods[2].start, fall - 25*3600);
  assert.equal(report.totals.requests, 5);
  assert.equal(report.totals.output_tokens, 5);
  assert.equal(report.series.some(row => 'owner' in row), false);
});
