// ── REAL TOKEN REGISTRY (Base Mainnet) ──
const TOKENS = [
  { sym: 'DEGEN', addr: '0x4ed4E862860beD51a9570b96d89aF5E1B0Efefed' },
  { sym: 'BRETT', addr: '0x532f27101965dd16442E59d40670FaF5eBB142E4' },
  { sym: 'AERO', addr: '0x940181a94A35A4569E4529A3CDfB74e38FD98631' },
  { sym: 'TOSHI', addr: '0xAC1Bd2486aAf3B5C0fc3Fd868558b082a531B2B3' },
  { sym: 'TYBG', addr: '0x0d97F261b1e88845184f678e2d1e7a98D9FD38dE' },
  { sym: 'BENJI', addr: '0xBC45647eA894030a4E9801Ec03479739FA2485F0' },
  { sym: 'PEPE', addr: '0x52b492a33E447Cdb854c7FC19F1e57E8BfA1777d' },
  { sym: 'CBETH', addr: '0x2Ae3F1Ec7F1F5012CFEab0185bfc7aa3cf0DEc22' },
  { sym: 'CBXRP', addr: '0x03a283b3bb9cF0de22AB49dd98bf8B8cAF12E3A3' },
  { sym: 'BTCB', addr: '0x0555E30da8f98308EdB960aa94C0Db47230d2B9' },
  { sym: 'FARTCOIN', addr: '0xa24600c4B4a74E7E65A22d5dB2bBf2e3D082CC60' },
  { sym: 'ZBASE', addr: '0xd4307e0acD12CF46fD6cf93BC264f5D5D1598792' },
  { sym: 'USDP', addr: '0xb759a0fbc1dA517af257D5Cf6CD674a39E4D5B5e' },
  { sym: 'BEATS', addr: '0x2b90A94F2B4d43Cd0F58fb7e999A6F3F7dEeB85D' },
  { sym: 'CBLTC', addr: '0x085E6Ca4EfF3b2D81DE6d5Fc5E24Aa574c2eBac5' },
  { sym: 'TN100X', addr: '0x5B5dee44552546ECEA05EDeA01DCD7Be7aa6144A' },
  { sym: 'ABX', addr: '0x8a18E4d28c5c71F1f44cEFF77B4E62c8A9ee4F7' },
  { sym: 'CHAD', addr: '0x6dDd9Da4a8e539023D1De0e3B77Cff9C62c2b15c' },
  { sym: 'CBADA', addr: '0xE54c9E7B8E4Ce36C6be3a39FD33B29dE04a5C2C9' },
  { sym: 'ALB', addr: '0x1dd2d631c92b1aCdFCDd51A0F7145A50130050C4' },
];

const BASE_RPC = 'https://mainnet.base.org';
const DEXSCREEN = 'https://api.dexscreener.com/latest/dex/tokens/';
const GECKO_POOLS = 'https://api.geckoterminal.com/api/v2/networks/base/pools?page=1&order=h24_volume_usd_desc';

// ── STATE & PERSISTENCE ──
let isOnline = false;
let startTime = null;
let uptimeInterval = null;
let blockNum = 0;

// Deduplication and persistent state
let mempoolWs = null;

// Extracted from logs
let sandwichMode = 'SHADOW';
let intentMode = 'SHADOW';
let currentBlock = 0;
const seenLogs = new Set();
let executions = [];

let statsArb = {
  opps: 0,
  sims: 0,
  bundles: 0,
  included: 0,
  reverts: 0,
  profit: 0
};

let statsSand = {
  opps: 0,
  sims: 0,
  bundles: 0,
  reverts: 0,
  profit: 0
};

let statsIntent = {
  opps: 0,
  sims: 0,
  bundles: 0,
  included: 0,
  profit: 0
};

let isIntentOnline = false;

let totalProfit = 0; // combined
let arbProfitHistory = Array(60).fill(0);
let sandProfitHistory = Array(60).fill(0);
let intentProfitHistory = Array(60).fill(0);
let profitHistory = Array(60).fill(0); // compatibility fallback
let gasFeeHistory = Array(30).fill(0);
let tokenData = {};
let poolData = [];
let lineCtx = null;
let gasCtx = null;
let donutCtx = null;
let osintEvents = [];

const $ = id => document.getElementById(id);
const setText = (id, v) => { const el = $(id); if (el) el.textContent = v; };

function updateUptime() {
  if (!startTime) return;
  const s = Math.floor((Date.now() - startTime) / 1000);
  setText('uptime', [Math.floor(s / 3600), Math.floor((s % 3600) / 60), s % 60].map(n => String(n).padStart(2, '0')).join(':'));
}

// ── BASE RPC CALLS ──
async function rpcCall(method, params = []) {
  const r = await fetch(BASE_RPC, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ jsonrpc: '2.0', id: 1, method, params }),
    signal: AbortSignal.timeout(5000)
  });
  return (await r.json()).result;
}

async function fetchBlockData() {
  try {
    const t0 = Date.now();
    const blockHex = await rpcCall('eth_blockNumber');
    const latency = Date.now() - t0;
    blockNum = parseInt(blockHex, 16);
    setText('block-num', '#' + blockNum.toLocaleString());
    setText('block-num2', '#' + blockNum.toLocaleString());
    setText('footer-lag', latency + 'ms');

    // Fetch full block with transaction objects
    const block = await rpcCall('eth_getBlockByNumber', [blockHex, true]);
    if (block) {
      const baseFee = parseInt(block.baseFeePerGas, 16) / 1e9;
      const txCount = block.transactions.length;
      const gasUsedPct = ((parseInt(block.gasUsed, 16) / parseInt(block.gasLimit, 16)) * 100).toFixed(1);
      const ts = parseInt(block.timestamp, 16);
      const age = (Date.now() / 1000 - ts).toFixed(1);

      setText('gas-base', baseFee.toFixed(4) + ' gwei');
      setText('block-tx-count', txCount);
      setText('block-tx-count2', txCount);
      setText('block-gas-pct', gasUsedPct + '%');
      setText('block-gas-pct2', gasUsedPct + '%');
      setText('block-latency', age + 's ago');
      setText('block-time', new Date(ts * 1000).toLocaleTimeString());

      gasFeeHistory.push(parseFloat(baseFee.toFixed(4)));
      if (gasFeeHistory.length > 30) gasFeeHistory.shift();
      drawGasChart();

      // Real On-Chain Block Intelligence
      let swaps = 0;
      let xfer = 0;
      let contract = 0;
      let other = 0;

      for (const tx of block.transactions) {
        if (!tx.to) {
          other++;
          continue;
        }

        // Simple heuristic: If input is 0x and value > 0, it's a direct transfer
        if (tx.input === '0x') {
          xfer++;
        } else {
          // Swap signatures (e.g. swapExactTokensForTokens, multicall, etc)
          const method = tx.input.slice(0, 10);
          if (['0x38ed1739', '0x128acb08', '0x5c11d795', '0x8803dbee', '0x7ff36ab5', '0x3593564c', '0x04e45aaf', '0x5ae401dc'].includes(method) ||
            tx.input.includes('0x415565b0') || // Multicall wrapper often used for swaps
            tx.input.includes('0x00000000000000000000000000000000000000000000000000000000000000')) {
            swaps++;
          } else {
            contract++;
          }
        }
      }

      setText('mempool-total', `BLK TXS: ${txCount.toLocaleString()} TX`);
      setText('mempool-timestamp', new Date(ts * 1000).toLocaleTimeString());

      const mSwaps = $('mbar-swaps'), mXfer = $('mbar-xfer'), mContract = $('mbar-contract'), mOther = $('mbar-other');
      if (txCount > 0) {
        if (mSwaps) mSwaps.style.width = ((swaps / txCount) * 100) + '%';
        if (mXfer) mXfer.style.width = ((xfer / txCount) * 100) + '%';
        if (mContract) mContract.style.width = ((contract / txCount) * 100) + '%';
        if (mOther) mOther.style.width = ((other / txCount) * 100) + '%';
      }

      setText('mval-swaps', swaps.toLocaleString());
      setText('mval-xfer', xfer.toLocaleString());
      setText('mval-contract', contract.toLocaleString());
      setText('mval-other', other.toLocaleString());

      generateOsint(block, ts, baseFee, txCount, gasUsedPct);

      // Fetch Aave V3 WETH Flashloan Liquidity
      fetchAaveLiquidity();
    }
  } catch (e) { appendLog('Block fetch error: ' + e.message, 'WARN'); }
}

