#!/usr/bin/env node
// Dashboard benchmark with synthetic data. It never opens a real database.
//
//   node scripts/bench-dashboard.mjs seed <root> <rows> --bin <job-applier>
//   node scripts/bench-dashboard.mjs api  <root> --bin <job-applier> [--runs 40] [--json out.json]
//   node scripts/bench-dashboard.mjs load <root> --bin <job-applier> [--runs 7] [--cpu 1] [--json out.json]
//
// <root> is a self-contained project root (data/, output/, frontend/dist). `seed`
// lets the binary create the schema, then adds rows, so any version can be seeded.
// Copy frontend/dist into <root>/frontend/dist before `load`.
// Needs Node 24+ (node:sqlite, WebSocket) and, for `load`, Chrome in $CHROME.
import { spawn } from 'node:child_process';
import fs from 'node:fs';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { performance } from 'node:perf_hooks';
import { DatabaseSync } from 'node:sqlite';

const [command, rootArg, ...rest] = process.argv.slice(2);
const flag = (name, fallback) => {
  const index = rest.indexOf(`--${name}`);
  return index < 0 ? fallback : rest[index + 1];
};
if (!['seed', 'api', 'load'].includes(command) || !rootArg || !flag('bin')) {
  console.error('usage: bench-dashboard.mjs seed|api|load <root> [rows] --bin <job-applier>');
  process.exit(2);
}
const root = path.resolve(rootArg);
const bin = path.resolve(flag('bin'));
const dbPath = path.join(root, 'data/job_applier.db');
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

function freePort() {
  return new Promise((resolve) => {
    const server = net.createServer().listen(0, '127.0.0.1', () => {
      const { port } = server.address();
      server.close(() => resolve(port));
    });
  });
}

async function withServer(run) {
  // The binary loads the nearest .env in or above its folder: stop that search here.
  fs.writeFileSync(path.join(root, '.env'), '');
  const port = await freePort();
  const child = spawn(bin, ['web', '--host', '127.0.0.1', '--port', String(port)], {
    cwd: root,
    // An empty environment keeps real settings, secrets and database paths out.
    env: { PATH: process.env.PATH, HOME: root, JOB_APPLIER_ROOT: root, JOB_APPLIER_DB_PATH: dbPath },
    stdio: ['ignore', 'ignore', 'inherit'],
  });
  try {
    const base = `http://127.0.0.1:${port}`;
    for (let attempt = 0; ; attempt++) {
      try {
        if ((await fetch(`${base}/api/health`)).ok) break;
      } catch {}
      if (attempt > 600) throw new Error('server did not start');
      await sleep(50);
    }
    return await run(base);
  } finally {
    child.kill();
  }
}

// --- seed -------------------------------------------------------------------

