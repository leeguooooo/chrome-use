// Live check of target=_blank links over the extension relay (#908): the
// request a background-opened link sends against Chrome's own click, and,
// with HEADFUL=1 on an unlocked Mac, whether Chrome came to the front.
//   HOST_BIN=<chrome-use> CHROME=<Chrome for Testing> EXT_DIR=<extension> node same-site-links-live.mjs
import fs from 'node:fs';
import path from 'node:path';
import { spawn, spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { startRig, cleanup } from './rig.mjs';
import { waitFor, sleep } from './lib.mjs';

const dir = path.dirname(fileURLToPath(import.meta.url));
const work = process.env.WORK || fs.mkdtempSync('/tmp/sl-');
const headful = process.env.HEADFUL === '1';
const port = 8973;
const log = path.join(work, 'hits.jsonl');
const frontLog = path.join(work, 'front.log');
fs.writeFileSync(log, '');
fs.writeFileSync(frontLog, '');
const server = spawn(process.execPath, [path.join(dir, 'site', 'links-server.mjs'), String(port), log], { stdio: 'ignore' });
await waitFor(async () => (await fetch(`http://127.0.0.1:${port}/ping`)).ok, { label: 'links server' });
const hosts = ['www.example.com', 'shop.example.com', 'www.example.org'];
const rig = await startRig({
  dir, work, hostBin: process.env.HOST_BIN, chrome: process.env.CHROME, extDir: process.env.EXT_DIR, sitePort: 8964, cdpPort: 9424, headless: !headful,
  chromeArgs: ['--host-resolver-rules=' + ['*.example.com', '*.example.org'].map(h => 'MAP ' + h + ' 127.0.0.1').join(', '),
    '--unsafely-treat-insecure-origin-as-secure=' + hosts.map(h => `http://${h}:${port}`).join(',')],
});
const sampler = headful && spawn('/bin/sh', ['-c', `while :; do echo "$(perl -MTime::HiRes=time -e 'printf "%d", time*1000') $(lsappinfo info -only bundleid $(lsappinfo front))"; done >> '${frontLog}'`], { stdio: 'ignore', detached: true });
function cu(mode, args) {
  const env = { ...process.env, HOME: rig.home, CHROME_USE_NO_UPDATE_CHECK: '1' };
  for (const k of ['AGENT_BROWSER_SESSION', 'CMUX_SURFACE_ID', 'TERM_SESSION_ID', 'ITERM_SESSION_ID', 'CODEX_THREAD_ID', 'AGENT_BROWSER_BACKGROUND_LINKS']) delete env[k];
  if (mode === 'native') Object.assign(env, { AGENT_BROWSER_BACKGROUND_LINKS: 'off', AGENT_BROWSER_RESTORE_FOCUS: '0' });
  const r = spawnSync(rig.hostBin, ['--json', '--session', 'sl-' + mode, ...args], { cwd: work, env, encoding: 'utf8', timeout: 90000 });
  let json = null;
  try { json = JSON.parse(r.stdout.trim().split('\n').at(-1)); } catch {}
  return json?.data ?? { failed: json?.error ?? (r.stdout + r.stderr).slice(-600) };
}
const hits = () => fs.readFileSync(log, 'utf8').trim().split('\n').filter(Boolean).map(l => JSON.parse(l));
const failures = [];
const seen = {};
try {
  // Every host gets its cookies first, so the comparison starts equal.
  for (const h of hosts) cu('native', ['open', `http://${h}:${port}/seed`]);
  for (const mode of ['native', 'default']) {
    for (const link of ['same', 'sub', 'cross', 'bounce']) {
      cu(mode, ['open', `http://www.example.com:${port}/page?for=${link}`]);
      if (headful) { spawnSync('open', ['-a', 'Finder']); await sleep(1000); }
      await sleep(500);
      const before = hits().length;
      const from = Date.now();
      const click = cu(mode, ['click', '#' + link, '--follow']);
      await sleep(800);
      const facts = cu(mode, ['eval', 'JSON.stringify([location.pathname, document.referrer, !!window.opener, navigator.webdriver])']).result;
      const front = headful && fs.readFileSync(frontLog, 'utf8').split('\n').filter(l => Number(l.split(' ')[0]) >= from && /chrome/i.test(l)).length;
      const s = { mode, link, opened: click.openedTabMode || 'chrome', followed: click.followed, warning: click.openedTabWarning, failed: click.failed, hits: hits().slice(before), facts, front };
      (seen[link] ||= {})[mode] = s;
      console.log(JSON.stringify(s));
    }
  }
  for (const [link, { native, default: ours }] of Object.entries(seen)) {
    const same = (k, a, b) => { if (JSON.stringify(a) !== JSON.stringify(b)) failures.push(`${link} ${k}: native ${JSON.stringify(a)}, background ${JSON.stringify(b)}`); };
    same('requests', native.hits, ours.hits);
    same('page facts', native.facts, ours.facts);
    if (!native.hits.length) failures.push(link + ': the native click sent nothing');
    if (native.opened !== 'chrome' || ours.opened !== 'background') failures.push(link + ': opened by ' + native.opened + '/' + ours.opened);
    if (ours.warning) failures.push(link + ': ' + ours.warning);
    if (headful && !native.front) failures.push(link + ': the native click did not raise Chrome, so this run proves nothing');
    if (headful && ours.front) failures.push(link + ': Chrome came to the front');
  }
} finally {
  if (sampler) try { process.kill(-sampler.pid); } catch {}
  console.log('RESULT ' + (failures.length ? 'FAIL\n' + failures.join('\n') : 'PASS'));
  server.kill();
  await cleanup(rig);
  process.exit(failures.length ? 1 : 0);
}