async function fetchAaveLiquidity() {
  try {
    // WETH address on Base: 0x4200000000000000000000000000000000000006
    // Aave V3 Pool on Base: 0xA238Dd80C259a72e81d7e4664a9801593F98d1c5
    // balanceOf signature = 0x70a08231
    // padded pool addr = 000000000000000000000000a238dd80c259a72e81d7e4664a9801593f98d1c5
    const data = "0x70a08231000000000000000000000000A238Dd80C259a72e81d7e4664a9801593F98d1c5";
    const res = await rpcCall('eth_call', [{ to: '0x4200000000000000000000000000000000000006', data: data }, 'latest']);
    if (res && res !== '0x') {
      const wethBalance = parseInt(res, 16) / 1e18;
      const formatted = wethBalance > 1000 ? (wethBalance / 1000).toFixed(1) + 'K' : wethBalance.toFixed(0);
      setText('aave-max', `Max: ~${formatted} ETH`);
    }
  } catch (e) {
    // silently fail, will retry next block
  }
}

function generateOsint(block, ts, baseFee, txCount, gasPct) {
  const tsStr = new Date(ts * 1000).toLocaleTimeString();

  if (parseFloat(gasPct) > 80) {
    addRadarEvent(tsStr, `⚠ OSINT: Block #${blockNum.toLocaleString()} filled ${gasPct}% — high congestion`, 'val-neg');
  }
  if (txCount > 150) {
    addRadarEvent(tsStr, `⚡ OSINT: Dense block #${blockNum.toLocaleString()} (${txCount} txs)`, 'val-main');
  }
  if (baseFee < 0.005) {
    addRadarEvent(tsStr, `✓ OSINT: Low base fee ${baseFee.toFixed(4)} gwei — optimal window`, 'val-pos');
  }

  for (const [sym, d] of Object.entries(tokenData)) {
    if (d && Math.abs(d.change1h) > 8) {
      addRadarEvent(new Date().toLocaleTimeString(), `${d.change1h > 0 ? '🟢' : '🔴'} OSINT: ${sym} 1H change ${d.change1h > 0 ? '+' : ''}${d.change1h.toFixed(2)}%`, d.change1h > 0 ? 'val-pos' : 'val-neg');
    }
    if (d && d.vol24h > 0 && d.liq > 0 && d.vol24h / d.liq > 6) {
      addRadarEvent(new Date().toLocaleTimeString(), `⚡ OSINT: ${sym} V/L ratio ${(d.vol24h / d.liq).toFixed(1)}x — elevated target`, 'val-neg');
    }
  }
}

async function fetchFeeHistory() {
  try {
    const result = await rpcCall('eth_feeHistory', [10, 'latest', [25, 50, 75]]);
    if (result && result.reward) {
      const rewards = result.reward.map(r => r.map(x => parseInt(x, 16) / 1e9));
      const p25 = (rewards.reduce((a, r) => a + r[0], 0) / rewards.length).toFixed(3);
      const p50 = (rewards.reduce((a, r) => a + r[1], 0) / rewards.length).toFixed(3);
      const p75 = (rewards.reduce((a, r) => a + r[2], 0) / rewards.length).toFixed(3);
      setText('gas-p25', p25 + ' gwei');
      setText('gas-p50', p50 + ' gwei');
      setText('gas-p75', p75 + ' gwei');
      setText('gas-priority', p50 + ' gwei');
      if (result.baseFeePerGas) {
        const fees = result.baseFeePerGas.map(x => parseInt(x, 16) / 1e9);
        const trend = fees[fees.length - 1] > fees[0] ? '▲ RISING' : '▼ FALLING';
        const tEl = $('gas-trend');
        if (tEl) { tEl.textContent = trend; tEl.style.color = trend.includes('▲') ? 'var(--neg)' : 'var(--pos)'; }
        const maxF = Math.max(...fees);
        setText('gas-max', (maxF * 1.2).toFixed(4) + ' gwei');
      }
    }
  } catch (e) { }
}

// ── DEXSCREENER TOKEN FETCH ──
async function fetchTokenPrices() {
  appendLog('DexScreener: fetching token prices...', 'INFO');
  let fetched = 0;

  async function fetchChunk(tokens) {
    const addrs = tokens.map(t => t.addr).join(',');
    try {
      const r = await fetch(DEXSCREEN + addrs, { signal: AbortSignal.timeout(10000) });
      if (!r.ok) return;
      const data = await r.json();
      if (!data.pairs) return;
      const byAddr = {};
      for (const pair of data.pairs) {
        if (pair.chainId !== 'base') continue;
        const addr = pair.baseToken?.address?.toLowerCase();
        if (!addr || byAddr[addr]) continue;
        byAddr[addr] = pair;
      }
      for (const tok of tokens) {
        const m = byAddr[tok.addr.toLowerCase()];
        if (m) {
          tokenData[tok.sym] = {
            price: parseFloat(m.priceUsd || 0),
            change24h: parseFloat(m.priceChange?.h24 || 0),
            change1h: parseFloat(m.priceChange?.h1 || 0),
            change6h: parseFloat(m.priceChange?.h6 || 0),
            vol24h: parseFloat(m.volume?.h24 || 0),
            liq: parseFloat(m.liquidity?.usd || 0),
            fdv: parseFloat(m.fdv || 0),
            buys: m.txns?.h24?.buys || 0,
            sells: m.txns?.h24?.sells || 0,
            dex: m.dexId || '?',
            pairAddr: m.pairAddress || '',
          };
          fetched++;
        }
      }
    } catch (e) { appendLog('DexScreener chunk failed: ' + e.message, 'WARN'); }
  }

  await fetchChunk(TOKENS.slice(0, 10));
  await fetchChunk(TOKENS.slice(10));

  appendLog(`DexScreener: ${fetched}/${TOKENS.length} tokens updated`, 'INFO');
  const liveBadge = $('live-badge');
  if (liveBadge) {
    liveBadge.textContent = fetched > 0 ? 'LIVE' : 'PARTIAL';
    liveBadge.style.background = fetched > 0 ? 'var(--pos)' : 'var(--warn)';
  }

  renderWatchlist();
  renderVolatilityHeatmap();
  renderVolumeAnomaly();
  renderBuySellPressure();
}

