// Live check of how `open` reaches a page over the extension relay (header
// and history fingerprint), on the build host:
//   HOST_BIN=<chrome-use> CHROME=<Chrome for Testing> EXT_DIR=<extension> node open-direct-live.mjs
// Expected with the change:
//   first open            -> a tab at the URL: Sec-Fetch-Site none, history 1, no blank tab left
//   same-origin open      -> started by the page: same-origin, ?1, referrer, history +1
//   cross-site open       -> navigated in place (unchanged): cross-site
//   open --new-tab        -> a tab at the URL: none
//   open --headers        -> blank tab first so the header reaches the first request
//   router-handled open   -> returns at once, same document
import fs from 'node:fs';
import path from 'node:path';
import { spawn, spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { startRig, cleanup } from './rig.mjs';
import { waitFor, sleep } from './lib.mjs';

const dir = path.dirname(fileURLToPath(import.meta.url));
const work = process.env.WORK || fs.mkdtempSync('/tmp/od-');
const port = 8971;
const hitLog = path.join(work, 'hits.jsonl');
fs.writeFileSync(hitLog, '');
// Its own process: the driver blocks in spawnSync while the CLI runs.
const server = spawn(process.execPath, [path.join(dir, 'site', 'headers-server.mjs'), String(port), hitLog], { stdio: 'ignore' });
const base = 'http://127.0.0.1:' + port;
const cross = 'http://localhost:' + port;
await waitFor(async () => (await fetch(base + '/ping')).ok, { label: 'headers server' });
const rig = await startRig({ dir, work, hostBin: process.env.HOST_BIN, chrome: process.env.CHROME, extDir: process.env.EXT_DIR, sitePort: 8962, cdpPort: 9422 });
function cu(args) {
  const env = { ...process.env, HOME: rig.home, CHROME_USE_NO_UPDATE_CHECK: '1', CLAUDE_PID: '4242', TMUX_PANE: '%81' };
  for (const k of ['AGENT_BROWSER_SESSION', 'CMUX_SURFACE_ID', 'TERM_SESSION_ID', 'ITERM_SESSION_ID', 'CODEX_THREAD_ID']) delete env[k];
  const started = Date.now();
  const r = spawnSync(rig.hostBin, ['--json', ...args], { cwd: work, env, encoding: 'utf8', timeout: 90000 });
  let json = null;
  try { json = JSON.parse(r.stdout.trim().split('\n').at(-1)); } catch {}
  return { code: r.status, ms: Date.now() - started, data: json?.data, error: json?.error, out: json ? undefined : (r.stdout + r.stderr).slice(-600) };
}
const hits = () => fs.readFileSync(hitLog, 'utf8').trim().split('\n').filter(Boolean).map(l => JSON.parse(l));
const hit = p => hits().filter(h => h.path === p).at(-1);
const pageTargets = async () => (await rig.cdp.targets()).filter(t => t.type === 'page');
const historyOf = async suffix => {
  const t = await waitFor(async () => (await pageTargets()).find(x => x.url.endsWith(suffix)), { label: 'page ' + suffix });
  return rig.cdp.evaluate(await rig.cdp.attach(t.targetId), 'history.length');
};
const steps = [];
const failures = [];
const expect = (name, ok, detail) => { if (!ok) failures.push(name + ': ' + JSON.stringify(detail)); };
async function step(name, args, path, want) {
  const r = cu(args);
  const h = path ? hit(path) : null;
  const history = path && r.code === 0 ? await historyOf(path).catch(e => 'err ' + e.message) : null;
  const s = { name, code: r.code, ms: r.ms, navigation: r.data?.navigation, url: r.data?.url, warning: r.data?.warning, error: r.error, out: r.out, hit: h, history, pages: (await pageTargets()).map(t => t.url) };
  steps.push(s);
  console.log(JSON.stringify(s));
  expect(name + ' exit', r.code === 0, s);
  for (const [k, v] of Object.entries(want)) {
    const got = k === 'history' ? history : k === 'navigation' ? s.navigation : k === 'msBelow' ? r.ms : h?.[k];
    expect(name + ' ' + k, k === 'msBelow' ? got < v : got === v, { want: v, got });
  }
  return s;
}
try {
  const blanks = async () => (await pageTargets()).filter(t => t.url === 'about:blank').length;
  const blankBefore = await blanks();
  await step('first open', ['open', base + '/first'], '/first', { site: 'none', history: 1, navigation: 'new-tab' });
  expect('no blank tab added', (await blanks()) <= blankBefore, (await pageTargets()).map(t => t.url));
  await step('same-origin open', ['open', base + '/second'], '/second', { site: 'same-origin', user: '?1', referer: 'ref', history: 2, navigation: 'in-page' });
  await step('cross-site open', ['open', cross + '/cross'], '/cross', {});
  await step('new tab', ['open', '--new-tab', base + '/third'], '/third', { site: 'none', history: 1, navigation: 'new-tab' });
  await step('router page', ['open', base + '/spa/home'], '/spa/home', {});
  await step('router-handled open', ['open', base + '/spa/next'], null, { msBelow: 8000 });
  expect('router-handled open sent no request', !hit('/spa/next'), hits().slice(-3));
  cu(['done']);
  await step('headers first open', ['open', '--headers', JSON.stringify({ 'X-OD': '1' }), base + '/hdr'], '/hdr', { custom: '1' });
} finally {
  const result = { bin: process.env.HOST_BIN, failures, steps };
  fs.writeFileSync(path.join(work, 'result.json'), JSON.stringify(result, null, 1));
  console.log('RESULT ' + (failures.length ? 'FAIL\n' + failures.join('\n') : 'PASS'));
  server.kill();
  await cleanup(rig);
}