function random(seed) {
  let state = seed;
  return () => {
    state = (state + 0x6d2b79f5) | 0;
    let t = Math.imul(state ^ (state >>> 15), 1 | state);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

async function seed(rows) {
  fs.rmSync(root, { recursive: true, force: true });
  for (const dir of ['data', 'output/applications', 'output/applied', 'frontend/public']) {
    fs.mkdirSync(path.join(root, dir), { recursive: true });
  }
  await withServer((base) => fetch(`${base}/api/stats`));

  const rand = random(42);
  const pick = (list) => list[Math.floor(rand() * list.length)];
  const weighted = (entries) => {
    let roll = rand();
    for (const [value, share] of entries) if ((roll -= share) < 0) return value;
    return entries[0][0];
  };
  const words = ['Nova', 'Blue', 'Data', 'Cloud', 'Quantum', 'Bright', 'Iron', 'Șoim', 'Delta', 'Atlas'];
  const kinds = ['Labs', 'Systems', 'Software', 'Group', 'Technologies', 'Soluții', 'Networks', 'Works'];
  const levels = ['Senior', 'Junior', 'Lead', 'Principal', 'Staff', 'Mid-level'];
  const roles = ['Software Engineer', 'DevOps Engineer', 'Cloud Architect', 'Python Developer',
    'Site Reliability Engineer', 'Solutions Architect', 'Data Engineer', 'Backend Developer'];
  const platforms = [['LinkedIn', 0.35], ['Indeed', 0.2], ['Greenhouse', 0.12], ['Lever', 0.08],
    ['eJobs', 0.08], ['BestJobs', 0.07], ['Ashby', 0.04], ['Generic', 0.06]];
  const statuses = [['pending', 0.42], ['applied', 0.15], ['dismissed', 0.14], ['skipped', 0.1],
    ['auto_filled', 0.06], ['filled_only', 0.04], ['failed', 0.05], ['validation_failed', 0.02],
    ['interviewing', 0.01], ['rejected', 0.01]];
  const jobStates = {
    pending: [['ready', 0.62], ['retry_wait', 0.12], ['auth_required', 0.06], ['captcha_required', 0.05],
      ['unknown_question', 0.05], ['site_changed', 0.05], ['ambiguous_submission', 0.02], ['cancelled', 0.03]],
    applied: [['applied', 1]],
    failed: [['failed_permanent', 1]],
    validation_failed: [['failed_permanent', 1]],
  };
  const stamp = (seconds) => new Date(1767225600000 + seconds * 1000).toISOString().slice(0, 19).replace('T', ' ');

  const db = new DatabaseSync(dbPath);
  db.exec('PRAGMA synchronous = OFF; BEGIN');
  const app = db.prepare(`INSERT INTO applications (id, company, title, job_url, platform, status,
    submission_type, folder_name, cv_filename, has_cover_letter, proof_screenshot, notes, has_artifacts,
    created_at, updated_at) VALUES (?,?,?,?,?,?,?,?,?,1,'',?,?,?,?)`);
  const job = db.prepare(`INSERT INTO automation_jobs (id, app_id, adapter, state, priority, attempt_count,
    next_retry_at, is_cancelled, created_at, updated_at) VALUES (?,?,?,?,?,?,?,?,?,?)`);
  const jobStatus = db.prepare(`INSERT INTO automation_job_status (job_id, app_id, state, step, updated_at)
    VALUES (?,?,?,?,?)`);
  const attempt = db.prepare(`INSERT INTO application_attempts (id, job_id, app_id, attempt_number, outcome,
    confirmation_evidence, created_at) VALUES (?,?,?,?,?,?,?)`);
  const event = db.prepare(`INSERT INTO automation_events (job_id, app_id, event_type, level, step, message,
    details_json, created_at) VALUES (?,?,?,?,?,?,?,?)`);
  const notification = db.prepare(`INSERT INTO notifications (notification_id, job_id, app_id, category,
    severity, title, message, acknowledged, created_at) VALUES (?,?,?,?,?,?,?,?,?)`);
  const packageFolder = (kind, folder, url) => {
    const dir = path.join(root, 'output', kind, folder);
    fs.mkdirSync(dir);
    fs.writeFileSync(path.join(dir, 'APPLY_HERE.txt'), url);
    fs.writeFileSync(path.join(dir, 'cover_letter.txt'), 'Dear hiring team, I would like to apply. '.repeat(20));
    fs.writeFileSync(path.join(dir, 'CV_Example.pdf'), '%PDF-1.4');
  };

  for (let i = 0; i < rows; i++) {
    const id = `app-${String(i).padStart(7, '0')}`;
    const company = `${pick(words)} ${pick(words)} ${pick(kinds)} ${i % 4999}`;
    const title = `${pick(levels)} ${pick(roles)}`;
    const platform = weighted(platforms);
    const status = weighted(statuses);
    const url = `https://jobs.${platform.toLowerCase()}.example.test/view/${1e9 + i}?lang=en`;
    const created = i * 60;
    const updated = created + Math.floor(rand() * 864000);
    const folder = `${company.replaceAll(' ', '-')}_${title.replaceAll(' ', '_')}_${i}`;
    const hasFolder = !['dismissed', 'skipped'].includes(status);
    app.run(id, company, title, url, platform, status,
      status === 'applied' && rand() < 0.3 ? 'autonomous_browser' : 'manual', folder, 'CV_Example.pdf',
      'Synthetic record for the dashboard benchmark.', hasFolder ? 1 : 0, stamp(created), stamp(updated));
    if (hasFolder) packageFolder(status === 'applied' ? 'applied' : 'applications', folder, url);

    for (let n = 0; n < (rand() < 0.05 ? 2 : 1); n++) {
      const jobId = `job-${id}-${n}`;
      const state = weighted(jobStates[status] ?? [['skipped', 1]]);
      const attempts = ['ready', 'skipped'].includes(state) ? 0 : rand() < 0.2 ? 2 : 1;
      job.run(jobId, id, 'generic', state, 0, attempts, state === 'retry_wait' ? stamp(updated + 600) : null,
        state === 'cancelled' ? 1 : 0, stamp(created + n), stamp(updated + n));
      jobStatus.run(jobId, id, state, state, stamp(updated + n));
      for (let a = 1; a <= attempts; a++) {
        attempt.run(`${jobId}-${a}`, jobId, id, a, state, state === 'applied' ? 'Thank you page' : null, stamp(updated + a));
      }
      for (const step of attempts ? ['queued', 'claimed', 'navigating', 'filling', state] : ['queued']) {
        event.run(jobId, id, 'state_changed', 'INFO', step, `Job moved to ${step}`, '{"reason":"synthetic"}', stamp(updated));
      }
      if (rand() < 0.05) {
        notification.run(`notif-${jobId}`, jobId, id, 'action_required', 'warning', 'Action required',
          `${company} needs review`, rand() < 0.95 ? 1 : 0, stamp(updated));
      }
    }
  }
  for (let i = 0; i < Math.ceil(rows / 1000); i++) {
    packageFolder('applied', `Folder-Only_Engineer_x${i}`, `https://folder.example.test/${i}`);
  }
  db.exec('COMMIT; PRAGMA wal_checkpoint(TRUNCATE)');
  db.close();
  console.log(`seeded ${rows} applications in ${root}`);
}

// --- api --------------------------------------------------------------------

const quantile = (values, q) =>
  [...values].sort((a, b) => a - b)[Math.min(values.length - 1, Math.ceil(values.length * q) - 1)];

function apiRoutes() {
  const db = new DatabaseSync(dbPath, { readOnly: true });
  const { id } = db.prepare(
    `SELECT id FROM applications WHERE status = 'pending' ORDER BY id LIMIT 1`).get();
  db.close();
  const list = (query) => `/api/applications?limit=100&${query}`;
  return {
    stats: '/api/stats',
    'list all': list('offset=0&filter=all'),
    'list queued': list('offset=0&filter=queued'),
    'list action_required': list('offset=0&filter=action_required'),
    'list pending': list('offset=0&filter=pending'),
    'list applied': list('offset=0&filter=applied'),
    'list skipped': list('offset=0&filter=skipped'),
    'search common': list('offset=0&filter=all&search=engineer'),
    'search one letter': list('offset=0&filter=all&search=a'),
    'search rare': list(`offset=0&filter=all&search=${encodeURIComponent('șoim atlas soluții 42')}`),
    'search none': list('offset=0&filter=all&search=zzzzzz'),
    'automation status': '/api/automation/status',
    'automation funnel': '/api/automation/funnel',
    tracker: '/api/tracker?limit=150',
    'tracker applied': '/api/tracker?limit=150&status=applied',
    notifications: '/api/notifications?limit=50&unread_only=false',
    'pipeline status': '/api/pipeline/status',
    'takeover status': '/api/automation/takeover/status',
    profile: '/api/profile',
    'auth status': '/api/auth/status',
    'application detail': `/api/applications/${id}`,
    'application status': `/api/automation/applications/${id}/status`,
    'application events': `/api/automation/applications/${id}/events?after=0&limit=50`,
    'event stream start': '/api/automation/events',
  };
}

async function timeRequest(base, name, url) {
  const started = performance.now();
  const abort = new AbortController();
  const response = await fetch(base + url, { signal: abort.signal });
  if (!response.ok) throw new Error(`${name}: HTTP ${response.status}`);
  let bytes = 0;
  for await (const chunk of response.body) {
    bytes += chunk.length;
    if (name === 'event stream start') break;
  }
  const ms = performance.now() - started;
  abort.abort();
  return { ms, bytes };
}

async function api() {
  const runs = Number(flag('runs', 40));
  const budgetMs = 30000;
  const results = await withServer(async (base) => {
    const out = {};
    const routes = apiRoutes();
    for (const [name, url] of Object.entries(routes)) {
      const first = await timeRequest(base, name, url);
      out[name] = { firstMs: first.ms, bytes: first.bytes, samples: [] };
    }
    // Round-robin, so that load from other processes hits every route equally.
    const spent = {};
    for (let run = 0; run < runs; run++) {
      for (const [name, url] of Object.entries(routes)) {
        if ((spent[name] ?? 0) > budgetMs) continue;
        const { ms } = await timeRequest(base, name, url);
        spent[name] = (spent[name] ?? 0) + ms;
        out[name].samples.push(ms);
      }
    }
    return out;
  });
  const table = Object.fromEntries(Object.entries(results).map(([name, { firstMs, bytes, samples }]) => [name, {
    first: +firstMs.toFixed(1), p50: +quantile(samples, 0.5).toFixed(1), p95: +quantile(samples, 0.95).toFixed(1),
    bytes, n: samples.length,
  }]));
  console.table(table);
  if (flag('json')) fs.writeFileSync(flag('json'), JSON.stringify(table, null, 2));
}

// --- load -------------------------------------------------------------------

async function openChrome(profile) {
  const chrome = process.env.CHROME ?? '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome';
  const child = spawn(chrome, ['--headless=new', '--remote-debugging-port=0', `--user-data-dir=${profile}`,
    '--no-first-run', '--disable-extensions', '--window-size=1440,900', 'about:blank'], { stdio: 'ignore' });
  const portFile = path.join(profile, 'DevToolsActivePort');
  while (!fs.existsSync(portFile) || !fs.readFileSync(portFile, 'utf8').includes('\n')) await sleep(50);
  const port = fs.readFileSync(portFile, 'utf8').split('\n')[0];
  const targets = await (await fetch(`http://127.0.0.1:${port}/json`)).json();
  const socket = new WebSocket(targets.find((target) => target.type === 'page').webSocketDebuggerUrl);
  await new Promise((resolve) => socket.addEventListener('open', resolve, { once: true }));
  let next = 0;
  const pending = new Map();
  const listeners = [];
  socket.addEventListener('message', ({ data }) => {
    const message = JSON.parse(data);
    if (message.id) pending.get(message.id)?.(message.result ?? message.error);
    else for (const listener of listeners) listener(message.method, message.params);
  });
  return {
    send: (method, params = {}) => new Promise((resolve) => {
      pending.set(++next, resolve);
      socket.send(JSON.stringify({ id: next, method, params }));
    }),
    on: (listener) => listeners.push(listener),
    close: async () => {
      socket.close();
      const gone = new Promise((resolve) => child.once('exit', resolve));
      child.kill();
      await gone;
    },
  };
}

// The list is usable when its first card is painted: two frames after it is in the DOM.
const WATCH_LIST = `window.__usable = 0; new MutationObserver((_, observer) => {
  if (!document.querySelector('.application-card')) return;
  observer.disconnect();
  requestAnimationFrame(() => requestAnimationFrame(() => { window.__usable = performance.now(); }));
}).observe(document, { childList: true, subtree: true });`;

async function load() {
  const runs = Number(flag('runs', 7));
  const samples = await withServer(async (base) => {
    const out = [];
    for (let run = 0; run < runs; run++) {
      const profile = fs.mkdtempSync(path.join(os.tmpdir(), 'dashboard-bench-'));
      const page = await openChrome(profile);
      const requests = new Map();
      page.on((method, params) => {
        if (method === 'Network.requestWillBeSent') requests.set(params.requestId, { url: params.request.url, bytes: 0 });
        if (method === 'Network.dataReceived') {
          const request = requests.get(params.requestId);
          if (request) request.bytes += params.encodedDataLength || 0;
        }
        if (method === 'Network.loadingFinished') {
          const request = requests.get(params.requestId);
          if (request) request.bytes = params.encodedDataLength;
        }
      });
      const evaluate = async (expression) =>
        (await page.send('Runtime.evaluate', { expression, returnByValue: true, awaitPromise: true })).result?.value;
      await page.send('Network.enable');
      await page.send('Page.enable');
      await page.send('Performance.enable');
      await page.send('Emulation.setCPUThrottlingRate', { rate: Number(flag('cpu', 1)) });
      await page.send('Page.addScriptToEvaluateOnNewDocument', { source: WATCH_LIST });
      await page.send('Page.navigate', { url: `${base}/` });
      let usable = 0;
      for (const started = performance.now(); !usable; ) {
        if (performance.now() - started > 120000) throw new Error('the list never became usable');
        await sleep(20);
        usable = await evaluate('window.__usable');
      }
      const atUsable = [...requests.values()];
      const metric = async (name) =>
        (await page.send('Performance.getMetrics')).metrics.find((entry) => entry.name === name).value;
      await sleep(3000);
      const taskBefore = await metric('TaskDuration');
      const countBefore = requests.size;
      await sleep(10000);
      const idle = [...requests.values()].slice(countBefore);
      const isScript = (request) => /\.js(\?|$)/.test(request.url);
      const sum = (list) => list.reduce((total, request) => total + request.bytes, 0);
      out.push({
        usableMs: usable,
        requestsToUsable: atUsable.length,
        scriptKB: sum([...requests.values()].slice(0, countBefore).filter(isScript)) / 1024,
        firstLoadKB: sum([...requests.values()].slice(0, countBefore)) / 1024,
        domNodes: await evaluate('document.querySelectorAll("*").length'),
        heapMB: (await metric('JSHeapUsedSize')) / 1048576,
        idleRequestsPer10s: idle.length,
        idleKBPer10s: sum(idle) / 1024,
        idleMainThreadMsPer10s: ((await metric('TaskDuration')) - taskBefore) * 1000,
      });
      if (flag('shot') && run === 0) {
        const { data } = await page.send('Page.captureScreenshot', { format: 'png' });
        fs.writeFileSync(flag('shot'), Buffer.from(data, 'base64'));
      }
      await page.close();
      fs.rmSync(profile, { recursive: true, force: true, maxRetries: 5 });
    }
    return out;
  });
  const table = Object.fromEntries(Object.keys(samples[0]).map((key) => {
    const values = samples.map((sample) => sample[key]);
    return [key, { median: +quantile(values, 0.5).toFixed(1), min: +Math.min(...values).toFixed(1), max: +Math.max(...values).toFixed(1) }];
  }));
  console.table(table);
  if (flag('json')) fs.writeFileSync(flag('json'), JSON.stringify(table, null, 2));
}

await { seed: () => seed(Number(rest[0])), api, load }[command]();