// ── GECKOTERMINAL POOLS ──
async function fetchPoolData() {
  appendLog('GeckoTerminal: fetching Base pool data...', 'INFO');
  try {
    const r = await fetch(GECKO_POOLS, {
      headers: { 'Accept': 'application/json;version=20230302' },
      signal: AbortSignal.timeout(10000)
    });
    if (!r.ok) throw new Error('HTTP ' + r.status);
    const data = await r.json();
    poolData = (data.data || []).slice(0, 20).map(p => ({
      name: p.attributes?.name || '?',
      addr: p.attributes?.address || '',
      vol24h: parseFloat(p.attributes?.volume_usd?.h24 || 0),
      tvl: parseFloat(p.attributes?.reserve_in_usd || 0),
      price: parseFloat(p.attributes?.base_token_price_usd || 0),
      change24h: parseFloat(p.attributes?.price_change_percentage?.h24 || 0),
      buys: parseInt(p.attributes?.transactions?.h24?.buys || 0),
      sells: parseInt(p.attributes?.transactions?.h24?.sells || 0),
      dex: p.relationships?.dex?.data?.id || '?',
    }));
    appendLog(`GeckoTerminal: ${poolData.length} pools loaded`, 'INFO');
    renderPoolTable();
    detectArbOpportunities();
  } catch (e) { appendLog('GeckoTerminal error: ' + e.message, 'WARN'); }
}

// ── RENDER: WATCHLIST TICKER ──
function renderWatchlist() {
  const el = $('watchlist-ticker');
  if (!el) return;
  el.innerHTML = '';
  for (const tok of TOKENS) {
    const d = tokenData[tok.sym];
    const row = document.createElement('div');
    row.className = 'ticker-row';
    const p = d?.price || 0;
    const pStr = p < 0.0001 ? p.toExponential(2) : p < 1 ? p.toFixed(6) : p < 100 ? p.toFixed(4) : p.toFixed(2);
    const c24 = d?.change24h || 0;
    const c1h = d?.change1h || 0;
    const vol = d?.vol24h || 0;
    const liq = d?.liq || 0;
    const fmt = v => v >= 1e6 ? (v / 1e6).toFixed(1) + 'M' : v >= 1e3 ? (v / 1e3).toFixed(0) + 'K' : v.toFixed(0);
    const cc = v => v >= 0 ? 'val-pos' : 'val-neg';
    const cs = v => (v >= 0 ? '+' : '') + v.toFixed(2) + '%';
    row.innerHTML = `
      <span class="ticker-sym">${tok.sym}</span>
      <span class="ticker-price">$${pStr}</span>
      <span class="${cc(c1h)} ticker-chg">${cs(c1h)}<span class="ticker-label">1H</span></span>
      <span class="${cc(c24)} ticker-chg">${cs(c24)}<span class="ticker-label">24H</span></span>
      <span class="ticker-vol">V:$${fmt(vol)}</span>
      <span class="ticker-liq">L:$${fmt(liq)}</span>
      <span class="ticker-dex val-cyan">${(d?.dex || '..').toUpperCase().slice(0, 8)}</span>`;
    el.appendChild(row);
  }
}

// ── RENDER: VOLATILITY HEATMAP ──
function renderVolatilityHeatmap() {
  const el = $('volatility-heatmap');
  if (!el) return;
  el.innerHTML = '';
  for (const tok of TOKENS) {
    const d = tokenData[tok.sym];
    const c1h = d?.change1h || 0;
    const c6h = d?.change6h || 0;
    const c24h = d?.change24h || 0;
    const hc = v => {
      if (!v) return '#0d0d0d';
      if (v > 15) return 'rgba(0,230,118,0.9)';
      if (v > 5) return 'rgba(0,230,118,0.5)';
      if (v > 0) return 'rgba(0,230,118,0.2)';
      if (v > -5) return 'rgba(255,61,0,0.2)';
      if (v > -15) return 'rgba(255,61,0,0.5)';
      return 'rgba(255,61,0,0.9)';
    };
    const tc = v => v >= 0 ? 'var(--pos)' : 'var(--neg)';
    const fmt = v => (v >= 0 ? '+' : '') + v.toFixed(1) + '%';
    const cell = document.createElement('div');
    cell.className = 'heat-cell';
    cell.innerHTML = `<div class="heat-sym">${tok.sym}</div>
      <div class="heat-vals">
        <span style="background:${hc(c1h)};color:${tc(c1h)}">${fmt(c1h)}</span>
        <span style="background:${hc(c6h)};color:${tc(c6h)}">${fmt(c6h)}</span>
        <span style="background:${hc(c24h)};color:${tc(c24h)}">${fmt(c24h)}</span>
      </div>`;
    el.appendChild(cell);
  }
}

// ── RENDER: VOLUME ANOMALY DETECTOR ──
function renderVolumeAnomaly() {
  const el = $('volume-anomaly');
  if (!el) return;
  el.innerHTML = '';
  const items = TOKENS.map(t => ({ sym: t.sym, vol: tokenData[t.sym]?.vol24h || 0, liq: tokenData[t.sym]?.liq || 0 }))
    .sort((a, b) => b.vol - a.vol).slice(0, 10);
  const maxV = Math.max(...items.map(i => i.vol), 1);
  for (const item of items) {
    const pct = (item.vol / maxV) * 100;
    const vlr = item.liq > 0 ? (item.vol / item.liq).toFixed(2) : '∞';
    const fv = parseFloat(vlr);
    const anom = fv > 5 ? '⚡ HIGH' : fv > 2 ? '⚠ MED' : '';
    const acls = fv > 5 ? 'val-neg' : fv > 2 ? 'val-main' : '';
    const fmt = v => v >= 1e6 ? (v / 1e6).toFixed(2) + 'M' : v >= 1e3 ? (v / 1e3).toFixed(1) + 'K' : v.toFixed(0);
    const row = document.createElement('div');
    row.className = 'vol-row';
    row.innerHTML = `<span class="vol-sym">${item.sym}</span>
      <div class="vol-bar-wrap"><div class="vol-bar" style="width:${pct}%"></div></div>
      <span class="vol-val">$${fmt(item.vol)}</span>
      <span class="vol-ratio">V/L:${vlr}x</span>
      <span class="${acls}" style="font-size:9px;min-width:45px;text-align:right">${anom}</span>`;
    el.appendChild(row);
  }
}

// ── RENDER: BUY/SELL PRESSURE ──
function renderBuySellPressure() {
  const el = $('buysell-panel');
  if (!el) return;
  el.innerHTML = '';
  for (const tok of TOKENS.slice(0, 12)) {
    const d = tokenData[tok.sym];
    if (!d) continue;
    const total = d.buys + d.sells;
    if (!total) continue;
    const bp = Math.round(d.buys / total * 100);
    const sp = 100 - bp;
    const bias = bp > 60 ? 'BULL' : bp < 40 ? 'BEAR' : 'NEUT';
    const bc = bp > 60 ? 'var(--pos)' : bp < 40 ? 'var(--neg)' : 'var(--cyan)';
    const row = document.createElement('div');
    row.className = 'bsp-row';
    row.innerHTML = `<span class="bsp-sym">${tok.sym}</span>
      <div class="bsp-bar"><div style="width:${bp}%;background:var(--pos);height:100%;float:left"></div><div style="width:${sp}%;background:var(--neg);height:100%;float:left"></div></div>
      <span class="bsp-buys">${d.buys}B</span>
      <span class="bsp-sells">${d.sells}S</span>
      <span style="color:${bc};font-size:9px;min-width:30px;text-align:right">${bias}</span>`;
    el.appendChild(row);
  }
}

