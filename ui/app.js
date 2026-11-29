/* Stock Sentinel · 前端逻辑（B1 时刻牌骨架，接真实接口） */
const $ = (s, r = document) => r.querySelector(s);
const $$ = (s, r = document) => [...r.querySelectorAll(s)];
// 历史别名：老代码里写成了三个 $，之前一直是抛异常没人发现
const $$$ = $$;
const esc = s => String(s ?? '').replace(/[&<>"']/g, c => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));
const num = n => (n == null || Number.isNaN(n)) ? '—' : Number(n).toLocaleString('zh-CN');

// ───────── 工具 ─────────
async function api(path, opt) {
  const r = await fetch(path, opt && { ...opt, headers: { 'content-type': 'application/json', ...(opt.headers || {}) } });
  if (!r.ok) { let m = ''; try { m = (await r.json()).error || ''; } catch { } throw new Error(m || `${r.status}`); }
  return r.json();
}
let toastT;
function toast(msg, bad) { const t = $('#toast'); t.textContent = msg; t.className = 'toast show' + (bad ? ' bad' : ''); clearTimeout(toastT); toastT = setTimeout(() => t.className = 'toast', 2600); }
function ago(iso) { if (!iso) return '—'; const s = (Date.now() - new Date(iso).getTime()) / 1e3; if (s < 60) return Math.round(s) + ' 秒前'; if (s < 3600) return Math.round(s / 60) + ' 分钟前'; if (s < 86400) return Math.round(s / 3600) + ' 小时前'; return Math.round(s / 86400) + ' 天前'; }
function hm(iso) { if (!iso) return ''; const d = new Date(iso); return d.toTimeString().slice(0, 5); }
function money(p) { if (!p || p.usd_monthly == null) return '—'; return '$' + Number(p.usd_monthly).toFixed(2); }
function specTxt(s) { if (!s) return '—'; const r = []; if (s.cpu != null) r.push(s.cpu + 'C'); if (s.ram_mb != null) r.push(s.ram_mb >= 1024 ? (s.ram_mb / 1024) + 'G' : s.ram_mb + 'M'); if (s.disk_gb != null) r.push(s.disk_gb + 'G'); if (s.port_mbps != null) r.push(s.port_mbps + 'M'); if (s.traffic_gb != null) r.push(s.traffic_unlimited ? '不限量' : (s.traffic_gb >= 1000 ? (s.traffic_gb / 1000) + 'T' : s.traffic_gb + 'G')); return r.join(' '); }
function stockTag(s) { const k = s === 'in_stock' ? 'in' : s === 'sold_out' ? 'out' : 'unk'; return `<span class="tag ${k}">${s === 'in_stock' ? '有货' : s === 'sold_out' ? '缺货' : '未知'}</span>`; }
function orderTag(s) { const m = { pending_payment: ['ok-t', '等我付'], needs_check: ['bad-t', '要看一眼'], auth_failed: ['bad-t', '登录失效'], placing: ['pending', '下单中'], skipped: ['dim', '没下单'], paid: ['ok-t', '已付'], cancelled: ['dim', '已撤'] }; const [c, t] = m[s] || ['dim', s]; return `<span class="tag ${c}">${t}</span>`; }
function acctTag(s) { const m = { verified: ['ok-t', '已验证'], unverified: ['pending', '没验证'], auth_failed: ['bad-t', '已失效'] }; const [c, t] = m[s] || ['dim', s]; return `<span class="tag ${c}">${t}</span>`; }

// ───────── 「去买」直链规则（全部实测过，别改） ─────────
const BUY = {
  raksmart: (p) => `https://billing.raksmart.com/ec/price?pid=1889&configoption[29330]=${(p.key.split(':')[1] || '322485')}`,
  bwh: (p) => `https://bwh81.net/cart.php?a=add&pid=${p.key.replace(/^bwh-/, '')}`,
  dmit: (p) => `https://www.dmit.io/cart.php?a=add&pid=${p.key.replace(/^dmit-/, '')}`,
  vps: (p) => `https://vps.hosting/?cmd=cart&action=add&id=${p.key.replace(/^vps-/, '')}`,
};
const buyHref = p => (BUY[p.merchant_id] ? BUY[p.merchant_id](p) : p.url) || '';

// ───────── 状态 ─────────
const S = { tab: 'overview', ov: null, merchants: [], products: [], targets: [], rules: [], accounts: [], orders: [], events: [], settings: null, f: { in: 'all', max: '', q: '', mid: '' }, limit: 40, acct: null };
const NAME = () => Object.fromEntries(S.merchants.map(m => [m.id, m.name]));

function setTab(t) { S.tab = t; $$('#nav a').forEach(a => a.classList.toggle('on', a.dataset.tab === t)); render(); }

// ───────── 总览 ─────────
async function loadOverview() {
  const o = await api('/api/overview'); S.ov = o; S.merchants = o.merchants; S.orders = o.orders; S.events = o.events; S.acct = o.notify_configured;
  $$('#nav .n').forEach(i => { const k = i.id.slice(2); i.textContent = (k === 'stock' ? o.totals.in_stock : k === 'targets' ? o.totals.targets : k === 'orders' ? o.orders.length : k === 'events' ? o.events.length : '') || ''; });
  $('#n-stock').textContent = o.totals.in_stock || ''; $('#n-targets').textContent = o.totals.targets || ''; $('#n-orders').textContent = o.orders.length || ''; $('#n-events').textContent = o.events.length || '';
}
const mOk = m => m.enabled && !m.last_err && (m.consecutive_failures ?? 0) === 0;
function mcard(m) {
  return `<tr><td><b>${esc(m.name)}</b> <span class="id">${esc(m.id)}</span></td>
  <td><span class="meter"><i style="width:${m.total ? Math.round(m.in_stock / m.total * 100) : 0}%"></i></span><span class="num">${m.in_stock}</span><span class="id"> / ${m.total}</span></td>
  <td class="r num">${m.poll_interval_s}s</td><td class="r num">${m.last_latency_ms ?? '—'} ms</td><td class="r">${ago(m.last_ok)}</td><td class="r"><span class="tag ${mOk(m) ? 'in' : 'out'}">${mOk(m) ? '正常' : m.enabled ? '异常' : '停用'}</span>${!mOk(m) && m.last_err ? `<div class="id" style="max-width:180px;overflow:hidden;text-overflow:ellipsis;white-space:nowrap" title="${esc(m.last_err)}">${esc(m.last_err)}</div>` : ''}</td></tr>`;
}
function evRow(e) { return `<div class="ev"><span class="t">${hm(e.ts)}</span><span><b>${e.kind === 'restock' ? '补货' : '售罄'}</b> ${esc(e.merchant_id)}<small>${esc(e.product_name)}${e.detail ? '，' + esc(e.detail) : ''}</small></span></div>`; }

async function loadStock() {
  // axum 的 Option<i64>/Option<f64> 不接受空串：没填的参数整个不带
  const q = new URLSearchParams();
  if (S.f.in === 'in') q.set('in_stock', '1'); else if (S.f.in === 'out') q.set('in_stock', '0');
  if (S.f.max !== '') q.set('max_price', S.f.max);
  if (S.f.q) q.set('q', S.f.q);
  const r = await api('/api/products?' + q.toString());
  S.products = Array.isArray(r) ? r : (r.products || []);
}
// 规格拆成小标签：CPU / 内存 / 盘 / 带宽 / 流量
function specChips(sp) {
  if (!sp) return '';
  const out = [];
  if (sp.cpu) out.push(sp.cpu);
  if (sp.ram_mb) out.push(sp.ram_mb >= 1024 ? (sp.ram_mb / 1024).toFixed(sp.ram_mb % 1024 ? 1 : 0) + 'G' : sp.ram_mb + 'M');
  if (sp.disk_gb) out.push((sp.disk_type ? sp.disk_type.toUpperCase() + ' ' : '') + sp.disk_gb + 'G');
  if (sp.port_mbps) out.push(sp.port_mbps + 'M');
  if (sp.traffic_unlimited) out.push('流量不限'); else if (sp.traffic_gb) out.push(sp.traffic_gb + 'G');
  if (sp.location) out.push(sp.location);
  if (sp.ipv4) out.push(sp.ipv4 + ' IPv4');
  return out.map(x => `<span class="chip">${esc(x)}</span>`).join('');
}

// 一张卡片：把这条套餐能说的是什么一次说完
function pCard(p) {
  const price = p.price && p.price.usd_monthly != null ? money(p.price) : '—';
  const CYC = { month: '月', monthly: '月', year: '年', annually: '年', annual: '年', quarter: '季', quarterly: '季', semiannual: '半年', semiannually: '半年' };
  const cyc = p.price && p.price.cycle ? `/${CYC[p.price.cycle] || p.price.cycle}` : '';
  const raw = p.price && p.price.raw ? p.price.raw : '';
  return `<article class="card ${p.status === 'in_stock' ? 'ok' : p.status === 'sold_out' ? 'no' : 'unk'}">
  <header>
    <div class="ttl"><b>${esc(p.name)}</b>${p.line ? `<span class="line">${esc(p.line)}</span>` : ''}</div>
    ${stockTag(p.status)}
  </header>
  <div class="price"><b>${price}</b><small>${cyc}</small>${raw && raw !== price + cyc ? `<span class="raw">${esc(raw)}</span>` : ''}</div>
  <div class="chips">${specChips(p.spec) || '<span class="chip dim">规格未给出</span>'}</div>
  <footer>
    <span class="meta">${esc(NAME()[p.merchant_id] || p.merchant_id)}<i>·</i>${esc(p.key)}<i>·</i>${ago(p.last_checked_at)}</span>
    <span class="ops"><a class="btn buy" href="${esc(buyHref(p))}" target="_blank" rel="noopener">去买</a><button class="btn watch" data-watch="${esc(p.merchant_id)}|${esc(p.key)}">监听</button></span>
  </footer>
</article>`;
}

function renderProducts() {
  const seen = S.products.filter(p => !S.f.mid || p.merchant_id === S.f.mid);
  const list = seen.slice().sort((a, b) => (a.status === 'in_stock' ? -1 : 1) - (b.status === 'in_stock' ? -1 : 1) || ((a.price?.usd_monthly ?? 9e9) - (b.price?.usd_monthly ?? 9e9)));
  const shown = list.slice(0, S.limit);
  const box = $('#cards');
  if (box) box.innerHTML = shown.map(pCard).join('') || '<div class="none">这个筛选下没有套餐。</div>';
  const c = $('#count'); if (c) c.textContent = `${list.length} 款，显示 ${shown.length}`;
}

function renderOverview() {
  const o = S.ov, due = S.orders.filter(x => ['pending_payment', 'needs_check', 'auth_failed'].includes(x.status));
  const dueHtml = due.length ? `<div class="due">${due.map(x => `<span>${orderTag(x.status)} <b>${esc(x.product_name)}</b> <span class="num">${esc(x.price_text || '')}</span>${x.status === 'pending_payment' && x.pay_url ? ` <a class="go" href="${esc(x.pay_url)}" target="_blank" rel="noopener">去付款</a>` : ''}</span>`).join('')}</div>` : `<div class="due-none">没有等我付的单。</div>`;
  $('#view').innerHTML = `
  <div class="cols"><div class="col-main">
    <div class="hd"><h2>总览</h2><span class="muted">${new Date().toLocaleDateString('zh-CN', { month: 'long', day: 'numeric', weekday: 'short' })}，${S.merchants.length} 家，${o.totals.products} 款</span></div>
    ${dueHtml}
    <div class="hd"><h2>四家</h2><span class="muted">上次成功抓取与当前有货数</span></div>
    <table class="mtable"><thead><tr><th>商家</th><th>有货</th><th class="r">间隔</th><th class="r">时延</th><th class="r">上次成功</th><th class="r">状态</th></tr></thead><tbody>${S.merchants.map(mcard).join('')}</tbody></table>
    <div class="hd"><h2>套餐</h2><span class="muted">有货在前、价低在前；按商家分组</span></div>
    ${filterBar()}
    <div class="cards" id="cards"></div>
    <a class="more" href="#" id="more">再看 40 条</a>
  </div>
  <aside class="col-side side">
    <section><h3>我挂的监听</h3>${S.targets.length ? `<table>${S.targets.map(t => `<tr><td><b>${esc(t.product_key)}</b><div class="id">${esc(NAME()[t.merchant_id] || t.merchant_id)}${t.note ? '，' + esc(t.note) : ''}</div></td><td class="r">${S.rules.filter(r => r.target_id === t.id).map(r => `≤$${r.max_price_usd}`).join('<br>') || '规则待配'}</td></tr>`).join('')}</table>` : `<div class="none">还没挂。套餐表里点「监听」。</div>`}</section>
    <section><h3>最近事件</h3>${S.events.slice(0, 8).map(evRow).join('') || `<div class="none">还没有。</div>`}</section>
    <section><h3>规则怎么跑</h3><ol>
      <li>只在「缺货变有货」翻转的那一刻评估。</li>
      <li>四道闸依次过：冷却、月价上限、最少库存、待付款单数没到上限。</li>
      <li>只下到待付款，付款链接只认白名单，结果不明就停手叫人，不重试。</li>
    </ol></section>
    <section><h3>关于</h3><p><b>只绑本机</b> 127.0.0.1:8787。账号凭据用本机密钥加密落库，前端不回显。补货通知发到飞书。</p></section>
  </aside></div>`;
  bindFilter(); $('#more').onclick = e => { e.preventDefault(); S.limit += 40; renderProducts(); };
  renderProducts(); // 卡片盒是刚重建的 DOM，必须在这里填一次
}

// ───────── 筛选条（总览与套餐签共用） ─────────
function filterBar() {
  const chips = [`<button class="chip-btn ${!S.f.mid ? 'on' : ''}" data-mid="">全部商家</button>`]
    .concat(S.merchants.map(m => `<button class="chip-btn ${S.f.mid === m.id ? 'on' : ''}" data-mid="${esc(m.id)}">${esc(m.name)}<i>${m.in_stock}/${m.total}</i></button>`)).join('');
  return `<div class="f"><div class="seg" id="seg">${['all', 'in', 'out'].map(k => `<button data-in="${k}" class="${S.f.in === k ? 'on' : ''}">${k === 'all' ? '全部' : k === 'in' ? '有货' : '缺货'}</button>`).join('')}</div>
  <div class="mchips" id="mchips">${chips}</div>
  <input type="number" id="max" placeholder="月价 ≤" step="0.01" value="${esc(S.f.max)}"><input class="q" type="search" id="q" placeholder="搜套餐名，线路，key" value="${esc(S.f.q)}">
  <span class="spacer"></span><span class="n" id="count"></span></div>`;
}
async function bindFilter() {
  $('#seg').onclick = async e => { const b = e.target.closest('button'); if (!b) return; S.f.in = b.dataset.in; await loadStock(); $$$('#seg button').forEach(x => x.classList.toggle('on', x === b)); renderProducts(); };
  const mc = $('#mchips');
  if (mc) mc.onclick = e => { const b = e.target.closest('.chip-btn'); if (!b) return; S.f.mid = b.dataset.mid; S.limit = 40; $$$('#mchips .chip-btn').forEach(x => x.classList.toggle('on', x === b)); renderProducts(); };
  let t; const on = async () => { clearTimeout(t); t = setTimeout(async () => { S.f.max = $('#max').value; S.f.q = $('#q').value; await loadStock(); renderProducts(); }, 220); };
  $('#max').oninput = on; $('#q').oninput = on;
}

// ───────── 套餐签 ─────────
function renderStockTab() {
  $('#view').innerHTML = `<div class="hd"><h2>套餐</h2><span class="muted">全部商家；有货在前、价低在前</span></div>${filterBar()}
  <div class="cards" id="cards"></div><a class="more" href="#" id="more">再看 40 条</a>`;
  bindFilter(); $('#more').onclick = e => { e.preventDefault(); S.limit += 40; renderProducts(); };
  renderProducts();
}

// ───────── 监听 ─────────
async function loadTargets() { const r = await api('/api/targets'); S.targets = r.targets || r; const rr = await api('/api/rules'); S.rules = rr.rules || rr; }
function renderTargets() {
  const name = NAME();
  $('#view').innerHTML = `<div class="hd"><h2>我挂的监听</h2><span class="muted">缺货变有货那一刻才动</span></div>
  ${S.targets.length ? `<table class="plist"><thead><tr><th>商家</th><th>套餐</th><th>规则</th><th>状态</th><th></th></tr></thead><tbody>${S.targets.map(t => {
    const rs = S.rules.filter(r => r.target_id === t.id);
    return `<tr><td>${esc(name[t.merchant_id] || t.merchant_id)}</td><td class="nm"><b>${esc(t.product_key)}</b>${t.note ? `<div class="line">${esc(t.note)}</div>` : ''}</td><td>${rs.length ? rs.map(r => `<div>≤$${num(r.max_price_usd)}，最多 ${r.max_orders} 单，冷却 ${r.cooldown_s}s ${r.enabled ? '' : '<span class="tag dim">停用</span>'}</div>`).join('') : '<span class="muted">规则待配</span>'}</td><td>${t.enabled ? '<span class="tag in">在听</span>' : '<span class="tag out">暂停</span>'}</td><td class="ops"><button class="btn" data-edit="${t.id}">改规则</button><button class="btn danger" data-del="${t.id}">不听了</button></td></tr>`;
  }).join('')}</tbody></table>` : `<div class="due-none">还没挂监听。去「套餐」挑一款，点「监听」。</div>`}`;
  $$('#view [data-del]').forEach(b => b.onclick = async () => { if (!confirm('不听了？')) return; await api('/api/targets/' + b.dataset.del, { method: 'DELETE' }); await loadTargets(); renderTargets(); loadOverview(); });
  $$('#view [data-edit]').forEach(b => b.onclick = () => { const t = S.targets.find(x => x.id === b.dataset.edit); const r = S.rules.find(x => x.target_id === t.id); openRuleModal(t, r); });
}
async function watchPrompt(mid, key) {
  const name = NAME();
  const p = S.products.find(x => x.merchant_id === mid && x.key === key);
  const price = p && p.price && p.price.usd_monthly != null ? p.price.usd_monthly : '';
  const has = S.targets.find(t => t.merchant_id === mid && t.product_key === key);
  const box = $('#modal-box');
  box.innerHTML = `<h3>${has ? '这款已经在听了' : '挂监听'}</h3><p class="hint">${esc(name[mid] || mid)}，${esc(key)}${p && p.name ? '，' + esc(p.name) : ''}</p>
  <div class="row"><label>月价上限</label><input id="w-max" type="number" step="0.01" value="${price}"></div>
  <div class="row"><label>最多几单</label><input id="w-n" type="number" value="1" min="1"></div>
  <div class="row"><label>冷却（秒）</label><input id="w-cd" type="number" value="600" min="0"></div>
  <div class="row"><label>备注</label><input id="w-note" placeholder="可留空"></div>
  <div class="foot"><button id="w-cancel">取消</button><button class="pri" id="w-ok">${has ? '保存' : '开始监听'}</button></div>`;
  $('#modal').classList.add('open');
  $('#w-cancel').onclick = closeModal; $('#w-ok').onclick = async () => {
    try {
      if (!has) { const t = await api('/api/targets', { method: 'POST', body: JSON.stringify({ merchant_id: mid, product_key: key, note: $('#w-note').value }) }); await api('/api/rules', { method: 'POST', body: JSON.stringify({ target_id: t.id, max_price_usd: +$('#w-max').value || null, min_stock: 1, notify: true, max_orders: +$('#w-n').value || 1, cooldown_s: +$('#w-cd').value || 0, enabled: true }) }); }
      else { const r = S.rules.find(x => x.target_id === has.id); if (r) await api('/api/rules/' + r.id, { method: 'PATCH', body: JSON.stringify({ max_price_usd: +$('#w-max').value || null, max_orders: +$('#w-n').value || 1, cooldown_s: +$('#w-cd').value || 0 }) }); }
      closeModal(); toast(has ? '已保存' : '已开始监听'); await loadTargets(); await loadOverview(); render();
    } catch (e) { toast('没挂上：' + e.message, true); }
  };
}
function openRuleModal(t, r) {
  const box = $('#modal-box');
  box.innerHTML = `<h3>改规则</h3><p class="hint">${esc(t.product_key)}</p>
  <div class="row"><label>月价上限</label><input id="r-max" type="number" step="0.01" value="${r ? r.max_price_usd ?? '' : ''}"></div>
  <div class="row"><label>最多几单</label><input id="r-n" type="number" value="${r ? r.max_orders : 1}"></div>
  <div class="row"><label>冷却（秒）</label><input id="r-cd" type="number" value="${r ? r.cooldown_s : 0}"></div>
  <div class="row"><label>启用</label><label class="switch"><input type="checkbox" id="r-on" ${!r || r.enabled ? 'checked' : ''}><i></i></label></div>
  <div class="foot"><button id="r-cancel">取消</button><button class="pri" id="r-ok">保存</button></div>`;
  $('#modal').classList.add('open');
  $('#r-cancel').onclick = closeModal;
  $('#r-ok').onclick = async () => { try { if (r) await api('/api/rules/' + r.id, { method: 'PATCH', body: JSON.stringify({ max_price_usd: +$('#r-max').value || null, max_orders: +$('#r-n').value || 1, cooldown_s: +$('#r-cd').value || 0, enabled: $('#r-on').checked }) }); else { const nr = await api('/api/rules', { method: 'POST', body: JSON.stringify({ target_id: t.id, max_price_usd: +$('#r-max').value || null, min_stock: 1, notify: true, max_orders: +$('#r-n').value || 1, cooldown_s: +$('#r-cd').value || 0, enabled: $('#r-on').checked }) }); } closeModal(); toast('已保存'); await loadTargets(); render(); } catch (e) { toast('没保存：' + e.message, true); } };
}

// ───────── 规则 ─────────
function renderRules() {
  const name = NAME();
  $('#view').innerHTML = `<div class="hd"><h2>规则</h2><span class="muted">四道闸依次过；缺货变有货那一刻才评估</span></div>
  ${S.rules.length ? `<table class="plist"><thead><tr><th>套餐</th><th>月价 ≤</th><th>最少库存</th><th>最多单数</th><th>冷却</th><th>上次触发</th><th>状态</th><th></th></tr></thead><tbody>${S.rules.map(r => { const t = S.targets.find(x => x.id === r.target_id); return `<tr><td class="nm"><b>${esc(t ? t.product_key : r.target_id)}</b><div class="line">${esc(name[t?.merchant_id] || '')}</div></td><td class="num">${r.max_price_usd != null ? '$' + num(r.max_price_usd) : '不限'}</td><td class="num">${r.min_stock}</td><td class="num">${r.max_orders}</td><td class="num">${r.cooldown_s}s</td><td>${ago(r.last_fired_at)}</td><td>${r.enabled ? '<span class="tag in">启用</span>' : '<span class="tag out">停用</span>'}</td><td class="ops"><button class="btn" data-edit="${r.id}">改</button><button class="btn danger" data-del="${r.id}">删</button></td></tr>`; }).join('')}</tbody></table>` : `<div class="due-none">还没有规则。挂监听时会自动建一条。</div>`}`;
  $$('#view [data-del]').forEach(b => b.onclick = async () => { if (!confirm('删这条规则？')) return; await api('/api/rules/' + b.dataset.del, { method: 'DELETE' }); await loadTargets(); renderRules(); });
  $$('#view [data-edit]').forEach(b => b.onclick = () => { const r = S.rules.find(x => x.id === b.dataset.edit); openRuleModal(S.targets.find(x => x.id === r.target_id), r); });
}

// ───────── 账号 ─────────
async function loadAccounts() { const r = await api('/api/accounts'); S.accounts = r.accounts || r; }
function renderAccounts() {
  $('#view').innerHTML = `<div class="hd"><h2>账号</h2><span class="muted">每家一条；只有「已验证」的会被自动下单用到</span></div>
  ${S.accounts.length ? `<table class="plist"><thead><tr><th>商家</th><th>标签</th><th>状态</th><th>验证时间</th><th>账号</th><th></th></tr></thead><tbody>${S.accounts.map(a => `<tr><td>${esc(NAME()[a.merchant_id] || a.merchant_id)}</td><td>${esc(a.label || '')}</td><td>${acctTag(a.status)}</td><td>${ago(a.verified_at)}</td><td class="num">${esc(a.username || '')}</td><td class="ops"><button class="btn" data-verify="${a.id}">重新验证</button><button class="btn danger" data-del="${a.id}">解绑</button></td></tr>`).join('')}</tbody></table>` : `<div class="due-none">还没绑定任何账号。右上角「登录账号」。</div>`}`;
  $$('#view [data-del]').forEach(b => b.onclick = async () => { if (!confirm('解绑？')) return; await api('/api/accounts/' + b.dataset.del, { method: 'DELETE' }); await loadAccounts(); renderAccounts(); });
  $$('#view [data-verify]').forEach(b => b.onclick = async () => { const r = await api('/api/accounts/' + b.dataset.verify + '/verify', { method: 'POST' }); toast(r.ok ? '验证通过：' + (r.customer_id || '') : '没通过：' + (r.why || ''), !r.ok); await loadAccounts(); renderAccounts(); });
}

// ───────── 订单 ─────────
function renderOrders() {
  $('#view').innerHTML = `<div class="hd"><h2>订单</h2><span class="muted">只到待付款；付款链接只认白名单</span></div>
  ${S.orders.length ? `<table class="plist"><thead><tr><th>时间</th><th>状态</th><th>套餐</th><th>商家</th><th>价格</th><th>说明</th><th></th></tr></thead><tbody>${S.orders.filter(o => ['pending_payment', 'needs_check', 'auth_failed', 'placing', 'skipped'].includes(o.status)).map(o => `<tr><td class="num">${esc((o.created_at || '').replace('T', ' ').slice(5, 16))}</td><td>${orderTag(o.status)}</td><td class="nm"><b>${esc(o.product_name)}</b><div class="key">${esc(o.product_key)}</div></td><td>${esc(NAME()[o.merchant_id] || o.merchant_id)}</td><td class="num">${esc(o.price_text || '')}</td><td class="muted">${esc(o.error || '')}</td><td class="ops">${o.pay_url && o.status === 'pending_payment' ? `<a class="btn buy" href="${esc(o.pay_url)}" target="_blank" rel="noopener">去付款</a>` : ''}<button class="btn" data-dismiss="${o.id}">知道了</button></td></tr>`).join('')}</tbody></table>` : `<div class="due-none">还没有订单。</div>`}`;
  $$('#view [data-dismiss]').forEach(b => b.onclick = async () => { await api('/api/orders/' + b.dataset.dismiss + '/dismiss', { method: 'POST' }); await loadOverview(); renderOrders(); });
}

// ───────── 事件 ─────────
function renderEvents() {
  $('#view').innerHTML = `<div class="hd"><h2>事件</h2><span class="muted">只在状态翻转时记账</span></div>
  ${S.events.length ? `<table class="plist"><thead><tr><th>时间</th><th>类型</th><th>商家</th><th>套餐</th><th>详情</th></tr></thead><tbody>${S.events.map(e => `<tr><td class="num">${esc((e.ts || '').replace('T', ' ').slice(5, 16))}</td><td>${e.kind === 'restock' ? '<span class="tag in">补货</span>' : '<span class="tag dim">售罄</span>'}</td><td>${esc(NAME()[e.merchant_id] || e.merchant_id)}</td><td class="nm"><b>${esc(e.product_name)}</b><div class="key">${esc(e.product_key)}</div></td><td class="muted">${esc(e.detail || '')}${e.in_stock_seconds != null ? '，在架 ' + Math.round(e.in_stock_seconds / 60) + ' 分钟' : ''}</td></tr>`).join('')}</tbody></table>` : `<div class="due-none">还没有事件。</div>`}`;
}

// ───────── 商家与设置 ─────────
let NT = null;
async function loadSettings() { try { NT = await api("/api/settings"); } catch { NT = null; } }
async function renderSettingsAsync() { await loadSettings(); renderSettings(); }
function renderSettings() {
  $('#view').innerHTML = `<div class="hd"><h2>商家与设置</h2><span class="muted">改完点保存；「抓一次」立刻拉一次库存</span></div>
  <table class="mtable"><thead><tr><th>商家</th><th>适配器</th><th>间隔</th><th>状态</th><th>时延</th><th>上次成功</th><th></th></tr></thead><tbody>${S.merchants.map(m => `<tr><td><b>${esc(m.name)}</b> <span class="id">${esc(m.id)}</span></td><td class="num">${esc(m.adapter)}</td><td class="num">${m.poll_interval_s}s</td><td>${m.enabled ? '<span class="tag in">在跑</span>' : '<span class="tag out">停用</span>'}</td><td class="num">${m.last_latency_ms ?? '—'} ms</td><td>${ago(m.last_ok)}${m.last_err ? `<div class="id">${esc(m.last_err).slice(0, 60)}</div>` : ''}</td><td class="ops"><button class="btn" data-fetch="${m.id}">抓一次</button><button class="btn" data-edit="${m.id}">改</button><button class="btn ${m.enabled ? '' : 'pri'}" data-tog="${m.id}">${m.enabled ? '停用' : '启用'}</button></td></tr>`).join('')}</tbody></table>
  <div class="side" style="margin-top:26px;max-width:620px"><section><h3>通知（飞书）</h3>
  <p>补货、下单成功、登录失效都会发到这里。<b>${S.ov && S.ov.notify_configured ? '已配置。' : '还没配置。'}</b>改完点保存，立刻生效，不用重启。</p>
  <div class="kv2"><label>App ID</label><input id="nt-id" placeholder="cli_…" value="${esc(NT?.feishu_app_id || '')}"></div>
  <div class="kv2"><label>群 / 会话 ID</label><input id="nt-chat" placeholder="oc_…" value="${esc(NT?.feishu_chat_id || '')}"></div>
  <div class="kv2"><label>App Secret</label><input id="nt-sec" type="password" placeholder="${NT?.feishu_has_secret ? '已设置，留空表示不改' : '填一次就行'}"></div>
  <div class="kv2"><span></span><div><button class="btn pri" id="nt-save">保存</button> <button class="btn" id="t-notify">发一条测试</button></div></div>
  <p class="hint" style="margin-top:6px">密钥落库后不再回显；留空就是沿用原来的。${NT ? `当前来源：App ID ${NT.source_app_id === 'db' ? '页面设置' : '环境变量'}，会话 ${NT.source_chat_id === 'db' ? '页面设置' : '环境变量'}，密钥 ${NT.source_secret === 'db' ? '页面设置' : '环境变量'}` : ''}</p>
  </section>
  <section><h3>关于</h3><p>只绑本机 127.0.0.1:8787。账号凭据用本机密钥加密落库，前端不回显。</p></section></div>`;
  $$('#view [data-fetch]').forEach(b => b.onclick = async () => { toast('抓取中…'); try { const r = await api('/api/merchants/' + b.dataset.fetch + '/fetch', { method: 'POST' }); toast(`抓到 ${r.products} 款，${r.ms} ms`); await loadOverview(); renderSettings(); } catch (e) { toast('抓取失败：' + e.message, true); } });
  $$('#view [data-tog]').forEach(b => b.onclick = async () => { const m = S.merchants.find(x => x.id === b.dataset.tog); await api('/api/merchants/' + m.id, { method: 'PATCH', body: JSON.stringify({ enabled: !m.enabled }) }); await loadOverview(); renderSettingsAsync(); });
  $$('#view [data-edit]').forEach(b => b.onclick = () => openMerchantModal(S.merchants.find(x => x.id === b.dataset.edit)));
  $('#nt-save').onclick = async () => {
    try {
      const body = { feishu_app_id: $('#nt-id').value.trim(), feishu_chat_id: $('#nt-chat').value.trim(), feishu_app_secret: $('#nt-sec').value.trim() };
      NT = await api('/api/settings', { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify(body) });
      toast('已保存并生效'); await loadOverview(); renderSettings();
    } catch (e) { toast('没保存：' + e.message, true); }
  };
  $('#t-notify').onclick = async () => { try { await api('/api/settings/notify/test', { method: 'POST' }); toast('已发送测试消息'); } catch (e) { toast('发送失败：' + e.message, true); } };
}
function openMerchantModal(m) {
  const box = $('#modal-box');
  box.innerHTML = `<h3>改商家</h3><p class="hint">${esc(m.name)}（${esc(m.id)}，${esc(m.adapter)}）</p>
  <div class="row"><label>轮询间隔（秒）</label><input id="m-int" type="number" value="${m.poll_interval_s}" min="5"></div>
  <div class="row"><label>config（JSON）</label><textarea id="m-cfg" style="min-height:140px;font-family:var(--mono);font-size:13px">${esc(JSON.stringify(m.config || {}, null, 2))}</textarea></div>
  <div class="foot"><button id="m-cancel">取消</button><button class="pri" id="m-ok">保存</button></div>`;
  $('#modal').classList.add('open');
  $('#m-cancel').onclick = closeModal;
  $('#m-ok').onclick = async () => { try { let cfg; try { cfg = JSON.parse($('#m-cfg').value); } catch { throw new Error('config 不是合法 JSON'); } await api('/api/merchants/' + m.id, { method: 'PATCH', body: JSON.stringify({ poll_interval_s: +$('#m-int').value, config: cfg }) }); closeModal(); toast('已保存'); await loadOverview(); renderSettings(); } catch (e) { toast('没保存：' + e.message, true); } };
}
function openModal() { $('#modal').classList.add('open'); }
function closeModal() { $('#modal').classList.remove('open'); }

// ───────── 弹窗登录 ─────────
// 每家官方登录页（点一下直接跳过去，登录完回来粘 Cookie）
const LOGIN_URL = {
  raksmart: 'https://billing.raksmart.com/clientarea.php',
  bwh: 'https://bwh81.net/clientarea.php',
  dmit: 'https://www.dmit.io/clientarea.php',
  vps: 'https://vps.hosting/clientarea.php',
  ovh: 'https://www.ovh.com/manager/',
  dartnode: 'https://dartnode.com/login',
};
const HOW = {
  raksmart: '浏览器登录 <b>billing.raksmart.com</b>，按 F12 打开 Application，Cookies 里把整串 Cookie 复制下来粘到下面，点「验证」。验证看的是商家那边认不认你是登录用户。',
  bwh: 'BandwagonHost 暂不支持自动下单，只提醒。不需要绑定账号。',
  dmit: 'DMIT 暂不支持自动下单，只提醒。不需要绑定账号。',
  vps: 'V.PS 暂不支持自动下单，只提醒。不需要绑定账号。',
};
function openLogin(mid) {
  const sel = $('#lg-m'); sel.innerHTML = S.merchants.map(m => `<option value="${m.id}">${esc(m.name)}（${esc(m.id)}）${m.id === 'raksmart' ? '，可自动下单到待付款' : '，只提醒'}</option>`).join('');
  if (mid) sel.value = mid;
  const how = () => {
    const u = LOGIN_URL[sel.value];
    $('#lg-how').innerHTML = (HOW[sel.value] || '粘凭据，点验证。') + (u ? `<div style="margin-top:8px"><a class="btn" href="${u}" target="_blank" rel="noopener">打开官方登录页 ↗</a></div>` : '');
  };
  how();
  sel.onchange = how;
  $('#lg-v').className = 'verify'; $('#lg-v').textContent = ''; $('#lg-k').value = ''; $('#lg-save').disabled = true; S.acct = null;
  $('#dlg-login').classList.add('open'); setTimeout(() => $('#lg-k').focus(), 30);
  $('#lg-fetch').onclick = async () => {
    const v = $('#lg-v'); v.className = 'verify'; v.textContent = '去浏览器里找…';
    try {
      const r = await api('/api/browser/cookies?merchant=' + encodeURIComponent($('#lg-m').value));
      $('#lg-k').value = r.cookie; v.className = 'verify'; v.textContent = `取到 ${r.count} 条 Cookie，点「验证」确认是不是登录态。`;
    } catch (e) { v.className = 'verify bad'; v.textContent = e.message; }
  };
}
function closeLogin() { $('#dlg-login').classList.remove('open'); }
async function verifyLogin() {
  const v = $('#lg-v'), mid = $('#lg-m').value, k = $('#lg-k').value.trim();
  v.className = 'verify'; v.textContent = '验证中…';
  if (!k) { v.className = 'verify bad'; v.textContent = '请先粘贴 Cookie。'; return; }
  try {
    const a = await api('/api/accounts', { method: 'POST', body: JSON.stringify({ merchant_id: mid, kind: 'cookie', value: k }) });
    let r;
    try { r = await api('/api/accounts/' + a.id + '/verify', { method: 'POST' }); }
    catch (e) { r = { ok: false, why: e.message }; }
    if (r.ok) { v.className = 'verify ok'; v.textContent = `已验证：${r.why || '登录态有效'}` + (r.customer_id ? `（账号 ${r.customer_id}）` : ''); S.acct = a.id; $('#lg-save').disabled = false; }
    else { v.className = 'verify bad'; v.textContent = '没通过：' + (r.why || '商家不认这串凭据'); $('#lg-save').disabled = true; }
  } catch (e) { v.className = 'verify bad'; v.textContent = '没通过：' + e.message; $('#lg-save').disabled = true; }
}
async function saveLogin() {
  if (!S.acct) return; closeLogin(); toast('已保存，自动下单会用这个账号'); await loadAccounts(); updateAcctBadge();
}

// ───────── 顶栏账号角标 ─────────
async function updateAcctBadge() {
  await loadAccounts(); const v = S.accounts.filter(a => a.status === 'verified'); const el = $('#n-accounts');
  if (el) el.textContent = v.length ? `已验证 ${v.length}` : (S.accounts.length ? '没验证' : '');
}

// ───────── SSE ─────────
let es;
function connectSSE() {
  if (es) es.close();
  es = new EventSource('/api/stream');
  es.onopen = () => $('#live').classList.remove('off'); es.onerror = () => $('#live').classList.add('off');
  es.addEventListener('msg', ev => {
    let m; try { m = JSON.parse(ev.data); } catch { return; }
    if (m.Flip) loadOverview().then(render).catch(() => { });
    if (m.Order) loadOverview().then(render).catch(() => { });
  });
  es.addEventListener('Ping', () => { });
}

// ───────── 分发 ─────────
function render() {
  $$('#nav a').forEach(a => a.classList.toggle('on', a.dataset.tab === S.tab));
  $('#view').innerHTML = '<div class="due-none">载入中…</div>';
  const go = async () => {
    try {
      if (S.tab === 'overview') { await Promise.all([loadOverview(), loadStock(), loadTargets()]); renderOverview(); }
      else if (S.tab === 'stock') { await loadStock(); renderStockTab(); }
      else if (S.tab === 'overview2') { }
      else if (S.tab === 'targets') { await loadTargets(); renderTargets(); }
      else if (S.tab === 'rules') { await loadTargets(); renderRules(); }
      else if (S.tab === 'accounts') { await loadAccounts(); renderAccounts(); }
      else if (S.tab === 'orders') { await api('/api/orders').then(r => { S.orders = r.orders || r; }); renderOrders(); }
      else if (S.tab === 'events') { await api('/api/events?limit=200').then(r => { S.events = r.events || r; }); renderEvents(); }
      else if (S.tab === 'settings') { await loadOverview(); await loadSettings(); renderSettings(); }
    } catch (e) { $('#view').innerHTML = `<div class="due" style="background:var(--warn-bg)"><span>载入失败：${esc(e.message)}</span></div>`; }
  };
  go();
}

// ───────── 启动 ─────────
$$('#nav a').forEach(a => a.onclick = e => { e.preventDefault(); setTab(a.dataset.tab); });
$('#btn-login').onclick = () => openLogin();
$('#lg-close').onclick = closeLogin;
$('#lg-verify').onclick = verifyLogin;
$('#lg-save').onclick = saveLogin;
$('#dlg-login').onclick = e => { if (e.target.id === 'dlg-login') closeLogin(); };
$('#modal').onclick = e => { if (e.target.id === 'modal') closeModal(); };
document.addEventListener('keydown', e => { if (e.key === 'Escape') { closeLogin(); closeModal(); } });
document.addEventListener('click', e => { const w = e.target.closest('[data-watch]'); if (w) { const [mid, key] = w.dataset.watch.split('|'); watchPrompt(mid, key); } });
const tick = () => { $('#clock').textContent = new Date().toTimeString().slice(0, 8); }; tick(); setInterval(tick, 1000);
setInterval(() => { if (S.tab === 'overview' || S.tab === 'orders') loadOverview().then(() => { if (S.tab === 'overview') renderOverview(); else if (S.tab === 'orders') renderOrders(); }).catch(() => { }); }, 15000);
connectSSE(); updateAcctBadge(); render();
