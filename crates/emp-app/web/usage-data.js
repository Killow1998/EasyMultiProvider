function createUsageValues({tr,esc,number}) {
  const format=(value,html,partial)=>value[html?'html':'text']+(partial?'\u00a0*':'');
  const count=(row,field,coverage,html=true)=>{
    if (!row[coverage]) return '—';
    const partial=row[coverage]<row.requests;
    const help=!partial ? '' : coverage.startsWith('cache') ? tr('reports.bill_partial_cache') : tr('reports.bill_missing_usage',{count:number(row.requests-row[coverage])});
    return format(compactUsage(row[field],false,help),html,partial);
  };
  const tokens=(row,html=true)=>row.input_reports || row.output_reports
    ? format(compactUsage(row.input_tokens+row.output_tokens),html,row.reported_requests<row.requests) : '—';
  const usd=(row,html=true)=>row.priced_requests && row.requests>(row.unpriced_requests || 0)
    ? format(compactUsage(row.cost_nanos/1e9,true),html,row.unpriced_requests) : '—';
  function renderTable(columns, rows, {attribute='', empty=tr('reports.no_usage_in_this_period')}={}) {
    const labels=columns.map(label=>esc(label));
    const headings=labels.map(label=>`<th scope="col">${label}</th>`).join('');
    const body=rows.map(({category,cells})=>{
      const heading=category ? `<tr class="presentation-usage-category"><th colspan="${columns.length}">${esc(category)}</th></tr>` : '';
      const [name,...values]=cells;
      const details=values.map((value,i)=>`<td data-label="${labels[i+1]}">${value}</td>`).join('');
      return `${heading}<tr><td>${name}</td>${details}</tr>`;
    }).join('');
    return `<div class="usage-table usage-breakdown"><table ${attribute}><thead><tr>${headings}</tr></thead>
      <tbody>${body || `<tr><td colspan="${columns.length}">${esc(empty)}</td></tr>`}</tbody></table></div>`;
  }
  return {count,tokens,usd,renderTable};
}

function createUsageData({tr,esc,number,serviceName}) {
  const palette = ['#537de0','#279e9b','#c98730','#a371ce','#d2637d','#559746','#d65c46','#b0942d'];
  const serviceColors = new Map();
  const key = row => JSON.stringify([row.category,row.owner]);
  const service = row => /^service-[a-f0-9]{8}$/i.test(row.owner_name || row.owner || '') ? serviceName(row.owner) : row.owner_name || (String(row.owner).startsWith('history:') ? tr("reports.unlinked_historical_usage")+' · '+row.owner.slice(8) : /^(account|credential):/.test(row.owner) ? tr("reports.unlinked_account") : row.category === 'native' ? 'Native' : row.owner || tr("reports.unlinked"));
  const category = value => ({native:'Codex · Native',subscription:tr("reports.codex_subscription"),external:tr("reports.external_providers"),unknown:tr("reports.unlinked")})[value] || value;
  const values=createUsageValues({tr,esc,number}), {count,usd}=values;
  const colorIndex = value => [...value].reduce((n,c) => (n*31+c.codePointAt(0))>>>0,0)%palette.length;
  const color = value => palette[colorIndex(value)];
  function registerServices(report) {
    const used = new Set(serviceColors.values());
    const ids = [...new Set([...(report.groups || []),...(report.series || [])].map(key))].sort();
    for (const id of ids) {
      if (serviceColors.has(id)) continue;
      const start = colorIndex(id), choices = [...palette.slice(start),...palette.slice(0,start)];
      const selected = choices.find(value => !used.has(value)) || palette[start];
      serviceColors.set(id,selected); used.add(selected);
    }
  }
  function chart(report,metric,grouping) {
    registerServices(report);
    const count = Math.ceil((report.end-report.start)/report.bucket), groups = new Map();
    for (const row of report.series) {
      const id = grouping === 'services' ? key(row) : grouping === 'models' ? row.model : 'all';
      if (!groups.has(id)) groups.set(id,{label:grouping === 'services' ? service(row) : grouping === 'models' ? (row.model || '—') : tr("reports.total_usage"),color:grouping === 'none' ? 'var(--accent)' : grouping === 'services' ? serviceColors.get(id) : color(id),values:Array(count).fill(0)});
      const index = Math.round((row.start-report.start)/report.bucket);
      groups.get(id).values[index] += metric === 'tokens' ? row.input_tokens+row.output_tokens : row.cost_nanos;
    }
    const series = [...groups.values()].sort((a,b) => a.label.localeCompare(b.label));
    const periods = Array.from({length:count},(_,i) => ({start:report.start+i*report.bucket,[metric]:series.reduce((n,item) => n+item.values[i],0),requests:report.periods.find(row => Math.round((row.start-report.start)/report.bucket) === i)?.requests || 0}));
    return {...report,periods,chartSeries:series};
  }
  function table(report,mode) {
    const groups = new Map();
    const fields=['input_tokens','output_tokens','cached_input_tokens','cost_nanos','requests','priced_requests','unpriced_requests','reported_requests','input_reports','output_reports','cache_reports'];
    for (const row of report.groups) {
      const id = JSON.stringify([row.category,row.owner,...(mode === 'models' ? [row.model] : [])]);
      if (!groups.has(id)) groups.set(id,{...row,...Object.fromEntries(fields.map(field=>[field,0]))});
      for (const field of fields) groups.get(id)[field]+=row[field] || 0;
    }
    const rows=[...groups.values()].sort((a,b) => a.category.localeCompare(b.category)||service(a).localeCompare(service(b))||a.model.localeCompare(b.model));
    const byModel=mode==='models';
    const columns=[tr(byModel ? 'reports.model_service' : 'reports.service'),tr('reports.records_2'),
      tr('services.input'),tr('services.output'),tr('reports.cache_read'),'API · USD'];
    return values.renderTable(columns,rows.map((row,index)=>{
      const title=byModel ? row.model || '—' : service(row);
      const subtitle=byModel ? service(row) : row.owner_email;
      return {
        category:row.category!==rows[index-1]?.category ? category(row.category) : '',
        cells:[
          `<strong>${esc(title)}</strong>${subtitle ? `<small>${esc(subtitle)}</small>` : ''}`,
          number(row.requests),count(row,'input_tokens','input_reports'),count(row,'output_tokens','output_reports'),
          count(row,'cached_input_tokens','cache_reports'),usd(row)
        ]
      };
    }));
  }
  return {chart,table,...values};
}