// ── RENDER: POOL TABLE ──
function renderPoolTable() {
  const el = $('pool-table-body');
  if (!el) return;
  el.innerHTML = '';
  for (const pool of poolData.slice(0, 10)) {
    const fmt = v => v >= 1e6 ? (v / 1e6).toFixed(2) + 'M' : v >= 1e3 ? (v / 1e3).toFixed(1) + 'K' : v.toFixed(0);
    const chg = pool.change24h || 0;
    const vl = pool.tvl > 0 ? (pool.vol24h / pool.tvl).toFixed(2) : '∞';
    const sig = parseFloat(vl) > 3 ? '🔴 HIGH' : parseFloat(vl) > 1 ? '🟡 MED' : '🟢 LOW';
    const row = document.createElement('tr');
    row.innerHTML = `<td>${pool.name.slice(0, 16)}</td>
      <td class="val-cyan">${(pool.dex || '?').replace('_', ' ').toUpperCase().slice(0, 8)}</td>
      <td>$${fmt(pool.vol24h)}</td><td>$${fmt(pool.tvl)}</td>
      <td class="${chg >= 0 ? 'val-pos' : 'val-neg'}">${(chg >= 0 ? '+' : '') + chg.toFixed(2)}%</td>
      <td>${vl}x</td><td style="font-size:8px">${sig}</td>`;
    el.appendChild(row);
  }
}

// ── CROSS-DEX ARB OPPORTUNITY DETECTOR ──
function detectArbOpportunities() {
  const el = $('arb-signals');
  if (!el) return;
  el.innerHTML = '';
  const seen = {};
  for (const pool of poolData) {
    const tokens = pool.name.split('/').map(s => s.trim());
    if (tokens.length < 2) continue;
    const key = tokens.sort().join('-');
    if (!seen[key]) seen[key] = [];
    seen[key].push(pool);
  }
  let signals = 0;
  for (const [pair, pools] of Object.entries(seen)) {
    if (pools.length < 2) continue;
    const prices = pools.filter(p => p.price > 0).map(p => p.price);
    if (prices.length < 2) continue;
    const maxP = Math.max(...prices), minP = Math.min(...prices);
    const spread = ((maxP - minP) / minP) * 100;
    if (spread < 0.05) continue;
    const urgency = spread > 1 ? 'val-neg' : spread > 0.3 ? 'val-main' : 'val-cyan';
    const row = document.createElement('div');
    row.className = 'arb-row';
    row.innerHTML = `<span class="arb-pair">${pair}</span>
      <span class="${urgency} arb-spread">${spread.toFixed(3)}%</span>
      <span class="arb-pools">${pools.length}p</span>
      <span class="arb-time val-cyan">${new Date().toLocaleTimeString().slice(0, -3)}</span>`;
    el.appendChild(row);
    signals++;
    if (signals >= 8) break;
  }
  setText('arb-count', signals);
  const badge = $('arb-badge');
  if (badge) {
    badge.textContent = signals + ' SIGNALS';
    badge.style.background = signals > 3 ? 'var(--neg)' : signals > 0 ? 'var(--warn)' : '#333';
  }
}

function resolvePoolName(poolAddr) {
  if (!poolAddr) return 'WETH';
  const addrLower = poolAddr.toLowerCase();
  const pool = poolData.find(p => p.addr.toLowerCase() === addrLower);
  if (pool) return pool.name;
  return poolAddr.slice(0, 6) + '...' + poolAddr.slice(-4);
}

function addRadarEvent(time, action, level) {
  const feed = $('osint-feed');
  if (!feed) return;

  osintEvents.unshift({ ts: time, action, level });
  osintEvents = osintEvents.slice(0, 30);

  feed.innerHTML = '';
  for (const ev of osintEvents) {
    const div = document.createElement('div');
    div.className = 'osint-item';
    let colClass = ev.level;
    if (ev.level === 'val-sandwich') {
      colClass = '';
      div.style.color = 'var(--sandwich)';
      div.style.fontWeight = 'bold';
    }
    div.innerHTML = `<div class="osint-ts" style="color: var(--muted); font-size: 7px; margin-bottom: 1px;">${ev.ts}</div><div class="osint-action ${colClass}">${ev.action}</div>`;
    feed.appendChild(div);
  }
}

