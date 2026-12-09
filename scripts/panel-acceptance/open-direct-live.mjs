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
function cu(args, session) {
  if (session) args = ['--session', session, ...args];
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
  // A start event reaches the CLI before a slow server answers: one request.
  await step('slow same-origin open', ['open', base + '/slow'], '/slow', { site: 'same-origin', navigation: 'in-page' });
  expect('slow page requested once', hits().filter(h => h.path === '/slow').length === 1, hits().filter(h => h.path === '/slow'));
  await step('same-origin redirect to another site', ['open', base + '/redir'], '/landed', {});
  expect('redirect requested once', hits().filter(h => h.path === '/redir').length === 1, hits().filter(h => h.path === '/redir'));
  cu(['done']);
  await step('headers first open', ['open', '--headers', JSON.stringify({ 'X-OD': '1' }), base + '/hdr'], '/hdr', { custom: '1' });
  cu(['done']);
  // A tab the agent opened and named keeps its id and label.
  {
    const s = 'od-label';
    cu(['tab', 'new', '--label', 'work'], s);
    const before = cu(['tab', 'list'], s);
    await step('open in a labelled tab', ['--session', s, 'open', base + '/labelled'], '/labelled', {});
    const after = cu(['tab', 'list'], s);
    const row = d => JSON.stringify(d.data ?? d.out);
    expect('labelled tab kept', /work/.test(row(after)) && (row(after).match(/labelled/g) || []).length >= 1, { before: row(before), after: row(after) });
    cu(['done'], s);
  }
  // window new: the page lands in that window's tab.
  {
    const s = 'od-window';
    const w = cu(['window', 'new'], s);
    const pagesBefore = (await pageTargets()).length;
    await step('open in a new window', ['--session', s, 'open', base + '/windowed'], '/windowed', {});
    expect('window tab navigated, none added', (await pageTargets()).length === pagesBefore, { w: w.data ?? w.out, pages: (await pageTargets()).map(t => t.url) });
    cu(['done'], s);
  }
  // First open to a redirecting URL.
  {
    const s = 'od-redir';
    await step('first open to a redirect', ['--session', s, 'open', base + '/redir'], '/landed', {});
    cu(['done'], s);
  }
  // A per-tab setting made before the first open stays with the page.
  {
    const s = 'od-vp';
    cu(['set', 'viewport', '800', '600'], s);
    await step('open after set viewport', ['--session', s, 'open', base + '/vp'], '/vp', {});
    const w = cu(['eval', 'innerWidth + "x" + innerHeight'], s);
    expect('viewport kept', w.data?.result === '800x600', w.data?.result ?? w.error);
    cu(['done'], s);
  }
  // What the first document sees of automation while it parses.
  {
    const s = 'od-probe';
    await step('first open probe', ['--session', s, 'open', base + '/probe1'], '/probe1', {});
    await step('same-origin probe', ['--session', s, 'open', base + '/probe2'], '/probe2', {});
    await sleep(500);
    const beacons = hits().filter(h => h.path.startsWith('/beacon'));
    console.log('BEACONS ' + JSON.stringify(beacons.map(b => b.path)));
    const ev = cu(['eval', 'JSON.stringify({wd: navigator.webdriver, vis: document.visibilityState, focus: document.hasFocus()})'], s);
    console.log('EVAL ' + JSON.stringify(ev.data ?? ev.out));
    const parse = beacons.filter(b => b.path.includes('k=parse'));
    expect('no webdriver at parse time', parse.length >= 2 && parse.every(b => b.path.includes('wd=false')), beacons.map(b => b.path));
    await sleep(1500);
    const later = hits().filter(h => h.path.startsWith('/beacon') && h.path.includes('k=later'));
    console.log('LATER ' + JSON.stringify(later.map(b => decodeURIComponent(b.path))));
    expect('visible and focused 1.5 s after loading', later.length >= 1 && later.every(b => b.path.includes('vis=visible') && b.path.includes('focus=true')), later.map(b => b.path));
    cu(['done'], s);
  }
} finally {
  const result = { bin: process.env.HOST_BIN, failures, steps };
  fs.writeFileSync(path.join(work, 'result.json'), JSON.stringify(result, null, 1));
  console.log('RESULT ' + (failures.length ? 'FAIL\n' + failures.join('\n') : 'PASS'));
  server.kill();
  await cleanup(rig);
}