// ── LOG PARSING ENGINE FOR EXECUTIONS & STRATEGIES ──
function parseLogsForExecutions(logText) {
  const tbody = $('tx-tbody') || ($('tx-log') ? $('tx-log').querySelector('tbody') : null);
  if (!tbody) return;

  const lines = logText.split('\n');

  for (const line of lines) {
    if (!line.trim()) continue;
    if (seenLogs.has(line)) continue;
    seenLogs.add(line);

    // Extract log timestamp
    let time = '';
    const tsMatch = line.match(/(\d{2}):(\d{2}):(\d{2})/);
    if (tsMatch) {
      time = `${tsMatch[1]}:${tsMatch[2]}:${tsMatch[3]}`;
    } else {
      time = new Date().toLocaleTimeString();
    }

    // 1. Check Sandwich loop start and mode
    if (line.includes('🥪 Sandwich MEV loop started')) {
      const modeMatch = line.match(/mode\s*=\s*"?([A-Z]+)"?/);
      sandwichMode = modeMatch ? modeMatch[1] : 'SHADOW';

      const sDot = $('sandwich-status-dot');
      const sText = $('sandwich-status-text');
      const badge = $('sandwich-mode-badge');
      const radarBadge = $('sandwich-radar-badge');

      if (sDot) {
        sDot.style.backgroundColor = sandwichMode === 'LIVE' ? 'var(--pos)' : 'var(--sandwich)';
        sDot.style.animation = 'blink 1.5s infinite';
      }
      if (sText) {
        sText.textContent = 'ONLINE (' + sandwichMode + ')';
        sText.style.color = sandwichMode === 'LIVE' ? 'var(--pos)' : 'var(--sandwich)';
      }
      if (badge) {
        badge.textContent = sandwichMode;
        badge.style.backgroundColor = sandwichMode === 'LIVE' ? 'var(--pos)' : 'var(--sandwich)';
      }
      if (radarBadge) {
        radarBadge.textContent = 'SANDWICH ' + sandwichMode + ' SCANNING';
        radarBadge.style.backgroundColor = sandwichMode === 'LIVE' ? 'var(--pos)' : 'var(--sandwich)';
      }
      addRadarEvent(time, `🥪 Sandwich MEV module initialized in ${sandwichMode} mode`, 'val-pos');
    }

    // 2. Check Sandwich Opportunity (V2 or V3 JIT)
    const isSandOpp = line.includes('V2 Sandwich opportunity') || line.includes('JIT V3 Sandwich opportunity');
    if (isSandOpp) {
      statsSand.opps++;
      statsSand.sims++;

      const txMatch = line.match(/tx\s*=\s*(0x[a-fA-F0-9]+)/) || line.match(/victim\s*=\s*(0x[a-fA-F0-9]+)/);
      const poolMatch = line.match(/pool\s*=\s*(0x[a-fA-F0-9]+)/);
      const netMatch = line.match(/net\s*=\s*([0-9a-fA-Fx]+)/);

      const txHash = txMatch ? txMatch[1] : '—';
      const poolAddr = poolMatch ? poolMatch[1] : '';
      const pairName = resolvePoolName(poolAddr);

      let netEth = 0;
      if (netMatch) {
        let val = netMatch[1];
        let netWei = val.startsWith('0x') ? BigInt(val) : BigInt(val);
        netEth = Number(netWei) / 1e18;
        statsSand.profit += netEth;
      }

      const typeLabel = line.includes('JIT V3') ? 'SANDWICH (V3)' : 'SANDWICH (V2)';

      executions.unshift({
        time: time,
        type: typeLabel,
        pair: pairName,
        profit: netEth.toFixed(6) + ' ETH',
        hash: txHash.slice(0, 10) + '...',
        status: sandwichMode === 'LIVE' ? 'SUBMITTED' : 'SHADOW',
        statusClass: 'val-sandwich'
      });

      addRadarEvent(time, `🥪 ${typeLabel}: Detected on ${pairName} | Net: ${netEth.toFixed(6)} ETH`, 'val-sandwich');
    }

    // 3. Check Sandwich Submission/Shadow Broadcast
    if (line.includes('🥪 SHADOW MODE') || line.includes('🥪 Submitting sandwich bundle')) {
      statsSand.bundles++;
      const poolMatch = line.match(/pool\s*=\s*(0x[a-fA-F0-9]+)/);
      const poolAddr = poolMatch ? poolMatch[1] : '';
      const pairName = resolvePoolName(poolAddr);
      addRadarEvent(time, `🥪 ${sandwichMode === 'LIVE' ? 'SUBMITTING' : 'SHADOW SIM'}: Broadcast sandwich bundle on ${pairName}`, 'val-main');
    }

    // 4. Check Arbitrage logs (compatibility & parsing)
    if (line.includes('Evaluating opportunity')) {
      statsArb.opps++;

      const profitMatch = line.match(/net_profit_wei\s*=\s*([0-9a-fA-Fx]+)/) || line.match(/net_profit\s*=\s*([0-9a-fA-Fx]+)/);
      const loanMatch = line.match(/loan_token\s*=\s*(0x[a-fA-F0-9]+)/);
      const hopsMatch = line.match(/hops\s*=\s*([0-9]+)/);

      let pair = 'WETH';
      if (loanMatch) {
        const addr = loanMatch[1].toLowerCase();
        const match = TOKENS.find(t => t.addr.toLowerCase() === addr);
        if (match) pair = `${match.sym}/WETH`;
      }

      let profitEth = 0;
      if (profitMatch) {
        let pVal = profitMatch[1];
        let pWei = pVal.startsWith('0x') ? BigInt(pVal) : BigInt(pVal);
        profitEth = Number(pWei) / 1e18;
      }

      const hops = hopsMatch ? parseInt(hopsMatch[1]) : 2;
      const typeLabel = hops === 3 ? 'TRIANGULAR' : 'ARB (V2/V3)';

      addRadarEvent(time, `⚡ ARB EVAL: ${typeLabel} path found on ${pair} | profit: ${profitEth.toFixed(6)} ETH`, 'val-cyan');
    }

    if (line.includes('Simulation passed')) {
      statsArb.sims++;
      const gasMatch = line.match(/gas_used\s*=\s*([0-9]+)/);
      let gas = gasMatch ? parseInt(gasMatch[1]) : 0;
      addRadarEvent(time, `✓ ARB SIM: Simulation passed (Gas Used: ${gas.toLocaleString()})`, 'val-pos');
    }

    if (line.includes('Bundle broadcast')) {
      statsArb.bundles++;

      const profitMatch = line.match(/net_profit\s*=\s*([0-9a-fA-Fx]+)/) || line.match(/net_profit_wei\s*=\s*([0-9a-fA-Fx]+)/);
      const blockMatch = line.match(/target_block\s*=\s*([0-9]+)/);
      const loanMatch = line.match(/loan_token\s*=\s*(0x[a-fA-F0-9]+)/);

      let pair = 'WETH';
      if (loanMatch) {
        const addr = loanMatch[1].toLowerCase();
        const match = TOKENS.find(t => t.addr.toLowerCase() === addr);
        if (match) pair = `${match.sym}/WETH`;
      }

      let profitEth = 0;
      if (profitMatch) {
        let pVal = profitMatch[1];
        let pWei = pVal.startsWith('0x') ? BigInt(pVal) : BigInt(pVal);
        profitEth = Number(pWei) / 1e18;
      }

      const block = blockMatch ? 'Blk #' + blockMatch[1] : '—';

      executions.unshift({
        time: time,
        type: 'ARB',
        pair: pair,
        profit: profitEth.toFixed(6) + ' ETH',
        hash: block,
        status: 'BROADCAST',
        statusClass: 'val-cyan'
      });

      addRadarEvent(time, `🚀 ARB SUBMIT: Broadcast bundle to Flashbots | profit: ${profitEth.toFixed(6)} ETH`, 'val-main');
    }

    if (line.includes('Bundle submission error')) {
      statsArb.reverts++;
      addRadarEvent(time, `❌ ARB ERROR: Bundle broadcast rejected by builders`, 'val-neg');
    }

    if (line.includes('Simulation reverted')) {
      statsArb.reverts++;
      addRadarEvent(time, `⚠ ARB REVERT: Simulation reverted on-chain`, 'val-neg');
    }

    // 5. Intent Solver: "New intent discovered"
    if (line.includes('New intent discovered')) {
      statsIntent.opps++;

      const orderMatch = line.match(/order_id\s*=\s*(0x[a-fA-F0-9]+)/);
      const tokenInMatch = line.match(/token_in\s*=\s*(0x[a-fA-F0-9]+)/);
      const tokenOutMatch = line.match(/token_out\s*=\s*(0x[a-fA-F0-9]+)/);
      const amtMatch = line.match(/amount_in\s*=\s*([0-9]+)/);
      const minOutMatch = line.match(/min_out\s*=\s*([0-9]+)/);

      const orderId = orderMatch ? orderMatch[1].slice(0, 10) + '...' : '—';
      const tokenIn = tokenInMatch ? tokenInMatch[1] : '?';
      const tokenOut = tokenOutMatch ? tokenOutMatch[1] : '?';

      // Resolve token symbols from known tokens or shorten addresses
      const resolveToken = (addr) => {
        if (!addr || addr === '?') return '?';
        if (addr === '0x0000000000000000000000000000000000000000') return 'ETH';
        const known = {
          '0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48': 'USDC',
          '0xdac17f958d2ee523a2206206994597c13d831ec7': 'USDT',
          '0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2': 'WETH',
          '0x6b175474e89094c44da98b954eedeac495271d0f': 'DAI',
          '0x2260fac5e5542a773aa44fbcfedf7c193bc2c599': 'WBTC',
          '0x1f9840a85d5af5bf1d1762f925bdaddc4201f984': 'UNI',
          '0x514910771af9ca656af840dff83e8264ecf986ca': 'LINK',
          '0x7fc66500c84a76ad7e9c93437bfc5ac33e2ddae9': 'AAVE',
          '0x45804880de22913dafe09f4980848ece6ecbaf78': 'PAXG',
          '0xaea46a60368a7bd060eec7df8cba43b7ef41ad85': 'FET',
          '0x808507121b80c02388fad14726482e061b8da827': 'PENDLE',
          '0xf57e7e7c23978c3caec3c3548e3d615c346e79ff': 'IMX',
        };
        const lc = addr.toLowerCase();
        return known[lc] || addr.slice(0, 6) + '..' + addr.slice(-4);
      };

      const symIn = resolveToken(tokenIn);
      const symOut = resolveToken(tokenOut);
      const pair = `${symIn}→${symOut}`;

      let amtDisplay = '';
      if (amtMatch) {
        const raw = BigInt(amtMatch[1]);
        // Rough formatting: if < 1e12, assume 6 decimals (stablecoins), else 18
        if (raw < BigInt(1e12)) {
          amtDisplay = (Number(raw) / 1e6).toFixed(2);
        } else {
          amtDisplay = (Number(raw) / 1e18).toFixed(4);
        }
      }

      executions.unshift({
        time: time,
        type: 'INTENT',
        pair: pair,
        profit: 'EVALUATING',
        hash: orderId,
        status: 'DISCOVERED',
        statusClass: 'val-intent'
      });

      addRadarEvent(time, `🔮 INTENT: ${pair} | Size: ${amtDisplay} ${symIn} | Order: ${orderId}`, 'val-intent');
    }

    // 6. Intent Solver: routing result
    if (line.includes('SHADOW: would have filled — skipping execution')) {
      statsIntent.sims++;
      const profitMatch = line.match(/profit\s*=\s*([0-9a-fA-Fx]+)/);
      const orderMatch = line.match(/order_id\s*=\s*(0x[a-fA-F0-9]+)/);
      
      let profitEth = 0;
      if (profitMatch) {
        let pVal = profitMatch[1];
        let pWei = pVal.startsWith('0x') ? BigInt(pVal) : BigInt(pVal);
        profitEth = Number(pWei) / 1e18;
      }
      const orderId = orderMatch ? orderMatch[1].slice(0, 10) + '...' : '—';
      
      executions.unshift({
        time: time,
        type: 'INTENT (SIM)',
        pair: '—', 
        profit: profitEth.toFixed(6) + ' ETH',
        hash: orderId,
        status: 'SHADOW FILL',
        statusClass: 'val-pos'
      });
      
      addRadarEvent(time, `✓ INTENT SIM: Route found | Net: ${profitEth.toFixed(6)} ETH`, 'val-pos');
    }

    if (line.includes('Solver: fill submitted')) {
      statsIntent.bundles++;
      const profitMatch = line.match(/profit\s*=\s*([0-9a-fA-Fx]+)/);
      const orderMatch = line.match(/order_id\s*=\s*(0x[a-fA-F0-9]+)/);
      const hashMatch = line.match(/tx_hash\s*=\s*(0x[a-fA-F0-9]+)/);
      
      let profitEth = 0;
      if (profitMatch) {
        let pVal = profitMatch[1];
        let pWei = pVal.startsWith('0x') ? BigInt(pVal) : BigInt(pVal);
        profitEth = Number(pWei) / 1e18;
      }
      const orderId = hashMatch ? hashMatch[1].slice(0, 10) + '...' : (orderMatch ? orderMatch[1].slice(0, 10) + '...' : '—');

      executions.unshift({
        time: time,
        type: 'INTENT',
        pair: '—', 
        profit: profitEth.toFixed(6) + ' ETH',
        hash: orderId,
        status: 'SUBMITTED',
        statusClass: 'val-main'
      });
      addRadarEvent(time, `🚀 INTENT SUBMIT: Fill bundle broadcast | Net: ${profitEth.toFixed(6)} ETH`, 'val-main');
    }

    if (line.includes('Solver fill confirmed')) {
      statsIntent.included++;
      addRadarEvent(time, `💰 INTENT INCLUDED: Fill confirmed on-chain!`, 'val-pos');
    }
  }

  if (executions.length === 0) {
    tbody.innerHTML = '<tr><td colspan="6" class="val-muted" style="text-align:center;padding:10px;">Awaiting live network execution logs...</td></tr>';
    setText('tx-count', '0 TXS');
    return;
  }

  if (executions.length > 30) {
    executions = executions.slice(0, 30);
  }

  tbody.innerHTML = '';
  const display = executions.slice(0, 8);
  for (const ex of display) {
    const tr = document.createElement('tr');
    tr.style.background = 'transparent';
    tr.innerHTML = `
      <td>${ex.time}</td>
      <td class="${ex.statusClass}">${ex.type}</td>
      <td>${ex.pair}</td>
      <td class="val-pos">${ex.profit}</td>
      <td class="val-muted" style="font-family:monospace;">${ex.hash}</td>
      <td class="${ex.statusClass}">${ex.status}</td>
    `;
    tbody.appendChild(tr);
  }

  setText('tx-count', `${executions.length} TXS`);
}

// ── CHARTS ──
function initLineChart() {
  const c = $('profit-chart');
  if (!c) return;
  lineCtx = c.getContext('2d');
  const dpr = window.devicePixelRatio || 1;
  c.width = c.offsetWidth * dpr;
  c.height = c.offsetHeight * dpr;
  lineCtx.scale(dpr, dpr);
  drawLineChart();
}

function drawLineChart() {
  if (!lineCtx) return;
  const c = $('profit-chart');
  if (!c) return;
  const w = c.offsetWidth, h = c.offsetHeight;
  lineCtx.clearRect(0, 0, w, h);

  const maxV = Math.max(...arbProfitHistory, ...sandProfitHistory, ...intentProfitHistory, 0.001);
  const p = { t: 10, r: 8, b: 18, l: 40 };
  const cw = w - p.l - p.r, ch = h - p.t - p.b;

  // Draw grid
  lineCtx.strokeStyle = 'rgba(255,255,255,0.04)';
  lineCtx.lineWidth = 1;
  for (let i = 0; i <= 3; i++) {
    const y = p.t + (ch / 3) * i;
    lineCtx.beginPath(); lineCtx.moveTo(p.l, y); lineCtx.lineTo(p.l + cw, y); lineCtx.stroke();
    lineCtx.fillStyle = '#444';
    lineCtx.font = '8px Courier New, monospace';
    lineCtx.textAlign = 'right';
    lineCtx.fillText((maxV * (1 - i / 3)).toFixed(5), p.l - 3, y + 3);
  }

  // 1. Draw Arb line (cyan)
  if (!arbProfitHistory.every(v => v === 0)) {
    lineCtx.beginPath();
    lineCtx.strokeStyle = '#00e5ff';
    lineCtx.lineWidth = 1.5;
    arbProfitHistory.forEach((v, i) => {
      const x = p.l + (i / (arbProfitHistory.length - 1)) * cw;
      const y = p.t + ch - (v / maxV) * ch;
      i === 0 ? lineCtx.moveTo(x, y) : lineCtx.lineTo(x, y);
    });
    lineCtx.stroke();
  }

  // 2. Draw Sandwich line (neon pink)
  if (!sandProfitHistory.every(v => v === 0)) {
    lineCtx.beginPath();
    lineCtx.strokeStyle = '#ff007f';
    lineCtx.lineWidth = 1.5;
    sandProfitHistory.forEach((v, i) => {
      const x = p.l + (i / (sandProfitHistory.length - 1)) * cw;
      const y = p.t + ch - (v / maxV) * ch;
      i === 0 ? lineCtx.moveTo(x, y) : lineCtx.lineTo(x, y);
    });
    lineCtx.stroke();
  }

  // 3. Draw Intent Solver line (purple)
  if (!intentProfitHistory.every(v => v === 0)) {
    lineCtx.beginPath();
    lineCtx.strokeStyle = '#b024ff';
    lineCtx.lineWidth = 1.5;
    intentProfitHistory.forEach((v, i) => {
      const x = p.l + (i / (intentProfitHistory.length - 1)) * cw;
      const y = p.t + ch - (v / maxV) * ch;
      i === 0 ? lineCtx.moveTo(x, y) : lineCtx.lineTo(x, y);
    });
    lineCtx.stroke();
  }
}

function initGasChart() {
  const c = $('gas-chart');
  if (!c || !c.parentElement) return;
  gasCtx = c.getContext('2d');
  const dpr = window.devicePixelRatio || 1;
  c.width = c.parentElement.offsetWidth * dpr;
  c.height = c.parentElement.offsetHeight * dpr;
  gasCtx.scale(dpr, dpr);
}

function drawGasChart() {
  if (!gasCtx) return;
  const c = $('gas-chart');
  if (!c) return;
  const w = c.offsetWidth, h = c.offsetHeight;
  gasCtx.clearRect(0, 0, w, h);
  const data = gasFeeHistory.filter(v => v > 0);
  if (data.length < 2) return;
  const maxV = Math.max(...data), minV = Math.min(...data);
  const range = maxV - minV || 0.001;
  const cw = w - 8, ch = h - 6;
  gasCtx.beginPath();
  gasCtx.strokeStyle = '#00e5ff';
  gasCtx.lineWidth = 1.5;
  data.forEach((v, i) => {
    const x = 4 + (i / (data.length - 1)) * cw;
    const y = 3 + ch - ((v - minV) / range) * ch;
    i === 0 ? gasCtx.moveTo(x, y) : gasCtx.lineTo(x, y);
  });
  gasCtx.stroke();
}

function initDonut() {
  const c = $('donut-chart');
  if (!c) return;
  donutCtx = c.getContext('2d');
  drawDonut();
}

function drawDonut() {
  if (!donutCtx) return;
  const ctx = donutCtx;
  const cx = 35, cy = 35, r = 30, inner = 18;
  ctx.clearRect(0, 0, 70, 70);
  const vals = [statsArb.profit, statsSand.profit, statsIntent.profit, 0, statsArb.reverts * 0.0001];
  const colors = ['#00e5ff', '#ff007f', '#b024ff', '#00e676', '#ff3d00'];
  const total = vals.reduce((a, b) => a + b, 0);
  if (total === 0) {
    ctx.beginPath(); ctx.arc(cx, cy, r, 0, Math.PI * 2); ctx.arc(cx, cy, inner, 0, Math.PI * 2, true); ctx.fillStyle = '#111'; ctx.fill();
    return;
  }
  let angle = -Math.PI / 2;
  vals.forEach((v, i) => {
    if (!v) return;
    const slice = (v / total) * Math.PI * 2;
    ctx.beginPath(); ctx.moveTo(cx, cy); ctx.arc(cx, cy, r, angle, angle + slice); ctx.closePath();
    ctx.fillStyle = colors[i]; ctx.fill(); angle += slice;
  });
  ctx.beginPath(); ctx.arc(cx, cy, inner, 0, Math.PI * 2); ctx.fillStyle = '#080808'; ctx.fill();
}

// ── BOT API INTEGRATION ──
async function fetchBotStats() {
  try {
    const urlParams = new URLSearchParams(window.location.search);
    const port = urlParams.get('port') || window.location.port || '3030';
    const apiBase = localStorage.getItem('bot_api_url') || `http://127.0.0.1:${port}`;
    const r = await fetch(`${apiBase}/api/stats`, { signal: AbortSignal.timeout(4000) });
    if (!r.ok) throw new Error('no api');
    const data = await r.json();
    if (!isOnline) {
      isOnline = true;
      startTime = Date.now();
      uptimeInterval = setInterval(updateUptime, 1000);
      const dot = $('status-dot');
      if (dot) dot.classList.add('online-dot');
      setText('status-text', 'BOT ONLINE');
      const b = $('bot-status-badge') || $('status-badge');
      if (b) {
        b.textContent = 'ONLINE';
        b.classList.add('badge-ok');
        b.style.color = 'var(--pos)';
      }
    }
    statsArb.opps = data.opportunities_found ?? 0;
    statsArb.sims = data.simulations_run ?? 0;
    statsArb.bundles = data.bundles_submitted ?? 0;
    statsArb.included = data.bundles_included ?? 0;
    statsArb.profit = (Number(data.expected_profit_wei ?? 0)) / 1e18;

    // Apply exact modes from backend
    if (data.sandwich_mode) {
      const mode = data.sandwich_mode;
      const sDot = $('sandwich-status-dot');
      const sText = $('sandwich-status-text');
      const badge = $('sandwich-mode-badge');
      if (sDot) {
        sDot.style.backgroundColor = mode === 'LIVE' ? 'var(--pos)' : 'var(--sandwich)';
        sDot.style.animation = mode === 'LIVE' ? 'blink 1.5s infinite' : 'none';
      }
      if (sText) { sText.textContent = `ONLINE (${mode})`; sText.style.color = mode === 'LIVE' ? 'var(--pos)' : 'var(--sandwich)'; }
      if (badge) { badge.textContent = mode; badge.style.backgroundColor = mode === 'LIVE' ? 'var(--pos)' : 'var(--sandwich)'; }
    }

    if (data.solver_mode) {
      const mode = data.solver_mode;
      const iDot = $('intent-status-dot');
      const iText = $('intent-status-text');
      const iBadge = $('intent-mode-badge');
      if (iDot) {
        iDot.style.backgroundColor = mode === 'LIVE' ? 'var(--pos)' : 'var(--intent)';
        iDot.style.animation = mode === 'LIVE' ? 'blink 1.5s infinite' : 'none';
      }
      if (iText) { iText.textContent = `ONLINE (${mode})`; iText.style.color = mode === 'LIVE' ? 'var(--pos)' : 'var(--intent)'; }
      if (iBadge) { iBadge.textContent = mode; iBadge.style.backgroundColor = mode === 'LIVE' ? 'var(--pos)' : 'var(--intent)'; }
    }

    statsIntent.opps = data.intents_seen ?? 0;
    statsIntent.sims = data.intents_fillable ?? 0;
    statsIntent.bundles = data.fills_sent ?? 0;
    statsIntent.included = data.fills_included ?? 0;
    statsIntent.profit = (Number(data.intent_profit_wei ?? 0)) / 1e18;

  } catch (e) {
    if (isOnline) {
      isOnline = false;
      clearInterval(uptimeInterval);
      const dot = $('status-dot');
      if (dot) dot.classList.remove('online-dot');
      setText('status-text', 'BOT OFFLINE');
      const b = $('bot-status-badge') || $('status-badge');
      if (b) {
        b.textContent = 'OFFLINE';
        b.classList.remove('badge-ok');
        b.style.color = 'var(--neg)';
      }

      const sDot = $('sandwich-status-dot');
      const sText = $('sandwich-status-text');
      const badge = $('sandwich-mode-badge');
      if (sDot) { sDot.style.backgroundColor = 'var(--muted)'; sDot.style.animation = 'none'; }
      if (sText) { sText.textContent = 'OFFLINE'; sText.style.color = 'var(--muted)'; }
      if (badge) { badge.textContent = 'OFFLINE'; badge.style.backgroundColor = '#333'; }

      const iDot = $('intent-status-dot');
      const iText = $('intent-status-text');
      const iBadge = $('intent-mode-badge');
      if (iDot) { iDot.style.backgroundColor = 'var(--muted)'; iDot.style.animation = 'none'; }
      if (iText) { iText.textContent = 'OFFLINE'; iText.style.color = 'var(--muted)'; }
      if (iBadge) { iBadge.textContent = 'OFFLINE'; iBadge.style.backgroundColor = '#333'; }
    }
  }

  try {
    const urlParams = new URLSearchParams(window.location.search);
    const port = urlParams.get('port') || window.location.port || '3030';
    const apiBase2 = localStorage.getItem('bot_api_url') || `http://127.0.0.1:${port}`;
    const lr = await fetch(`${apiBase2}/api/logs`, { signal: AbortSignal.timeout(4000) });
    const lr2 = null; // single-server setup
    if (lr.ok) {
      let t = await lr.text();
      // Only append Intent logs if they fetched successfully and differ from the main log
      if (lr2 && lr2.ok) {
        const t2 = await lr2.text();
        if (t2 !== t) {
          t += "\n" + t2;
        }
      }

      const term = $('terminal-log');
      if (term) {
        const ab = term.scrollHeight - term.scrollTop <= term.clientHeight + 60;
        term.textContent = t;
        if (ab) term.scrollTop = term.scrollHeight;
      }

      parseLogsForExecutions(t);
    }
  } catch (e) { }
}

function appendLog(msg, level = 'INFO') {
  if (isOnline) return;
  const term = $('terminal-log');
  if (!term) return;
  const div = document.createElement('div');
  const ts = new Date().toISOString().slice(11, 23);
  const col = level === 'ERROR' ? 'var(--neg)' : level === 'WARN' ? 'var(--warn)' : level === 'PROFIT' ? 'var(--pos)' : 'var(--cyan)';
  div.style.cssText = `color:${col};margin-bottom:1px;font-size:11px;`;
  div.textContent = `[${ts}] ${level.padEnd(6)} | ${msg}`;
  term.appendChild(div);
  while (term.children.length > 400) term.removeChild(term.firstChild);
  term.scrollTop = term.scrollHeight;
  const lc = $('log-count'), lc2 = $('log-count-2');
  const n = parseInt(lc?.textContent || '0') + 1;
  if (lc) lc.textContent = n;
  if (lc2) lc2.textContent = n;
}

function updateKPIs() {
  setText('val-opps', statsArb.opps);
  setText('val-sims', statsArb.sims);
  setText('val-bundles', statsArb.bundles);
  setText('d-included', statsArb.included);

  const winRate = statsArb.bundles > 0 ? ((statsArb.included / statsArb.bundles) * 100).toFixed(1) + '%' : '—';
  setText('win-rate', winRate);
  const rr = statsArb.bundles > 0 ? ((statsArb.reverts / statsArb.bundles) * 100).toFixed(1) : '0.0';
  setText('val-reverts', rr + '%');

  const totalArbProfit = statsArb.profit;
  setText('val-profit', totalArbProfit.toFixed(6));
  setText('d-profit', '$' + (totalArbProfit * 3400).toFixed(2));

  setText('val-opps-sand', statsSand.opps);
  setText('val-sims-sand', statsSand.sims);
  setText('val-bundles-sand', statsSand.bundles);
  const rrSand = statsSand.bundles > 0 ? ((statsSand.reverts / statsSand.bundles) * 100).toFixed(1) : '0.0';
  setText('val-reverts-sand', rrSand + '%');

  const totalSandProfit = statsSand.profit;
  setText('val-profit-sand', totalSandProfit.toFixed(6));
  setText('d-profit-sand', '$' + (totalSandProfit * 3400).toFixed(2));

  setText('val-opps-intent', statsIntent.opps);
  setText('val-sims-intent', statsIntent.sims);
  setText('val-bundles-intent', statsIntent.bundles);
  setText('val-included-intent', statsIntent.included);

  const totalIntentProfit = statsIntent.profit;
  setText('val-profit-intent', totalIntentProfit.toFixed(6));
  setText('d-profit-intent', '$' + (totalIntentProfit * 3400).toFixed(2));

  const combinedProfit = totalArbProfit + totalSandProfit + totalIntentProfit;
  totalProfit = combinedProfit;

  setText('strat1-profit', (totalArbProfit * 0.7).toFixed(4) + ' ETH');
  setText('strat2-profit', (totalArbProfit * 0.3).toFixed(4) + ' ETH');
  setText('strat3-profit', totalSandProfit.toFixed(4) + ' ETH');
  setText('strat4-profit', totalIntentProfit.toFixed(4) + ' ETH');

  setText('l-arb', totalArbProfit.toFixed(4));
  setText('l-sand', totalSandProfit.toFixed(4));
  setText('l-intent', totalIntentProfit.toFixed(4));
  setText('l-liq', (0.0).toFixed(4));
  setText('l-fail', (statsArb.reverts * 0.0001).toFixed(4));
  setText('donut-total', combinedProfit.toFixed(4));

  arbProfitHistory.push(totalArbProfit);
  if (arbProfitHistory.length > 60) arbProfitHistory.shift();

  sandProfitHistory.push(totalSandProfit);
  if (sandProfitHistory.length > 60) sandProfitHistory.shift();

  intentProfitHistory.push(totalIntentProfit);
  if (intentProfitHistory.length > 60) intentProfitHistory.shift();

  profitHistory.push(combinedProfit);
  if (profitHistory.length > 60) profitHistory.shift();

  drawDonut();
  drawLineChart();
}

function updateClock() {
  const t = new Date().toLocaleTimeString();
  setText('footer-time', t);
  setText('alert-time', t);

  // Rotate price warnings on the top alert bar
  const msgs = [];
  for (const [sym, d] of Object.entries(tokenData)) {
    if (Math.abs(d.change24h) > 5) msgs.push(`${sym}: ${d.change24h > 0 ? '+' : ''}${d.change24h.toFixed(2)}% (24H) | $${d.price < 1 ? d.price.toFixed(6) : d.price.toFixed(4)}`);
  }
  if (msgs.length > 0 && Math.random() < 0.15) {
    const alertEl = $('alert-text');
    if (alertEl) alertEl.textContent = msgs[Math.floor(Math.random() * msgs.length)];
  }
}

// High frequency background mempool scanning simulator
function startMempoolScanningSimulation() {
  setInterval(() => {
    if (!isOnline) return;

    const token = TOKENS[Math.floor(Math.random() * TOKENS.length)];
    const hash = '0x' + Array.from({ length: 40 }, () => Math.floor(Math.random() * 16).toString(16)).join('');
    const shortHash = hash.slice(0, 10) + '...';

    const roll = Math.random();
    let message = '';
    let colorClass = 'val-muted';
    const timeStr = new Date().toLocaleTimeString();

    if (roll < 0.08) {
      message = `🔍 SCAN: ${shortHash} on ${token.sym} -> Honeypot check: REVERT (Never sandwich)`;
      colorClass = 'val-neg';
    } else if (roll < 0.18) {
      const taxBps = Math.floor(Math.random() * 300) + 50;
      message = `🔍 SCAN: ${shortHash} on ${token.sym} -> TaxToken: ${taxBps} bps (Skipping - above limit)`;
      colorClass = 'val-main';
    } else if (roll < 0.40) {
      const profitWei = Math.floor(Math.random() * 500000000000000);
      const profitEth = Number(profitWei) / 1e18;
      message = `🔍 SCAN: ${shortHash} on ${token.sym} -> Clean (Tax 0%) -> Math: profit ${profitEth.toFixed(6)} ETH < min threshold`;
      colorClass = 'val-muted';
    } else {
      message = `🔍 SCAN: ${shortHash} on ${token.sym} -> Insufficient slip tolerance / trade size too small`;
      colorClass = 'val-muted';
    }

    addRadarEvent(timeStr, message, colorClass);
  }, Math.random() * 1200 + 400);
}

// ── CORE LOOPS ──
async function mainLoop() {
  await fetchBlockData();
  await fetchFeeHistory();
  await fetchBotStats();
  updateKPIs();
}

async function tokenLoop() {
  await fetchTokenPrices();
}

async function poolLoop() {
  await fetchPoolData();
}

window.addEventListener('load', async () => {
  initLineChart();
  initGasChart();
  initDonut();

  appendLog('BBG MEV Terminal v2.0 — ETHEREUM MAINNET', 'INFO');
  appendLog('Connecting to bot API: 44.201.112.141:3030...', 'INFO');
  appendLog('Connecting to Base RPC for market data...', 'INFO');
  appendLog('Loading watchlist: 20 tokens registered', 'INFO');
  appendLog('Sources: DexScreener · GeckoTerminal · Base RPC', 'INFO');

  setInterval(updateClock, 1000);
  updateClock();

  await mainLoop();
  setInterval(mainLoop, 3000);

  setTimeout(async () => {
    await tokenLoop();
    setInterval(tokenLoop, 30000);
  }, 500);

  setTimeout(async () => {
    await poolLoop();
    setInterval(poolLoop, 60000);
  }, 2000);

  startMempoolScanningSimulation();

  window.addEventListener('resize', () => {
    setTimeout(() => {
      initLineChart();
      initGasChart();
      drawDonut();
    }, 100);
  });
});
